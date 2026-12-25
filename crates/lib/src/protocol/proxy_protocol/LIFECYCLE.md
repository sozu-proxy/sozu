# PROXY Protocol — Session Workflow

Reference document for maintainers of `crates/lib/src/protocol/proxy_protocol/`.
Companion to `crates/lib/src/protocol/mux/LIFECYCLE.md` (the downstream H1/H2
datapath) and `crates/lib/src/protocol/kawa_h1/LIFECYCLE.md` (the H1 vocabulary it
builds on).

Every claim is anchored to code. Where the prose names an item — a function, a
method, a struct, an enum — the anchor is that item plus its file, with no line
number, because a line number does not survive an edit above it. A `file.rs:LINE`
or `file.rs:LINE-LINE` anchor is kept only where the claim is about a specific
statement or branch inside an item; those were refreshed against `main` at
`0cb1e2a7` on 2026-09-20.

---

## 1. Wire Format Reminder

The PROXY protocol prepends a fixed metadata block to a TCP connection so the
inner protocol (H1 / H2 / TLS / TCP-passthrough) sees the original client
address even after the connection traversed an upstream load balancer.

Two wire versions exist:

- **v1** is text-only. Lines have the shape
  `PROXY TCP4 src_ip dst_ip src_port dst_port\r\n` (or `TCP6` /
  `UNKNOWN\r\n`). See `HeaderV1` (`crates/lib/src/protocol/proxy_protocol/header.rs`)
  and the comment at `header.rs:47` flagging that **v1 is never used inside
  Sōzu** — only v2 is parsed or emitted on the wire. The v1 serializer
  (`HeaderV1::into_bytes`, `header.rs`) survives as dead weight pending the
  documented removal.
- **v2** is binary. The wire frame is a 12-byte signature
  (`0x0D 0x0A 0x0D 0x0A 0x00 0x0D 0x0A 0x51 0x55 0x49 0x54 0x0A`, see
  `HeaderV2::into_bytes`) followed by version+command, family, address-block
  length (big-endian `u16`), and the address block. `HeaderV2`
  (`header.rs`) carries the parsed shape; `HeaderV2::into_bytes`
  (`header.rs`) emits it.

The parser accepts three address families, which `ProxyAddr` (`header.rs`)
models as `Ipv4Addr`, `Ipv6Addr` and `AfUnspec`, a header that carries no
address. Any other family, AF_UNIX included, is a parse error: the connection is
closed and `proxy_protocol.errors` counts it, or
`tcp.sni_preread.rejected.proxy_header_invalid` when the TCP SNI preread reads the
header. `ProxyAddr::UnixAddr` (108 bytes per side) can only be serialised, and
Sōzu never sends one.

The v2 parser lives in `crates/lib/src/protocol/proxy_protocol/parser.rs`; the
public entry point is `parse_v2_header` (`parser.rs`). It uses `nom` and
returns either a complete `HeaderV2`, an `Incomplete` request for more
bytes, or a parse error.

**`LOCAL` headers carry no attributable address.** The command nibble
distinguishes `PROXY` (`0x21`) from `LOCAL` (`0x20`); per the HAProxy PROXY
protocol specification §2.2 a `LOCAL` header describes a connection the
upstream proxy originated itself — typically a health check — and its address
block must be discarded in favour of the real socket endpoints. The wire format
does **not** require a `LOCAL` header to declare `AF_UNSPEC`: only HAProxy's own
emitter pairs the two, and a crafted peer may send `LOCAL` with a fully
populated `AF_INET` / `AF_INET6` block. `parse_v2_header` therefore parses that
block (so a malformed or unknown family is still rejected, and the declared
length still delimits the header) and then yields `ProxyAddr::AfUnspec` for it.
Discarding at the parse boundary is what makes the fallback in the four
TCP-side consumers — `expect.rs`, `relay.rs`, `crates/lib/src/protocol/tcp_preread/mod.rs`, and
`TcpSession::effective_session_address` (`crates/lib/src/tcp.rs`), which reads
`ExpectProxyProtocol::addresses` / `RelayProxyProtocol::addresses` directly
rather than through `into_pipe`, all of which attribute `ProxyAddr::source()`
to the client — hold: none of them reads `command` or `family`, and none
re-serializes the parsed header. The `family` byte is still reported as it was
read off the wire.

Those four are not the only consumers of the parsed pair, and the other two
do not fall back. `HttpSession::upgrade_expect` (`crates/lib/src/http.rs`) and
`HttpsSession::upgrade_expect` (`crates/lib/src/https.rs`) each need a source
**and** a destination to build the downstream session; `ProxyAddr::AfUnspec`
returns `None` from both accessors (`ProxyAddr::source` /
`ProxyAddr::destination` in `header.rs`), so the upgrade is
refused and `HttpSession::upgrade` reports `SessionIsToBeClosed`
(`crates/lib/src/http.rs`). An HTTP or HTTPS session that presents a `LOCAL` header is closed here, not
re-attributed to `peer_addr`. That is unchanged for the `AF_UNSPEC` block
HAProxy actually pairs with `LOCAL` — those sessions already closed — and is
the intended outcome for a forged populated block.

---

## 2. Three Roles, Three SessionStates

`crates/lib/src/protocol/proxy_protocol/mod.rs` exposes three sibling
`SessionState`s, one per role in the data path:

| Role     | Module         | Front interest at boot | Back interest at boot | When used                                                                                |
|----------|----------------|------------------------|-----------------------|------------------------------------------------------------------------------------------|
| `expect` | `expect.rs`    | `READABLE\|HUP\|ERROR` | n/a                   | Server-side ingress: the upstream LB sent us a v2 header; consume it, capture peer pair, transition to `Pipe`. |
| `relay`  | `relay.rs`     | `READABLE\|HUP\|ERROR` | `HUP\|ERROR`          | Forward an inbound v2 header verbatim onto a freshly opened backend socket.              |
| `send`   | `send.rs`      | `HUP\|ERROR`           | `HUP\|ERROR`          | Synthesise a v2 header describing the original client and emit it on the backend socket. |

All three carry a per-connection ULID (`request_id`) used by the log
context macros (`log_context!` in each module: `expect.rs`,
`relay.rs`, `send.rs`) so a session is grep-correlatable across the
PROXY phase and the downstream protocol.

None of them needs a socket. Each takes its connections as any `Transport`
(`crates/lib/src/transport.rs`), which is what an accepted `TcpStream` is and what a
connection held in memory can be, so a test or a simulator decides where a
header is cut (`a_header_read_in_memory_leaves_the_payload_unread`,
`a_header_relayed_in_memory_leaves_the_payload_for_the_pipe`,
`a_connection_held_in_memory_is_announced_in_small_writes`).

A fourth piece sits in front of them and is not a `SessionState`:
`ProxySourceGate` (`crates/lib/src/protocol/proxy_protocol/source.rs`), the
accept-time filter of a listener that names its
`proxy_protocol_trusted_sources`. Each listener holds one, and its accept
path — `HttpListener::accept` (`crates/lib/src/http.rs`), `HttpsListener::accept`
(`crates/lib/src/https.rs`), `TcpProxy::accept` (`crates/lib/src/tcp.rs`) — asks
`ProxySourceGate::admits` for every connection `accept(2)` returns. A
connection from a peer outside the list goes to `ProxySourceGate::refuse` and
the loop takes the next one, so none of the three states above is ever built
for it. See §4, rule 7.

### 2.1 `ExpectProxyProtocol`

- Type: `ExpectProxyProtocol<Front: Transport>` (`expect.rs`).
- Buffer: `frontend_buffer: [u8; 232]`, the longest v2 header Sōzu accepts. An
  IPv6 header takes 52 bytes, and the rest leaves room for TLVs. It is
  hard-bounded to defend against a malicious peer that opens TCP and never
  finishes the header.
- Entry point: `ExpectProxyProtocol::readable` (`expect.rs`).
  - `read_target` starts at the fixed 16-byte v2 prelude. Once the parser has
    validated that prelude and reports the address block incomplete, bytes
    14-15 set the exact target to `16 + len`. The socket read never extends
    beyond that target, so application payload coalesced after a short header
    stays available to TCP, HTTP or HTTPS after the expect upgrade.
  - A 0-byte read with `index == 0` closes the session
    immediately; this is the standard HAProxy bare-TCP healthcheck pattern
    (SYN/ACK/FIN with no `send-proxy`). Closing fast avoids zombie sessions
    sitting on `request_timeout` (default 10 s) and consuming the
    `nb_connections` quota.
  - A target above 232 is rejected immediately after the prelude, before
    another read. If the parser is still `Incomplete` at the declared target,
    the header is malformed. Both cases increment `proxy_protocol.errors` and
    close.
  - `readable` never removes READABLE from the frontend interest, not even
    when a 232-byte header fills the buffer: `HttpsSession::upgrade_expect`
    (`crates/lib/src/https.rs`) copies the whole readiness, interest included, into
    the TLS handshake, which would otherwise never read the ClientHello.
  - A successful parse stores the `ProxyAddr` into `self.addresses` and returns
    `SessionResult::Upgrade`; the proxy then swaps the session for a `Pipe` via
    `ExpectProxyProtocol::into_pipe` (`expect.rs`), which prefers
    `ProxyAddr::source()` and falls back to the front socket's `peer_addr` when
    it is `AfUnspec` — including for every `LOCAL` header (§1).
  - The pipe `into_pipe` builds carries no frontend timer (`None`). `into_pipe`
    is only the TCP listener's upgrade, and a `TcpSession` keeps its one
    frontend deadline in `TcpSession::container_frontend_timeout`, which it
    resets before every `Pipe::readable` and `Pipe::backend_readable` it
    dispatches. The `ExpectProxyProtocol` a `TcpSession` creates therefore holds
    an empty `TimeoutContainer` (`TimeoutContainer::new_empty`), never a clone
    of the session's. A clone shares the wheel handle and not the entry the
    handle names: a reset only the session performs leaves the clone's entry
    behind, the clone's next reset fails and arms a second entry under the same
    token, and whichever of the two fires second is delivered to the session
    that has inherited the slab key. HTTP and HTTPS are unaffected: their
    `ExpectProxyProtocol` owns the only container and moves it on to the
    stage it upgrades to.
    The regression guard is
    `expect_proxy_pipe_leaves_no_orphan_frontend_timer_after_a_timeout`
    (`crates/lib/src/tcp.rs`).
- HUP is honoured only after the readable bytes are drained. A client
  that half-closes right behind its header and payload can deliver all of
  it as ONE `READABLE | HUP` event (Linux coalesces `EPOLLIN |
  EPOLLRDHUP`), so closing on HUP first would discard a complete header
  ([#1823](https://github.com/sozu-proxy/sozu/issues/1823)). On TCP,
  `TcpSession::ready_inner` (`crates/lib/src/tcp.rs`) calls `readable` while
  READABLE and HUP are both set, before its frontend-HUP check; on HTTP and
  HTTPS, `SessionState::ready` for `ExpectProxyProtocol` (`expect.rs`)
  closes on HUP only once READABLE is gone. A parsed header still upgrades
  and hands HUP on to the next stage (`Pipe::frontend_hup` keeps the session
  while unread or buffered request bytes remain; what the pipe forwards is
  whatever `readable` did not consume as header); an empty or truncated
  header ends with READABLE cleared by the zero-byte read and closes, so a
  bare-TCP healthcheck or a dead client never dials a backend.

### 2.2 `RelayProxyProtocol`

- Type: `RelayProxyProtocol<S: Transport>` (`relay.rs`), `S` on both sides.
- Used when Sōzu sits between two PROXY-aware peers: read the inbound
  header, then write those exact bytes (and only those bytes) to the
  backend before any user-payload byte.
- The backend is dialed once the header is parsed, never before. The dial
  charges the per-(cluster, source-IP/subnet) slot
  (`max_connections_per_ip`, `max_connections_per_subnet`) and derives the
  affinity key of `HRW`, `MAGLEV` and shuffle sharding from
  `TcpSession::effective_session_address`, whose relay arm reads
  `RelayProxyProtocol::addresses` and otherwise falls back to the accepted
  peer, which is the upstream load balancer. A dial that ran before the first
  header byte would therefore admit and pin every client behind one load
  balancer as that load balancer, and nothing re-keys the slot afterwards.
  `TcpSession::attempt_backend_connect_if_needed` skips a relay session whose
  `header_size` is still `None`; the attempt that follows the `readable()` call
  dials in the pass that parses the header (the dispatch loop's, or the pre-HUP
  drain's in `TcpSession::ready_inner` when the header arrives together with the
  client's FIN). A header that never completes costs no backend connection. A
  `LOCAL` header names no source (`ProxyAddr::AfUnspec`), so that session is
  charged to the peer address, as for `expect`. The regression guard is
  `a_relay_proxy_protocol_session_is_charged_to_the_header_source_not_the_lb_peer`
  (`crates/lib/src/tcp.rs`).
- Entry points: `RelayProxyProtocol::readable` (`relay.rs`) feeds the parser; on a complete
  parse it flips `frontend_readiness.interest` to drop READABLE and arms
  the backend WRITABLE bit. It then records
  `header_size` and consumes **nothing**: those buffered bytes are the only
  copy of the header, since this state never re-serializes `addresses`.
  `RelayProxyProtocol::back_writable` (`relay.rs`) drains exactly the first `header_size`
  bytes of `frontend_buffer` onto the backend socket and returns
  `SessionResult::Upgrade` once the cursor reaches them.
- A header the v2 parser rejects outright (a bad signature, an unsupported
  address family) closes the session and increments `proxy_protocol.errors`,
  exactly as `ExpectProxyProtocol::readable` does for the same input.
- A parser `Incomplete` means "keep reading" only while declared bytes are
  still missing. `parse_v2_header` hands the family parser exactly `len`
  address bytes, so once the 16-byte fixed part and those `len` bytes are all
  buffered, no later byte can change the verdict: an `Incomplete` at that point
  (an `AF_INET6` header declaring 16 address bytes, an `AF_INET` header
  declaring none) is a malformed header. `RelayProxyProtocol::readable` closes
  it and increments `proxy_protocol.errors`, as `ExpectProxyProtocol::readable`
  does at its `read_target`; it does not wait for a timer.
- Anything the client pipelined into the same read stays in
  `frontend_buffer` for the pipe phase, and `RelayProxyProtocol::into_pipe` (`relay.rs`)
  hands that same `Checkout` to `Pipe::new`. Note where the surviving
  wake-up actually comes from: `Pipe::new`'s own
  `arm_inherited_buffer_writes` is immediately overwritten by the restored
  event words, so it is `into_pipe`'s `restore_readiness_events` — which
  restores both words and THEN re-runs that arm — that leaves the backend
  WRITABLE readiness set. Never replace it with a bare
  `pipe.backend_readiness.event = …` pair; `tcp.rs`'s
  `build_pipe_from_preread` and `upgrade_send` carry the same warning for
  the same reason. The relay must also never widen its write past the
  header tail, and never consume past what it forwarded — either would
  silently drop client payload.
- Three yield-instead-of-spin guards, all of the same class:
  - A zero-length **write** drops the backend WRITABLE event and breaks.
    Without it the loop spins: a connected non-blocking socket answers
    `write(&[])` with `Ok(0)` indefinitely, `cursor_header` never advances,
    and `MAX_LOOP_ITERATIONS` bounds only the outer `tcp.rs::ready_inner`
    dispatch loop, so the worker burns 100% CPU with its event loop
    starved.
  - A zero-length **read** in `readable` drops the frontend READABLE event,
    as `ExpectProxyProtocol::readable` does. `tcp_socket_read` returns
    `(0, SocketResult::Continue)` for an empty slice, which is what
    `space()` yields once the buffer is full, so without the guard a client
    that declares a large `len` and stalls has `ready_inner` re-enter until
    the outer bound trips.
  - `back_writable`'s `Err` arm distinguishes the retryable kinds.
    `WouldBlock` clears only the stale WRITABLE **event** and keeps the
    interest (as `send.rs::back_writable` does); `Interrupted` touches
    neither word so `ready_inner` retries under its own bound. Only a
    genuine error (`EPIPE`, `ECONNRESET`, ...) ends the session: it increments
    `proxy_protocol.errors` and returns `SessionResult::Close`, as
    `SendProxyProtocol::back_writable` does. Emptying both readiness words and
    returning `Continue` would park the session, because a later backend
    `HUP | ERROR` is OR-ed into `event` but `tcp.rs::ready_inner` acts on
    `interest & event`, which is empty on both sides. Clearing `interest` on
    backpressure would mean no later epoll edge is ever acted on, stranding a
    half-written header on the backend until the frontend timeout, and
    clearing the `event` on EINTR would strand it the same way — a signal
    is not a socket state change, so edge-triggered epoll owes no new edge
    for it. The `Interrupted` arm is defensive and unreachable in
    production: the backend socket comes from `mio::net::TcpStream::connect`
    (`Backend::try_connect`, `backends.rs`), so it is always non-blocking and its `send` answers
    EAGAIN, never EINTR. Exercising it takes a deliberately blocking
    socketpair — see
    `back_writable_keeps_its_readiness_when_a_signal_interrupts_the_write`
    (`relay.rs`).
- A frontend HUP waits for the upgrade once the header is parsed. A client
  that sends its header and request and half-closes can deliver them as ONE
  `READABLE | HUP` event, and the pass that parses the header also dials the
  backend and returns, so the HUP is still pending when the connect completes.
  Honouring it there would close the session in this state, before
  `RelayProxyProtocol::back_writable` has forwarded anything: the client's
  header and request are dropped and the backend sees a dialed connection
  closed with nothing written. `ready_inner` therefore reads the pending bytes
  first (as for `ExpectProxyProtocol`, §2.1), and `TcpSession::defers_frontend_hup`
  holds the HUP while `RelayProxyProtocol::header_size` is set. The bit stays in
  the readiness `event`, which `RelayProxyProtocol::into_pipe` hands to the
  pipe through `restore_readiness_events`, and `Pipe::frontend_hup` keeps the
  session alive while the buffered request remains. The dispatch loop masks it
  out of the frontend interest: left there it would count as work no branch
  performs and run to `MAX_LOOP_ITERATIONS`. A header that cannot complete (a
  stream that ends inside it, or no byte at all) leaves `header_size` unset and
  closes at once on the HUP, so a dead client never waits for a backend. The
  regression guards are
  `relay_proxy_protocol_half_close_before_backend_connect_forwards_the_request`,
  `relay_proxy_protocol_front_hup_while_connecting_waits_for_the_backend`,
  `relay_proxy_protocol_half_close_without_any_byte_closes_at_once` and
  `relay_proxy_protocol_half_close_inside_the_header_closes_at_once`
  (`crates/lib/src/tcp.rs`).
- `relay.rs` places **no** upper bound on header size, unlike `expect.rs`'s
  fixed 232-byte staging array: a v2 header is `16 + len` with `len: u16`,
  and this state reads into a pool `Checkout`, so a declared `len` larger
  than the session buffer stalls until the frontend timeout. Bounded and
  non-spinning since the zero-read guard, but still unbounded in size.

### 2.3 `SendProxyProtocol`

- Type: `SendProxyProtocol<S: Transport>` (`send.rs`), `S` on both sides.
- Used when the downstream backend expects PROXY-v2 and Sōzu has no header to
  relay: the client connected to Sōzu itself, or the SNI preread consumed the
  header of the proxy in front (`crates/lib/src/protocol/tcp_preread/LIFECYCLE.md`
  §6). Sōzu synthesises a header from the addresses that the session gives to
  `SendProxyProtocol::with_addresses`. The source is the address that `accept(2)`
  returned, or the source of the consumed header. The destination is the local
  address of the connection (`Transport::local_addr`), or the destination of that
  header. The connection is not asked for its peer: behind another proxy it is this
  proxy, and once the client reset it has none. When the listener has a
  `public_address`, `announced_destination` (`header.rs`) puts it in place of
  the destination, unless it is of the other family than the client: a mixed
  pair can only be written as `AF_UNSPEC`, without any address.
- Entry point: `SendProxyProtocol::back_writable` (`send.rs`). On first call it builds the
  header lazily. Its drain loop
  writes until the cursor reaches `header.len()` and returns
  `SessionResult::Upgrade`; partial writes set `WouldBlock` and yield to
  the event loop.
- A frontend HUP waits for the upgrade, always. This state's frontend interest
  has no READABLE and it reads nothing, so it cannot tell a client that
  connected and closed from one whose request is queued in the kernel ahead of
  its FIN, and the first `TcpSession::ready_inner` pass only dials, so the HUP
  is still pending when the connect completes. Honouring it would close the
  session before the header was written and drop the request.
  `TcpSession::defers_frontend_hup` holds it; the bit stays in the readiness
  `event`, which `SendProxyProtocol::into_pipe` hands to the pipe, and
  `Pipe::frontend_hup` then keeps the session while the request is in flight.
  The dispatch loop masks it out of the frontend interest, where it would
  otherwise count as work no branch performs. The price is that a bare
  connect-then-FIN on a `send` cluster still opens a backend connection
  carrying only the PROXY header, which the pipe then closes. The regression
  guards are
  `send_proxy_protocol_half_close_before_backend_connect_forwards_the_request`,
  `send_proxy_protocol_front_hup_while_connecting_waits_for_the_backend` and
  `send_proxy_protocol_bare_half_close_delivers_only_the_header_then_closes`;
  `send_proxy_protocol_reset_while_connecting_closes_at_once` holds that only
  the HUP waits, and a frontend ERROR still closes the session at once
  (`crates/lib/src/tcp.rs`).

---

## 3. State Machine

```
     pre-protocol idle
            │
            │  (event-loop notices READABLE on frontend)
            ▼
       ─────────────────
       header parse loop
       ─────────────────
            │
   ┌────────┴────────┐
   │                 │
parse error      Incomplete
or oversize          │
   │            (await more bytes)
   ▼                 │
SessionResult::      │   parse OK
Close                │       │
                     ▼       ▼
              header captured: peer pair
              stored, role-specific handoff
                       │
        ┌──────────────┼──────────────┐
        ▼              ▼              ▼
     expect        relay          send
   (into_pipe)   (back_writable, (back_writable,
   transitions  drains prefix to drains synth
   to Pipe)     backend)         header to backend)
        │              │              │
        ▼              ▼              ▼
            SessionResult::Upgrade
            (proxy swaps in the
             downstream protocol's
             SessionState)
```

The `Pipe` (`crates/lib/src/protocol/pipe.rs`) is the typical downstream — it owns
the bidirectional byte-stream forwarding for TCP listeners. For HTTP(S)
listeners the downstream is the mux `Connection` enum (`ConnectionH1` or
`ConnectionH2`, depending on the negotiated protocol).

---

## 4. Hardening Notes

The PROXY-protocol surface is the very first byte path on a new connection,
which makes it an attractive target. These rules are load-bearing.

1. **Bounded buffers, no growth.** `ExpectProxyProtocol::frontend_buffer`
   is a stack-sized `[u8; MAX_HEADER_LEN]`, 232 bytes — Sōzu's accepted v2-header
   capacity. There is no growable backing — a peer that floods bytes
   without a valid header fails the v2 signature parse of
   `ExpectProxyProtocol::readable` and is closed, and a prelude declaring more
   than 232 bytes trips its oversized-header branch before any further read.
2. **TCP healthchecks bypass the protocol.** Upstream LBs probe backends
   with bare TCP (SYN/ACK/FIN) and never send `send-proxy`. The branch of
   `ExpectProxyProtocol::readable` that closes on an end of stream before any
   byte handles that gracefully — without it,
   every healthcheck would idle for the full `request_timeout`. Do not
   "fix" that branch without measuring against an HAProxy mesh.
3. **`MAX_LOOP_ITERATIONS` ceiling.** All three modules import
   `MAX_LOOP_ITERATIONS` from `sozu_command::config`
   (`crates/command/src/config.rs`); any drain or read loop must respect it so a
   misbehaving peer cannot starve the single-threaded event loop.
4. **Error counters on every reject.** In the three PROXY states of §2,
   every `Close` path that rejects a header (a parse error, an oversized
   header, a header incomplete at its declared length) or fails a socket read
   or a header write bumps the `proxy_protocol.errors` counter via `incr!` so
   operators can alert on a sudden spike (e.g. a backend that started
   rejecting the protocol). The TCP SNI preread counts the header it rejects
   under its own `tcp.sni_preread.rejected.proxy_header_invalid`. A close
   for a peer that left or never spoke is not a protocol error and is not
   counted: the zero-byte healthcheck close (rule 2), a close on a HUP or
   ERROR readiness event, and the two `Close` returns of
   `SendProxyProtocol::back_writable` taken when it has no address for the
   client, which a session always gives, or none for the destination.
5. **No panic on adversarial input.** Per the repo `CLAUDE.md`
   security-sensitive areas list, the proxy-protocol path must convert
   parse errors / partial reads / oversized headers into
   `SessionResult::Close` plus a metric and a contextual log line. New
   error paths follow the existing pattern (see the parse-error arm of
   `ExpectProxyProtocol::readable`).
6. **`HeaderV1` is dead weight.** As its own comment says, the v1 variant is
   never produced or consumed; two tests hold its text (`test_v1`,
   `header.rs`). Removing it is a documented follow-up — until then, do not
   extend it.
7. **The header is believed, so its sender is filtered.** Nothing in a v2
   header authenticates it: the peer that sends one picks the client address
   every consumer of §1 attributes the session to. The specification puts
   the control on the receiver: "The receiver SHOULD ensure proper access
   filtering so that only trusted proxies are allowed to use this protocol".
   `ProxySourceGate` (`crates/lib/src/protocol/proxy_protocol/source.rs`) is that
   filter, built from the listener's `proxy_protocol_trusted_sources`. It is
   enforced at accept rather than inside the three states for two reasons. A
   refused peer costs one `accept4(2)` and one `close(2)`, with no session,
   buffer or timer. And one place covers every way a header is read,
   including the TCP SNI preread, which parses it outside this module. An
   empty list admits every peer, which is what a listener did before the key
   existed: the filter is opt-in. A worker enforces a non-empty list whatever
   `expect_proxy` says, so a list is never held and ignored;
   `validate_proxy_protocol_trusted_sources` (`crates/command/src/state.rs`), which
   the main process and each listener constructor call, refuses a non-empty
   list without `expect_proxy`, so the two cannot disagree. A refusal counts
   in `proxy_protocol.untrusted_source`, not in `proxy_protocol.errors`: no
   header was read. Only the first refusal of a gate is logged at `warn`,
   because the peer chooses how often it is refused; a listener patch builds
   a new gate (`HttpListener::update_config` in `crates/lib/src/http.rs`, and its
   HTTPS and TCP counterparts), which warns once again. The patch applies to
   the connections accepted after it; a session already open is left alone.

---

## 5. Cross-References

- `crates/lib/src/protocol/pipe.rs` — the typical downstream after `expect`.
- `crates/lib/src/protocol/mux/LIFECYCLE.md` — the H1/H2 mux that follows PROXY-v2
  ingress on HTTP and HTTPS listeners.
- `crates/lib/src/protocol/kawa_h1/LIFECYCLE.md` — the H1 vocabulary that mux
  builds on (default answers, `HttpContext`, `Method`).
- `crates/bin/src/command/LIFECYCLE.md` — how listener configuration (incl.
  `expect_proxy`, `send_proxy`) is delivered from the supervisor.
- HAProxy upstream spec: <https://www.haproxy.org/download/1.8/doc/proxy-protocol.txt>
