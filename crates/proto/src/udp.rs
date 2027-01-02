//! UDP load-balancing I/O shell + event-loop wiring (issue #1273).
//!
//! This module is the **impure** half of the UDP datapath: it owns every
//! syscall, the buffer copies, the per-flow connected upstream sockets, the
//! timer arming, the `BackendMap`/health/metrics edges, and the slab/token
//! bookkeeping. It drives the pure sans-io core in
//! [`crate::protocol::udp`] (the `UdpManager` /
//! `UdpFlow` two-level split) through `ManagerInput` / `Output`.
//!
//! Architecture (mirrors `tcp.rs`, but UDP is **one-listener-many-flows**):
//! - [`UdpListener`] wraps the single socket a listener binds.
//!   There is **no accept loop** — a readable event means "datagrams waiting",
//!   not "a new connection".
//! - [`UdpProxy`] holds the listeners, the per-listener [`UdpManager`]s, the
//!   shared `BackendMap`, the session slab and the network. It does **not**
//!   implement `ProxyConfiguration` / `L7Proxy` (their signatures are
//!   `TcpStream`-bound); the server calls its inherent
//!   [`notify`](UdpProxy::notify) directly.
//! - [`UdpListenerSession`] is the `ProxySession` the server's generic
//!   readiness path drives. One session backs one listener; its
//!   `update_readiness` demuxes by token (listener-token = client recv;
//!   upstream-token = backend recv). It owns the per-flow connected sockets and
//!   the `upstream_token -> FlowId` map.
//!
//! The sockets are those of a [`UdpNetwork`]: the kernel's, watched by the
//! `MioNetwork` of the worker, or those of a runtime that simulates them.
//!
//! UDP never goes through `accept()` / `create_session()`: a `Protocol::UDP`
//! listener readable event falls through `Worker::ready`'s generic arm into
//! `ProxySession::ready`.
//!
//! Long-form lifecycle (datapath, NAT return, teardown, control plane,
//! hardening): `crates/proto/src/protocol/udp/LIFECYCLE.md`.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, VecDeque, hash_map::Entry},
    io::{self, ErrorKind},
    net::SocketAddr,
    os::fd::RawFd,
    rc::Rc,
    time::{Duration, Instant},
};

use sozu_command::{
    config::soft_rlimit_nofile,
    listener_key::ListenerKey,
    logging::ansi_palette,
    proto::command::{
        Cluster, LoadBalancingAlgorithms, LoadMetric, RequestUdpFrontend, UdpAffinityKey,
        UdpListenerConfig, UpdateUdpListenerConfig, WorkerRequest, WorkerResponse,
        request::RequestType,
    },
};

use crate::metrics::names;
use crate::{
    CachedTags, Interest, ListenerError, ListenerHandler, Protocol, ProxyError, ProxySession,
    SessionIsToBeClosed, Token,
    backends::{Backend, BackendMap},
    clock,
    pool::Pool,
    protocol::{
        proxy_protocol::header::announced_destination,
        udp::{
            CloseReason, ClusterConfig, ConfigEvent, DropReason, FlowId, ManagerInput, MetricEvent,
            Output, UdpManager,
        },
    },
    runtime::WorkerNetwork,
    server::{SessionManager, TIMER},
    socket::ServerBindError,
    sozu_command::{ready::Ready, state::ClusterId},
    turn::{EVENTS_PER_TURN, Heard},
};

mod health;
use health::unusable_values;
pub use health::{UdpHealthChecker, UdpHealthSettings, UdpProbeNetwork};

/// Per-session log envelope (tag `UDP`). The colored output uses the unified
/// scheme: bold bright-white protocol label, light-grey keyword, gray keys and
/// bright-white values. Honours the `colored` flag via [`ansi_palette`].
macro_rules! log_context {
    ($self:expr) => {{
        let (open, reset, grey, gray, white) = ansi_palette();
        format!(
            "[- - - -]\t{open}UDP{reset}\t{grey}Listener{reset}({gray}token{reset}={white}{token}{reset}, {gray}address{reset}={white}{address}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            token = $self.listener_token.0,
            address = $self.address,
        )
    }};
}

/// Module-level prefix for [`UdpProxy`] callbacks (notify, listener add/remove,
/// soft/hard stop) which own a listener/token map but have no per-session
/// token. Produces a bold bright-white `UDP` label in colored mode.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = sozu_command::logging::ansi_palette();
        format!("{open}UDP{reset}\t >>>", open = open, reset = reset)
    }};
}

/// Per-flow log envelope (tag `UDP-FLOW`). Renders the flow's stable id plus
/// client/backend addresses so flow lines stay filterable.
macro_rules! log_flow_context {
    ($flow:expr, $client:expr, $backend:expr) => {{
        let (open, reset, grey, gray, white) = sozu_command::logging::ansi_palette();
        format!(
            "[- - - -]\t{open}UDP-FLOW{reset}\t{grey}Flow{reset}({gray}id{reset}={white}{id}{reset}, {gray}client{reset}={white}{client}{reset}, {gray}backend{reset}={white}{backend:?}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            id = $flow,
            client = $client,
            backend = $backend,
        )
    }};
}

/// Bound on the per-flow upstream write queue (return path to one backend). A
/// connected upstream socket only buffers one flow's traffic, so a small cap is
/// enough to ride out a transient `EWOULDBLOCK` (kernel send buffer momentarily
/// full) without letting a slow/stalled backend balloon memory. Past the cap we
/// drop the datagram (`udp.datagrams.dropped.wq_full`) — UDP is best-effort and
/// the client retries.
const UPSTREAM_WRITE_QUEUE_CAP: usize = 64;
/// Bound on the per-listener client-return write queue (replies fanned back to
/// many clients through the single listener socket). Sized larger than the
/// per-flow cap because it is shared across every flow's return traffic.
const CLIENT_WRITE_QUEUE_CAP: usize = 256;
/// How many consecutive hard `recv` errors one drain of a flow's upstream
/// socket rides through before it gives up (`UdpListenerSession::ingest_upstream`).
/// A connected UDP socket reports a pending ICMP error (`ECONNREFUSED`, ...)
/// from its next `recv`, and that `recv` clears it, so the datagrams queued
/// behind it are still readable and the drain must go on. A second error in a
/// row needs a fresh ICMP message between two `recv`s; an error that never
/// clears (a closed descriptor, say) would otherwise spin the worker, so the
/// run is bounded. A successful `recv` resets the count.
const UPSTREAM_RECV_ERROR_BUDGET: u32 = 8;
/// How many datagrams one pass reads from a socket before the worker looks at
/// its other sockets, its timers and its command channel.
///
/// Nothing slows down whoever sends datagrams: while they come faster than the
/// worker forwards them, a pass that reads until the socket is empty never ends,
/// and the worker serves nothing else. A datagram of a new source costs five
/// system calls, so 64 of them hold the worker for one to two milliseconds.
const DATAGRAMS_PER_PASS: usize = 64;

/// How often, at most, a listener says in its log that its flow table is
/// full. Each line is caused by a client datagram, and a UDP source address
/// can be forged, so whoever fills the table must not also choose how much is
/// logged about it: the counters carry the volume, the log one line a minute.
const TABLE_FULL_REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// The sockets of a listener session that a pass left with datagrams to read,
/// because it had read [`DATAGRAMS_PER_PASS`] of them. The sockets are watched
/// edge-triggered, so no event announces the rest: the session yields, and reads
/// on when the worker runs it again (`UdpListenerSession::read_on`).
#[derive(Debug, Default)]
struct Unread {
    /// The socket of the listener.
    listener: bool,
    /// The sockets of flows, each once, the one that waited longest first.
    upstreams: VecDeque<Token>,
    /// Up to when their datagrams were read, each time that a flow was due.
    heard: Heard,
}

impl Unread {
    fn is_empty(&self) -> bool {
        !self.listener && self.upstreams.is_empty()
    }

    /// A pass is over. One that leaves nothing has read what flows were due for.
    fn end_pass(&mut self) {
        if self.is_empty() && self.heard.is_behind() {
            self.heard = Heard::as_of(clock::now());
        }
    }

    /// The date by which to judge a flow that is due. One that is due later may look silent
    /// for a datagram that is still to read. The worker reads as fast as it can, so this
    /// is over soon after it was held up. With clients that never let it catch up, it
    /// judges the flows anyway, after the time that [`Heard`] gives.
    fn read_until(&mut self, now: Instant) -> Option<Instant> {
        if self.is_empty() {
            return Some(now);
        }
        self.heard.serve(now, now, EVENTS_PER_TURN, usize::MAX)
    }

    fn push_upstream(&mut self, token: Token) {
        debug_assert!(
            !self.upstreams.contains(&token),
            "a socket with datagrams to read is noted once"
        );
        self.upstreams.push_back(token);
    }

    fn forget_upstream(&mut self, token: Token) {
        self.upstreams.retain(|unread| *unread != token);
    }
}

/// What a full flow table did to new flows since the listener last reported
/// it: how many took the slot of a flow that was not yet a conversation, and
/// how many were dropped because every flow was one.
#[derive(Debug, Default)]
struct TableFullReport {
    /// New flows admitted in place of a displaced one, since the last report.
    displaced: u64,
    /// New flows dropped at the cap, since the last report.
    shed: u64,
    /// When the last report was made. `None` until the first one.
    reported_at: Option<Instant>,
}

impl TableFullReport {
    /// Count `ev` when it is one of the two things a full table does, and
    /// return `(displaced, shed)` when a report is due: on the first such
    /// event, then once [`TABLE_FULL_REPORT_INTERVAL`] has passed since the
    /// last report. The counts start again from zero after each report.
    /// `MetricEvent::FlowShedSourceLimit` is not counted: a per-source limit
    /// is a refusal the operator configured, not a full table.
    fn record(&mut self, ev: MetricEvent, now: Instant) -> Option<(u64, u64)> {
        match ev {
            MetricEvent::FlowDisplaced => self.displaced = self.displaced.saturating_add(1),
            MetricEvent::FlowShed => self.shed = self.shed.saturating_add(1),
            _ => return None,
        }
        debug_assert!(
            self.displaced > 0 || self.shed > 0,
            "an event was just counted"
        );
        let due = self
            .reported_at
            .is_none_or(|at| now.saturating_duration_since(at) >= TABLE_FULL_REPORT_INTERVAL);
        if !due {
            return None;
        }
        self.reported_at = Some(now);
        let counts = (
            std::mem::take(&mut self.displaced),
            std::mem::take(&mut self.shed),
        );
        debug_assert!(
            self.displaced == 0 && self.shed == 0,
            "a report hands over every event counted so far"
        );
        Some(counts)
    }
}

/// What `WriteQueue::drain` should do after a single send attempt: keep
/// draining, stop because the socket went `WouldBlock` (rearm WRITABLE), or stop
/// because the send hit a hard error (drop the datagram, keep draining the rest).
enum SendOutcome {
    /// The datagram was written; pop it and continue.
    Sent,
    /// `WouldBlock`: leave the datagram at the front and stop draining.
    WouldBlock,
    /// A hard error (e.g. ECONNREFUSED): drop this datagram + count it, continue.
    /// `WriteQueue::drain` does the counting
    /// (`udp.datagrams.dropped.send_error`), so a `send` closure returns this
    /// and never counts the same datagram itself.
    Dropped,
}

/// Why a datagram that the core had accepted was lost on its way out.
#[derive(Clone, Copy, Debug)]
enum EgressDrop {
    /// The bounded write queue of its socket was full.
    WriteQueueFull,
    /// Its socket refused it with a hard error, or the machine of the backend did.
    SendError,
    /// The flow or the socket that had to carry it is gone.
    SocketGone,
}

/// Count `datagrams` lost on their way out for `reason`, in the total and in the
/// counter of the reason, as `UdpListenerSession::record_drop` does for a
/// datagram that the core refuses. Every loss after the core has accepted a
/// datagram goes through here, once.
fn count_egress_drops(reason: EgressDrop, datagrams: usize) {
    if datagrams == 0 {
        return;
    }
    let counter = match reason {
        EgressDrop::WriteQueueFull => names::udp::DROPPED_WQ_FULL,
        EgressDrop::SendError => names::udp::DROPPED_SEND_ERROR,
        EgressDrop::SocketGone => names::udp::DROPPED_UNKNOWN_FLOW,
    };
    count!(names::udp::DATAGRAMS_DROPPED, datagrams as i64);
    count!(counter, datagrams as i64);
}

/// A bounded FIFO of datagrams awaiting a writable socket. The egress fast path
/// (a `send`/`send_to` that succeeds immediately) never touches this; it is only
/// engaged when the kernel send buffer is full (`WouldBlock`). On overflow the
/// oldest-still-pending order is preserved and the *new* datagram is dropped
/// (the queued ones are closer to leaving the socket).
///
/// The queue stores `(SocketAddr, Vec<u8>)`: the upstream variant ignores the
/// address (a connected socket's `send` has an implicit destination) while the
/// client-return variant uses it as the `send_to` destination. Keeping one type
/// for both lets the drain loop and the unit tests stay shared.
struct WriteQueue {
    queue: VecDeque<(SocketAddr, Vec<u8>)>,
    cap: usize,
}

impl WriteQueue {
    fn new(cap: usize) -> Self {
        WriteQueue {
            queue: VecDeque::new(),
            cap,
        }
    }

    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Current depth. Only used by the unit tests; the runtime drains by the
    /// `is_empty` / `drain` return value, not a length read.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.queue.len()
    }

    /// Drop every queued datagram because the socket the queue was waiting on
    /// is gone, and return how many there were, for the caller to count
    /// (`EgressDrop::SocketGone`).
    #[must_use]
    fn discard(&mut self) -> usize {
        let discarded = self.queue.len();
        self.queue.clear();
        discarded
    }

    /// Enqueue a datagram for later draining. Returns `true` if it was accepted,
    /// `false` if the queue was at capacity (caller drops + counts `wq_full`).
    #[must_use]
    fn push(&mut self, dst: SocketAddr, payload: Vec<u8>) -> bool {
        if self.queue.len() >= self.cap {
            return false;
        }
        self.queue.push_back((dst, payload));
        // Invariant: the bounded FIFO never grows past its cap. The guard above
        // is the only growth site, so depth <= cap holds after every push.
        debug_assert!(
            self.queue.len() <= self.cap,
            "WriteQueue overran its cap: len {} > cap {}",
            self.queue.len(),
            self.cap,
        );
        true
    }

    /// Drain in FIFO order, calling `send` for each datagram. Stops on the first
    /// `WouldBlock` (leaving that datagram queued for the next writable event) or
    /// when empty. Hard-errored datagrams are popped and counted here, as
    /// `udp.datagrams.dropped.send_error` -- the same counter the immediate-send
    /// paths (`UdpListenerSession::on_send_to_backend`, `on_send_to_client`)
    /// move for the same error -- once per datagram, so the `send` closure must
    /// not count it as well. Returns `true` if the queue is now empty (the
    /// caller can drop WRITABLE interest back to READABLE-only).
    fn drain<F: FnMut(&SocketAddr, &[u8]) -> SendOutcome>(&mut self, mut send: F) -> bool {
        while let Some((dst, payload)) = self.queue.front() {
            match send(dst, payload) {
                SendOutcome::Sent => {
                    self.queue.pop_front();
                }
                SendOutcome::Dropped => {
                    self.queue.pop_front();
                    count_egress_drops(EgressDrop::SendError, 1);
                }
                SendOutcome::WouldBlock => break,
            }
        }
        self.queue.is_empty()
    }
}

/// The sockets of the UDP proxy: those that the clients send to, one for each listener,
/// and those of the flows, each connected to its backend. The latter are the sockets of
/// the health probes ([`UdpProbeNetwork`]).
///
/// The events are edge-triggered, as those of a connection are: see
/// [`Transport`](crate::transport::Transport).
pub trait UdpNetwork: UdpProbeNetwork + Sized {
    /// Open a socket that receives the datagrams sent to `address`, and only those that
    /// come through the network interface `interface` when it is given.
    fn bind_datagram(
        &self,
        address: SocketAddr,
        interface: Option<&str>,
    ) -> Result<Self::Datagram, ServerBindError>;

    /// The address that `socket` receives on: the one it was bound to, with the port that
    /// the network chose for port 0.
    fn datagram_address(&self, socket: &Self::Datagram) -> io::Result<SocketAddr>;

    /// Change the events of a `socket` that is registered. One that has room for a
    /// datagram and is now asked for [`Interest::WRITABLE`] says so at once.
    fn reregister_datagram(
        &self,
        socket: &mut Self::Datagram,
        token: Token,
        interest: Interest,
    ) -> io::Result<()>;

    /// Send `payload` as one datagram to `address`. `ErrorKind::WouldBlock` means that
    /// the socket has no room for it.
    fn send_to(
        &self,
        socket: &Self::Datagram,
        payload: &[u8],
        address: SocketAddr,
    ) -> io::Result<usize>;

    /// Receive one datagram, cut to the size of `buffer`, with the address of who sent
    /// it. `ErrorKind::WouldBlock` means that none is waiting.
    fn recv_from(
        &self,
        socket: &Self::Datagram,
        buffer: &mut [u8],
    ) -> io::Result<(usize, SocketAddr)>;

    /// The same network, for the session of a listener.
    fn try_clone(&self) -> io::Result<Self>;
}

/// One UDP listener: a single socket plus its routing config.
/// Unlike a TCP listener there is no accept loop — a readable event is a batch
/// of datagrams the session drains to `WouldBlock`.
pub struct UdpListener<S> {
    active: SessionIsToBeClosed,
    address: SocketAddr,
    /// The address the registered socket is actually bound to, read once from
    /// `local_addr()` when [`activate`](Self::activate) registers it, so the
    /// receive path does not pay a `getsockname` per datagram. It is the PPv2
    /// destination of the datagrams this listener forwards when it has no
    /// `public_address` that the client's family allows
    /// ([`announced_destination`]): the address the client contacted, as
    /// `SendProxyProtocol::back_writable`
    /// (`crates/proto/src/protocol/proxy_protocol/send.rs`) names it for TCP. It differs
    /// from `address` only for an ephemeral port (`:0`) or an inherited socket.
    /// A wildcard bind (`0.0.0.0` / `::`) leaves an unspecified IP here: the
    /// datagram's real destination is not read from the packet
    /// (`IP_PKTINFO` / `IPV6_RECVPKTINFO`).
    local_address: SocketAddr,
    cluster_id: Option<ClusterId>,
    config: UdpListenerConfig,
    socket: Option<S>,
    /// A socket this listener holds but has NOT registered.
    ///
    /// `activate()` parks an inherited socket here when its registration
    /// fails, instead of letting the `?` drop and close a descriptor
    /// `Listeners::get_*` has already removed from the SCM table (sozu#1342).
    /// The next activation reuses it rather than binding a second one.
    ///
    /// Deliberately NOT `socket`: every other consumer reads that field's `Some` as
    /// "registered and live" — `soft_stop` and `hard_stop` deregister it and
    /// report the failure, `give_back_listener` hands it back as an activated
    /// socket, `accept` accepts on it. A parked socket is none of those things,
    /// and putting it there made a failed registration answer `ENOENT` from
    /// `deregister` and fail the whole soft stop.
    parked_socket: Option<S>,
    /// Whether the socket this listener holds (`socket`, or `parked_socket`
    /// after a failed registration) was handed in by the supervisor over SCM
    /// instead of bound by [`activate`](Self::activate). Set by every
    /// activation, and read only by [`UdpProxy::abandon_activation`]: a socket
    /// this listener bound itself can be closed to undo the activation, while
    /// an inherited one has already left the SCM table and closing it would
    /// lose the descriptor and the datagrams queued on it (sozu#1342).
    socket_inherited: bool,
    tags: BTreeMap<String, CachedTags>,
    token: Token,
}

impl<S> ListenerHandler for UdpListener<S> {
    fn get_addr(&self) -> &SocketAddr {
        &self.address
    }

    fn get_tags(&self, key: &str) -> Option<&CachedTags> {
        self.tags.get(key)
    }

    fn set_tags(&mut self, key: String, tags: Option<BTreeMap<String, String>>) {
        match tags {
            Some(tags) => self.tags.insert(key, CachedTags::new(tags)),
            None => self.tags.remove(&key),
        };
    }

    fn protocol(&self) -> Protocol {
        Protocol::UDP
    }

    fn public_address(&self) -> SocketAddr {
        self.configured_public_address()
            .unwrap_or(self.local_address)
    }
}

impl<S> UdpListener<S> {
    /// The `public_address` of this listener, if it has one: the address that
    /// clients reach.
    fn configured_public_address(&self) -> Option<SocketAddr> {
        self.config.public_address.map(Into::into)
    }

    /// This listener's identity: its address, plus the network interface its
    /// socket is bound to when it has one.
    pub fn key(&self) -> ListenerKey {
        ListenerKey::new(self.address, self.config.interface.as_deref())
    }

    /// Whether this listener is the one `key` names.
    pub fn is(&self, key: &ListenerKey) -> bool {
        key.matches(&self.address, self.config.interface.as_deref())
    }

    fn new(config: UdpListenerConfig, token: Token) -> Result<Self, ListenerError> {
        Ok(UdpListener {
            cluster_id: None,
            socket: None,
            parked_socket: None,
            socket_inherited: false,
            token,
            address: config.address.into(),
            local_address: config.address.into(),
            config,
            active: false,
            tags: BTreeMap::new(),
        })
    }

    /// Bind (or adopt an SCM-passed) socket and register it `READABLE`. The
    /// READABLE registration is what drives `Worker::ready` for this listener —
    /// there is no accept path.
    pub fn activate<N: UdpNetwork<Datagram = S>>(
        &mut self,
        network: &N,
        udp_socket: Option<S>,
    ) -> Result<Token, ProxyError> {
        if self.active {
            return Ok(self.token);
        }
        let address: SocketAddr = self.config.address.into();

        // Reuse a socket a previous attempt parked here after a failed
        // registration, rather than binding a second one. Taking it
        // unconditionally is what keeps the two from coexisting: if the caller
        // ALSO handed one over, the parked socket is disposed of deliberately
        // below instead of being silently overwritten.
        let parked = self.parked_socket.take();
        let (mut socket, from_scm) = match (udp_socket, parked) {
            (Some(inherited), Some(parked)) => {
                // Not reachable while `Listeners::get_*` removes the entry it
                // hands over and `scm_listeners` is written once: a parked
                // socket means this address's entry was already consumed, so
                // the caller cannot have another. Neither of those is enforced
                // here, so dispose of the loser explicitly and loudly rather
                // than letting an assignment close it — that silent close is
                // sozu#1342 itself.
                warn!(
                    "{} closing the socket parked on the UDP listener for {}: an \
                     inherited socket arrived for the same address and is the one being \
                     activated",
                    log_module_context!(),
                    address
                );
                drop(parked);
                (inherited, true)
            }
            (Some(inherited), None) => (inherited, true),
            // The parked socket keeps the origin it was parked with.
            (None, Some(parked)) => (parked, self.socket_inherited),
            (None, None) => (
                network
                    .bind_datagram(address, self.config.interface.as_deref())
                    .map_err(|e| ProxyError::BindToSocket(address, e))?,
                false,
            ),
        };

        let registration = network
            .register_datagram(&mut socket, self.token)
            .map_err(ProxyError::RegisterListener);
        if let Err(error) = registration {
            // Park the socket instead of letting the `?` drop it. The registration
            // is fallible (EEXIST for a descriptor still registered because
            // `notify_deactivate_listener` only logs a failed deregister,
            // EBADF, ENOMEM), and a socket still held in a local is dropped —
            // and closed — on the way out. For an SCM-inherited socket that is
            // the sozu#1342 close in a second place: `Listeners::get_*` has
            // already removed the entry, so nothing else owns the descriptor.
            // It goes to `parked_socket`, never to `socket`, because every other
            // consumer of that field reads `Some` as "registered and live".
            self.parked_socket = Some(socket);
            self.socket_inherited = from_scm;
            return Err(error);
        }

        // Read the bound address once, now, rather than per datagram. A
        // `getsockname` failure on a socket that just registered is not
        // expected; keep the configured address rather than fail activation.
        self.local_address = network.datagram_address(&socket).unwrap_or(address);
        self.socket = Some(socket);
        self.socket_inherited = from_scm;
        self.active = true;
        Ok(self.token)
    }

    /// Apply a partial-update patch to this UDP listener's live config. Fields
    /// absent in the patch (`None`) are preserved.
    pub fn update_config(&mut self, patch: &UpdateUdpListenerConfig) {
        if let Some(v) = patch.public_address {
            self.config.public_address = Some(v);
        }
        if let Some(v) = patch.front_timeout {
            self.config.front_timeout = v;
        }
        if let Some(v) = patch.back_timeout {
            self.config.back_timeout = v;
        }
        if let Some(v) = patch.max_rx_datagram_size {
            self.config.max_rx_datagram_size = v;
        }
        if let Some(v) = patch.max_flows {
            self.config.max_flows = v;
        }
    }
}

impl<S> UdpListener<S> {
    /// Validate that a worker can build this UDP listener configuration WITHOUT
    /// constructing the full listener or binding a socket. UDP listener
    /// construction has no fallible config today (no rustls context, no answer
    /// templates; a bad bind surfaces later as an `ActivateListener` failure),
    /// so this currently always succeeds. It exists for surface parity with the
    /// HTTP/HTTPS validators the main process calls before committing an
    /// `Add*Listener` to `ConfigState` and fanning it out (sozu#1301), and is
    /// the hook for any future UDP-config validation.
    pub fn validate_config(_config: &UdpListenerConfig) -> Result<(), ListenerError> {
        Ok(())
    }
}

/// The UDP proxy. Holds the listeners, one `UdpManager` per listener token, the
/// shared `BackendMap`, the session slab and the network. Does NOT
/// implement `ProxyConfiguration` / `L7Proxy`; the server drives it through the
/// inherent [`notify`](Self::notify) plus the activate/give-back helpers.
pub struct UdpProxy<N: UdpNetwork> {
    backends: Rc<RefCell<BackendMap>>,
    listeners: HashMap<Token, Rc<RefCell<UdpListener<N::Datagram>>>>,
    /// The built listener session per listener token. The server inserts the
    /// same `Rc` into the slab at the listener token; the proxy keeps a clone so
    /// it can drive per-flow teardown (soft/hard stop) without downcasting the
    /// slab's `dyn ProxySession`. Cleared on listener removal/stop.
    listener_sessions: HashMap<Token, Rc<RefCell<UdpListenerSession<N>>>>,
    /// One sans-io manager per listener token, sharing the listener's lifecycle.
    managers: HashMap<Token, Rc<RefCell<UdpManager>>>,
    /// Cluster routing for each listener token (set by the UDP frontend).
    cluster_for_listener: HashMap<Token, ClusterId>,
    /// Last `AddCluster`-supplied UDP knobs per cluster id. Cached so a frontend
    /// added AFTER its cluster still picks up `responses` / `requests` / PPv2 /
    /// affinity — `AddCluster` and `AddUdpFrontend` arrive in either order, and
    /// neither must clobber the other's contribution to a manager's
    /// `ClusterConfig`.
    cluster_udp_config: HashMap<ClusterId, sozu_command::proto::command::UdpClusterConfig>,
    /// Last `AddCluster`-supplied `max_connections_per_ip` /
    /// `max_connections_per_subnet` overrides per cluster, cached for the same
    /// order-independence as `cluster_udp_config`. They live on the `Cluster`
    /// message itself, not in its `udp` block. Only these cluster-level values
    /// apply to UDP: the global defaults are deliberately NOT inherited, so a
    /// global cap set for HTTP/TCP never starts dropping UDP flows.
    cluster_flow_limits: HashMap<ClusterId, (Option<u64>, Option<u64>)>,
    /// The worker's boot-time `subnet_ipv4_prefix` / `subnet_ipv6_prefix`,
    /// copied from the `SessionManager` at construction. A copy rather than a
    /// borrow: the server calls into this proxy (`add_listener`) while it
    /// holds the `SessionManager` mutably.
    subnet_prefixes: (u32, u32),
    network: N,
    sessions: Rc<RefCell<SessionManager>>,
    #[allow(dead_code)]
    pool: Rc<RefCell<Pool>>,
    /// Fixed hash seed injected once into every manager. It is deliberately the
    /// same constant on every worker and across restarts so HRW/Maglev affinity
    /// is reproducible cluster-wide — a per-worker random seed would scatter the
    /// same flow key onto a different backend on each worker and reshuffle it on
    /// every restart, defeating the documented affinity-stability contract (see
    /// [`crate::load_balancing::DEFAULT_HASH_SEED`]).
    hash_seed: u64,
    /// Global `max_connections` (from `ServerConfig`). Used to clamp a UDP
    /// listener's auto `max_flows`, so that a single listener cannot take most of
    /// the file descriptors of the worker.
    max_connections: usize,
    /// Global `buffer_size` (from `ServerConfig`). Used to clamp a listener's
    /// `max_rx_datagram_size` so a hostile `AddUdpListener` cannot allocate a
    /// multi-GB recv buffer.
    buffer_size: usize,
    /// Endpoint-bound active health prober (TCP probe + hysteresis +
    /// fail-open). Driven from the server event loop via
    /// [`UdpProxy::health_poll`] / [`UdpProxy::health_ready`].
    health: UdpHealthChecker<N>,
}

impl<N: UdpNetwork> UdpProxy<N> {
    pub fn new(
        network: N,
        sessions: Rc<RefCell<SessionManager>>,
        pool: Rc<RefCell<Pool>>,
        backends: Rc<RefCell<BackendMap>>,
        max_connections: usize,
        buffer_size: usize,
    ) -> Self {
        // Fixed seed, identical on every worker and across restarts: HRW/Maglev
        // affinity must be reproducible cluster-wide. A per-worker/per-restart
        // random seed (as a `process::id()` + `Instant::now()` mix would be)
        // would route the same flow key to a different backend on each worker
        // and reshuffle it on every restart. Reuse the LB module's canonical
        // affinity seed so UDP and the HTTP/TCP affinity hashers agree.
        let hash_seed = crate::load_balancing::DEFAULT_HASH_SEED;
        let subnet_prefixes = {
            let s = sessions.borrow();
            (s.subnet_ipv4_prefix, s.subnet_ipv6_prefix)
        };
        UdpProxy {
            backends,
            listeners: HashMap::new(),
            listener_sessions: HashMap::new(),
            managers: HashMap::new(),
            cluster_for_listener: HashMap::new(),
            cluster_udp_config: HashMap::new(),
            cluster_flow_limits: HashMap::new(),
            subnet_prefixes,
            network,
            sessions,
            pool,
            hash_seed,
            max_connections,
            buffer_size,
            health: UdpHealthChecker::new(),
        }
    }

    /// Drive the UDP health prober one event-loop step (server calls this once
    /// per iteration, mirroring `HealthChecker::poll`). Non-blocking.
    ///
    /// The prober borrows `self.network` directly. It must not clone it:
    /// `UdpNetwork::try_clone` of a worker is an `fcntl(F_DUPFD_CLOEXEC)` of the epoll
    /// descriptor and dropping the clone is a `close`, so a clone here cost
    /// two syscalls on **every** event-loop turn, with or without a UDP
    /// cluster, and silently skipped health probing whenever the worker was
    /// out of descriptors (`EMFILE`).
    pub fn health_poll(&mut self) {
        // The clock is read only when there is something to give it to.
        if !self.health.is_idle() {
            self.health
                .poll(&self.backends, &self.network, clock::now());
        }
    }

    /// When the first UDP health probe in flight has to be judged.
    pub fn next_health_deadline(&self) -> Option<Instant> {
        self.health.next_deadline()
    }

    /// Record the readiness of a UDP health-probe socket.
    pub fn health_ready(&mut self, token: Token) {
        self.health.ready(token);
    }

    /// Number of probes in flight, each with its socket.
    pub(crate) fn health_in_flight_len(&self) -> usize {
        self.health.in_flight_len()
    }

    /// Whether `token` is a UDP health-probe socket this proxy owns.
    pub fn health_owns_token(&self, token: Token) -> bool {
        self.health.owns_token(token)
    }

    pub fn add_listener(
        &mut self,
        config: UdpListenerConfig,
        token: Token,
    ) -> Result<Token, ProxyError> {
        match self.listeners.entry(token) {
            Entry::Vacant(entry) => {
                let mut config = config;
                let max_flows = effective_max_flows(config.max_flows, self.max_connections);
                // Defense in depth: cap the recv-buffer sizing to `buffer_size`
                // so a hostile `AddUdpListener` (`max_rx_datagram_size =
                // u32::MAX`) can't allocate a multi-GB buffer. Write the clamped
                // value back into the stored config so the manager AND the
                // session's `recv_buf` (sized from `config` in `new()`) agree on
                // the same bound.
                let max_rx = clamp_max_rx(config.max_rx_datagram_size as usize, self.buffer_size);
                config.max_rx_datagram_size = max_rx as u32;
                let front = Duration::from_secs(u64::from(config.front_timeout));
                let back = Duration::from_secs(u64::from(config.back_timeout));
                let listener = UdpListener::new(config, token).map_err(ProxyError::AddListener)?;
                entry.insert(Rc::new(RefCell::new(listener)));
                let cluster_cfg = ClusterConfig {
                    front_timeout: front,
                    back_timeout: back,
                    subnet_ipv4_prefix: self.subnet_prefixes.0,
                    subnet_ipv6_prefix: self.subnet_prefixes.1,
                    ..Default::default()
                };
                self.managers.insert(
                    token,
                    Rc::new(RefCell::new(UdpManager::new(
                        cluster_cfg,
                        max_flows,
                        max_rx,
                        self.hash_seed,
                    ))),
                );
                self.adopt_sibling_route(token);
                Ok(token)
            }
            _ => Err(ProxyError::ListenerAlreadyPresent),
        }
    }

    /// Add one listener and restore the route retained in the worker state
    /// when no live sibling can provide it.
    ///
    /// Any replay failure removes only the newly inserted listener and its flow
    /// manager.
    pub(crate) fn add_listener_with_retained_frontends(
        &mut self,
        config: UdpListenerConfig,
        token: Token,
        retained_frontends: Vec<RequestUdpFrontend>,
    ) -> Result<Token, ProxyError> {
        let address = config.address.into();
        let had_sibling = self.listener_tokens_at(address).is_ok();
        self.add_listener(config, token)?;

        if !had_sibling {
            for frontend in retained_frontends {
                if let Err(error) = self.add_udp_front(frontend) {
                    self.discard_uncommitted_listener(token);
                    return Err(error);
                }
            }
        }

        Ok(token)
    }

    /// Drop a listener whose add has not been committed to the server's
    /// session slab. This is deliberately token-scoped: a sibling on the same
    /// address must survive a failed reconstruction of the new listener.
    fn discard_uncommitted_listener(&mut self, token: Token) {
        self.listeners.remove(&token);
        self.cluster_for_listener.remove(&token);
        if let Some(session) = self.listener_sessions.remove(&token) {
            session.borrow_mut().close_all_flows(clock::now());
        }
        self.managers.remove(&token);
    }

    /// A UDP frontend names its listener by address alone, so a listener
    /// added next to one already on its address (on another interface) takes
    /// over the cluster that one routes to, in its own state and in its flow
    /// manager: every listener on an address routes the same way, whenever it
    /// was added (sozu-proxy/sozu#719).
    fn adopt_sibling_route(&mut self, token: Token) {
        let address = self.listeners[&token].borrow().address;
        let Some((cluster_id, tags)) = self
            .listeners
            .iter()
            .filter(|(sibling, listener)| {
                **sibling != token && listener.borrow().address == address
            })
            .min_by_key(|(sibling, _)| **sibling)
            .map(|(_, listener)| {
                let listener = listener.borrow();
                (listener.cluster_id.clone(), listener.tags.clone())
            })
        else {
            return;
        };
        {
            let mut listener = self.listeners[&token].borrow_mut();
            listener.tags = tags;
            listener.cluster_id.clone_from(&cluster_id);
        }
        if let Some(cluster_id) = cluster_id {
            self.cluster_for_listener.insert(token, cluster_id);
            if let Some(mgr) = self.managers.get(&token) {
                let cfg = {
                    let l = self.listeners[&token].borrow();
                    self.cluster_config_for(&l, token)
                };
                mgr.borrow_mut().handle_input(
                    ManagerInput::Config(ConfigEvent::SetCluster(cfg)),
                    clock::now(),
                );
            }
        }
    }

    pub fn remove_listener(&mut self, address: &ListenerKey) -> SessionIsToBeClosed {
        let len = self.listeners.len();
        let removed: Vec<_> = self
            .listeners
            .extract_if(|_, listener| listener.borrow().is(address))
            .collect();
        let now = clock::now();
        for (token, listener) in removed {
            self.cluster_for_listener.remove(&token);
            // Drive per-flow teardown THROUGH the manager (emits FlowEvicted +
            // CloseFlow per flow) BEFORE dropping the manager, so the
            // active-flows gauge is decremented once per flow and the per-flow
            // upstream sockets + slab slots are freed. Removing the manager first
            // would silently leak the gauge by N.
            if let Some(session) = self.listener_sessions.remove(&token) {
                session.borrow_mut().close_all_flows(now);
            }
            self.managers.remove(&token);
            // Closing the socket is not enough. During an upgrade another worker has
            // it too, and epoll would go on watching it here for as long, under a
            // token that the next listener or session is given.
            if let Some(mut socket) = listener.borrow_mut().socket.take()
                && let Err(error) = self.network.deregister_datagram(&mut socket)
            {
                error!(
                    "{} could not deregister the UDP socket of {}, which is removed: {}",
                    log_module_context!(),
                    address,
                    error
                );
            }
        }
        self.listeners.len() < len
    }

    /// What this proxy would do with a socket handed to
    /// [`activate_listener`](Self::activate_listener) for `addr`. See
    /// [`crate::InheritedSocketFate`].
    ///
    /// The event loop is single-threaded, so nothing can change the listener's
    /// `active` flag between this answer and the `activate_listener` call that
    /// acts on it.
    pub fn inherited_socket_fate(&self, addr: &ListenerKey) -> crate::InheritedSocketFate {
        use crate::InheritedSocketFate;
        match self
            .listeners
            .values()
            .find(|listener| listener.borrow().is(addr))
        {
            None => InheritedSocketFate::Unclaimed,
            Some(listener) if listener.borrow().active => InheritedSocketFate::Refused,
            Some(_) => InheritedSocketFate::Adopted,
        }
    }

    pub fn activate_listener(
        &self,
        addr: &ListenerKey,
        udp_socket: Option<N::Datagram>,
    ) -> Result<Token, ProxyError> {
        let listener = self
            .listeners
            .values()
            .find(|listener| listener.borrow().is(addr))
            .ok_or(ProxyError::NoListenerFound(addr.clone()))?;

        listener.borrow_mut().activate(&self.network, udp_socket)
    }

    /// Whether the real [`UdpListenerSession`] for `token` is already
    /// installed, i.e. [`build_session`](Self::build_session) has run for it
    /// and no teardown has removed it since.
    ///
    /// `listener_sessions` is populated by `build_session` alone and emptied by
    /// `give_back_listener` (deactivate), `remove_listener` and soft/hard stop,
    /// so membership tracks the installed session exactly. `Worker` reads it to
    /// tell a first `ActivateListener` from a repeat: `UdpListener::activate`
    /// answers `Ok(token)` for an already-active listener without doing any
    /// work, and rebuilding on that answer would destroy the live session.
    pub fn has_listener_session(&self, token: Token) -> bool {
        self.listener_sessions.contains_key(&token)
    }

    pub(crate) fn listener_session_tokens(&self) -> Vec<Token> {
        self.listener_sessions.keys().copied().collect()
    }

    /// Stop reading the clients: a handoff pauses the listeners
    /// (`Worker::commit_listener_handoff`), and `Worker::ready` holds back their
    /// events from now on. What the last pass left on a socket is for the worker
    /// that takes it over, or for this one once its ingress resumes.
    pub(crate) fn pause_ingress(&mut self) {
        for session in self.listener_sessions.values() {
            session.borrow_mut().unread.listener = false;
        }
    }

    /// The slab token reserved for the listener at `address`, if this proxy
    /// holds one.
    ///
    /// A listener owns exactly one slab slot for its whole `AddListener` ->
    /// `RemoveListener` lifetime, and no `remove_listener` implementation
    /// touches the session slab. `Worker` therefore reads the token here
    /// BEFORE dropping the listener, so that reserved slot is released exactly
    /// once, at the end of the lifetime.
    pub fn listener_token(&self, address: &ListenerKey) -> Option<Token> {
        self.listeners
            .iter()
            .find(|(_, listener)| listener.borrow().is(address))
            .map(|(token, _)| *token)
    }

    /// The cluster the listener at `address` routes to, for tests that drive
    /// the proxy through `Worker::notify_proxys` (`crates/proto/src/server.rs`).
    #[cfg(test)]
    pub(crate) fn listener_cluster(&self, address: &ListenerKey) -> Option<ClusterId> {
        let token = self.listener_token(address)?;
        self.cluster_for_listener.get(&token).cloned()
    }

    /// Drop the flow manager of the listener at `token`, so that
    /// [`build_session`](Self::build_session) answers `None` for it, as it
    /// does when `UdpNetwork::try_clone` fails, for tests of the server's answer
    /// to a session it cannot build (`crates/proto/src/server.rs`).
    #[cfg(test)]
    pub(crate) fn forget_manager(&mut self, token: Token) {
        self.managers.remove(&token);
    }

    /// Build the [`UdpListenerSession`] that drives this listener's datagrams.
    /// The server inserts the returned session into the slab **at the listener
    /// token**, replacing the `ListenSession` placeholder, so the generic
    /// readiness path reaches `UdpListenerSession::update_readiness`. Returns
    /// `None` if the listener token is unknown.
    pub fn build_session(&mut self, token: Token) -> Option<Rc<RefCell<UdpListenerSession<N>>>>
    where
        N: 'static,
    {
        let listener = self.listeners.get(&token)?.clone();
        let manager = self.managers.get(&token)?.clone();
        let network = self.network.try_clone().ok()?;
        let session = Rc::new(RefCell::new(UdpListenerSession::new(
            listener,
            manager,
            self.backends.clone(),
            network,
            self.sessions.clone(),
            token,
        )));
        // Keep a clone so soft/hard stop can drive per-flow teardown.
        self.listener_sessions.insert(token, session.clone());
        Some(session)
    }

    pub(crate) fn listener_fds(&self) -> Vec<(ListenerKey, RawFd)>
    where
        N: WorkerNetwork,
    {
        self.listeners
            .values()
            .filter_map(|listener| {
                let listener = listener.borrow();
                let socket = listener.socket.as_ref()?;
                Some((listener.key(), self.network.datagram_fd(socket)))
            })
            .collect()
    }

    /// Hand every listener socket over for an SCM hand-off. Each listener's
    /// session stays installed, flows included (a later
    /// [`activate_listener`](Self::activate_listener) binds a fresh socket that
    /// the retained session reaches through the shared listener), but the
    /// client-return queue does not stay with it: the WRITABLE interest that
    /// queue waits on belongs to the socket leaving here, and the fresh one is
    /// registered `READABLE` only. A datagram left in the queue would divert
    /// every later reply into it and nothing would ever drain it, so the queue
    /// is discarded (and counted) with the socket it was waiting on.
    pub fn give_back_listeners(&mut self) -> Vec<(ListenerKey, N::Datagram)> {
        self.listeners
            .iter()
            .filter_map(|(token, listener)| {
                let (key, socket) = {
                    let mut owned = listener.borrow_mut();
                    let socket = owned.socket.take()?;
                    owned.active = false;
                    (owned.key(), socket)
                };
                // The listener borrow is released: the session reads the
                // listener itself when it drains.
                if let Some(session) = self.listener_sessions.get(token) {
                    session.borrow_mut().discard_client_queue();
                }
                Some((key, socket))
            })
            .collect()
    }

    pub fn give_back_listener(
        &mut self,
        address: &ListenerKey,
    ) -> Result<(Token, N::Datagram), ProxyError> {
        let listener = self
            .listeners
            .values()
            .find(|listener| listener.borrow().is(address))
            .ok_or(ProxyError::NoListenerFound(address.clone()))?;

        let (token, taken) = {
            let mut owned = listener.borrow_mut();
            let taken = owned.socket.take().ok_or(ProxyError::UnactivatedListener)?;
            owned.active = false;
            (owned.token, taken)
        };
        // Deactivating removes the listener from service: tear down its active
        // flows THROUGH the manager so the per-flow upstream slab slots + fds
        // don't dangle and the active-flows gauge is decremented once per flow
        // (the manager is RETAINED here — not removed from `self.managers` — so
        // `close_all` also resets its flow table, keeping manager and shell
        // consistent for a later reactivate).
        if let Some(session) = self.listener_sessions.remove(&token) {
            session.borrow_mut().close_all_flows(clock::now());
        }
        Ok((token, taken))
    }

    /// Take back an activation the server could not finish, leaving the
    /// listener inactive: its socket deregistered, and either closed or kept
    /// parked for the next activation, as follows.
    ///
    /// `Worker::notify_activate_listener` binds and registers the socket first
    /// and builds the listener's session second. A failure of the second step
    /// (`UdpNetwork::try_clone` answers `EMFILE` once the worker is out of
    /// descriptors) is reported to the control plane as a failed activation, and
    /// whatever the first step did must not outlive that answer: a listener
    /// left active keeps its socket registered under a token whose slab slot
    /// holds the inert placeholder, so datagrams queue in the kernel and nothing
    /// reads them, and the activation that would heal it is never asked for.
    ///
    /// The session is torn down with the socket, exactly as a deactivation does
    /// ([`give_back_listener`](Self::give_back_listener)), so the listener also
    /// drops a session that was built but never reached the slab.
    ///
    /// A socket this listener bound itself is closed, which is the state before
    /// the activation: the address is no longer bound by this worker, so it
    /// takes no share of the datagrams sent to it, and a retried activation
    /// binds again. An inherited socket is parked instead, the way a failed
    /// registration parks it in [`UdpListener::activate`]: it has already left
    /// the SCM table, so closing it would lose the descriptor and the datagrams
    /// queued on it (sozu#1342). A parked socket is still bound, so datagrams
    /// keep queueing on it, and taking its share of the address under
    /// `SO_REUSEPORT`, until a retried activation takes it back or
    /// `RemoveListener` drops it; a `DeactivateListener` answers
    /// `UnactivatedListener`, as for a parked socket after a failed
    /// registration.
    pub fn abandon_activation(&mut self, address: &ListenerKey) -> Result<(), ProxyError> {
        let (token, mut socket) = self.give_back_listener(address)?;
        if let Err(error) = self.network.deregister_datagram(&mut socket) {
            error!(
                "{} could not deregister the UDP socket of {} while abandoning its activation: {}",
                log_module_context!(),
                address,
                error
            );
        }
        if let Some(listener) = self.listeners.get(&token) {
            let mut listener = listener.borrow_mut();
            if listener.socket_inherited {
                debug_assert!(
                    listener.parked_socket.is_none(),
                    "an activation consumes the parked socket, so none is parked over it"
                );
                listener.parked_socket = Some(socket);
            }
            // Otherwise `socket` drops at the end of this function, which
            // closes the descriptor this listener bound.
        }
        Ok(())
    }

    pub fn update_listener(&mut self, patch: UpdateUdpListenerConfig) -> Result<(), ProxyError> {
        let address: SocketAddr = patch.address.into();
        let listener = self
            .listeners
            .values()
            .find(|l| l.borrow().address == address)
            .ok_or(ProxyError::NoListenerFound(address.into()))?;
        {
            let mut l = listener.borrow_mut();
            l.update_config(&patch);
            // Clamp the stored rx size in place (defense in depth): keep the
            // listener config, the manager, and the session's `recv_buf` agreeing
            // on the same `buffer_size`-bounded value.
            l.config.max_rx_datagram_size =
                clamp_max_rx(l.config.max_rx_datagram_size as usize, self.buffer_size) as u32;
        }

        // Reflect the timeout / cap / rx-size changes into the manager for new
        // flows. Existing flows keep their captured config (stable contract).
        if let Some(token) = self
            .listeners
            .iter()
            .find(|(_, l)| l.borrow().address == address)
            .map(|(t, _)| *t)
            && let Some(mgr) = self.managers.get(&token)
        {
            let now = clock::now();
            let (cfg, max_flows, max_rx) = {
                let l = listener.borrow();
                (
                    self.cluster_config_for(&l, token),
                    effective_max_flows(l.config.max_flows, self.max_connections),
                    // Defense in depth: clamp the raised rx size to `buffer_size`
                    // so a hostile `UpdateUdpListener` can't grow the recv buffer
                    // past the global cap.
                    clamp_max_rx(l.config.max_rx_datagram_size as usize, self.buffer_size),
                )
            };
            {
                let mut m = mgr.borrow_mut();
                m.handle_input(ManagerInput::Config(ConfigEvent::SetCluster(cfg)), now);
                m.handle_input(
                    ManagerInput::Config(ConfigEvent::SetMaxFlows(max_flows)),
                    now,
                );
                m.handle_input(
                    ManagerInput::Config(ConfigEvent::SetMaxRxDatagramSize(max_rx)),
                    now,
                );
            }
            // Resize the live session's recv scratch to match the (clamped) new
            // rx size. Without this, a config that RAISES `max_rx_datagram_size`
            // would leave `recv_buf` at its old (smaller) length: `recv_from`
            // would kernel-truncate datagrams between the old and new size while
            // the manager's `len > max_rx` check (now the larger value) passes
            // them, forwarding them truncated. The `+ 1` mirrors `new()`: it lets
            // the manager observe `len == max_rx + 1 > max_rx` and drop an
            // oversized datagram (`DropReason::Truncated`) instead of silently
            // truncating it. Existing flows keep their captured config; only the
            // shared recv buffer tracks the live rx size.
            if let Some(session) = self.listener_sessions.get(&token) {
                session.borrow_mut().resize_recv_buf(max_rx);
            }
        }
        Ok(())
    }

    /// The tokens of every listener on `address`, whatever its interface. A
    /// UDP frontend names its listener by address alone, so it applies to all
    /// the listeners sharing that address on different interfaces.
    fn listener_tokens_at(&self, address: SocketAddr) -> Result<Vec<Token>, ProxyError> {
        let mut tokens: Vec<Token> = self
            .listeners
            .iter()
            .filter(|(_, listener)| listener.borrow().address == address)
            .map(|(token, _)| *token)
            .collect();
        tokens.sort();
        if tokens.is_empty() {
            return Err(ProxyError::NoListenerFound(address.into()));
        }
        Ok(tokens)
    }

    pub fn add_udp_front(&mut self, front: RequestUdpFrontend) -> Result<(), ProxyError> {
        let address = front.address.into();
        let cluster_id = ClusterId::from(front.cluster_id);
        for token in self.listener_tokens_at(address)? {
            {
                let mut listener = self.listeners[&token].borrow_mut();
                listener.set_tags(address.to_string(), Some(front.tags.clone()));
                listener.cluster_id = Some(cluster_id.clone());
            }
            self.cluster_for_listener.insert(token, cluster_id.clone());

            // Commit the cluster routing into the manager so admitted flows know
            // which cluster to select a backend from (`BackendSource::select`).
            if let Some(mgr) = self.managers.get(&token) {
                let cfg = {
                    let l = self.listeners[&token].borrow();
                    self.cluster_config_for(&l, token)
                };
                mgr.borrow_mut().handle_input(
                    ManagerInput::Config(ConfigEvent::SetCluster(cfg)),
                    clock::now(),
                );
            }
        }
        Ok(())
    }

    pub fn remove_udp_front(&mut self, front: RequestUdpFrontend) -> Result<(), ProxyError> {
        let address = front.address.into();
        for token in self.listener_tokens_at(address)? {
            {
                let mut listener = self.listeners[&token].borrow_mut();
                listener.set_tags(address.to_string(), None);
                listener.cluster_id = None;
            }
            self.cluster_for_listener.remove(&token);
            // Drop the routing in the manager — new datagrams now have no backend.
            if let Some(mgr) = self.managers.get(&token) {
                mgr.borrow_mut().handle_input(
                    ManagerInput::Config(ConfigEvent::SetCluster(ClusterConfig::default())),
                    clock::now(),
                );
            }
        }
        Ok(())
    }

    /// Build a [`ClusterConfig`] for a listener from its current frontend
    /// cluster routing + timeouts. The per-cluster knobs (responses/requests/
    /// PPv2/affinity) are populated by [`apply_cluster`](Self::apply_cluster)
    /// when an `AddCluster` carries a `udp` block; absent that they stay at the
    /// proto defaults.
    fn cluster_config_for(
        &self,
        listener: &UdpListener<N::Datagram>,
        _token: Token,
    ) -> ClusterConfig {
        let cluster = listener.cluster_id.clone().unwrap_or_default();
        let mut cfg = ClusterConfig {
            cluster: cluster.clone(),
            front_timeout: Duration::from_secs(u64::from(listener.config.front_timeout)),
            back_timeout: Duration::from_secs(u64::from(listener.config.back_timeout)),
            ..Default::default()
        };
        // Fold in the cluster's cached UDP knobs (set by a prior or later
        // `AddCluster`) so the order of `AddCluster` vs `AddUdpFrontend` does not
        // matter — both rebuilds of a manager's `ClusterConfig` converge on the
        // same per-cluster contract.
        if let Some(udp) = self.cluster_udp_config.get(&cluster) {
            apply_udp_knobs(&mut cfg, udp);
        }
        // Per-source flow limits: opt-in, from the cluster's own
        // `max_connections_per_ip` / `max_connections_per_subnet` only. An
        // absent value is unlimited; the global defaults are NOT inherited.
        // The subnet prefixes are the worker's boot-time ones.
        let (per_ip, per_subnet) = self
            .cluster_flow_limits
            .get(&cluster)
            .copied()
            .unwrap_or_default();
        cfg.max_flows_per_ip = per_ip.unwrap_or(0);
        cfg.max_flows_per_subnet = per_subnet.unwrap_or(0);
        (cfg.subnet_ipv4_prefix, cfg.subnet_ipv6_prefix) = self.subnet_prefixes;
        cfg
    }

    /// The flow manager of the listener at `token`.
    #[cfg(test)]
    pub(crate) fn manager(&self, token: Token) -> Option<Rc<RefCell<UdpManager>>> {
        self.managers.get(&token).cloned()
    }

    /// Apply an `AddCluster` to every listener routing to it: fold the UDP
    /// cluster knobs (affinity / responses / requests / PPv2) into the
    /// manager's `ClusterConfig`, and rebuild the LB policy (HRW/Maglev table)
    /// via the shared `BackendMap`.
    fn apply_cluster(&mut self, cluster: &Cluster) {
        // 1. LB policy (HRW/Maglev rebuild happens inside the BackendMap).
        self.backends
            .borrow_mut()
            .set_load_balancing_policy_for_cluster(
                &cluster.cluster_id,
                LoadBalancingAlgorithms::try_from(cluster.load_balancing).unwrap_or_default(),
                cluster
                    .load_metric
                    .and_then(|n| LoadMetric::try_from(n).ok()),
            );

        // 1b. Health settings from the cluster's `udp.health` block, if any.
        // Mode HEALTH_OFF / no health block disables probing for this cluster.
        let settings = udp_health_settings(cluster);
        let config = cluster.udp.as_ref().and_then(|udp| udp.health.as_ref());
        if let Some(config) = config.filter(|_| settings.is_some()) {
            for (key, value, instead) in unusable_values(config) {
                warn!(
                    "{} cluster {}: udp.health.{} = {} cannot be used, the probes use {} instead",
                    log_module_context!(),
                    cluster.cluster_id,
                    key,
                    value,
                    instead
                );
            }
        }
        self.health
            .set_cluster(&cluster.cluster_id, settings, &self.network);

        // 1c. Cache the UDP knobs so a frontend added in EITHER order picks them
        // up via `cluster_config_for`. An `AddCluster` without a `udp` block
        // clears the cache (back to proto defaults).
        match &cluster.udp {
            Some(udp) => {
                self.cluster_udp_config
                    .insert(cluster.cluster_id.as_str().into(), udp.clone());
            }
            None => {
                self.cluster_udp_config.remove(cluster.cluster_id.as_str());
            }
        }
        self.cluster_flow_limits.insert(
            cluster.cluster_id.as_str().into(),
            (
                cluster.max_connections_per_ip,
                cluster.max_connections_per_subnet,
            ),
        );

        // 2. Per-cluster UDP knobs into the managers routing to this cluster.
        // `cluster_config_for` now folds the cached knobs in, so the rebuild is
        // identical regardless of whether the frontend or the cluster came
        // first.
        let now = clock::now();
        let tokens: Vec<Token> = self
            .cluster_for_listener
            .iter()
            .filter(|(_, c)| ***c == *cluster.cluster_id)
            .map(|(t, _)| *t)
            .collect();
        for token in tokens {
            let Some(listener) = self.listeners.get(&token) else {
                continue;
            };
            let cfg = {
                let l = listener.borrow();
                self.cluster_config_for(&l, token)
            };
            if let Some(mgr) = self.managers.get(&token) {
                mgr.borrow_mut()
                    .handle_input(ManagerInput::Config(ConfigEvent::SetCluster(cfg)), now);
            }
        }
    }

    /// Inherent dispatch entry point — the server calls this directly (UDP does
    /// not implement `ProxyConfiguration`). Handles UDP frontends, cluster
    /// config, listener removal, and stop. No accept / create_session.
    pub fn notify(&mut self, message: WorkerRequest) -> WorkerResponse {
        let request_type = match message.content.request_type {
            Some(t) => t,
            None => return WorkerResponse::error(message.id, "Empty request"),
        };
        match request_type {
            RequestType::AddUdpFrontend(front) => match self.add_udp_front(front) {
                Ok(()) => WorkerResponse::ok(message.id),
                Err(err) => WorkerResponse::error(message.id, err),
            },
            RequestType::RemoveUdpFrontend(front) => match self.remove_udp_front(front) {
                Ok(()) => WorkerResponse::ok(message.id),
                Err(err) => WorkerResponse::error(message.id, err),
            },
            RequestType::AddCluster(cluster)
            | RequestType::AddClusterWithRequestLatency(cluster) => {
                self.apply_cluster(&cluster);
                WorkerResponse::ok(message.id)
            }
            RequestType::RemoveCluster(cluster_id) => {
                let tokens: Vec<Token> = self
                    .cluster_for_listener
                    .iter()
                    .filter(|(_, c)| ***c == *cluster_id)
                    .map(|(t, _)| *t)
                    .collect();
                for token in tokens {
                    if let Some(mgr) = self.managers.get(&token) {
                        mgr.borrow_mut().handle_input(
                            ManagerInput::Config(ConfigEvent::SetCluster(ClusterConfig::default())),
                            clock::now(),
                        );
                    }
                }
                self.cluster_udp_config.remove(cluster_id.as_str());
                self.cluster_flow_limits.remove(cluster_id.as_str());
                self.health.remove_cluster(&cluster_id, &self.network);
                WorkerResponse::ok(message.id)
            }
            RequestType::SoftStop(_) => {
                info!(
                    "{} {} processing soft shutdown",
                    log_module_context!(),
                    message.id
                );
                // Drain: admit no new flows. Then actively tear down existing
                // flows so the worker reaches `base_sessions_count` and exits
                // promptly instead of waiting out each flow's idle timeout. UDP
                // has no half-sent response to preserve, so an immediate flow
                // teardown on soft-stop is the right graceful behavior (a stray
                // in-flight reply may be lost, which is acceptable for a
                // best-effort datagram proxy).
                let now = clock::now();
                for mgr in self.managers.values() {
                    mgr.borrow_mut()
                        .handle_input(ManagerInput::Config(ConfigEvent::Drain), now);
                }
                // Drive teardown through each manager (FlowEvicted + CloseFlow
                // per flow) so the active-flows gauge balances to zero.
                for session in self.listener_sessions.values() {
                    session.borrow_mut().close_all_flows(now);
                }
                self.listener_sessions.clear();
                // The listeners stay, for the orders that name them until the
                // worker leaves. Their sockets do not, nor does one parked by a
                // failed activation, which is bound too.
                for listener in self.listeners.values() {
                    let mut listener = listener.borrow_mut();
                    listener.active = false;
                    listener.parked_socket = None;
                    listener
                        .socket
                        .take()
                        .map(|mut sock| self.network.deregister_datagram(&mut sock));
                }
                WorkerResponse::processing(message.id)
            }
            RequestType::HardStop(_) => {
                info!("{} {} hard shutdown", log_module_context!(), message.id);
                let now = clock::now();
                // Drive teardown through each manager (FlowEvicted + CloseFlow
                // per flow) so the active-flows gauge balances to zero before the
                // managers are dropped below.
                for session in self.listener_sessions.values() {
                    session.borrow_mut().close_all_flows(now);
                }
                self.listener_sessions.clear();
                for (_, l) in std::mem::take(&mut self.listeners) {
                    l.borrow_mut()
                        .socket
                        .take()
                        .map(|mut sock| self.network.deregister_datagram(&mut sock));
                }
                self.managers.clear();
                WorkerResponse::ok(message.id)
            }
            RequestType::Status(_) => {
                info!("{} {} status", log_module_context!(), message.id);
                WorkerResponse::ok(message.id)
            }
            RequestType::RemoveListener(remove) => {
                if !self.remove_listener(&remove.listener_key()) {
                    WorkerResponse::error(
                        message.id,
                        format!("no UDP listener to remove at address {:?}", remove.address),
                    )
                } else {
                    WorkerResponse::ok(message.id)
                }
            }
            command => {
                debug!(
                    "{} {} unsupported message for UDP proxy, ignoring {:?}",
                    log_module_context!(),
                    message.id,
                    command
                );
                WorkerResponse::error(message.id, "unsupported message")
            }
        }
    }
}

/// Fold a proto [`UdpClusterConfig`](sozu_command::proto::command::UdpClusterConfig)
/// into a [`ClusterConfig`], applying the proto defaults for absent fields.
/// Single source of truth so `apply_cluster` (live push) and
/// `cluster_config_for` (frontend add / rebuild) never diverge.
fn apply_udp_knobs(cfg: &mut ClusterConfig, udp: &sozu_command::proto::command::UdpClusterConfig) {
    cfg.affinity_with_port = matches!(
        udp.affinity_key
            .and_then(|k| UdpAffinityKey::try_from(k).ok()),
        Some(UdpAffinityKey::SourceIpPort)
    );
    cfg.responses = udp.responses.unwrap_or(0);
    cfg.requests = udp.requests.unwrap_or(0);
    cfg.send_proxy_protocol = udp.send_proxy_protocol.unwrap_or(false);
    cfg.proxy_protocol_every_datagram = udp.proxy_protocol_every_datagram.unwrap_or(false);
}

/// The settings of the UDP prober a cluster asks for, `None` when it asks for
/// none: no `udp.health` block, or a block whose mode is `HEALTH_OFF`.
///
/// The one definition of "this cluster has an armed UDP prober":
/// `UdpProxy::apply_cluster` arms the prober from it, and `Worker::add_cluster`
/// (`crates/proto/src/server.rs`) records the same answer in the `BackendMap`
/// (`BackendMap::set_udp_health_prober`, `crates/proto/src/backends.rs`), so the reset
/// of a cluster's backends that follows the loss of its HTTP/TCP health check
/// leaves alone the `Backend.health` this prober writes.
pub fn udp_health_settings(cluster: &Cluster) -> Option<UdpHealthSettings> {
    cluster.udp.as_ref().and_then(|udp| {
        udp.health.as_ref().and_then(|h| {
            let mode = h
                .mode
                .and_then(|m| sozu_command::proto::command::UdpHealthMode::try_from(m).ok());
            match mode {
                Some(sozu_command::proto::command::UdpHealthMode::HealthOff) => None,
                // A health block without a mode asks for a probe too.
                _ => Some(UdpHealthSettings::from_proto(h)),
            }
        })
    })
}

/// Fallback auto `max_flows` when `RLIMIT_NOFILE` can't be read.
const DEFAULT_AUTO_MAX_FLOWS: usize = 1024;

/// `max_flows == 0` means "auto": ~70% of the soft `RLIMIT_NOFILE`, so the fd
/// budget adapts to the host without hand-tuning (one fd + one slab slot per
/// flow). Falls back to a conservative constant when the limit can't be read.
///
/// The auto derivation is clamped to `slab_headroom` (the global
/// `max_connections`): every admitted flow consumes one descriptor and one slot
/// of the shared `SessionManager` slab, so an unclamped ~70%-of-RLIMIT value on a
/// host with a very large fd limit could inflate the slab to hundreds of
/// thousands of entries. These slots are not charged to the accept gate
/// (`SessionManager::insert_flow_slot`). The descriptors are shared with HTTP and
/// TCP, and the cap is that of one listener. An *explicitly configured*
/// `max_flows` is honoured as-is (the operator opted in); only the auto value is
/// capped. A `slab_headroom` of 0 (no connection budget configured) disables the
/// clamp.
fn effective_max_flows(configured: u32, slab_headroom: usize) -> usize {
    if configured != 0 {
        return configured as usize;
    }
    let auto = match soft_rlimit_nofile() {
        Some(soft) if soft > 0 => (soft.saturating_mul(7) / 10).max(1) as usize,
        _ => DEFAULT_AUTO_MAX_FLOWS,
    };
    if slab_headroom == 0 {
        auto
    } else {
        auto.min(slab_headroom).max(1)
    }
}

/// Clamp a configured `max_rx_datagram_size` to the global `buffer_size`
/// (defense in depth): the per-session `recv_buf` is sized `max_rx + 1`, so a
/// raw worker `AddUdpListener`/`UpdateUdpListener` carrying e.g.
/// `max_rx_datagram_size = u32::MAX` must NOT be able to allocate a ~4 GB
/// buffer. A `buffer_size` of 0 (unset) leaves the value untouched.
fn clamp_max_rx(configured: usize, buffer_size: usize) -> usize {
    if buffer_size == 0 {
        configured
    } else {
        configured.min(buffer_size)
    }
}

/// The `ProxySession` backing one UDP listener. The server's generic readiness
/// path drives this (UDP is not in the listen-accept arm). It owns the per-flow
/// connected upstream sockets and demuxes events by token.
pub struct UdpListenerSession<N: UdpNetwork> {
    /// The listener this session serves.
    listener: Rc<RefCell<UdpListener<N::Datagram>>>,
    /// The sans-io manager for this listener.
    manager: Rc<RefCell<UdpManager>>,
    /// Shared backend map for LB selection.
    backends: Rc<RefCell<BackendMap>>,
    /// The network of the proxy, to open and watch the sockets of the flows.
    network: N,
    /// Slab the per-flow upstream tokens are inserted into (the same `Rc` the
    /// listener-session is registered under: multi-token pattern).
    sessions: Rc<RefCell<SessionManager>>,
    /// The listener's own token (client recv + timer key).
    listener_token: Token,
    /// Listener address (for logging).
    address: SocketAddr,
    /// Per-flow connected upstream sockets, keyed by their slab token.
    upstream_sockets: HashMap<Token, N::Datagram>,
    /// Per-flow bounded egress queues for the forward path, keyed by the
    /// upstream token. A datagram lands here only when the connected upstream
    /// socket returns `WouldBlock`; the socket is then reregistered
    /// `READABLE | WRITABLE` and drained on the next writable event. Dropped
    /// together with the socket on flow close (no leak, gauge stays correct).
    upstream_write_queues: HashMap<Token, WriteQueue>,
    /// Bounded egress queue for the client-return path (replies fanned back
    /// through the single listener socket via `send_to`). Engaged only when the
    /// listener socket returns `WouldBlock`; the listener is then reregistered
    /// `READABLE | WRITABLE` and drained on its next writable event.
    client_write_queue: WriteQueue,
    /// `upstream_token -> FlowId` for NAT-return demux.
    upstream_to_flow: HashMap<Token, FlowId>,
    /// `FlowId -> upstream_token` to tear down on close.
    flow_to_upstream: HashMap<FlowId, Token>,
    /// `FlowId -> admission Instant` for `udp.flow.duration` on close.
    flow_started: HashMap<FlowId, Instant>,
    /// `FlowId -> (client, backend)` for the log line of a closed flow.
    flow_endpoints: HashMap<FlowId, (SocketAddr, Option<SocketAddr>)>,
    /// `FlowId -> the backend that counts this flow` (`Backend::open_flow`):
    /// the backend itself, so that a flow is taken off the one it was given,
    /// even after that backend was removed and another one added under the
    /// same id. As long as an entry is here the removed backend is not
    /// dropped, and it is its drop that sends `RemovedBackendHasNoConnections`.
    flow_backends: HashMap<FlowId, Rc<RefCell<Backend>>>,
    /// The client source whose datagram is currently being drained. Lets
    /// `on_send_to_backend` resolve the right per-flow upstream socket for an
    /// already-established flow (where no `OpenUpstream` precedes the send).
    /// `None` while draining backend-side or timer-driven outputs.
    in_flight_client: Option<SocketAddr>,
    /// The flow whose upstream was just opened in this drain pass — covers the
    /// new-flow path where `OpenUpstream{flow}` immediately precedes the first
    /// `SendToBackend`.
    in_flight_flow: Option<FlowId>,
    /// Shadow of the manager's flow table: client source address → `FlowId`.
    /// Lets the shell resolve the owning flow for a `SendToBackend` on an
    /// established flow from the in-flight client source. Kept in lockstep with
    /// `OpenUpstream` / `CloseFlow`.
    client_key_to_flow: HashMap<SocketAddr, FlowId>,
    /// What the full flow table did since this listener last logged it, and
    /// when that was (`TableFullReport`).
    table_full: TableFullReport,
    /// Reusable recv scratch buffer, sized to `max_rx_datagram_size`.
    recv_buf: Vec<u8>,
    /// The sockets that the last pass left with datagrams to read.
    unread: Unread,
    /// Whether an event came since `ready` last ran. `update_readiness` reads
    /// what the event announces, so the `ready` that follows it reads nothing:
    /// one pass, one budget.
    has_event: bool,
    /// The currently-armed `TIMER` handle, so a re-arm cancels the previous
    /// deadline instead of leaking timer-slab entries.
    ///
    /// `None` whenever nothing is armed, which includes the moment an expiry is
    /// delivered: `Timer::poll` removes the entry from its slab. `timeout`
    /// clears it there so the field means what it says locally, rather than
    /// holding a handle that is merely harmless. Harmless it is —
    /// `cancel_timeout` rejects a delivered handle outright, because
    /// `set_timeout_at` clamps every new entry past `self.tick` while a
    /// delivered one sat at or below it, so no successor in that slab slot can
    /// ever match its tick
    /// (`test_a_delivered_timeout_handle_cannot_cancel_its_slot_successor`,
    /// `crates/proto/src/timer.rs`). Keeping the invariant local beats resting on that
    /// two-hop argument from another module.
    timer_handle: Option<crate::timer::Timeout>,
}

impl<N: UdpNetwork> UdpListenerSession<N> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        listener: Rc<RefCell<UdpListener<N::Datagram>>>,
        manager: Rc<RefCell<UdpManager>>,
        backends: Rc<RefCell<BackendMap>>,
        network: N,
        sessions: Rc<RefCell<SessionManager>>,
        listener_token: Token,
    ) -> Self {
        let (address, max_rx) = {
            let l = listener.borrow();
            (l.address, l.config.max_rx_datagram_size as usize)
        };
        UdpListenerSession {
            listener,
            manager,
            backends,
            network,
            sessions,
            listener_token,
            address,
            upstream_sockets: HashMap::new(),
            upstream_write_queues: HashMap::new(),
            client_write_queue: WriteQueue::new(CLIENT_WRITE_QUEUE_CAP),
            upstream_to_flow: HashMap::new(),
            flow_to_upstream: HashMap::new(),
            flow_started: HashMap::new(),
            flow_endpoints: HashMap::new(),
            flow_backends: HashMap::new(),
            in_flight_client: None,
            in_flight_flow: None,
            client_key_to_flow: HashMap::new(),
            table_full: TableFullReport::default(),
            // Size the recv scratch to `max_rx + 1`, NOT `max_rx`: a UDP
            // `recv_from` truncates the datagram to the buffer length and
            // silently discards the tail. If the buffer were exactly `max_rx`,
            // an oversized datagram would arrive as a `max_rx`-byte payload —
            // indistinguishable from a legal one — and be forwarded truncated.
            // The extra byte lets the manager observe `len == max_rx + 1 >
            // max_rx` and drop it (`DropReason::Truncated`) instead.
            recv_buf: vec![0u8; max_rx.saturating_add(1).max(1)],
            unread: Unread::default(),
            has_event: false,
            timer_handle: None,
        }
    }

    /// Resize the recv scratch buffer to `max_rx + 1` (the same `+ 1` sizing as
    /// [`new`](Self::new): the extra byte lets the manager observe an oversized
    /// datagram as `len == max_rx + 1 > max_rx` and drop it as `Truncated`
    /// rather than silently forwarding a kernel-truncated payload). Called from
    /// `UdpProxy::update_listener` when a config push changes the listener's
    /// `max_rx_datagram_size`. Resizing larger zero-fills the new tail; resizing
    /// smaller truncates the (idle, between-datagram) scratch — both are safe
    /// because the buffer holds no live datagram across calls.
    fn resize_recv_buf(&mut self, max_rx: usize) {
        self.recv_buf.resize(max_rx.saturating_add(1).max(1), 0u8);
    }

    /// Drain the datagrams waiting on the listener socket into the manager, to
    /// `WouldBlock` or to the budget of the pass ([`DATAGRAMS_PER_PASS`]). The
    /// socket is watched edge-triggered, so what the budget leaves on it is
    /// noted in [`Unread`].
    fn ingest_client(&mut self, now: Instant) {
        self.unread.listener = false;
        let mut budget = DATAGRAMS_PER_PASS;
        // Pull the socket out behind a short borrow then operate on it.
        loop {
            if budget == 0 {
                self.unread.listener = true;
                return;
            }
            let result = {
                let listener = self.listener.borrow();
                let Some(socket) = listener.socket.as_ref() else {
                    return;
                };
                let received = self.network.recv_from(socket, &mut self.recv_buf);
                received.map(|(len, src)| {
                    let dst = announced_destination(
                        src,
                        listener.configured_public_address(),
                        listener.local_address,
                    );
                    (len, src, dst)
                })
            };
            match result {
                Ok((len, src, dst)) => {
                    budget -= 1;
                    // Mark the in-flight client so `on_send_to_backend` can
                    // resolve the owning flow's upstream socket for an
                    // already-established flow (no `OpenUpstream` precedes it).
                    self.in_flight_client = Some(src);
                    self.in_flight_flow = None;
                    let len = len.min(self.recv_buf.len());
                    // Borrow the payload via a split so the mutable borrow of
                    // `self.manager` does not alias `self.recv_buf`.
                    let payload: &[u8] = &self.recv_buf[..len];
                    // SAFETY-free: `handle_input` only reads the slice; the
                    // borrow checker is satisfied because `recv_buf` and
                    // `manager` are disjoint fields.
                    let mgr = self.manager.clone();
                    // The backend set, borrowed for this admission only. The
                    // manager selects from it; the shell no longer does
                    // (#1340, Question 6).
                    let backends = self.backends.clone();
                    let mut backends = backends.borrow_mut();
                    mgr.borrow_mut().handle_input(
                        ManagerInput::ClientDatagram {
                            src,
                            dst,
                            payload,
                            backends: &mut *backends,
                        },
                        now,
                    );
                    drop(backends);
                    // Drain outputs after each datagram to bound queue growth.
                    self.drain_outputs(now);
                    self.in_flight_client = None;
                }
                Err(ref e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    debug!(
                        "{} recv_from error on UDP listener: {}",
                        log_context!(self),
                        e
                    );
                    break;
                }
            }
        }
    }

    /// Drain datagrams waiting on one flow's connected upstream socket into the
    /// manager as `BackendDatagram`s, and count them in `budget`.
    ///
    /// The drain runs to `WouldBlock`, because the socket is registered
    /// edge-triggered, or until `budget` is spent: the socket is then noted in
    /// [`Unread`], for [`Self::read_on`]. A hard `recv` error does not end it: on
    /// Linux a connected UDP socket returns the pending ICMP error
    /// (`ECONNREFUSED` after a port-unreachable, say) from its next `recv`, AHEAD
    /// of the datagrams already queued, and that `recv` clears it. Stopping there
    /// would leave those datagrams unread until an unrelated later datagram raises
    /// a new edge, or lose them with the flow.
    /// The run of consecutive errors is bounded by `UPSTREAM_RECV_ERROR_BUDGET`
    /// so an error that never clears cannot spin the worker.
    ///
    /// Each error read here says that a datagram of the flow was refused on its
    /// way to the backend, so it is counted as one that a `send` refuses. The
    /// socket keeps the last error only: a burst may count for one.
    fn ingest_upstream(&mut self, upstream_token: Token, budget: &mut usize, now: Instant) {
        self.unread.forget_upstream(upstream_token);
        let Some(&flow) = self.upstream_to_flow.get(&upstream_token) else {
            return;
        };
        let mut consecutive_errors: u32 = 0;
        loop {
            if *budget == 0 {
                self.unread.push_upstream(upstream_token);
                return;
            }
            let result = {
                let Some(socket) = self.upstream_sockets.get(&upstream_token) else {
                    return;
                };
                self.network.recv(socket, &mut self.recv_buf)
            };
            match result {
                Ok(len) => {
                    *budget -= 1;
                    consecutive_errors = 0;
                    let len = len.min(self.recv_buf.len());
                    let payload: &[u8] = &self.recv_buf[..len];
                    let mgr = self.manager.clone();
                    mgr.borrow_mut()
                        .handle_input(ManagerInput::BackendDatagram { flow, payload }, now);
                    self.drain_outputs(now);
                }
                Err(ref e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    debug!(
                        "{} recv error on upstream socket: {}",
                        log_context!(self),
                        e
                    );
                    count_egress_drops(EgressDrop::SendError, 1);
                    consecutive_errors += 1;
                    if consecutive_errors >= UPSTREAM_RECV_ERROR_BUDGET {
                        break;
                    }
                }
            }
        }
    }

    /// Read on the sockets that the last pass left with datagrams to read. The
    /// flows share one budget, whatever their number.
    fn read_on(&mut self, now: Instant) {
        if self.unread.listener {
            self.ingest_client(now);
        }
        let mut budget = DATAGRAMS_PER_PASS;
        while budget > 0
            && let Some(token) = self.unread.upstreams.pop_front()
        {
            self.ingest_upstream(token, &mut budget, now);
        }
    }

    /// Drain the manager's output queue, acting on each `Output`.
    fn drain_outputs(&mut self, now: Instant) {
        let mgr = self.manager.clone();
        loop {
            let out = mgr.borrow_mut().poll_output();
            let Some(out) = out else { break };
            match out {
                Output::OpenUpstream { flow, backend } => self.on_open_upstream(flow, backend, now),
                Output::SendToBackend(transmit) => self.on_send_to_backend(transmit),
                Output::SendToClient(transmit) => self.on_send_to_client(transmit),
                Output::ArmTimer(deadline) => self.arm_timer(deadline, now),
                Output::Metric(ev) => {
                    self.report_table_full(ev, now);
                    Self::record_metric(ev)
                }
                Output::CloseFlow(flow) => {
                    let reason = mgr.borrow().last_close_reason();
                    self.on_close_flow(flow, reason);
                }
                // `UdpManager::drop_datagram` announces each drop twice, as
                // `Output::Metric(MetricEvent::DatagramDropped)` and as this
                // output. The counters move on the metric event alone
                // (`record_metric`); counting here too read every core-side
                // drop double in `udp.datagrams.dropped` and its reason
                // counter. The output stays what the core's own tests observe,
                // and the shell logs nothing for it: it is driven by spoofable
                // datagrams.
                Output::Drop(_) => {}
            }
        }
        self.check_flow_backends();
    }

    /// A flow is counted on a backend exactly as long as it has an upstream
    /// socket. Checked once the outputs of the manager are drained, when every
    /// flow it closed is gone from the maps.
    fn check_flow_backends(&self) {
        debug_assert_eq!(
            self.flow_backends.len(),
            self.flow_to_upstream.len(),
            "each flow with an upstream socket is counted on one backend"
        );
        debug_assert!(
            self.flow_backends
                .keys()
                .all(|flow| self.flow_to_upstream.contains_key(flow)),
            "a flow without an upstream socket is counted on no backend"
        );
    }

    /// Say, at most once per [`TABLE_FULL_REPORT_INTERVAL`], that the flow
    /// table is full and what that did to new flows. Before this line a full
    /// table showed in the counters only, and new clients were dropped
    /// without a word in the log.
    fn report_table_full(&mut self, ev: MetricEvent, now: Instant) {
        let Some((displaced, shed)) = self.table_full.record(ev, now) else {
            return;
        };
        let (flows, max_flows) = {
            let manager = self.manager.borrow();
            (manager.flow_count(), manager.max_flows())
        };
        warn!(
            "{} flow table full ({} flows, max_flows {}): since the last report, {} new flow(s) took the slot of a flow that was not yet a conversation and {} were dropped because every flow was one. Reported at most once every {} seconds; udp.flows.evicted.table_full and udp.flows.shed count each one",
            log_context!(self),
            flows,
            max_flows,
            displaced,
            shed,
            TABLE_FULL_REPORT_INTERVAL.as_secs(),
        );
    }

    fn on_open_upstream(&mut self, flow: FlowId, backend: SocketAddr, now: Instant) {
        // The client source for this flow is the one currently in flight. Kept
        // before the socket opens, because a flow whose socket does not open
        // closes too, and the line that says so names both ends.
        let client = self.in_flight_client.unwrap_or(self.address);
        self.flow_endpoints.insert(flow, (client, Some(backend)));
        let mut socket = match self.network.connect_datagram(backend) {
            Ok(socket) => socket,
            Err(e) => {
                // EMFILE/ENFILE/connect refusal → shed this flow, never panic.
                warn!(
                    "{} could not open upstream socket to {}: {}; shedding flow {}",
                    log_context!(self),
                    backend,
                    e,
                    flow
                );
                incr!(names::udp::FLOWS_SHED);
                // The manager already moved this flow toward Established and
                // counted it; abort it so the `max_flows` slot frees immediately
                // (FlowEvicted balances the gauge) instead of squatting until the
                // idle timeout. Keep the FLOWS_SHED metric above for the
                // EMFILE/refused case. `abort_flow` enqueues FlowEvicted +
                // CloseFlow for the surrounding `drain_outputs` loop.
                self.manager
                    .borrow_mut()
                    .abort_flow(flow, now, CloseReason::Aborted);
                return;
            }
        };
        // Multi-token pattern, templated on the back-token allocation in
        // `TcpSession::connect_to_backend` (`crates/proto/src/tcp.rs`): a fresh slab
        // slot under the SAME listener-session Rc, registered READABLE so its
        // readiness reaches `Worker::ready` → demuxed back to this session by
        // `update_readiness`. The flow-table cap (`max_flows`) already bounds
        // how many upstream sockets/slots can exist, so the slab cannot grow
        // unbounded here.
        //
        // The listener token indexes a slab slot this session does not own:
        // `RemoveListener` frees it (`SessionManager::remove_listener_slot`)
        // without this session ever being told. A deactivate does NOT: it
        // re-arms the slot with the inert `ListenSession` placeholder
        // (`Worker::reserve_listen_token`), so `RemoveListener` is the only path
        // that empties the key under us. The flow is then shed: an upstream
        // socket registered under a slot nothing can demux back is unusable.
        let flow_slot = self
            .sessions
            .borrow_mut()
            .insert_flow_slot(self.listener_token);
        let Some(upstream_token) = flow_slot else {
            error!(
                "{} listener token {:?} is no longer in the slab; shedding flow {}",
                log_context!(self),
                self.listener_token,
                flow
            );
            // No `udp.flows.shed`: that counter documents new flows dropped at
            // the `max_flows` cap or under fd pressure (doc/configure.md), which
            // this is not. Same choice as the registration-failure path just
            // below, which also aborts without touching it. Like it, abort the
            // flow the manager already counted so its `max_flows` slot frees now
            // (FlowEvicted balances the gauge).
            self.manager
                .borrow_mut()
                .abort_flow(flow, now, CloseReason::Aborted);
            return;
        };
        if let Err(e) = self.network.register_datagram(&mut socket, upstream_token) {
            error!(
                "{} could not register upstream socket: {}",
                log_context!(self),
                e
            );
            self.sessions.borrow_mut().remove_flow_slot(upstream_token);
            // The flow is Established in the manager but has no usable upstream
            // socket: abort it so its `max_flows` slot frees now (FlowEvicted
            // balances the gauge) rather than squatting until idle timeout.
            self.manager
                .borrow_mut()
                .abort_flow(flow, now, CloseReason::Aborted);
            return;
        }
        self.upstream_sockets.insert(upstream_token, socket);
        self.upstream_to_flow.insert(upstream_token, flow);
        self.flow_to_upstream.insert(flow, upstream_token);
        // `flow_to_upstream` and `upstream_to_flow` are inverse maps: the token
        // in one points back to the flow in the other. A broken inverse would let
        // a backend reply demux to the wrong client (a NAT-return mismatch).
        debug_assert_eq!(
            self.upstream_to_flow.get(&upstream_token),
            Some(&flow),
            "upstream_to_flow must map the new token back to its flow"
        );
        debug_assert_eq!(
            self.flow_to_upstream.get(&flow),
            Some(&upstream_token),
            "flow_to_upstream must map the flow back to its upstream token"
        );
        self.flow_started.insert(flow, clock::now());
        if let Some(src) = self.in_flight_client {
            self.client_key_to_flow.insert(src, flow);
            // The shadow flow-table only ever holds live flows: the flow we just
            // mapped must have a live upstream token (it is the one we just
            // opened). Pairs the on-close drop in `on_close_flow`.
            debug_assert!(
                self.flow_to_upstream.contains_key(&flow),
                "client_key_to_flow points at flow {flow} with no live upstream token"
            );
        }
        self.count_on_backend(flow);
        // This flow's first SendToBackend (if any) follows immediately.
        self.in_flight_flow = Some(flow);
    }

    /// Count a flow on the backend it was given, now that its upstream socket
    /// is open, so that the next selections weigh it
    /// (`crate::load_balancing::RequestUnit::Flow`). `on_close_flow` takes it
    /// off.
    fn count_on_backend(&mut self, flow: FlowId) {
        let backend = {
            let manager = self.manager.borrow();
            let backends = self.backends.borrow();
            manager.flow(flow).and_then(|flow| {
                backends
                    .backends
                    .get(&flow.config.cluster)?
                    .find_backend_by_identity(flow.backend_id.as_deref()?, &flow.backend_addr?)
                    .cloned()
            })
        };
        // With `requests = 1` the datagram that opens a flow also ends it: the
        // manager has forgotten the flow already, and its `CloseFlow` comes
        // later in this drain. There is nothing to count for the next
        // selection, nor to take off at the close.
        let Some(backend) = backend else {
            return;
        };
        backend.borrow_mut().open_flow();
        let counted_before = self.flow_backends.insert(flow, backend);
        debug_assert!(
            counted_before.is_none(),
            "flow {flow} is counted on a backend already"
        );
    }

    fn on_send_to_backend(&mut self, transmit: crate::protocol::udp::Transmit) {
        // Resolve the owning flow precisely (NOT by `transmit.dst`, which two
        // flows to the same backend would alias — sending on the wrong
        // connected socket misroutes that backend's reply to the wrong client).
        //   * new flow:  `OpenUpstream{flow}` set `in_flight_flow` just before.
        //   * established flow: resolve via the in-flight client source through
        //     the shell-side `client source -> flow` shadow of the flow table.
        let flow = self.in_flight_flow.or_else(|| {
            self.in_flight_client
                .and_then(|src| self.client_key_to_flow.get(&src).copied())
        });
        let token = flow.and_then(|f| self.flow_to_upstream.get(&f).copied());
        let Some(token) = token else {
            // No resolved flow / upstream socket: this is not a queue-full drop.
            count_egress_drops(EgressDrop::SocketGone, 1);
            return;
        };
        let Some(socket) = self.upstream_sockets.get(&token) else {
            // Socket already gone (flow closed mid-drain): unknown-flow, not
            // queue-full.
            count_egress_drops(EgressDrop::SocketGone, 1);
            return;
        };
        // If a queue is already backed up for this flow, preserve FIFO order —
        // do NOT jump the line with the fast-path `send`. Append (or drop on
        // overflow) and let the WRITABLE drain catch up.
        if let Some(q) = self.upstream_write_queues.get_mut(&token)
            && !q.is_empty()
        {
            if !q.push(transmit.dst, transmit.payload) {
                debug!("{} upstream write queue full, dropping", log_context!(self));
                count_egress_drops(EgressDrop::WriteQueueFull, 1);
            }
            return;
        }
        match self.network.send(socket, &transmit.payload) {
            Ok(_) => {}
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                // Kernel send buffer full: enqueue (bounded) and arm WRITABLE so
                // the next writable event drains it. Drop + metric only at cap.
                let q = self
                    .upstream_write_queues
                    .entry(token)
                    .or_insert_with(|| WriteQueue::new(UPSTREAM_WRITE_QUEUE_CAP));
                if q.push(transmit.dst, transmit.payload) {
                    self.arm_upstream_writable(token);
                } else {
                    debug!("{} upstream write queue full, dropping", log_context!(self));
                    count_egress_drops(EgressDrop::WriteQueueFull, 1);
                }
            }
            Err(e) => {
                debug!("{} upstream send error: {}", log_context!(self), e);
                // Hard send error (e.g. ECONNREFUSED), not a queue-full drop.
                count_egress_drops(EgressDrop::SendError, 1);
            }
        }
    }

    /// Reregister a flow's connected upstream socket for `READABLE | WRITABLE`
    /// so a queued forward datagram gets a writable wake (the edge-triggered
    /// analog of `signal_pending_write`). Idempotent enough — the network coalesces a
    /// repeated interest set.
    fn arm_upstream_writable(&mut self, token: Token) {
        if let Some(socket) = self.upstream_sockets.get_mut(&token)
            && let Err(e) = self.network.reregister_datagram(
                socket,
                token,
                Interest::READABLE | Interest::WRITABLE,
            )
        {
            debug!(
                "{} could not arm WRITABLE on upstream socket: {}",
                log_context!(self),
                e
            );
        }
    }

    /// Drop a flow's upstream socket back to `READABLE`-only once its write queue
    /// has fully drained, so an empty socket no longer wakes the loop on every
    /// writable edge (a permanently-WRITABLE UDP socket would busy-loop).
    fn disarm_upstream_writable(&mut self, token: Token) {
        if let Some(socket) = self.upstream_sockets.get_mut(&token)
            && let Err(e) = self
                .network
                .reregister_datagram(socket, token, Interest::READABLE)
        {
            debug!(
                "{} could not disarm WRITABLE on upstream socket: {}",
                log_context!(self),
                e
            );
        }
    }

    /// Drain a flow's upstream write queue on a writable event. Re-sends in FIFO
    /// order until `WouldBlock` or empty; on empty, drops WRITABLE interest.
    fn drain_upstream_queue(&mut self, token: Token) {
        let Some(mut queue) = self.upstream_write_queues.remove(&token) else {
            return;
        };
        let socket = self.upstream_sockets.get(&token);
        let Some(socket) = socket else {
            // Socket gone (flow closed mid-drain): discard the queue.
            count_egress_drops(EgressDrop::SocketGone, queue.discard());
            return;
        };
        let emptied = queue.drain(|_dst, payload| match self.network.send(socket, payload) {
            Ok(_) => SendOutcome::Sent,
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => SendOutcome::WouldBlock,
            Err(_) => SendOutcome::Dropped,
        });
        if emptied {
            self.disarm_upstream_writable(token);
        } else {
            // Still backed up: put the queue back and keep WRITABLE armed.
            self.upstream_write_queues.insert(token, queue);
        }
    }

    fn on_send_to_client(&mut self, transmit: crate::protocol::udp::Transmit) {
        // Preserve FIFO: if the client-return queue is already backed up, append
        // (or drop on overflow) rather than jumping the line via the fast path.
        if !self.client_write_queue.is_empty() {
            if !self.client_write_queue.push(transmit.dst, transmit.payload) {
                debug!("{} client write queue full, dropping", log_context!(self));
                count_egress_drops(EgressDrop::WriteQueueFull, 1);
            }
            return;
        }
        let send_result = {
            let listener = self.listener.borrow();
            let Some(socket) = listener.socket.as_ref() else {
                // The listener handed its socket over and its flows went on
                // (`UdpProxy::give_back_listeners`): the reply cannot leave.
                count_egress_drops(EgressDrop::SocketGone, 1);
                return;
            };
            self.network
                .send_to(socket, &transmit.payload, transmit.dst)
        };
        match send_result {
            Ok(_) => {}
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                // Listener send buffer full: enqueue (bounded) + arm WRITABLE on
                // the listener so the next writable event drains it.
                if self.client_write_queue.push(transmit.dst, transmit.payload) {
                    self.arm_client_writable();
                } else {
                    debug!("{} client write queue full, dropping", log_context!(self));
                    count_egress_drops(EgressDrop::WriteQueueFull, 1);
                }
            }
            Err(e) => {
                debug!("{} client send_to error: {}", log_context!(self), e);
                // Hard send_to error, not a queue-full drop.
                count_egress_drops(EgressDrop::SendError, 1);
            }
        }
    }

    /// Reregister the listener socket for `READABLE | WRITABLE` so a queued
    /// client-return datagram gets a writable wake. The listener token routes
    /// the writable event back into `update_readiness`.
    fn arm_client_writable(&mut self) {
        let mut listener = self.listener.borrow_mut();
        let Some(socket) = listener.socket.as_mut() else {
            return;
        };
        if let Err(e) = self.network.reregister_datagram(
            socket,
            self.listener_token,
            Interest::READABLE | Interest::WRITABLE,
        ) {
            debug!(
                "{} could not arm WRITABLE on listener socket: {}",
                log_context!(self),
                e
            );
        }
    }

    /// Drop the listener socket back to `READABLE`-only once the client-return
    /// queue is empty (a permanently-WRITABLE listener would busy-loop).
    fn disarm_client_writable(&mut self) {
        let mut listener = self.listener.borrow_mut();
        let Some(socket) = listener.socket.as_mut() else {
            return;
        };
        if let Err(e) =
            self.network
                .reregister_datagram(socket, self.listener_token, Interest::READABLE)
        {
            debug!(
                "{} could not disarm WRITABLE on listener socket: {}",
                log_context!(self),
                e
            );
        }
    }

    /// Drop the client-return queue because the listener socket it was waiting
    /// on has left (`UdpProxy::give_back_listeners`) or leaves with the
    /// listener ([`close_all_flows`](Self::close_all_flows)), counting each
    /// datagram.
    ///
    /// A queued reply is lost with its socket, as when `send_to` hits a hard
    /// error, and the counter is the one the egress paths already use for a
    /// socket that is gone (`udp.datagrams.dropped.unknown_flow`, see
    /// `UdpListenerSession::on_send_to_backend`), once per datagram. Nothing
    /// here touches the network: the caller deregisters the socket, so there
    /// is no WRITABLE interest left to disarm.
    fn discard_client_queue(&mut self) {
        count_egress_drops(EgressDrop::SocketGone, self.client_write_queue.discard());
        debug_assert!(
            self.client_write_queue.is_empty(),
            "a discarded client-return queue must be empty"
        );
    }

    /// Drain the client-return write queue on a listener writable event. Re-sends
    /// in FIFO order until `WouldBlock` or empty; on empty, drops WRITABLE.
    fn drain_client_queue(&mut self) {
        let emptied = self.listener.borrow().socket.as_ref().map(|socket| {
            self.client_write_queue.drain(|dst, payload| {
                match self.network.send_to(socket, payload, *dst) {
                    Ok(_) => SendOutcome::Sent,
                    Err(ref e) if e.kind() == ErrorKind::WouldBlock => SendOutcome::WouldBlock,
                    Err(_) => SendOutcome::Dropped,
                }
            })
        });
        match emptied {
            Some(true) => self.disarm_client_writable(),
            Some(false) => {}
            // The listener handed its socket over.
            None => self.discard_client_queue(),
        }
    }

    /// The body of [`ProxySession::timeout`], evaluated at `now` instead of
    /// the current instant, so a test can deliver a wheel expiry at an exact
    /// point of a simulated clock.
    fn timeout_at(&mut self, token: Token, now: Instant) -> SessionIsToBeClosed {
        if token == self.listener_token {
            // The wheel entry that fired is CONSUMED: `Timer::poll` removed it
            // from the timer's slab. Say so, so the field is true on its own
            // terms rather than by an argument made in `timer.rs` — a handle
            // left here is inert (`cancel_timeout`'s tick guard can never match
            // a delivered entry) but claims an arming that does not exist.
            self.timer_handle = None;
            self.manager.borrow_mut().handle_timeout(now);
            // Re-arm: `handle_timeout` cleared the manager's `armed_deadline`
            // for the same reason, so `reschedule` emits a fresh ArmTimer
            // whenever a flow is still scheduled — including when this expiry
            // found nothing due, which is the common case for an entry the
            // wheel delivered early (`crate::timer` rounds to the nearest
            // tick). `drain_outputs` applies it. Never close the listener on a
            // flow timeout.
            self.drain_outputs(now);
        }
        false
    }

    /// Map the single manager-wide `ArmTimer(deadline)` onto the thread-local
    /// `TIMER`, keyed by the **listener token**: when it fires, the run loop
    /// calls `Worker::timeout(listener_token)` → `session.timeout(token)` →
    /// `manager.handle_timeout(now)`.
    fn arm_timer(&mut self, mut deadline: Instant, now: Instant) {
        if !self.unread.is_empty() {
            // It can have elapsed long ago, and the wheel would give each tick since.
            deadline = deadline.max(clock::now());
        }
        let delay = deadline.saturating_duration_since(now);
        TIMER.with(|timer| {
            let mut timer = timer.borrow_mut();
            // Cancel the previous deadline so re-arming does not leak timer-slab
            // entries. This is the re-arm-while-still-armed path (a datagram
            // pushed the deadline back); on the expiry path `timeout` has
            // already cleared the handle, because the entry it named is gone.
            if let Some(old) = self.timer_handle.take() {
                let _ = timer.cancel_timeout(&old);
            }
            // Counted from `now`, the instant `deadline` was computed against,
            // not from a fresh clock read: the entry then lands on the grid
            // point `deadline` itself maps to, however late this drain runs.
            self.timer_handle = Some(timer.set_timeout_from(now, delay, self.listener_token));
        });
    }

    fn on_close_flow(&mut self, flow: FlowId, reason: Option<CloseReason>) {
        if let Some(token) = self.flow_to_upstream.remove(&flow) {
            if let Some(mut socket) = self.upstream_sockets.remove(&token)
                && let Err(e) = self.network.deregister_datagram(&mut socket)
            {
                debug!("{} deregister upstream on close: {}", log_context!(self), e);
            }
            // Drop any queued (un-drained) forward datagrams with the socket so
            // the per-flow queue cannot leak; gauge correctness is preserved
            // because the queue holds bytes, not flow-count state. With
            // `requests` a datagram can be queued by the drain that closes its
            // flow, so this is a loss that ordinary traffic can meet.
            if let Some(mut queue) = self.upstream_write_queues.remove(&token) {
                count_egress_drops(EgressDrop::SocketGone, queue.discard());
            }
            self.upstream_to_flow.remove(&token);
            self.unread.forget_upstream(token);
            self.sessions.borrow_mut().remove_flow_slot(token);
            // On close, all per-flow maps drop the flow together: neither
            // direction of the upstream-token map may still reference it.
            debug_assert!(
                !self.upstream_to_flow.values().any(|&f| f == flow),
                "on_close_flow left upstream_to_flow referencing closed flow {flow}"
            );
            debug_assert!(
                !self.flow_to_upstream.contains_key(&flow),
                "on_close_flow left flow_to_upstream entry for closed flow {flow}"
            );
        }
        if let Some(backend) = self.flow_backends.remove(&flow) {
            backend.borrow_mut().close_flow();
        }
        if let Some(started) = self.flow_started.remove(&flow) {
            let duration = clock::now() - started;
            time!(names::udp::FLOW_DURATION, duration.as_millis());
        }
        let (client, backend) = self
            .flow_endpoints
            .remove(&flow)
            .unwrap_or((self.address, None));
        // Drop the shadow flow-table entry if it still points at this flow.
        if self.client_key_to_flow.get(&client) == Some(&flow) {
            self.client_key_to_flow.remove(&client);
        }
        // The shadow flow-table must no longer map THIS flow id. A surviving
        // entry would misroute a later established-flow `SendToBackend` onto a
        // freed upstream token.
        debug_assert!(
            !self.client_key_to_flow.values().any(|&f| f == flow),
            "on_close_flow left client_key_to_flow referencing closed flow {flow}"
        );
        info!(
            "{} flow closed: {}",
            log_flow_context!(flow, client, backend),
            reason.map_or("unknown", CloseReason::as_str)
        );
    }

    fn record_metric(ev: MetricEvent) {
        match ev {
            MetricEvent::FlowCreated => {
                incr!(names::udp::FLOWS_CREATED);
                gauge_add!(names::udp::ACTIVE_FLOWS, 1);
            }
            MetricEvent::FlowEvicted => {
                incr!(names::udp::FLOWS_EVICTED);
                gauge_add!(names::udp::ACTIVE_FLOWS, -1);
            }
            MetricEvent::FlowShed => {
                incr!(names::udp::FLOWS_SHED);
            }
            // The `FlowEvicted` of the same flow follows and moves
            // `udp.flows.evicted` and the gauge: this counter only says why.
            MetricEvent::FlowDisplaced => {
                incr!(names::udp::FLOWS_EVICTED_TABLE_FULL);
            }
            MetricEvent::FlowShedSourceLimit => {
                incr!(names::udp::FLOWS_SHED);
                incr!(names::udp::FLOWS_SHED_SOURCE_LIMIT);
            }
            MetricEvent::DatagramIn(bytes) => {
                incr!(names::udp::DATAGRAMS_IN);
                count!(names::udp::BYTES_IN, bytes as i64);
            }
            MetricEvent::DatagramOut(bytes) => {
                incr!(names::udp::DATAGRAMS_OUT);
                count!(names::udp::BYTES_OUT, bytes as i64);
            }
            MetricEvent::DatagramDropped(reason) => Self::record_drop(reason),
        }
    }

    fn record_drop(reason: DropReason) {
        incr!(names::udp::DATAGRAMS_DROPPED);
        match reason {
            DropReason::Invalid => incr!(names::udp::DROPPED_INVALID),
            DropReason::Truncated => incr!(names::udp::DROPPED_TRUNCATED),
            DropReason::NoBackend => incr!(names::udp::DROPPED_NO_BACKEND),
            DropReason::Shed => incr!(names::udp::DROPPED_SHED),
            DropReason::UnknownFlow => incr!(names::udp::DROPPED_UNKNOWN_FLOW),
        }
    }

    /// Tear down every active flow on this listener **through the manager**, so
    /// each close emits `FlowEvicted` + `CloseFlow` exactly once and the shell's
    /// normal `on_close_flow` handler frees the upstream
    /// socket + slab slot and decrements `udp.active_flows`. Used on soft/hard
    /// stop, listener remove, and listener deactivate so the worker reaches its
    /// `base_sessions_count` and exits promptly instead of waiting out every
    /// flow's idle timeout — and so the active-flows gauge does not leak by N
    /// (the bug the old direct-teardown path had: it cleared the shell maps
    /// without telling the manager, so `FlowEvicted` never fired).
    ///
    /// On a deactivate where the manager is *retained* (not dropped), this also
    /// resets the manager's flow table to empty, keeping manager and shell
    /// consistent. The listener socket and the listener-session slab slot are
    /// left intact (the listener slot is part of `base_sessions_count` and
    /// reclaimed when the worker exits); only the connectionless per-flow slots
    /// — which are NOT counted in `nb_connections` and so removed without
    /// `decr` — are freed.
    pub fn close_all_flows(&mut self, now: Instant) {
        // Drive teardown through the manager: it emits one `FlowEvicted` +
        // `CloseFlow` per live flow into its output queue. Draining those runs
        // `record_metric(FlowEvicted)` (the single gauge decrement) and
        // `on_close_flow` (frees socket + slab slot + shell maps) per flow.
        self.manager.borrow_mut().close_all(now);
        self.drain_outputs(now);
        debug_assert!(
            self.flow_backends.is_empty(),
            "no backend counts a flow once every flow is closed"
        );
        // After `close_all`, the manager's flow table is empty and it armed no
        // new timer (an empty table has no deadline, so `reschedule` emits
        // nothing). Cancel any residual shell timer so it can't fire against a
        // now-flowless listener.
        if let Some(handle) = self.timer_handle.take() {
            TIMER.with(|timer| {
                let _ = timer.borrow_mut().cancel_timeout(&handle);
            });
        }
        // Every caller takes the listener out of service with its socket, so
        // no writable event will drain the replies that wait for it.
        self.discard_client_queue();
    }
}

impl<N: UdpNetwork + 'static> ProxySession for UdpListenerSession<N> {
    fn protocol(&self) -> Protocol {
        Protocol::UDPListen
    }

    fn update_readiness(&mut self, token: Token, events: Ready) {
        self.has_event = true;
        // WRITABLE first: a previously-`WouldBlock` socket can now accept queued
        // egress. Drain before reading so the kernel send buffer has room before
        // this pass enqueues more (and so a writable-only event still drains).
        if events.is_writable() {
            if token == self.listener_token {
                self.drain_client_queue();
            } else if self.upstream_to_flow.contains_key(&token) {
                self.drain_upstream_queue(token);
            }
        }
        // A datagram that the machine of the backend refused (an ICMP port
        // unreachable, say) comes back as an error alone, with nothing to read.
        // It has to be read all the same: left on the socket, it is the answer
        // of the next `send`, whose datagram never leaves, although the backend
        // may be back since.
        let is_refused = events.is_error() && token != self.listener_token;
        if !events.is_readable() && !is_refused {
            return;
        }
        let now = clock::now();
        if token == self.listener_token {
            self.ingest_client(now);
        } else if self.upstream_to_flow.contains_key(&token) {
            let mut budget = DATAGRAMS_PER_PASS;
            self.ingest_upstream(token, &mut budget, now);
        }
    }

    fn ready(&mut self, _session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
        // What an event asks for is done in `update_readiness`: it has the firing
        // token, the generic `ready()` does not. Without an event, the worker
        // runs a session that yielded.
        if !std::mem::take(&mut self.has_event) {
            self.read_on(clock::now());
        }
        self.unread.end_pass();
        // Never close the listener session here — it lives for the listener's
        // lifetime.
        false
    }

    fn yielded(&mut self) -> bool {
        !self.unread.is_empty()
    }

    fn timeout(&mut self, token: Token) -> SessionIsToBeClosed {
        let now = clock::now();
        if token != self.listener_token {
            return false;
        }
        // One timeout stands for the deadlines of all the flows. The datagram that puts
        // off another may still wait in a socket.
        let heard_until = TIMER.with_borrow(|timer| timer.polled_at()).unwrap_or(now);
        if let Some(read_until) = self.unread.read_until(now) {
            return self.timeout_at(token, heard_until.min(read_until));
        }
        // The manager still has a deadline armed, and this stands for it.
        self.timer_handle = None;
        self.arm_timer(now, now);
        false
    }

    fn close(&mut self) {
        // Tear down any still-live flows THROUGH the manager (FlowEvicted +
        // CloseFlow per flow) so `udp.active_flows` balances to zero even if the
        // server reaps this listener session directly without a prior
        // proxy-driven `close_all_flows`. In the common path
        // (`close_all_flows` already ran) the manager has no live flows, so this
        // is a cheap no-op. Also cancels the residual idle timer.
        self.close_all_flows(clock::now());
        // Any leftover shell maps are dropped here (the manager-driven close
        // above already freed what each flow held, its egress queue included).
        self.upstream_write_queues.clear();
        self.upstream_to_flow.clear();
        self.flow_to_upstream.clear();
        // Deregister + drop the listener socket. Never shutdown(Both) — UDP has
        // no connection to shut down; just deregister + drop the fds.
        let mut listener = self.listener.borrow_mut();
        if let Some(socket) = listener.socket.as_mut() {
            let _ = self.network.deregister_datagram(socket);
        }
        listener.active = false;
    }

    fn last_event(&self) -> Instant {
        // The listener session lives for the listener's lifetime — it is never a
        // zombie even when idle. Mirror `ListenSession::last_event` (which
        // returns `now`) so the `zombie_check` (which has no listener-protocol
        // exclusion) never reaps a quiet UDP listener. Per-flow idle reaping is
        // handled by the manager's timer wheel, not the zombie sweep.
        clock::now()
    }

    fn print_session(&self) {
        error!(
            "{} UDP listener session: {} active flows, {} upstream sockets",
            log_context!(self),
            self.manager.borrow().flow_count(),
            self.upstream_sockets.len(),
        );
    }

    fn frontend_token(&self) -> Token {
        self.listener_token
    }

    fn shutting_down(&mut self) -> SessionIsToBeClosed {
        // The listener session is a *listener*, not a connection: it was never
        // counted by `SessionManager::incr` (only accepted sessions are), so it
        // MUST NOT be routed through the connection-counted
        // `shut_down_sessions_by_frontend_tokens` path — that calls `decr`,
        // which underflows `nb_connections` and panics (`assert!(nb != 0)` at
        // `server.rs`). This mirrors `ListenSession::shutting_down` (which also
        // returns `false`). Soft-stop draining is owned by
        // `UdpProxy::notify(SoftStop)`: it flips every manager to `Drain` and
        // deregisters the listener sockets, so existing flows reach teardown and
        // no new flow is admitted. The slot is reclaimed when the worker exits.
        false
    }

    fn cluster_id(&self) -> Option<ClusterId> {
        self.listener.borrow().cluster_id.clone()
    }
}

#[allow(unused_imports)]
pub(crate) use {log_context, log_flow_context, log_module_context};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::{register, udp_connect};

    use std::{cell::Cell, os::fd::AsRawFd};

    use crate::over_mio::{UdpListenerSession, UdpProxy};
    use mio::net::UdpSocket;

    #[test]
    fn effective_max_flows_explicit_value_is_used() {
        // An explicit value is honoured verbatim, ignoring the slab headroom
        // clamp (the operator opted in).
        assert_eq!(effective_max_flows(42, 0), 42);
        assert_eq!(effective_max_flows(42, 10), 42);
    }

    #[test]
    fn effective_max_flows_auto_is_positive() {
        // 0 = auto: derives ~70% of RLIMIT_NOFILE, always >= 1.
        assert!(effective_max_flows(0, 0) >= 1);
    }

    #[test]
    fn effective_max_flows_auto_is_clamped_to_slab_headroom() {
        // Auto derivation is capped at the slab headroom (max_connections) so a
        // UDP listener can't inflate the shared slab. A headroom of 0 disables
        // the clamp.
        assert!(effective_max_flows(0, 4) <= 4);
        assert!(effective_max_flows(0, 4) >= 1);
    }

    #[test]
    fn clamp_max_rx_respects_buffer_size() {
        // The configured rx size is clamped to buffer_size; an unset (0)
        // buffer_size leaves it untouched.
        assert_eq!(clamp_max_rx(u32::MAX as usize, 16_384), 16_384);
        assert_eq!(clamp_max_rx(1_024, 16_384), 1_024);
        assert_eq!(clamp_max_rx(u32::MAX as usize, 0), u32::MAX as usize);
    }

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// A fake socket whose `send` outcome is scripted per call. Lets the
    /// `WriteQueue` state machine be exercised with zero real I/O: we feed a
    /// sequence of `SendOutcome`s and record what was sent in order.
    struct FakeSocket {
        /// Outcomes returned by successive `send` calls (front = next).
        script: RefCell<VecDeque<SendOutcome>>,
        /// Payloads that `Sent`/`Dropped` actually consumed, in order.
        consumed: RefCell<Vec<Vec<u8>>>,
        /// Default outcome once the script is exhausted.
        default: Cell<bool>, // true = Sent, false = WouldBlock
    }

    impl FakeSocket {
        fn new(script: Vec<SendOutcome>, default_sent: bool) -> Self {
            FakeSocket {
                script: RefCell::new(script.into()),
                consumed: RefCell::new(Vec::new()),
                default: Cell::new(default_sent),
            }
        }

        fn send(&self, payload: &[u8]) -> SendOutcome {
            let outcome = self.script.borrow_mut().pop_front().unwrap_or({
                if self.default.get() {
                    SendOutcome::Sent
                } else {
                    SendOutcome::WouldBlock
                }
            });
            if matches!(outcome, SendOutcome::Sent | SendOutcome::Dropped) {
                self.consumed.borrow_mut().push(payload.to_vec());
            }
            outcome
        }
    }

    #[test]
    fn write_queue_push_until_full_then_drops() {
        let mut q = WriteQueue::new(2);
        assert!(q.is_empty());
        assert!(q.push(addr(1), vec![1]));
        assert!(q.push(addr(2), vec![2]));
        assert_eq!(q.len(), 2);
        // At capacity: the third push is rejected (caller drops + counts).
        assert!(!q.push(addr(3), vec![3]));
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn write_queue_drains_in_fifo_order_on_writable() {
        let mut q = WriteQueue::new(8);
        for i in 0..4u8 {
            assert!(q.push(addr(i as u16), vec![i]));
        }
        // All sends succeed: drain empties the queue, FIFO preserved.
        let sock = FakeSocket::new(vec![], true);
        let emptied = q.drain(|_dst, payload| sock.send(payload));
        assert!(emptied);
        assert!(q.is_empty());
        assert_eq!(
            *sock.consumed.borrow(),
            vec![vec![0u8], vec![1u8], vec![2u8], vec![3u8]]
        );
    }

    #[test]
    fn write_queue_stops_on_wouldblock_and_resumes() {
        let mut q = WriteQueue::new(8);
        for i in 0..3u8 {
            assert!(q.push(addr(i as u16), vec![i]));
        }
        // First send ok, then WouldBlock: drain sends one and stops, leaving two.
        let sock = FakeSocket::new(vec![SendOutcome::Sent, SendOutcome::WouldBlock], false);
        let emptied = q.drain(|_dst, payload| sock.send(payload));
        assert!(!emptied);
        assert_eq!(q.len(), 2);
        assert_eq!(*sock.consumed.borrow(), vec![vec![0u8]]);
        // Front is still the second datagram (FIFO preserved across the stall).
        assert_eq!(q.queue.front().unwrap().1, vec![1u8]);
        // Second writable event: now everything goes through.
        let sock2 = FakeSocket::new(vec![], true);
        let emptied2 = q.drain(|_dst, payload| sock2.send(payload));
        assert!(emptied2);
        assert!(q.is_empty());
        assert_eq!(*sock2.consumed.borrow(), vec![vec![1u8], vec![2u8]]);
    }

    #[test]
    fn write_queue_hard_error_drops_one_and_continues() {
        let mut q = WriteQueue::new(8);
        for i in 0..3u8 {
            assert!(q.push(addr(i as u16), vec![i]));
        }
        // Middle datagram hard-errors: it is popped + skipped, the rest proceed.
        let sock = FakeSocket::new(
            vec![SendOutcome::Sent, SendOutcome::Dropped, SendOutcome::Sent],
            true,
        );
        let emptied = q.drain(|_dst, payload| sock.send(payload));
        assert!(emptied);
        assert!(q.is_empty());
        // The dropped datagram (1) was consumed-for-accounting but the queue is
        // empty and the surviving datagrams (0, 2) went out in order.
        assert_eq!(
            *sock.consumed.borrow(),
            vec![vec![0u8], vec![1u8], vec![2u8]]
        );
    }

    #[test]
    fn write_queue_empties_cleanly_when_already_empty() {
        let mut q = WriteQueue::new(4);
        let sock = FakeSocket::new(vec![], true);
        // Draining an empty queue is a no-op that reports emptied = true.
        let emptied = q.drain(|_dst, payload| sock.send(payload));
        assert!(emptied);
        assert!(q.is_empty());
        assert!(sock.consumed.borrow().is_empty());
    }

    /// `on_open_upstream` clones the listener session out of the slab to
    /// register the new flow's upstream socket under a second token (the
    /// multi-token pattern). That slot belongs to the SERVER, not to this
    /// session: `RemoveListener` frees it with `slab.try_remove` and tells the
    /// session nothing (a deactivate does not — it re-arms the slot with the
    /// inert placeholder, see `Worker::reserve_listen_token`). Indexing a freed
    /// slab key panics, and this one runs on the datagram path of a listener
    /// the operator just touched.
    ///
    /// No datagram sequence reaches the pairing on its own -- `Worker::ready`
    /// will not dispatch to a session whose slab entry is gone, so the flow
    /// that would call this never starts -- which is exactly why the slot is
    /// read fallibly rather than trusted: nothing else re-validates
    /// `listener_token` for the whole life of the session. The state is
    /// synthesized here directly.
    ///
    /// The lost wakeup end to end: a real `TIMER` wheel, a real
    /// `UdpListenerSession`, a real `UdpManager` — and an idle flow that must
    /// actually be evicted.
    ///
    /// `crate::timer` rounds a delay to the NEAREST tick, so the listener's
    /// single wheel entry is delivered up to 50 ms BEFORE the flow's idle
    /// deadline when the poll lands on the tick grid
    /// (`test_timeout_fires_up_to_half_a_tick_early`, `crates/proto/src/timer.rs`) and
    /// up to 99 ms off-grid (see `duration_to_tick`), and the delivery
    /// CONSUMES the entry. Any earliness at all is enough for what follows.
    /// `UdpListenerSession::timeout` then runs `handle_timeout` at a `now`
    /// short of the deadline: nothing is due, nothing closes. Unless the
    /// manager re-arms on a fire it did not act on, no wheel entry exists any
    /// more and this flow is never reaped — it holds its `max_flows` slot, its
    /// upstream socket, its slab slot and its `udp.active_flows` count until
    /// some *other* flow's deadline happens to move the manager's minimum.
    ///
    /// The early fire is forced, not hoped for. The wheel sits on a fixed
    /// 100 ms grid anchored at the thread-local `TIMER`'s private `start`, so
    /// the test first parks a throwaway entry to read one grid point out of the
    /// wheel, then places the flow's deadline 30 ms past a later grid point.
    /// 30 ms rounds down, so the entry is delivered at that grid point — 30 ms
    /// early — and the assertions below check that against the wheel rather
    /// than assuming it.
    ///
    /// The clock is simulated, not the wheel. The real `TIMER`, with its real
    /// nearest-tick rounding, is armed with `Timer::set_timeout_from` and
    /// polled with `Timer::poll_at`, and the session handles each expiry
    /// through `timeout_at` — all at instants the test derives from one
    /// `Instant::now()` read. The defect lives entirely in `duration_to_tick`'s
    /// arithmetic on those instants, so nothing is lost, and no scheduling
    /// delay can move an arming onto the next grid point or push the early
    /// fire past the deadline (issue #1619).
    ///
    /// To SEE THIS RED: remove `self.armed_deadline = None;` from the top of
    /// `UdpManager::handle_timeout` (`crates/proto/src/protocol/udp/manager.rs`). The
    /// `wheel re-armed after the early fire` assertion fails first, reporting a
    /// `next wheel date` of `tv_sec: 18446744073760881` — the `TICK_MAX`
    /// sentinel every slot carries when the wheel holds nothing — and with that
    /// assertion removed the final one fails with `the idle flow was never
    /// evicted, left: 1  right: 0`.
    ///
    /// The other half of the rule, `self.timer_handle = None;` below, is NOT
    /// covered by this test and no test here forces it red — nor could one:
    /// a delivered handle is already inert, since `cancel_timeout`'s tick guard
    /// can never match the successor in its slab slot
    /// (`test_a_delivered_timeout_handle_cannot_cancel_its_slot_successor`,
    /// `crates/proto/src/timer.rs`, pins that). Clearing it is hygiene — it keeps the
    /// field's meaning local instead of load-bearing on `timer.rs` internals —
    /// not a fix for a reachable defect.
    #[test]
    fn an_early_wheel_fire_still_evicts_the_idle_flow() {
        use crate::backends::Backend;
        use crate::testing::{ServerParts, prebuild_server, provide_port};

        const CLUSTER: &str = "udp-idle-eviction";

        let ServerParts {
            registry,
            sessions,
            pool,
            backends,
            ..
        } = prebuild_server(16, 16384, false).expect("could not prebuild a test server");

        // A reachable backend so the flow is admitted and established rather
        // than dropped by the core's no-backend path (`DropReason::NoBackend`).
        backends.borrow_mut().add_backend(
            CLUSTER,
            Backend::new(
                "backend-1",
                SocketAddr::from(([127, 0, 0, 1], provide_port())),
                None,
                None,
                None,
            ),
        );

        let address =
            sozu_command::proto::command::SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let config = sozu_command::config::ListenerBuilder::new_udp(address)
            .to_udp(None)
            .expect("could not build a UdpListenerConfig for the test");

        let listener_token = {
            let mut session_manager = sessions.borrow_mut();
            let entry = session_manager.slab.vacant_entry();
            let token = Token(entry.key());
            entry.insert(Rc::new(RefCell::new(crate::server::ListenSession {
                protocol: Protocol::UDPListen,
            })));
            token
        };

        let mut proxy = UdpProxy::new(registry, sessions.clone(), pool, backends, 16, 16384);
        proxy
            .add_listener(config, listener_token)
            .expect("could not add the test UDP listener");
        proxy
            .activate_listener(&address.into(), None)
            .expect("could not activate the test UDP listener");
        let session = proxy
            .build_session(listener_token)
            .expect("could not build the test UDP listener session");

        // A ruler for the wheel: park a throwaway entry, read the absolute
        // instant the wheel would fire it, and leave it there to be consumed
        // below (cancelling it would leave a stale `next_tick` behind).
        //
        // `now` is the simulated clock's origin, and the only clock read that
        // steers this test. It is taken inside `TIMER.with`, after the thread-local
        // wheel exists, so its private `start` can never lie after it.
        let probe_token = Token(usize::MAX);
        let (now, grid) = TIMER.with(|timer| {
            let mut timer = timer.borrow_mut();
            let now = Instant::now();
            timer.set_timeout_from(now, Duration::ZERO, probe_token);
            let grid = timer
                .next_poll_date()
                .expect("the probe must put a date on the wheel");
            (now, grid)
        });

        // The grid point the flow's entry will be delivered at: strictly after
        // the probe's (so they land in different wheel slots) and far enough
        // ahead that the flow is armed before it.
        let mut fires_at = grid + Duration::from_millis(100);
        while fires_at < now + Duration::from_millis(60) {
            fires_at += Duration::from_millis(100);
        }
        // 30 ms past a grid point rounds DOWN to it: delivered 30 ms early.
        let idle_timeout = (fires_at - now) + Duration::from_millis(30);

        {
            let session = session.borrow_mut();
            let mut manager = session.manager.borrow_mut();
            manager.handle_input(
                ManagerInput::Config(ConfigEvent::SetCluster(ClusterConfig {
                    cluster: CLUSTER.into(),
                    front_timeout: idle_timeout,
                    back_timeout: idle_timeout,
                    ..Default::default()
                })),
                now,
            );
            let mut backends = session.backends.borrow_mut();
            manager.handle_input(
                ManagerInput::ClientDatagram {
                    src: SocketAddr::from(([127, 0, 0, 1], 41000)),
                    dst: SocketAddr::from(([127, 0, 0, 1], 5300)),
                    payload: b"query",
                    backends: &mut *backends,
                },
                now,
            );
        }
        // The real shell: this is what arms the wheel, via `Output::ArmTimer`.
        session.borrow_mut().drain_outputs(now);
        assert_eq!(
            session.borrow().manager.borrow().flow_count(),
            1,
            "the datagram must admit exactly one flow"
        );

        // Consume the ruler. Its slot is reset by the poll, so the wheel is
        // clean and `next_poll_date` now reports the flow's entry alone.
        assert_eq!(
            TIMER.with(|timer| timer.borrow_mut().poll_at(grid)),
            Some(probe_token),
            "the probe entry must be delivered first"
        );

        // The early fire, measured against the real wheel rather than assumed.
        let wheel_at = TIMER
            .with(|timer| timer.borrow().next_poll_date())
            .expect("the listener's wheel entry must be armed");
        let deadline = session
            .borrow()
            .manager
            .borrow()
            .poll_timeout()
            .expect("the manager must have armed an idle deadline");
        assert!(
            wheel_at < deadline,
            "precondition: the wheel must fire EARLY — wheel {wheel_at:?} < deadline \
             {deadline:?} (grid {grid:?}, expected fire {fires_at:?})"
        );

        // The early fire itself, exactly as `Server`'s run loop drives it, at
        // the wheel's own date.
        let fire = wheel_at;
        assert_eq!(
            TIMER.with(|timer| timer.borrow_mut().poll_at(fire)),
            Some(listener_token),
            "the listener's wheel entry must be delivered at the wheel's date"
        );
        assert!(
            fire < deadline,
            "the fire must land before the flow's deadline for this test to mean anything"
        );
        session.borrow_mut().timeout_at(listener_token, fire);

        // Nothing was due, so nothing closed — and the wheel entry is gone.
        assert_eq!(
            session.borrow().manager.borrow().flow_count(),
            1,
            "nothing was due at the early fire: the flow must survive it"
        );
        // The wheel must hold a real, imminent entry again. `next_poll_date`
        // mins over every slot and an empty wheel's slots all read `TICK_MAX`,
        // so it is `Some` even with nothing armed — the bound is what makes this
        // an assertion. The re-armed entry lands one tick past the deadline: the
        // manager asks for `deadline`, which is 30 ms past a grid point the wheel
        // has already passed, so `set_timeout_at` pushes it to the next one.
        let rearmed = TIMER
            .with(|timer| timer.borrow().next_poll_date())
            .expect("next_poll_date always reports a date");
        assert!(
            rearmed <= deadline + Duration::from_millis(100),
            "wheel re-armed after the early fire: an expiry the manager did not \
             act on still consumed the entry, so it owes a fresh ArmTimer \
             (next wheel date {rearmed:?}, deadline {deadline:?})"
        );

        // Past the deadline AND past the grid point the re-arm rounded up to,
        // the run loop drains the wheel again.
        let later = deadline + Duration::from_millis(150);
        while let Some(token) = TIMER.with(|timer| timer.borrow_mut().poll_at(later)) {
            session.borrow_mut().timeout_at(token, later);
        }
        assert_eq!(
            session.borrow().manager.borrow().flow_count(),
            0,
            "an early fire must not lose the wakeup: the idle flow was never evicted"
        );
    }

    /// To SEE THIS RED: restore `s.slab[self.listener_token.0].clone()` in
    /// `on_open_upstream` -- this test then panics with "invalid key".
    #[test]
    fn opening_an_upstream_without_a_listener_slab_entry_sheds_the_flow() {
        use crate::testing::{ServerParts, prebuild_server, provide_port};

        let ServerParts {
            registry,
            sessions,
            pool,
            backends,
            ..
        } = prebuild_server(16, 16384, false).expect("could not prebuild a test server");

        let address =
            sozu_command::proto::command::SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let config = sozu_command::config::ListenerBuilder::new_udp(address)
            .to_udp(None)
            .expect("could not build a UdpListenerConfig for the test");

        let listener_token = {
            let mut session_manager = sessions.borrow_mut();
            let entry = session_manager.slab.vacant_entry();
            let token = Token(entry.key());
            entry.insert(Rc::new(RefCell::new(crate::server::ListenSession {
                protocol: Protocol::UDPListen,
            })));
            token
        };

        let mut proxy = UdpProxy::new(registry, sessions.clone(), pool, backends, 16, 16384);
        proxy
            .add_listener(config, listener_token)
            .expect("could not add the test UDP listener");
        proxy
            .activate_listener(&address.into(), None)
            .expect("could not activate the test UDP listener");
        let session = proxy
            .build_session(listener_token)
            .expect("could not build the test UDP listener session");

        // The `RemoveListener` that frees the slot behind the session's back.
        sessions.borrow_mut().slab.remove(listener_token.0);

        let slab_len = sessions.borrow().slab.len();
        session.borrow_mut().on_open_upstream(
            0,
            SocketAddr::from(([127, 0, 0, 1], provide_port())),
            Instant::now(),
        );
        assert_eq!(
            sessions.borrow().slab.len(),
            slab_len,
            "a shed flow must not leave an upstream slab slot behind"
        );
    }

    /// The current value of one proxy-level counter on this test thread,
    /// absent counting as 0. `METRICS` is a `thread_local!` and libtest gives
    /// each test its own thread, but callers still assert a DELTA against a
    /// baseline, never an absolute value (same convention as `proxy_count` in
    /// `crates/proto/src/socket.rs`).
    fn proxy_count(name: &str) -> i64 {
        use sozu_command::proto::command::filtered_metrics::Inner;
        crate::metrics::METRICS.with(|metrics| {
            metrics
                .borrow_mut()
                .dump_local_proxy_metrics()
                .get(name)
                .and_then(|metric| match metric.inner {
                    Some(Inner::Count(value)) => Some(value),
                    _ => None,
                })
                .unwrap_or(0)
        })
    }

    /// A real `UdpListenerSession` over a real, activated loopback listener,
    /// with no cluster configured. The proxy is returned so it outlives the
    /// session, as it does in the tests above.
    fn loopback_listener_session() -> (UdpProxy, Rc<RefCell<UdpListenerSession>>) {
        use crate::testing::{ServerParts, prebuild_server, provide_port};

        let ServerParts {
            registry,
            sessions,
            pool,
            backends,
            ..
        } = prebuild_server(16, 16384, false).expect("could not prebuild a test server");

        let address =
            sozu_command::proto::command::SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let config = sozu_command::config::ListenerBuilder::new_udp(address)
            .to_udp(None)
            .expect("could not build a UdpListenerConfig for the test");

        let listener_token = {
            let mut session_manager = sessions.borrow_mut();
            let entry = session_manager.slab.vacant_entry();
            let token = Token(entry.key());
            entry.insert(Rc::new(RefCell::new(crate::server::ListenSession {
                protocol: Protocol::UDPListen,
            })));
            token
        };

        let mut proxy = UdpProxy::new(registry, sessions, pool, backends, 16, 16384);
        proxy
            .add_listener(config, listener_token)
            .expect("could not add the test UDP listener");
        proxy
            .activate_listener(&address.into(), None)
            .expect("could not activate the test UDP listener");
        let session = proxy
            .build_session(listener_token)
            .expect("could not build the test UDP listener session");
        (proxy, session)
    }

    /// A datagram the core refuses is one drop: `udp.datagrams.dropped` and
    /// its reason counter each move by exactly one.
    ///
    /// `UdpManager::drop_datagram` announces the drop twice, as
    /// `Output::Metric(MetricEvent::DatagramDropped(reason))` and as
    /// `Output::Drop(reason)`, and `UdpListenerSession::drain_outputs` routes
    /// both to `record_drop`, so each counter reads double. A listener with no
    /// cluster configured drops every client datagram as
    /// `DropReason::NoBackend`, which reaches no flow, socket or timer: the
    /// two counters are the only thing the drop touches.
    #[test]
    fn a_core_side_dropped_datagram_is_counted_once() {
        let (_proxy, session) = loopback_listener_session();
        let now = Instant::now();

        let total_before = proxy_count(names::udp::DATAGRAMS_DROPPED);
        let reason_before = proxy_count(names::udp::DROPPED_NO_BACKEND);

        {
            let session = session.borrow();
            let mut manager = session.manager.borrow_mut();
            let mut backends = session.backends.borrow_mut();
            manager.handle_input(
                ManagerInput::ClientDatagram {
                    src: SocketAddr::from(([127, 0, 0, 1], 41000)),
                    dst: SocketAddr::from(([127, 0, 0, 1], 5300)),
                    payload: b"query",
                    backends: &mut *backends,
                },
                now,
            );
        }
        session.borrow_mut().drain_outputs(now);

        assert_eq!(
            session.borrow().manager.borrow().flow_count(),
            0,
            "precondition: a drop allocates no flow"
        );
        assert_eq!(
            proxy_count(names::udp::DROPPED_NO_BACKEND) - reason_before,
            1,
            "one dropped datagram must move its reason counter by one"
        );
        assert_eq!(
            proxy_count(names::udp::DATAGRAMS_DROPPED) - total_before,
            1,
            "one dropped datagram must move the aggregate counter by one"
        );
    }

    /// Block until the socket reports a pending error, without consuming it.
    /// `poll(2)` reports `POLLERR` whatever the requested events, and unlike
    /// `take_error` or a `send` it leaves `sk_err` in place for the call the
    /// test is about.
    fn wait_for_pending_socket_error(socket: &UdpSocket) {
        let mut fds = [libc::pollfd {
            fd: socket.as_raw_fd(),
            events: 0,
            revents: 0,
        }];
        // SAFETY: `fds` is a valid one-element array that lives across the call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 1, 5_000) };
        assert_eq!(ready, 1, "precondition: the ICMP error must become pending");
        assert_ne!(
            fds[0].revents & libc::POLLERR,
            0,
            "precondition: the pending error must be reported as POLLERR"
        );
    }

    /// A datagram that waited in an upstream write queue and then hit a hard
    /// send error is counted as `udp.datagrams.dropped.send_error`, as
    /// `SendOutcome::Dropped` and `WriteQueue::drain` both say it is.
    ///
    /// The flow's connected socket points at a closed loopback port, so the
    /// kernel turns the ICMP port-unreachable of one probe into a pending
    /// `ECONNREFUSED`, and the next `send` -- the drain's -- fails with it.
    /// The immediate-send path counts the same error
    /// (`UdpListenerSession::on_send_to_backend`); the drain closure does not.
    #[test]
    fn a_hard_error_draining_the_upstream_queue_is_counted_as_send_error() {
        use crate::testing::provide_port;

        let (_proxy, session) = loopback_listener_session();
        let backend = SocketAddr::from(([127, 0, 0, 1], provide_port()));

        let mut socket = udp_connect(backend).expect("could not open the upstream socket");
        // A closed port: the probe is accepted by the kernel and answered by an
        // ICMP port-unreachable that sets the socket's pending error.
        socket
            .send(b"probe")
            .expect("the first send to a closed loopback port must be accepted");
        wait_for_pending_socket_error(&socket);

        let token = Token(usize::MAX - 1);
        register(
            &session.borrow().network,
            &mut socket,
            token,
            Interest::READABLE,
        )
        .expect("could not register the upstream socket");
        let mut queue = WriteQueue::new(UPSTREAM_WRITE_QUEUE_CAP);
        assert!(
            queue.push(backend, b"queued".to_vec()),
            "precondition: the queue accepts one datagram"
        );
        {
            let mut session = session.borrow_mut();
            session.upstream_sockets.insert(token, socket);
            session.upstream_write_queues.insert(token, queue);
        }

        let before = proxy_count(names::udp::DROPPED_SEND_ERROR);
        session.borrow_mut().drain_upstream_queue(token);

        assert!(
            !session.borrow().upstream_write_queues.contains_key(&token),
            "precondition: the hard error popped the datagram and emptied the queue"
        );
        assert_eq!(
            proxy_count(names::udp::DROPPED_SEND_ERROR) - before,
            1,
            "a queued datagram dropped on a hard send error must be counted"
        );
    }

    /// Same contract on the client-return queue: a datagram that waited there
    /// and then hit a hard `send_to` error is counted as
    /// `udp.datagrams.dropped.send_error`
    /// (`UdpListenerSession::drain_client_queue`; the immediate path counts it
    /// in `UdpListenerSession::on_send_to_client`).
    ///
    /// The hard error is forced with a destination port of 0, which Linux
    /// refuses with `EINVAL` before anything is sent: an unconnected socket
    /// never reports an ICMP error on `send_to`, so the upstream test's
    /// mechanism is not available here.
    #[test]
    fn a_hard_error_draining_the_client_queue_is_counted_as_send_error() {
        let (_proxy, session) = loopback_listener_session();

        let unsendable = SocketAddr::from(([127, 0, 0, 1], 0));
        assert!(
            session
                .borrow_mut()
                .client_write_queue
                .push(unsendable, b"queued".to_vec()),
            "precondition: the queue accepts one datagram"
        );

        let before = proxy_count(names::udp::DROPPED_SEND_ERROR);
        session.borrow_mut().drain_client_queue();

        assert!(
            session.borrow().client_write_queue.is_empty(),
            "precondition: the hard error popped the datagram and emptied the queue"
        );
        assert_eq!(
            proxy_count(names::udp::DROPPED_SEND_ERROR) - before,
            1,
            "a queued datagram dropped on a hard send_to error must be counted"
        );
    }

    /// The backend restarts under a client that keeps its socket, as the resolver
    /// of a system does from one question to the next. The datagram sent while
    /// nothing listened is lost, and the next one has to arrive: the refusal of the
    /// first one stayed on the upstream socket, whose next `send` answered with it
    /// and sent nothing.
    ///
    /// The refusal reaches the session as epoll reports it, an error with nothing to
    /// read (`a_refused_datagram_is_an_error_alone`, `crates/command/src/ready.rs`).
    ///
    /// TO SEE THIS RED: in `UdpListenerSession::update_readiness`, return as soon as
    /// the event is not readable. The backend then receives `after` only.
    #[test]
    fn a_refused_datagram_does_not_take_the_next_one_with_it() {
        use crate::backends::Backend;

        const CLUSTER: &str = "udp-backend-restart";
        const DEADLINE: Duration = Duration::from_secs(2);

        let (_proxy, session) = loopback_listener_session();
        let listener_address = session.borrow().address;
        let listener_token = session.borrow().listener_token;

        let listen = |address: SocketAddr| {
            let backend = std::net::UdpSocket::bind(address).expect("could not bind the backend");
            backend
                .set_read_timeout(Some(DEADLINE))
                .expect("could not set the backend read timeout");
            backend
        };
        let backend = listen(SocketAddr::from(([127, 0, 0, 1], 0)));
        let backend_address = backend.local_addr().expect("the backend has an address");
        {
            let session = session.borrow();
            session.backends.borrow_mut().add_backend(
                CLUSTER,
                Backend::new("backend-1", backend_address, None, None, None),
            );
            session.manager.borrow_mut().handle_input(
                ManagerInput::Config(ConfigEvent::SetCluster(ClusterConfig {
                    cluster: CLUSTER.into(),
                    ..Default::default()
                })),
                Instant::now(),
            );
        }

        let client =
            std::net::UdpSocket::bind(("127.0.0.1", 0)).expect("could not bind the test client");
        let send = |datagram: &[u8]| {
            client
                .send_to(datagram, listener_address)
                .expect("the client must reach the listener");
            session
                .borrow_mut()
                .update_readiness(listener_token, Ready::READABLE);
        };
        let receive = |backend: &std::net::UdpSocket| {
            let mut buffer = [0u8; 64];
            let (length, _) = backend.recv_from(&mut buffer).ok()?;
            Some(String::from_utf8_lossy(&buffer[..length]).into_owned())
        };

        send(b"before");
        assert_eq!(receive(&backend).as_deref(), Some("before"));

        // The backend stops, and the datagram of the client is refused.
        drop(backend);
        let lost_before = proxy_count(names::udp::DROPPED_SEND_ERROR);
        send(b"during");
        let upstream_token = {
            let session = session.borrow();
            let (token, socket) = session
                .upstream_sockets
                .iter()
                .next()
                .expect("the flow has its upstream socket");
            wait_for_pending_socket_error(socket);
            *token
        };
        session
            .borrow_mut()
            .update_readiness(upstream_token, Ready::ERROR);
        assert_eq!(
            proxy_count(names::udp::DROPPED_SEND_ERROR) - lost_before,
            1,
            "the refused datagram is counted, once"
        );

        // It is back, on the same address.
        let backend = listen(backend_address);
        send(b"next");
        send(b"after");
        assert_eq!(receive(&backend).as_deref(), Some("next"));
        assert_eq!(receive(&backend).as_deref(), Some("after"));
        assert_eq!(
            proxy_count(names::udp::DROPPED_SEND_ERROR) - lost_before,
            1,
            "nothing else is lost"
        );
    }

    /// Block until the socket holds a queued datagram AND a pending error, and
    /// consume neither: `poll(2)` reports `POLLIN` for the first and `POLLERR`
    /// for the second, and unlike a `recv` (even `MSG_PEEK`, which still
    /// reads and clears `sk_err` first) it leaves both in place for the call
    /// the test is about.
    fn wait_for_queued_datagram_and_pending_error(socket: &UdpSocket) {
        let wanted = libc::POLLIN | libc::POLLERR;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut fds = [libc::pollfd {
                fd: socket.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            // SAFETY: `fds` is a valid one-element array that lives across the call.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 1, 0) };
            assert!(ready >= 0, "precondition: poll(2) must not fail");
            if fds[0].revents & wanted == wanted {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "precondition: the socket must hold a queued datagram and a pending error \
                 (revents {:#x})",
                fds[0].revents
            );
            std::thread::yield_now();
        }
    }

    /// A loopback listener session whose cluster has one backend, and the socket of
    /// that backend, which never blocks.
    fn loopback_listener_session_with_a_backend() -> (
        UdpProxy,
        Rc<RefCell<UdpListenerSession>>,
        std::net::UdpSocket,
    ) {
        const CLUSTER: &str = "udp-read-budget";

        let (mut proxy, session) = loopback_listener_session();
        let cluster = Cluster {
            cluster_id: CLUSTER.to_owned(),
            ..Default::default()
        };
        route_to(&mut proxy, &session, cluster);
        let backend = add_loopback_backend(&session, CLUSTER, "backend-1");
        backend
            .set_nonblocking(true)
            .expect("could not make the backend non-blocking");
        (proxy, session, backend)
    }

    /// What a worker does with a session for one event: `Worker::ready`.
    fn give_event(session: &Rc<RefCell<UdpListenerSession>>, token: Token, ready: Ready) -> bool {
        session.borrow_mut().update_readiness(token, ready);
        run_again(session)
    }

    /// What a worker does with a session that yielded: `turn::run`. The answer says
    /// whether it yields again.
    fn run_again(session: &Rc<RefCell<UdpListenerSession>>) -> bool {
        let itself: Rc<RefCell<dyn ProxySession>> = session.to_owned();
        assert!(
            !session.borrow_mut().ready(itself),
            "a listener session never asks to be closed"
        );
        session.borrow_mut().yielded()
    }

    /// Read what waits on a socket that does not block, and count the datagrams.
    /// Loopback delivers within the `send`.
    fn datagrams_on(socket: &std::net::UdpSocket) -> usize {
        let mut buffer = [0u8; 64];
        std::iter::from_fn(|| socket.recv_from(&mut buffer).ok()).count()
    }

    /// Clients that send faster than the worker forwards must not hold it: one
    /// pass reads [`DATAGRAMS_PER_PASS`] datagrams, then the worker looks at its
    /// other sockets. No event announces what is left, so the session asks to be
    /// run again until the socket is empty, and no datagram is lost.
    ///
    /// To SEE THIS RED: in `UdpListenerSession::ingest_client`, do not count the
    /// datagrams in `budget`. The first pass then reads them all.
    #[test]
    fn a_pass_reads_a_bounded_number_of_client_datagrams() {
        const REST: usize = 5;

        let (_proxy, session, backend) = loopback_listener_session_with_a_backend();
        let (listener_address, listener_token) = {
            let session = session.borrow();
            (session.address, session.listener_token)
        };
        let client = loopback_client();
        for _ in 0..2 * DATAGRAMS_PER_PASS + REST {
            client
                .send_to(b"query", listener_address)
                .expect("the client must reach the listener");
        }

        assert!(
            give_event(&session, listener_token, Ready::READABLE),
            "a pass that stopped at its budget must ask for another one"
        );
        assert_eq!(datagrams_on(&backend), DATAGRAMS_PER_PASS);

        assert!(run_again(&session), "the socket still has datagrams");
        assert_eq!(datagrams_on(&backend), DATAGRAMS_PER_PASS);

        assert!(!run_again(&session), "the socket is empty");
        assert_eq!(datagrams_on(&backend), REST);
    }

    /// The same for what a backend sends: the flows share the budget of a pass that
    /// reads on, so that many busy ones do not hold the worker either.
    ///
    /// To SEE THIS RED: in `UdpListenerSession::ingest_upstream`, do not count the
    /// datagrams in `budget`.
    #[test]
    fn a_pass_reads_a_bounded_number_of_backend_datagrams() {
        const REST: usize = 5;

        let (_proxy, session, backend) = loopback_listener_session_with_a_backend();
        let (listener_address, listener_token) = {
            let session = session.borrow();
            (session.address, session.listener_token)
        };
        let clients: [std::net::UdpSocket; 2] = std::array::from_fn(|_| {
            let client = loopback_client();
            client
                .set_nonblocking(true)
                .expect("could not make the client non-blocking");
            client
                .send_to(b"query", listener_address)
                .expect("the client must reach the listener");
            client
        });
        assert!(!give_event(&session, listener_token, Ready::READABLE));

        let mut buffer = [0u8; 64];
        for _ in &clients {
            let (_, flow_address) = backend
                .recv_from(&mut buffer)
                .expect("the backend must receive the query of each client");
            for _ in 0..DATAGRAMS_PER_PASS + REST {
                backend
                    .send_to(b"reply", flow_address)
                    .expect("the backend must answer");
            }
        }
        let replies = || clients.iter().map(datagrams_on).sum::<usize>();

        let upstreams: Vec<Token> = session.borrow().upstream_to_flow.keys().copied().collect();
        assert_eq!(upstreams.len(), 2, "precondition: one flow for each client");
        for upstream in upstreams {
            assert!(give_event(&session, upstream, Ready::READABLE));
            assert_eq!(replies(), DATAGRAMS_PER_PASS, "each event has its budget");
        }

        assert!(!run_again(&session), "the rest of both fits in one budget");
        assert_eq!(replies(), 2 * REST);
    }

    /// A flow that closes with datagrams still to read leaves nothing to run the
    /// session for: its token can go to another socket.
    ///
    /// To SEE THIS RED: in `UdpListenerSession::on_close_flow`, do not forget the
    /// token of the flow in `unread`.
    #[test]
    fn a_flow_that_closes_is_read_no_more() {
        let (_proxy, session, backend) = loopback_listener_session_with_a_backend();
        let (listener_address, listener_token) = {
            let session = session.borrow();
            (session.address, session.listener_token)
        };
        let client = loopback_client();
        client
            .send_to(b"query", listener_address)
            .expect("the client must reach the listener");
        assert!(!give_event(&session, listener_token, Ready::READABLE));
        let (_, flow_address) = backend
            .recv_from(&mut [0u8; 64])
            .expect("the backend must receive the query");
        for _ in 0..2 * DATAGRAMS_PER_PASS {
            backend
                .send_to(b"reply", flow_address)
                .expect("the backend must answer");
        }
        let upstream = *session
            .borrow()
            .upstream_to_flow
            .keys()
            .next()
            .expect("the query opened a flow");
        assert!(give_event(&session, upstream, Ready::READABLE));

        session.borrow_mut().close_all_flows(Instant::now());

        assert!(
            !session.borrow_mut().yielded(),
            "nothing is left to read once the flow is closed"
        );
    }

    /// A handoff pauses the listeners: a session that had stopped at its budget
    /// must leave the rest to the worker that takes the socket over.
    ///
    /// To SEE THIS RED: do nothing in `UdpProxy::pause_ingress`.
    #[test]
    fn a_paused_listener_reads_on_no_more() {
        let (mut proxy, session, backend) = loopback_listener_session_with_a_backend();
        let (listener_address, listener_token) = {
            let session = session.borrow();
            (session.address, session.listener_token)
        };
        let client = loopback_client();
        for _ in 0..2 * DATAGRAMS_PER_PASS {
            client
                .send_to(b"query", listener_address)
                .expect("the client must reach the listener");
        }
        assert!(give_event(&session, listener_token, Ready::READABLE));
        assert_eq!(datagrams_on(&backend), DATAGRAMS_PER_PASS);

        proxy.pause_ingress();

        assert!(!run_again(&session), "a paused listener has nothing to do");
        assert_eq!(datagrams_on(&backend), 0, "a paused listener reads nothing");
        // `Worker::handle_remaining_readiness` gives this event once ingress resumes.
        give_event(&session, listener_token, Ready::READABLE);
        assert_eq!(datagrams_on(&backend), DATAGRAMS_PER_PASS);
    }

    /// A reply already queued on a flow's upstream socket is delivered by the
    /// readable event that reports it, even when an ICMP error is pending on
    /// the same socket.
    ///
    /// On Linux the pending `ECONNREFUSED` of a connected UDP socket is
    /// returned by the NEXT `recv`, ahead of the datagrams already queued, and
    /// the socket then reports `POLLIN | POLLERR` together (the precondition
    /// helper above asserts exactly that before the readable event is
    /// delivered). `ingest_upstream` drains an edge-triggered socket "to
    /// `WouldBlock`", but its generic `Err` arm stops at the first hard error,
    /// so the reply behind it waits for an unrelated later datagram on that
    /// socket, or dies with the flow.
    ///
    /// The ICMP error is real: a second client datagram is forwarded to the
    /// backend port after the backend socket has answered once and closed. The
    /// whole pass is one `update_readiness` on the upstream token, which is
    /// what the event loop does for the single edge the kernel reports; a
    /// second call would hide the defect, which is the missing re-drive.
    #[test]
    fn a_pending_icmp_error_does_not_strand_the_replies_queued_behind_it() {
        use crate::backends::Backend;

        const CLUSTER: &str = "udp-icmp-drain";
        const DEADLINE: Duration = Duration::from_secs(2);

        let (_proxy, session) = loopback_listener_session();
        let listener_address = session.borrow().address;
        let listener_token = session.borrow().listener_token;

        let backend =
            std::net::UdpSocket::bind(("127.0.0.1", 0)).expect("could not bind the test backend");
        backend
            .set_read_timeout(Some(DEADLINE))
            .expect("could not set the backend read timeout");
        let backend_address = backend.local_addr().expect("the backend has an address");
        {
            let session = session.borrow();
            session.backends.borrow_mut().add_backend(
                CLUSTER,
                Backend::new("backend-1", backend_address, None, None, None),
            );
            session.manager.borrow_mut().handle_input(
                ManagerInput::Config(ConfigEvent::SetCluster(ClusterConfig {
                    cluster: CLUSTER.into(),
                    ..Default::default()
                })),
                Instant::now(),
            );
        }

        let client =
            std::net::UdpSocket::bind(("127.0.0.1", 0)).expect("could not bind the test client");
        client
            .set_read_timeout(Some(DEADLINE))
            .expect("could not set the client read timeout");
        let mut buffer = [0u8; 64];

        // The first query admits the flow and opens its connected upstream socket.
        client
            .send_to(b"query-1", listener_address)
            .expect("the client must reach the listener");
        session
            .borrow_mut()
            .update_readiness(listener_token, Ready::READABLE);
        let (length, upstream_address) = backend
            .recv_from(&mut buffer)
            .expect("the backend must receive the first query");
        assert_eq!(&buffer[..length], b"query-1");

        // The backend answers, then goes away: the reply is queued on the
        // upstream socket, and the next datagram sent to the closed port
        // comes back as an ICMP port-unreachable.
        backend
            .send_to(b"reply", upstream_address)
            .expect("the backend must answer");
        drop(backend);
        client
            .send_to(b"query-2", listener_address)
            .expect("the client must reach the listener");
        session
            .borrow_mut()
            .update_readiness(listener_token, Ready::READABLE);

        let upstream_token = {
            let session = session.borrow();
            assert_eq!(
                session.upstream_sockets.len(),
                1,
                "precondition: the two queries share one flow, so one upstream socket"
            );
            let token = *session
                .upstream_sockets
                .keys()
                .next()
                .expect("one upstream socket was just asserted");
            wait_for_queued_datagram_and_pending_error(&session.upstream_sockets[&token]);
            token
        };

        // The one readable event the kernel reports for both.
        session
            .borrow_mut()
            .update_readiness(upstream_token, Ready::READABLE);

        match client.recv_from(&mut buffer) {
            Ok((length, _)) => assert_eq!(
                &buffer[..length],
                b"reply",
                "the client must receive the backend's reply"
            ),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                panic!(
                    "the reply queued behind a pending ICMP error was not delivered by the \
                     readable event that reported it: the drain stopped at the error and \
                     no further edge will come"
                )
            }
            Err(error) => panic!("unexpected error reading the client socket: {error}"),
        }
    }

    /// A full table is said once, then at most once per
    /// `TABLE_FULL_REPORT_INTERVAL`, and the line that follows a silence
    /// carries everything counted during it.
    ///
    /// Each event is caused by a client datagram whose source can be forged,
    /// so the count of log lines must not follow the count of events.
    ///
    /// To SEE THIS RED: make `due` in `TableFullReport::record` always `true`
    /// -- the second event is then reported too, and this test fails with
    /// "an event inside the interval must wait".
    #[test]
    fn a_full_table_is_reported_at_once_then_at_most_once_per_interval() {
        let start = Instant::now();
        let mut report = TableFullReport::default();

        assert_eq!(
            report.record(MetricEvent::FlowCreated, start),
            None,
            "an admission under the cap is not a full table"
        );
        assert_eq!(
            report.record(MetricEvent::FlowShedSourceLimit, start),
            None,
            "a per-source limit is a refusal the operator configured, not a full table"
        );
        assert_eq!(
            report.record(MetricEvent::FlowDisplaced, start),
            Some((1, 0)),
            "the first event must be reported at once"
        );

        let inside = start + TABLE_FULL_REPORT_INTERVAL - Duration::from_millis(1);
        assert_eq!(
            report.record(MetricEvent::FlowDisplaced, start),
            None,
            "an event inside the interval must wait"
        );
        assert_eq!(
            report.record(MetricEvent::FlowShed, inside),
            None,
            "an event inside the interval must wait, one millisecond before its end too"
        );
        assert_eq!(report.record(MetricEvent::FlowShed, inside), None);

        let after = start + TABLE_FULL_REPORT_INTERVAL;
        assert_eq!(
            report.record(MetricEvent::FlowDisplaced, after),
            Some((2, 2)),
            "the report after a silence must carry every event counted during it"
        );
        assert_eq!(
            report.record(MetricEvent::FlowShed, after),
            None,
            "the interval starts again at each report"
        );
        assert_eq!(
            report.record(MetricEvent::FlowShed, after + TABLE_FULL_REPORT_INTERVAL),
            Some((0, 2)),
            "the counts start again from zero after each report"
        );
    }

    /// Bind a loopback backend, make it the only backend of `cluster`, point
    /// the listener at that cluster and cap its flow table at `max_flows`.
    fn loopback_backend(
        session: &Rc<RefCell<UdpListenerSession>>,
        cluster: &str,
        max_flows: usize,
    ) -> std::net::UdpSocket {
        use crate::backends::Backend;

        let backend =
            std::net::UdpSocket::bind(("127.0.0.1", 0)).expect("could not bind the test backend");
        backend
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("could not set the backend read timeout");
        let backend_address = backend.local_addr().expect("the backend has an address");
        let session = session.borrow();
        session.backends.borrow_mut().add_backend(
            cluster,
            Backend::new("backend-1", backend_address, None, None, None),
        );
        let mut manager = session.manager.borrow_mut();
        manager.handle_input(
            ManagerInput::Config(ConfigEvent::SetCluster(ClusterConfig {
                cluster: cluster.into(),
                ..Default::default()
            })),
            Instant::now(),
        );
        manager.handle_input(
            ManagerInput::Config(ConfigEvent::SetMaxFlows(max_flows)),
            Instant::now(),
        );
        assert_eq!(
            manager.max_flows(),
            max_flows,
            "precondition: the cap is set"
        );
        backend
    }

    /// A loopback client with a read deadline, so a datagram that never comes
    /// fails the test instead of hanging it.
    fn loopback_client() -> std::net::UdpSocket {
        let client =
            std::net::UdpSocket::bind(("127.0.0.1", 0)).expect("could not bind the test client");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("could not set the client read timeout");
        client
    }

    /// Send `payload` from `client` through the listener, as one readable
    /// event on the listener socket, and return the address the backend saw
    /// it come from: the flow's own upstream socket.
    fn query_through(
        session: &Rc<RefCell<UdpListenerSession>>,
        client: &std::net::UdpSocket,
        backend: &std::net::UdpSocket,
        payload: &[u8],
    ) -> SocketAddr {
        let (listener_address, listener_token) = {
            let session = session.borrow();
            (session.address, session.listener_token)
        };
        client
            .send_to(payload, listener_address)
            .expect("the client must reach the listener");
        session
            .borrow_mut()
            .update_readiness(listener_token, Ready::READABLE);
        let mut buffer = [0u8; 64];
        let (length, upstream_address) = backend
            .recv_from(&mut buffer)
            .expect("the backend must receive the datagram the listener forwarded");
        assert_eq!(
            &buffer[..length],
            payload,
            "the backend must receive the client's payload"
        );
        upstream_address
    }

    /// Answer `payload` from `backend` to the upstream socket at
    /// `upstream_address`, deliver the one readable event of that socket, and
    /// read the reply on `client`.
    fn reply_through(
        session: &Rc<RefCell<UdpListenerSession>>,
        backend: &std::net::UdpSocket,
        upstream_address: SocketAddr,
        client: &std::net::UdpSocket,
        payload: &[u8],
    ) {
        backend
            .send_to(payload, upstream_address)
            .expect("the backend must answer");
        let upstream_token = {
            let session = session.borrow();
            session
                .upstream_sockets
                .iter()
                .find(|(_, socket)| socket.local_addr().ok() == Some(upstream_address))
                .map(|(token, _)| *token)
                .expect("the backend answers a flow that still has its upstream socket")
        };
        session
            .borrow_mut()
            .update_readiness(upstream_token, Ready::READABLE);
        let mut buffer = [0u8; 64];
        let (length, _) = client
            .recv_from(&mut buffer)
            .expect("the client must receive the backend's reply");
        assert_eq!(
            &buffer[..length],
            payload,
            "the client must receive the reply addressed to its flow"
        );
    }

    /// Route the listener of `proxy` to `cluster` as the control plane does
    /// (`AddCluster`, `AddUdpFrontend`).
    fn route_to(proxy: &mut UdpProxy, session: &Rc<RefCell<UdpListenerSession>>, cluster: Cluster) {
        proxy.apply_cluster(&cluster);
        proxy
            .add_udp_front(RequestUdpFrontend {
                cluster_id: cluster.cluster_id,
                address: session.borrow().address.into(),
                ..Default::default()
            })
            .expect("could not add the test UDP frontend");
    }

    /// Bind a loopback backend and add it to `cluster` under `backend_id`.
    fn add_loopback_backend(
        session: &Rc<RefCell<UdpListenerSession>>,
        cluster: &str,
        backend_id: &str,
    ) -> std::net::UdpSocket {
        let backend = loopback_client();
        let address = backend.local_addr().expect("the backend has an address");
        session.borrow().backends.borrow_mut().add_backend(
            cluster,
            crate::backends::Backend::new(backend_id, address, None, None, None),
        );
        backend
    }

    /// The two addresses, `(source, destination)`, of the PROXY protocol
    /// header in front of a datagram that `client` sends through the listener.
    fn announced_through(
        session: &Rc<RefCell<UdpListenerSession>>,
        client: &std::net::UdpSocket,
        backend: &std::net::UdpSocket,
    ) -> (SocketAddr, SocketAddr) {
        let (listener_address, listener_token) = {
            let session = session.borrow();
            (session.address, session.listener_token)
        };
        client
            .send_to(b"query", listener_address)
            .expect("the client must reach the listener");
        session
            .borrow_mut()
            .update_readiness(listener_token, Ready::READABLE);
        let mut buffer = [0u8; 128];
        let (length, _) = backend
            .recv_from(&mut buffer)
            .expect("the backend must receive the datagram the listener forwarded");
        let (payload, header) =
            crate::protocol::proxy_protocol::parser::parse_v2_header(&buffer[..length])
                .expect("the datagram begins with a PROXY protocol v2 header");
        assert_eq!(payload, b"query", "the payload follows the header");
        (
            header.addr.source().expect("an announced source"),
            header.addr.destination().expect("an announced destination"),
        )
    }

    /// The PROXY protocol header of a datagram names the `public_address` of
    /// the listener as the address the client contacted, the bound address
    /// while the listener has none, and a patch reaches the next flow.
    ///
    /// To SEE THIS RED: in `UdpListenerSession::ingest_client`, pass
    /// `listener.local_address` to the manager as it is.
    #[test]
    fn a_public_address_is_the_destination_announced_to_the_backend() {
        const CLUSTER: &str = "udp-public-address";
        let (mut proxy, session) = loopback_listener_session();
        let listener_address = session.borrow().address;
        route_to(
            &mut proxy,
            &session,
            Cluster {
                cluster_id: CLUSTER.to_owned(),
                udp: Some(sozu_command::proto::command::UdpClusterConfig {
                    send_proxy_protocol: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let backend = add_loopback_backend(&session, CLUSTER, "backend-1");
        let mut patch = |public_address: &str| {
            let public_address: SocketAddr = public_address.parse().unwrap();
            proxy
                .update_listener(UpdateUdpListenerConfig {
                    address: listener_address.into(),
                    public_address: Some(public_address.into()),
                    ..Default::default()
                })
                .expect("could not patch the test UDP listener");
            public_address
        };

        let client = loopback_client();
        let source = client.local_addr().unwrap();
        assert_eq!(
            announced_through(&session, &client, &backend),
            (source, listener_address),
            "without a public address the bound one is announced"
        );

        let public_address = patch("203.0.113.10:53");
        let client = loopback_client();
        let source = client.local_addr().unwrap();
        assert_eq!(
            announced_through(&session, &client, &backend),
            (source, public_address)
        );
        assert_eq!(
            session.borrow().listener.borrow().public_address(),
            public_address
        );

        // A header has one address family: the other one would cost the
        // backend the client address.
        patch("[2001:db8::a]:53");
        let client = loopback_client();
        let source = client.local_addr().unwrap();
        assert_eq!(
            announced_through(&session, &client, &backend),
            (source, listener_address)
        );
    }

    /// Send one datagram from `client` through the listener, as one readable
    /// event on the listener socket.
    fn send_through(session: &Rc<RefCell<UdpListenerSession>>, client: &std::net::UdpSocket) {
        let (listener_address, listener_token) = {
            let session = session.borrow();
            (session.address, session.listener_token)
        };
        client
            .send_to(b"query", listener_address)
            .expect("the client must reach the listener");
        session
            .borrow_mut()
            .update_readiness(listener_token, Ready::READABLE);
    }

    /// The flows each backend of `cluster` counts, in the order they were
    /// added.
    fn counted_flows(session: &Rc<RefCell<UdpListenerSession>>, cluster: &str) -> Vec<usize> {
        let session = session.borrow();
        let backends = session.backends.borrow();
        backends.backends[cluster]
            .backends
            .iter()
            .map(|backend| backend.borrow().active_flows)
            .collect()
    }

    /// A UDP cluster on `LEAST_LOADED` with the UDP settings `udp`.
    fn least_loaded_cluster(
        cluster_id: &str,
        udp: sozu_command::proto::command::UdpClusterConfig,
    ) -> Cluster {
        Cluster {
            cluster_id: cluster_id.to_owned(),
            load_balancing: LoadBalancingAlgorithms::LeastLoaded as i32,
            udp: Some(udp),
            ..Default::default()
        }
    }

    /// `LEAST_LOADED` gives each new client the backend with the fewest open
    /// flows, whatever `load_metric` says: with three backends, three clients
    /// reach the three of them. A client that sends again keeps its flow and
    /// is counted once.
    ///
    /// To SEE THIS RED: make `BackendMap::backend_from_cluster_id_with_key`
    /// select in `RequestUnit::Request`, or remove the call to
    /// `count_on_backend` in `on_open_upstream`. Every client is then given
    /// `backend-0`.
    #[test]
    fn least_loaded_spreads_the_clients_over_every_backend() {
        const CLUSTER: &str = "udp-least-loaded";
        for metric in [
            None,
            Some(LoadMetric::Connections),
            Some(LoadMetric::Requests),
            Some(LoadMetric::ConnectionTime),
        ] {
            let (mut proxy, session) = loopback_listener_session();
            let cluster = Cluster {
                load_metric: metric.map(|metric| metric as i32),
                ..least_loaded_cluster(CLUSTER, Default::default())
            };
            route_to(&mut proxy, &session, cluster);
            let backends: Vec<_> = (0..3)
                .map(|id| add_loopback_backend(&session, CLUSTER, &format!("backend-{id}")))
                .collect();
            let clients: Vec<_> = (0..3).map(|_| loopback_client()).collect();
            for _ in 0..2 {
                for client in &clients {
                    send_through(&session, client);
                }
            }
            assert_eq!(counted_flows(&session, CLUSTER), [1, 1, 1], "{metric:?}");
            for backend in &backends {
                let mut buffer = [0u8; 16];
                assert_eq!(
                    backend.recv(&mut buffer).ok(),
                    Some(b"query".len()),
                    "{metric:?}: every backend serves one client"
                );
            }
        }
    }

    /// Anyone can open a UDP flow, and nothing proves the source address of a
    /// datagram. So the flows of the UDP listeners must not close the accept gate
    /// to the clients of the HTTP, HTTPS and TCP listeners, whatever their
    /// number, and each gives its slab slot back when it ends.
    ///
    /// To SEE THIS RED: in `SessionManager::insert_flow_slot`, do not count the
    /// slot in `flow_slots`. `check_limits` then answers that there is no room.
    #[test]
    fn udp_flows_leave_the_accept_gate_open() {
        const CLUSTER: &str = "udp-accept-gate";

        let (mut proxy, session) = loopback_listener_session();
        route_to(
            &mut proxy,
            &session,
            least_loaded_cluster(CLUSTER, Default::default()),
        );
        let _backend = add_loopback_backend(&session, CLUSTER, "backend-0");
        let sessions = session.borrow().sessions.clone();
        sessions.borrow_mut().max_connections = 1;
        let gate = sessions.borrow().accept_slab_threshold();
        let (slab_len, session_slots) = {
            let sessions = sessions.borrow();
            (sessions.slab.len(), sessions.session_slots())
        };

        let clients: Vec<_> = (0..gate).map(|_| loopback_client()).collect();
        for client in &clients {
            send_through(&session, client);
        }

        assert_eq!(
            sessions.borrow().slab.len(),
            slab_len + gate,
            "precondition: each client holds a slab slot"
        );
        assert_eq!(sessions.borrow().flow_slots(), gate);
        assert_eq!(sessions.borrow().session_slots(), session_slots);
        assert!(
            sessions.borrow_mut().check_limits(),
            "a worker that serves no connection must admit one, whatever its UDP flows"
        );

        session.borrow_mut().close_all_flows(Instant::now());

        assert_eq!(sessions.borrow().flow_slots(), 0);
        assert_eq!(sessions.borrow().slab.len(), slab_len);
        assert_eq!(sessions.borrow().session_slots(), session_slots);
    }

    /// Whatever ends a flow, the backend it was given stops counting it, and its
    /// slab slot is given back. Three clients hold a flow each over two backends, then one event of the
    /// control plane or of the clock ends them all.
    #[test]
    fn every_end_of_a_flow_takes_it_off_its_backend() {
        use sozu_command::proto::command::{HardStop, SoftStop};

        const CLUSTER: &str = "udp-flow-ends";
        type Ending = fn(&mut UdpProxy, &Rc<RefCell<UdpListenerSession>>);
        let endings: [(&str, Ending); 6] = [
            ("the idle timeout", |_, session| {
                let mut session = session.borrow_mut();
                let token = session.listener_token;
                session.timeout_at(token, Instant::now() + Duration::from_secs(3600));
            }),
            ("the removal of the listener", |proxy, session| {
                let key = session.borrow().listener.borrow().key();
                assert!(proxy.remove_listener(&key));
            }),
            ("the deactivation of the listener", |proxy, session| {
                let key = session.borrow().listener.borrow().key();
                proxy.give_back_listener(&key).expect("an active listener");
            }),
            ("a soft stop", |proxy, _| {
                proxy.notify(WorkerRequest {
                    id: "soft-stop".to_owned(),
                    content: RequestType::SoftStop(SoftStop {}).into(),
                });
            }),
            ("a hard stop", |proxy, _| {
                proxy.notify(WorkerRequest {
                    id: "hard-stop".to_owned(),
                    content: RequestType::HardStop(HardStop {}).into(),
                });
            }),
            ("the close of the listener session", |_, session| {
                session.borrow_mut().close();
            }),
        ];
        for (ending, end) in endings {
            let (mut proxy, session) = loopback_listener_session();
            route_to(
                &mut proxy,
                &session,
                least_loaded_cluster(CLUSTER, Default::default()),
            );
            let _backends: Vec<_> = (0..2)
                .map(|id| add_loopback_backend(&session, CLUSTER, &format!("backend-{id}")))
                .collect();
            let clients: Vec<_> = (0..3).map(|_| loopback_client()).collect();
            for client in &clients {
                send_through(&session, client);
            }
            assert_eq!(counted_flows(&session, CLUSTER), [2, 1], "before {ending}");
            let sessions = session.borrow().sessions.clone();
            assert_eq!(sessions.borrow().flow_slots(), 3, "before {ending}");

            end(&mut proxy, &session);

            assert_eq!(counted_flows(&session, CLUSTER), [0, 0], "after {ending}");
            assert_eq!(sessions.borrow().flow_slots(), 0, "after {ending}");
            assert_eq!(
                session.borrow().manager.borrow().flow_count(),
                0,
                "precondition: {ending} closes every flow"
            );
        }
    }

    /// A flow that reaches its `responses` or its `requests` is taken off its
    /// backend too. With `requests = 1` the flow is over with the datagram
    /// that opens it, and the backend never counts it.
    #[test]
    fn a_flow_that_reaches_its_responses_or_requests_is_taken_off_its_backend() {
        use sozu_command::proto::command::UdpClusterConfig;

        const CLUSTER: &str = "udp-flow-budget";
        let route = |udp| {
            let (mut proxy, session) = loopback_listener_session();
            route_to(&mut proxy, &session, least_loaded_cluster(CLUSTER, udp));
            let backend = add_loopback_backend(&session, CLUSTER, "backend-0");
            (proxy, session, backend)
        };

        let (_proxy, session, backend) = route(UdpClusterConfig {
            responses: Some(1),
            ..Default::default()
        });
        let client = loopback_client();
        let upstream = query_through(&session, &client, &backend, b"query");
        assert_eq!(counted_flows(&session, CLUSTER), [1]);
        reply_through(&session, &backend, upstream, &client, b"reply");
        assert_eq!(counted_flows(&session, CLUSTER), [0], "responses reached");

        let (_proxy, session, backend) = route(UdpClusterConfig {
            requests: Some(2),
            ..Default::default()
        });
        let client = loopback_client();
        query_through(&session, &client, &backend, b"first");
        assert_eq!(counted_flows(&session, CLUSTER), [1]);
        query_through(&session, &client, &backend, b"second");
        assert_eq!(counted_flows(&session, CLUSTER), [0], "requests reached");

        let (_proxy, session, backend) = route(UdpClusterConfig {
            requests: Some(1),
            ..Default::default()
        });
        query_through(&session, &loopback_client(), &backend, b"only");
        assert_eq!(
            counted_flows(&session, CLUSTER),
            [0],
            "a flow of one datagram"
        );
        assert_eq!(session.borrow().manager.borrow().flow_count(), 0);
    }

    /// In a full table a new flow takes the slot and the id of another one:
    /// the backend of the displaced flow counts one flow less, and that of the
    /// new flow one more.
    #[test]
    fn a_displaced_flow_is_taken_off_its_backend() {
        const CLUSTER: &str = "udp-flow-displaced";
        let (mut proxy, session) = loopback_listener_session();
        route_to(
            &mut proxy,
            &session,
            least_loaded_cluster(CLUSTER, Default::default()),
        );
        session.borrow().manager.borrow_mut().handle_input(
            ManagerInput::Config(ConfigEvent::SetMaxFlows(2)),
            Instant::now(),
        );
        let _first = add_loopback_backend(&session, CLUSTER, "backend-0");
        for expected in [[1].as_slice(), &[2], &[2], &[2]] {
            send_through(&session, &loopback_client());
            assert_eq!(counted_flows(&session, CLUSTER), expected);
        }
        // The backend is selected before the flow that leaves is chosen, so
        // the newcomer goes to the empty one.
        let _second = add_loopback_backend(&session, CLUSTER, "backend-1");
        send_through(&session, &loopback_client());
        assert_eq!(counted_flows(&session, CLUSTER), [1, 1]);
    }

    /// A flow whose upstream socket cannot be opened is over before any
    /// backend counts it. The kernel refuses to connect a datagram socket to
    /// the broadcast address without `SO_BROADCAST`.
    #[test]
    fn a_flow_without_an_upstream_socket_is_counted_on_no_backend() {
        const CLUSTER: &str = "udp-flow-refused";
        let (mut proxy, session) = loopback_listener_session();
        route_to(
            &mut proxy,
            &session,
            least_loaded_cluster(CLUSTER, Default::default()),
        );
        let unreachable = SocketAddr::from(([255, 255, 255, 255], 9));
        assert!(
            udp_connect(unreachable).is_err(),
            "precondition: the upstream socket cannot be opened"
        );
        session.borrow().backends.borrow_mut().add_backend(
            CLUSTER,
            Backend::new("backend-0", unreachable, None, None, None),
        );
        send_through(&session, &loopback_client());
        assert_eq!(counted_flows(&session, CLUSTER), [0]);
        assert_eq!(session.borrow().manager.borrow().flow_count(), 0);
    }

    /// A removed backend keeps its open flows until they end. Added again
    /// under the same id and address, it starts at zero and is not charged for
    /// the end of the flows of the removed one, and
    /// `RemovedBackendHasNoConnections` is sent when the last of those ends.
    ///
    /// Before the flows were counted nothing held the removed backend, so the
    /// event was sent at once: an operator who waits for it to stop the server
    /// cut the clients that were still using it.
    ///
    /// To SEE THIS RED: store no backend in `flow_backends` and look it up by
    /// id in `on_close_flow`.
    #[test]
    fn a_removed_backend_is_announced_free_when_its_last_flow_ends() {
        use sozu_command::proto::command::{EventKind, response_content::ContentType};

        const CLUSTER: &str = "udp-backend-removed";
        let announced = || {
            crate::server::QUEUE.with(|queue| {
                queue
                    .borrow()
                    .iter()
                    .filter_map(|response| response.content.as_ref()?.content_type.as_ref())
                    .filter(|content| {
                        matches!(content, ContentType::Event(event)
                            if event.kind == EventKind::RemovedBackendHasNoConnections as i32
                                && event.backend_id.as_deref() == Some("backend-0"))
                    })
                    .count()
            })
        };
        let (mut proxy, session) = loopback_listener_session();
        route_to(
            &mut proxy,
            &session,
            least_loaded_cluster(CLUSTER, Default::default()),
        );
        let backend = add_loopback_backend(&session, CLUSTER, "backend-0");
        let address = backend.local_addr().unwrap();
        let old: Vec<_> = (0..2)
            .map(|_| {
                send_through(&session, &loopback_client());
                session.borrow().in_flight_flow.expect("a new flow")
            })
            .collect();
        assert_eq!(counted_flows(&session, CLUSTER), [2]);

        {
            let session = session.borrow();
            let mut backends = session.backends.borrow_mut();
            assert!(backends.remove_backend(CLUSTER, "backend-0", &address));
            backends.add_backend(
                CLUSTER,
                Backend::new("backend-0", address, None, None, None),
            );
        }
        assert_eq!(counted_flows(&session, CLUSTER), [0]);
        send_through(&session, &loopback_client());
        assert_eq!(counted_flows(&session, CLUSTER), [1]);

        let end = |flow| {
            let mut session = session.borrow_mut();
            let now = Instant::now();
            session
                .manager
                .borrow_mut()
                .abort_flow(flow, now, CloseReason::Idle);
            session.drain_outputs(now);
        };
        end(old[0]);
        assert_eq!(counted_flows(&session, CLUSTER), [1]);
        assert_eq!(
            announced(),
            0,
            "one flow is still open on the removed backend"
        );
        end(old[1]);
        assert_eq!(counted_flows(&session, CLUSTER), [1]);
        assert_eq!(announced(), 1, "the last flow has ended");
    }

    /// With the table at its cap, a new client is served in the slot of a
    /// flow that never became a conversation, through real sockets: the
    /// newcomer's datagram reaches the backend, the reply comes back to the
    /// newcomer and to nobody else, and the conversation that was there
    /// before keeps its own upstream socket.
    ///
    /// Before this, the third client's datagram was dropped (`udp.flows.shed`)
    /// for as long as the two flows lived, and one datagram from each of
    /// `max_flows` forged sources was enough to keep it that way.
    ///
    /// The core reuses the displaced flow's id for the newcomer, so the shell
    /// must have torn down everything it keyed on that id (upstream socket,
    /// reverse maps, client key) before it opens the newcomer's socket: the
    /// displaced client reading nothing afterwards is that check.
    ///
    /// To SEE THIS RED: in `UdpManager::on_client_datagram`, make the cap
    /// branch shed the newcomer again (replace the `displaceable_flow` lookup
    /// by `None`) -- the backend never receives `c1` and this test fails with
    /// "the backend must receive the datagram the listener forwarded".
    #[test]
    fn a_new_client_is_served_in_the_slot_of_a_flow_that_never_became_a_conversation() {
        let (_proxy, session) = loopback_listener_session();
        let backend = loopback_backend(&session, "udp-table-full", 2);

        let talker = loopback_client();
        let silent = loopback_client();
        let newcomer = loopback_client();

        // `talker` holds a conversation: a query, a reply, a second query.
        let talker_upstream = query_through(&session, &talker, &backend, b"a1");
        reply_through(&session, &backend, talker_upstream, &talker, b"ra");
        assert_eq!(
            query_through(&session, &talker, &backend, b"a2"),
            talker_upstream,
            "precondition: the talker's datagrams share one flow"
        );
        // `silent` sent one datagram and nothing came back.
        let silent_upstream = query_through(&session, &silent, &backend, b"b1");
        assert_ne!(silent_upstream, talker_upstream);
        assert_eq!(
            session.borrow().manager.borrow().flow_count(),
            2,
            "precondition: the table is at its cap"
        );

        let displaced_before = proxy_count(names::udp::FLOWS_EVICTED_TABLE_FULL);
        let evicted_before = proxy_count(names::udp::FLOWS_EVICTED);
        let shed_before = proxy_count(names::udp::FLOWS_SHED);

        // The third client arrives on a full table, and is served.
        let newcomer_upstream = query_through(&session, &newcomer, &backend, b"c1");
        assert_ne!(
            newcomer_upstream, talker_upstream,
            "the newcomer must not be sent through the conversation's socket"
        );
        reply_through(&session, &backend, newcomer_upstream, &newcomer, b"rc");

        {
            let session = session.borrow();
            assert_eq!(
                session.manager.borrow().flow_count(),
                2,
                "the table must stay at its cap: one flow out, one flow in"
            );
            assert_eq!(
                session.upstream_sockets.len(),
                2,
                "the displaced flow's upstream socket must be closed"
            );
            assert_eq!(
                session.flow_to_upstream.len(),
                2,
                "the displaced flow must leave nothing behind in the shell's maps"
            );
        }
        assert_eq!(
            proxy_count(names::udp::FLOWS_EVICTED_TABLE_FULL) - displaced_before,
            1,
            "one displacement must move udp.flows.evicted.table_full by one"
        );
        assert_eq!(
            proxy_count(names::udp::FLOWS_EVICTED) - evicted_before,
            1,
            "a displaced flow is an evicted flow: udp.flows.evicted moves with it"
        );
        assert_eq!(
            proxy_count(names::udp::FLOWS_SHED) - shed_before,
            0,
            "nobody was refused: udp.flows.shed must not move"
        );

        // The displaced client reads nothing: the newcomer's reply went to
        // the newcomer alone, though both flows had the same id in turn.
        silent
            .set_nonblocking(true)
            .expect("could not make the displaced client non-blocking");
        let mut buffer = [0u8; 64];
        match silent.recv_from(&mut buffer) {
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            other => panic!("the displaced client must receive nothing, got {other:?}"),
        }

        // The conversation was not touched: same flow, same upstream socket,
        // and its replies still come back.
        assert_eq!(
            query_through(&session, &talker, &backend, b"a3"),
            talker_upstream,
            "the conversation must keep its flow across the displacement"
        );
        reply_through(&session, &backend, talker_upstream, &talker, b"ra2");
    }

    /// When every flow of a full table is a conversation, the new client is
    /// still refused, as before: nobody loses an exchange in progress to a
    /// datagram whose source may be forged.
    ///
    /// To SEE THIS RED: drop the `!flow.is_conversation()` filter in
    /// `UdpManager::displaceable_flow` -- the newcomer then takes a
    /// conversation's slot and this test fails with "a conversation must not
    /// be displaced".
    #[test]
    fn a_new_client_is_refused_when_every_flow_is_a_conversation() {
        let (_proxy, session) = loopback_listener_session();
        let backend = loopback_backend(&session, "udp-table-full-kept", 2);
        let (listener_address, listener_token) = {
            let session = session.borrow();
            (session.address, session.listener_token)
        };

        let first = loopback_client();
        let second = loopback_client();
        let mut upstreams = Vec::new();
        for client in [&first, &second] {
            let upstream = query_through(&session, client, &backend, b"q1");
            reply_through(&session, &backend, upstream, client, b"r1");
            assert_eq!(query_through(&session, client, &backend, b"q2"), upstream);
            upstreams.push(upstream);
        }

        let displaced_before = proxy_count(names::udp::FLOWS_EVICTED_TABLE_FULL);
        let shed_before = proxy_count(names::udp::FLOWS_SHED);
        let dropped_before = proxy_count(names::udp::DROPPED_SHED);

        let newcomer = loopback_client();
        newcomer
            .send_to(b"c1", listener_address)
            .expect("the newcomer must reach the listener");
        session
            .borrow_mut()
            .update_readiness(listener_token, Ready::READABLE);

        assert_eq!(
            proxy_count(names::udp::FLOWS_EVICTED_TABLE_FULL) - displaced_before,
            0,
            "a conversation must not be displaced"
        );
        assert_eq!(
            proxy_count(names::udp::FLOWS_SHED) - shed_before,
            1,
            "the newcomer must be counted as shed"
        );
        assert_eq!(
            proxy_count(names::udp::DROPPED_SHED) - dropped_before,
            1,
            "the newcomer's datagram must be counted as dropped, reason shed"
        );
        // Both conversations still go through their own upstream socket, and
        // the datagram the backend reads next is theirs, not the newcomer's.
        for (client, upstream) in [&first, &second].into_iter().zip(upstreams) {
            assert_eq!(
                query_through(&session, client, &backend, b"q3"),
                upstream,
                "a conversation must keep its flow when a newcomer is refused"
            );
        }
    }

    /// A listener has one timeout for all its flows. When a worker that was held up
    /// delivers that of the first, the datagrams of the others may not be read yet.
    ///
    /// To SEE THIS RED: judge the flows by `clock::now()` in `UdpListenerSession::timeout`.
    #[test]
    fn a_flow_is_not_judged_past_what_the_worker_has_heard() {
        const APART: Duration = Duration::from_secs(10);
        let start = Instant::now();
        let clock = clock::GivenClock::new(start, std::time::SystemTime::now());
        TIMER.set(crate::timer::Builder::default().build_at(start));
        let (_proxy, session) = loopback_listener_session();
        let backend = loopback_backend(&session, "udp-held-up", 4);
        let flows = || session.borrow().manager.borrow().flow_count();

        query_through(&session, &loopback_client(), &backend, b"first");
        clock.advance(APART);
        query_through(&session, &loopback_client(), &backend, b"second");
        assert_eq!(flows(), 2);

        let deadline = session.borrow().manager.borrow().poll_timeout();
        let heard_until = deadline.expect("a flow has a deadline") + APART / 2;
        clock.advance(Duration::from_secs(3600));
        for left in [1, 0] {
            let token = session.borrow().listener_token;
            let heard_until = heard_until + APART * (1 - left as u32);
            let due = TIMER.with_borrow_mut(|timer| timer.poll_at(heard_until));
            assert_eq!(due, Some(token));
            session.borrow_mut().timeout(token);
            assert_eq!(flows(), left);
        }
    }

    /// A pass reads a bounded number of datagrams, so the one that puts the deadline of a
    /// flow off can still wait behind those of another client. The flows are judged once
    /// it is read, and after a second if the others never stop. The time that the listener
    /// was behind before a flow was due does not count.
    ///
    /// To SEE THIS RED: do not ask `Unread::read_until` in `UdpListenerSession::timeout`,
    /// or do not judge by its date, or give it an `Unread` that is always empty or never,
    /// or arm the timer of a listener with datagrams left for a date that elapsed, or do
    /// not tell its `Unread` that a pass is over.
    #[test]
    fn a_flow_is_not_judged_before_the_datagrams_of_its_listener_are_read() {
        /// Two ticks of the timer.
        const RETRY: Duration = Duration::from_millis(200);
        let start = Instant::now();
        for catches_up in [true, false] {
            let clock = clock::GivenClock::new(start, std::time::SystemTime::now());
            TIMER.set(crate::timer::Builder::default().build_at(start));
            let (_proxy, session, backend) = loopback_listener_session_with_a_backend();
            let (address, listener) = {
                let session = session.borrow();
                (session.address, session.listener_token)
            };
            let flows = || session.borrow().manager.borrow().flow_count();
            let [noisy, quiet] = std::array::from_fn(|_| loopback_client());
            let send = |client: &std::net::UdpSocket| {
                let sent = client.send_to(b"query", address);
                sent.expect("the client must reach the listener");
            };
            send(&noisy);
            send(&quiet);
            assert!(!give_event(&session, listener, Ready::READABLE));
            assert_eq!((flows(), datagrams_on(&backend)), (2, 2));

            // The worker has more to read than one pass takes for a while, and is held up.
            // The quiet one speaks behind the other.
            let fall_behind = || {
                (0..2 * DATAGRAMS_PER_PASS).for_each(|_| send(&noisy));
                assert!(give_event(&session, listener, Ready::READABLE));
                for _ in 0..3 {
                    (0..DATAGRAMS_PER_PASS).for_each(|_| send(&noisy));
                    clock.advance(Duration::from_secs(1));
                    assert!(run_again(&session));
                }
                send(&quiet);
                clock.advance(Duration::from_secs(3600));
                assert!(run_again(&session));
            };
            fall_behind();
            // What a worker does with the timeouts that are due.
            let fire = || {
                let due = || TIMER.with_borrow_mut(|timer| timer.poll_at(clock::now()));
                let mut fired = 0;
                while let Some(token) = due() {
                    session.borrow_mut().timeout(token);
                    fired += 1;
                }
                assert!(fired <= 2, "one hold-up fires {fired} timeouts");
            };
            fire();
            assert_eq!(flows(), 2, "a flow is judged unread");

            if catches_up {
                assert!(!run_again(&session));
                clock.advance(RETRY);
                fire();
                assert_eq!(flows(), 2, "its datagram is read");

                for _ in 0..3 {
                    clock.advance(Duration::from_secs(1));
                    send(&noisy);
                    assert!(!give_event(&session, listener, Ready::READABLE));
                }
                fall_behind();
                fire();
                assert_eq!(flows(), 2, "a flow is judged unread, the second time");

                // The quiet one says no more. The others leave something at each date it
                // could be judged, and nothing in between.
                assert!(!run_again(&session));
                clock.advance(Duration::from_secs(3600));
                let is_cut = (0..30).any(|_| {
                    (0..2 * DATAGRAMS_PER_PASS).for_each(|_| send(&noisy));
                    assert!(give_event(&session, listener, Ready::READABLE));
                    fire();
                    while run_again(&session) {}
                    clock.advance(RETRY);
                    flows() == 1
                });
                assert!(
                    is_cut,
                    "a silent flow stays with a listener that catches up"
                );

                send(&quiet);
                assert!(!give_event(&session, listener, Ready::READABLE));
                assert_eq!(flows(), 2);
                fall_behind();
                fire();
                clock.advance(Duration::from_secs(3600));
                fire();
                assert_eq!(flows(), 2, "a flow is judged unread, after others were");
            } else {
                let retries = (1..10).find(|_| {
                    clock.advance(RETRY);
                    fire();
                    flows() == 1
                });
                assert_eq!(retries, Some(5), "the silent flows stay for a second");
            }
        }
    }

    /// The line that says a flow closed says why. Before, a flow that had its
    /// reply, one that timed out and one closed by a stop read the same.
    ///
    /// To SEE THIS RED: write the line without the reason.
    #[test]
    fn the_log_says_why_a_flow_closed() {
        let logs = crate::capture_test_logs(|| {
            let (_proxy, session) = loopback_listener_session();
            let backend = loopback_backend(&session, "udp-close-reason", 4);
            query_through(&session, &loopback_client(), &backend, b"query");
            let token = session.borrow().listener_token;
            session
                .borrow_mut()
                .timeout_at(token, Instant::now() + Duration::from_secs(3600));
            query_through(&session, &loopback_client(), &backend, b"query");
            session.borrow_mut().close();
        });
        let reasons: Vec<&str> = logs
            .lines()
            .filter_map(|line| line.split_once("flow closed: "))
            .map(|(_, reason)| reason.trim_end())
            .collect();
        assert_eq!(reasons, ["idle", "drain"], "{logs}");
    }

    /// The line of a flow whose socket to the backend could not be opened
    /// names the client and the backend, which nothing else in the log tells
    /// together. The broadcast address is one that a UDP socket may not
    /// connect to unless it asked for it.
    ///
    /// To SEE THIS RED: fill `flow_endpoints` at the end of
    /// `on_open_upstream`. The line then gives the address of the listener as
    /// the client, and no backend.
    #[test]
    fn the_log_names_both_ends_of_a_flow_that_never_opened() {
        let client = loopback_client();
        let source = client.local_addr().expect("the client has an address");
        let logs = crate::capture_test_logs(move || {
            const CLUSTER: &str = "udp-never-opened";
            let (mut proxy, session) = loopback_listener_session();
            route_to(
                &mut proxy,
                &session,
                least_loaded_cluster(CLUSTER, Default::default()),
            );
            session.borrow().backends.borrow_mut().add_backend(
                CLUSTER,
                crate::backends::Backend::new(
                    "broadcast",
                    SocketAddr::from(([255, 255, 255, 255], 9)),
                    None,
                    None,
                    None,
                ),
            );
            send_through(&session, &client);
        });
        let line = logs
            .lines()
            .find(|line| line.contains("flow closed: "))
            .unwrap_or_else(|| panic!("the flow must close: {logs}"));
        assert!(
            line.contains(&format!("client={source}, backend=Some(255.255.255.255:9)")),
            "{line}"
        );
    }

    /// However many new flows a full table displaces, the listener says so in
    /// one line, and the next line, an interval later, carries the count of
    /// everything that happened in between.
    ///
    /// The clock is the test's own (`handle_input` and `drain_outputs` take
    /// `now`), so the interval is crossed without waiting for it. The backend
    /// address is a loopback port nothing listens on: the flows only need an
    /// upstream socket to exist.
    ///
    /// To SEE THIS RED: make `due` in `TableFullReport::record` always `true`
    /// -- this test then counts four lines and fails with "one line per
    /// interval".
    #[test]
    fn a_full_table_logs_one_line_per_interval_however_many_flows_it_displaces() {
        let logs = crate::capture_test_logs(|| {
            let (_proxy, session) = loopback_listener_session();
            let _backend = loopback_backend(&session, "udp-table-full-log", 2);
            let start = Instant::now();

            let datagram_from = |port: u16, now: Instant| {
                {
                    let session = session.borrow();
                    let mut manager = session.manager.borrow_mut();
                    let mut backends = session.backends.borrow_mut();
                    manager.handle_input(
                        ManagerInput::ClientDatagram {
                            src: SocketAddr::from(([127, 0, 0, 1], port)),
                            dst: SocketAddr::from(([127, 0, 0, 1], 5300)),
                            payload: b"query",
                            backends: &mut *backends,
                        },
                        now,
                    );
                }
                session.borrow_mut().drain_outputs(now);
            };

            let displaced_before = proxy_count(names::udp::FLOWS_EVICTED_TABLE_FULL);
            // Two sources fill the table, three more arrive in the same instant.
            for port in 41_000..41_005 {
                datagram_from(port, start);
            }
            // A sixth arrives once the interval has passed.
            datagram_from(41_005, start + TABLE_FULL_REPORT_INTERVAL);

            assert_eq!(
                proxy_count(names::udp::FLOWS_EVICTED_TABLE_FULL) - displaced_before,
                4,
                "precondition: four new flows were admitted in place of another"
            );
            assert_eq!(session.borrow().manager.borrow().flow_count(), 2);
        });

        let lines: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("flow table full"))
            .collect();
        assert_eq!(
            lines.len(),
            2,
            "one line per interval, whatever the number of displaced flows: {logs}"
        );
        assert!(
            lines[0].contains("(2 flows, max_flows 2)") && lines[0].contains("1 new flow(s) took"),
            "the first displacement must be reported at once, with the table's size: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("3 new flow(s) took") && lines[1].contains("and 0 were dropped"),
            "the next line must carry everything counted since the first: {}",
            lines[1]
        );
        for line in &lines {
            assert!(
                line.contains("WARN") && line.contains("UDP"),
                "the report must be a warning under the UDP tag: {line}"
            );
        }
    }

    /// The listener's client-return queue survives the SCM hand-off with its
    /// session, so after the listener is activated again on the same worker the
    /// return path must work: the datagrams behind the queue reach their client.
    ///
    /// `give_back_listeners` takes the socket and keeps the session, queue
    /// included; the WRITABLE interest that queue was waiting on belonged to
    /// the socket that is gone, and `UdpListener::activate` registers the fresh
    /// socket READABLE only. `Server` skips `build_session` for the retained
    /// session. `on_send_to_client` appends to a non-empty queue without
    /// arming anything, and `drain_client_queue` runs only on a WRITABLE event
    /// for the listener token, so every reply after that waits in a queue
    /// nothing drains until it is full and they are dropped as `wq_full`.
    ///
    /// The queue is filled by hand, as a listener `send_to` that returned
    /// `WouldBlock` leaves it (with the WRITABLE interest armed). The outcome
    /// is read through a real `mio::Poll` loop, driven like the server's run
    /// loop for this one listener token, and asserts only that the reply
    /// sent after the re-activation reaches the client: whether the stale
    /// queued datagram is delivered or discarded is the fix's choice.
    #[test]
    fn a_client_return_queue_kept_across_a_handoff_is_drained_after_reactivation() {
        use crate::{
            protocol::udp::Transmit,
            testing::{ServerParts, prebuild_server, provide_port},
        };

        const DEADLINE: Duration = Duration::from_secs(2);

        let ServerParts {
            event_loop: mut poll,
            registry,
            sessions,
            pool,
            backends,
            ..
        } = prebuild_server(16, 16384, false).expect("could not prebuild a test server");

        let address =
            sozu_command::proto::command::SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let config = sozu_command::config::ListenerBuilder::new_udp(address)
            .to_udp(None)
            .expect("could not build a UdpListenerConfig for the test");

        let listener_token = {
            let mut session_manager = sessions.borrow_mut();
            let entry = session_manager.slab.vacant_entry();
            let token = Token(entry.key());
            entry.insert(Rc::new(RefCell::new(crate::server::ListenSession {
                protocol: Protocol::UDPListen,
            })));
            token
        };

        let mut proxy = UdpProxy::new(registry, sessions, pool, backends, 16, 16384);
        proxy
            .add_listener(config, listener_token)
            .expect("could not add the test UDP listener");
        proxy
            .activate_listener(&address.into(), None)
            .expect("could not activate the test UDP listener");
        let session = proxy
            .build_session(listener_token)
            .expect("could not build the test UDP listener session");

        let client =
            std::net::UdpSocket::bind(("127.0.0.1", 0)).expect("could not bind the test client");
        client
            .set_nonblocking(true)
            .expect("could not make the client non-blocking");
        let client_address = client.local_addr().expect("the client has an address");

        // What a `WouldBlock` on the listener socket leaves behind.
        assert!(
            session
                .borrow_mut()
                .client_write_queue
                .push(client_address, b"queued".to_vec()),
            "precondition: the queue accepts one datagram"
        );
        session.borrow_mut().arm_client_writable();
        assert!(
            !session.borrow().client_write_queue.is_empty(),
            "precondition: a datagram waits for the listener to become writable"
        );

        // The SCM hand-off: `Worker::return_listen_sockets` deregisters the
        // sockets and drops them once sent, the session stays installed.
        let handed_over = proxy.give_back_listeners();
        assert_eq!(
            handed_over.len(),
            1,
            "precondition: the listener hands its socket over"
        );
        drop(handed_over);

        // A later `ActivateListener` binds a fresh socket; `Server` finds the
        // session still installed and does not build another.
        proxy
            .activate_listener(&address.into(), None)
            .expect("could not re-activate the test UDP listener");
        assert!(
            session.borrow().listener.borrow().socket.is_some(),
            "precondition: the re-activated listener holds a fresh socket"
        );

        session.borrow_mut().on_send_to_client(Transmit {
            dst: client_address,
            segment_size: None,
            payload: b"new".to_vec(),
        });

        // The run loop for this listener: dispatch what the poll reports to the
        // session, as `Worker::ready` does, until the client has the reply.
        let mut events = mio::Events::with_capacity(16);
        let mut buffer = [0u8; 64];
        let mut received: Vec<Vec<u8>> = Vec::new();
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline && !received.iter().any(|datagram| datagram == b"new") {
            poll.poll(&mut events, Some(Duration::from_millis(20)))
                .expect("could not poll the test event loop");
            for event in events.iter() {
                let token = Token(event.token().0);
                if token == listener_token {
                    session
                        .borrow_mut()
                        .update_readiness(token, Ready::from(event));
                }
            }
            while let Ok((length, _)) = client.recv_from(&mut buffer) {
                received.push(buffer[..length].to_vec());
            }
        }
        assert!(
            received.iter().any(|datagram| datagram == b"new"),
            "a reply sent after the listener was re-activated never reached the client: \
             it waits behind a client-return queue no event will drain (received {received:?})"
        );
    }

    /// Hold back `datagrams` in the client-return queue, as a listener
    /// `send_to` that answered `WouldBlock` leaves them.
    fn hold_back_replies(session: &Rc<RefCell<UdpListenerSession>>, datagrams: usize) {
        let client = SocketAddr::from(([127, 0, 0, 1], 41000));
        for _ in 0..datagrams {
            assert!(
                session
                    .borrow_mut()
                    .client_write_queue
                    .push(client, b"queued".to_vec()),
                "precondition: the queue accepts the datagram"
            );
        }
    }

    /// A listener that hands its socket over keeps its flows, and their
    /// backends go on answering. Each reply that arrives before the listener
    /// is activated again is counted as lost, and so are those that a writable
    /// event finds in the queue once the socket is gone.
    ///
    /// To SEE THIS RED: remove `count_egress_drops` from the branch of
    /// `on_send_to_client` without a listener socket, then the call to
    /// `discard_client_queue` in `drain_client_queue`.
    #[test]
    fn a_reply_is_counted_when_the_listener_socket_is_gone() {
        let (mut proxy, session) = loopback_listener_session();
        assert_eq!(
            proxy.give_back_listeners().len(),
            1,
            "precondition: the listener hands its socket over"
        );
        let before = proxy_count(names::udp::DROPPED_UNKNOWN_FLOW);
        let dropped = || proxy_count(names::udp::DROPPED_UNKNOWN_FLOW) - before;

        session
            .borrow_mut()
            .on_send_to_client(crate::protocol::udp::Transmit {
                dst: SocketAddr::from(([127, 0, 0, 1], 41000)),
                segment_size: None,
                payload: b"reply".to_vec(),
            });
        assert_eq!(dropped(), 1, "the reply has no socket to leave by");

        hold_back_replies(&session, 3);
        session.borrow_mut().drain_client_queue();
        assert_eq!(dropped(), 4, "the replies held back are lost with it");
        assert!(session.borrow().client_write_queue.is_empty());
    }

    /// The replies that wait for the listener to become writable are lost when
    /// the listener stops, whatever stops it, and each one is counted.
    ///
    /// To SEE THIS RED: remove the call to `discard_client_queue` in
    /// `close_all_flows`.
    #[test]
    fn the_replies_held_back_are_counted_when_the_listener_stops() {
        use sozu_command::proto::command::{HardStop, SoftStop};

        type Stop = fn(&mut UdpProxy, &Rc<RefCell<UdpListenerSession>>);
        let stops: [(&str, Stop); 5] = [
            ("removed", |proxy, session| {
                let key = session.borrow().listener.borrow().key();
                assert!(proxy.remove_listener(&key));
            }),
            ("deactivated", |proxy, session| {
                let key = session.borrow().listener.borrow().key();
                proxy.give_back_listener(&key).expect("an active listener");
            }),
            ("stopped softly", |proxy, _| {
                proxy.notify(WorkerRequest {
                    id: "soft-stop".to_owned(),
                    content: RequestType::SoftStop(SoftStop {}).into(),
                });
            }),
            ("stopped at once", |proxy, _| {
                proxy.notify(WorkerRequest {
                    id: "hard-stop".to_owned(),
                    content: RequestType::HardStop(HardStop {}).into(),
                });
            }),
            ("closed", |_, session| session.borrow_mut().close()),
        ];
        for (how, stop) in stops {
            let (mut proxy, session) = loopback_listener_session();
            hold_back_replies(&session, 3);
            let before = proxy_count(names::udp::DROPPED_UNKNOWN_FLOW);
            stop(&mut proxy, &session);
            assert_eq!(
                proxy_count(names::udp::DROPPED_UNKNOWN_FLOW) - before,
                3,
                "a listener {how}"
            );
            assert!(session.borrow().client_write_queue.is_empty());
        }
    }

    /// The datagrams that wait for the upstream socket of a flow to become
    /// writable are lost with the flow, and each one is counted. So are those
    /// that a writable event finds without a socket.
    ///
    /// To SEE THIS RED: in `on_close_flow`, drop the queue without counting
    /// it, then do the same in `drain_upstream_queue`.
    #[test]
    fn the_datagrams_held_back_are_counted_when_the_flow_closes() {
        let (_proxy, session) = loopback_listener_session();
        let backend = loopback_backend(&session, "udp-held-back", 4);
        let backend_address = backend.local_addr().unwrap();
        let hold_back = |token| {
            let mut queue = WriteQueue::new(UPSTREAM_WRITE_QUEUE_CAP);
            for _ in 0..2 {
                assert!(queue.push(backend_address, b"queued".to_vec()));
            }
            session
                .borrow_mut()
                .upstream_write_queues
                .insert(token, queue);
        };
        let before = proxy_count(names::udp::DROPPED_UNKNOWN_FLOW);
        let dropped = || proxy_count(names::udp::DROPPED_UNKNOWN_FLOW) - before;

        query_through(&session, &loopback_client(), &backend, b"query");
        let (flow, token) = session
            .borrow()
            .flow_to_upstream
            .iter()
            .map(|(flow, token)| (*flow, *token))
            .next()
            .expect("one flow is open");
        hold_back(token);
        let now = Instant::now();
        session
            .borrow()
            .manager
            .borrow_mut()
            .abort_flow(flow, now, CloseReason::Idle);
        session.borrow_mut().drain_outputs(now);
        assert_eq!(dropped(), 2, "the flow took two datagrams with it");

        // The token of the closed flow has no socket any more.
        hold_back(token);
        session.borrow_mut().drain_upstream_queue(token);
        assert_eq!(dropped(), 4, "there is no socket left to send them on");
        assert!(session.borrow().upstream_write_queues.is_empty());
    }

    /// The datagrams a hand-off discards from the client-return queue are
    /// counted, one per datagram, as `udp.datagrams.dropped.unknown_flow` (the
    /// egress counter for a socket that is gone) and in the total,
    /// `udp.datagrams.dropped`, and the queue is empty afterwards.
    #[test]
    fn a_handoff_counts_the_client_return_datagrams_it_discards() {
        let (mut proxy, session) = loopback_listener_session();
        let client = SocketAddr::from(([127, 0, 0, 1], 41000));
        for _ in 0..3 {
            assert!(
                session
                    .borrow_mut()
                    .client_write_queue
                    .push(client, b"queued".to_vec()),
                "precondition: the queue accepts the datagram"
            );
        }

        let reason_before = proxy_count(names::udp::DROPPED_UNKNOWN_FLOW);
        let total_before = proxy_count(names::udp::DATAGRAMS_DROPPED);
        let handed_over = proxy.give_back_listeners();

        assert_eq!(
            handed_over.len(),
            1,
            "precondition: the listener hands its socket over"
        );
        assert!(
            session.borrow().client_write_queue.is_empty(),
            "the hand-off must discard the queue that waited on the departing socket"
        );
        assert_eq!(
            proxy_count(names::udp::DROPPED_UNKNOWN_FLOW) - reason_before,
            3,
            "each discarded datagram must be counted once"
        );
        assert_eq!(
            proxy_count(names::udp::DATAGRAMS_DROPPED) - total_before,
            3,
            "each discarded datagram must be counted once in the total"
        );
    }

    /// `udp.datagrams.dropped` is the sum of its seven reasons: a datagram lost
    /// on its way out moves it as much as one that the core refuses.
    ///
    /// To SEE THIS RED: stop counting `DATAGRAMS_DROPPED` in
    /// `count_egress_drops`.
    #[test]
    fn the_total_of_dropped_datagrams_is_the_sum_of_its_reasons() {
        const REASONS: [&str; 7] = [
            names::udp::DROPPED_INVALID,
            names::udp::DROPPED_TRUNCATED,
            names::udp::DROPPED_NO_BACKEND,
            names::udp::DROPPED_SHED,
            names::udp::DROPPED_UNKNOWN_FLOW,
            names::udp::DROPPED_WQ_FULL,
            names::udp::DROPPED_SEND_ERROR,
        ];
        let counts = || REASONS.map(proxy_count);
        let total = || proxy_count(names::udp::DATAGRAMS_DROPPED);
        let started = (counts(), total());
        // Run `lose`, which loses `datagrams` for `reason` and no other one.
        let check = |reason: &str, datagrams: i64, lose: &mut dyn FnMut()| {
            let before = (counts(), total());
            lose();
            for ((name, before), now) in REASONS.iter().zip(before.0).zip(counts()) {
                let expected = if *name == reason { datagrams } else { 0 };
                assert_eq!(now - before, expected, "{name} when {reason} is met");
            }
            assert_eq!(total() - before.1, datagrams, "the total for {reason}");
        };

        for (reason, name) in [
            (DropReason::Invalid, names::udp::DROPPED_INVALID),
            (DropReason::Truncated, names::udp::DROPPED_TRUNCATED),
            (DropReason::NoBackend, names::udp::DROPPED_NO_BACKEND),
            (DropReason::Shed, names::udp::DROPPED_SHED),
            (DropReason::UnknownFlow, names::udp::DROPPED_UNKNOWN_FLOW),
        ] {
            check(name, 1, &mut || <UdpListenerSession>::record_drop(reason));
        }

        let reply = || crate::protocol::udp::Transmit {
            dst: SocketAddr::from(([127, 0, 0, 1], 41000)),
            segment_size: None,
            payload: b"reply".to_vec(),
        };
        let (mut proxy, session) = loopback_listener_session();
        hold_back_replies(&session, CLIENT_WRITE_QUEUE_CAP);
        check(names::udp::DROPPED_WQ_FULL, 1, &mut || {
            session.borrow_mut().on_send_to_client(reply())
        });
        check(names::udp::DROPPED_SEND_ERROR, 2, &mut || {
            let mut queue = WriteQueue::new(2);
            for _ in 0..2 {
                assert!(queue.push(reply().dst, reply().payload));
            }
            assert!(queue.drain(|_, _| SendOutcome::Dropped));
        });
        check(
            names::udp::DROPPED_UNKNOWN_FLOW,
            CLIENT_WRITE_QUEUE_CAP as i64,
            &mut || {
                assert_eq!(proxy.give_back_listeners().len(), 1);
            },
        );
        check(names::udp::DROPPED_UNKNOWN_FLOW, 1, &mut || {
            session.borrow_mut().on_send_to_client(reply())
        });

        let lost: i64 = counts()
            .iter()
            .zip(started.0)
            .map(|(now, before)| now - before)
            .sum();
        assert_eq!(total() - started.1, lost);
    }
}

#[cfg(test)]
mod listener_sibling_tests {
    use sozu_command::{config::ListenerBuilder, proto::command::SocketAddress};

    use super::*;
    use crate::over_mio::UdpProxy;
    use crate::testing::{ServerParts, prebuild_server, provide_port};

    fn add(proxy: &mut UdpProxy, address: SocketAddress, interface: Option<&str>, token: usize) {
        let config = ListenerBuilder::new_udp(address)
            .with_interface(interface)
            .to_udp(None)
            .expect("could not build the listener config");
        proxy
            .add_listener(config, Token(token))
            .expect("could not add the listener");
    }

    /// A UDP listener added on an address that already routes to a cluster
    /// takes that route over from the listener already there, in its own
    /// state and in its flow manager, so it forwards from its first datagram
    /// (sozu-proxy/sozu#719).
    #[test]
    fn a_listener_added_next_to_a_sibling_takes_over_its_cluster() {
        let ServerParts {
            registry,
            sessions,
            pool,
            backends,
            ..
        } = prebuild_server(16, 16384, false).expect("could not prebuild a test server");
        let mut proxy = UdpProxy::new(registry, sessions, pool, backends, 16, 16384);
        let address = SocketAddress::new_v4(0, 0, 0, 0, provide_port());
        add(&mut proxy, address, None, 0);
        proxy
            .add_udp_front(RequestUdpFrontend {
                cluster_id: "cluster-a".to_owned(),
                address,
                ..Default::default()
            })
            .expect("add the frontend");
        add(&mut proxy, address, Some("lo"), 1);

        assert_eq!(
            proxy.listeners[&Token(1)].borrow().cluster_id.as_deref(),
            Some("cluster-a"),
            "the listener added after the frontend must route to its cluster"
        );
        assert_eq!(
            proxy
                .cluster_for_listener
                .get(&Token(1))
                .map(|c| c.as_ref()),
            Some("cluster-a"),
            "the flow manager side must know the cluster too"
        );
    }
}

#[cfg(test)]
mod activation_abandon_tests {
    use std::net::UdpSocket as StdUdpSocket;

    use sozu_command::{config::ListenerBuilder, proto::command::SocketAddress};

    use super::*;
    use crate::{
        InheritedSocketFate,
        over_mio::UdpProxy,
        socket::udp_bind,
        testing::{ServerParts, prebuild_server, provide_port},
    };

    const QUEUED: &[u8] = b"queued before the failed activation";

    fn proxy_with_a_listener() -> (UdpProxy, SocketAddress, ListenerKey) {
        let ServerParts {
            registry,
            sessions,
            pool,
            backends,
            ..
        } = prebuild_server(16, 16384, false).expect("could not prebuild a test server");
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let mut proxy = UdpProxy::new(registry, sessions, pool, backends, 16, 16384);
        proxy
            .add_listener(
                ListenerBuilder::new_udp(address)
                    .to_udp(None)
                    .expect("could not build the listener config"),
                Token(0),
            )
            .expect("could not add the listener");
        (proxy, address, address.into())
    }

    /// `Worker::notify_activate_listener` abandons an activation whose session
    /// it cannot build. The socket the listener bound for that activation is
    /// closed: the address is released, so the worker takes no share of the
    /// datagrams sent to it and a retried activation binds again.
    ///
    /// A socket that sets no `SO_REUSEPORT` can bind an address only once every
    /// socket bound there is closed, which makes the plain bind below the
    /// observation of the close.
    ///
    /// To SEE THIS RED: in `UdpProxy::abandon_activation`, park the socket
    /// whatever `socket_inherited` says: the `parked_socket` assertion fails,
    /// and without it the bind below fails with "address in use".
    #[test]
    fn abandoning_an_activation_closes_the_socket_the_listener_bound() {
        let (mut proxy, address, key) = proxy_with_a_listener();
        proxy
            .activate_listener(&key, None)
            .expect("could not activate the listener");
        assert_eq!(
            proxy.inherited_socket_fate(&key),
            InheritedSocketFate::Refused
        );

        proxy
            .abandon_activation(&key)
            .expect("an active listener can be taken back");

        assert_eq!(
            proxy.inherited_socket_fate(&key),
            InheritedSocketFate::Adopted,
            "an abandoned activation leaves the listener inactive"
        );
        assert!(
            proxy.listeners[&Token(0)].borrow().parked_socket.is_none(),
            "a socket the listener bound itself is not worth parking"
        );
        StdUdpSocket::bind(SocketAddr::from(address))
            .expect("the abandoned activation must have closed the socket it bound");

        proxy
            .activate_listener(&key, None)
            .expect("a retried activation binds the address again");
        assert_eq!(
            proxy.inherited_socket_fate(&key),
            InheritedSocketFate::Refused
        );
    }

    /// A soft stop keeps the listener, and must still close a socket that a failed
    /// activation left parked on it: it is bound, so the kernel would go on queueing
    /// datagrams that this worker never reads.
    ///
    /// To SEE THIS RED: in the `SoftStop` arm of `UdpProxy::notify`, delete
    /// `listener.parked_socket = None;`. The address is then still in use.
    #[test]
    fn a_soft_stop_closes_a_parked_socket() {
        use sozu_command::proto::command::SoftStop;

        let (mut proxy, address, key) = proxy_with_a_listener();
        let inherited =
            udp_bind(address.into(), None).expect("could not bind the inherited socket");
        proxy
            .activate_listener(&key, Some(inherited))
            .expect("could not activate the listener on the inherited socket");
        proxy
            .abandon_activation(&key)
            .expect("an active listener can be taken back");
        assert!(
            StdUdpSocket::bind(SocketAddr::from(address)).is_err(),
            "the parked socket must hold the address before the stop"
        );

        proxy.notify(WorkerRequest {
            id: "test-soft-stop".to_owned(),
            content: RequestType::SoftStop(SoftStop {}).into(),
        });

        assert!(
            proxy.listeners.contains_key(&Token(0)),
            "a soft stop must keep the listener"
        );
        StdUdpSocket::bind(SocketAddr::from(address))
            .expect("a soft stop must close the parked socket");
    }

    /// An inherited socket has already left the SCM table, so an abandoned
    /// activation keeps it, with the datagrams queued on it, for the retry
    /// (sozu#1342): closing it would lose both.
    ///
    /// To SEE THIS RED: in `UdpProxy::abandon_activation`, drop the socket
    /// whatever `socket_inherited` says: `parked_socket` is then `None`, and the
    /// retry binds a fresh socket that holds no datagram.
    #[test]
    fn abandoning_an_activation_keeps_the_inherited_socket_and_what_it_queued() {
        let (mut proxy, address, key) = proxy_with_a_listener();
        let inherited =
            udp_bind(address.into(), None).expect("could not bind the inherited socket");
        let sender = StdUdpSocket::bind("127.0.0.1:0").expect("could not bind the test sender");
        sender
            .send_to(QUEUED, SocketAddr::from(address))
            .expect("could not queue a datagram on the inherited socket");
        proxy
            .activate_listener(&key, Some(inherited))
            .expect("could not activate the listener on the inherited socket");

        proxy
            .abandon_activation(&key)
            .expect("an active listener can be taken back");

        assert_eq!(
            proxy.inherited_socket_fate(&key),
            InheritedSocketFate::Adopted,
            "an abandoned activation leaves the listener inactive"
        );
        assert!(
            proxy.listeners[&Token(0)].borrow().parked_socket.is_some(),
            "the inherited socket must stay parked on the listener"
        );

        proxy
            .activate_listener(&key, None)
            .expect("a retried activation takes the parked socket back");
        let listener = proxy.listeners[&Token(0)].borrow();
        let socket = listener
            .socket
            .as_ref()
            .expect("the retried activation holds a socket");
        let mut buffer = [0u8; 64];
        let (length, _) = socket
            .recv_from(&mut buffer)
            .expect("the datagram queued before the failed activation must still be there");
        assert_eq!(&buffer[..length], QUEUED);
    }
}

/// The UDP proxy on sockets without a kernel, which refuse a datagram when the test says
/// so. A real socket takes every datagram that these tests could send.
#[cfg(test)]
mod network_tests {
    use std::fmt;

    use sozu_command::config::ListenerBuilder;

    use super::*;
    use crate::{
        testing::{ServerParts, prebuild_server},
        transport::{MemoryTransport, Network},
    };

    const LISTENER: SocketAddr = loopback(53);
    const BACKEND: SocketAddr = loopback(5353);
    const CLIENT: SocketAddr = loopback(41_000);
    const BOTH: Interest = Interest::READABLE.add(Interest::WRITABLE);

    const fn loopback(port: u16) -> SocketAddr {
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port)
    }

    /// A datagram, with who sent it or who it goes to.
    type Datagram = (Vec<u8>, SocketAddr);

    #[derive(Default)]
    struct Wire {
        /// Who the socket is connected to, `None` for the one of a listener.
        backend: Option<SocketAddr>,
        watched: Option<(Token, Interest)>,
        received: VecDeque<Datagram>,
        sent: Vec<Datagram>,
        /// How many datagrams the socket still takes.
        room: usize,
        closed: bool,
    }

    /// Every socket ever opened, the first one being the listener's.
    #[derive(Clone, Default)]
    struct Wires(Rc<RefCell<Vec<Wire>>>);

    struct Socket(Wires, usize);

    impl fmt::Debug for Socket {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_tuple("Socket").field(&self.1).finish()
        }
    }

    impl Drop for Socket {
        fn drop(&mut self) {
            self.with(|wire| wire.closed = true);
        }
    }

    impl Socket {
        fn with<T>(&self, on: impl FnOnce(&mut Wire) -> T) -> T {
            self.0.with(self.1, on)
        }

        fn send(&self, payload: &[u8], address: SocketAddr) -> io::Result<usize> {
            self.with(|wire| {
                wire.room = wire.room.checked_sub(1).ok_or(ErrorKind::WouldBlock)?;
                wire.sent.push((payload.to_vec(), address));
                Ok(payload.len())
            })
        }

        fn receive(&self, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            let next = self.with(|wire| wire.received.pop_front());
            let (payload, from) = next.ok_or(ErrorKind::WouldBlock)?;
            let length = payload.len().min(buffer.len());
            buffer[..length].copy_from_slice(&payload[..length]);
            Ok((length, from))
        }
    }

    impl Wires {
        fn with<T>(&self, socket: usize, on: impl FnOnce(&mut Wire) -> T) -> T {
            on(&mut self.0.borrow_mut()[socket])
        }

        fn open(&self, backend: Option<SocketAddr>) -> Socket {
            let mut wires = self.0.borrow_mut();
            wires.push(Wire {
                backend,
                room: usize::MAX,
                ..Wire::default()
            });
            Socket(self.clone(), wires.len() - 1)
        }

        fn receives(&self, socket: usize, payload: &[u8], from: SocketAddr) {
            self.with(socket, |wire| {
                wire.received.push_back((payload.to_vec(), from))
            });
        }

        /// The payloads that left by `socket`, all of them for `address`.
        fn sent(&self, socket: usize, address: SocketAddr) -> Vec<String> {
            self.with(socket, |wire| {
                let text = |(payload, to): &Datagram| {
                    assert_eq!(*to, address);
                    String::from_utf8_lossy(payload).into_owned()
                };
                wire.sent.iter().map(text).collect()
            })
        }

        fn watched(&self, socket: usize) -> Option<(Token, Interest)> {
            self.with(socket, |wire| wire.watched)
        }
    }

    impl Network for Wires {
        type Stream = MemoryTransport;
        type Listener = std::convert::Infallible;

        fn dial(&self, _: SocketAddr, _: Option<&str>) -> io::Result<MemoryTransport> {
            Err(ErrorKind::Unsupported.into())
        }

        fn register(&self, _: &mut MemoryTransport, _: Token, _: Interest) -> io::Result<()> {
            Err(ErrorKind::Unsupported.into())
        }

        fn deregister(&self, _: &mut MemoryTransport) -> io::Result<()> {
            Err(ErrorKind::Unsupported.into())
        }
    }

    impl UdpProbeNetwork for Wires {
        type Datagram = Socket;

        fn connect_datagram(&self, address: SocketAddr) -> io::Result<Socket> {
            Ok(self.open(Some(address)))
        }

        fn register_datagram(&self, socket: &mut Socket, token: Token) -> io::Result<()> {
            let before = socket.with(|wire| wire.watched.replace((token, Interest::READABLE)));
            assert_eq!(before, None, "a socket is registered once");
            Ok(())
        }

        fn deregister_datagram(&self, socket: &mut Socket) -> io::Result<()> {
            let before = socket.with(|wire| wire.watched.take());
            before.map(drop).ok_or(ErrorKind::NotFound.into())
        }

        fn send(&self, socket: &Socket, payload: &[u8]) -> io::Result<usize> {
            let backend = socket.with(|wire| wire.backend);
            socket.send(payload, backend.expect("the socket of a flow is connected"))
        }

        fn recv(&self, socket: &Socket, buffer: &mut [u8]) -> io::Result<usize> {
            socket.receive(buffer).map(|(length, _)| length)
        }
    }

    impl UdpNetwork for Wires {
        fn bind_datagram(
            &self,
            address: SocketAddr,
            _: Option<&str>,
        ) -> Result<Socket, ServerBindError> {
            assert_eq!(address, LISTENER);
            Ok(self.open(None))
        }

        fn datagram_address(&self, _: &Socket) -> io::Result<SocketAddr> {
            Ok(LISTENER)
        }

        fn reregister_datagram(
            &self,
            socket: &mut Socket,
            token: Token,
            interest: Interest,
        ) -> io::Result<()> {
            let before = socket.with(|wire| wire.watched.replace((token, interest)));
            let before = before.map(|(token, _)| token);
            assert_eq!(
                before,
                Some(token),
                "under the token it was registered with"
            );
            Ok(())
        }

        fn send_to(
            &self,
            socket: &Socket,
            payload: &[u8],
            address: SocketAddr,
        ) -> io::Result<usize> {
            assert_eq!(socket.with(|wire| wire.backend), None);
            socket.send(payload, address)
        }

        fn recv_from(&self, socket: &Socket, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            socket.receive(buffer)
        }

        fn try_clone(&self) -> io::Result<Self> {
            Ok(self.to_owned())
        }
    }

    /// A proxy whose listener has one flow, from [`CLIENT`] to [`BACKEND`]: the sockets,
    /// the token of the listener and the session.
    #[allow(clippy::type_complexity)]
    fn one_flow() -> (
        Wires,
        UdpProxy<Wires>,
        Token,
        Rc<RefCell<UdpListenerSession<Wires>>>,
    ) {
        let ServerParts {
            sessions,
            pool,
            backends,
            ..
        } = prebuild_server(16, 16384, false).expect("could not prebuild a test server");
        backends
            .borrow_mut()
            .add_backend("dns", Backend::new("dns-1", BACKEND, None, None, None));

        let wires = Wires::default();
        let mut proxy = UdpProxy::new(
            wires.to_owned(),
            sessions.clone(),
            pool,
            backends,
            16,
            16384,
        );
        let config = ListenerBuilder::new_udp(LISTENER.into()).to_udp(None);
        let config = config.expect("could not build a UdpListenerConfig");
        let mut sessions = sessions.borrow_mut();
        let entry = sessions.slab.vacant_entry();
        let token = Token(entry.key());
        proxy.add_listener(config, token).expect("a new listener");
        proxy
            .activate_listener(&LISTENER.into(), None)
            .expect("the network binds the address");
        let session = proxy.build_session(token).expect("the listener is known");
        entry.insert(session.to_owned());
        drop(sessions);
        proxy.apply_cluster(&Cluster {
            cluster_id: "dns".to_owned(),
            ..Default::default()
        });
        proxy
            .add_udp_front(RequestUdpFrontend {
                cluster_id: "dns".to_owned(),
                address: LISTENER.into(),
                ..Default::default()
            })
            .expect("the listener takes the frontend");

        wires.receives(0, b"first", CLIENT);
        session
            .borrow_mut()
            .update_readiness(token, Ready::READABLE);
        assert_eq!(wires.sent(1, BACKEND), ["first"]);
        assert_eq!(wires.watched(0), Some((token, Interest::READABLE)));
        (wires, proxy, token, session)
    }

    /// Have the session serve one event of `socket`, under the token that watches it.
    fn event(
        wires: &Wires,
        session: &Rc<RefCell<UdpListenerSession<Wires>>>,
        socket: usize,
        ready: Ready,
    ) {
        let (token, _) = wires.watched(socket).expect("the socket is registered");
        session.borrow_mut().update_readiness(token, ready);
    }

    /// What a backend answers while the socket of the listener is full waits, is sent in
    /// its order once there is room, and only then is the socket no longer watched for
    /// writes, which would wake the worker for nothing.
    ///
    /// To SEE THIS RED: in `UdpListenerSession::on_send_to_client`, drop the call to
    /// `arm_client_writable` or the branch that keeps the order, or in
    /// `drain_client_queue` drop the call to `disarm_client_writable`.
    #[test]
    fn answers_wait_for_room_on_the_socket_of_the_listener() {
        let (wires, _proxy, token, session) = one_flow();
        wires.with(0, |wire| wire.room = 0);
        wires.receives(1, b"one", BACKEND);
        event(&wires, &session, 1, Ready::READABLE);
        assert_eq!(wires.sent(0, CLIENT), [""; 0]);
        assert_eq!(wires.watched(0), Some((token, BOTH)));

        wires.with(0, |wire| wire.room = 2);
        wires.receives(1, b"two", BACKEND);
        wires.receives(1, b"three", BACKEND);
        event(&wires, &session, 1, Ready::READABLE);
        assert_eq!(wires.sent(0, CLIENT), [""; 0], "behind the one that waits");

        event(&wires, &session, 0, Ready::WRITABLE);
        assert_eq!(wires.sent(0, CLIENT), ["one", "two"]);
        assert_eq!(wires.watched(0), Some((token, BOTH)), "one is left");

        wires.with(0, |wire| wire.room = 9);
        event(&wires, &session, 0, Ready::WRITABLE);
        assert_eq!(wires.sent(0, CLIENT), ["one", "two", "three"]);
        assert_eq!(wires.watched(0), Some((token, Interest::READABLE)));
    }

    /// The same the other way, on the socket of the flow.
    ///
    /// To SEE THIS RED: in `UdpListenerSession::on_send_to_backend`, drop the call to
    /// `arm_upstream_writable` or the branch that keeps the order, or in
    /// `drain_upstream_queue` drop the call to `disarm_upstream_writable`.
    #[test]
    fn questions_wait_for_room_on_the_socket_of_their_flow() {
        let (wires, _proxy, _, session) = one_flow();
        let (upstream, _) = wires.watched(1).expect("the flow is open");
        wires.with(1, |wire| wire.room = 0);
        wires.receives(0, b"one", CLIENT);
        event(&wires, &session, 0, Ready::READABLE);
        assert_eq!(wires.watched(1), Some((upstream, BOTH)));

        wires.with(1, |wire| wire.room = 1);
        wires.receives(0, b"two", CLIENT);
        event(&wires, &session, 0, Ready::READABLE);
        assert_eq!(
            wires.sent(1, BACKEND),
            ["first"],
            "behind the one that waits"
        );

        event(&wires, &session, 1, Ready::WRITABLE);
        assert_eq!(wires.sent(1, BACKEND), ["first", "one"]);
        assert_eq!(wires.watched(1), Some((upstream, BOTH)), "one is left");

        wires.with(1, |wire| wire.room = 9);
        event(&wires, &session, 1, Ready::WRITABLE);
        assert_eq!(wires.sent(1, BACKEND), ["first", "one", "two"]);
        assert_eq!(wires.watched(1), Some((upstream, Interest::READABLE)));
        assert_eq!(wires.0.borrow().len(), 2, "one socket for the whole flow");
    }

    /// Nothing stays open nor watched behind a listener that is taken away.
    ///
    /// To SEE THIS RED: in `UdpListenerSession::on_close_flow`, drop the call to
    /// `deregister_datagram`.
    #[test]
    fn a_listener_that_stops_leaves_no_socket() {
        let (wires, mut proxy, _, session) = one_flow();
        let (_, mut socket) = proxy
            .give_back_listener(&LISTENER.into())
            .expect("the listener is active");
        assert!(wires.with(1, |wire| wire.closed && wire.watched.is_none()));
        assert!(!wires.with(0, |wire| wire.closed), "it was handed over");
        assert_eq!(
            proxy.network.deregister_datagram(&mut socket).ok(),
            Some(())
        );
        drop(socket);
        assert!(wires.with(0, |wire| wire.closed && wire.watched.is_none()));
        assert_eq!(session.borrow().upstream_sockets.len(), 0);
    }

    /// The same when it is removed. Another worker may have its socket too, and closing it
    /// here would leave it watched.
    ///
    /// To SEE THIS RED: in `UdpProxy::remove_listener`, drop the call to
    /// `deregister_datagram`.
    #[test]
    fn a_listener_that_is_removed_leaves_no_socket() {
        let (wires, mut proxy, _, session) = one_flow();
        assert!(proxy.remove_listener(&LISTENER.into()));
        for socket in 0..2 {
            assert!(wires.with(socket, |wire| wire.closed && wire.watched.is_none()));
        }
        assert_eq!(session.borrow().upstream_sockets.len(), 0);
    }
}
