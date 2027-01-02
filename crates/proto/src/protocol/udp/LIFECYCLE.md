# UDP Load Balancing — Flow Workflow

Reference document for maintainers of `crates/proto/src/protocol/udp/` (the pure sans-io
core) and `crates/proto/src/udp.rs` (the I/O shell). Companion to
`crates/proto/src/protocol/mux/LIFECYCLE.md` (H2), `crates/proto/src/protocol/kawa_h1/LIFECYCLE.md`
(H1) and `crates/proto/src/protocol/proxy_protocol/LIFECYCLE.md` (PROXY ingress).

Every claim is anchored to code by symbol: the item the prose names — a
function, a method, a struct, an enum, a field — plus its file, never a line
number, because a line number does not survive an edit above it. Where the
claim is about one branch inside a function, the anchor names the function and
the branch in words. Converted on 2026-09-28. Implements issue #1273; the
design rationale lives in the `tasks/udp-lb/MASTER-PLAN.md` referenced by the
PR.

---

## 1. Why UDP Is Different

The H1/H2/TCP datapaths are **one-`accept()`-one-session**: a readable event on
a listener means "a new connection", the proxy calls `accept()` then
`create_session()`, and a per-session state machine owns one socket for its
lifetime.

UDP is **connectionless** and therefore **one-listener-many-flows**. A single
bound socket (`UdpListener`, `udp.rs`) serves every client.
A readable event means "datagrams are waiting", **not** "a new connection"
(the module doc of `udp.rs`). There is no accept loop and no `create_session()`
call: a `Protocol::UDP` listener falls through `Worker::ready`'s generic arm
into `ProxySession::ready` (`UdpListenerSession`'s impl, `udp.rs`;
`Worker::ready`'s generic session arm, `crates/proto/src/server.rs`). Because there is no
kernel-level connection, Sōzu reconstructs the notion of a "connection" itself —
a **virtual flow** keyed on the client source address. That flow table is, in
effect, a **userland UDP conntrack** living inside the single-threaded worker
(there is no dependency on `nf_conntrack`).

`UdpProxy` (`udp.rs`) does **not** implement `ProxyConfiguration` / `L7Proxy`
— those signatures are `TcpStream`-bound. The server calls its inherent `notify`
(`udp.rs`) directly (`Worker::notify_proxys`, `crates/proto/src/server.rs`).

---

## 2. Two-Level Sans-IO Split

The datapath mirrors the H2 `ConnectionH2` / `Context` split: a pure core that
holds protocol state and an impure shell that holds the syscalls.

| Half | Module | Owns |
|------|--------|------|
| **Pure core** | `crates/proto/src/protocol/udp/` | flow table, admission, cap/shedding, flow-key extraction, LB *request*, timer *scheduling*, teardown state machine, PPv2 header build |
| **I/O shell** | `crates/proto/src/udp.rs` (+ `crates/proto/src/udp/health.rs`) | every socket, through a `UdpNetwork`, buffer pool, per-flow connected upstream sockets, the actual `TIMER` wheel, the `BackendMap`, health checks, metrics, slab/token bookkeeping |

The shell opens, watches, reads and writes its sockets through a `UdpNetwork`
(`udp.rs`), and names no socket of the kernel but as a default. The network of a
worker is its `mio::Registry` (`crates/proto/src/backends.rs`); the `network_tests` of
`udp.rs` bring one held in memory, to fill a socket and to see what is watched.

The core performs **no I/O**: no socket, no `Instant::now()`/`SystemTime`, no
`rand`, no `Arc<Mutex>` (the module doc of `mod.rs`). Time is injected as `now: Instant` on
every time-dependent entry point; the hash seed is injected once at construction
(`UdpManager::new` / `UdpManager::with_extractor`, `manager.rs`). This purity is
exactly what the deterministic-simulation test in `crates/testing/sim/tests/udp_simulation.rs`
(the `sozu-sim` crate, moonpool-driven) exploits (see `doc/udp_simulation.md`).

The two halves talk over a narrow message contract in `mod.rs`:

- **`ManagerInput<'a>`** (`mod.rs`) — what the shell feeds in:
  `ClientDatagram { src, dst, payload, backends }` (`mod.rs`; `dst` is the
  address announced as the PPv2 destination, §8; `backends` is the
  `BackendSource` view the core selects from, lent for this datagram only),
  `BackendDatagram { flow, payload }` (`mod.rs`, already tagged with the owning
  flow) and `Config(ConfigEvent)` (`mod.rs`). Inputs **borrow** the recv buffer.
- **`Output`** (`mod.rs`) — what the core emits, drained by the shell via
  `poll_output()` until `None` (`manager.rs`, `udp.rs` `drain_outputs`):
  `OpenUpstream` (`mod.rs`), `SendToBackend` (`mod.rs`), `SendToClient`
  (`mod.rs`), `ArmTimer` (`mod.rs`), `Metric` (`mod.rs`), `CloseFlow`
  (`mod.rs`), `Drop` (`mod.rs`). There is no selection round trip: the
  `SelectBackend` output and the `BackendResolved` input were removed when
  selection moved into the core (#1340, Question 6). A refused datagram is
  announced twice, `Metric(DatagramDropped(reason))` and `Drop(reason)`
  (`UdpManager::drop_datagram`, `manager.rs`); the shell counts the metric
  event and ignores the `Drop` output (`drain_outputs`, `udp.rs`), so one drop
  moves `udp.datagrams.dropped` and its reason counter once. A datagram that the
  core accepted and that is then lost on its way out moves the same two, once
  (§12 item 4).

The **single owned copy** the design permits is the admission copy: the borrowed
recv buffer is materialised into an owned `Transmit::payload: Vec<u8>`
(`mod.rs`) only when a datagram is actually buffered or forwarded.

The two structs inside the core:

- **`UdpManager<E>`** (`manager.rs`) — the flow table (`HashMap<FlowKey, FlowId>`
  over a `slab::Slab<UdpFlow>`), admission, the `max_flows` cap, the pluggable
  `FlowKeyExtractor`, the LB request, and the single armed deadline.
- **`UdpFlow`** (`flow.rs`) — per-flow teardown counters, idle deadline,
  `timer_gen`, PPv2 bookkeeping, the real (pre-NAT) client address, and the
  chosen backend. It is the slab slot payload; the manager owns the slab.

---

## 3. The Flow Table = Userland Conntrack

A **flow** is a virtual client identified by a `FlowKey` (`mod.rs`):

```rust
pub struct FlowKey { pub src: SocketAddr }
```

`FlowKey::from_src` (`mod.rs`) keys on the client **4-tuple** (source IP +
port against the listener), whatever the cluster's affinity key. The
per-cluster `affinity_with_port` knob (`ClusterConfig::affinity_with_port`,
`mod.rs`) only shapes the backend-selection hash (§9): under the default
`SOURCE_IP`, two sockets of one client IP are two flows, each with its own
upstream socket and its own return address, that land on the same backend.
Keying the table on the source IP alone merged them into one flow whose
replies all went to the first socket's port (#1732). The extractor is the only seam (`FlowKeyExtractor` trait,
`manager.rs`); the in-scope impl is `SourceTupleExtractor` (`manager.rs`),
which also enforces "an empty datagram is not a valid flow trigger" (`SourceTupleExtractor::flow_key`).

**Two-tier selection** on a client datagram (`UdpManager::on_client_datagram`, `manager.rs`):

1. Oversize → `Drop(Truncated)` before any allocation (the first check of
   `on_client_datagram`).
2. No cluster configured → `Drop(NoBackend)`.
3. Extract the key; rejection → `Drop(Invalid)`, allocates nothing.
4. **Key already in the table** → reuse its flow & backend
   (`UdpManager::forward_on_existing_flow`). This is what makes affinity
   sticky: the same client always reaches the same backend for the life of the
   flow.
5. **New key**, draining or at the per-source limit → shed,
   allocate nothing. The per-source limit is the cluster's
   `max_flows_per_ip` / `max_flows_per_subnet` (`ClusterConfig`, resolved by
   the shell from the cluster's own `max_connections_per_ip` /
   `max_connections_per_subnet`, never from the global defaults),
   checked against the manager's live flow counts per `(cluster, source IP)`
   and `(cluster, masked subnet)`; a shed there emits
   `MetricEvent::FlowShedSourceLimit`. Admission increments both counts and
   `close_flow` decrements them.
6. **New key at the cap** → a flow that is not yet a conversation is chosen
   to give its slot (`UdpManager::displaceable_flow`, `manager.rs`): among
   those, the one whose idle deadline is the nearest, ties going to the lowest
   `FlowId`. It is only chosen here and keeps its slot until step 7 has a
   backend. No such flow (every flow is a conversation), or a table holding
   more than the cap (a `SetMaxFlows` that shrank it), → shed, allocate
   nothing (`MetricEvent::FlowShed`). §3.1 says what a conversation is and
   why the line is drawn there.
7. Otherwise **select and admit**, in that order. `UdpManager` picks the
   backend itself, from the `BackendSource` view the embedder handed in with
   this datagram (`mod.rs`). No backend available → `Drop(NoBackend)`,
   allocating nothing and displacing nobody. Otherwise the flow chosen at
   step 6, if any, is closed (`MetricEvent::FlowDisplaced`, then
   `FlowEvicted` + `CloseFlow`), then one slab slot, the flow born
   `Established` on the chosen backend, then `FlowCreated` + `OpenUpstream`,
   and the admission datagram is forwarded immediately.

`FlowId` (`mod.rs`) is the slab index; it is stable for the flow's lifetime
and reused after close. The shell additionally keeps `upstream_token -> FlowId`
(`upstream_to_flow`) and `FlowId -> upstream_token` (`flow_to_upstream`), both
`UdpListenerSession` fields in `udp.rs`, so a backend datagram can be tagged with its owning flow.

### 3.1 A full table: who keeps a slot

UDP has no handshake, so the source address of a first datagram proves
nothing, and one datagram is all it takes to be admitted. A table that sheds
every newcomer once full is therefore held shut by `max_flows` datagrams per
idle timeout, each from another forged source: no flow of that kind ever
speaks again, and each holds its slot for the whole timeout. That was the
behaviour until this rule, and the audit's finding.

A flow is a **conversation** once its client has sent a datagram *after* a
backend reply was returned to it (`UdpFlow::is_conversation`, `flow.rs`; the
latch is set in `UdpFlow::on_client_datagram` and never cleared). Until then
it is one of three things:

| The flow so far | Example | What losing the slot costs |
|-----------------|---------|----------------------------|
| client datagrams, no reply | a forged source; a one-way protocol (syslog, statsd); a backend that has not answered yet | a reply still on its way is lost with the upstream socket; the next datagram of that client opens a new flow, on a backend chosen again |
| a datagram and its reply, nothing since | a DNS lookup | nothing: the exchange is over |
| one client datagram, then replies only | a subscription the backend streams to | the stream stops until the client speaks again |

At the cap those flows give their slot to a new one, nearest idle deadline
first, which is the order the timer would have closed them in; a conversation
never does. So a full table still serves new clients for as long as it holds
one flow that is not a conversation, and sheds them, as before, when it holds
none.

Three properties the order of operations gives, each held by a test of
`manager.rs`:

- **Nothing is closed for a newcomer that cannot be served.** The flow is
  chosen before the backend is selected and closed only after
  (`a_newcomer_no_backend_can_serve_displaces_nobody`); a per-source limit or
  a draining listener refuses the newcomer before the cap is even read
  (`a_source_at_its_limit_or_a_draining_listener_displaces_nothing`).
- **The displaced flow is closed before the newcomer is admitted**, in the
  output queue too: `FlowDisplaced`, `FlowEvicted`, `CloseFlow(id)`, then
  `FlowCreated`, `OpenUpstream { flow: id, .. }`. The slab hands the freed
  index to the newcomer, so the shell must have torn down the old flow of
  that id (upstream socket, the two token maps, the client key) before it
  opens the new one
  (`a_full_table_gives_a_new_flow_the_slot_of_a_flow_that_is_not_a_conversation`;
  through real sockets,
  `a_new_client_is_served_in_the_slot_of_a_flow_that_never_became_a_conversation`,
  `udp.rs`).
- **A table over its cap displaces nobody.** `SetMaxFlows` shrinking the cap
  closes no flow; until the table is back at the cap one freed slot would not
  make room, so new flows are shed
  (`no_flow_is_displaced_while_the_table_is_over_a_shrunk_cap`).

**What it does not prove.** The latch is a heuristic, in the way conntrack's
`ASSURED` bit is. A sender that forges its source can send a second datagram
after a guessed delay, and if the backend answered the first in between, that
flow becomes a conversation: holding a slot now costs two timed datagrams per
source and an answering backend, where one datagram was enough. A backend
that never answers (a one-way protocol) makes no flow a conversation, so on
such a listener the table simply turns over, oldest first. The per-source
limits of step 5 remain the tool against one address or subnet taking the
table, and `responses` / `requests` (§7) the tool that frees a slot as soon as
an exchange is over.

**Cost.** `UdpManager` keeps the count of live flows that are not a
conversation (`displaceable`, exact by `check_invariants` (9)), so a table of
conversations sheds a newcomer without looking at the slab, as a full table
always did: what refusing a datagram costs does not grow with the table. When
there is a flow to displace, `UdpManager::displaceable_flow` searches the deadline
index (§7), whose order is the one asked for, up to the first flow that is not a
conversation: it looks at the conversations that time out before that flow, and
at no other flow of the table
(`prop_the_flow_displaced_is_the_one_a_pass_over_the_slab_finds` compares it with
a pass over the whole slab). `UdpManager::remove_flow` removes the displaced flow
without arming the timer, since the admission reschedules over the table the
shell will see.

**What the operator sees.** `udp.flows.evicted.table_full` counts each
displacement (also in `udp.flows.evicted`), `udp.flows.shed` each refusal, and
the listener logs one `warn` line when the table first acts on a new flow,
then at most one per `TABLE_FULL_REPORT_INTERVAL` (`udp.rs`) carrying both
counts since the previous line (`TableFullReport::record`). The line is caused
by client datagrams, so its rate is bounded by the listener and not by them.

---

## 4. Flow Lifecycle State Machine

Two phases (`FlowPhase`, `flow.rs`): `Established → Closing`. A flow is
admitted already `Established` — selection happens inside the admitting call,
so a flow never exists without a backend — and `UdpFlow::set_phase` (`flow.rs`)
`debug_assert!`s that the one remaining edge is the only one taken.

There used to be a third phase, `AwaitingBackend`, for the window between
asking the shell to choose a backend and being told which. Moving selection
into the core closed that window, so the phase, its one-slot datagram buffer
and the `BackendResolved` reply all went with it.

```
   client datagram, key unknown, room under cap
   (or, at the cap, a flow that is not a conversation to displace, §3.1)
                    │  select a backend from the BackendSource view;
                    │  none available → Drop(NoBackend), nothing allocated
                    │  admit: slab slot, flow born on the chosen backend
                    ▼
        ┌───────────────────────┐   FlowCreated + OpenUpstream, and the
        │      Established         │   admission datagram forwarded at once
        │ (FlowPhase, flow.rs)    │   client dgram  → SendToBackend (+PPv2 1st)
        │                         │   backend dgram → SendToClient (NAT return)
        │                         │   each touch() refreshes idle + bumps timer_gen
        └───────────┬───────────┘
                    │  teardown trigger:
                    │   • idle deadline elapsed   (UdpManager::handle_timeout, manager.rs)
                    │   • responses cap reached    (DNS = 1)
                    │   • requests cap reached
                    │   • Drain / listener remove / soft-stop / abort
                    │   • displaced from a full table, not yet a conversation (§3.1)
                    ▼
        ┌───────────────────────┐   FlowEvicted + CloseFlow  (UdpManager::close_flow, manager.rs)
        │       Closing           │   shell: close upstream socket, free slot,
        │  (FlowPhase, flow.rs)   │          udp.active_flows -= 1  (on_close_flow, udp.rs)
        └───────────────────────┘   racing client dgram here → Drop(Shed)
```

Key subtlety — **`requests` counts real forwards, and every client datagram is
now one**. There is no await window, so no datagram is buffered and none is
discarded: an opening burst is delivered in full, where previously only the
newest datagram of it survived the window. `UdpFlow::on_client_datagram`
(`flow.rs`) is called once per forward, including for the admission datagram.
This is a **behaviour change** — see the CHANGELOG entry — and it is asserted
by `every_datagram_of_an_opening_burst_is_forwarded_and_counted_once`
(`manager.rs`).

---

## 5. End-to-End Datapath

### Forward (client → backend)

```
client ──dgram──▶ front UDP socket ──▶ ingest_client (udp.rs)
                                         │  recv_from into recv_buf
                                         ▼
                       UdpManager::handle_input(ClientDatagram { backends })  (manager.rs)
                                         │  admit / reuse / drop; a new flow selects
                                         │  here, through BackendSource::select
                                         │  (BackendMap's impl, backends.rs)
                                         ▼   drain_outputs (udp.rs)
                       Output::OpenUpstream  → on_open_upstream (udp.rs)
                                         │  udp_connect(backend)  (socket.rs)
                                         │  register upstream_token → flow
                                         ▼
                       Output::SendToBackend → on_send_to_backend (udp.rs)
                                         │  (PPv2 prefix already applied in core)
                                         ▼
                              connected upstream socket ──dgram──▶ backend
```

### Return (backend → client) — the symmetric NAT path

```
backend ──dgram──▶ connected upstream socket ──▶ ingest_upstream (udp.rs)
                          │  upstream_token → FlowId  (ingest_upstream, udp.rs)
                          ▼
              UdpManager::handle_input(BackendDatagram { flow })  (on_backend_datagram, manager.rs)
                          │  on_backend_datagram: count response, refresh idle
                          ▼   Output::SendToClient (manager.rs)
              on_send_to_client (udp.rs) ──dgram──▶ front socket ──▶ real client
```

---

## 6. Symmetric NAT Return — the Connected Socket Is the Demux Key

This is the load-bearing trick and the answer to "how do you track UDP return
traffic without kernel conntrack".

Each flow gets its **own connected upstream socket** opened by `udp_connect`
(`socket.rs`). The socket is bound on an ephemeral local port and
`connect()`-ed to the backend address (the `bind` / `connect` pair in
`udp_connect`). A connected DGRAM socket "only receives from the connected
address" (`connect(2)`), so its fd **is** the return-4-tuple demux key (the
`udp_connect` doc comment states the same invariant): the kernel delivers the
backend's reply onto exactly that socket. The shell registers it with mio
under a fresh `upstream_token` and records `upstream_token -> FlowId`
(`on_open_upstream`, `udp.rs`). When the socket becomes readable, `ingest_upstream`
(`udp.rs`) resolves the owning flow from the token and re-emits to the real
client via the front socket — restoring the pre-NAT client address that
`UdpFlow::client` (`flow.rs`) preserved at admission.

The socket is registered edge-triggered, so `ingest_upstream` drains to
`WouldBlock`, or to the budget of the pass (§12, item 9), and a hard `recv` error
does not end the drain. A backend or middlebox ICMP error (port unreachable, say) stays
pending on a connected UDP socket until a `send` or a `recv` consumes it. With
nothing to read, epoll reports it as an error alone, and
`UdpListenerSession::update_readiness` reads it all the same: left there, it is
the answer of the next `send`, whose datagram never leaves although the backend
may be back since. Each error read counts for one refused datagram
(`udp.datagrams.dropped.send_error`). With replies queued behind it,
on Linux that `recv` returns the error AHEAD of them
and clears it; the socket then reports `POLLIN | POLLERR` together, as one
readable edge. `ingest_upstream` therefore logs the error and reads on, so the
queued replies are delivered by that edge instead of waiting for an unrelated
later datagram or dying with the flow. An error that never clears would
otherwise spin the worker, so a run of `UPSTREAM_RECV_ERROR_BUDGET` consecutive
errors (`udp.rs`) ends the drain; a successful `recv` resets the count. The
listener socket's `ingest_client` keeps its stop on a hard error: an unconnected
UDP socket is never handed an ICMP error as a pending error.

No shared state, no kernel conntrack entry, no source-port rewriting bookkeeping:
one connected fd per flow does it all. The trade-off is one fd per active flow,
which is exactly why `max_flows` exists (§9).

---

## 7. Teardown: Three Knobs + the Idle Timer Wheel

A flow is reaped on the **first** of these (`CloseReason`, `flow.rs`):

| Knob | Config | Semantics | Check |
|------|--------|-----------|-------|
| **idle** | `front_timeout` / `back_timeout` (default 30 s, `ClusterConfig`'s `Default`, `mod.rs`) | no datagram in that direction within the window | `UdpManager::handle_timeout` (`manager.rs`) |
| **responses** | `responses` (`0` = unlimited) | close after N backend replies — **DNS uses 1** | `UdpFlow::responses_exhausted` (`flow.rs`) |
| **requests** | `requests` (`0` = unlimited) | close after N client forwards | `UdpFlow::requests_exhausted` (`flow.rs`) |
| drain / admin | — | listener drain, remove, soft/hard-stop, abort | `UdpManager::close_all` (`manager.rs`), `UdpManager::abort_flow` (`manager.rs`) |
| full table | `max_flows` | a new flow arrives at the cap and this one is not yet a conversation (§3.1) | `UdpManager::displaceable_flow` (`manager.rs`) |

`responses`/`requests` are checked synchronously at each forward/return via
`UdpFlow::teardown_reason` (`flow.rs`), whose `debug_assert` proves the boundary
(a reason is returned **iff** a cap is truly exhausted).

**Idle is a single armed deadline + deadline revalidation, not a per-flow timer.**
The manager only ever asks the shell to arm **one** deadline (`armed_deadline`,
`ArmTimer`, `UdpManager::reschedule`, `manager.rs`); the shell owns the actual `TIMER`
wheel (`arm_timer`, `udp.rs`; `server::TIMER`), counting the delay from the
drain's own `now` so the entry lands on the grid point the deadline maps to.
Each `UdpFlow::touch` (`flow.rs`) pushes the flow's `idle_deadline` back. A
wheel expiry carries no per-flow token: it only closes a flow whose deadline is
still `<= now` when the expiry is handled (`UdpManager::handle_timeout`,
`manager.rs`), so a flow that saw traffic has a later deadline and survives
the expiry. The `timer_gen` counter `touch` also advances (`flow.rs`) is never
read on that path. A debug **strict-advance guard**
(at the end of `UdpManager::handle_timeout`) asserts the next armed deadline is strictly `> now` after
a firing — this is the canonical sans-io busy-loop defence, upheld by deadline
revalidation plus the consume-then-reschedule rule below.
(`prop_deadline_revalidation_defeats_stale_close`, `manager.rs`, fuzzes this.)

**The flows are also kept in deadline order.** `UdpManager::deadlines`
(`manager.rs`) holds one entry per live flow, `(idle_deadline, FlowId)`,
earliest first. `UdpManager::reschedule` reads the deadline to arm from its
head, and `UdpManager::handle_timeout` reads the due flows from its head and
stops at the first that is not due, so neither walks the slab: forwarding a
datagram, closing a flow and delivering an expiry cost the same whatever the
table holds (§13). The index is kept in step at the three places a deadline
is born, moves or dies: admission (`UdpManager::on_client_datagram`), a
forwarded datagram in either direction (`move_deadline`, which
`UdpManager::forward_on_existing_flow` and `UdpManager::on_backend_datagram`
call around `UdpFlow::touch`), and `UdpManager::remove_flow`. A reply can move a
deadline EARLIER, since `back_timeout` may be shorter than `front_timeout`,
and the index follows it either way
(`a_reply_that_shortens_a_deadline_moves_the_timer_with_it`). Two flows that
share a deadline are two entries, the flow id being part of the key
(`flows_that_share_a_deadline_are_two_entries_of_the_index`). An expiry closes
its due flows in flow-id order, the order a pass over the slab gave, so the
outputs of an expiry are what they were before the index existed
(`an_expiry_closes_the_due_flows_and_no_other_in_flow_id_order`).
`UdpManager::check_invariants` (6) holds the index equal to the slab after
every input, and still recomputes the armed deadline from the slab, which
makes that pass an independent check of what the index armed.

**Consume-then-reschedule: an expiry that closes nothing is NOT a no-op.**
`crate::timer` rounds a requested delay to the *nearest* tick
(`duration_to_tick` in `timer.rs`), not up: with the 100 ms default tick an
entry whose deadline lies in `[100N-50, 100N+50)` is delivered at tick `N`, so
the shell can be woken as much as **50 ms early** when the poll lands on the
tick grid — which is what `Timer::next_poll_date` schedules, and what
`test_timeout_fires_up_to_half_a_tick_early` (`timer.rs`) measures. `Timer::poll`
recomputes `current_tick` from the real clock, so a poll anywhere in
`[100N-50, 100N)` already sees tick `N`: the bound a consumer must tolerate is
`(delay_ms + 50) mod 100`, i.e. up to **99 ms** — a full tick minus a
millisecond. Either figure is enough for what follows; the hazard is any
earliness at all. `Timer::poll` then *removes* that entry from its slab. So on every expiry, whether or not a flow
was due:

- the manager clears `armed_deadline` (`UdpManager::handle_timeout`) **before** any
  `reschedule`, so a recomputed deadline equal to the old one is still emitted
  as a fresh `ArmTimer` instead of being memoized away — this is the
  load-bearing half;
- the shell drops its `timer_handle` (`UdpListenerSession::timeout_at`, `udp.rs`), which is hygiene rather
  than a fix: a delivered handle is already inert, because `set_timeout_at`
  clamps every new entry past `self.tick` while a delivered one sat at or below
  it, so `cancel_timeout`'s tick guard can never match the successor that reuses
  its slab slot
  (`test_a_delivered_timeout_handle_cannot_cancel_its_slot_successor`,
  `timer.rs`). Clearing it keeps the field's meaning local instead of resting on
  a two-hop argument about clamping and monotonicity in another module.

Skipping the first step is a **lost wakeup**: an early expiry finds nothing due,
`reschedule` sees an unchanged minimum and emits nothing, the wheel is empty,
and the flow is never reaped — it pins its `max_flows` slot, upstream socket,
slab slot and `udp.active_flows` count until some *other* flow's deadline
happens to move the minimum. The cost of the rule is one extra wheel wakeup per
early-fired expiry, which is the right trade: a wheel entry is cheap, a flow
that never dies is not.

An expiry that closes **several** flows at once now also emits an intermediate
`ArmTimer` per `close_flow` whose recomputed minimum differs from the last
(two flows due together plus a later third emit two where HEAD emitted one).
`drain_outputs` is synchronous and `arm_timer` cancels before it arms, so these
coalesce into wheel insert/cancel churn inside the one drain and never reach the
event loop as extra wakeups.
(`early_expiry_that_finds_nothing_due_still_rearms` and
`repeated_early_expiries_each_rearm`, `manager.rs`;
`an_early_wheel_fire_still_evicts_the_idle_flow`, `udp.rs`, drives the real
wheel end to end on a simulated clock — `Timer::set_timeout_from` and
`Timer::poll_at` in `timer.rs`, `UdpListenerSession::timeout_at` in `udp.rs` —
so host load cannot move the arming or the early fire past the deadline.)

Every close path emits `FlowEvicted` then `CloseFlow` (`UdpManager::close_flow`,
`manager.rs`); the shell's `on_close_flow` (`udp.rs`) closes the
upstream socket, drops the token maps, frees the slab slot and decrements
`udp.active_flows` **exactly once**. It then writes one `info` line, `flow closed: `
followed by the reason (`idle`, `responses reached`, `requests reached`, `drain`,
`aborted`, `displaced`: `CloseReason::as_str`, `flow.rs`), which it reads from
`UdpManager::last_close_reason` (`manager.rs`). `abort_flow` / `close_all` reuse the same
path, so the gauge cannot leak on listener remove / deactivate / soft-stop
(`UdpProxy::remove_listener` / `give_back_listener` / `notify`'s stop arms, `udp.rs`,
all through `close_all_flows`). Idempotent:
a missing or already-`Closing` flow is a no-op — no double-evict, no underflow.

---

## 8. PROXY Protocol v2 (DGRAM)

Sōzu defines PPv2-over-UDP — **no reference proxy ships it**
(the module doc of `proxy_protocol.rs`). The v2 spec carries a DGRAM encoding: the
version+command byte (offset 12) is `0x21` and the family+transport byte
(offset 13) is `0x12` for UDP-over-IPv4 / `0x22` for UDP-over-IPv6 (low nibble
`0x2` = DGRAM, vs `0x1` = STREAM used by the TCP serializer)
(the module doc and the `PP2_SIGNATURE` and byte constants of `proxy_protocol.rs`).

`dgram_header(client, destination)` (`proxy_protocol.rs`) builds the header with
the **real (pre-NAT) client** as the PPv2 source and the **address the client
contacted** as the destination, as the spec defines it and as the TCP serializer
does (`SendProxyProtocol::back_writable` in
`crates/proto/src/protocol/proxy_protocol/send.rs`). The backend the datagram is
forwarded to never appears in the header. `prepend_dgram_header`
(`proxy_protocol.rs`) splices it in front of the owned payload. A mixed-family
pair falls back to an `AF_UNSPEC` zero-length block per the spec (the mixed-family
arm of `dgram_header`), which costs the backend the client address. The datapath
never produces one: a datagram's source and the socket it arrived on share a
family, and `announced_destination` keeps that family when it answers the
listener's `public_address`.

The destination reaches the core per datagram, as `ManagerInput::ClientDatagram`'s
`dst` (`mod.rs`), and `UdpManager::forward_admission_datagram` and
`UdpManager::forward_on_existing_flow` (`manager.rs`) pass it to
`prepend_dgram_header`, so both modes below carry it. The shell
(`UdpListenerSession::ingest_client`, `crates/proto/src/udp.rs`) fills it with
`announced_destination`
(`crates/proto/src/protocol/proxy_protocol/header.rs`), which the TCP `send` state
shares: the listener's `public_address` when it is set and of the client's family,
otherwise `UdpListener::local_address`, the bound address read once from
`local_addr()` when `UdpListener::activate` registers the socket. An IPv4
`public_address` is announced to the IPv4 clients of a dual-stack `[::]` socket in
its IPv4-mapped form, as their own address is. It is computed for each datagram, so
a patched `public_address` reaches the flows already open when
`proxy_protocol_every_datagram` is set, and new flows only when it is not.

**Wildcard binds.** A listener bound to `0.0.0.0` or `::` has no single address
the client contacted, and Sōzu does not read the datagram's real destination
from the packet (`IP_PKTINFO` / `IPV6_RECVPKTINFO` ancillary data on
`recvmsg(2)`). Without a `public_address`, the PPv2 destination of such a listener
is the bound address as it is: the right port, an unspecified IP (`0.0.0.0` /
`::`). Set `public_address`, or bind the listener to the address clients reach,
when the backend needs the destination IP. The
return path has the matching limitation: `send_to` on a wildcard socket lets the
kernel choose the reply's source address.

Policy is per-cluster: `send_proxy_protocol` gates it; `proxy_protocol_every_datagram`
chooses **first-datagram-only** (default) vs **every-datagram**. `UdpFlow::take_proxy_protocol`
(`flow.rs`) consumes the first-datagram bookkeeping (`first_upstream_pending`,
`flow.rs`) so the prefix is applied exactly once when first-only. The prefix
is applied in the **core**, so the shell writes `Transmit::payload` verbatim
(`mod.rs`); metric byte counts exclude the prefix (`MetricEvent::DatagramIn`
carries the payload length, `mod.rs`). Byte-exact tests: the `tests` module of
`proxy_protocol.rs`.

---

## 9. Load Balancing

Selection is **performed by the core**, from a view the shell lends it. On a
new flow `UdpManager::on_client_datagram` computes an affinity `key` from the
client source IP, plus its port when `affinity_with_port` is set
(`affinity_hash`, `manager.rs`) and calls `BackendSource::select`
(`mod.rs`) on the `backends` view that arrived with the datagram; the shell's
view is `BackendMap`, whose impl (`backends.rs`) calls
`BackendMap::backend_from_cluster_id_with_key`. No backend available →
`Drop(NoBackend)` before any slot is allocated. The view is borrowed for that
one admission and never retained (#1340, Question 6), which is what lets the
simulator substitute its own backend set.

A single `key: Option<u64>` threaded through the LB trait selects the algorithm
per cluster:

- **Round-robin (the default)** — rotates over the backends and ignores the key.
- **HRW / rendezvous (opt-in, recommended for UDP)** — health-aware
  highest-random-weight; stable under backend-set churn.
- **Maglev (opt-in)** — lookup table rebuilt **only on backend-set change**,
  never per datagram (a per-packet rebuild was a DoS amplifier caught in review
  — see the PR description and `CHANGELOG.md`).
- **Random, least loaded, power of two (opt-in)** — accepted too, and they ignore
  the key. The last two weigh the flows open on each backend.

**The flows open on a backend are counted by the shell**, in
`Backend::active_flows` (`crates/proto/src/backends.rs`), for the selections that
read a load: `BackendMap::backend_from_cluster_id_with_key` selects in
`RequestUnit::Flow` (`crates/proto/src/load_balancing.rs`), where every load metric
reads that count plus the connections the backend carries for TCP and HTTP. The
count stays apart from `Backend::active_connections`, so a flow neither uses up
`max_connections` nor weighs in the selection of a TCP or HTTP backend.
`UdpListenerSession::on_open_upstream` counts a flow once its upstream socket is
registered and keeps the backend in `flow_backends`; `on_close_flow` takes it off
the backend it finds there. `UdpListenerSession::check_flow_backends` holds, after
each drain, that the counted flows are exactly those with an upstream socket.

The entry is the backend, not its id, because a flow outlives the removal of its
backend. A backend added again under the same id is another one, which starts at
zero and is not charged for the end of the old flows
(`a_removed_backend_is_announced_free_when_its_last_flow_ends`). It also keeps
the removed backend alive until its last flow ends, which is when
`Drop for Backend` sends `REMOVED_BACKEND_HAS_NO_CONNECTIONS`.

Health-aware selection skips unhealthy backends but **fails open**: if every
backend reads unhealthy, selection routes over the full set rather than
black-holing (the module doc of `crates/proto/src/udp/health.rs`).

---

## 10. Health Checks

UDP has no reliable liveness signal, so health is bound to the **endpoint**, not
the listener (the module doc of `crates/proto/src/udp/health.rs`, MASTER-PLAN §7):

- **Primary — companion TCP probe**: non-blocking mio TCP `connect` to a
  configurable `tcp_port` (default = the data port). Established ⇒ healthy;
  refused/timeout ⇒ unhealthy. Industry-standard (IPVS/Keepalived, HAProxy
  `check port`, Envoy, nginx). A *hint*, not proof of UDP reachability.
- **Secondary — app UDP probe**: send a payload, expect any reply within a
  timeout; silence ⇒ unhealthy.

Results feed `Backend::health` through rise/fall hysteresis
(`HealthState`), steering only **new** selections — a flow already pinned to a
now-unhealthy backend stays until idle-timeout (the flow table pins it). A verdict that
changes is an event, as for the other probes (`push_health_event`,
`crates/proto/src/backends.rs`). Probes
run **non-blocking in the event loop** (`UdpProxy::health_poll` `udp.rs`,
called once per event-loop turn by `Worker::turn`, `crates/proto/src/server.rs`; `health_owns_token`/`health_ready` route readiness,
`udp.rs`, `Worker::ready`'s UDP health arm, `crates/proto/src/server.rs`). No background threads — consistent with the
single-threaded worker model. The per-turn call borrows the proxy's `Registry`
and allocates no descriptor: cloning it there cost an `fcntl(F_DUPFD_CLOEXEC)`
and a `close` on every event-loop turn, and skipped probing outright when the
worker was out of descriptors (`EMFILE`).

The prober outlives an `AddCluster`. `UdpProxy::apply_cluster` (`crates/proto/src/udp.rs`)
re-arms it from `udp_health_settings` (`crates/proto/src/udp.rs`) and only replaces its
settings, and the verdict it wrote into the shared `Backend::health` stays. The
health of a UDP cluster usually comes from its `udp.health` block alone. It may
carry a `health_check` too; without one, `Worker::add_cluster`
(`crates/proto/src/server.rs`) clears the cluster's HTTP/TCP health check on every
`AddCluster`, and clearing it resets the backends' health, since no probe would
mark a backend UP again. That premise is false while a prober is armed:
`Worker::add_cluster` records the answer of `udp_health_settings` with
`BackendMap::set_udp_health_prober` (`crates/proto/src/backends.rs`) first, and
`BackendMap::reset_cluster_health` leaves the state of such a cluster alone. A
backend the prober marked DOWN, such as by a reload that re-sends the cluster,
stays DOWN until `rise` successful probes mark it UP, whichever way the HTTP/TCP
health check goes away (an `AddCluster`, a `RemoveHealthCheck`, the abort of a
protected change). A cluster with no
`udp.health` block, or with `mode = HEALTH_OFF`, has no prober and is reset as
before.

---

## 11. Control Plane: Config, Hot-Reconfig, SCM, Upgrade

Worker requests reach UDP via `UdpProxy::notify` (`udp.rs`), routed from
`Worker::notify_proxys` (`crates/proto/src/server.rs`). The relevant edges:

- **Add / activate listener**: `UdpProxy::add_listener` (`udp.rs`) →
  `notify_add_udp_listener` (`crates/proto/src/server.rs`); `UdpProxy::activate_listener` (`udp.rs`)
  then `UdpProxy::build_session` (`udp.rs`) — UDP replaces the accept/create-session
  step with a single long-lived `UdpListenerSession` per listener
  (`notify_activate_listener`'s UDP arm, `crates/proto/src/server.rs`).
  That install happens once per *activation*, not once per request: `activate`
  short-circuits on the listener's own `active` flag and answers with the same
  token for a listener that is already up, and `ConfigState` accepts the repeat
  and replays one `ActivateListener` per active listener, so the server arm calls
  `build_session` only when `UdpProxy::has_listener_session` says none is
  installed. Rebuilding on a repeat would displace the live session while the
  proxy kept the shared `UdpManager` and its flow table, leaving every in-flight
  flow unforwardable and its upstream slab slot unreleasable.
  The activation is all or nothing. `activate_listener` has bound (or adopted)
  and registered the socket by the time `build_session` runs, and the answer to
  the control plane is a failure when the session cannot be built
  (`Registry::try_clone` answers `EMFILE` once the worker is out of descriptors)
  or installed (the listener's reserved slab slot is missing, an invariant
  break). The worker's own state is rolled back to inactive on that answer, so
  the arm also takes the activation back through `UdpProxy::abandon_activation`
  (`udp.rs`): the same teardown as a deactivation (`give_back_listener`, so a
  session that was built and never reached the slab goes too) and the socket
  deregistered. A socket the listener bound for this activation is then
  **closed**, which is the state before the request: nothing stays bound, so
  the worker takes no share of the address's datagrams, and a retried
  activation binds again. An inherited socket is **parked** instead
  (`UdpListener::parked_socket`, told apart by `UdpListener::socket_inherited`),
  as a failed registration parks it, because it has already left the SCM table
  and closing it would lose the descriptor and the datagrams queued on it
  (sozu#1342). A parked socket is still bound: datagrams keep queueing on it,
  and under `SO_REUSEPORT` it keeps its share of the address, until a retried
  activation takes it back or `RemoveListener` drops it, and
  `DeactivateListener` answers `UnactivatedListener` meanwhile. A listener left
  active would instead keep a registered socket that no session reads, with
  the worker and the control plane disagreeing about it, until a retried
  activation that nothing forces.
- **Front add/remove**: `UdpProxy::add_udp_front` (`udp.rs`) / `UdpProxy::remove_udp_front`
  (`udp.rs`). A removal gives the manager a `ClusterConfig` without a cluster, so
  no new flow is admitted (`DropReason::NoBackend`). The live flows keep their
  backend and their contract, both ways, until they end:
  `UdpManager::on_client_datagram` asks for the cluster behind the flow lookup.
- **Cluster knobs**: `UdpProxy::apply_cluster` (`udp.rs`) → `apply_udp_knobs`
  (`udp.rs`) fold the `UdpClusterConfig` proto into the core `ClusterConfig`,
  delivered as `ConfigEvent::SetCluster` (`mod.rs`). A mid-flow reconfig
  applies to **new** flows only — existing flows keep the config captured at
  admission (`UdpFlow::config`, `flow.rs`; the
  `reconfig_midflow_preserves_existing_flow_contract` test, `manager.rs`), so a
  live flow's teardown contract and affinity are stable.
- **Listener update**: `UdpProxy::update_listener` (`udp.rs`) keeps three things in
  agreement — the listener config, the manager (`SetMaxFlows` / `SetMaxRxDatagramSize`),
  and the session's `recv_buf`, which is re-sized via `resize_recv_buf`
  (`udp.rs`, called at `UdpProxy::update_listener`, `udp.rs`) so `recv_from` cannot truncate after a
  size bump.
- **SCM fd hand-off across re-exec**: `give_back_listeners` / `give_back_listener`
  (`udp.rs`) return the raw `UdpSocket`; the hand-off is fd-type-agnostic
  (only `UdpSocket::from_raw_fd` on the receiving side is UDP-specific). The
  re-exec'd worker adopts the passed fd and rebuilds its session. `Server::new`
  (`crates/proto/src/server.rs`) takes the SCM listeners **before** it applies the initial
  state, which is what makes the adoption happen: that state carries one
  `ActivateListener` per active listener, and until 2026-09-20 it ran first, so
  `UdpListener::activate` took the `udp_bind` branch — succeeding only because of
  `SO_REUSEPORT` — and the inherited descriptor, with everything already queued in
  its receive buffer, was dropped unused (sozu#1342). `Worker::notify_activate_listener`
  additionally asks `UdpProxy::inherited_socket_fate` (`udp.rs`) before
  `Listeners::get_udp` (`crates/command/src/scm_socket.rs`), so a descriptor leaves the SCM
  table only when a listener will actually take it. With no listener yet at the
  address it stays in the table for a later `AddListener` + `ActivateListener`.
  With one already active it is closed deliberately instead of by a dropped
  wrapper — a deliberate trade, not an impossibility: a deactivate plus
  reactivate would adopt it, but its queued datagrams decay while an unaccepted
  socket in the address's `SO_REUSEPORT` group is expected to go on taking a
  share of new datagrams for as long as it stays open. That expectation follows
  from `SO_REUSEPORT` load-balancing semantics; nothing here measures it.
  `give_back_listeners` keeps each listener's session installed: a worker that
  gave its sockets back and goes on running (an aborted upgrade, for instance)
  can be sent a later `ActivateListener`, which binds a fresh socket that the
  retained session reaches through the shared listener. It does discard the
  session's client-return write queue: the WRITABLE interest that queue waits on belongs to
  the socket leaving, `UdpListener::activate` registers the fresh one `READABLE`
  only, and a datagram left in the queue would divert every later reply into it
  with nothing to drain it. Each discarded datagram is counted once in
  `udp.datagrams.dropped` and as `udp.datagrams.dropped.unknown_flow`, the egress
  counter for a socket that is gone (`UdpListenerSession::discard_client_queue`,
  `udp.rs`).
- **Hot-upgrade resets flows.** Only the **listener fd** is handed off — flow
  state is **not** migrated (`UdpProxy::give_back_listener`'s `close_all_flows` on
  hand-off, `udp.rs`). In-flight flows reset on upgrade. This is a deliberate
  phase-1 limitation and the key difference from a kernel conntrack, which would
  survive. Adopting the inherited fd preserves only what the kernel holds on it,
  i.e. datagrams already queued in its receive buffer; it migrates no flow state
  and does not change this limitation.

---

## 12. Hardening Notes

The UDP datapath is a security-sensitive surface: UDP is an amplification / DoS
vector with no backpressure and a trivially spoofable source address. These
rules are load-bearing and follow the repo `CLAUDE.md` no-panic-on-network-input
model.

1. **Silence is a virtue — drop before you allocate.** Unknown / empty /
   oversized / no-cluster / over-cap datagrams are dropped + metered **before**
   any flow, buffer, or socket is allocated (`UdpManager::on_client_datagram`,
   `manager.rs`). Each early return pair-asserts `flows.len()` is
   unchanged (the `flows_before_admit` snapshot in the same function). `DropReason` (`mod.rs`) carries the
   reason into `udp.datagrams.dropped`, counted once per drop from
   `MetricEvent::DatagramDropped`; the paired `Output::Drop` is not counted.
2. **Bounded flow table = bounded fds.** `max_flows` (`UdpManager::max_flows`, `manager.rs`;
   `effective_max_flows` `udp.rs`) defaults to ~70 % of the soft
   `RLIMIT_NOFILE`, and to no more than `max_connections`. Its slots in the
   shared slab are **not charged to the accept gate**
   (`SessionManager::insert_flow_slot`, `crates/proto/src/admission/sessions.rs`):
   anyone can open flows, from addresses that nothing proves, and they closed the
   gate to the clients of HTTP and TCP when they were. What HTTP, TCP and UDP
   still share is the file descriptors, which have to cover the `max_flows` of
   every UDP listener and the connections. At the cap, a new flow takes the slot of a flow
   that is not yet a conversation (`MetricEvent::FlowDisplaced`), and is
   **shed** only when every flow is one (`MetricEvent::FlowShed`, both emitted
   by `UdpManager::on_client_datagram`); a conversation is protected, a
   datagram that was never followed up is not (§3.1). This is the bounded
   analog of kernel conntrack-table exhaustion, and the same answer to it:
   conntrack drops an unassured entry to admit a new one before it drops the
   packet. A per-source limit
   (`max_connections_per_ip` / `max_connections_per_subnet`, step 5 of §3)
   keeps one source address or subnet from taking every slot.
3. **Bounded rx.** `max_rx_datagram_size` is clamped to `buffer_size`
   (`clamp_max_rx`, `udp.rs`); the `recv_buf` is sized `max_rx + 1`
   (`UdpListenerSession::new`'s `recv_buf` sizing, `udp.rs`) so an over-size datagram is detected (read longer than
   `max_rx`) and dropped as `Truncated` rather than silently cut.
4. **Bounded egress write queue.** A stalled backend cannot balloon memory: the
   per-flow upstream write queue (`WriteQueue`, `udp.rs`) has a small cap;
   past it the datagram is dropped (`udp.datagrams.dropped.wq_full`, the
   `WriteQueue` doc in `udp.rs`) — UDP is best-effort, the client retries. A
   queued datagram that then hits a hard send error (`ECONNREFUSED` from a
   pending ICMP error, say) is popped and counted as
   `udp.datagrams.dropped.send_error` by `WriteQueue::drain`, the same counter
   the immediate send paths move for that error. A queue whose socket is gone is
   discarded and each datagram in it counted as
   `udp.datagrams.dropped.unknown_flow`: the upstream queue of a flow that closes
   (`on_close_flow`), and the client-return queue of a listener that hands its
   socket over (the SCM fd hand-off note in §11) or stops (`close_all_flows`). So is
   a reply that finds no listener socket (`on_send_to_client`). Every loss on the way
   out goes through `count_egress_drops` (`udp.rs`), once, which moves the reason
   counter and `udp.datagrams.dropped`: the total is the sum of its seven reasons
   (`the_total_of_dropped_datagrams_is_the_sum_of_its_reasons`). Such a datagram
   is in `udp.datagrams.in` or `udp.datagrams.out` as well, since the core counts
   it there when it accepts it, before the send. Writable re-arm
   (`arm_upstream_writable` / `drain_upstream_queue`; client side
   `arm_client_writable` / `drain_client_queue`; all `udp.rs`) is the UDP analog
   of `signal_pending_write` on the edge-triggered loop.
5. **No busy-loop, no stale close, no lost wakeup.** Generation tokens + the
   strict-advance guard (§7, in `UdpManager::handle_timeout`) guarantee the timer always
   advances past a firing; consume-then-reschedule (§7) guarantees an expiry
   that closed nothing still re-arms, so an early wheel fire cannot strand a
   flow that nothing will ever reap.
6. **Gauge correctness on every path.** `udp.active_flows` is balanced on every
   close — idle, responses/requests reached, drain, soft/hard-stop, listener
   remove/deactivate, and upstream-open failure (`UdpManager::abort_flow`, `manager.rs`;
   `on_close_flow`, `udp.rs`). Gauge underflow is a correctness bug, not a
   rounding issue (repo `CLAUDE.md`). The flows counted on each backend (§9) are
   taken off on the same paths
   (`every_end_of_a_flow_takes_it_off_its_backend`).
7. **`EMFILE`/`ENFILE` → shed, never panic.** `udp_connect` errors bubble up
   (`socket.rs`); the shell aborts the just-admitted flow
   (`on_open_upstream` failure path, `udp.rs`) rather than panicking,
   freeing the slab slot it would otherwise pin for the idle timeout. A flow
   displaced for that newcomer (§3.1) is not brought back: its descriptor was
   closed first, which is also what makes the open unlikely to fail.
8. **Debug invariants everywhere.** `UdpManager::check_invariants` (`manager.rs`) runs
   as a post-condition after every public mutating method (the
   `debug_assert_invariants` call that ends `UdpManager::handle_input`); the
   deterministic simulator
   (`crates/testing/sim/tests/udp_simulation.rs`, the moonpool-driven `sozu-sim` crate) and the
   property tests (`prop_flow_invariants`, `manager.rs`) drive the core hard
   enough to trip any regression.
9. **Bounded pass = the rest of the worker goes on.** Nothing slows down whoever
   sends datagrams, so a drain that runs to `WouldBlock` has no end while they
   come faster than the worker forwards them, and the worker then serves no HTTP
   request, runs no timer and reads no order. One pass reads at most
   `DATAGRAMS_PER_PASS` datagrams from a socket (`udp.rs`). What it leaves there
   raises no edge, so the session notes the socket (`Unread`) and yields
   (`UdpListenerSession::yielded`): the worker polls its other sockets without
   waiting, then runs it again (`UdpListenerSession::read_on`), as it does an HTTP
   session that yielded (`Worker::resume_yielded_sessions`). The datagrams that
   come faster than that are dropped by the kernel, once the receive buffer of
   the socket is full: they are in no counter of Sōzu (`nstat UdpRcvbufErrors`).
   A listener whose ingress a handoff pauses forgets what it had left to read
   (`UdpProxy::pause_ingress`): the worker that takes the socket over reads it.
   No flow of the listener is judged while a socket is noted, since the datagram that
   puts its deadline off may be among those left (`Unread::read_until`). With clients
   that never let the worker catch up, a flow is judged all the same a second after it was
   due (`turn::HEARS_AT_MOST`), of which one turn counts for half at most.

---

## 13. What a Datagram Costs

Read from the code on 2026-09-28, so these are counts of calls in the source,
except the new-flow row, which was also traced with `intentrace -p` on a release
worker. The other UDP change the hot-path work measured is §10's:
`UdpProxy::health_poll` no longer clones the registry on every event-loop turn,
which removed an `fcntl` and a `close` per turn from every worker, UDP cluster
or not (`doc/hot_path_zero_copy.md` §3.10).

| Event | System calls | Allocations |
|---|---|---|
| client datagram, known flow | one `recvfrom(2)` (`ingest_client`), one `send(2)` on the flow's connected socket (`on_send_to_backend`) | one owned copy of the payload into `Transmit::payload` (`UdpManager::forward_on_existing_flow`), plus the PPv2 prefix on the datagrams that carry one |
| backend reply | one `recv(2)` (`ingest_upstream`), one `sendto(2)` on the listener socket (`on_send_to_client`) | one owned copy into `Transmit::payload` (`UdpManager::on_backend_datagram`) |
| end of a readiness burst | one more `recvfrom` / `recv` that answers `EAGAIN` | none |
| burst longer than `DATAGRAMS_PER_PASS` | one `epoll_wait` that does not wait, for each pass | none |
| new flow | `udp_connect` (`crates/proto/src/socket.rs`): `socket(2)` with `SOCK_NONBLOCK \| SOCK_CLOEXEC`, `bind(2)`, `connect(2)`; then `epoll_ctl(EPOLL_CTL_ADD)` (`on_open_upstream`). Four calls on a Linux release build, measured (nine before: two `fcntl(2)` set `O_NONBLOCK`, and an `fcntl`, a `getsockname(2)` and a `getpeername(2)` fed post-condition checks). Those three queries now run only with `debug_assertions`; other platforms keep the `set_nonblocking` pair. UDP health probes pay the same `udp_connect` | the flow's slab slot and its shell-side map entries |
| closed flow | `epoll_ctl(EPOLL_CTL_DEL)` and `close(2)` (`on_close_flow`) | none |
| send buffer full | the datagram joins a bounded `WriteQueue` and the socket is re-registered for WRITABLE (`epoll_ctl(EPOLL_CTL_MOD)`) | the queued copy |

Two of these differ from the TCP-based paths on purpose. The `EAGAIN` read
stays: the short-read stop that removed it on stream sockets
(`doc/lifetime_of_a_session.md` §2.2) has no datagram equivalent, since a
datagram smaller than the buffer says nothing about the next one. And a closing
flow keeps its `EPOLL_CTL_DEL`: that argument was made for HTTP and HTTPS
session sockets only, and it was not re-examined for the upstream sockets here.

**None of these rows grows with the table.** In the core, a forwarded datagram
or a reply is a table lookup, a refresh of the flow's deadline and its move in
the deadline index (§7), which is logarithmic in the number of flows; a new
flow adds an entry and a closed one removes its own. In a full table a new flow
also searches the index for the one it displaces, past the conversations that
time out before it (§3.1). The index is a
`BTreeSet`, so on top of the allocations above a datagram that moves a deadline
pays for a tree node now and then, when a leaf splits or two merge, and not
on every datagram. `UdpManager::reschedule` used to recompute the earliest
deadline with a pass over the slab after every forwarded datagram and every
close, which made each of them cost as much as the table was large, and a
table that fell due in one tick of the wheel cost the square of its size.
`crates/lib/benches/udp_flow_table.rs` measures both: on the machine that ran it, a
client datagram on a known flow took 0.2 µs, 0.4 µs and 1 µs on tables of
500, 10 000 and 100 000 flows, where the pass took 1.7 µs, 37 µs and 0.8 ms;
filling a table of 100 000 flows and expiring it took 0.12 s, where the fill
alone took 41 s and the expiry 55 s.
A debug build is another matter: `UdpManager::check_invariants` walks the
table after every input, which is why no test can hold this.

---

## 14. Cross-References

- `crates/proto/src/protocol/udp/mod.rs` — the `ManagerInput`/`Output` contract, `FlowKey`,
  `ClusterConfig`, `MetricEvent`, `DropReason`.
- `crates/proto/src/protocol/udp/{manager,flow}.rs` — the pure core.
- `crates/proto/src/protocol/udp/proxy_protocol.rs` — the PPv2 DGRAM header builder.
- `crates/proto/src/udp.rs` (+ `crates/proto/src/udp/health.rs`) — the I/O shell, event-loop
  wiring, health checks.
- `crates/proto/src/socket.rs` — `udp_bind` / `udp_connect`.
- `crates/proto/src/server.rs` — generic-readiness integration, SCM activate, health drive.
- `doc/udp_simulation.md` — the FoundationDB/VOPR-style deterministic simulator
  for the core.
- `doc/configure.md` — operator-facing UDP listener / cluster / health config and
  the `udp.*` metrics.
- `doc/architecture.md` §"UDP" — the one-listener-many-flows summary.
- `crates/proto/src/protocol/mux/LIFECYCLE.md` — the H2 `Connection`/`Context` split this
  two-level design mirrors.
