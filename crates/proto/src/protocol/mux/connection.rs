//! Protocol-agnostic frontend/backend connection wrapper.
//!
//! [`Connection`] is the H1/H2 dispatch enum used everywhere in the mux
//! layer. Most of the methods are trivial pass-through forwarders to the
//! underlying [`H1Shell`] or [`H2Shell`], or to the state machine it holds
//! ([`super::ConnectionH1`], [`h2::ConnectionH2`]) — the local `forward!` macro
//! removes the boilerplate.
//!
//! The two `Endpoint` adaptors (`EndpointServer`, `EndpointClient`) are
//! also defined here: they let a connection call back into either the
//! frontend connection or the backend [`Router`] map without knowing which
//! direction it faces.
//!
//! Edge-trigger discipline lives in `mux/h2.rs` (`writable`) — the canonical
//! home for the `signal_pending_write` / `arm_writable` invariant. This
//! module's abstractions delegate to that discipline through the
//! protocol-specific writers.

use std::{
    fmt::Debug,
    net::SocketAddr,
    time::{Duration, Instant},
};

use rusty_ulid::Ulid;
use sozu_command::{logging::ansi_palette, ready::Ready, state::ClusterId};

use super::{
    BackendChange, BackendId, BackendStatus, Context, Endpoint, GlobalStreamId, MuxResult,
    Position, Router, SessionLink, Tie,
    h1::{H1Shell, UnsolicitedInput},
    h2::{self, H2Shell, H2StreamId},
    h2_flood_detector, memoized_rtt,
    stream::Stream,
};
use crate::metrics::names;
use crate::{L7ListenerHandler, ListenerHandler, Readiness, Token, clock, transport};

/// Module-level prefix used on every log line emitted from this module.
/// Produces a bold bright-white `MUX-CONN` label (uniform across every
/// protocol) when the logger is in colored mode. Session-specific context
/// cannot be derived here because most log sites are inside `Endpoint` adapter
/// methods that only see the backend/frontend maps, not the wrapping
/// [`Connection`].
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}MUX-CONN{reset}\t >>>", open = open, reset = reset)
    }};
}

/// A backend connection moves from a session to the pool of its worker and back at each
/// request ([`super::idle_backends`]). That of HTTP/2 is six times larger, so it stays
/// where it was made, and every session of HTTP/1.1 is smaller for it. That of HTTP/1.1
/// is inline: the first connection of a session to a backend allocates nothing
/// ([`super::router::BackendConnections`]).
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Connection<Front: transport::Transport> {
    H1(H1Shell<Front>),
    H2(Box<H2Shell<Front>>),
}

// Dispatches a method call or field access to the inner H1/H2 connection.
// Used by trivial pass-through methods on Connection<Front> to avoid
// repeating the two-arm match.
macro_rules! forward {
    ($self:expr, $method:ident ( $($args:tt)* )) => {
        match $self {
            Connection::H1(c) => c.$method($($args)*),
            Connection::H2(c) => c.$method($($args)*),
        }
    };
    // A field is one level further in: both arms hold a shell, whose state
    // machine is `H1Shell::core` or `H2Shell::core`. Every METHOD forwarded
    // above is one the shell answers itself.
    (&$self:expr, $field:ident) => {
        match $self {
            Connection::H1(c) => &c.core.$field,
            Connection::H2(c) => &c.core.$field,
        }
    };
    (&mut $self:expr, $field:ident) => {
        match $self {
            Connection::H1(c) => &mut c.core.$field,
            Connection::H2(c) => &mut c.core.$field,
        }
    };
}

/// Take back from the gauges what the open of a connection to `backend` added to them
/// (`Mux::attach_dialed`, `crates/proto/src/protocol/mux/mod.rs`), under the same labels.
pub(super) fn uncount_backend_connection(cluster_id: &ClusterId, backend: &BackendId) {
    gauge_add!(names::backend::CONNECTIONS, -1);
    gauge_add!(names::backend::POOL_SIZE, -1);
    gauge_add!(
        names::backend::CONNECTIONS_PER_BACKEND,
        -1,
        Some(cluster_id),
        Some(&backend.backend_id),
        backend.metric_incarnation()
    );
}

impl<Front: transport::Transport> Connection<Front> {
    pub fn new_h1_server(
        session_ulid: Ulid,
        front_stream: Front,
        timeout_duration: Duration,
    ) -> Connection<Front> {
        Connection::H1(H1Shell::new(
            session_ulid,
            front_stream,
            Position::Server,
            timeout_duration,
            Ready::READABLE | Ready::HUP | Ready::ERROR,
            clock::now(),
        ))
    }
    pub fn new_h1_client(
        session_ulid: Ulid,
        front_stream: Front,
        cluster_id: ClusterId,
        backend: BackendId,
        timeout_duration: Duration,
    ) -> Connection<Front> {
        let now = clock::now();
        Connection::H1(H1Shell::new(
            session_ulid,
            front_stream,
            Position::Client(cluster_id, backend, BackendStatus::Connecting(now)),
            timeout_duration,
            Ready::WRITABLE | Ready::READABLE | Ready::HUP | Ready::ERROR,
            now,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_h2_server(
        session_ulid: Ulid,
        front_stream: Front,
        buffers: &mut dyn super::buffer_source::BufferSource,
        timeout_duration: Duration,
        flood_config: h2_flood_detector::H2FloodConfig,
        connection_config: h2::H2ConnectionConfig,
        stream_idle_timeout: std::time::Duration,
        graceful_shutdown_deadline: Option<std::time::Duration>,
    ) -> Option<Connection<Front>> {
        let shell = H2Shell::new(
            session_ulid,
            front_stream,
            Position::Server,
            buffers,
            flood_config,
            connection_config,
            stream_idle_timeout,
            graceful_shutdown_deadline,
            timeout_duration,
            Some((H2StreamId::Zero, h2::CLIENT_PREFACE_SIZE)),
            Ready::READABLE | Ready::HUP | Ready::ERROR,
            clock::now(),
        )?;
        Some(Connection::H2(Box::new(shell)))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_h2_client(
        session_ulid: Ulid,
        front_stream: Front,
        cluster_id: ClusterId,
        backend: BackendId,
        buffers: &mut dyn super::buffer_source::BufferSource,
        timeout_duration: Duration,
        flood_config: h2_flood_detector::H2FloodConfig,
        connection_config: h2::H2ConnectionConfig,
        stream_idle_timeout: std::time::Duration,
        graceful_shutdown_deadline: Option<std::time::Duration>,
    ) -> Option<Connection<Front>> {
        // Test-only injection point: when armed for this backend with
        // [`__test_force_h2_client_failure`], pretend the pool was exhausted
        // and return `None`. This mirrors the buffer-pool-exhaustion branch
        // inside [`ConnectionH2::new`] deterministically so E2E tests can
        // exercise `Mux::attach_dialed`'s rollback path (FIX-18) without having
        // to starve the pool in-process.
        #[cfg(any(test, feature = "e2e-hooks"))]
        if test_hooks::take_forced_h2_client_failure(backend.address) {
            return None;
        }
        let now = clock::now();
        let shell = H2Shell::new(
            session_ulid,
            front_stream,
            Position::Client(cluster_id, backend, BackendStatus::Connecting(now)),
            buffers,
            flood_config,
            connection_config,
            stream_idle_timeout,
            graceful_shutdown_deadline,
            timeout_duration,
            None,
            Ready::WRITABLE | Ready::HUP | Ready::ERROR,
            now,
        )?;
        Some(Connection::H2(Box::new(shell)))
    }

    pub fn readiness(&self) -> &Readiness {
        forward!(&self, readiness)
    }
    pub fn readiness_mut(&mut self) -> &mut Readiness {
        forward!(&mut self, readiness)
    }
    /// See [`h2::ConnectionH2::late_streams`]. HTTP/1.1 has no such deadline.
    pub(super) fn late_streams(&mut self) -> Option<h2::LateStreams> {
        match self {
            Connection::H1(_) => None,
            Connection::H2(c) => c.core.late_streams(),
        }
    }
    /// Read this connection without waiting for an event, which may be on its way. Nothing
    /// to do for one whose reads are paused, or that is not established.
    ///
    /// The socket may hold nothing, so its timer goes on until bytes come. The read itself
    /// has to find out: a `peek` would take the error of a reset, which the kernel tells
    /// once, and a response that the reset cut would look whole.
    pub(super) fn ask_for_a_read(&mut self) {
        let is_connecting = matches!(
            self.position(),
            Position::Client(_, _, BackendStatus::Connecting(_))
        );
        if !is_connecting && self.readiness().interest.is_readable() {
            self.socket_handler_mut().forget_empty_socket();
            self.readiness_mut().event.insert(Ready::READABLE);
            *forward!(&mut self, reads_without_event) = true;
        }
    }
    pub fn position(&self) -> &Position {
        forward!(&self, position)
    }
    /// Whether the peer has closed its side of this connection: its readiness
    /// carries `Ready::HUP`, recorded by epoll (`EPOLLRDHUP`/`EPOLLHUP`, see
    /// `Ready::from(&mio::event::Event)`) or, on an H1 backend, by a read that
    /// met the EOF or a reset (`ConnectionH1::handle_read`).
    ///
    /// A backend that sozu itself is dropping does not count:
    /// `force_disconnect` writes HUP into the readiness of a live backend
    /// and marks it `BackendStatus::Disconnecting`, so that state is excluded
    /// and its peer keeps its `shutdown(SHUT_WR)` (see `mux::shutdown_write`).
    pub fn peer_closed(&self) -> bool {
        self.readiness().event.is_hup()
            && !matches!(
                self.position(),
                Position::Client(_, _, BackendStatus::Disconnecting)
            )
    }
    pub fn position_mut(&mut self) -> &mut Position {
        forward!(&mut self, position)
    }
    /// Smoothed RTT of this connection's own socket, sampled once for the
    /// connection's whole life by [`memoized_rtt`] and reused by every
    /// access log that reports it: `client_rtt` for a frontend, `server_rtt`
    /// for a backend.
    pub(super) fn rtt(&self) -> Option<Duration> {
        match self {
            Connection::H1(c) => memoized_rtt(&c.local_rtt, &c.socket),
            Connection::H2(c) => memoized_rtt(&c.local_rtt, &c.socket),
        }
    }
    /// The connection to the peer itself, and the socket under it.
    pub fn socket_handler(&self) -> &Front {
        match self {
            Connection::H1(c) => &c.socket,
            Connection::H2(c) => &c.socket,
        }
    }
    /// [`Self::socket_handler`], for what only it knows how to record:
    /// `FrontRustls::readiness_delivered` (`crates/proto/src/https.rs`).
    pub fn socket_handler_mut(&mut self) -> &mut Front {
        match self {
            Connection::H1(c) => &mut c.socket,
            Connection::H2(c) => &mut c.socket,
        }
    }
    /// The peer address this connection snapshotted at construction —
    /// `ConnectionH1::peer_address` / `ConnectionH2::peer_address`, the single
    /// [`Transport::peer_addr`](crate::transport::Transport::peer_addr) read taken on
    /// its whole lifetime.
    ///
    /// The one accessor `Mux`'s own log macros were missing. Without it the
    /// only route from a [`Connection`] to a peer address was the socket itself,
    /// a `mio::net::TcpStream` whose *inherent*
    /// `peer_addr` wins method resolution over the trait — a live
    /// `getpeername(2)` that answers `ENOTCONN` once the peer resets and
    /// reports the transport source rather than a PROXY-advertised client. So
    /// a `MUX` line disagreed with the `MUX-H1` / `MUX-H2` / `SOCKET` / `HTTPS`
    /// lines of the very same session.
    ///
    /// Reads the field rather than calling the trait again, so rendering a
    /// `MUX` line costs no socket access at all and cannot drift from what the
    /// per-protocol envelopes print for the same session.
    ///
    /// This is the sole reader of `ConnectionH2::peer_address` outside
    /// `crates/proto/src/protocol/mux/h2.rs`, and the only reason that field is
    /// `pub(super)` rather than private — the visibility
    /// `ConnectionH1::peer_address` already carried.
    pub fn peer_address(&self) -> Option<SocketAddr> {
        *forward!(&self, peer_address)
    }
    /// The next instant this connection wants `timeout()` called at, or
    /// `None` for "no timer".
    ///
    /// This replaced `timeout_container()`, which handed the caller the wheel
    /// handle itself. The cores no longer own one: they publish a deadline and
    /// the `Mux` adapter owns every `TimeoutContainer`, so there is exactly one
    /// place that talks to `crate::timer` and exactly one place that can get
    /// the arm / re-arm discipline wrong. See `LIFECYCLE.md` §7.7.
    pub fn poll_timeout(&self) -> Option<Instant> {
        match self {
            Connection::H1(c) => c.core.poll_timeout(),
            Connection::H2(c) => c.core.poll_timeout(),
        }
    }

    /// When an idle peer has had its time, or `None` for no such moment.
    /// [`Self::poll_timeout`] answers another deadline of an HTTP/2 connection when it comes
    /// first, and that one can go away before it passes.
    pub(super) fn idle_deadline(&self) -> Option<Instant> {
        match self {
            Connection::H1(c) => c.core.timeout_deadline,
            Connection::H2(c) => c.core.timeout_deadline,
        }
    }

    /// The configured idle timeout, carried so the adapter's container keeps a
    /// current `duration()` for whoever inherits it (the WebSocket upgrade
    /// hands it to `Pipe`, which re-arms from it).
    pub fn timeout_duration(&self) -> Duration {
        match self {
            Connection::H1(c) => c.core.timeout_duration,
            Connection::H2(c) => c.core.timeout_duration,
        }
    }

    /// Push the deadline one full duration out from `now`. Replaces
    /// `timeout_container().set(token)` / `.reset()` at the adapter's sites.
    pub fn arm_timeout(&mut self, now: Instant) {
        match self {
            Connection::H1(c) => c.core.arm_timeout(now),
            // `ConnectionH2::arm_timeout` reads the connection's own snapshot,
            // which the adapter has not necessarily mirrored yet at the sites
            // that call this; re-arm against the caller's `now` instead.
            Connection::H2(c) => {
                let duration = c.core.timeout_duration;
                c.core.set_timeout_duration(duration, now)
            }
        }
    }

    /// Keep a deadline that was set before this connection was built.
    pub(super) fn set_deadline(&mut self, deadline: Option<Instant>) {
        match self {
            Connection::H1(c) => c.core.timeout_deadline = deadline,
            Connection::H2(c) => c.core.timeout_deadline = deadline,
        }
    }

    /// Ask for no timer at all. Replaces `timeout_container().cancel()`.
    pub fn clear_timeout(&mut self) {
        match self {
            Connection::H1(c) => c.core.clear_timeout(),
            Connection::H2(c) => c.core.clear_timeout(),
        }
    }

    /// Adopt a new configured duration and re-arm from `now`. Replaces
    /// `timeout_container().set_duration(d)`.
    pub fn set_timeout_duration(&mut self, duration: Duration, now: Instant) {
        match self {
            Connection::H1(c) => c.core.set_timeout_duration(duration, now),
            Connection::H2(c) => c.core.set_timeout_duration(duration, now),
        }
    }

    /// Returns connection-level byte overhead (bin, bout) for H2, (0, 0) for H1.
    pub fn overhead_bytes(&self) -> (usize, usize) {
        match self {
            Connection::H1(_) => (0, 0),
            Connection::H2(c) => (c.core.bytes.overhead_bin, c.core.bytes.overhead_bout),
        }
    }

    pub(super) fn readable<E, L>(&mut self, context: &mut Context<L>, endpoint: E) -> MuxResult
    where
        E: Endpoint,
        L: ListenerHandler + L7ListenerHandler,
    {
        forward!(self, readable(context, endpoint))
    }
    pub(super) fn writable<E, L>(&mut self, context: &mut Context<L>, endpoint: E) -> MuxResult
    where
        E: Endpoint,
        L: ListenerHandler + L7ListenerHandler,
    {
        forward!(self, writable(context, endpoint))
    }

    /// Whether this backend connection, which closed, may have closed while it was at rest: it
    /// had served requests before, and sent nothing for the one that it carries.
    ///
    /// A backend closes an HTTP/1.1 connection that was idle for too long without a word, and
    /// a request may cross that close on its way (RFC 9112 §9.5). Nothing tells it from a
    /// backend that fails the request, except that one that fails them all does so on a new
    /// connection too. It is the same doubt that allows the request to be sent again
    /// (`Stream::can_replay_on_fresh_upstream`, `crates/proto/src/protocol/mux/stream.rs`).
    ///
    /// Never an HTTP/2 connection: its backend says so first, with a GOAWAY
    /// (`ConnectionH2::handle_goaway_frame`).
    pub(super) fn may_have_closed_at_rest<L>(&self, context: &Context<L>) -> bool
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        let Connection::H1(c) = self else {
            return false;
        };
        debug_assert!(c.core.position.is_client(), "asked of a backend only");
        // An interim head that went to the client leaves no trace in `Stream::back`.
        let has_sent_nothing =
            |stream_id: GlobalStreamId| context.streams[stream_id].metrics.backend_bin == 0;
        c.core.reused_from_pool && c.core.stream.is_some_and(has_sent_nothing)
    }

    /// Returns true if this connection could not read because its stream's
    /// kawa buffer was full, or, over HTTP/2, had no room for the next frame
    /// ([`h2::ConnectionH2::stream_without_room`]), or could not parse what it
    /// read because an interim head waits for the client in front of it
    /// (`kawa::response::holds_bytes_behind_interim_head`), or stopped reading
    /// behind the `101` that the client has yet to take
    /// (`kawa::response::holds_protocol_switch`). Used to prevent the
    /// dead-backend check from closing a backend that still has data in the
    /// OS socket buffer, or a response in the stream's.
    pub(super) fn has_buffer_pressure<L>(&self, context: &Context<L>) -> bool
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        match self {
            Connection::H1(c) => {
                let Some(stream_id) = c.core.stream else {
                    // No stream assigned — no buffer pressure.
                    return false;
                };
                let kawa = match c.core.position {
                    Position::Client(..) => &context.streams[stream_id].back,
                    Position::Server => &context.streams[stream_id].front,
                };
                kawa.storage.available_space() == 0
                    || (c.core.position.is_client()
                        && (kawa::response::holds_bytes_behind_interim_head(kawa)
                            || kawa::response::holds_protocol_switch(kawa)))
            }
            // An H2 connection parks with its READABLE event kept, and
            // `ConnectionH2::force_disconnect` clears it: a connection that
            // sozu drops reads nothing more, whatever room it gets.
            Connection::H2(c) => {
                c.core.readiness.event.is_readable()
                    && c.core.stream_without_room(&context.streams).is_some()
            }
        }
    }

    /// Drop the frames that wait to be sent on this connection to a backend that
    /// hung up: nothing is written to it any more. Too many of them keep an
    /// HTTP/2 connection from being read (`ConnectionH2::poll_read_target`), and
    /// the rest of a response would stay in its socket.
    pub(super) fn drop_output(&mut self) {
        match self {
            Connection::H1(_) => {}
            Connection::H2(c) => c.core.clear_output(),
        }
    }

    /// Whether this backend connection is work for the inner loop of
    /// `Mux::ready_inner`: an event it asked for that a `readable` or
    /// `writable` pass can act on, or a HUP or ERROR the dead-backend check
    /// has yet to act on. That check runs at the top of each iteration, so a
    /// HUP sozu raises itself during the iteration (`force_disconnect`, after
    /// a protocol error) must bring the loop back to close the connection:
    /// no socket event will.
    ///
    /// A dead backend the check keeps for the bytes it has left to deliver
    /// ([`Self::has_buffer_pressure`]) is not work: it waits for the client
    /// to drain the stream buffer, which [`Self::try_resume_reading`]
    /// signals with READABLE, or to take the interim head, whose clearing
    /// signals it too, or to take the `101`, which hands both connections to
    /// a `Pipe`. `HUP` and `ERROR` are always in a backend's
    /// interest, and counting them there spun the loop to
    /// `MAX_LOOP_ITERATIONS` with nothing to progress (sozu-proxy/sozu#1819).
    pub(super) fn has_loop_work<L>(&self, context: &Context<L>) -> bool
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        let readiness = self.readiness();
        let work = readiness.filter_interest();
        work.is_readable()
            || work.is_writable()
            || ((readiness.event.is_hup() || readiness.event.is_error())
                && !self.has_buffer_pressure(context))
    }

    /// Re-enable READABLE if this connection is parked waiting for buffer space
    /// and the target stream's buffer now has enough room.
    ///
    /// For H1: checks the `parked_on_buffer_pressure` flag set when `readable`
    /// exits early because the kawa buffer was full. Edge-triggered epoll will
    /// not re-fire READABLE for data already in the kernel socket buffer, so
    /// this re-arms it after the peer drains space.
    ///
    /// For H2: checks the `expect_read` field tracking which stream and how
    /// many bytes are needed.
    pub(super) fn try_resume_reading<L>(&mut self, context: &Context<L>) -> bool
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        match self {
            Connection::H1(c) => {
                if !c.core.parked_on_buffer_pressure {
                    return false;
                }
                let Some(stream_id) = c.core.stream else {
                    return false;
                };
                let kawa = match c.core.position {
                    Position::Client(..) => &context.streams[stream_id].back,
                    Position::Server => &context.streams[stream_id].front,
                };
                if kawa.storage.available_space() > 0 {
                    trace!(
                        "{} H1 try_resume_reading: re-arming READABLE",
                        log_module_context!()
                    );
                    // Pre: we only reach here because the connection parked on
                    // buffer pressure AND the kawa now has room. Pair the
                    // synthetic READABLE event with that drained-space fact:
                    // edge-triggered epoll won't re-fire on its own.
                    debug_assert!(
                        c.core.parked_on_buffer_pressure,
                        "re-arm only fires for a connection parked on buffer pressure"
                    );
                    c.core.readiness.signal_pending_read();
                    debug_assert!(
                        c.core.readiness.event.is_readable(),
                        "signal_pending_read must leave a READABLE event queued"
                    );
                    true
                } else {
                    false
                }
            }
            Connection::H2(c) => c.core.try_resume_reading(context),
        }
    }

    /// The backend this connection was dialled to, when it is a pooled
    /// backend connection carrying no stream: an H1 keep-alive, or a
    /// connected H2 connection whose stream table is empty. `None` for a
    /// frontend, a dial in progress, a connection being dropped, and any
    /// connection that still carries a stream.
    pub(super) fn idle_pooled_backend(&self) -> Option<&BackendId> {
        match self {
            Connection::H1(c) => match &c.core.position {
                Position::Client(_, backend, BackendStatus::KeepAlive)
                    if c.core.stream.is_none() =>
                {
                    Some(backend)
                }
                _ => None,
            },
            Connection::H2(c) => match &c.core.position {
                Position::Client(_, backend, BackendStatus::Connected)
                    if c.core.stream_count() == 0 =>
                {
                    Some(backend)
                }
                _ => None,
            },
        }
    }

    /// What this connection received while idle in the H1 keep-alive pool:
    /// see [`H1Shell::unsolicited_input`]. An H2 connection has no
    /// such state: an idle one legitimately receives SETTINGS, PING and
    /// GOAWAY frames, and it reads them.
    pub(super) fn unsolicited_input(&mut self) -> UnsolicitedInput {
        match self {
            Connection::H1(c) => c.unsolicited_input(),
            Connection::H2(_) => UnsolicitedInput::Nothing,
        }
    }

    /// Whether this is an idle pooled H1 connection with an input edge
    /// nobody examined yet: see [`super::ConnectionH1::has_unexamined_input`].
    pub(super) fn has_unexamined_input(&self) -> bool {
        match self {
            Connection::H1(c) => c.core.has_unexamined_input(),
            Connection::H2(_) => false,
        }
    }

    /// The session that holds this connection, or that held it last when it is at rest.
    pub(super) fn session_ulid(&self) -> Ulid {
        match self {
            Connection::H1(c) => c.core.session_ulid,
            Connection::H2(c) => c.core.session_ulid,
        }
    }

    /// Whether nothing of a session is left on this backend connection, so that another
    /// session may have it ([`Self::rebind`]): it carries no request, it is between two
    /// messages in both directions, everything it announced was dealt with, no close
    /// has begun, and nothing ties it to the session (`Tie`). `false` for the connection
    /// of a client.
    ///
    /// Asks the socket nothing.
    pub fn is_at_rest(&self) -> bool {
        let is_tied =
            matches!(self.position(), Position::Client(_, backend, _) if backend.tie != Tie::None);
        !is_tied && forward!(self, is_at_rest())
    }

    /// Whether this is a connection to an HTTP/2 backend where no stream is open, which
    /// whoever asks next may have once its backend is heard out
    /// ([`super::idle_backends::hear_out`]). Nobody may once that backend hung up, and it
    /// gets no answer: [`Self::drop_output`] may have dropped the rest of a frame.
    pub(super) fn serves_nobody(&self) -> bool {
        match (self, self.position()) {
            (Connection::H2(c), Position::Client(_, backend, BackendStatus::Connected)) => {
                let event = c.core.readiness.event;
                let has_hung_up = event.is_hup() || event.is_error();
                backend.tie == Tie::None && c.core.stream_count() == 0 && !has_hung_up
            }
            _ => false,
        }
    }

    /// Have this backend connection, at rest ([`Self::is_at_rest`]), serve the session of
    /// `link`: its log lines, its charges on the backend, its timeouts and its limits are
    /// those of that session. What the backend knows of the connection does not change.
    /// An HTTP/2 connection holds its buffer again first ([`Self::hold_buffer`]).
    pub fn rebind(&mut self, link: &SessionLink) {
        forward!(self, rebind(link))
    }

    /// Give back the buffer that this connection, at rest, reads into. HTTP/1.1 has none
    /// of its own: it reads into that of its stream.
    pub fn release_buffer(&mut self) {
        match self {
            Connection::H1(_) => {}
            Connection::H2(c) => c.release_buffer(),
        }
    }

    /// Hold a buffer to read into, taken from `buffers` when it was given back
    /// ([`Self::release_buffer`]), and answer whether the connection can be read. A
    /// refusal changes nothing.
    pub fn hold_buffer(&mut self, buffers: &mut dyn super::buffer_source::BufferSource) -> bool {
        match self {
            Connection::H1(_) => true,
            Connection::H2(c) => c.hold_buffer(buffers),
        }
    }

    /// Drop this connection: its status becomes `Disconnecting` and its
    /// readiness carries `HUP`, which `Mux::ready_inner`'s dead-backend
    /// sweep closes on its next pass.
    pub(super) fn force_disconnect(&mut self) -> MuxResult {
        forward!(self, force_disconnect())
    }

    /// `now` is the caller's clock snapshot; H2 arms the graceful-shutdown
    /// budget from it. H1 has no multiplex to drain and ignores it.
    pub(super) fn graceful_goaway(&mut self, now: Instant) -> MuxResult {
        match self {
            Connection::H1(_) => MuxResult::Continue,
            Connection::H2(c) => c.graceful_goaway(now),
        }
    }

    /// RFC 9113 §6.8 final GOAWAY ahead of a drain's forced close. H1 has
    /// no GOAWAY and ignores it. See
    /// [`h2::ConnectionH2::goaway_before_forced_close`].
    pub(super) fn goaway_before_forced_close<L>(&mut self, context: &Context<L>) -> MuxResult
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        match self {
            Connection::H1(_) => MuxResult::Continue,
            Connection::H2(c) => c.goaway_before_forced_close(context),
        }
    }

    /// RFC 9113 §6.8 GOAWAY of a client that its idle timeout closes, and
    /// whether one is to write. H1 has no GOAWAY. See
    /// [`h2::ConnectionH2::goaway_before_idle_close`].
    pub(super) fn goaway_before_idle_close<L>(&mut self, context: &Context<L>) -> bool
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        match self {
            Connection::H1(_) => false,
            Connection::H2(c) => c.goaway_before_idle_close(context),
        }
    }

    /// True while a field block of an H2 peer is still arriving.
    /// H1 has no such state. See
    /// [`h2::ConnectionH2::peer_header_block_in_progress`].
    pub(super) fn peer_header_block_in_progress(&self) -> bool {
        match self {
            Connection::H1(_) => false,
            Connection::H2(c) => c.core.peer_header_block_in_progress(),
        }
    }

    /// True while an HTTP/2 connection drops a frame whose rest is still to come. H1 has
    /// no such state. See [`h2::ConnectionH2::is_discarding`].
    pub(super) fn is_discarding(&self) -> bool {
        match self {
            Connection::H1(_) => false,
            Connection::H2(c) => c.core.is_discarding(),
        }
    }

    /// True while a frontend drains what its client still sends before it
    /// closes: an H1 connection whose last response ended, whole or not, before
    /// its request or ahead of another one, an H2 connection after its final
    /// GOAWAY. See [`super::shared::Linger`].
    pub(super) fn is_lingering(&self) -> bool {
        match self {
            Connection::H1(c) => c.core.is_lingering(),
            Connection::H2(c) => c.core.is_lingering(),
        }
    }

    /// One past the highest slot of `Context::streams` this connection still
    /// names, `0` when it names none: the one stream of an H1 connection, the
    /// stream table of an H2 one (`H2StreamTable::slots_named`,
    /// `crates/proto/src/protocol/mux/h2_stream_table.rs`). `Mux::release_idle_slots`
    /// drops no slot below it.
    pub(super) fn slots_named(&self) -> usize {
        match self {
            Connection::H1(c) => c.core.stream.map_or(0, |gid| gid + 1),
            Connection::H2(c) => c.core.slots_named(),
        }
    }

    /// True once an H2 frontend has decided to linger after a final GOAWAY
    /// that carried an error code, or that ended an idle connection: the
    /// linger is pending (its TLS
    /// `close_notify` still to flush) or draining. Its streams get no answer,
    /// so `Mux` releases them and their backends in the pass that decides
    /// the linger instead of when it ends
    /// (`Mux::release_streams_and_backends_for_error_linger`). Pending
    /// counts: when the kernel refuses the alert's record, nothing re-arms
    /// the write and that pass would otherwise reach the `pending_links`
    /// pass of `Mux::ready_inner` with the streams still open.
    pub(super) fn lingers_after_error_goaway(&self) -> bool {
        match self {
            Connection::H1(_) => false,
            Connection::H2(c) => {
                !matches!(c.core.linger, super::shared::Linger::Off) && !c.core.graceful_goaway
            }
        }
    }

    /// Whether the client may have sent bytes this connection has not read:
    /// a read is due, or the read stopped on buffer pressure with the rest
    /// still in the kernel. An H1 connection parks with its READABLE event
    /// cleared (`ConnectionH1::poll_read_target`), an H2 one with its READABLE
    /// interest cleared and the event kept (`ConnectionH2::try_resume_reading`, and
    /// `ConnectionH2::poll_read_target` behind the final GOAWAY), which says
    /// nothing any more once the end of the client's stream is read.
    pub(super) fn has_unread_input(&self) -> bool {
        match self {
            Connection::H1(c) => {
                c.core.readiness.filter_interest().is_readable() || c.core.parked_on_buffer_pressure
            }
            Connection::H2(c) => c.core.readiness.event.is_readable() && !c.core.input_ended,
        }
    }

    /// Whether an HTTP/2 connection still has RST_STREAM frames to send.
    pub(super) fn has_pending_control_write(&self) -> bool {
        match self {
            Connection::H1(_) => false,
            Connection::H2(c) => c.core.has_pending_control_write(),
        }
    }

    /// [`h2::ConnectionH2::refuse_the_rest_of_answered_requests`]. An
    /// HTTP/1.1 connection closes instead, with a linger.
    pub(super) fn refuse_the_rest_of_answered_requests(&mut self, streams: &[Stream]) {
        if let Connection::H2(c) = self {
            c.core.refuse_the_rest_of_answered_requests(streams);
        }
    }

    /// Whether the response of `stream` waits for the client to open an
    /// HTTP/2 window ([`h2::ConnectionH2::waits_for_window`]).
    pub(super) fn waits_for_window(&self, stream: &Stream) -> bool {
        match self {
            Connection::H1(_) => false,
            Connection::H2(c) => c.core.waits_for_window(stream),
        }
    }

    pub(super) fn is_draining(&self) -> bool {
        match self {
            Connection::H1(_) => false,
            Connection::H2(c) => c.core.drain.draining(),
        }
    }

    /// Proxy-side graceful-shutdown budget exhaustion check. Only H2
    /// connections carry the timer — H1 has no multiplex to drain, so its
    /// answer is always `false` and the H1 path continues to fall through
    /// to the ordinary single-response close. See
    /// [`h2::ConnectionH2::graceful_shutdown_deadline_elapsed`].
    pub(super) fn graceful_shutdown_deadline_elapsed(&self) -> bool {
        match self {
            Connection::H1(_) => false,
            Connection::H2(c) => c.core.graceful_shutdown_deadline_elapsed(),
        }
    }

    /// Arm the H2 graceful-shutdown budget on a connection already draining
    /// when the proxy soft-stops. H1 has no budget and ignores it. See
    /// [`h2::ConnectionH2::arm_graceful_shutdown_deadline`].
    pub(super) fn arm_graceful_shutdown_deadline(&mut self, now: Instant) {
        match self {
            Connection::H1(_) => {}
            Connection::H2(c) => c.core.arm_graceful_shutdown_deadline(now),
        }
    }

    pub(super) fn has_pending_write(&self) -> bool {
        forward!(self, has_pending_write())
    }

    /// [`Transport::bytes_sent`](transport::Transport::bytes_sent) of this
    /// connection's socket.
    pub(super) fn bytes_sent(&self) -> Option<usize> {
        match self {
            Connection::H1(c) => c.socket.bytes_sent(),
            Connection::H2(c) => c.socket.bytes_sent(),
        }
    }

    /// Connection-level [`Self::has_pending_write`] extended with a per-stream
    /// back-buffer probe (LIFECYCLE §9 invariant 16), for H2 only. H1 falls
    /// back to [`Self::has_pending_write`], which checks the socket alone
    /// (TLS records not yet flushed) and NOT the bytes still queued in its
    /// stream's response buffer; `Mux::wait_for_client_at_loop_limit` probes
    /// those itself.
    pub(super) fn has_pending_write_including_streams<L>(&self, context: &super::Context<L>) -> bool
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        match self {
            Connection::H1(c) => c.has_pending_write(),
            Connection::H2(c) => c.has_pending_write_full(context),
        }
    }

    pub(super) fn initiate_close_notify(&mut self) -> bool {
        forward!(self, initiate_close_notify())
    }

    pub(super) fn flush_output_buffer(&mut self) {
        if let Connection::H2(c) = self {
            c.flush_output_buffer();
        }
    }

    fn pre_close_client_bookkeeping<L>(&self, context: &mut Context<L>)
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        if let Position::Client(cluster_id, backend, _) = self.position() {
            // The close path releases exactly one slot. The embedder performs
            // it and holds the "decreased by one, unless already at zero"
            // relation — see `BackendRegistry::apply`.
            context.record_backend_delta(backend, BackendChange::ConnectionClosed);
            // This is the graceful-close decrement, used both by the dead
            // backend path in `mod.rs::back_readable` (which routes through
            // `client.close()`) and by any explicit Connection::close.
            uncount_backend_connection(cluster_id, backend);
            trace!("{} connection close: {:?}", log_module_context!(), backend);
        }
    }

    /// Release what [`Self::start_stream`] charged for `stream`, which ends.
    ///
    /// A connection that is being dropped still owes the charge of each stream
    /// that it carries. The dead-backend sweep of `Mux::ready_inner`
    /// (`crates/proto/src/protocol/mux/mod.rs`) pays for those that are linked to
    /// it when it runs, and this one is no more.
    fn pre_end_stream_client_bookkeeping<L>(&self, stream: GlobalStreamId, context: &mut Context<L>)
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        let Position::Client(_, backend, status) = self.position() else {
            return;
        };
        let charged = match status {
            BackendStatus::Connected => true,
            BackendStatus::Disconnecting => self.carries(stream),
            BackendStatus::Connecting(_) => {
                // It was charged nothing, and waits for the connection no longer.
                context.record_unanswered(backend, stream, false);
                false
            }
            BackendStatus::KeepAlive => false,
        };
        if charged {
            // Whoever ends the stream because of the backend said so before.
            context.record_unanswered(backend, stream, false);
            // Pairs with the `StreamsStarted(1)` of `Context::record_stream_started`
            // (`crates/proto/src/protocol/mux/mod.rs`).
            context.record_backend_delta(backend, BackendChange::StreamsEnded(1));
            trace!(
                "{} connection end stream: {:?}",
                log_module_context!(),
                backend
            );
        }
    }

    /// Whether `stream` is one of those of this connection.
    fn carries(&self, stream: GlobalStreamId) -> bool {
        match self {
            Connection::H1(c) => c.core.stream == Some(stream),
            Connection::H2(c) => c.core.carries(stream),
        }
    }

    fn post_start_stream_client_bookkeeping<L>(
        &self,
        stream: GlobalStreamId,
        context: &mut Context<L>,
    ) where
        L: ListenerHandler + L7ListenerHandler,
    {
        match self.position() {
            Position::Client(_, backend, BackendStatus::Connected) => {
                context.record_stream_started(backend, stream);
                trace!(
                    "{} connection start stream: {:?}",
                    log_module_context!(),
                    backend
                );
            }
            Position::Client(_, backend, BackendStatus::Connecting(_)) => {
                context.record_stream_held(backend, stream);
            }
            Position::Client(..) | Position::Server => {}
        }
    }

    pub(super) fn close<E, L>(&mut self, context: &mut Context<L>, endpoint: E)
    where
        E: Endpoint,
        L: ListenerHandler + L7ListenerHandler,
    {
        self.pre_close_client_bookkeeping(context);
        forward!(self, close(context, endpoint))
    }

    pub(super) fn end_stream<L>(&mut self, stream: GlobalStreamId, context: &mut Context<L>)
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        self.pre_end_stream_client_bookkeeping(stream, context);
        forward!(self, end_stream(stream, context))
    }

    /// Release the `active_requests` charge [`Self::start_stream`] took, for
    /// a caller that has to abandon a connection it already started a stream
    /// on.
    ///
    /// Its one caller is `Mux::attach_dialed`'s `register_socket` rollback,
    /// which drops a connection whose `start_stream` already succeeded. Same
    /// guard as the charge, so the pair holds whatever status the connection
    /// is in: a freshly-dialled one is `BackendStatus::Connecting` and was
    /// never charged, so this correctly emits nothing for it.
    pub(super) fn release_start_stream_charge<L>(
        &self,
        stream: GlobalStreamId,
        context: &mut Context<L>,
    ) where
        L: ListenerHandler + L7ListenerHandler,
    {
        self.pre_end_stream_client_bookkeeping(stream, context);
    }

    pub(super) fn start_stream<L>(
        &mut self,
        stream: GlobalStreamId,
        context: &mut Context<L>,
    ) -> bool
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        // The charge is emitted AFTER the start is known to have succeeded,
        // never before with a rollback behind it. A refused `start_stream`
        // must not leak an `active_requests` charge onto the backend — it
        // would skew least-loaded balancing forever — and the way to hold
        // that is for the refusal path to have no charge to undo rather than
        // to undo one correctly. Ordering the emit this way is free: neither
        // `ConnectionH1::start_stream` nor `ConnectionH2::start_stream` reads
        // backend load state, so nothing about the decision changes.
        let started = forward!(self, start_stream(stream, context));
        if started {
            self.post_start_stream_client_bookkeeping(stream, context);
        }
        started
    }
}

#[derive(Debug)]
pub(super) struct EndpointServer<'a, Front: transport::Transport>(pub &'a mut Connection<Front>);
#[derive(Debug)]
pub(super) struct EndpointClient<'a, Back: transport::Transport>(pub &'a mut Router<Back>);

// note: EndpointServer are used by client Connection, they do not know the frontend Token
// they will use the Stream's Token which is their backend token
impl<Front: transport::Transport + Debug> Endpoint for EndpointServer<'_, Front> {
    fn readiness(&self, _token: Token) -> &Readiness {
        self.0.readiness()
    }
    fn readiness_mut(&mut self, _token: Token) -> &mut Readiness {
        self.0.readiness_mut()
    }
    fn peer_rtt(&self, _token: Token) -> Option<Duration> {
        self.0.rtt()
    }
    fn local_rtt(&self) -> Option<Duration> {
        None
    }
    fn is_http2(&self, _token: Token) -> bool {
        matches!(self.0, Connection::H2(_))
    }

    fn end_stream<L>(&mut self, _token: Token, stream: GlobalStreamId, context: &mut Context<L>)
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        // this may be used to forward H2<->H2 RstStream
        // or to handle backend hup
        self.0.end_stream(stream, context);
    }

    fn start_stream<L>(
        &mut self,
        _token: Token,
        stream: GlobalStreamId,
        context: &mut Context<L>,
    ) -> bool
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        // Forward stream start to the frontend connection.
        // This is used when a backend H2 connection starts a new stream
        // (e.g. for H2<->H2 proxying or PUSH_PROMISE forwarding).
        self.0.start_stream(stream, context)
    }
}
impl<Back: transport::Transport + Debug> Endpoint for EndpointClient<'_, Back> {
    fn readiness(&self, token: Token) -> &Readiness {
        match self.0.backends.get(&token) {
            Some(backend) => backend.readiness(),
            None => {
                error!(
                    "{} backend token {:?} missing from backends map (readiness)",
                    log_module_context!(),
                    token
                );
                &self.0.fallback_readiness
            }
        }
    }
    fn readiness_mut(&mut self, token: Token) -> &mut Readiness {
        match self.0.backends.get_mut(&token) {
            Some(backend) => backend.readiness_mut(),
            None => {
                error!(
                    "{} backend token {:?} missing from backends map (readiness_mut)",
                    log_module_context!(),
                    token
                );
                &mut self.0.fallback_readiness
            }
        }
    }
    fn peer_rtt(&self, token: Token) -> Option<Duration> {
        self.0.backends.get(&token).and_then(Connection::rtt)
    }
    fn local_rtt(&self) -> Option<Duration> {
        None
    }
    fn is_http2(&self, token: Token) -> bool {
        matches!(self.0.backends.get(&token), Some(Connection::H2(_)))
    }

    fn end_stream<L>(&mut self, token: Token, stream: GlobalStreamId, context: &mut Context<L>)
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        match self.0.backends.get_mut(&token) {
            Some(backend) => backend.end_stream(stream, context),
            None => {
                error!(
                    "{} backend token {:?} missing from backends map (end_stream)",
                    log_module_context!(),
                    token
                );
            }
        }
    }

    fn start_stream<L>(
        &mut self,
        token: Token,
        stream: GlobalStreamId,
        context: &mut Context<L>,
    ) -> bool
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        match self.0.backends.get_mut(&token) {
            Some(backend) => backend.start_stream(stream, context),
            None => {
                error!(
                    "{} backend token {:?} missing from backends map (start_stream)",
                    log_module_context!(),
                    token
                );
                false
            }
        }
    }
}

/// Test-only injection hooks for the mux layer.
///
/// These are compiled **only** when running `cargo test` (or with
/// `cfg(test)` enabled); downstream code must not rely on them. They exist
/// so end-to-end tests can drive hard-to-reach code paths — buffer-pool
/// exhaustion during backend attach, stream-ID exhaustion — without
/// having to reproduce the underlying resource starvation in-process.
#[cfg(any(test, feature = "e2e-hooks"))]
pub mod test_hooks {
    use std::{
        net::SocketAddr,
        sync::{Mutex, MutexGuard, PoisonError},
    };

    /// The backends whose next [`super::Connection::new_h2_client`] returns
    /// `None`, as if the buffer pool were exhausted.
    ///
    /// The end-to-end tests of one process run in parallel, each with its own
    /// worker thread, so a failure must name the backend it is meant for: a
    /// flag that the next dial of any worker consumed hit another test, and
    /// left the one that armed it without its failure.
    static FORCED_H2_CLIENT_FAILURES: Mutex<Vec<SocketAddr>> = Mutex::new(Vec::new());

    fn forced_failures() -> MutexGuard<'static, Vec<SocketAddr>> {
        FORCED_H2_CLIENT_FAILURES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Arm (`on`) or disarm the failure of the next HTTP/2 connection to
    /// `backend`. Returns whether it was armed, so a test can tell that the
    /// failure it armed was never consumed.
    pub fn __test_force_h2_client_failure(backend: SocketAddr, on: bool) -> bool {
        let mut armed = forced_failures();
        let before = armed.len();
        armed.retain(|address| *address != backend);
        let was_armed = armed.len() < before;
        if on {
            armed.push(backend);
        }
        was_armed
    }

    /// Whether this connection to `backend` must fail. Disarms the failure:
    /// one arming is one failed connection.
    pub(super) fn take_forced_h2_client_failure(backend: SocketAddr) -> bool {
        __test_force_h2_client_failure(backend, false)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_forced_failure_hits_its_own_backend_once() {
            let [backend, other]: [SocketAddr; 2] =
                ["192.0.2.1:1", "192.0.2.1:2"].map(|address| address.parse().expect("an address"));

            assert!(!__test_force_h2_client_failure(backend, true));
            assert!(!take_forced_h2_client_failure(other));
            assert!(take_forced_h2_client_failure(backend));
            assert!(
                !take_forced_h2_client_failure(backend),
                "one arming, one failure"
            );

            __test_force_h2_client_failure(backend, true);
            assert!(
                __test_force_h2_client_failure(backend, false),
                "still armed: nothing connected to it"
            );
            assert!(!take_forced_h2_client_failure(backend));
        }
    }
}
