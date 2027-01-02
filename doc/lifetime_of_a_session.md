# Lifetime of a session

## 1. Audience and purpose

Operator-and-new-contributor entry point for "how a request flows through
Sōzu". It follows a connection from `accept(2)` to `close(2)` for every
protocol the worker serves — HTTP/1.1, HTTP/2, raw TCP and UDP — and says, at
each step, which system calls and heap allocations the nominal path still
pays. The figures come from the measurement described in
[`hot_path_zero_copy.md`](./hot_path_zero_copy.md) §2, taken on 2026-09-28 at
`c086b456`; that document also explains why each cost that used to be here is
gone.

For deep per-protocol detail, follow the `LIFECYCLE.md` siblings:

- HTTP/1.1 and HTTP/2 mux: [`crates/proto/src/protocol/mux/LIFECYCLE.md`](../crates/proto/src/protocol/mux/LIFECYCLE.md)
- H1 vocabulary shared with the mux (`HttpContext`, header editing, default answers): [`crates/proto/src/protocol/kawa_h1/LIFECYCLE.md`](../crates/proto/src/protocol/kawa_h1/LIFECYCLE.md)
- PROXY-protocol pre-flight: [`crates/proto/src/protocol/proxy_protocol/LIFECYCLE.md`](../crates/proto/src/protocol/proxy_protocol/LIFECYCLE.md)
- TCP SNI/ALPN preread: [`crates/proto/src/protocol/tcp_preread/LIFECYCLE.md`](../crates/proto/src/protocol/tcp_preread/LIFECYCLE.md)
- UDP datagram flows: [`crates/proto/src/protocol/udp/LIFECYCLE.md`](../crates/proto/src/protocol/udp/LIFECYCLE.md)
- Master/worker supervisor: [`crates/bin/src/command/LIFECYCLE.md`](../crates/bin/src/command/LIFECYCLE.md)

This file stays narrative. Paths are repo-relative. Every anchor is a symbol —
a function, a method, a type or a field, plus its file — never a line number,
because a line number does not survive an edit above it; where the prose means
one branch inside a function, it names the branch in words.

## 2. Conceptual primitives

### 2.1 The mio event loop

A Sōzu worker is a single OS thread (`doc/architecture.md` has the one, short-lived
exception) that owns one `mio::Poll` (`Server::poll` in
`crates/runtime-mio/src/server.rs`). On Linux this is `epoll(7)`; on the BSDs and macOS it
is `kqueue(2)`. The worker registers every socket — listeners, frontend and
backend sockets, the metrics socket, the command channel — with that one
poller, then loops in `Server::run`:

1. one `epoll_wait(2)`, whose timeout is the next timer date capped by
   `poll_timeout` (1 s), or zero when work is left from the last turn
   (`Worker::before_wait`);
2. the command channel (token 0), the timer wheel (token 1), the metrics socket
   (token 2), the TCP and UDP health checkers, then every other token through
   `Worker::ready` to the session that owns it, unless the token was given since
   `epoll_wait` returned: `Worker::ready_if_same_socket` drops the event of a
   socket that closed earlier in the same result (§11);
3. the deadlines that elapsed (`Worker::timeout`), under the rule below;
4. `handle_remaining_readiness`, `create_sessions` (the accept queue, §3.2),
   `zombie_check`, the health checkers' `poll` and `UdpProxy::health_poll`;
5. the gauges, the metrics flush, and — during a soft stop — one
   `shut_down_sessions` pass (§10).

**A deadline is judged after a wait that began once it had elapsed.** A worker can be
held up for seconds: the machine is short of CPU, or a turn is long. What a peer sent
in time then waits in its socket, and a worker that judged first would cut that peer.
So `turn::Heard` (`crates/proto/src/turn.rs`) keeps the date up to which the worker has
heard its peers, that of its last request for events, and a turn judges the deadlines
that had elapsed by then. One that elapses later makes the next wait return at once.
One wait reports `turn::EVENTS_PER_TURN` (1024) events at most. When it reports that
many, others may be left, and that date stays where it was until the worker was given as
many events as it had sockets: the kernel reports the sockets in turn, so it has heard
them all then.
**This is the worst case for the protection against silent peers**: while more than 1024
sockets are ready at every turn, a deadline is judged once the worker has gone round all
its sockets. With 10 000 sockets, all of them always ready, that is 10 turns.
It judges after one second of these turns all the same (`turn::HEARS_AT_MOST`), so that
whoever makes the turns very long does not keep silent peers. What is not reported by then
is judged unread. One turn counts for half a second of it at most: a worker that is held up
on the way goes on with what waits. So a silent peer is cut less than a second and a half
later than by a worker that judges first, plus what two of these turns last beyond half a
second.
Measured with one worker and 2000 to 40 000 connections busy without a stop, on a machine
with a load of 7 to 13: in 21 runs, a silent client was cut 2.0 s later at most than a worker
that judges first would have cut it in the same run. Counted from its deadline, and over all
the runs, it was cut 6.6 s late at most, in one with turns of up to 3.4 s, and 3.4 s late by
a worker that judges first. Turns that long came from 28 000 busy TCP connections; clients
that begin one TLS handshake after another gave turns of 1 to 2 s.
A timeout that stands for several deadlines, like that of the flows of a UDP listener, is
judged by the same date (`Timer::polled_at`), not by the clock. The health probes and the
streams of an HTTP/2 connection have deadlines of their own, which no timer holds. They are
read before they are judged too: see "Read before judging" in
[the lifecycle of the multiplexer](../crates/proto/src/protocol/mux/LIFECYCLE.md).
A soft stop gives up the clients whose connection is opening by that date too (§12).

`Server` only waits. Steps 2 to 5 are `Worker::turn`, which gets the events and does
not know what waited for them: `Worker<R>` is generic over a `Runtime`
(`crates/proto/src/runtime.rs`), which gives it its network, the channel to the main
process and the hand-off of the listening sockets. `Mio` is the runtime of
production, on the sockets of the kernel.

What a turn does with a session is in `crates/proto/src/turn.rs`, apart from the
sockets, so that a simulated worker does the same: how long to wait, what a run
or a deadline leaves to do, which sessions to come back to, how to close one.

Nothing in steps 2 to 5 issues a system call per turn unless a socket has work:
`UdpProxy::health_poll` borrows the network of the proxy instead of cloning it,
which used to cost an `fcntl(F_DUPFD_CLOEXEC)` and a `close(2)` on every turn
whether or not a UDP cluster existed
([#1553](https://github.com/sozu-proxy/sozu/pull/1553)). The checkers keep the
clusters that they probe in the order of their dates (`ProbeSchedule`,
`crates/proto/src/probe_schedule.rs`), so that a turn only looks at those that are due.
Loop time is observable through the `epoll_time` and `event_loop_time` metrics
(`names::event_loop`, `crates/proto/src/metrics/names.rs`). Clocks are read through the
vDSO and cost no system call: the mux samples the clock once per pass
(`crates/proto/src/protocol/mux/LIFECYCLE.md` §7.5).

### 2.2 Edge-triggered readiness and short reads

mio registers every socket edge-triggered (`EPOLLET`): the kernel notifies the
worker once per change, and a socket that is not drained on that wake-up gets
no further event until the next edge. Each session keeps the edge it received
in a `Readiness` (`crates/proto/src/lib.rs`: `event` is what the kernel said, `interest`
is what the state machine wants).

"Drained" is detected without a wasted `recv(2)`
([#1602](https://github.com/sozu-proxy/sozu/issues/1602)). A read that returns
fewer bytes than it was offered has emptied a stream socket's receive queue
(`man 7 epoll`), so `plain_socket_read` and `rustls_socket_read`
(`crates/proto/src/socket.rs`) stop there and answer `WouldBlock` with the bytes instead
of reading on to an `EAGAIN`; any byte that arrives later raises a new edge. A
read that fills its buffer is not a short read and answers `Continue`. The one
exception is a FIN that arrived with the data: its edge is the HUP already
folded into the readiness, and nothing will announce the EOF again, so
`update_readiness_after_read` (`crates/proto/src/protocol/mux/mod.rs`) keeps READABLE
after a short read once HUP was seen, and the next pass reads the EOF. The pipe
and the pre-mux states act on HUP directly (`Pipe::frontend_hup`,
`Pipe::backend_hup`) and need no EOF read.

A TLS frontend carries that proof from one read call to the next
([#1609](https://github.com/sozu-proxy/sozu/issues/1609)). The H2 read path asks
for a 9-byte frame header, then its payload, so the frames of one record are
served by several calls from rustls's plaintext buffer; `rustls_socket_read`
serves that plaintext before it calls `read_tls` at all
([#1588](https://github.com/sozu-proxy/sozu/issues/1588)), and
`FrontRustls::recv_memory` (`RecvMemory`, `crates/proto/src/socket.rs`) remembers that a
`recv` answered short or `EAGAIN`, so the call that empties the plaintext does
not `recv` again for an `EAGAIN`. `HttpsSession::update_readiness`
(`crates/proto/src/https.rs`) clears the memory on every event delivered for the
frontend token, in every session state: a byte that arrived after the proof
raised an edge that is either pending in epoll, and re-arms READABLE when the
next `epoll_wait` delivers it, or already delivered, which cleared the memory.
HUP or ERROR turns the memory off for good, a HUP that the handshake saw
included (`RecvMemory::after_handshake`). A FIN can also cut a record in two.
READABLE stays only behind bytes, and half a record gives none, so
`rustls_socket_read` then reads on to the EOF in the same call.

The stop has a price, and it is HAProxy's (`src/raw_sock.c`: stop when
`ret < try`, let the poller report the EOF). When a backend's FIN lands after
the `epoll_wait` that woke the pass, the event carries READABLE without HUP; the
short read returns the last bytes and does not issue the `recv` that would have
found the EOF, so the backend is closed one `epoll_wait` round later, on the
`EPOLLRDHUP` edge the FIN queued, and no later
(`a_fin_after_epoll_wait_closes_the_backend_on_the_next_round_at_the_latest`).
When the FIN reached the kernel before `epoll_wait` returned, the edge carries
HUP and the backend is closed in the same pass.

The guarantee has one known hole: TCP urgent data. `recv` stops before an
urgent (out-of-band) mark even with bytes queued behind it, so a short read
while such a mark is pending leaves those bytes in the kernel with no further
edge. A stream that carries OOB data (telnet, rlogin, FTP `ABOR`) can stall
until the peer's next send. HAProxy and tokio behave the same, and Sōzu never
read out-of-band data before this change either.

### 2.3 The writable invariant

Output produced from a read path has no epoll edge of its own: the writable
edge may have been consumed long ago. Every protocol module therefore routes
its readiness through the `Readiness` tracker (reached in the mux through
`Connection::readiness_mut`, `crates/proto/src/protocol/mux/connection.rs`) and uses two
helpers:

- `signal_pending_write` — set by code that has produced bytes that must go
  out, even though the writable edge may have been consumed already;
- `arm_writable` — set when bytes are queued from a *readable* code path so the
  next pump iteration writes them without waiting for another kernel wake-up.

Forgetting either stalls the session: the bytes sit in a buffer and no event
ever arrives. The `mux::answers` module documents this as the "invariant-15
pair" (`set_default_answer_arms_writable_and_signals`,
`crates/proto/src/protocol/mux/answers.rs`). The module doc of
`crates/proto/src/protocol/mux/connection.rs` names the canonical home of the invariant:
the edge-trigger discipline of `H2Shell::writable` (`crates/proto/src/protocol/mux/h2.rs`),
to which the `Connection` abstractions delegate through the protocol-specific
writers.

The converse also holds: a write that answered `WouldBlock` is waiting for the
kernel's next writable edge, and a synthetic one would only repeat it.
`ConnectionH1::handle_write` (`crates/proto/src/protocol/mux/h1.rs`) therefore signals a
pending write while rustls still holds records only when its write answered
`SocketResult::Continue`; signalling after a blocked one ran `Mux::ready_inner`
to `MAX_LOOP_ITERATIONS` whenever a TLS client stopped reading a large response
([#1780](https://github.com/sozu-proxy/sozu/issues/1780)). `ConnectionH2`
applies the same rule through `ensure_tls_flushed`
([#1788](https://github.com/sozu-proxy/sozu/issues/1788)). A TLS write that
answers `SocketResult::Error` — a socket error other than `WouldBlock`, a
rustls writer failure, or the write loop's budget — marks the transport dead
(`FrontRustls::peer_reset`, `crates/proto/src/socket.rs`), so the records it still
holds no longer count as pending and the session closes on the hang-up that
follows. An interrupted call (`EINTR`) is not an error on any socket path:
`flush_tls` retries an interrupted TLS write, `rustls_socket_read` an
interrupted `read_tls`, and `plain_socket_read`, `plain_socket_write` and
`plain_socket_write_vectored` an interrupted plain TCP read or write
([#1799](https://github.com/sozu-proxy/sozu/issues/1799)).

### 2.4 Tokens, the SessionManager, and the slab

Every registered socket has a `Token` (a `usize`, `crates/proto/src/event.rs`),
and its events come back under it. The `SessionManager`
(`crates/proto/src/admission/sessions.rs`) owns a `Slab<Rc<RefCell<dyn ProxySession>>>`
(`SessionManager::slab`) that maps each token back to the session that owns
the registration. This slab is also the unit of bookkeeping that enforces
`max_connections` (`SessionManager::check_limits` /
`SessionManager::at_capacity`) and feeds `client.connections`,
`client.connections_max`, `client.connections_percent`,
`slab.{entries,listener_entries,capacity,usage_percent,accept_threshold_percent}` and
`buffer.{in_use,capacity,usage_percent}`, all sampled once per loop turn in
`Worker::turn`.

Listeners live in the same slab, on a different clock. A listener is given
one slab slot by `add-listener` and keeps that exact slot — and therefore that
exact token — until `remove-listener`. A listener accepts connections and is
not one, so its slot is counted apart (`SessionManager::add_listener_slot` and
`SessionManager::remove_listener_slot`, `crates/proto/src/admission/sessions.rs`, reported as
`slab.listener_entries`): it is charged neither to the accept gate of
`check_limits` nor to the capacity sized for connections, which the slab
extends by one slot per listener. A load balancer that routes every add-on as
its own TCP listener holds more listener slots than the whole accept budget of
a worker, and still accepts. `deactivate-listener` does *not* give the
slot back: it puts the inert `ListenSession` placeholder back in it, because
the proxies keep the token inside the listener and hand the very same one back
out of a later `activate-listener`. A slot released on deactivation would leave
the reactivated socket registered under a token the slab no longer knows, and
`Worker::ready` silently drops an event whose token has no slab entry.
`Worker::reserve_listen_token` (`crates/proto/src/server.rs`) holds this invariant.

The flows of a UDP listener have slots there too, one for each upstream socket,
from its opening to the end of the flow (`SessionManager::insert_flow_slot` and
`SessionManager::remove_flow_slot`). They are charged to neither of the two
either: `max_flows` bounds them, and anyone can open one with a single datagram
from an address that nothing proves. Charged to the gate, they would close it to
the clients of HTTP and TCP.

In `Worker::notify_activate_listener` (`crates/proto/src/server.rs`), a repeated activation
of a live HTTP, HTTPS, or TCP listener acknowledges the request and leaves the
socket's backlog to normal readiness handling. A newly activated stream
listener runs through `Worker::ready` (`crates/proto/src/server.rs`) immediately to drain
any backlog when capacity is available. While accepts are paused, that path
parks the listener token so the event loop can drain the backlog when accepts
resume.

UDP is the one protocol that replaces the placeholder with a real session
(`UdpListenerSession`), and its activation arm installs that session only when
none is installed already (the proxy's `listener_sessions` map is the record),
because `load_state` re-emits one `activate-listener` per active listener on
every replay. That activation is all or nothing: the socket is bound and
registered before the session is built, and when the build fails
(`Registry::try_clone` answers `EMFILE` once the worker is out of descriptors)
the arm answers a failure and takes the activation back
(`UdpProxy::abandon_activation`, `crates/proto/src/udp.rs`), so no registered socket is
left with no session to read it. The socket the listener bound is closed; an
inherited one is deregistered and parked on the listener for a retry, and stays
bound, queueing datagrams, until then or until `remove-listener`.

`remove-listener` ends the socket's life at the same moment it releases the
slot, whatever sessions are still open on the listener. Every session accepted
on an HTTP, HTTPS or TCP listener holds an `Rc` to the listener object, so a
listening socket that were a field of that object would outlive the proxy's map
entry: it would stay listening, registered in epoll under
the token just freed, and keep completing handshakes into a backlog nobody
accepts until the last such session closed, which an H2, WebSocket or TCP pipe
session can delay indefinitely. After a re-add on the same address the orphan
would also stay in the `SO_REUSEPORT` group of the new socket and could take a
share of its connections. The sockets are therefore in a table of the proxy,
`ListenSockets` (`crates/proto/src/listen_socket.rs`), and each proxy's
`remove_listener` deregisters and closes the one of its listener
(`ListenSockets::close`), as the soft stop does for all of them. The sessions in flight keep running on their own sockets; only the
listening socket goes. The UDP proxy closes its flows on removal, then deregisters and
closes the socket of the listener.

`remove-listener` also closes the connections the listener accepted that have
not yet become sessions. `Admission::accept_queue` (§3.2) identifies the listener
of each parked socket by its token alone, and the slab hands the token just
freed to the next `add-listener`, so a socket left in the queue would be
resolved against that new listener and served with its configuration and
routes. `Worker::notify_proxys` drops those entries in the same step that
releases the slot and purges `Admission::accept_ready`
(`Admission::listener_removed`); their clients see the connection close.

A `remove-listener` that matches no listener of the
proxy (an address it never held, or one it removed already) is
still answered `ok`, leaves the proxy's listeners as they are, and logs
`no HTTP listener to remove` / `no HTTPS listener to remove` at `info`; the TCP
and UDP proxies answer an error instead.

A forwarding session occupies one slab entry per socket: the frontend token,
plus one token per backend connection. The same session is reachable through
several keys.

### 2.5 The four proxies

A worker hosts one proxy per listener protocol:

- `HttpProxy` (`crates/proto/src/http.rs`) and `HttpsProxy` (`crates/proto/src/https.rs`), whose
  sessions run the mux (§6, §7, §8);
- `TcpProxy` (`crates/proto/src/tcp.rs`), whose sessions run a byte pipe (§9);
- `UdpProxy` (`crates/proto/src/udp.rs`), connectionless, one session per listener (§10).

Each proxy owns its listeners, its frontends and clusters, the per-protocol
configuration (TLS material, ALPN list, H2 knobs, …) and the upgrade paths that
promote a session from one protocol layer to the next.

## 3. Accepting a connection

### 3.1 Listeners, `SO_REUSEPORT` and `TCP_NODELAY`

Listen sockets are created with `SO_REUSEPORT` (`server_bind`,
`crates/runtime-mio/src/socket.rs`); several workers share each listener address and the
kernel spreads accepts across them. Hot reconfiguration adds and removes
listeners at runtime through the command channel (`Worker::notify_proxys`).

`TCP_NODELAY` is set once per listener, when it is activated
(`ListenSockets::open`, `crates/proto/src/listen_socket.rs`), on whichever socket it activates: freshly bound, inherited over SCM_RIGHTS at
an upgrade, or parked by a failed registration. Linux and the BSDs copy the
flag to every socket whose handshake completes afterwards, so an accepted
socket needs no `setsockopt(2)` of its own. A connection that completed its
handshake before the listener had the flag — the backlog of a socket inherited
from a worker that never set it — does not inherit it, so
`ListenSockets::accept` sets it per connection until the listener's first
`WouldBlock` after an activation (`nodelay_backlog`), which is exactly that backlog
([#1586](https://github.com/sozu-proxy/sozu/issues/1586)).

### 3.2 The accept queue

When a listener becomes readable, the proxy accepts every pending connection in
one batch — one `accept4(2)` per connection plus the one that answers `EAGAIN`
and ends the batch — and parks each `TcpStream` on
`Admission::accept_queue`, together with the peer address `accept(2)` returned.
That address feeds the `client.connect.per_source.*` counter and is handed to
`create_session`, which seeds the session with it: nothing on the accept path
calls `getpeername(2)` ([#1586](https://github.com/sozu-proxy/sozu/issues/1586)).
On an expect-proxy listener it stays the network peer (the load balancer); the
client address comes from the PROXY header when the session upgrades. That
network peer is what `proxy_protocol_trusted_sources` is matched against: a
listener that names its sources closes a connection from any other peer inside
its own `accept` (`ProxySourceGate::refuse`,
`crates/proto/src/protocol/proxy_protocol/source.rs`), for one `close(2)`, and takes the
next one, so such a connection never reaches the queue. For an admitted
connection the check reads no socket and makes no system call.

Sessions are *not* created inside the accept loop. `Worker::create_sessions`
drains the queue later in the same turn, newest first, and drops connections
that waited longer than `accept_queue_timeout`. An entry names the listener
that accepted it by its token only, so `remove-listener` drops the entries of
the token it releases (§2.4). A connection that its own listener cannot serve,
such as one to a TCP listener with no cluster, is closed and the pass goes on
with the next one. Only a full worker (§3.3), or a socket that `epoll_ctl(2)`
refuses, ends the pass while connections are still queued. Creating a session
registers its frontend socket (`epoll_ctl(EPOLL_CTL_ADD)`) and allocates the
session object once: `Rc<RefCell<HttpSession>>` carries the mux inline,
including the first backend connection slot and the frontend's timer handle
(§8.1).

The batch ends on `EAGAIN`, and a listener is edge-triggered: a connection the
kernel completed but the batch did not reach raises no further event. An
`accept4(2)` that fails with anything else (`EMFILE` or `ENFILE` when the
descriptors run out, `ECONNABORTED`) ends the batch the same way, so
`Admission::accept_failed` (`crates/proto/src/admission/mod.rs`) leaves the listener in
`Admission::accept_ready` instead of dropping it.
`Worker::handle_remaining_readiness` visits each token of
`accept_ready` once per turn and tries it again, no sooner than
`ACCEPT_RETRY_DELAY` (250 ms) after the failure, so a failure that lasts costs
a few `accept4(2)` calls and error lines per second and does not spin the loop.
The pause is shared by the whole deferred pass and a failure during it does not
extend it, so a healthy listener parked behind the gate waits out the rest of
that pause too; a readiness event reaching `Worker::ready` is never delayed by
it. The pause arms no timer: the retry runs on the first turn after it has
elapsed, and the loop wakes at least once per `poll_timeout` (1 s), so a worker
with no traffic retries, and drives that parked listener, within about 1.25 s
of the failure. A listener that has no socket to
accept on any more (`AcceptError::NoListenSocket`: deactivated, stopped, or
handed back for an upgrade) is not retried: its token leaves `accept_ready`.

### 3.3 Backpressure and `max_connections`

Before it creates a session for a queued connection,
`Worker::create_sessions` asks `Admission::next_step`
(`crates/proto/src/admission/mod.rs`) whether the worker can take one more. The decision
is made there, from the time, the sessions and the buffers left, and `Worker` applies
it: it owns the sockets, the module owns none. Three caps answer
(`SessionManager::has_room_for_a_session`, a probe that neither logs nor touches the
accept gate): `max_connections` and the slab (`SessionManager::check_limits`),
and the buffer pool, which must have `BUFFERS_PER_SESSION` (two) buffers free.
The pool is a cap of its own and,
at the default ratio, the lower one: a plain HTTP or TCP session takes its two
buffers when it is accepted, before its client has sent anything
(`HttpSession::new` in `crates/proto/src/http.rs` builds the first stream, whose
`Stream::new` checks out two; `TcpProxy::create_session` in `crates/proto/src/tcp.rs`
checks out two itself), so 1000 buffers back 500 sessions against a
`max_connections` of 10000. An HTTPS
session takes its buffers when its handshake ends; refusing it at accept when
the pool cannot back it spares a handshake whose session could not serve. By
the end of the handshake, or when an HTTP/2 client opens a stream, or when a
request opens an HTTP/2 connection to a backend, silent connections accepted
meanwhile may hold the whole pool. A session is therefore not run at once when
the next request of its client, sent and not read yet, may take more buffers than
the pool has left (`ProxySession::buffers_to_serve`, compared in
`Admission::may_lack_buffers`) and silent sessions hold some. It waits until every
event of the poll has been delivered, so that a client whose first bytes came
with that poll is not taken for a silent one; `Worker::run_starved_sessions` then
closes silent sessions as below, and runs it before any new connection is
accepted. The event need not be one of its client: a session that stopped reading
an upload for want of room reads on when its backend takes some of it, and finds
the client's next stream behind. `Worker::serve` makes room the same way for a
session that runs after a yield or a timeout. A session that needs no more
buffers, such as an HTTP/1.1 one whose backends speak HTTP/1.1, is never held
back. Nor is one that is connected to a backend already, since its next request
most often goes there too. When that request needs an HTTP/2 connection to another
backend and the pool has no buffer for it, the session yields, and the request is
served on the next turn, once `Worker::serve` has made room
(`Context::dial_lacks_buffer`). Room is made for one request at a time: of the
streams that an HTTP/2 client opens in one segment, those behind the first can
still be refused with `REFUSED_STREAM`, which the client may send again.

When the worker gives up on a connection for want of room
(`SessionManager::refuse_a_session`), the accept gate closes
(`SessionManager::can_accept` is `false`): the proxy stops draining the
listeners into the accept queue and the kernel's listen backlog absorbs the
surplus. A full pool closes it through `SessionManager::refuse_for_buffer_pool`,
the same way for every protocol;
before [#1960](https://github.com/sozu-proxy/sozu/issues/1960) only the TCP
proxy did, and an HTTP worker whose pool ran dry kept accepting into the
queue, dropping one queued connection per pass with nothing logged, counted
or evicted. The `accept_queue.backpressure` gauge flips to 1 in that state; a
1 Hz ticker also bumps
`accept_queue.saturated_seconds` so dashboards can plot how long the worker
spent backpressured (the `ACCEPT_SATURATION_TICK` block of `Worker::turn`). The
gate reopens only below 90 % of `max_connections`, to avoid flapping, when a
counted session closes (the `can_accept` branch of `SessionManager::decr`). The
threshold is never less than one session, so a worker with `max_connections = 1`
reopens its gate when its one session closes: `1 * 90 / 100` is `0`, which a
count cannot be below.

That reopening has a blind spot, because nothing else reopens the gate: a gate
closed while no counted session is alive has no session left to close. The slab
test of `check_limits` (`10 + 2 * max_connections` entries) counts every slab
entry but the slots of listeners and of UDP flows, so also what is not a
counted session, and the buffer pool can run dry with no counted session left
to hand buffers back. Every turn,
`Worker::handle_remaining_readiness` therefore calls
`SessionManager::reopen_accept_gate`, whose first half
(`SessionManager::reopen_stranded_accept_gate`) reopens a closed gate when no
session is counted and `check_limits` would admit a connection (room under
`max_connections` and under the slab gate). It leaves the gate alone while a
counted session is alive, whose `decr` is still to come, so the backpressure a
dry buffer pool applies while sessions hold the buffers is unchanged.

Room also comes back while every counted session stays. An HTTP/2 connection
holds two pool buffers per stream slot and hands them back without closing,
when the pass that ended its streams is over (`Context::release_idle_slots`,
`crates/proto/src/protocol/mux/mod.rs`; see `crates/proto/src/protocol/mux/LIFECYCLE.md` §6.4).
A handful of connections with all their streams open can take the whole pool
and a new connection then closes the gate; when the streams end, no `decr`
runs and a session is still counted. The second half of
`SessionManager::reopen_accept_gate` therefore reopens a closed gate once
`SessionManager::has_room_for_a_session` holds again (the cap, the slab and the pool)
and the connection count is under the threshold `decr` reopens at
(`SessionManager::reopen_accept_gate_with_room`), so a gate closed at
`max_connections` keeps its hysteresis.

Room can also be made. Eviction, below, runs for a connection of the accept
queue, and a closed gate keeps that queue empty. While a parked listener has
connections waiting in the kernel backlog, the same turn therefore asks
`Admission::look_behind_the_gate` whether sessions may be closed to serve
one of them, the question eviction itself asks (`SessionManager::sessions_to_evict`),
and reopens the gate if so. A look that finds nothing to close is repeated after
`GATE_LOOK_DELAY` (250 ms), since each one walks the slab, and `epoll_wait` is
bounded by the next look (`Admission::poll_timeout`): no event may come to wake
the worker up for it.
Without it, a gate that a refusal or a deferral had closed over silent sessions
stayed closed until one of them timed out, with every other client waiting. A
worker full of sessions it may not close keeps the hysteresis above.

A refused connection is not necessarily dropped: `Admission::make_room_for_a_session`
first evicts, in rounds of 1% of what the worker can hold (the lower of
`max_connections` and the sessions the pool backs, at least one:
`SessionManager::eviction_batch`), until there is room. `SessionManager::sessions_to_evict`
chooses among the sessions that hold what is missing, and chooses none when
closing them all would not make room: when the pool is dry, a silent TLS
connection, which holds no buffer (`ProxySession::pool_buffers`), is left alone
and does not stand in front of the plain HTTP ones that hold it. Sessions whose
client has not sent a byte go first, oldest first, whatever
`evict_on_queue_full` says
(`ProxySession::silent_since`, fed by `FrontendSilence::observe` in each
session's `update_readiness`, `crates/proto/src/lib.rs`): they have asked for nothing,
so closing one loses no request, and leaving them alone is what let a source
that holds silent connections, reopening each one as `request_timeout` closes
it, lock a worker out
([#1960](https://github.com/sozu-proxy/sozu/issues/1960)). Only
with `evict_on_queue_full` do the least recently active sessions that have
spoken fill the rest of a round, and only once no silent session is left, not
even one accepted during the current turn, save the few new clients described
below. A plain TCP pipe never counts as silent,
since its backend may be the one that speaks first; a TCP session waiting for
a PROXY header or for a ClientHello to preread does.

A silent session accepted during the current turn, after its `epoll_wait`
returned (`Worker::loop_start`), is never evicted: it has not had a poll to
show its first bytes, and a burst of legitimate connections accepted in one
pass would otherwise evict one another. When such sessions are left and no
older silent one is, the connection goes back to the head of the queue
(`Verdict::Defer`) and is decided on the next turn, still bounded by
`accept_queue_timeout`; an active session is not evicted in their stead, unless
`evict_on_queue_full` is on and they are few enough to be spared, as below. The
worker does not wait for that turn: after a deferral its next `epoll_wait` does
not block (`Worker::reset_loop_time_and_get_timeout`), since nothing else may
wake it with its listeners parked behind the closed gate.

With `evict_on_queue_full`, a client also has a moment to speak once its turn is
over. On a worker full of busy sessions, the client accepted last is often the
only silent one: every new connection closed the one before it, which had the
time between two arrivals to send its request, and most new clients of an
overloaded worker were turned away. A silent session accepted in the last 100 ms
(`TIME_TO_SPEAK`, `crates/proto/src/admission/sessions.rs`) therefore keeps its
place, and the least recently active session goes, wherever closing sessions
that have spoken is enough to make the room. The worker does so for a tenth of
the sessions it can hold (`SessionManager::newcomers_spared`). Past that, the
oldest silent session goes first again: connections that never speak would
otherwise push out, one by one, every session that has.

A connection that eviction cannot make room for is
dropped and counted once in `listener.connection_capped`. Once silent
sessions made room, `SessionManager::reopen_accept_gate_after_eviction`
reopens a gate the cap had closed, so the listeners keep being drained while
silent sessions remain to be evicted, instead of waiting for 10% of the
sessions to close on their own. `sessions.evicted` counts every eviction,
`sessions.evicted_silent` the silent ones among them.

A worker that stops evicts none of these sessions. It has others to close: the idle
HTTP/1.1 connections that it left open for one more request ("Idle HTTP/1.1" in §12).
The first client that lacks room while there are some ends that for all of them (`IdleGrace`,
`crates/proto/src/admission/mod.rs`), be it a connection of the accept queue, a session
that `Admission::may_lack_buffers` holds back, or an HTTP/2 stream in the middle of a
read (`Context::stream_lacks_buffers`, `crates/proto/src/protocol/mux/mod.rs`). Each of
them is asked `ProxySession::shutting_down` first, as at its deadline: what its client has
sent is read, so that the close does not reset the connection, and one whose request had
been announced in the same turn stays and is served (`SessionManager::kept_idle`). The
client that lacks room may be one of them, and stays too. A session that is between two
requests once it ran, since its client sent half a request only or since its answer ended,
closes for the next client that lacks room in the same turn
(`Admission::left_idle_by_a_run`). A TCP connection of the queue gets no session then, and
closes nobody.

### 3.4 Zombie detection

A periodic "zombie checker" pass (`Worker::zombie_check`) walks the slab and
closes sessions that look stuck — typically because of a logic bug elsewhere.
It is a safety net, not a lifecycle mechanism.

## 4. TLS handshake (HTTPS only)

For `HttpsProxy` sessions the first layer above TCP is TLS. Sōzu uses
[rustls](https://docs.rs/rustls) and instantiates one
`rustls::ServerConnection` per session (`TlsHandshake::session`,
`crates/proto/src/protocol/rustls.rs`); the listener-level configuration (certificate
stores, ALPN list, SNI binding policy) lives in `crates/proto/src/https.rs` and
`crates/proto/src/tls.rs`.

The handshake reads the way the established session does (§2.2):
`handshake_read` (`crates/proto/src/protocol/rustls.rs`) stops on a `recv` that answers
fewer bytes than rustls offered, as on `EAGAIN`, and drops READABLE; the next
segment of a ClientHello split across several raises the next edge. A `recv`
or a write the kernel interrupted (`EINTR`) is retried at once by
`handshake_read` and `handshake_write`, as `flush_tls` does after the
handshake, instead of closing the session.

rustls can say that the handshake is complete while it still holds its last
flight: the `Finished` of TLS 1.2, or the session tickets of TLS 1.3. The session
upgrades only once rustls has nothing left to write (`TlsHandshake::writable`).
The mux frontend starts without WRITABLE interest, so a flight that found the
send buffer full would stay in rustls: until `request_timeout` with TLS 1.2,
whose client usually sends nothing before it has that `Finished`, and until the
next write with TLS 1.3. `request_timeout`, counted from the accept, bounds this
wait.

At the upgrade, `upgraded_frontend_events` (`crates/proto/src/https.rs`) arms the
mux frontend for WRITABLE, and for READABLE only when the handshake still held
a READABLE edge or rustls already holds plaintext (an HTTP/2 preface sharing a
segment with the client `Finished`) or a `close_notify`
([#1609](https://github.com/sozu-proxy/sozu/issues/1609)). A HUP the
handshake saw survives the upgrade, with WRITE_CLOSED when it was a hang-up. With TLS 1.3 a client's `Finished`, its
request and its half-close FIN can arrive together, so `TlsHandshake::ready`
closes on a HUP only when no read is due, and the mux serves that request
before it closes ([#1779](https://github.com/sozu-proxy/sozu/issues/1779)).
The EOF behind them is left to the mux too, and no edge will announce it, so
`HttpsSession::upgrade_handshake` arms READABLE beside such a HUP: a mux that
does not know that its client ended its stream waits for a WINDOW_UPDATE that
cannot come.
A HUP does not close either while the handshake is complete and its last flight
waits for room: the client may have half-closed and still read. An end of stream
that `TlsHandshake::readable` reads meanwhile is kept as a HUP for the mux. A
client that is gone makes the write fail, which closes the session.
A HUP still set after a read that left the handshake incomplete closes it
(`TlsHandshake::readable`): that client can never send its `Finished`. The
handshake loop counts only READABLE, WRITABLE and ERROR as work, so a HUP
alone never spins it.

On the wire a TLS 1.3 handshake costs the server one `writev(2)` for its flight
(ServerHello, ChangeCipherSpec, encrypted handshake messages) and one for the
session tickets (`send_tls13_tickets`, four by default; `0` removes that
write). With `crypto-ring`, each handshake also costs 15 `getrandom(2)`, one
per random draw, because ring reads the kernel directly; `crypto-aws-lc-rs`, the
default of the Cargo manifests, the Dockerfile and the RPM and Arch packages
from 2.3.8 (CHANGELOG: default crypto provider), draws from a thread-local DRBG and issues none on this path
([`hot_path_zero_copy.md`](./hot_path_zero_copy.md) §3.13).

### 4.1 SNI / `:authority` binding

If `strict_sni_binding` is enabled on a listener
(`ListenerBuilder::strict_sni_binding`, `crates/command/src/config.rs`), Sōzu rejects
any HTTP request whose `:authority` (H2) or `Host` (H1) is not covered by a SAN
of the certificate served on this TLS session, with RFC 6125 §6.4.3 wildcard
handling. This matches browser connection coalescing (RFC 9113 §9.1.1): a
browser reuses one H2 connection for any origin covered by the served
certificate's dNSName entries (RFC 6125 §6.4.4: when SAN dNSName is present, the
CN is ignored). Misses are answered with 421 Misdirected Request
(RFC 9110 §15.5.20), which browsers handle by opening a fresh connection on the
right SNI. The SAN snapshot is captured once at handshake and stored on the mux
`Context` as `tls_cert_names`, shared by every stream through an `Arc`; it is
frozen for the connection's lifetime even if the operator swaps the certificate
mid-flight. Plaintext listeners have no certificate to compare against and
bypass the check.

### 4.2 ALPN and `disable_http11`

After the handshake, `HttpsSession::upgrade_handshake` (`crates/proto/src/https.rs`)
reads the negotiated ALPN protocol and picks the mux flavour:

- ALPN `h2` → HTTP/2 frontend;
- ALPN `http/1.1`, or no ALPN → HTTP/1.1 frontend.

Listener-level `disable_http11` (`ListenerBuilder::disable_http11`,
`crates/command/src/config.rs`) forces H2-only per listener. ALPN refusals are counted
under two keys so dashboards can split them by cause: `https.alpn.rejected.unsupported`
(the peer offered an ALPN Sōzu does not implement, e.g. `h3`) and
`https.alpn.rejected.http11_disabled` (the peer wanted `http/1.1` on a
`disable_http11` listener), both emitted by `HttpsSession::upgrade_handshake`.
The configuration validator refuses `disable_http11 = true` beside an
`alpn_protocols` list that still contains `"http/1.1"`
(`ConfigError::DisableHttp11WithHttp11Alpn`, returned by `ListenerBuilder::to_tls`,
`crates/command/src/config.rs`).

### 4.3 A refused handshake

A client that rustls refuses (no version, group or ALPN protocol in common, a
certificate it does not trust, a record it cannot read) gets the fatal alert that
says why, then the end of the stream. `TlsHandshake::refuse`
(`crates/proto/src/protocol/rustls.rs`) writes the alert once and waits for no room:
a client that reads nothing does not keep its session. With `crypto-openssl`, a
record that does not decrypt gets no alert, because rustls has none for the error
that this provider reports.

A connection that breaks behind the handshake ends the same way, at once: a record
that rustls cannot read, or a fatal alert of the client. The read fails with
`SocketResult::Error` (`FrontRustls::socket_read`, `crates/runtime-mio/src/socket.rs`), on
which the mux and `Pipe` close the session, and the close writes the alert.

### 4.4 Handshake telemetry

Successful handshakes report `tls.handshake_ms` as a histogram
(`TlsHandshake::record_handshake_duration_ms`). Failures are tagged with one
constant key per rustls error variant (`tls.handshake.failed.alert_received`,
`tls.handshake.failed.no_alpn`, …) so the metric cardinality stays bounded
under a misbehaving client (`handshake_failure_reason`,
`crates/proto/src/protocol/rustls.rs`).

## 5. PROXY-protocol pre-flight

When a frontend expects a HAProxy PROXY-protocol header (Sōzu behind a layer-4
load balancer), the session starts in `ExpectProxyProtocol`
(`HttpSession::new`, `crates/proto/src/http.rs`; `ExpectProxyProtocol::readable`,
`crates/proto/src/protocol/proxy_protocol/expect.rs`). That state reads the v1 / v2
header off the front socket, extracts the real client address, and transitions
the session into the downstream protocol (HTTP/1.1, HTTP/2 or raw TCP). A v2
header carrying the `LOCAL` command describes a connection the upstream proxy
originated itself: its address block is discarded (PROXY protocol
specification §2.2). A TCP listener then keeps the front socket's own
`peer_addr` (`ExpectProxyProtocol::into_pipe`, `RelayProxyProtocol::into_pipe`,
`TcpSession::build_pipe_from_preread`, `TcpSession::effective_session_address`);
an HTTP or HTTPS listener refuses the upgrade (`HttpSession::upgrade_expect` /
`HttpsSession::upgrade_expect` need both a source and a destination), so the
session closes before any request is read. The full lifecycle of the three
sub-state machines is in
[`crates/proto/src/protocol/proxy_protocol/LIFECYCLE.md`](../crates/proto/src/protocol/proxy_protocol/LIFECYCLE.md).

## 6. HTTP/1.1 request lifecycle

H1 runs on the mux: `HttpStateMachine` and `HttpsStateMachine` carry a `Mux`
variant, whose frontend is a `ConnectionH1`, wrapped in an `H1Shell` that owns
the socket (`crates/proto/src/protocol/mux/h1.rs`), driving a
[kawa](../crates/kawa/README.md) parser over a pooled buffer. The per-request state is an `HttpContext`
(`crates/proto/src/protocol/kawa_h1/editor.rs`) inside a `Stream`
(`crates/proto/src/protocol/mux/stream.rs`). The standalone `kawa_h1::Http` session that
used to own this path was removed on 2026-09-20 (sozu#1346).

### 6.1 Read and parse

`Mux::ready` (`crates/proto/src/protocol/mux/mod.rs`) hands a frontend READABLE edge to
`H1Shell::readable`, which reads into the stream's front buffer with one
`recv(2)` (a short read ends the read, §2.2) and runs `kawa::h1::parse` with
the `HttpContext` callbacks. kawa (0.7.2 and later) refuses a `Content-Length`
that is not `1*DIGIT` and ends a request that declares no body after its
headers (RFC 9112 §6.3 rule 7); `HttpContext::on_request_headers` rejects
ambiguous `Transfer-Encoding` framing (the CL.TE guard), keeps the two kawa
checks as defense in depth, rejects a request-target carrying a `#`, which
kawa admits and RFC 9112 §3.2 does not, then edits the request in place
(`kawa_h1/LIFECYCLE.md` §2):

- the forwarding headers (`X-Forwarded-For`, `Forwarded`, `X-Forwarded-Port`,
  `X-Real-IP` with `send_x_real_ip`) come from a `ForwardingHop` rendered once
  per connection and shared through `kawa::Store::Shared`, a reference-count
  bump per header; a client-supplied chain is extended into one exact-size copy
  ([#1643](https://github.com/sozu-proxy/sozu/pull/1643)). The listener's
  `forwarded_headers` mode picks which family is emitted — both by default,
  `X-Forwarded-*` only, `Forwarded` only, or neither
  ([#322](https://github.com/sozu-proxy/sozu/issues/322));
- the request id is rendered once on the stack and copied once into an
  `Rc<str>` that the generated `X-Request-Id`, the access log and both
  `Sozu-Id` headers share ([#1628](https://github.com/sozu-proxy/sozu/pull/1628)).

A parse error answers a default 400 (`set_default_answer`) before routing, so a
malformed request never reaches a backend.

The head has `request_timeout` to come whole, however its bytes are spaced:
from the start of the connection (the end of the handshake over TLS) for the
first request, from its own first byte for a later one. Past that deadline Sōzu
answers a 408 and closes. The body has no such deadline: `front_timeout` bounds
the silence between two of its bytes (`mux/LIFECYCLE.md` §7.1). A head that
fills the buffer (`buffer_size`) before its end is answered a 413 at once.

### 6.2 Route and gate

`Router::plan_connect` (`crates/proto/src/protocol/mux/router.rs`) routes the request
through `Router::route_from_request`: the frontend lookup walks the pattern trie
without allocating (`InlineTrieMatches` keeps up to 16 matched segments on the
stack, `crates/proto/src/router/pattern_trie.rs`), the authority is not copied unless a
host rewrite needs it, and the matched cluster id is a `ClusterId = Arc<str>`
shared with the route table
([#1594](https://github.com/sozu-proxy/sozu/pull/1594),
[#1629](https://github.com/sozu-proxy/sozu/pull/1629)). The per-frontend
Basic-auth check (`check_basic`, `crates/proto/src/protocol/mux/auth.rs`) runs here. The
per-(cluster, source-IP) admission gate, `consult_ip_gate`
(`crates/proto/src/protocol/mux/mod.rs`), tracks the session under that same shared id.
Then `Router::decide_after_gate` puts the request on the connection that only this
client may use, if the session has one (§6.6), or asks for a backend.

### 6.3 Choose a backend, then a connection to it

Each request chooses its backend: the sticky cookie first, then the policy of the
cluster. `Mux::connect_to_backend` then takes the first of these connections to that
backend, with no liveness probe:

1. one that the session holds already, an HTTP/2 one with room for a stream
   (`Router::open_connection`);
2. the one that came to rest last in the worker, whichever client used it before
   (`IdleBackends::check_out`, `crates/proto/src/protocol/mux/idle_backends.rs`):
   no system call;
3. a new one.

A session holds its connections in `Router::backends` (`BackendConnections`: the
first one inline, the others in a `BTreeMap`). A request that finds its HTTP/1.1
connection closed by the backend is sent again on a new one, from a copy of the
bytes it sent (`ReplayOnFreshBackend`, `mux/LIFECYCLE.md` §8.5). Keeping that copy
costs one allocation per request on a connection that
served before (the replay capture of `ConnectionH1::capture_request`).

A connection whose backend sent bytes no request asked for is not reused: past
the end of a response it is closed instead of kept, and while at rest it is
closed in the turn that reports the bytes, before any session runs (RFC 9112 §9.2,
`mux/LIFECYCLE.md` §3.2). Otherwise those bytes would answer the next request
written to it, which may be that of another client. The check reads the readiness the poller already recorded, and asks the socket,
with one `recv(MSG_PEEK)`, only when an input edge is recorded with no
request outstanding; a response that ended on a short read costs nothing
more.

To choose, `Mux::connect_to_backend` lends the router a `BackendSelector` for one
call; `BackendSelector::select` picks a backend through the cluster's
load-balancing policy over a borrowed `Candidates` view (no candidate `Vec`, no
`Rc` clone but the chosen one,
[#1557](https://github.com/sozu-proxy/sozu/pull/1557)). A new connection is
reserved on it, and `Mux::dial_backend` connects it
([#1684](https://github.com/sozu-proxy/sozu/issues/1684)). Under `HRW` or
`MAGLEV` the policy is handed the client affinity key `Router::plan_connect`
derived when it routed the request: the hash of the cluster's `affinity_header`
or `affinity_cookie` value, else of the client source IP, read and hashed in
place in the request buffer with no allocation
([#524](https://github.com/sozu-proxy/sozu/issues/524)). The connect itself is:
`socket(2)`, a non-blocking `connect(2)`, `setsockopt(TCP_NODELAY)` and
`epoll_ctl(EPOLL_CTL_ADD)` on a new slab token. The backend's identity is
interned once per session in the `BackendRegistry`, so a redial or a reuse
stamps the stream with a reference count, not a copy
([#1565](https://github.com/sozu-proxy/sozu/pull/1565),
[#1581](https://github.com/sozu-proxy/sozu/pull/1581)).

A dial that fails — at once, refused, still unanswered when the listener's
`connect_timeout` expires, or reporting `SO_ERROR` when the socket turns
writable (a WRITABLE edge alone does not prove the connection; `getpeername(2)`
tells an established socket from one still connecting) — is counted against
its backend (`backend.connections.error`, the retry policy's back-off) and
closed, and the request, of which no byte was sent, is linked again through
`EndStreamAction::Reconnect`. The next selection skips the backends that
already failed for that request (`Stream::tried_backends`), and the cluster's
`max_connection_attempts` (5 by default) bounds the attempts before a `503`
([#1800](https://github.com/sozu-proxy/sozu/issues/1800)). Routing runs once, on
the first attempt: a retry reuses its decisions and does not edit the request a
second time, so an operator request header reaches the backend that finally
serves it once. A connect timeout
reaches the session through the timer alone, so `Worker::timeout` runs the
`ready` pass that does this (`ProxySession::needs_ready_pass`).

### 6.4 Forward the request, read the response

`H1Shell::writable` on the backend position gathers the request's kawa
blocks into one `writev(2)` through `h2_transmit::gather` and `confirm`, over a
descriptor vector the connection keeps for its lifetime (`io_slices`,
[#1582](https://github.com/sozu-proxy/sozu/pull/1582)). The response is read the
way the request was, and `HttpContext::on_response_headers` captures the status
and — for a standard phrase — a `'static` reason, with no copy
([#1644](https://github.com/sozu-proxy/sozu/pull/1644)). The response goes to
the client in one `writev(2)` per pass, over the frontend connection's own
`io_slices`. A backend that ends a response early is handled per framing:
close-delimited bodies end cleanly at the EOF, anything else is truncated and
the client connection is closed (`ConnectionH1::terminate_close_delimited`,
`mux/LIFECYCLE.md` §8.4). A reset is no EOF, and truncates them all
(`ConnectionH1::cut_response`).

### 6.5 Access log

When the response completes, `Stream::generate_access_log`
(`crates/proto/src/protocol/mux/stream.rs`) records the metrics and emits one access-log
record. The line is rendered into the logger's reused buffer with no
allocation (`LogAddress` in `crates/command/src/logging/access_logs.rs`; `write_ulid`,
`EscapedUserAgent` and `write_status` in `crates/command/src/logging/display.rs`;
[#1592](https://github.com/sozu-proxy/sozu/pull/1592)), and leaves in one system
call per record on `tcp://`, `udp://`, `unix://` and `stdout` targets, or batched
in whole records by a `MultiLineWriter` on `file://` (one `write(2)` per 4 KiB,
about 0.1 per request; [#1552](https://github.com/sozu-proxy/sozu/pull/1552)).
Its `client_rtt` and `server_rtt` cells are read with
`getsockopt(TCP_INFO)` once per connection, at that connection's first logged
request, and repeated on every later line of the connection (`memoized_rtt`,
`crates/proto/src/protocol/mux/mod.rs`,
[#1634](https://github.com/sozu-proxy/sozu/pull/1634)).

### 6.6 Keep-alive or close

`ConnectionH1::handle_write` keeps the client connection only while both
`keep_alive_frontend` and `keep_alive_backend` hold, so a backend's
`Connection: close` also closes the client connection once the response is
flushed ([#1648](https://github.com/sozu-proxy/sozu/pull/1648)). So do a
response without a length, which only that close ends, and one that some
clients end before Sōzu does, such as a 205 with content, because they would
read the rest as the answer to their next request. Both announce it with
`Connection: close`, whatever the backend said
(`crates/proto/src/protocol/kawa_h1/LIFECYCLE.md` §2). The backend connection
closes behind an upgrade request that has a body, because some servers read that
body as another request. On keep-alive,
`HttpContext::reset` clears the request-scoped fields — the sticky-session
answer among them, so a request to a frontend that does not stick never
carries the previous request's `Set-Cookie`
([#1822](https://github.com/sozu-proxy/sozu/issues/1822)) — and installs the next
request's id, minted by `Context::next_request_id` from the pass's wall-clock
snapshot and the session's seeded RNG — no system call, no allocation
([#1635](https://github.com/sozu-proxy/sozu/pull/1635)) — while the session id,
the TLS state and the forwarding hop stay. A request
already pipelined behind the first is parsed, routed and edited on its own.

The backend connection does not stay with the client. Once its exchange is over,
`Mux::rest_backends` (`crates/proto/src/protocol/mux/mod.rs`) gives it to the worker,
at the end of the pass or as the session closes. It is **at rest** there, in
`IdleBackends`: open, in the epoll set, without a buffer. The next request to its
backend takes it, from any client. Otherwise it closes after `back_timeout`, when
its backend ends it, or when the worker needs its descriptor.

Some connections stay with their client and close with it: one that the client
authenticated with NTLM or Negotiate, one that carried a body its method gives no
meaning to, and an HTTP/2 one that left a request without any answer. "Shared backend
connections" in [`configure.md`](./configure.md) has the whole rule, and
`mux/LIFECYCLE.md` §3.4 how it is held.

### 6.7 What a request still costs

Measured on `c086b456` (release, `crypto-ring`, one worker, `file://` access
log, a `python3 -m http.server` backend on loopback, `curl`, 20 requests;
intentrace and an `LD_PRELOAD` descriptor tracer, method in
[`hot_path_zero_copy.md`](./hot_path_zero_copy.md) §2):

| Per request | One request per connection | Keep-alive (20 requests, one connection) |
|---|---|---|
| system calls (intentrace) | 18.45–18.85 | 9.65 plaintext, 10.70 over TLS |
| of which per connection | `accept4` ×2, `socket`, `connect`, `setsockopt` (backend `TCP_NODELAY`), `epoll_ctl` ADD ×2, `close` ×2, `getsockopt(TCP_INFO)` ×1 (the test backend closes before the second is read) | the same, once per connection (0.05 per request each); over TLS also the handshake (§4) |
| of which per request | `recvfrom` ×2, `writev` ×2, `epoll_wait` ×4–5, `write` ×0.1 (log) | `recvfrom` ×3, `writev` ×3, `epoll_wait` ×3, `write` ×0.1 (the third read/write pair is the test backend sending headers and body separately) |
| heap operations (malloc + calloc + realloc + memalign) | 39.95–40.35, 15 793–16 069 bytes | 7.80 plaintext (1 322 bytes), 20.25–20.30 over TLS (3 638–3 640 bytes) |

There is no `shutdown(2)` when the peer has already closed (§11), no
`EPOLL_CTL_DEL`, no `getpeername(2)`, no per-connection `setsockopt` on the
frontend and no read that ends in `EAGAIN`.

The test backend speaks HTTP/1.0 and closes after each response. With one that keeps
its connections, a client that sends one request per connection finds one at rest
([#124](https://github.com/sozu-proxy/sozu/issues/124)): the `socket`, `connect`,
`setsockopt`, `epoll_ctl` and `close` of the backend side are gone from its request.

## 7. HTTP/2 request lifecycle

An `h2` ALPN makes the mux frontend a `ConnectionH2`, wrapped in an `H2Shell`
that owns the socket (`crates/proto/src/protocol/mux/h2.rs`). On an HTTP listener with
`h2c_prior_knowledge`, the session first peeks at the connection's first bytes
(`H2cPrefaceSniff`, `crates/proto/src/protocol/h2c.rs`) — a `recvfrom(MSG_PEEK)` per
readable event until it decides, consuming nothing — and the HTTP/2 preface
builds the same `ConnectionH2` over the cleartext socket
(`HttpSession::upgrade_sniff`, `crates/proto/src/http.rs`); a byte that diverges from
the preface builds the HTTP/1.1 frontend of §6. The shell holds the only
OS handles; the connection core holds the wire state: HPACK encoder and decoder
(the in-tree sans-io codec, `crates/kawa/src/protocol/h2/hpack/`), flow-control
windows, the GOAWAY/drain state and the flood detector. A `Context`
(`crates/proto/src/protocol/mux/mod.rs`) owns the `Vec<Stream>` whose buffers carry each
request and response; the two are linked by `GlobalStreamId = usize`.

### 7.1 Preface and settings

The server preface — SETTINGS, the stream-0 WINDOW_UPDATE that enlarges the
connection window, and the ACK of the client's SETTINGS — leaves in one
`writev(2)` ([#1558](https://github.com/sozu-proxy/sozu/pull/1558)). Every
control frame goes through the connection's ordered output queue, `H2Output`
(`crates/proto/src/protocol/mux/h2_output.rs`), which holds 128 bytes inline and spills
to the heap only under backpressure
([#1625](https://github.com/sozu-proxy/sozu/pull/1625)).

### 7.2 Frames, HPACK and streams

Reads are exact-sized (a 9-byte header, then the payload) and served from
rustls's plaintext before any `recv` (§2.2). HEADERS are decoded by the in-tree
HPACK decoder, which calls back per field with slices borrowed from the block,
a table or one scratch buffer, and decodes Huffman strings through a
compile-time state machine with no allocation
([#1620](https://github.com/sozu-proxy/sozu/pull/1620)); `pkawa` turns the
fields into a kawa request and validates the pseudo-headers. Each stream gets
its own request id from `Context::next_request_id`. Routing, the gate and the
backend connection are the H1 ones (§6.2, §6.3).

### 7.3 Backends and the write pass

The H2 frontend's streams share the session's backend connections: H1
backends carry one request at a time, an H2 backend multiplexes the
concurrent streams of this one frontend connection. While it has a stream, a
backend connection belongs to one `Mux` session (`Mux::router`), and never
carries the streams of two client connections at once. Once it has none, it goes
to rest and another client may have it (§6.6).

`H2Shell::write_streams` prepares each stream's frames, then writes the output
queue followed by the stream's `kawa.out` blocks as `IoSlice`s into one
`writev(2)` (`h2_transmit::gather_after`), over the shell's reused `io_slices`
([#1578](https://github.com/sozu-proxy/sozu/pull/1578)): a response's HEADERS
and DATA leave together. Stream frames stay zero-copy. The output queue
copies the rest of a frame that a partial write cut, bounded to one frame or
one header block, so a removed stream never leaves half a frame on the wire.
When SETTINGS arrive while the socket is full, it also copies the frames that
the waiting stream had already encoded, one stream buffer at most: they leave
ahead of the acknowledgement.
Flow control debits the windows when DATA is prepared and gives the credit
back when that DATA is dropped unsent (`H2FlowControl::refund_send_window`,
[#1646](https://github.com/sozu-proxy/sozu/pull/1646)); a header block dropped
after encoding resets both HPACK tables (`Encoder::reset_table`,
[#1630](https://github.com/sozu-proxy/sozu/pull/1630)).

### 7.4 Access log and stream recycle

Each finished stream logs one record as in §6.5; the frontend's `client_rtt`
is sampled at the connection's first logged stream and reused by every later
one (`ShellEndpoint::local_rtt`,
[#1598](https://github.com/sozu-proxy/sozu/pull/1598),
[#1634](https://github.com/sozu-proxy/sozu/pull/1634)). A finished slot becomes
`StreamState::Recycle` and is reused by the next stream; its buffers go back to
the pool (`mux/LIFECYCLE.md` §3.3).

### 7.5 Closing an H2 connection

A GOAWAY from the client, an idle timeout or a soft stop ends the connection
with Sōzu's final GOAWAY. On a TLS frontend that GOAWAY and the `close_notify`
behind it leave in one `writev(2)` (`H2Shell::flush_output_to_socket`,
`ConnectionH2::output_flush_closes_connection`, `SocketHandler::socket_write_then_close`,
[#1608](https://github.com/sozu-proxy/sozu/pull/1608)); the rest of the close is
§11. An idle timeout has one exception: a client that never finished its preface
and its SETTINGS gets no GOAWAY, since the SETTINGS of Sōzu, which come before
anything else, have not left either (`ConnectionH2::goaway_before_idle_close`).

The final GOAWAY names the last stream that Sōzu may have acted on. A request
with a higher id, such as one that crossed the GOAWAY of an idle timeout, was
not looked at: the client may send it again on another connection
(RFC 9113 §6.8).

### 7.6 What a request still costs

Same rig as §6.7, TLS listener with ALPN `h2`:

| Per request | One request per TLS connection | 20 streams on one connection |
|---|---|---|
| system calls (intentrace) | 40.15–40.75 | 13.55 |
| per-connection share | `accept4` ×2, `getrandom` ×15 (`crypto-ring` only), `writev` ×4 (handshake flight, tickets, preface, GOAWAY with `close_notify`), `getsockopt(TCP_INFO)` ×1, `epoll_ctl` ADD and `close` of the frontend socket | spread over the 20 streams (`getrandom` 0.75, `accept4` 0.10 per request) |
| per request | `recvfrom` ×4 (client flights and the backend response), `writev` ×2 (request to the backend, HEADERS+DATA to the client), `epoll_wait` ×5–6, and the backend's `socket`, `connect`, `setsockopt`, `epoll_ctl` ADD and `close` | `recvfrom` ×2.10, `writev` ×2.20, `epoll_wait` ×3.15, and one backend connection per stream, since `python3 -m http.server` answers one request per connection |
| heap operations | 240.60–241.75, 47 559–47 963 bytes | 41.15–42.00, 4 792–4 825 bytes |

## 8. The mux session

### 8.1 What a session allocates once

A mux session is one heap object. Its setup no longer allocates per request on
a one-request connection: the first backend connection is inline in
`BackendConnections` rather than in an 18 KiB `BTreeMap` leaf
([#1612](https://github.com/sozu-proxy/sozu/pull/1612)); the frontend's timer
handle is a named field of `MuxTimeouts` and the backends' live in an
`InlineTokenMap`, as does the reverse index `Context::backend_streams`
(`LinkedStreams` holds the first stream inline,
[#1614](https://github.com/sozu-proxy/sozu/pull/1614)); the 48 KiB debug-event
ring (`DebugHistory`, `crates/proto/src/protocol/mux/debug.rs`) is reserved on the first
push, which only a `debug_assertions` build makes
([#1591](https://github.com/sozu-proxy/sozu/pull/1591)). What remains per
connection is the session object itself, the stream slot, the registry entry
and the write descriptors, each sized for one.

### 8.2 One pass

`Mux::ready_inner` takes one clock snapshot per iteration of its outer loop
(`mux/LIFECYCLE.md` §7.5), services the frontend and every
backend whose readiness has work, sweeps the backends found dead (their tokens
collect in `Router::dead_backends`, reused across passes) and settles the
per-backend accounting through `BackendRegistry::apply_all`, whose ledger keeps
its capacity. The loop repeats while any connection still has interest and an
event, bounded by `MAX_LOOP_ITERATIONS`: it stops once the frontend has no
READABLE, WRITABLE or ERROR interest with a matching event and no backend has
work: READABLE or WRITABLE interest with a matching event, or a HUP or ERROR
the dead-backend sweep has yet to act on, such as the HUP sozu raises itself
when it drops a backend that broke the protocol. A dead backend kept for the
bytes it still has to deliver is not work: it waits for the client to drain
them ([#1819](https://github.com/sozu-proxy/sozu/issues/1819)). A call that
reaches the bound after moving at least one stream byte per budgeted
iteration, out to either peer or in from an HTTP/2 DATA frame, is a transfer
whose client and backend both keep up: it yields with its readiness intact,
counted in `http.mux.loop_budget_yield`, and the server runs `ready` again
after its next poll, which it does not block, so the other sessions are served
between two budgets and the transfer is not cut
([#1906](https://github.com/sozu-proxy/sozu/issues/1906)). Reaching the bound
without moving any is a bug, counted in `http.infinite_loop.error` and logged as a warning:
the session waits for its next writable event while output is queued for the
client, and is closed otherwise, or when the bound is reached again with no
byte written to the client since. A frontend HUP is not work the loop can progress: each
iteration closes the session on one once no output is left to flush, except on
a lingering frontend, which drains the client's last bytes to the EOF first
([#1774](https://github.com/sozu-proxy/sozu/issues/1774)). The HUP is also how
a client's half-close arrives (`EPOLLRDHUP`): while input is still unread, a
stream whose request was received whole owes a part of its response, or a page
that Sōzu wrote itself is on its way
(`Mux::frontend_exchange_in_flight`), neither the entry check nor the in-loop
check closes the session or queues `close_notify`, and the session closes once
the response is complete. A request left incomplete at the client's EOF, and not
answered yet, closes the session at once. So does an HTTP/2 response that waits for a window when
nothing else is in flight: no WINDOW_UPDATE follows the EOF
(`ConnectionH2::waits_for_window`). A full hang-up closes it whatever is in
flight or left to flush (`Mux::client_is_gone`). A
hang-up is ERROR or WRITE_CLOSED: `Ready::from(&Event)` raises WRITE_CLOSED
for mio's `is_write_closed` (`EPOLLHUP` or `EPOLLERR`), which a half-close
(`EPOLLRDHUP` alone) never raises. ERROR alone is not enough, because a reset
whose error a `read` or `write` consumed first is reported as `EPOLLHUP`
without `EPOLLERR`. A write to the client that fails closes the session as
well, on H1 (`ConnectionH1::client_write_failed`) and on H2 (`H2Shell::writable`), and
the connection then reports nothing left to flush, so the delayed close does
not wait for a flush that cannot happen
([#1779](https://github.com/sozu-proxy/sozu/issues/1779),
[#1792](https://github.com/sozu-proxy/sozu/issues/1792)). A read from the client
that fails closes it too, and records ERROR, on H1 (`ConnectionH1::handle_read`) and on
H2 (`ConnectionH2::handle_read`).

## 9. TCP (pipe) session lifecycle

`TcpProxy` sessions run `TcpSession` (`crates/proto/src/tcp.rs`), a small state machine:
an optional `SniPreread` on an SNI-routed listener
([`tcp_preread/LIFECYCLE.md`](../crates/proto/src/protocol/tcp_preread/LIFECYCLE.md)),
an optional PROXY-protocol stage (expect, send or relay), then a `Pipe`
(`crates/proto/src/protocol/pipe.rs`) that copies bytes both ways without parsing them.
A WebSocket upgrade on an H1 connection ends in the same `Pipe`. `Pipe::from_mux`
hands it the events that the mux was given and did not use, and the read that the
mux put off because its buffer was full: the kernel gives none of them again. It
hands over the bytes too: for each side, what the mux had parsed and not written
yet, then what it had not parsed. A backend may answer its `101` before it took the
whole request, and the end of that request then leaves through the pipe, ahead of
the new protocol.

A TCP session has exactly one frontend deadline, a `TimeoutContainer` owned by
`TcpSession` (`TcpSession::container_frontend_timeout`), and one wheel entry
under the frontend token. The `Pipe` of a TCP session is built without a
frontend timer, whichever stage it comes from, and the session resets its own
before dispatching every `Pipe::readable` and `Pipe::backend_readable`.
`ExpectProxyProtocol` is shared with HTTP and HTTPS, which keep their deadline
in it, so a TCP session gives it an empty container; a clone of the session's
would share its wheel handle but not its entry, and a reset only the session
performs would leave that entry live as a second one, fired later at whichever
session has inherited the token.

Once the backend is connected, `front_timeout` and `back_timeout` form one idle
timeout. A read from either side restarts both timers
(`TcpSession::readable`, `TcpSession::back_readable`, and
`Pipe::reset_timeouts` for a WebSocket), and the first one to fire closes the
session, so the shorter value applies: 30 seconds with the defaults. Sōzu does
not know the protocol it copies, and a connection on which only one side talks is
not idle. An operator who wants to keep idle connections longer raises both.
`test_tcp_idle_session_ends_at_the_shorter_timeout` and
`test_tcp_session_stays_open_while_one_side_sends`
(`crates/testing/e2e/src/tests/tcp_tests.rs`) hold the rule.

`TcpSession::front_hup` closes every state before the `Pipe`, so `TcpSession::ready_inner`
reads the pending bytes of the three states that decide on what the client sent
before it acts on one: `ExpectProxyProtocol`
([#1823](https://github.com/sozu-proxy/sozu/issues/1823)), an undecided
`SniPreread` and `RelayProxyProtocol`. A client that queues its first bytes and
half-closes behind them is reported as one `READABLE | HUP` event, and an empty
accumulator on that event is not an empty connection: for `SniPreread` it would
be closed as a silent health check although its ClientHello is queued in the
kernel (`tcp_preread/LIFECYCLE.md` §9).

The two PROXY states that dial before they upgrade, `RelayProxyProtocol` and
`SendProxyProtocol`, owe the backend a request that the HUP must not drop. The
pass that dials returns before the connect completes (for a send session the
first readiness pass, for a relay session the one that parses its header), so
the HUP is still pending when it does. `TcpSession::defers_frontend_hup` holds
it: for a relay session once its header is parsed, for a send session always,
since it reads nothing and cannot tell a bare connect from a request queued
ahead of the FIN. The HUP stays in the readiness `event`, out of the dispatch
loop's frontend interest so that it does not count as work, until the header is
written and the session upgrades; `Pipe::frontend_hup` then keeps the session
alive while the request is in flight, and closes it otherwise. A relay client
that half-closes inside its header never reaches that state and closes at once,
without having dialed. A send client that connects and closes without a byte
costs the backend one connection that carries only the PROXY header. The wait
ends with the backend connect, its `connect_timeout` or the frontend timeout,
and an ERROR still closes at once.

1. **Accept** as in §3; the listener's `TCP_NODELAY` and the accepted address
   apply unchanged.
2. **Connect.** `TcpSession::connect_to_backend` resolves the cluster (the
   SNI-routed one, else the listener's), passes the per-(cluster, source-IP)
   gate, picks a backend through the same `Candidates` view as the mux — under
   `HRW` or `MAGLEV`, keyed on the client's source IP, the PROXY-v2 source when
   the cluster expects one ([#524](https://github.com/sozu-proxy/sozu/issues/524)) —
   and dials it: `socket(2)`, `connect(2)`, `setsockopt(TCP_NODELAY)`,
   `epoll_ctl(EPOLL_CTL_ADD)`. The session keeps the chosen `Backend`
   (`TcpSession::backend`) until `TcpSession::remove_backend` releases it. A
   connect refused after `EINPROGRESS` shows up as a HUP on the connecting
   socket: `TcpSession::fail_backend_connection` bumps `Backend::failures`,
   arms `Backend::retry_policy` (which keeps the backend out of selection for
   its back-off window) and counts `backend.connections.error`, then the
   connect is retried while the cluster's `max_connection_attempts` (5 by
   default) lasts. A connect that fails at once (no route, no local port left, no
   service on the backend's `unix_path`) leaves no socket to hear from:
   `BackendMap::backend_from_cluster_id` counts it against the backend, and
   `TcpSession::dial_backend` dials the next one in the same pass, within the
   same budget. What the client sends in the meantime waits in the session's
   buffer: `TcpSession::hold_connecting_backend` keeps the session from writing
   to a connecting socket, since that write could take the refusal and close the
   session without a retry. A connect still unanswered when `connect_timeout`
   expires reaches the session through the backend timer alone, and
   `Worker::timeout` runs no `ready` pass for TCP: `TcpSession::timeout`
   charges the backend itself with the same `TcpSession::fail_backend_connection`
   and closes the session, without a retry. A connect that completes
   resets the retry policy (`TcpSession::set_back_connected`). The gate and
   the affinity key both read the PROXY-v2 source of the session's own header,
   so a session that relays one (`RelayProxyProtocol`) is dialed only once it
   has parsed that header, in the pass that reads it, and a session that
   expects one (`ExpectProxyProtocol`) is dialed from the `Pipe` it upgrades
   to: neither is ever charged to the address of the load balancer that sent
   the header (`crates/proto/src/protocol/proxy_protocol/LIFECYCLE.md` §2.2).
3. **Relay.** On Linux with the `splice` feature, a `Protocol::TCP` pipe
   takes a `SplicePipe` (`splice_pipe`, `crates/runtime-mio/src/splice.rs`) when it is created: an idle pair
   from the worker's pool when there is one, at no system call, otherwise a new
   one, two `pipe2(2)` and four `fcntl(2)` (`F_SETPIPE_SZ` and `F_GETPIPE_SZ`
   on each pipe). The payload then moves socket → pipe → socket with `splice(2)` and
   never enters user space; bytes buffered before the pipe existed drain first
   (`tcp_preread/LIFECYCLE.md` §8). Without splice, or on a WebSocket pipe, the
   `Pipe` copies through its two pooled buffers with `recv`/`send`.
4. **Close.** A HUP on either side drains what is in flight
   (`Pipe::frontend_hup`, `Pipe::backend_hup`). A backend HUP that finds
   response bytes still queued adds the frontend's WRITABLE interest and never
   its WRITABLE event: the write that just met `EAGAIN` cleared that event, and
   setting it again would defeat the pass's break guard (backend HUP, frontend
   interested in WRITABLE, no WRITABLE event), which parks the session until the
   client's next `EPOLLOUT` edge. Re-arming it made every iteration retry the
   failing write until `MAX_LOOP_ITERATIONS` and close the session with the
   tail undelivered. A backend that takes no more of the request, because it
   refused an upload and closed, ends the same way
   (`Pipe::close_backend_write_side`): the client is not read any more, and the
   session closes once it has what the backend sent before. The `Pipe` logs the session
   once, from whichever of its handlers ends it (`Pipe::log_request_success`
   or `Pipe::log_request_error`, both through `Pipe::log_request`:
   `getsockopt(TCP_INFO)` on each side), or from `TcpSession::close` when Sōzu ends
   the session itself. A session that ends before it has a pipe is logged the same
   way by `TcpSession::log_request`, once it may call a backend. The backend address it logs is the
   one recorded when the backend was chosen, not a `getpeername(2)`:
   `Pipe::new` takes it from the `Backend` a WebSocket upgrade hands over, and
   `TcpSession::connect_to_backend` passes the address it dials through
   `Pipe::set_backend_address`, overwritten when a failed connect is retried
   on another backend ([#1657](https://github.com/sozu-proxy/sozu/pull/1657)).
   For a connected backend it is the address `getpeername(2)` returned; a
   backend still connecting or already reset, where that call failed with
   `ENOTCONN` and the log showed none, now logs the dialed address, as the
   mux does. A session that sends or relays a PROXY protocol header dials before
   it has a pipe: `TcpSession::name_backend_of` gives the pipe the id and the
   address of the backend at the upgrade. `TcpSession::close` then shuts both
   sockets down with
   `Shutdown::Both` — correct on a plaintext relay, which has no TLS send
   buffer to truncate — and closes them, without an `EPOLL_CTL_DEL` (§11).
   Dropping the `SplicePipe` returns it to the worker's pool when the pool has
   room and both of its pipes are empty: its pending counters must read zero,
   then one `ioctl(FIONREAD)` per pipe must confirm it, so a pair still holding
   a byte of this session never serves another one. A pair holding bytes, or
   one beyond the pool's 32 idle pairs, closes its four descriptors.

A WebSocket `Pipe` (`ws://` and `wss://`) is closed by its HTTP or HTTPS
session, not by `TcpSession`, and ends in three further ways. `Pipe::ready`
hands a frontend HUP to `Pipe::frontend_hup`, as `TcpSession` does, so a
client's last frame that reaches the kernel with its FIN is read and forwarded
before the session closes; every exit of `Pipe::ready` that returns `Close`,
the frontend `ERROR` and the loop limit included, writes the access log line and
the end-of-session metrics once, and so does `Pipe::close` for a session that a
soft stop or `sozu cluster close-sessions` ends. On `wss://`, `FrontRustls::socket_write`
reports plaintext written as soon as rustls has absorbed it, and what the kernel
refused (at most 64 KiB) stays inside rustls: `Pipe::check_connections` counts
`Transport::socket_wants_write` as response in flight, `Pipe::writable`
flushes rustls on a WRITABLE edge that finds `backend_buffer` empty
(`Pipe::flush_frontend_records`, then the same `check_connections` gate as any
other drain), and `Pipe::backend_hup` keeps the session for the next WRITABLE
edge instead of closing over those records.

A `wss://` tunnel with nothing left to carry (`Pipe::end`) then tells its client so:
`Pipe::say_goodbye` queues the TLS `close_notify` and flushes it, before
`HttpsSession::close` shuts the write side down. A client sees `Ok(0)` and not an
`UnexpectedEof`. The last bytes of the backend can fill the client's socket, which then
refuses the `close_notify`. The session waits for the next WRITABLE edge, and carries
nothing more in the meantime. The timeouts of the tunnel run on and bound this wait. The
access log line comes when the session closes, and is a success whatever ended the wait.
A tunnel that Sōzu ends itself, at a timeout or a stop, does not wait: `Pipe::close`
queues the `close_notify` and offers the socket what rustls holds, once
(`drain_tls_close_notify`, `crates/proto/src/protocol/mux/shared.rs`, bounded to 16 empty
writes). A plaintext frontend has neither a `close_notify` nor records to flush, so
`ws://` and TCP make no call for it.

Measured on the same rig as §6.7, `curl` through a TCP listener to the same
backend, one connection per request. The `c086b456` column is the closing
measurement; the #1657 columns come from its own pair of release binaries
(`f5136d67` and the branch), 20 sessions, two passes per instrument:

| Per connection | `c086b456` | #1657 before (`f5136d67`) | #1657 after |
|---|---|---|---|
| system calls (intentrace) | 36.05–36.15 | 36.10–36.25 | 33.05–33.10 |
| system calls (descriptor tracer) | — | 37.30–38.30 | 33.85–34.35 |
| `splice` | 6.05–6.15 (6.70–6.85 under the descriptor tracer) | 6.10–6.25 | 6.05–6.10 |
| `epoll_wait` | 3.95 | 3.95 | 3.95 |
| `epoll_ctl` | ×4 (2 ADD, 2 DEL) | ×4 (2 ADD, 2 DEL) | ×2 (ADD only) |
| `getpeername` | ×1 | ×1 | 0 |
| other setup and teardown | `accept4` ×2, `socket`, `connect`, `setsockopt`, `pipe2` ×2, `fcntl` ×4, `shutdown` ×2, `getsockopt` ×2, `close` ×6 | same | same |
| heap operations | 14.45, 3 778 bytes | — | — |

Reusing the pipes changes the setup and teardown row. Measured with the same
rig on `34d5e71f` (#1657 merged) and on the change, release, 20 sequential
`curl`, two interleaved passes each (load1 21.7–22.1): 34.90 / 34.10 →
**26.85 / 25.75** system calls per connection; `pipe2` 2.00 → 0.10, `fcntl`
4.00 → 0.20 (the first connection of the worker still creates its pair),
`close` 6.00 → 2.00, `ioctl` 0 → 2.00, the rest unchanged but for the
timing-dependent `splice` and `epoll_wait`. After 1 000 further connections the
worker holds one idle pair, four pipe descriptors.

## 10. UDP flow lifecycle

UDP has no connection and no accept. One `UdpListenerSession` per listener
(`crates/proto/src/udp.rs`) serves every client; the pure core `UdpManager`
(`crates/proto/src/protocol/udp/manager.rs`) keeps a flow table keyed on the client's
source address. The full workflow — admission, selection inside the core,
symmetric NAT return through one connected upstream socket per flow, teardown
on idle or request/response caps — is in
[`udp/LIFECYCLE.md`](../crates/proto/src/protocol/udp/LIFECYCLE.md). Its costs, read from
the code (only the new-flow cost was traced):

- **per client datagram:** one `recvfrom(2)`, one owned copy of the payload
  into the forwarded `Transmit`, one `send(2)` on the flow's connected socket;
  each readiness burst ends with one `recvfrom` that answers `EAGAIN`, since a
  datagram socket offers no short-read proof. A longer burst is cut in passes of
  64 datagrams (`DATAGRAMS_PER_PASS`): between two of them the worker polls its
  other sockets, as after a yield of `Mux::ready_inner` (§8);
- **per backend reply:** one `recv(2)`, one copy, one `sendto(2)` on the
  listener socket; a pending ICMP error costs one more `recv`, which returns it
  (`ECONNREFUSED`) ahead of the replies already queued, and the drain goes on
  past it to `EAGAIN` (§6 of the UDP `LIFECYCLE.md`);
- **per new flow:** `udp_connect` (`crates/runtime-mio/src/socket.rs`) issues `socket(2)`,
  born non-blocking and close-on-exec (`SOCK_NONBLOCK | SOCK_CLOEXEC`),
  `bind(2)` and `connect(2)`; the shell then registers the socket
  (`epoll_ctl(EPOLL_CTL_ADD)`) and takes the flow's slab slot. That is four
  calls on a Linux release build, traced with `intentrace -p` (nine before:
  two `fcntl(2)` set `O_NONBLOCK`, and an `fcntl`, a `getsockname(2)` and a
  `getpeername(2)` fed post-condition checks that now run only with
  `debug_assertions`). Other platforms keep the `set_nonblocking` pair.
  **Per closed flow:** `EPOLL_CTL_DEL` and `close(2)`.

## 11. Closing a session

A session ends when:

- an H1 response completes and either side closes the connection;
- an H2 connection ends on GOAWAY, after its streams drain;
- a protocol error, a flood violation or a timeout forces the close;
- its client stops reading: during a whole `front_timeout`, it took nothing of
  what Sōzu holds for it (`Mux::client_stopped_reading`,
  `crates/proto/src/protocol/mux/mod.rs`; `mux/LIFECYCLE.md` §7.1);
- the zombie checker decides it is wedged.

On a TLS frontend the close path shuts down the **write side only**
(`mux::shutdown_write` in `HttpsSession::close`, `crates/proto/src/https.rs`, mirrored in
`HttpSession::close`, `crates/proto/src/http.rs`). `Shutdown::Both` is forbidden there: it
includes `SHUT_RD`, which discards unread data in the receive buffer (the
client's GOAWAY, ACKs, trailing TLS records), and on Linux the `close()` that
follows then sends a TCP RST instead of a FIN, destroying the TLS records the
drain loop just flushed. The plaintext TCP relay keeps `Shutdown::Both`
(`TcpSession::close`, `TcpSession::close_backend`, §9).

`shutdown_write` (`crates/proto/src/protocol/mux/mod.rs`) also skips the `shutdown(2)`
once the peer has closed its side, on the front socket and on every backend
socket of `Mux::close` and of the dead-backend sweep
([#1603](https://github.com/sozu-proxy/sozu/issues/1603)). The peer has closed
when its connection's readiness carries HUP — `EPOLLRDHUP`/`EPOLLHUP` from the
event loop, or an H1 backend read that met the EOF — or, on a TLS frontend,
when a read met the client's EOF or `close_notify`
(`FrontRustls::peer_disconnected`); a backend Sōzu drops on its own
(`BackendStatus::Disconnecting`) keeps its shutdown. Nothing changes on the
wire: the `close()` that follows is the descriptor's last, and Linux's
`tcp_close` sends the FIN after the queued bytes itself (or a RST when unread
data remains), with or without a prior `shutdown(SHUT_WR)`. HAProxy skips the
socket shutdown on the same condition (`conn_sock_shutw`,
`include/haproxy/connection.h`). The TLS `close_notify` is kept: RFC 8446 §6.1
requires it before the write side closes, whether or not the peer sent its own.

An H1 backend read that meets the EOF records HUP (`ConnectionH1::handle_read`,
[#1603](https://github.com/sozu-proxy/sozu/issues/1603)), so the dead-backend
check closes the backend without waiting for the `EPOLLRDHUP` edge. Since
[#1606](https://github.com/sozu-proxy/sozu/issues/1606) a short read stops the
read, so the last bytes and the EOF no longer come back from one `recv`: the
EOF is read by a later `readable`, in the same pass when the event already
carried HUP, one `epoll_wait` round later when the FIN landed after that
`epoll_wait` returned (§2.2). A frontend read leaves HUP to the event loop, with
one exception. A client over TLS can end with a `close_notify` alone, and keep its
TCP connection open until it has the one of Sōzu (RFC 8446 §6.1): no event reports
that end, so the read that finds it records HUP (`record_close_notify`,
`crates/proto/src/protocol/mux/shared.rs`). A frontend HUP closes the whole session
once no exchange is in flight.

The sockets of an HTTP or HTTPS session are **not** deregistered from epoll
([#1567](https://github.com/sozu-proxy/sozu/issues/1567)). Each one closes when
its owner drops: a dead backend connection at the end of the dead-backend
sweep of `Mux::ready_inner`, and the front socket plus every remaining backend
when the session itself drops, which `shut_down_sessions_by_frontend_tokens`
(`crates/proto/src/server.rs`) does before the loop's next `epoll_wait`. Linux removes a
file from every epoll set on its last close, so an `EPOLL_CTL_DEL` just before
that close costs a system call and removes nothing. The argument needs the
close to be the *last* one: a duplicated descriptor would keep the file, and
its registration, alive under a slab token that may already belong to a new
session. What the close cannot reach is the result being walked: the slab
hands the most recently freed key to the next allocation, so a backend dialed
later in the same `epoll_wait` result can take a token freed a moment earlier
while that result still carries an event of the closed socket. Another session
can dial it ([#1877](https://github.com/sozu-proxy/sozu/issues/1877)), and so
can the session that closed the socket: an HTTP/2 client resets a request and
sends another in one segment. Read as an event of the new socket, a HUP is a
failed dial, and the backend is put aside for its back-off. So `SessionSlab`
(`crates/proto/src/session_slab.rs`) notes the turn in which it gives each key,
`Worker::turn` begins one each time `epoll_wait` returns, and
`Worker::ready_if_same_socket` drops an event whose token was given in the
current turn: the socket behind it was not in the epoll set when the result
was made. Nothing duplicates a session socket: there is no `dup` or `try_clone`
of one, a worker never forks, and SCM_RIGHTS (`crates/command/src/scm_socket.rs`)
carries only listeners. mio keeps no per-source state on epoll or kqueue that a
deregister would release, and BSD also drops a descriptor's kevents on close.
`closed_sessions_leave_their_sockets_to_close` (`crates/proto/src/http.rs`) and
`close_leaves_backend_sockets_to_their_last_close`
(`crates/proto/src/protocol/mux/mod.rs`) pin it by reading the kernel's epoll table from
`/proc/self/fdinfo`.

The raw TCP proxy closes the same way since
[#1657](https://github.com/sozu-proxy/sozu/pull/1657): `TcpSession::close` and
`TcpSession::close_backend` free the slab slots and shut both sockets down with
`Shutdown::Both` as before, without an `EPOLL_CTL_DEL`. Nothing changes for the
peer: the deregister is local to the epoll instance, and the `shutdown(2)` and
`close(2)` calls, their order and the socket options are the same, so the FIN,
a RST on unread data and the bytes in flight are unchanged. `close_backend` also
runs when a backend connect fails and is retried (`TcpSession::ready_inner`):
`TcpSession::dial_backend` either installs the new socket, which drops the old
one in the same pass, or closes the session (`handle_connection_result`), so the
old socket's last close still comes before the next `epoll_wait`.
`closed_tcp_sessions_leave_their_sockets_to_close`
(`crates/proto/src/tcp.rs`) pins it the same way.

## 12. Soft stop, hard stop and GOAWAY

A soft stop (`sozu shutdown`, a worker upgrade, or `SIGTERM` to the main
process, [#1555](https://github.com/sozu-proxy/sozu/issues/1555)) stops the
listeners from accepting — each proxy's `soft_stop` (`HttpProxy::soft_stop`
and its siblings) deregisters and drops its listener sockets, and keeps its
listeners. A TCP connection that was accepted and still waits for its session
gets none: `Worker::create_sessions` closes it. An HTTP or HTTPS one gets its
session, since its client may have sent a request already. The worker then calls
`Worker::shut_down_sessions` once per event-loop turn: each session's
`ProxySession::soft_stop_drain` says whether it may close now. For every session
but a draining TCP or WebSocket one (below), that is its `shutting_down` answer.
A session whose connection is still opening is not asked yet.

- **A connection that is opening.** No other worker can serve an HTTP or HTTPS
  client that connected before the stop and has asked for nothing since
  (`ProxySession::awaits_first_request`): its PROXY header, its TLS handshake,
  its first request head or its HTTP/2 preface is under way, or nothing came
  behind them. Closing it would cost the client its request, so it goes on for
  `FIRST_REQUEST_GRACE` (2 s) after the stop (`Worker::first_request_by`), as long
  as the session had an event within the last two seconds: a client that went
  quiet, as the spare connections of a browser are, does not hold the worker. A
  client that has not sent a byte yet only has `FIRST_BYTES_GRACE` (50 ms) from
  the start of its session, and nothing when the pool has no buffers to spare.
  Both times run up to the date by which the worker has heard its peers
  (`turn::Heard`), so that one that was held up reads what its clients sent
  before it gives them up. A session that comes out of the accept queue while the
  worker stops is heard once as well, even with no time left: its request may
  have waited in its socket. Once the request is there, the session drains as the
  others do: the client is answered, and told `Connection: close` or `GOAWAY`. A
  connection that has carried a request is never an opening one.
- **H2.** The first call sends the advisory `GOAWAY(NO_ERROR, 2^31-1)` at once
  and flushes it (`ConnectionH2::graceful_goaway`), even while a peer header
  block is still being reassembled
  ([#1637](https://github.com/sozu-proxy/sozu/issues/1637)). The session then
  stays open while streams are in flight — including a request whose header
  block is still arriving (`ConnectionH2::peer_header_block_in_progress`) or
  that awaits its backend link (`StreamState::Link`,
  [#1647](https://github.com/sozu-proxy/sozu/issues/1647)); when they have
  drained, the final GOAWAY carries the real `last_stream_id` (RFC 9113 §6.8).
  A request that is answered while its client is still sending it does not hold
  the session: `ConnectionH2::refuse_the_rest_of_answered_requests` ends its
  stream with `RST_STREAM(NO_ERROR)`, which leaves the client its response
  (RFC 9113 §8.1).
  The `h2_graceful_shutdown_deadline_seconds` budget (5 s by default, `0` for
  no bound of its own) bounds the wait. When it elapses, the session is not
  closed silently: `ConnectionH2::goaway_before_forced_close` queues a final
  `GOAWAY(NO_ERROR)` first, whose `last_stream_id` excludes a stream whose
  opening block never completed, so the client knows it may retry it
  ([#1654](https://github.com/sozu-proxy/sozu/pull/1654);
  `mux/LIFECYCLE.md` invariant 31).
  `Mux::drive_frontend_shutdown_io` forces one write pass per call and stops as
  soon as nothing is queued or the socket blocks, where it used to spin
  `MAX_LOOP_ITERATIONS` empty writes per draining session and per call
  ([#1645](https://github.com/sozu-proxy/sozu/pull/1645)).
- **H1.** There is no GOAWAY: a session whose stream is still linked to a
  backend is kept until its response is done, and an idle keep-alive
  connection, whose stream the keep-alive branch of `ConnectionH1::handle_write`
  returned to `StreamState::Idle`, closes on the next call
  (`Mux::shutting_down_inner` waits only for `Linked` and non-quiesced
  `Unlinked` streams). A soft stop makes that call for an idle connection only
  once its time is over, see "Idle HTTP/1.1" below. The linked stream is marked
  `closing`, so its response announces `Connection: close` only while the
  backend response headers are not parsed yet
  (`HttpContext::on_response_headers`; once parsed they are
  forwarded as received), and `ConnectionH1::handle_write` closes the
  frontend once that response is sent, with a linger when the client is still
  sending its request, as for any early response. A client that stops reading it does not
  hold the worker: `front_timeout` closes the session, and
  `Mux::drive_frontend_shutdown_io`, which offers the client its response again
  on every call, does not move that deadline when the client takes nothing.
  That call also reads what the client sends behind its request, the start of
  one that will never be served: left unread, it would turn the close into a
  reset, and the client would lose the end of its response. For the same reason
  a client that sent a request is read once more when its session answers that
  it closes (`H1Shell::discard_unread_input`), whether or not an event announced
  something. The worker closes the sessions behind that, once it has asked each
  of them: what arrives in between can still reset the connection.
- **Targeted close.** A `CloseSessions` request applies
  `ProxySession::shutting_down` to the sessions holding a backend connection to
  one cluster or backend (`Worker::close_sessions`), and
  `Worker::drive_closing_sessions` asks those still draining again on every
  100 ms tick, as `Worker::shut_down_sessions` does for a soft stop. The worker
  keeps serving everything else. It never asks `soft_stop_drain`, so it closes a
  TCP or WebSocket session at once whatever its listener's
  `drain_timeout_seconds`.
- **TCP and WebSocket.** A pipe has no point where it may end on its own terms.
  Without `drain_timeout_seconds` on its listener, or with `0`,
  `TcpSession::shutting_down` answers `true`, as it has since `be5dd44b`
  (2020-01-10), and so does a session an HTTP or HTTPS listener upgraded
  (`HttpStateMachine::WebSocket`, through `Pipe`'s default): it is closed on the
  first `shut_down_sessions` pass after the soft stop, whatever it still has in
  flight. When the listener sets it
  ([#1982](https://github.com/sozu-proxy/sozu/issues/1982)),
  `TcpSession::soft_stop_drain`, and `HttpSession::soft_stop_drain` or
  `HttpsSession::soft_stop_drain` for a WebSocket, answer through
  `SoftStopDrain::for_pipe` (`crates/proto/src/lib.rs`): `Draining` until
  `drain_timeout_seconds` after the `SoftStop` reached the worker
  (`Worker::soft_stop_at`), then `Expired`, which closes the session. Until
  then the pipe forwards both ways as usual and ends when a peer closes it
  (`Pipe::check_connections`). The timeout is read from the listener on every
  pass (`TcpListener::drain_timeout`, `HttpListener::drain_timeout`,
  `HttpsListener::drain_timeout`), through the `Rc` the session holds, so a
  patch of the listener counts for the sessions that drain. Each pass sets
  `server.drain.tcp_sessions`, `server.drain.websocket_sessions` and
  `server.drain.http1_sessions` to the sessions still draining, counted afresh
  rather than decremented so they cannot underflow, and logs at `info` once when
  the drain starts and on every pass whose deadline closes sessions.
- **Idle HTTP/1.1.** A connection between two requests drains under the same option,
  which means five seconds when it is absent (`HttpListener::idle_drain_timeout`,
  `HttpsListener::idle_drain_timeout`). It had at least one request, and has none under
  way, or the head of the next one in part. An opening connection is not one: it has
  the time of `Worker::first_request_by` alone, and closes once that is over
  (`ProxySession::awaits_first_request`). On every pass `HttpSession::soft_stop_drain`
  and `HttpsSession::soft_stop_drain` ask the multiplexer what the client is doing
  (`Mux::announce_last_exchange`), and give the answer to
  `SoftStopDrain::for_http1`. Until the deadline of an idle connection nothing calls
  `Mux::shutting_down`: the event loop serves the session as usual. The next response
  to start announces `Connection: close` (`HttpContext::closing`), and the connection
  ends behind it. Its request says so to the backend too, so an HTTP/1.1 connection that
  it took at rest closes behind the answer
  ([`mux/LIFECYCLE.md`](../crates/proto/src/protocol/mux/LIFECYCLE.md) §3.4). A response
  whose head was read before the stop cannot say so. Its
  connection goes back to `StreamState::Idle`, and
  `ConnectionH1::closes_after_next` marks the request behind it. So does the connection
  of a first request that is answered in the turn that brings it, before the next pass.
  At the deadline `Mux::shutting_down` decides as it does without a drain, with one
  exception: an idle connection whose socket has bytes is left one turn of the event
  loop, once, so that a request whose end is there is served. `last_turn` holds the
  instant of the pass that granted it. A response that began before the stop and is
  still under way at the deadline ends its connection: the deadline bounds the stop. A
  request that its client pipelined behind it gets no answer: the client sees the
  connection close after the first response, and can safely send the second request
  again if it is idempotent. All of this lasts while the worker has room for its other
  clients (§3.3): once one lacked some, the worker closes the idle connections, and each
  pass closes those that become idle.
- **UDP.** The listener session is not a connection and answers `false`; the
  soft stop is `UdpProxy::notify`'s `SoftStop` arm, and it is active. It puts
  every flow manager in `Drain` (no new flow is admitted), then closes every
  existing flow at once through `UdpListenerSession::close_all_flows`, so
  `udp.active_flows` returns to zero and a reply still in flight may be lost,
  then clears the listener sessions, and deregisters and closes the listener
  sockets.

When the last session is gone the worker answers the main process and leaves
its event loop, flushing the log backends first so a `file://` access log keeps
its buffered records ([#1554](https://github.com/sozu-proxy/sozu/pull/1554)).
"The last session" is a slab length test: `Worker::shut_down_sessions` finishes
once the slab, its backend connections at rest left out
(`SessionManager::slots_besides_idle`), holds no more entries than
`Worker::base_sessions_count`, the
slots that are not client sessions: the channel, timer and metrics slots
reserved when the worker is built, and one slot per added listener, which the
drain never closes (`ListenSession` and `UdpListenerSession` both answer `false`
to `shutting_down`). A connection that waits for its session in the accept queue
counts too.
A soft stop keeps the listeners of each proxy, and their slots with them.
`RemoveListener` (`Worker::notify_proxys`) releases a listener's slot and lowers
the count in the same step, during a drain too, and only when the proxy still
holds the listener at that address. A `RemoveListener` for an address the proxy
does not hold, such as a listener this worker refused to add or one it removed
already, releases nothing and leaves the count alone; lowering it anyway would
put the count under the slots still in the slab, and the worker would never
answer the `SoftStop`.

A draining worker applies the orders it gets as the others do, because its
sessions still read their listener. A request that is not routed yet, such as an
HTTP/2 one whose header block is still arriving, follows a frontend added,
removed or replaced during the drain, and a patch of the listener counts for the
sessions that are still open.

A soft stop is terminal, so a draining worker takes no listener back. An
`ActivateListener` is refused (`Worker::notify_activate_listener`, whatever the
protocol, before any socket is bound or taken from the SCM table) with a failure
naming the address: activating it would bind a fresh `SO_REUSEPORT` socket, the
kernel would hand the worker a share of the address's new connections, and the
same turn's `Worker::shut_down_sessions` would close each one before a byte is
read. For a listener that was inactive, the refusal rolls the worker's own
`ConfigState` back, so it stays inactive there. A `DeactivateListener` is refused as well, for the listener is
not active.

Such a refusal would fail an order that the workers which go on serving have
applied. The main process therefore asks a `Stopping` worker neither to activate
nor to deactivate a listener when another worker takes the order
(`Server::scatter_on`, `crates/bin/src/command/server.rs`). When every worker is
`Stopping`, all of them are asked, and the client is told that the order failed.
Every other order goes to a `Stopping` worker as it does to the others.

A hard stop (`sozu shutdown --hard`, or a second `SIGTERM` during a soft stop)
closes every session at once, a draining TCP or WebSocket session included: the
worker leaves its event loop and its process exits.

## 13. Hot reconfiguration and upgrades

Everything above describes a worker forwarding live traffic. The control plane
is separate: the main process and the workers talk over unix channels, the main
process validates each request, and changes fan out to the workers. Hot
reconfiguration (add a frontend, remove a backend, swap a certificate) flows
through this channel without touching live sessions. The hot
**upgrade** re-execs the main process with the listener descriptors handed over
across `execve` (`crates/bin/src/upgrade.rs`), so a new binary takes over the same
listening sockets without dropping accepted connections. The master/worker
lifecycle, the `HardStop` / `SoftStop` arms of
`Worker::read_channel_messages_and_notify` and the audit log are in
[`crates/bin/src/command/LIFECYCLE.md`](../crates/bin/src/command/LIFECYCLE.md). Data-plane
sessions never emit audit-log lines; to answer "where did this 502 come from",
read the per-cluster metrics and the protocol logs.

A reversible batched worker upgrade keeps the same listening sockets open
in the old worker after commit. `Worker::accept` parks TCP accepts and
`Worker::ready` suppresses UDP listener reads while the transfer is paused.
The UDP session can still handle upstream replies and writable events.
The replacement uses the same pause during configuration replay. The main
authorizes replacement ingress after readiness. If the acknowledgement is
missing, the main retries the same resume while leaving the source paused.
TCP sessions and UDP flows that the replacement already owns stay with it.
The main resumes the source only after confirming replacement exit. It
refuses listener changes and bulk configuration replay while the handoff
owns the sockets. When a replacement may have activated and can no longer
receive commands, the main holds all configuration changes until it confirms
exit. The gate stays in force if the source exits first. Resume retries
parked TCP readiness and rearms UDP reads because queued datagrams may
have arrived while their readable edge was suppressed.

## 14. Where to look in the code

| Concern | Files |
|---|---|
| mio loop | `crates/runtime-mio/src/server.rs` |
| Turn of a worker, soft/hard stop | `crates/proto/src/server.rs` |
| Slab, accept queue, `max_connections`, eviction, per-source counters | `crates/proto/src/admission/` |
| Socket reads (short-read stop, TLS plaintext first) | `crates/proto/src/socket.rs` |
| `SO_REUSEPORT`, `udp_connect`, the sockets of the kernel and their log lines | `crates/runtime-mio/src/socket.rs`, `crates/runtime-mio/src/network.rs` |
| `HttpProxy`, H1 listener, upgrade transitions | `crates/proto/src/http.rs` |
| `HttpsProxy`, TLS listener, ALPN dispatch, write-only shutdown | `crates/proto/src/https.rs`, `crates/proto/src/tls.rs` |
| TLS handshake (rustls glue), handshake metrics | `crates/proto/src/protocol/rustls.rs` |
| H1 vocabulary (`HttpContext` editor, answer templates, `Method`) | `crates/proto/src/protocol/kawa_h1/` |
| HTTP/1.1 and HTTP/2 mux (connections, frames, HPACK, output queue, scheduler, flood detector, router, backend dial, keep-alive) | `crates/proto/src/protocol/mux/` |
| TCP sessions and the pipe (splice, WebSocket) | `crates/proto/src/tcp.rs`, `crates/proto/src/protocol/pipe.rs`, `crates/runtime-mio/src/splice.rs` |
| TCP SNI/ALPN preread | `crates/proto/src/protocol/tcp_preread/` |
| PROXY-protocol pre-flight (expect / relay / send) | `crates/proto/src/protocol/proxy_protocol/` |
| UDP shell and sans-io core | `crates/proto/src/udp.rs`, `crates/proto/src/protocol/udp/` |
| Routing and load balancing | `crates/proto/src/router/`, `crates/proto/src/load_balancing.rs`, `crates/proto/src/backends.rs` |
| Access-log rendering and log backends | `crates/command/src/logging/` |
| Metrics emission and the local drain | `crates/proto/src/metrics/` |
| Master/worker supervisor, command socket, hot upgrade | `crates/bin/src/command/`, `crates/bin/src/upgrade.rs` |
| Configuration knobs | `crates/command/src/config.rs`, [`configure.md`](./configure.md) |

### 14.1 Where metrics fire along the path

Full taxonomy: [`configure.md`](./configure.md) and `crates/proto/src/metrics/`. The
minimum set to read a session's life from a dashboard:

- `tls.handshake_ms`, `tls.handshake.failed.<reason>` — handshake latency and
  per-rustls-variant failures (`TlsHandshake::record_handshake_duration_ms`,
  `handshake_failure_reason`).
- `https.alpn.rejected.{unsupported,http11_disabled}` — ALPN refusals
  (`HttpsSession::upgrade_handshake`).
- `client.connections`, `client.connections_max`, `client.connections_percent`
  — slab-backed gauges (`SessionManager::incr` / `SessionManager::decr`, and
  the run loop for `_max` and `_percent`).
- `accept_queue.backpressure`, `accept_queue.saturated_seconds` — binary
  backpressure and time-integrated saturation (`SessionManager::check_limits`,
  `SessionManager::decr`, the `ACCEPT_SATURATION_TICK` block of `Worker::turn`).
- `backend.pool.size` — open backend connections, those at rest included (`+1` in
  `Mux::attach_dialed`; `-1` in `IdleBackends::close_idle` for one that closes at
  rest, in `Mux::close` for the backends that the session still holds at
  its teardown, in `Connection::pre_close_client_bookkeeping` for a backend
  closed through `Connection::close` — the dead-backend sweep of
  `Mux::ready_inner` included — in `Mux::attach_dialed`'s rollback when the
  mio registration of a new backend socket fails, in `Pipe::close` for the one
  connection a WebSocket upgrade moves into its pipe, and in
  `Mux::release_backend_connections_except` for the other connections that the
  session still holds when it upgrades and that cannot rest).
- `backend.pool.idle`, `backend.pool.evicted.<reason>` — the connections at rest
  (`IdleBackends::publish`, once per turn) and why they close
  (`IdleBackends::close_idle`).
- `requests`, `bytes_in`, `bytes_out`, `backend_response_time`,
  `backend_header_time` — per-cluster and per-backend counters and timings
  (`names::backend`, `crates/proto/src/metrics/names.rs`). A raw TCP session that a
  backend accepted (`TcpSession::set_back_connected`) is one request, without these two
  times, recorded with its access log line (`TcpSession::log_request`). A WebSocket
  pipe adds the bytes that it carried when it ends (`Pipe::log_request`).
- `h2.flood.violation.<kind>` — flood-detector trips
  (`ConnectionH2::handle_flood_violation`).
- `h2.{goaway,rst_stream}.{sent,received}.<code>` — H2 error attribution (the
  `metric_for_goaway_sent` family, `crates/proto/src/protocol/mux/h2.rs`).
- `epoll_time`, `event_loop_time` — the loop's wall-clock split
  (`names::event_loop`).
