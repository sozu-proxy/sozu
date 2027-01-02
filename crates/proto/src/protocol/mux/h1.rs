//! H1 mux connection: a socket-free state machine and the shell that drives it.
//!
//! [`ConnectionH1`] hosts the single active H1 stream (`stream:
//! GlobalStreamId`) and wires Kawa-owned H1 parsing + serialization into the
//! shared mux `Context` so the same routing / shutdown / readiness machinery
//! applies across H1 and H2 connections. It reaches no socket: [`H1Shell`]
//! owns it, as `H2Shell` does for `ConnectionH2`. Long-form lifecycle:
//! `crates/proto/src/protocol/mux/LIFECYCLE.md`.

use std::{
    cell::{Cell, RefCell},
    io::{ErrorKind, IoSlice},
    rc::Rc,
    time::{Duration, Instant},
};

use kawa::{
    edit::edit_response_head,
    h1::{framing, trailers::holds_trailers},
    response::{holds_interim_head, holds_whole_response},
};
use rusty_ulid::Ulid;
use sozu_command::{logging::ansi_palette, ready::Ready};

pub(super) use super::shared::{LINGER_MAX_BYTES, Linger};
use crate::metrics::names;
use crate::{
    L7ListenerHandler, ListenerHandler, Readiness,
    protocol::mux::{
        BackendChange, BackendStatus, Context, DebugEvent, Endpoint, GenericHttpStream,
        GlobalStreamId, MuxResult, Observation, Position, SessionLink, StreamState,
        forcefully_terminate_answer, h2_transmit,
        parser::H2Error,
        remove_backend_stream, set_default_answer,
        shared::{
            EndStreamAction, LAST_READ_MAX_BYTES, LingerRead, ShellEndpoint, drain_discard,
            drain_tls_close_notify, end_stream_decision, has_nothing_announced,
            is_head_over_buffer, record_close_notify, refuse_head_over_buffer,
        },
        shutdown_write, update_readiness_after_read, update_readiness_after_write,
    },
    socket::SocketResult,
    transport,
};

/// Prefix applied to every [`ConnectionH1`] log line. Matches the RUSTLS
/// log-context convention (`MUX-H1\tSession(...)\t >>>`). When the logger is
/// in colored mode the label is bold bright-white (uniform across every
/// protocol) and the session detail is rendered in light grey.
///
/// Fields included in the session block (chosen to surface the most common
/// H1 troubleshooting axes — keep-alive churn, stream pinning, buffer-pressure
/// stall and graceful TLS shutdown):
/// - `peer` — peer address via [`Transport::peer_addr`](crate::transport::Transport::peer_addr),
///   snapshotted once into `ConnectionH1::peer_address` at construction rather
///   than looked up live on each expansion. It therefore survives the peer's
///   RST (which is when these lines are read); on a PROXY-protocol frontend it
///   names the advertised client rather than the load balancer, matching the
///   `HTTPS`/`HTTP` line for the same request id; and on a backend connection
///   it names the cluster-configured address even while the async `connect()`
///   is still in flight and `getpeername(2)` would refuse
/// - `position` — `Server` / `Client(...)` orientation
/// - `stream` — currently active [`GlobalStreamId`] (or `none`)
/// - `requests` — request count served on this connection (keep-alive)
/// - `parked` — set when the kawa buffer is full and `READABLE` is suspended
/// - `close_notify` — TLS `close_notify` send state
/// - `readiness` — connection-level mio readiness snapshot
macro_rules! log_context {
    ($self:expr) => {{
        let (open, reset, grey, gray, white) = ansi_palette();
        format!(
            "[{ulid} - - -]\t{open}MUX-H1{reset}\t{grey}Session{reset}({gray}peer{reset}={white}{peer:?}{reset}, {gray}position{reset}={white}{position:?}{reset}, {gray}stream{reset}={white}{stream:?}{reset}, {gray}requests{reset}={white}{requests}{reset}, {gray}parked{reset}={white}{parked}{reset}, {gray}close_notify{reset}={white}{close_notify}{reset}, {gray}readiness{reset}={white}{readiness}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            ulid = $self.session_ulid,
            peer = $self.peer_address,
            position = $self.position,
            stream = $self.stream,
            requests = $self.requests,
            parked = $self.parked_on_buffer_pressure,
            close_notify = $self.close_notify_sent,
            readiness = $self.readiness,
        )
    }};
}

/// Per-stream variant of [`log_context!`] used when a `HttpContext` is in
/// scope. Fills the `request_id` slot of the bracket so the log line can be
/// grepped by the specific request that triggered it.
#[allow(unused_macros)]
macro_rules! log_context_stream {
    ($self:expr, $http_context:expr) => {{
        let (open, reset, grey, gray, white) = ansi_palette();
        format!(
            "[{ulid} {req} {cluster} {backend}]\t{open}MUX-H1{reset}\t{grey}Session{reset}({gray}peer{reset}={white}{peer:?}{reset}, {gray}position{reset}={white}{position:?}{reset}, {gray}stream{reset}={white}{stream:?}{reset}, {gray}requests{reset}={white}{requests}{reset}, {gray}parked{reset}={white}{parked}{reset}, {gray}close_notify{reset}={white}{close_notify}{reset}, {gray}readiness{reset}={white}{readiness}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            ulid = $self.session_ulid,
            req = $http_context.id,
            cluster = $http_context.cluster_id.as_deref().unwrap_or("-"),
            backend = $http_context.backend_id.as_deref().unwrap_or("-"),
            peer = $self.peer_address,
            position = $self.position,
            stream = $self.stream,
            requests = $self.requests,
            parked = $self.parked_on_buffer_pressure,
            close_notify = $self.close_notify_sent,
            readiness = $self.readiness,
        )
    }};
}

/// Module-level prefix for logs without a [`ConnectionH1`] in scope. Honours
/// the colored flag.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}MUX-H1{reset}\t >>>", open = open, reset = reset)
    }};
}

/// HTTP/1.1 connection handler within the mux layer.
///
/// Manages a single HTTP/1.1 connection (either frontend or backend),
/// handling request/response forwarding through kawa buffers. Supports
/// keep-alive, chunked transfer encoding, close-delimited responses,
/// and upgrade (e.g., WebSocket).
///
/// Byte-in / byte-out, like `ConnectionH2`: a pass answers the one socket
/// operation it needs (`H1ReadTarget`, `H1WriteTarget`, `H1EndStreamTarget`)
/// and is told what came of it. [`H1Shell`] owns the socket and performs
/// them.
pub struct ConnectionH1 {
    pub position: Position,
    pub readiness: Readiness,
    pub requests: usize,
    /// Peer address of this connection, captured once at construction from
    /// [`Transport::peer_addr`](crate::transport::Transport::peer_addr)
    /// and never re-read.
    ///
    /// This is the `peer=` slot every `log_context!` line carries, and the one
    /// its per-stream twin `log_context_stream!` fills. Both used to build it
    /// from `socket.socket_ref().peer_addr().ok()` — a live `getpeername(2)`
    /// that reached past the trait method added to stop exactly that.
    ///
    /// Both production handlers *prefer* a cached address and fall back to a
    /// live lookup when they hold none: `SessionTcpStream` and `FrontRustls`
    /// each answer `self.configured_peer.or_else(|| self.stream.peer_addr().ok())`
    /// (`socket.rs`). **That fallback arm is reachable** — the direct routes
    /// seed `configured_peer` from a best-effort `peer_addr().ok()` at accept,
    /// an `Option` precisely because that lookup can fail — it is pinned by its
    /// own tests, and nothing here licenses deleting it.
    ///
    /// The snapshot is at least as good on every path, which is the actual
    /// argument. It is taken while the connection is established, so wherever
    /// the fallback would have answered it answers here too; it then survives
    /// the peer's reset, where a later live lookup returns `ENOTCONN` and
    /// renders `peer=None` on exactly the error lines an operator reads during
    /// an incident. The divergence is one-directional — `Some` where `None`
    /// used to appear, never a different address.
    ///
    /// This is `ConnectionH2::peer_address`' shape, so an operator grepping a
    /// single session ULID reads the same `peer=` on the `MUX-H1` and `MUX-H2`
    /// lines of one connection.
    pub(super) peer_address: Option<std::net::SocketAddr>,
    /// Active stream index, or `None` when the connection has no assigned stream
    /// (initial client state before `start_stream`, or after `end_stream` detaches).
    pub stream: Option<GlobalStreamId>,
    /// Configured idle timeout for this connection. The core never arms a
    /// wheel entry itself: it publishes the next instant it wants to be called
    /// back at through `ConnectionH1::poll_timeout`, and the embedder — the
    /// `Mux` adapter — owns the `TimeoutContainer` that reflects it onto the
    /// real timer. See `LIFECYCLE.md` §7.7.
    pub timeout_duration: Duration,
    /// Next instant this connection wants `timeout()` called at, or `None`
    /// when it wants no timer at all.
    pub(super) timeout_deadline: Option<Instant>,
    /// Set when a read pass ends early because the kawa buffer was full.
    /// Edge-triggered epoll will not re-fire READABLE for data already in the
    /// kernel socket buffer, so the cross-readiness mechanism must re-arm it
    /// via `try_resume_reading` once the peer drains the buffer. The end of a
    /// request that its backend did not take whole frees it too, and re-arms it
    /// in the keep-alive arm of `handle_write`.
    pub parked_on_buffer_pressure: bool,
    /// The next read has no event behind it (`Connection::ask_for_a_read`,
    /// `crates/proto/src/protocol/mux/connection.rs`): it is no activity of the peer
    /// unless it brings bytes.
    pub(super) reads_without_event: bool,
    /// A write to the client failed (reset, broken pipe or another socket
    /// error): nothing more can be flushed to it, so the connection reports
    /// no pending write and the session closes instead of waiting to flush.
    pub write_failed: bool,
    /// True once we've asked rustls to emit TLS close_notify for this frontend.
    pub close_notify_sent: bool,
    /// Connection/session ULID propagated from the parent [`super::Mux`]. Used to
    /// stamp the session slot of the `[session req cluster backend]` log
    /// prefix emitted by the local `log_context!` macro.
    pub session_ulid: Ulid,
    /// True once this backend connection has served a stream that it picked
    /// up out of the H1 keep-alive pool, rather than on the fresh dial that
    /// created it.
    ///
    /// This is pingora's `client_reused` bit — the provenance the protocol
    /// layer cannot see but the retry decision needs.
    ///
    /// It does NOT prove what the peer did. An EOF with no response is
    /// indistinguishable at this layer from a stale pool socket, from an
    /// origin that half-closed after processing the request but before
    /// answering, and from one that crashed mid-request: `Self::handle_read`
    /// treats every `size == 0` alike, and an empty back buffer proves only
    /// that no response byte arrived. What this bit does is bound the window
    /// in which sozu is willing to re-issue: a connection that came out of the
    /// pool has been idle long enough for its peer to have closed it
    /// unobserved, a freshly dialled one has not. What makes re-issuing
    /// permissible at all is the idempotence gate (RFC 9110 §9.2.2) in
    /// `Stream::can_replay_on_fresh_upstream`; this bit only narrows when
    /// that permission is exercised, so only a reused connection arms
    /// request capture (sozu-proxy/sozu#1442). Always false on a
    /// `Position::Server` connection.
    pub reused_from_pool: bool,
    /// The listener's `request_timeout`, which a frontend connection is built
    /// with: how long the head of a request may take to arrive, and how long
    /// a lingering close may drain the rest of a request. Unused on a backend
    /// connection.
    pub(super) request_timeout: Duration,
    /// Lingering-close state of a frontend connection. See [`Linger`].
    pub(super) linger: Linger,
    /// The worker drains, and this frontend connection carries one more response
    /// at most: the next one to start announces the close
    /// (`Mux::announce_last_exchange`, `crates/proto/src/protocol/mux/mod.rs`).
    pub(super) closes_after_next: bool,
}

/// What [`ConnectionH1::poll_read_target`] wants its caller to do.
enum H1ReadTarget {
    /// The pass ends without a read: the connection carries no stream, or the
    /// buffer of its stream is full.
    Done(MuxResult),
    /// Read once into [`ConnectionH1::read_space`], which is never empty, and
    /// hand what came to [`ConnectionH1::handle_read`].
    Fill { stream_id: GlobalStreamId },
    /// The buffer is full of a response that nothing has parsed. Do not read,
    /// and tell [`ConnectionH1::handle_read`] that nothing came: it parses what
    /// is there.
    Parse { stream_id: GlobalStreamId },
}

/// What [`ConnectionH1::poll_write_target`] wants its caller to do.
enum H1WriteTarget {
    /// The pass ends without a write.
    Done(MuxResult),
    /// The stream has nothing to write, but the TLS layer may hold records:
    /// push them, then call [`ConnectionH1::handle_tls_flush`].
    FlushTls,
    /// Write what [`ConnectionH1::write_buffer`] holds prepared, then call
    /// [`ConnectionH1::handle_write`].
    ///
    /// `ended` says that the response has ended and that nothing of it is
    /// left to write: the pass goes on without a byte to send, because
    /// [`ConnectionH1::handle_write`] decides what the connection becomes.
    Transmit {
        stream_id: GlobalStreamId,
        ended: bool,
    },
}

/// What the write of an [`H1WriteTarget::Transmit`] did.
struct H1Written {
    /// What the socket took, already confirmed on the stream's `kawa`.
    size: usize,
    status: SocketResult,
    /// The stream had no byte to offer: the write only pushed TLS records.
    flush_only: bool,
    /// The TLS layer still holds records
    /// ([`SocketHandler::socket_wants_write`], read after the write).
    tls_wants_write: bool,
}

/// How [`ConnectionH1::handle_read`] and [`ConnectionH1::handle_write`] end
/// their pass.
enum H1StepTarget {
    Done(MuxResult),
    /// The client connection closes, for this reason, once the TLS layer has
    /// nothing left to push: [`H1Shell::defer_close_for_tls_flush`].
    Close(&'static str),
}

/// What [`ConnectionH1::end_stream`] wants its caller to do.
#[derive(Debug, PartialEq, Eq)]
enum H1EndStreamTarget {
    Done,
    /// The exchange of a backend connection is complete and its buffer holds
    /// nothing more. Ask the socket what came later
    /// ([`H1Shell::probe_unsolicited_input`]), then call
    /// [`ConnectionH1::end_exchange`].
    Probe,
}

/// What the socket of an H1 backend connection holds while no request is
/// outstanding on it: its response is complete, or it is idle in the
/// keep-alive pool.
///
/// RFC 9112 §9.2 is the rule this answers: "If a client receives data on a
/// connection that doesn't have outstanding requests, the client MUST NOT
/// consider that data to be a valid response; the client SHOULD close the
/// connection, since message delimitation is now ambiguous". HTTP/1.1
/// matches a response to its request by position alone, so bytes left unread
/// on a pooled connection become the answer to the next request written to
/// it, and every later response on that connection answers the request
/// before its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UnsolicitedInput {
    /// Nothing is waiting: the connection may be pooled, or stay pooled.
    Nothing,
    /// The backend sent bytes that no request asked for.
    Bytes,
    /// The backend sent a `408 Request Timeout` status line that no request
    /// asked for: the notice some servers write on a connection they time
    /// out, just before they close it. The connection is closed like any
    /// other that received bytes, but the notice is the backend's ordinary
    /// way out, so it is neither counted nor logged above `debug!`.
    IdleTimeout,
    /// The backend closed the connection, or its socket failed.
    Closed,
}

/// The bytes a status line needs before its status code can be read:
/// `HTTP/1.x 408`. [`H1Shell::probe_unsolicited_input`] peeks that many.
const STATUS_CODE_PREFIX_LEN: usize = 12;

/// Whether `input` starts with the status line of a `408 Request Timeout`
/// response: `HTTP/1.`, one digit, a space, `408`.
///
/// A server that times an idle connection out may say so before it closes
/// it, with a response no request asked for. RFC 9110 §15.5.9 has the
/// client side of it: "If the current connection is not usable (e.g., as it
/// would be in HTTP/1.1 because request delimitation is lost), a new
/// connection will be used". The notice and the FIN behind it reach the
/// poller in one report or in two, so without this a backend that does
/// nothing wrong would be counted as writing out of turn on some of its
/// closes and not on others. Go's `net/http` (`is408Message`) and Envoy
/// (`CodecClient::onData`) make the same exception.
///
/// A prefix shorter than the twelve bytes is not recognised: the caller
/// peeks once, and a status line cut by a segment boundary before its code
/// is rare enough to be counted with the rest.
fn is_request_timeout_status_line(input: &[u8]) -> bool {
    let recognised = input.len() >= STATUS_CODE_PREFIX_LEN
        && input.starts_with(b"HTTP/1.")
        && input[7].is_ascii_digit()
        && &input[8..STATUS_CODE_PREFIX_LEN] == b" 408";
    // Pair: what is recognised carries the code at its fixed offset, and a
    // prefix too short to hold a code is never recognised.
    debug_assert!(
        !recognised || input[9..STATUS_CODE_PREFIX_LEN] == *b"408",
        "a recognised status line must carry the 408 code"
    );
    debug_assert!(
        recognised || input.len() < STATUS_CODE_PREFIX_LEN || !input.starts_with(b"HTTP/1.1 408"),
        "a complete `HTTP/1.1 408` prefix must be recognised"
    );
    recognised
}

/// Count one H1 backend connection dropped because its backend sent bytes
/// that no request asked for, against the backend that sent them.
fn count_unsolicited_backend_data(position: &Position) {
    if let Position::Client(cluster_id, backend, _) = position {
        incr!(
            names::backend::UNSOLICITED_DATA,
            Some(cluster_id),
            Some(&backend.backend_id),
            backend.metric_incarnation()
        );
    }
}

#[cfg(test)]
thread_local! {
    static UNSOLICITED_PROBES: Cell<usize> = const { Cell::new(0) };
}

/// `recv(MSG_PEEK)` calls the calling thread has made through
/// `H1Shell::probe_unsolicited_input` so far. Lets a test pin that a
/// connection with no input edge recorded is pooled without a system call.
#[cfg(test)]
pub(super) fn unsolicited_probes() -> usize {
    UNSOLICITED_PROBES.with(Cell::get)
}

impl std::fmt::Debug for ConnectionH1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionH1")
            .field("position", &self.position)
            .field("readiness", &self.readiness)
            .field("peer_address", &self.peer_address)
            .field("stream", &self.stream)
            .field("reused_from_pool", &self.reused_from_pool)
            .finish()
    }
}

impl ConnectionH1 {
    /// A connection with no byte exchanged yet. A frontend one is attached to
    /// the first stream of its session; a backend one waits for
    /// [`Self::start_stream`].
    fn new(
        session_ulid: Ulid,
        peer_address: Option<std::net::SocketAddr>,
        position: Position,
        timeout_duration: Duration,
        readiness_interest: Ready,
        now: Instant,
    ) -> Self {
        let is_server = position.is_server();
        ConnectionH1 {
            position,
            readiness: Readiness {
                interest: readiness_interest,
                event: Ready::EMPTY,
            },
            requests: 0,
            peer_address,
            stream: is_server.then_some(0),
            timeout_duration,
            timeout_deadline: now.checked_add(timeout_duration),
            parked_on_buffer_pressure: false,
            reads_without_event: false,
            write_failed: false,
            close_notify_sent: false,
            session_ulid,
            reused_from_pool: false,
            // A frontend is built with the listener's request timeout.
            request_timeout: if is_server {
                timeout_duration
            } else {
                Duration::ZERO
            },
            linger: Linger::Off,
            closes_after_next: false,
        }
    }

    /// The next instant this connection wants its embedder to call `timeout()`
    /// at, or `None` for "no timer". The adapter reflects this onto the real
    /// wheel; nothing here touches `crate::timer`.
    pub(super) fn poll_timeout(&self) -> Option<Instant> {
        self.timeout_deadline
    }

    /// Push the deadline one full [`Self::timeout_duration`] out from `now`.
    /// Replaces the old `TimeoutContainer::reset()` at the same call sites.
    ///
    /// A no-op while lingering: the linger deadline bounds the whole drain,
    /// and every caller — `readable`, `writable`, `Mux::timeout_inner`'s
    /// re-arm after a write pass that may itself have started the linger —
    /// must leave it in place.
    pub(super) fn arm_timeout(&mut self, now: Instant) {
        if self.is_lingering() {
            return;
        }
        self.timeout_deadline = now.checked_add(self.timeout_duration);
    }

    /// Give a request that starts behind another one on this connection
    /// [`Self::request_timeout`] for its head to arrive whole. None of its
    /// bytes moves that deadline afterwards (LIFECYCLE invariant 35).
    fn arm_head_timeout(&mut self, now: Instant) {
        debug_assert!(
            self.position.is_server() && self.requests > 0,
            "the head of a first request keeps the deadline its connection was built with"
        );
        debug_assert!(
            !self.is_lingering(),
            "a lingering close waits for no request"
        );
        self.timeout_deadline = now.checked_add(self.request_timeout);
    }

    /// Ask for no timer at all. Replaces `TimeoutContainer::cancel()`.
    pub(super) fn clear_timeout(&mut self) {
        self.timeout_deadline = None;
    }

    /// Adopt a new configured duration and re-arm from `now`.
    ///
    /// Mirrors `TimeoutContainer::set_duration`, which likewise cancelled and
    /// re-armed rather than keeping the old deadline. It re-arms
    /// unconditionally: the old method re-armed whenever the container had ever
    /// held a token, which every live connection has.
    pub(super) fn set_timeout_duration(&mut self, duration: Duration, now: Instant) {
        self.timeout_duration = duration;
        self.arm_timeout(now);
    }

    /// Whether the connection is draining the rest of a request after its
    /// response (see [`Linger`]).
    pub(super) fn is_lingering(&self) -> bool {
        matches!(self.linger, Linger::Draining { .. })
    }

    /// Drop the trailer block of a Content-Length-framed message before it
    /// is written to this H1 peer, and return whether one was dropped.
    ///
    /// `kawa::h1::framing::drop_length_framed_trailers` does it, and says why.
    /// `pkawa::handle_trailer` queues an H2 trailer block for every peer, so an
    /// H2 peer still receives it.
    fn drop_length_framed_trailers(kawa: &mut super::GenericHttpStream) -> bool {
        let dropped = framing::drop_length_framed_trailers(kawa);
        if dropped {
            warn!(
                "{} trailers of a Content-Length-framed message dropped towards an H1 peer \
                 (RFC 9112 §7.1); omit Content-Length to have them forwarded",
                log_module_context!()
            );
            incr!(names::h2::TRAILERS_DROPPED_CONTENT_LENGTH);
        }
        dropped
    }

    /// Whether the response on this stream has no body by definition: a
    /// response to HEAD (RFC 9110 §9.3.2) or a 204 or 304 (RFC 9110 §15.3.5,
    /// §15.4.5). Its H1 message ends with the header section whatever its
    /// framing fields say (RFC 9112 §6.3 rule 1).
    fn response_has_no_body(context: &crate::protocol::kawa_h1::editor::HttpContext) -> bool {
        context.method == Some(crate::protocol::kawa_h1::parser::Method::Head)
            || matches!(context.status, Some(204 | 304))
    }

    /// Strip the end-of-body framing and the trailer block of a response
    /// that has no body by definition (`response_has_no_body`) before it is
    /// written to this H1 client, and return whether a trailer block was
    /// dropped.
    ///
    /// `kawa::h1::framing::drop_bodiless_response_framing` does it, and says
    /// why. `pkawa::handle_header` gives such a response of an H2 backend no
    /// chunked framing, and leaves it open until the end of its stream. DATA
    /// carrying a payload on it never reaches this queue:
    /// `ConnectionH2::handle_data_frame` resets the backend stream of a 204 or
    /// a 304 and discards the payload of a response to HEAD first (RFC 9110
    /// §6.4.1). `drop_length_framed_trailers` runs before and keeps counting a
    /// `Content-Length`-framed trailer block.
    fn drop_bodiless_response_framing(kawa: &mut super::GenericHttpStream) -> bool {
        let dropped_trailers = framing::drop_bodiless_response_framing(kawa);
        if dropped_trailers {
            warn!(
                "{} trailers of a response without a body dropped towards an H1 client \
                 (RFC 9112 §6.3)",
                log_module_context!()
            );
            incr!(names::h2::TRAILERS_DROPPED_NO_BODY);
        }
        dropped_trailers
    }

    /// Take out of a response what a client that speaks HTTP/1.0 does not know,
    /// before it is written: the head of an interim response, which a server
    /// MUST NOT send it (RFC 9110 §15.2), and the chunked coding, which
    /// `kawa::h1::framing::drop_chunked_framing` takes out and says why.
    ///
    /// The pass goes on as if the interim head had left, so
    /// [`Self::handle_write`] asks the backend for what follows it. Behind a
    /// response that loses its chunks the connection closes:
    /// `HttpContext::on_response_headers`
    /// (`crates/proto/src/protocol/kawa_h1/editor.rs`) keeps it only when the
    /// client can tell where the response ends.
    fn fit_http10_client(kawa: &mut super::GenericHttpStream) {
        if holds_interim_head(kawa) {
            debug_assert!(
                kawa.out.is_empty(),
                "no interim head is ever prepared for an HTTP/1.0 client"
            );
            kawa.blocks.clear();
            // Its status stays, as behind a head that is written, and nothing
            // of it holds the storage any more.
            kawa.detached.status_line.pop();
        } else {
            framing::drop_chunked_framing(kawa);
        }
    }

    /// End a response body at the backend's EOF.
    ///
    /// `kawa::h1::framing::end_at_close` tells a body that the close delimits
    /// from a truncated one, which it demotes to `ParsingPhase::Error`: the H2
    /// converter then emits RST_STREAM(InternalError) and the H1 frontend
    /// closes the connection, rather than a silent end of message over a
    /// truncated body.
    fn terminate_close_delimited(kawa: &mut super::GenericHttpStream, stream_id: GlobalStreamId) {
        // kawa moves a `Content-Length` body to Terminated once its last
        // byte is parsed, so a `Length` body still in its body phase is
        // missing bytes: `expects` counts them.
        debug_assert!(
            !matches!(kawa.body_size, kawa::BodySize::Length(_)) || kawa.expects > 0,
            "a Content-Length body still in its body phase must be missing bytes"
        );
        if framing::end_at_close(kawa) {
            debug!(
                "{} H1 close-delimited EOF on stream {}: terminating body",
                log_module_context!(),
                stream_id
            );
        } else {
            warn!(
                "{} H1 backend closed before the end of a {:?} response on stream {}: emitting RST_STREAM",
                log_module_context!(),
                kawa.body_size,
                stream_id
            );
            incr!(names::h1::BACKEND_EOF_BEFORE_MESSAGE_COMPLETE);
        }
        // Post: the converter ends the stream, with END_STREAM on the last
        // frame of a whole body or with RST_STREAM.
        debug_assert!(
            kawa.is_terminated() || kawa.is_error(),
            "a response whose backend closed has an end"
        );
    }

    /// End a response whose backend connection broke: the backend reset it, or
    /// it is lost without an EOF. No body ends there, whatever its framing
    /// (RFC 9112 §8), so this one ends as [`Self::terminate_close_delimited`]
    /// ends a truncated body.
    fn cut_response(kawa: &mut super::GenericHttpStream, stream_id: GlobalStreamId) {
        framing::cut(kawa);
        warn!(
            "{} H1 backend lost in the middle of a {:?} response on stream {}: emitting RST_STREAM",
            log_module_context!(),
            kawa.body_size,
            stream_id
        );
        incr!(names::h1::BACKEND_EOF_BEFORE_MESSAGE_COMPLETE);
    }

    /// Whether this client has nothing left to send for the request in flight,
    /// which is whole, or refused: what it sends now starts its next one.
    fn reads_ahead(&self, stream: &super::Stream) -> bool {
        self.position.is_server() && (stream.front.is_terminated() || stream.front.is_error())
    }

    /// Whether this client still owes the head of a request, or the end of one.
    ///
    /// That head has one deadline, which none of its bytes moves: a client
    /// sending one now and then would hold the connection for as long as it
    /// likes. The deadline of a first head runs since the connection started,
    /// that of a later one starts with its first byte
    /// ([`Self::arm_head_timeout`], LIFECYCLE invariant 35).
    fn awaits_head(&self, stream: &super::Stream) -> bool {
        self.position.is_server() && !self.reads_ahead(stream) && !stream.front.is_main_phase()
    }

    /// The first half of a read pass: whether there is a stream to read for,
    /// and room for it.
    fn poll_read_target<L>(&mut self, context: &mut Context<L>) -> H1ReadTarget
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        let Some(stream_id) = self.stream else {
            error!(
                "{} readable() called on H1 connection with no active stream",
                log_context!(self)
            );
            return H1ReadTarget::Done(MuxResult::Continue);
        };
        // A client whose request is whole, or refused, owes nothing more:
        // what it sends then starts its next one, and waits in the buffer. It
        // says nothing of the request in flight. The client may have stopped
        // reading its response and the backend may never answer, so it moves
        // the deadline of neither (LIFECYCLE invariant 34).
        let stream = &context.streams[stream_id];
        let has_event = !std::mem::take(&mut self.reads_without_event);
        if self.reads_ahead(stream) {
            self.readiness.interest.remove(Ready::READABLE);
        } else if has_event && !self.awaits_head(stream) {
            self.arm_timeout(context.now);
        }
        let stream = &mut context.streams[stream_id];
        // An answered request that has no start left is logged already: over TLS,
        // its connection still waits for `close_notify` to leave. What comes is
        // the rest of it, and `Mux::log_and_recycle_open_streams`
        // (`crates/proto/src/protocol/mux/mod.rs`) would log it again.
        if stream.metrics.start.is_none() && stream.state == StreamState::Idle {
            stream.metrics.mark_request_start();
        }
        let kawa = stream.split(&self.position).rbuffer;

        // The front of the buffer can hold what has already left: an interim
        // head, the previous request of the connection, or the body whose
        // trailers follow. If the rest is a head or trailers that are not
        // whole yet, no write reclaims that room: do it here, or the read
        // parks below for good and their end is never parsed.
        kawa.make_room();

        // If the buffer has no space, don't attempt a read — socket_read with
        // an empty buffer returns (0, Continue) which is indistinguishable from
        // a real EOF. Remove READABLE from the event so the inner loop doesn't
        // spin; `try_resume_reading` will re-arm it once the peer drains the
        // buffer (edge-triggered epoll won't re-fire for data already in the
        // kernel socket buffer).
        if kawa.storage.available_space() == 0 {
            self.readiness.event.remove(Ready::READABLE);
            self.parked_on_buffer_pressure = true;
            // Pair the park flag with the cleared READABLE event: only
            // `try_resume_reading` may re-arm it once the peer drains space,
            // `handle_read` once the parser has made some, or `handle_write`
            // once the request that filled the buffer is over.
            debug_assert!(
                self.parked_on_buffer_pressure && !self.readiness.event.is_readable(),
                "parking on buffer pressure must clear the READABLE event"
            );
            // What a backend sends behind an interim head waits in the buffer
            // for that head to leave, and is read into the room of what left of
            // it. It may fill the buffer from its very start then: no write
            // makes room until it is parsed, and no read is left to have it
            // parsed.
            if self.position.is_client() && kawa.is_initial() {
                return H1ReadTarget::Parse { stream_id };
            }
            return H1ReadTarget::Done(MuxResult::Continue);
        }

        self.parked_on_buffer_pressure = false;
        // Post: the caller never reads into a full buffer (that path returned
        // above): `socket_read` requires a non-empty target slice.
        debug_assert!(
            kawa.storage.available_space() > 0,
            "socket_read must target a buffer with free space"
        );
        H1ReadTarget::Fill { stream_id }
    }

    /// The landing zone an [`H1ReadTarget::Fill`] names.
    fn read_space<'a, L>(
        &self,
        context: &'a mut Context<L>,
        stream_id: GlobalStreamId,
    ) -> &'a mut [u8]
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        let stream = &mut context.streams[stream_id];
        stream.split(&self.position).rbuffer.storage.space()
    }

    /// The second half of a read pass: `size` bytes landed in
    /// [`Self::read_space`], and the socket answered `status`. `reset` tells
    /// the two ends that [`SocketResult::Closed`] stands for apart
    /// (`Transport::was_reset`, `crates/proto/src/transport.rs`).
    fn handle_read<E, L>(
        &mut self,
        context: &mut Context<L>,
        mut endpoint: E,
        stream_id: GlobalStreamId,
        size: usize,
        status: SocketResult,
        reset: bool,
    ) -> H1StepTarget
    where
        E: Endpoint,
        L: ListenerHandler + L7ListenerHandler,
    {
        let stream = &mut context.streams[stream_id];
        let ahead = self.reads_ahead(stream);
        // Read before the bytes land in the storage: a byte that comes to a
        // connection between two requests starts the head of the next one.
        let awaits_head = self.awaits_head(stream);
        let between_requests = awaits_head
            && self.requests > 0
            && stream.front.is_initial()
            && stream.front.storage.unparsed_data().is_empty();
        // The answer registry this request captured when it arrived, not the
        // one a reload may have installed since.
        let answers_rc = stream.answers.clone();
        // Read before `split` borrows the stream: the relink guard below
        // needs it while `parts` is alive.
        let answered = stream.state == StreamState::Unlinked;
        let parts = stream.split(&self.position);
        let kawa = parts.rbuffer;
        let space_before = kawa.storage.available_space();
        // A read cannot deliver more bytes than the buffer had room for.
        // `debug_assert!` only — `size` is socket-derived, never trusted to
        // panic, but a violation here is a SocketHandler contract bug.
        debug_assert!(
            size <= space_before,
            "socket_read returned more bytes than the buffer could hold"
        );
        context.debug.push(DebugEvent::StreamEvent(0, size));
        if size > 0 && self.position.is_client() {
            // The upstream answered, so this attempt is past the replay
            // boundary (`Stream::can_replay_on_fresh_upstream`) whatever the
            // bytes turn out to parse as. Drop the captured request now
            // instead of carrying it to the end of the response.
            *parts.retry_buffer = None;
        }
        kawa.storage.fill(size);
        debug_assert_eq!(
            kawa.storage.available_space(),
            space_before - size,
            "fill must consume exactly `size` bytes of free space"
        );
        if between_requests && size > 0 {
            self.arm_head_timeout(context.now);
        } else if size > 0 && !ahead && !awaits_head {
            self.arm_timeout(context.now);
        }
        crate::protocol::mux::h2::record_metric(self.position.bytes_in_event(size));
        self.position.count_bytes_in(parts.metrics, size);
        // A client whose read failed is gone, whatever came before it: the
        // socket broke, or TLS did, on a record that does not open or on a
        // fatal alert, and carries nothing more in either direction (RFC 8446
        // §6.2). ERROR records it (`Mux::client_is_gone`).
        if status == SocketResult::Error && self.position.is_server() {
            self.readiness.event.insert(Ready::ERROR);
            return H1StepTarget::Done(MuxResult::CloseSession);
        }
        // A backend read that met the EOF records it as HUP, with or without
        // bytes (sozu-proxy/sozu#1603). `Closed` from a backend socket means
        // `read(2)` returned 0 or the connection was reset: the fact
        // `Ready::from(&mio::event::Event)` (`crates/command/src/ready.rs`) reports
        // as HUP from `is_read_closed()`, and whose edge the kernel has
        // already queued. With HUP recorded, the dead-backend check of
        // `Mux::ready_inner` closes this connection on the pass's next inner
        // iteration, after the bytes read here were parsed below. Since
        // sozu-proxy/sozu#1606 a read stops on a short read, so the last bytes
        // and the EOF no longer come back from one `recv`: the EOF is read by
        // a later `readable`, in the same pass when the edge already carried
        // HUP, one `epoll_wait` round later when the FIN landed after that
        // `epoll_wait` returned (HAProxy's trade, `src/raw_sock.c`).
        //
        // Backends only. The HUP of a client comes from the kernel, or from
        // `record_close_notify` (`shared.rs`) when it ended with a TLS
        // `close_notify`, of which the kernel says nothing.
        if status == SocketResult::Closed && self.position.is_client() {
            self.readiness.event.insert(Ready::HUP);
        }
        // A backend buffer can hold bytes no socket event will announce: a
        // backend that writes an interim 1xx and what follows it (another
        // 1xx, the final response) at once leaves the rest unparsed when the
        // interim is forwarded and cleared (`kawa::Kawa::clear` keeps the
        // storage). The writable arms that clear it re-arm this read with
        // `Readiness::signal_pending_read`, and those bytes are parsed here
        // even though the socket has nothing new. A frontend buffer is left
        // alone: its leftover bytes are pipelined requests, which wait for
        // the response in flight.
        let buffered_response =
            self.position.is_client() && !kawa.storage.unparsed_data().is_empty();
        if update_readiness_after_read(size, status, &mut self.readiness) && !buffered_response {
            // size=0: the socket returned EOF (Closed) or WouldBlock.
            // For a close-delimited backend response (no Content-Length, no
            // chunked), a graceful EOF IS the end-of-body signal. Terminate
            // the kawa so the H2 converter emits DATA with END_STREAM. A
            // reset reads as Closed too, and cuts the body.
            // SocketResult::Error (a timeout, an unreachable host) does not
            // end the body here: the sweep of the dead backend ends the
            // stream, and the `CloseDelimited` arm of
            // `ConnectionH1::end_stream` (`crates/proto/src/protocol/mux/h1.rs`) or
            // `ConnectionH2::end_stream` (`crates/proto/src/protocol/mux/h2.rs`)
            // cuts it.
            if status == SocketResult::Closed
                && self.position.is_client()
                && kawa.is_main_phase()
                && !kawa.is_terminated()
                && !parts.context.keep_alive_backend
            {
                if reset {
                    Self::cut_response(kawa, stream_id);
                } else {
                    Self::terminate_close_delimited(kawa, stream_id);
                }
                self.timeout_deadline = None;
                self.readiness.interest.remove(Ready::READABLE);
                // The EOF ended the body: the backend answered in full.
                if kawa.is_terminated()
                    && let Position::Client(_, backend, _) = &self.position
                {
                    backend.observe_into(
                        &mut context.backend_deltas,
                        Observation::ResponseComplete,
                        context.now,
                    );
                }
                if let StreamState::Linked(token) = stream.state {
                    // Signal pending write alongside the WRITABLE interest flip:
                    // edge-triggered epoll won't re-fire for bytes we just queued
                    // onto the peer — the synthetic event is the only wake path.
                    let peer = endpoint.readiness_mut(token);
                    peer.arm_writable();
                }
            }
            return H1StepTarget::Done(MuxResult::Continue);
        }
        if ahead {
            return H1StepTarget::Done(MuxResult::Continue);
        }

        let was_main_phase = kawa.is_main_phase();
        let was_terminated = kawa.is_terminated();
        let blocks_before_parse = kawa.blocks.len();
        let unparsed = kawa.storage.unparsed_data().len();
        kawa::h1::parse(kawa, parts.context);
        // The challenge of a backend can tie its connection as the credentials do.
        self.position.keep_for_client(parts.context, parts.wbuffer);
        // This read met the end alone, and the parse got something out of the
        // bytes that waited for an interim head to leave: the client has yet to
        // be offered it. The dead-backend sweep of `Mux::ready_inner` comes
        // before the write to the client and would cut the response there, its
        // head included. The end is left to the next pass, which reads it again,
        // as it is behind a short read (`update_readiness_after_read`,
        // `crates/proto/src/protocol/mux/mod.rs`). Each such pass parses some of
        // these bytes, so they cannot spin.
        let end_waits = buffered_response
            && size == 0
            && status == SocketResult::Closed
            && kawa.storage.unparsed_data().len() < unparsed;
        // kawa has no trailer callback: drop spoofed forwarding fields and
        // the fields RFC 9110 §6.5.1 keeps out of trailers from a chunked
        // request's trailer section here, and reject one with too many fields
        // (sozu-proxy/sozu#1689, sozu-proxy/sozu#1701). A trailer section over
        // the limit marks `kawa` in error, which the branch below answers. A
        // backend response is a `Kind::Response` and is left untouched.
        parts
            .context
            .filter_request_trailers(kawa, blocks_before_parse);
        // The answer that a request already has ends its connection.
        if !answered {
            refuse_head_over_buffer(kawa);
        }
        // A pass that found no room to read ([`H1ReadTarget::Parse`]) can end with
        // some: the parser keeps nothing of the `HTTP/1.1 ` in front of a head. The
        // rest of that head is still in the socket, and no write comes to resume
        // the read.
        if self.parked_on_buffer_pressure && kawa.storage.available_space() > 0 {
            self.readiness.signal_pending_read();
        }
        if kawa.is_error() {
            let over_buffer = is_head_over_buffer(kawa);
            match self.position {
                Position::Client(..) => {
                    incr!(names::http::BACKEND_PARSE_ERRORS);
                    let StreamState::Linked(token) = stream.state else {
                        error!(
                            "{} client stream in error is not in Linked state",
                            log_context!(self)
                        );
                        return H1StepTarget::Done(MuxResult::CloseSession);
                    };
                    // This connection ends its own stream through the
                    // inherent `end_stream`, not through
                    // `Connection::end_stream`, which is the one that records
                    // the `StreamsEnded(1)` pairing the `StreamsStarted(1)` of
                    // `Connection::start_stream`. The inherent method empties
                    // the reverse index that the dead-backend sweep and
                    // `Mux::close_backend_connections` count their
                    // `StreamsEnded` from, so the release is recorded here, the
                    // way `ConnectionH2` does where it retires a stream without
                    // that wrapper (LIFECYCLE invariant 14).
                    if let Position::Client(_, backend, BackendStatus::Connected) = &self.position {
                        context.record_unanswered(backend, stream_id, true);
                        context.record_backend_delta(backend, BackendChange::StreamsEnded(1));
                    }
                    let target = self.end_stream(stream_id, context);
                    // Only a complete response lets the connection back into
                    // the pool, which is what a probe decides.
                    debug_assert_eq!(
                        target,
                        H1EndStreamTarget::Done,
                        "a response in error leaves nothing to probe"
                    );
                    endpoint.end_stream(token, stream_id, context);
                }
                // The timeout answered this request before its head was whole.
                // What is wrong with the rest changes nothing: the page goes
                // out, and the linger behind it drops what still comes.
                Position::Server if answered => {
                    return H1StepTarget::Done(MuxResult::Continue);
                }
                Position::Server if stream.back.consumed => {
                    // The response already started on the wire — a backend
                    // may answer early and stream its body while the client
                    // is still uploading. A 400 now would land inside that
                    // body as a second, complete response, which the client
                    // reads as part of the first. The response is cut
                    // instead: nothing more is written, and the connection
                    // closes for writing, so the client sees a truncated
                    // message (RFC 9112 §8), never a spliced one.
                    incr!(names::http::FRONTEND_PARSE_ERRORS);
                    warn!(
                        "{} H1 request rejected after its response started: closing",
                        log_context!(self)
                    );
                    // The backend holds part of the rejected request: end its
                    // stream so an H1 connection closes, never pooled even
                    // when its response is complete (sozu-proxy/sozu#1716).
                    // The client connection closes below whatever this flag
                    // says, so clearing it only reaches the backend.
                    if let StreamState::Linked(token) = stream.state {
                        stream.context.keep_alive_backend = false;
                        endpoint.end_stream(token, stream_id, context);
                    }
                    let stream = &mut context.streams[stream_id];
                    forcefully_terminate_answer(
                        stream,
                        &mut self.readiness,
                        H2Error::InternalError,
                    );
                    debug_assert!(
                        stream.back.is_error() && stream.back.out.is_empty(),
                        "a response already started is cut, not replaced"
                    );
                    return H1StepTarget::Close("request-error-mid-response");
                }
                Position::Server => {
                    incr!(names::http::FRONTEND_PARSE_ERRORS);
                    // A request rejected after its stream was linked, such
                    // as a trailer section over `h2_max_header_fields` read
                    // after the head and body were forwarded, left part of
                    // itself on the backend. End the backend stream before
                    // the answer replaces the response, so the connection
                    // closes and leaves the reverse index, instead of
                    // holding a cut request attached to this stream slot
                    // (sozu-proxy/sozu#1716). The response is cleared first
                    // because a complete one would return an H1 connection
                    // to the keep-alive pool; the 400 replaces it anyway. An
                    // H2 backend only resets this stream. The client
                    // connection closes once the answer is flushed: the
                    // request was never received whole (sozu-proxy/sozu#1721).
                    if let StreamState::Linked(token) = stream.state {
                        stream.back.clear();
                        endpoint.end_stream(token, stream_id, context);
                    }
                    let stream = &mut context.streams[stream_id];
                    let status = if over_buffer { 413 } else { 400 };
                    let answers = answers_rc.borrow();
                    set_default_answer(stream, &mut self.readiness, status, &answers);
                }
            }
            return H1StepTarget::Done(MuxResult::Continue);
        }
        if end_waits {
            self.readiness.event.insert(Ready::READABLE);
        }
        // Capture borrow-sensitive values after parsing but before the 1xx block
        // accesses stream.state (which ends the split borrow from `parts`).
        let is_keep_alive_backend = parts.context.keep_alive_backend;
        let is_body_phase_after_parse = kawa.is_main_phase();

        // 1xx informational responses (every 1xx, RFC 9110 §15.2): the H1
        // parser treats them as complete (Terminated + end_stream=true), but for
        // H2 frontends they must be forwarded WITHOUT END_STREAM so the real
        // response can follow on the same stream. Also keep READABLE interest
        // so the backend can send the final response.
        let is_1xx_backend = if self.position.is_client() {
            if let kawa::StatusLine::Response { code, .. } = &kawa.detached.status_line {
                if (100..200).contains(code) {
                    debug!(
                        "{} H1 backend: received {} informational response",
                        log_context!(self),
                        code
                    );
                    for block in &mut kawa.blocks {
                        if let kawa::Block::Flags(flags) = block {
                            flags.end_stream = false;
                            flags.end_body = false;
                        }
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if kawa.is_terminated() && !is_1xx_backend {
            self.timeout_deadline = None;
            self.readiness.interest.remove(Ready::READABLE);
            // Passive layer-4 detection: this parse read the backend's
            // response to its end.
            if !was_terminated && let Position::Client(_, backend, _) = &self.position {
                backend.observe_into(
                    &mut context.backend_deltas,
                    Observation::ResponseComplete,
                    context.now,
                );
            }
        }
        if kawa.is_main_phase() {
            if !was_main_phase && self.position.is_client() {
                // The backend's response headers have just finished parsing:
                // the client twin of the `is_server()` branch below, on the
                // same header -> body edge. This is the whole of
                // `backend_header_time`'s H1 arming — nginx's
                // `$upstream_header_time` (sozu-proxy/sozu#426).
                //
                // Unconditional, including on a 1xx: every interim response
                // (100-Continue, 102-199) clears the back buffer in
                // `ConnectionH1::handle_write`, so the FINAL response re-enters
                // this edge and overwrites, which is the response
                // `SessionMetrics::backend_stop` also anchors on. A 101 has no
                // successor and correctly keeps its own instant.
                parts.metrics.backend_headers_received();
                // Passive layer-7 detection: the backend's final status, on
                // the same edge. An interim 1xx says nothing about the
                // request; the final response re-enters this edge.
                if let (Position::Client(_, backend, _), kawa::StatusLine::Response { code, .. }) =
                    (&self.position, &kawa.detached.status_line)
                {
                    if !(100..200).contains(code) {
                        backend.observe_into(
                            &mut context.backend_deltas,
                            Observation::ResponseStatus(*code),
                            context.now,
                        );
                    }
                    backend.time_answer_into(
                        &mut context.backend_deltas,
                        parts.awaited,
                        *code,
                        context.now,
                    );
                }
            }
            // A request already answered is never linked. `Mux::timeout_inner`
            // (`crates/proto/src/protocol/mux/mod.rs`) answers 408 on an `Idle` stream
            // whose head was incomplete and leaves it `Unlinked`; the rest of
            // that head may still arrive, and is drained by the linger after
            // the answer (`H1Shell::start_linger`), never forwarded.
            if !was_main_phase && self.position.is_server() && !answered {
                if parts.context.method.is_none()
                    || parts.context.authority.is_none()
                    || parts.context.path.is_none()
                {
                    if let kawa::StatusLine::Request {
                        version: kawa::Version::V10,
                        ..
                    } = kawa.detached.status_line
                    {
                        error!(
                            "{} Unexpected malformed request: HTTP/1.0 from {:?} with {:?} {:?} {:?}",
                            log_context!(self),
                            parts.context.session_address,
                            parts.context.method,
                            parts.context.authority,
                            parts.context.path
                        );
                    } else {
                        // One bounded line through the logger. A dump of the
                        // parsed message on the standard output would bypass
                        // the log level and the log target, grow with the
                        // request, and stop the worker when that write fails.
                        error!(
                            "{} Unexpected malformed request: method={} authority={} path={}",
                            log_context!(self),
                            parts.context.method.is_some(),
                            parts.context.authority.is_some(),
                            parts.context.path.is_some()
                        );
                    }
                    let answers = answers_rc.borrow();
                    set_default_answer(stream, &mut self.readiness, 400, &answers);
                    return H1StepTarget::Done(MuxResult::Continue);
                }
                // First-seen request on this (server) connection: the keep-alive
                // request counter advances by exactly one and the matching
                // `http.active_requests` gauge `+1` is paired with flipping
                // `request_counted` true (the `generate_access_log` `-1` is
                // gated on that flag, so they must stay balanced).
                let requests_before = self.requests;
                let links_before = context.pending_links.len();
                self.requests += 1;
                debug_assert_eq!(
                    self.requests,
                    requests_before + 1,
                    "server keep-alive request counter must advance by exactly one"
                );
                trace!("{} REQUESTS: {}", log_context!(self), self.requests);
                incr!(names::http::REQUESTS);
                gauge_add!(names::http::ACTIVE_REQUESTS, 1);
                parts.metrics.service_start();
                // Set request_counted after the last use of `parts` to satisfy the borrow checker
                stream.request_counted = true;
                stream.state = StreamState::Link;
                // An H1 frontend has one request in flight, so its session
                // never queues more than one link: size the queue for exactly
                // that on first use instead of four (#1610).
                if context.pending_links.capacity() == 0 {
                    context.pending_links.reserve_exact(1);
                }
                context.pending_links.push_back(stream_id);
                // Post: the stream is queued for backend linking exactly once
                // and is now in the Link state the ready loop expects.
                debug_assert!(
                    stream.request_counted,
                    "request_counted must be set when the active-requests gauge is incremented"
                );
                debug_assert_eq!(
                    stream.state,
                    StreamState::Link,
                    "a first-seen request must transition the stream to Link"
                );
                debug_assert_eq!(
                    context.pending_links.len(),
                    links_before + 1,
                    "a first-seen request must enqueue exactly one pending link"
                );
            }
            if let StreamState::Linked(token) = stream.state {
                // Signal pending write alongside the WRITABLE interest flip: the
                // bytes we just parsed live in sozu's buffers, not the kernel,
                // so edge-triggered epoll won't re-fire on its own.
                let peer = endpoint.readiness_mut(token);
                peer.arm_writable();
            }
        };
        // 1xx informational: kawa sets `detached.status_line` as soon as the
        // status line parses and only then moves to `ParsingPhase::Headers`,
        // so a read that stops inside the 1xx headers leaves
        // `is_main_phase()` false while `is_1xx_backend` is already true. On
        // that pass only this arm wakes the frontend, early, before the 1xx is
        // complete; the pass that completes the headers re-arms it through the
        // `Linked` arm above either way. When the whole 1xx arrives in one
        // read it parses to `Terminated`, which kawa counts as a main phase, so
        // the `Linked` arm above has already fired and this call is redundant
        // (`arm_writable` is idempotent). The early wake writes nothing: the
        // frontend's `ConnectionH1::poll_write_target` holds back a head whose
        // parse has not completed, which `HttpContext::on_response_headers`
        // (`crates/proto/src/protocol/kawa_h1/editor.rs`) has not judged yet.
        if is_1xx_backend && let StreamState::Linked(token) = stream.state {
            let peer = endpoint.readiness_mut(token);
            peer.arm_writable();
        }

        // Close-delimited response: socket_read returned (size > 0, Closed) —
        // the last data chunk arrived together with the EOF in a single read.
        // After parsing the data above, terminate the kawa now so the H2
        // converter emits END_STREAM on the last DATA frame.
        if status == SocketResult::Closed
            && !end_waits
            && self.position.is_client()
            && is_body_phase_after_parse
            && !is_keep_alive_backend
            && !context.streams[stream_id].back.is_terminated()
        {
            let kawa = &mut context.streams[stream_id].back;
            if reset {
                Self::cut_response(kawa, stream_id);
            } else {
                Self::terminate_close_delimited(kawa, stream_id);
            }
            self.timeout_deadline = None;
            self.readiness.interest.remove(Ready::READABLE);
            // The EOF ended the body: the backend answered in full.
            if kawa.is_terminated()
                && let Position::Client(_, backend, _) = &self.position
            {
                backend.observe_into(
                    &mut context.backend_deltas,
                    Observation::ResponseComplete,
                    context.now,
                );
            }
        }

        H1StepTarget::Done(MuxResult::Continue)
    }

    /// The first half of a write pass: prepare what the stream has to send.
    fn poll_write_target<L>(&mut self, context: &mut Context<L>) -> H1WriteTarget
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        if self.is_lingering() {
            // The write side is shut down: nothing is left to write, and the
            // linger deadline is never pushed out.
            self.readiness.interest.remove(Ready::WRITABLE);
            self.readiness.event.remove(Ready::WRITABLE);
            return H1WriteTarget::Done(MuxResult::Continue);
        }
        let Some(stream_id) = self.stream else {
            return H1WriteTarget::FlushTls;
        };
        // An `Idle` stream has no response to write, nor TLS records of the
        // last one: they are flushed before it turns `Idle`. It awaits a
        // request, whose deadline a write pass has no reason to move
        // (LIFECYCLE invariant 35).
        if context.streams[stream_id].state != StreamState::Idle {
            self.arm_timeout(context.now);
        }
        let stream = &mut context.streams[stream_id];
        let parts = stream.split(&self.position);
        let kawa = parts.wbuffer;
        // A response head the backend is still sending has not been judged:
        // `HttpContext::on_response_headers` (`crates/proto/src/protocol/kawa_h1/editor.rs`)
        // runs once it is complete, and may refuse it, as it refuses a 101 to
        // a request that asked no upgrade. kawa nevertheless holds the status
        // line and every field parsed so far as blocks `prepare` would
        // serialise, so writing now would hand the client the start of a
        // response that may become a 502, or be cut. Nothing of it is written
        // until it is complete; the backend's `ConnectionH1::handle_read` wakes
        // this side again then. Two paths reach this point with a head half
        // parsed: the early 1xx wake of `ConnectionH1::handle_read`, and a
        // frontend still writable from the interim response it just wrote
        // while the next head is parsed from the backend buffer. The H2
        // frontend has the same gate on `prepare` in
        // `ConnectionH2::write_streams` (`crates/proto/src/protocol/mux/h2.rs`).
        //
        // The pass ends here rather than reaching `h2_transmit::confirm`:
        // `kawa::Kawa::consume` assumes no block is left unprepared, and a
        // buffer shift relocates only the prepared output, so the parsed
        // blocks of the held head would point at moved bytes. A TLS record
        // still pending is flushed, as for a connection without a stream.
        // A kawa still in its `StatusLine` phase holds no block of the head
        // yet (the status line is pushed once parsed), so only a head that
        // has started is held.
        if matches!(self.position, Position::Server)
            && !kawa.is_main_phase()
            && !kawa.is_initial()
            && !kawa.is_error()
        {
            debug_assert!(
                kawa.out.is_empty(),
                "an incomplete response head has nothing prepared to write"
            );
            return H1WriteTarget::FlushTls;
        }
        // Apply per-frontend response-side header edits stashed by the
        // routing layer at request time. Only the Server-position pass
        // touches the response back-kawa; the Client-position pass
        // (writing the request to the backend) has already had its
        // edits applied in `Router::route_from_request`.
        //
        // The head of the response drains them (`edit_response_head`), so the
        // injection runs exactly once per response. H1 keep-alive can
        // re-enter this writable path for the same stream when the backend
        // response spans more than one TCP read; without the drain, the
        // second pass would re-insert the same headers (typically as
        // duplicate STS lines on the wire — RFC 6797 §6.1 expects a single
        // header). On H2 the same multi-prepare-cycle pattern surfaces as a
        // `H2BlockConverter::finalize` "out buffer not empty" leak.
        if matches!(self.position, Position::Server) {
            edit_response_head(kawa, &mut parts.context.headers_response);
            framing::drop_bodiless_transfer_encoding(kawa);
        }
        Self::drop_length_framed_trailers(kawa);
        if self.position.is_client() && holds_trailers(kawa) {
            parts.context.request_has_trailers = true;
        }
        // Before the first byte leaves: a session that dies from here on closes it.
        self.position.keep_for_client(parts.context, kawa);
        if matches!(self.position, Position::Server) && Self::response_has_no_body(parts.context) {
            Self::drop_bodiless_response_framing(kawa);
        }
        if matches!(self.position, Position::Server) && parts.context.client_is_http10 {
            Self::fit_http10_client(kawa);
        }
        kawa.prepare(&mut kawa::h1::BlockConverter);
        // A response in the Error phase ends here too: the backend truncated
        // it or it was forcefully terminated, so once what was queued before
        // the failure is flushed the connection closes (`Self::handle_write`).
        let ended = matches!(self.position, Position::Server)
            && (kawa.is_terminated() || kawa.is_error())
            && kawa.is_completed();
        H1WriteTarget::Transmit { stream_id, ended }
    }

    /// The buffer an [`H1WriteTarget::Transmit`] names.
    fn write_buffer<'a, L>(
        &self,
        context: &'a mut Context<L>,
        stream_id: GlobalStreamId,
    ) -> &'a mut GenericHttpStream
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        context.streams[stream_id].split(&self.position).wbuffer
    }

    /// Keep a copy of the `size` bytes of `io_slices` a reused backend
    /// connection accepted, so the request can be replayed on another one.
    ///
    /// Called BEFORE `kawa::Kawa::consume` drops them from the front buffer
    /// and shifts the storage: past that point sozu no longer holds the
    /// request, so a stale pooled upstream could not be retried without this
    /// copy. Every proxy that retries a request already written upstream pays
    /// the same copy — HAProxy ("requires to allocate a buffer and copy the
    /// whole request into it, so it has memory and performance impacts"),
    /// pingora (`enable_retry_buffering`, a fixed 64 KiB `FixedBuffer`).
    ///
    /// It is charged ONLY to a connection that came out of the keep-alive
    /// pool: `reused_from_pool` is set by `start_stream` on the
    /// KeepAlive -> Connected transition and nowhere else, so a freshly
    /// dialled upstream and every `Position::Server` write cost nothing.
    /// That is pingora's `RetryType::ReusedOnly` boundary, argued in
    /// `Stream::can_replay_on_fresh_upstream` (sozu-proxy/sozu#1442).
    ///
    /// Overflowing one front buffer truncates the capture to `None` and
    /// the request stops being replayable, rather than the buffer
    /// growing: HAProxy, same reason — "Requests not fitting in a single
    /// buffer will never be retried".
    ///
    /// The bytes are appended straight onto the capture, with the budget
    /// decided first. Staging them through a temporary `Vec` first would cost
    /// one extra allocation, one extra copy and one free on every write of
    /// every pooled connection.
    fn capture_request<L>(
        &self,
        context: &mut Context<L>,
        stream_id: GlobalStreamId,
        io_slices: &[IoSlice<'_>],
        size: usize,
    ) where
        L: ListenerHandler + L7ListenerHandler,
    {
        if !self.reused_from_pool {
            return;
        }
        let parts = context.streams[stream_id].split(&self.position);
        let retry_budget = parts.wbuffer.storage.capacity();
        match parts.retry_buffer.as_mut() {
            // The capture has to stay a byte-exact prefix of what the
            // socket accepted, so a write that would carry it past one
            // front buffer drops it whole rather than truncating it.
            Some(buffer) if size <= retry_budget.saturating_sub(buffer.len()) => {
                buffer.reserve(size);
                let mut remaining = size;
                for slice in io_slices {
                    if remaining == 0 {
                        break;
                    }
                    let take = remaining.min(slice.len());
                    buffer.extend_from_slice(&slice[..take]);
                    remaining -= take;
                }
                debug_assert_eq!(
                    remaining, 0,
                    "the replay capture must mirror every byte the socket accepted"
                );
            }
            _ => *parts.retry_buffer = None,
        }
    }

    /// Settle an [`H1WriteTarget::FlushTls`]: `flushed` is what the socket
    /// answered when it was offered no new byte, `None` when the TLS layer
    /// held nothing, and `tls_wants_write` whether it holds records now.
    fn handle_tls_flush(
        &mut self,
        flushed: Option<(usize, SocketResult)>,
        tls_wants_write: bool,
    ) -> MuxResult {
        if let Some((size, status)) = flushed {
            let _ = update_readiness_after_write(size, status, &mut self.readiness);
            if let Some(result) = self.client_write_failed(status) {
                return result;
            }
            // Only after `Continue`: see the same check in
            // `Self::handle_write`.
            if tls_wants_write && status == SocketResult::Continue {
                self.readiness.signal_pending_write();
            }
        }
        // The response head held back by `Self::poll_write_target` waits for
        // the backend, whose read wakes this side again.
        if !tls_wants_write && self.stream.is_some() {
            self.readiness.interest.remove(Ready::WRITABLE);
        }
        MuxResult::Continue
    }

    /// The second half of a write pass: account for what left, then decide
    /// what becomes of a stream whose message is whole.
    fn handle_write<E, L>(
        &mut self,
        context: &mut Context<L>,
        mut endpoint: E,
        stream_id: GlobalStreamId,
        written: H1Written,
    ) -> H1StepTarget
    where
        E: Endpoint,
        L: ListenerHandler + L7ListenerHandler,
    {
        let H1Written {
            size,
            status,
            flush_only,
            tls_wants_write,
        } = written;
        // The two re-arms below (100-Continue, keep-alive recycle) run while
        // `context` is mutably reborrowed for the stream, so they cannot
        // reach `context.now`.
        let now = context.now;
        let stream = &mut context.streams[stream_id];
        let parts = stream.split(&self.position);
        let kawa = parts.wbuffer;
        context.debug.push(DebugEvent::StreamEvent(1, size));
        crate::protocol::mux::h2::record_metric(self.position.bytes_out_event(size));
        self.position.count_bytes_out(parts.metrics, size);
        if self.position.is_server() {
            context.client_bytes_out = context.client_bytes_out.wrapping_add(size);
        }
        context.stream_bytes_out = context.stream_bytes_out.wrapping_add(size);
        let should_yield = update_readiness_after_write(size, status, &mut self.readiness);
        if let Some(result) = self.client_write_failed(status) {
            return H1StepTarget::Done(result);
        }
        if tls_wants_write {
            // Only a write that answered `Continue` queues a synthetic
            // event. A socket that answered `WouldBlock` is full: the kernel
            // raises the next WRITABLE edge once the peer reads. Re-raising
            // it here while rustls still held the records the kernel refused
            // made `Mux::ready_inner` call this write again on every inner
            // iteration, each answering `WouldBlock`, until
            // `MAX_LOOP_ITERATIONS` counted `http.infinite_loop.error`
            // (sozu-proxy/sozu#1780). An `Error` or `Closed` write has nothing
            // to retry either: on the frontend `client_write_failed` closed the
            // session above; on a backend the hang-up that follows closes it.
            if status == SocketResult::Continue {
                self.readiness.signal_pending_write();
                // Pair the queued-write signal with the socket's own report: we
                // only synthesize a WRITABLE event when the socket still has bytes
                // buffered (edge-triggered epoll won't re-fire on its own).
                debug_assert!(
                    self.readiness.event.is_writable(),
                    "signal_pending_write must leave a WRITABLE event queued"
                );
            } else {
                debug_assert!(
                    !self.readiness.event.is_writable(),
                    "a write that did not answer Continue must leave WRITABLE to the next edge"
                );
            }
            return H1StepTarget::Done(MuxResult::Continue);
        }
        if !flush_only && should_yield {
            return H1StepTarget::Done(MuxResult::Continue);
        }

        if matches!(self.position, Position::Server) && kawa.is_error() && kawa.is_completed() {
            // The response failed after part of it may have left: a body the
            // backend truncated (`ConnectionH1::terminate_close_delimited`) or
            // a response `forcefully_terminate_answer` ended. H1 has no
            // RST_STREAM, and neither a default answer nor the next pipelined
            // response may follow those bytes on this connection, so close
            // it: the client sees a close before the end of the message, which
            // RFC 9112 §6.3 rule 5 makes the incomplete-message signal. Never
            // kept alive; the stream is logged as an error.
            debug_assert!(
                !kawa.is_terminated(),
                "an errored response must not also be terminated"
            );
            debug!(
                "{} H1 closing the frontend after an incomplete response on stream {}",
                log_context!(self),
                stream_id
            );
            // Over TLS this pass runs again once `close_notify` is flushed, and
            // then it only closes.
            let closing = std::mem::replace(&mut stream.context.closing, true);
            if !(closing && self.close_notify_sent) {
                self.linger_behind(stream, now);
                // `Mux::close` logs the request, unless it comes behind a
                // linger, whose time is not that of the request.
                if self.linger != Linger::Off && stream.metrics.start.is_some() {
                    Self::log_request(stream, &endpoint, &context.listener, true, "session close");
                    stream.metrics.reset();
                }
            }
            return H1StepTarget::Close("incomplete-response");
        }
        if kawa.is_terminated() && kawa.is_completed() {
            match self.position {
                Position::Client(_, ref backend, _) => {
                    backend.end_request_into(
                        &mut context.backend_deltas,
                        &mut stream.awaited,
                        context.now,
                    );
                    self.readiness.interest.insert(Ready::READABLE);
                }
                Position::Server => {
                    // The arms below that close mark the stream closing. A
                    // TLS close then waits for `close_notify` to be flushed,
                    // and `writable` runs again: that pass has a request
                    // already logged and counted, and only closes.
                    //
                    // A drain marks the stream closing too, while its
                    // response is on its way (`Mux::shutting_down_inner`).
                    // That response ends as any other does, below: a client
                    // still sending its request must not lose it to a reset,
                    // and the tunnel that begins behind a 101 drains under
                    // its own rule (`SoftStopDrain::for_pipe`,
                    // `crates/proto/src/lib.rs`).
                    if stream.context.closing && self.close_notify_sent {
                        return H1StepTarget::Close("closing-context");
                    }
                    let kawa = &mut stream.back;
                    match kawa.detached.status_line {
                        kawa::StatusLine::Response { code: 101, .. } => {
                            // `HttpContext::on_response_headers`
                            // (`crates/proto/src/protocol/kawa_h1/editor.rs`) fails the
                            // parse of a 101 to a request that did not ask for
                            // an upgrade, so none reaches this arm. Should one
                            // ever do, it has been written already and cannot
                            // become a 502: the client keeps the 101 and the
                            // connection closes, rather than being handed to a
                            // `Pipe` that would carry the client's next
                            // requests to this backend unrouted. `Mux::close`
                            // accounts for the stream. The stream is marked
                            // closing first, as in the interim arm below: a
                            // TLS close is deferred until `close_notify` is
                            // flushed and `writable` runs again, and that pass
                            // must take the `closing-context` exit above
                            // instead of counting and logging this 101 twice.
                            debug_assert!(
                                stream.context.upgrade_requested,
                                "a 101 reached the upgrade arm for a request that did not ask for one"
                            );
                            if !stream.context.upgrade_requested {
                                incr!(names::http::BACKEND_UNSOLICITED_UPGRADE);
                                error!(
                                    "{} refusing to tunnel a 101 to a request that did not ask for an upgrade",
                                    log_context!(self)
                                );
                                stream.context.closing = true;
                                return H1StepTarget::Close("unsolicited-upgrade");
                            }
                            debug!("{} ============== HANDLE UPGRADE!", log_context!(self));
                            Self::log_request(
                                stream,
                                &endpoint,
                                &context.listener,
                                false,
                                "H1::Upgrade",
                            );
                            return H1StepTarget::Done(MuxResult::Upgrade);
                        }
                        // A 100 whose stream is no longer linked (the backend
                        // closed while the 100 was still queued, and the
                        // sweep ended the stream as a terminated response)
                        // is not handled here: no backend is left to send the
                        // final response this arm re-arms a read for, so it
                        // falls through to the interim arm below, which
                        // closes.
                        kawa::StatusLine::Response { code: 100, .. }
                            if matches!(stream.state, StreamState::Linked(_)) =>
                        {
                            debug!("{} ============== HANDLE CONTINUE!", log_context!(self));
                            // After a 100 Continue, we expect the client to continue
                            // with its request body. Do NOT call generate_access_log
                            // here — the final response will emit the access log.
                            // Calling it here would double-decrement http.active_requests.
                            self.timeout_deadline = now.checked_add(self.timeout_duration);
                            self.readiness.interest.insert(Ready::READABLE);
                            kawa.clear();
                            stream.metrics.backend_stop();
                            if let StreamState::Linked(token) = stream.state {
                                // The final response may already sit in the
                                // backend buffer, read with the 100: no
                                // socket event will announce it, so the read
                                // is re-armed, not only its interest.
                                let backend = endpoint.readiness_mut(token);
                                backend.interest.insert(Ready::READABLE);
                                backend.signal_pending_read();
                            }
                            return H1StepTarget::Done(MuxResult::Continue);
                        }
                        // Every other 1xx (102 Processing, 103 Early Hints and
                        // the unassigned 104-199) is interim too: RFC 9110
                        // §15.2 has a client accept any number of them before
                        // the final response, so the stream stays linked and
                        // the backend stays out of the keep-alive pool until
                        // that final response has been written. A 100 reaches
                        // this arm only when its stream is unlinked (101 was
                        // taken above): like any interim response whose
                        // backend is gone, it ends the session below.
                        kawa::StatusLine::Response { code, .. } if (100..200).contains(&code) => {
                            debug!(
                                "{} ============== HANDLE INTERIM {}!",
                                log_context!(self),
                                code
                            );
                            // Do NOT call generate_access_log for an interim response.
                            // The final response will emit the access log.
                            // Calling it here would double-decrement http.active_requests.
                            if let StreamState::Linked(token) = stream.state {
                                // after an interim response, we expect the backend to send its final
                                // response, which may already sit in the backend buffer, read with
                                // the interim: no socket event will announce it, so the read is
                                // re-armed, not only its interest.
                                let backend = endpoint.readiness_mut(token);
                                backend.interest.insert(Ready::READABLE);
                                backend.signal_pending_read();
                                kawa.clear();
                                stream.metrics.backend_stop();
                                return H1StepTarget::Done(MuxResult::Continue);
                            } else {
                                Self::log_request(
                                    stream,
                                    &endpoint,
                                    &context.listener,
                                    false,
                                    "H1::Interim",
                                );
                                // The request is logged: leave `Mux::close`
                                // nothing to log again for this open stream
                                // (it logs every open stream whose metrics
                                // still carry a start), as `H1::Complete` does
                                // below.
                                stream.metrics.reset();
                                // A TLS close is deferred until `close_notify`
                                // is flushed, and `writable` runs again: mark
                                // the stream closing so that pass takes the
                                // `closing-context` exit above instead of
                                // logging this interim response a second
                                // time, as the close of a completed response
                                // does below.
                                stream.context.closing = true;
                                self.linger_behind(stream, now);
                                return H1StepTarget::Close("interim");
                            }
                        }
                        _ => {}
                    }
                    incr!(names::http::E2E_HTTP11);
                    Self::log_request(stream, &endpoint, &context.listener, false, "H1::Complete");
                    stream.metrics.reset();
                    let old_state = std::mem::replace(&mut stream.state, StreamState::Unlinked);
                    if let StreamState::Linked(token) = old_state {
                        remove_backend_stream(&mut context.backend_streams, token, stream_id);
                    }
                    // The connection outlives the response only when neither
                    // side asked to close it. `keep_alive_backend` is false
                    // once the backend's response carried `Connection: close`,
                    // was a non-persistent HTTP/1.0 one that sozu forwards
                    // as HTTP/1.1 with `Connection: close` added, or had a
                    // close-delimited body whatever its version
                    // (`HttpContext::on_response_headers`,
                    // `crates/proto/src/protocol/kawa_h1/editor.rs`). Where sozu
                    // forwards that header, RFC 9112 §9.6 requires it to close
                    // after this response and to process no further request
                    // on it. It is also the only way a close-delimited body
                    // ends here:
                    // `ConnectionH1::terminate_close_delimited` runs only for
                    // such a backend, and that body ends, for the client too,
                    // only with the close (§6.3 rule 8). Keeping the
                    // connection left the client waiting for more body until
                    // the frontend timeout, and appended the next pipelined
                    // response to the body (sozu-proxy/sozu#1642).
                    //
                    // The request must have been received whole as well: a
                    // backend, or a default answer, may answer early (a 413 or
                    // a 401 on an upload) while the client is still sending
                    // the body. RFC 9112 §9.3 lets a connection carry another
                    // message only once the previous one is complete, and the
                    // rest of that body belongs to the answered request.
                    // Resetting the parser here would read it as a new
                    // request (sozu-proxy/sozu#1721), so the connection closes
                    // instead. Whether the request was also fully written to
                    // the backend decides only whether that backend may be
                    // pooled: `ConnectionH1::end_stream` checks it, and a
                    // default answer leaves a request it never forwarded.
                    //
                    // A drain keeps no connection either
                    // (`HttpContext::closing`).
                    //
                    // Pre: the decision is taken once, when the whole response
                    // has left, never while part of it is still queued.
                    debug_assert!(
                        stream.back.is_terminated() && stream.back.is_completed(),
                        "the keep-alive decision must follow a completely written response"
                    );
                    let request_complete = stream.front.is_terminated();
                    let close_asked = stream.context.closing
                        || !stream.context.keep_alive_frontend
                        || !stream.context.keep_alive_backend;
                    if request_complete && !close_asked {
                        self.timeout_deadline = now.checked_add(self.timeout_duration);
                        if let StreamState::Linked(token) = old_state {
                            endpoint.end_stream(token, stream_id, context);
                        }
                        self.readiness.interest.insert(Ready::READABLE);
                        // The next request on this connection is a new
                        // request: it gets its own id, minted from the same
                        // per-session source as an H2 stream's.
                        let request_id = context.next_request_id();
                        let stream = &mut context.streams[stream_id];
                        stream.context.reset(request_id);
                        // Before the parse of a request that waits in the
                        // buffer already, below.
                        if self.closes_after_next {
                            stream.context.close_after_grace();
                        }
                        stream.back.clear();
                        stream.back.storage.clear();
                        stream.front.clear();
                        // The storage is not cleared: the next request may be
                        // in it already (H1 pipelining). It only lets go of
                        // this one, which is still there when no backend took
                        // it whole: the bytes of the requests that Sōzu
                        // answers itself would fill it one after the other.
                        stream.front.consume(0);
                        // A read that a `100 Continue` allowed may have parked
                        // on a buffer full of this request, which its backend
                        // answered before it took all of it: no write to that
                        // backend comes to resume the read
                        // (`Connection::try_resume_reading`), and no event tells
                        // of what the socket holds already.
                        if self.parked_on_buffer_pressure
                            && stream.front.storage.available_space() > 0
                        {
                            self.readiness.signal_pending_read();
                        }
                        // The next request has not been encoded for any
                        // backend yet (sozu-proxy/sozu#1632).
                        stream.front_bound_to_backend = false;
                        stream.attempts = 0;
                        stream.tried_backends.clear();
                        // The next request is a new H2 stream on an H2
                        // backend connection, which reads these to refuse a
                        // frame on a closed stream (RFC 9113 §5.1) and to
                        // check `content-length` (§8.1.1): clear them as
                        // `Context::create_stream` does for a recycled slot,
                        // or the backend's response HEADERS is refused as
                        // arriving after END_STREAM (sozu-proxy/sozu#1781).
                        stream.front_received_end_of_stream = false;
                        stream.back_received_end_of_stream = false;
                        stream.front_data_received = 0;
                        stream.back_data_received = 0;
                        // The next pipelined request gets its own replay
                        // decision: `start_stream` re-arms capture only if it
                        // again picks a connection out of the keep-alive pool.
                        stream.forget_upstream_replay();
                        // Transition back to Idle so buffered pipelined requests
                        // trigger a phase transition on the next readable() call.
                        stream.state = StreamState::Idle;
                        // Post: the keep-alive reset leaves a clean, closed slot
                        // ready for the next pipelined request. `request_counted`
                        // was already cleared by `generate_access_log` above, so
                        // the slot carries no pending active-requests charge.
                        debug_assert_eq!(
                            stream.state,
                            StreamState::Idle,
                            "keep-alive reset must return the stream to Idle"
                        );
                        debug_assert_eq!(stream.attempts, 0, "keep-alive reset must zero attempts");
                        debug_assert!(
                            !stream.request_counted,
                            "keep-alive reset must leave no counted request (active-requests leak)"
                        );
                        debug_assert!(
                            stream.back.storage.is_empty(),
                            "keep-alive reset must drain the response storage"
                        );
                        // HTTP/1.1 pipelining: if there's still data in the frontend
                        // storage (pipelined requests already read from the socket),
                        // parse it now. We can't rely on a new READABLE event because
                        // the socket buffer may be empty — all requests were already
                        // read into kawa storage in the first socket_read.
                        if !stream.front.storage.is_empty() {
                            let blocks_before_parse = stream.front.blocks.len();
                            kawa::h1::parse(&mut stream.front, &mut stream.context);
                            stream
                                .context
                                .filter_request_trailers(&mut stream.front, blocks_before_parse);
                            // A read ahead can have filled the buffer with the
                            // start of this head: no other read comes.
                            refuse_head_over_buffer(&mut stream.front);
                            let is_error = stream.front.is_error();
                            let is_main = stream.front.is_main_phase();
                            let malformed = is_main
                                && (stream.context.method.is_none()
                                    || stream.context.authority.is_none()
                                    || stream.context.path.is_none());
                            if is_error || malformed {
                                // As `Self::handle_read` counts one that comes alone.
                                if is_error {
                                    incr!(names::http::FRONTEND_PARSE_ERRORS);
                                }
                                let answers_rc = stream.answers.clone();
                                let answers = answers_rc.borrow();
                                let status = if is_head_over_buffer(&stream.front) {
                                    413
                                } else {
                                    400
                                };
                                set_default_answer(stream, &mut self.readiness, status, &answers);
                            } else if is_main {
                                // As in `readable`: the client is not read
                                // while a request that is whole is in flight.
                                // With the buffer full, that read would park
                                // until a backend makes room, and the next
                                // request may need the bytes it left unread.
                                if stream.front.is_terminated() {
                                    self.readiness.interest.remove(Ready::READABLE);
                                }
                                self.requests += 1;
                                incr!(names::http::REQUESTS);
                                gauge_add!(names::http::ACTIVE_REQUESTS, 1);
                                stream.metrics.service_start();
                                stream.request_counted = true;
                                stream.state = StreamState::Link;
                                context.pending_links.push_back(stream_id);
                            } else if !stream.front.storage.unparsed_data().is_empty()
                                || !stream.front.is_initial()
                            {
                                // The next head has started: wait for the
                                // rest of it via READABLE. The storage can
                                // also hold nothing but bytes of the request
                                // just answered.
                                self.arm_head_timeout(now);
                            }
                        }
                    } else {
                        // Pair: at least one side asked for the close, or
                        // the worker drains, or
                        // the request was not received whole. A
                        // pipelined request already buffered is dropped with
                        // the connection, never answered on it; the client
                        // retries it on a new connection (RFC 9112 §9.3.2).
                        debug_assert!(
                            !request_complete || close_asked,
                            "the frontend closes only when one side asked to, the worker drains or the request is incomplete"
                        );
                        // A TLS close is deferred until `close_notify` is
                        // flushed, and `writable` runs again: mark the stream
                        // closing so that pass takes the `closing-context`
                        // exit above, instead of completing the response a
                        // second time (a second access log and counters) and
                        // re-taking the keep-alive decision after
                        // `close_notify`.
                        stream.context.closing = true;
                        self.linger_behind(stream, now);
                        // The backend is done with the stream either way. It
                        // is ended here, whatever the request's state: the
                        // `remove_backend_stream` above emptied the reverse
                        // index that `Mux::close_backend_connections` and the
                        // dead-backend sweep count their `StreamsEnded` from,
                        // so with no `end_stream` the `StreamsStarted` charge
                        // this stream took would never be released and
                        // `Backend::active_requests` would grow by one per
                        // request answered on a closing connection (LIFECYCLE
                        // invariant 14). It is the keep-alive arm's call above
                        // too, and exactly one of the two arms runs.
                        if let StreamState::Linked(token) = old_state {
                            endpoint.end_stream(token, stream_id, context);
                        }
                        let stream = &mut context.streams[stream_id];
                        if !close_asked {
                            // Nobody asked for the close: only the
                            // incomplete request closes it.
                            debug_assert!(
                                !request_complete,
                                "with both sides keeping alive, only an incomplete request closes"
                            );
                            debug!(
                                "{} H1 closing the frontend after a response that completed before its request on stream {}",
                                log_context!(self),
                                stream_id
                            );
                            incr!(names::http::CLOSE_REQUEST_INCOMPLETE);
                            return H1StepTarget::Close("request-incomplete");
                        }
                        if !stream.context.keep_alive_backend {
                            debug!(
                                "{} H1 closing the frontend after a response that ends its backend connection on stream {}",
                                log_context!(self),
                                stream_id
                            );
                        }
                        return H1StepTarget::Close("response-complete");
                    }
                }
            }
        }
        H1StepTarget::Done(MuxResult::Continue)
    }

    /// Log the request of `stream`, whose exchange ends on this pass.
    fn log_request<E, L>(
        stream: &mut super::Stream,
        endpoint: &E,
        listener: &Rc<RefCell<L>>,
        error: bool,
        message: &'static str,
    ) where
        E: Endpoint,
        L: ListenerHandler + L7ListenerHandler,
    {
        stream.metrics.backend_stop();
        let client_rtt = endpoint.local_rtt();
        let server_rtt = stream.linked_token().and_then(|t| endpoint.peer_rtt(t));
        for event in stream
            .generate_access_log(
                error,
                Some(message),
                listener.clone(),
                client_rtt,
                server_rtt,
            )
            .into_iter()
            .flatten()
        {
            crate::protocol::mux::h2::record_metric(event);
        }
    }

    /// Have the close behind the last response, on `stream`, drain a client that
    /// may still be sending. What reaches a closed socket resets the connection,
    /// and the client loses what it has yet to receive: that response, or the end
    /// of the ones before it (RFC 9112 §9.6).
    fn linger_behind(&mut self, stream: &super::Stream, now: Instant) {
        let request = &stream.front;
        // No byte of the request arrived (a 408 to a silent client): nothing is
        // in flight, the close cannot reset anything away.
        let started = !matches!(request.parsing_phase, kawa::ParsingPhase::StatusLine)
            || !request.storage.is_empty();
        // The client sends requests one behind the other, and this close drops
        // the ones that follow. READABLE is not asked for while a whole request
        // is in flight, but its event stays. A drain reads all the same
        // (`Mux::drive_frontend_shutdown_io`, `crates/proto/src/protocol/mux/mod.rs`),
        // and a request that fills its buffer to the last byte has it park
        // instead, which drops the event.
        let pipelining = !request.storage.unparsed_data().is_empty()
            || self.readiness.event.is_readable()
            || self.parked_on_buffer_pressure;
        // Not for a first request refused without a byte, such as by
        // `RedirectPolicy::SilentClose`.
        let answered = stream.back.consumed || self.requests > 1;
        if answered && ((started && !request.is_terminated()) || pipelining) {
            self.linger = Linger::Pending {
                deadline: now + self.request_timeout,
            };
        }
    }

    /// What this connection received while idle in the keep-alive pool, or
    /// `None` when only its socket can tell: the caller then probes it
    /// ([`H1Shell::probe_unsolicited_input`]) and hands the answer to
    /// [`Self::report_unsolicited_input`].
    fn known_unsolicited_input(&self) -> Option<UnsolicitedInput> {
        if !matches!(
            self.position,
            Position::Client(_, _, BackendStatus::KeepAlive)
        ) {
            return Some(UnsolicitedInput::Nothing);
        }
        // Pre: a pooled connection carries no stream and reads nothing.
        debug_assert!(
            self.stream.is_none(),
            "a pooled connection must not carry a stream"
        );
        // A connection whose backend already hung up, or whose socket
        // failed, is closed by the sweep whatever else it holds. It is not
        // examined: what a backend wrote before it closed an idle connection
        // can no longer answer a request, so it is worth neither a system
        // call nor a warning.
        if self.readiness.event.is_hup() || self.readiness.event.is_error() {
            return Some(UnsolicitedInput::Closed);
        }
        None
    }

    /// Count and log what a probe found on an idle pooled connection.
    fn report_unsolicited_input(&self, found: UnsolicitedInput) {
        match found {
            UnsolicitedInput::Bytes => {
                count_unsolicited_backend_data(&self.position);
                warn!(
                    "{} H1 backend sent bytes on an idle keep-alive connection: closing it",
                    log_context!(self)
                );
            }
            UnsolicitedInput::IdleTimeout => {
                debug!(
                    "{} H1 backend timed an idle keep-alive connection out (408): closing it",
                    log_context!(self)
                );
            }
            UnsolicitedInput::Nothing | UnsolicitedInput::Closed => {}
        }
    }

    /// Whether an input edge is recorded for this idle pooled connection and
    /// has not been examined yet.
    ///
    /// `Router::open_connection` (`crates/proto/src/protocol/mux/router.rs`) reads this
    /// and never attaches a request to such a connection: whatever the edge
    /// announces was sent before the request, so it cannot be its response.
    /// The dead-backend sweep of `Mux::ready_inner` examines the edge later
    /// in the same pass ([`H1Shell::unsolicited_input`]). No system call.
    pub(super) fn has_unexamined_input(&self) -> bool {
        matches!(
            self.position,
            Position::Client(_, _, BackendStatus::KeepAlive)
        ) && self.readiness.event.is_readable()
    }

    /// Whether nothing of a session is left on this backend connection, so that another
    /// session may have it: it carries no request, nothing arrived behind the last
    /// response, and no close has begun.
    fn is_at_rest(&self) -> bool {
        let is_kept_alive = matches!(
            self.position,
            Position::Client(_, _, BackendStatus::KeepAlive)
        );
        let is_closing =
            self.write_failed || self.close_notify_sent || !matches!(self.linger, Linger::Off);
        is_kept_alive
            && self.stream.is_none()
            && !self.parked_on_buffer_pressure
            && !is_closing
            && has_nothing_announced(&self.readiness)
    }

    /// Serve the session of `link` from now on. Only a connection at rest
    /// ([`Self::is_at_rest`]) may change session.
    fn rebind(&mut self, link: &SessionLink) {
        debug_assert!(self.is_at_rest(), "the last session is done with it");
        // Without `..`: whoever adds a field decides here what a new session makes of it.
        let Self {
            position,
            timeout_duration,
            timeout_deadline,
            session_ulid,
            reads_without_event,
            // They describe the connection, whoever it serves.
            requests: _,
            peer_address: _,
            readiness: _,
            // `ConnectionH1::start_stream` sets them.
            stream: _,
            reused_from_pool: _,
            // At rest, checked above.
            parked_on_buffer_pressure: _,
            write_failed: _,
            close_notify_sent: _,
            linger: _,
            // Unused on a backend connection.
            request_timeout: _,
            closes_after_next: _,
        } = self;
        if let Position::Client(_, backend, _) = position {
            backend.rebind(&link.backend);
        }
        *session_ulid = link.session_ulid;
        *timeout_duration = link.timeout_duration;
        *timeout_deadline = link.now.checked_add(link.timeout_duration);
        // It was about a request of the last session.
        *reads_without_event = false;
        debug_assert!(self.is_at_rest(), "it waits for a request");
    }

    /// Drop this backend connection: the dead-backend sweep of
    /// `Mux::ready_inner` closes it on the HUP recorded here.
    fn drop_backend(&mut self) {
        debug_assert!(
            self.position.is_client(),
            "only a backend connection is dropped behind its session's back"
        );
        if let Position::Client(_, _, status) = &mut self.position {
            *status = BackendStatus::Disconnecting;
        }
        self.readiness.event = Ready::HUP;
        debug!(
            "{} H1 force_disconnect client: stream={:?}, wants_write=false, readiness={:?}",
            log_context!(self),
            self.stream,
            self.readiness
        );
    }

    /// Drop this connection. `tls_wants_write` says whether the TLS layer of
    /// a frontend still holds records ([`SocketHandler::socket_wants_write`]),
    /// which are flushed before the session closes.
    fn force_disconnect(&mut self, tls_wants_write: bool) -> MuxResult {
        match self.position {
            Position::Client(..) => {
                self.drop_backend();
                MuxResult::Continue
            }
            Position::Server => {
                if tls_wants_write {
                    debug!(
                        "{} H1 force_disconnect delaying close: stream={:?}, wants_write=true, readiness={:?}",
                        log_context!(self),
                        self.stream,
                        self.readiness
                    );
                    self.readiness.interest = Ready::WRITABLE | Ready::HUP | Ready::ERROR;
                    self.readiness.signal_pending_write();
                    MuxResult::Continue
                } else {
                    debug!(
                        "{} H1 force_disconnect closing session: stream={:?}, wants_write=false, readiness={:?}",
                        log_context!(self),
                        self.stream,
                        self.readiness
                    );
                    MuxResult::CloseSession
                }
            }
        }
    }

    /// A write to the client failed: the client is gone, or its socket can
    /// never be flushed. Close at once; `H1Shell::has_pending_write` stops
    /// reporting output, so no delayed close waits for a flush that cannot
    /// happen.
    fn client_write_failed(&mut self, status: SocketResult) -> Option<MuxResult> {
        if self.position.is_server() && matches!(status, SocketResult::Error | SocketResult::Closed)
        {
            debug!(
                "{} H1 closing the frontend after a failed write: {:?}",
                log_context!(self),
                status
            );
            self.write_failed = true;
            Some(MuxResult::CloseSession)
        } else {
            None
        }
    }

    /// Detach `stream` from this connection. A backend connection whose
    /// exchange is complete goes back to the keep-alive pool, once its socket
    /// has been asked for what came after the response.
    fn end_stream<L>(
        &mut self,
        stream: GlobalStreamId,
        context: &mut Context<L>,
    ) -> H1EndStreamTarget
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        if self.stream != Some(stream) {
            error!(
                "{} end_stream called with stream {} but expected {:?}",
                log_context!(self),
                stream,
                self.stream
            );
            return H1EndStreamTarget::Done;
        }
        // Reached only on the matched-stream path: the connection's active
        // stream is exactly the one being ended.
        debug_assert_eq!(
            self.stream,
            Some(stream),
            "end_stream past the guard must target the active stream"
        );
        context.unlink_stream(stream);
        // Post: whatever backend token this stream was Linked to no longer
        // lists it in the reverse index. `unlink_stream` is idempotent — it
        // evicts only while the stream is still `Linked` — so a subsequent
        // end/close cannot double-remove it. It is NOT the module's only
        // eviction point: `remove_backend_stream` has direct callers here and
        // in `h2.rs`. Extra eviction is harmless; what this post-condition
        // claims is that THIS path evicted.
        // (The `state` field is still `Linked` here; the arms below retire it.)
        #[cfg(debug_assertions)]
        if let StreamState::Linked(token) = context.streams[stream].state {
            debug_assert!(
                context
                    .backend_streams
                    .get(&token)
                    .is_none_or(|ids| !ids.contains(&stream)),
                "unlink_stream must evict the stream from the backend reverse index"
            );
        }
        let stream_id = stream;
        let stream = &mut context.streams[stream_id];
        let answers_rc = stream.answers.clone();
        let stream_context = &mut stream.context;
        trace!(
            "{} end H1 stream {:?}: {:#?}",
            log_context!(self),
            self.stream,
            stream_context
        );
        match &mut self.position {
            Position::Client(_, _, BackendStatus::Connecting(_)) => {
                self.stream = None;
                if stream.state != StreamState::Recycle {
                    stream.state = StreamState::Unlinked;
                }
                // Post: the client connection detaches from its stream and the
                // slot is retired (Unlinked) unless already marked for reuse —
                // never left dangling in an open/Linked state.
                debug_assert!(
                    self.stream.is_none(),
                    "client end_stream must detach the stream"
                );
                debug_assert!(
                    !matches!(stream.state, StreamState::Linked(_)),
                    "detached stream must not remain Linked"
                );
                self.readiness.interest.remove(Ready::ALL);
                self.drop_backend();
            }
            Position::Client(_, _, BackendStatus::Connected) => {
                self.stream = None;
                if stream.state != StreamState::Recycle {
                    stream.state = StreamState::Unlinked;
                }
                debug_assert!(
                    self.stream.is_none(),
                    "client end_stream must detach the stream"
                );
                debug_assert!(
                    !matches!(stream.state, StreamState::Linked(_)),
                    "detached stream must not remain Linked"
                );
                self.readiness.interest.remove(Ready::ALL);
                // keep alive should probably be used only if the http context is fully reset
                // in case end_stream occurs due to an error the connection state is probably
                // unrecoverable and should be terminated
                //
                // The final response must have come: an interim head still
                // queued for the client is a terminated message too, and the
                // response the backend owes after it would answer the next
                // request pooled here.
                //
                // Both messages must be complete: a backend that answered
                // before the whole request was written to it still expects
                // the rest of the body, and would read the next request
                // pooled onto it as that body (RFC 9112 §9.3,
                // sozu-proxy/sozu#1721).
                //
                // The request must not have let the backend close this
                // connection: it then carries no other one (RFC 9112 §9.6),
                // whatever the response says, and the next one may be that of
                // another client (`HttpContext::backend_may_close`,
                // `crates/proto/src/protocol/kawa_h1/editor.rs`).
                //
                // The backend must also have sent nothing past its response.
                // RFC 9112 §9.2: data received on a connection that has no
                // outstanding request is not a valid response, and the
                // connection is closed because message delimitation is now
                // ambiguous. Pooled, those bytes would be parsed as the answer
                // to the next request written here, and every later response
                // on the connection would answer the request before its own.
                // Two places can hold such bytes when the response ends:
                //
                // - the response buffer, when they came in the read that
                //   brought the end of the response. The keep-alive reset of
                //   `ConnectionH1::handle_write` clears that storage, so this is
                //   the last moment they can be seen;
                // - the kernel, when they came later: this connection stopped
                //   reading when its response ended, so the edge they raised
                //   is still recorded, and `H1Shell::probe_unsolicited_input`
                //   asks the kernel what is behind it.
                //
                // They may also come later, once the next request is written:
                //
                // - a proxy between Sōzu and the backend may read a response
                //   that carries both `Content-Length` and `Transfer-Encoding`
                //   as longer than Sōzu did, and still have the rest of it to
                //   relay (`HttpContext::on_content_length_overridden`,
                //   `crates/proto/src/protocol/kawa_h1/editor.rs`);
                // - a backend that does not read the trailers of a request
                //   takes them for the next one, and answers them.
                let exchange_complete = stream_context.keep_alive_backend
                    && !stream_context.backend_may_close
                    && !stream_context.response_has_two_framings
                    && !stream_context.request_has_trailers
                    && holds_whole_response(&stream.back)
                    && stream.front.is_terminated()
                    && stream.front.is_completed();
                if !exchange_complete {
                    self.drop_backend();
                } else if !stream.back.storage.unparsed_data().is_empty() {
                    self.end_exchange(stream_id, context, UnsolicitedInput::Bytes);
                } else {
                    return H1EndStreamTarget::Probe;
                }
            }
            Position::Client(_, _, BackendStatus::KeepAlive)
            | Position::Client(_, _, BackendStatus::Disconnecting) => {
                error!(
                    "{} end_stream called on KeepAlive or Disconnecting H1 client",
                    log_context!(self)
                );
            }
            Position::Server => match end_stream_decision(stream) {
                EndStreamAction::ForwardTerminated => {
                    debug!("{} CLOSING H1 TERMINATED STREAM", log_context!(self));
                    stream.state = StreamState::Unlinked;
                    self.readiness.interest.insert(Ready::WRITABLE);
                    // End-of-stream was already queued into kawa by the parser;
                    // no fresh WRITABLE event will arrive from the kernel.
                    self.readiness.signal_pending_write();
                }
                EndStreamAction::CloseDelimited => {
                    debug!("{} CLOSE DELIMITED", log_context!(self));
                    // The backend is gone without the EOF read path having
                    // ended the body (a socket error, which `readable` does
                    // not turn into an end of message), so the response is
                    // neither terminated nor errored and `writable` has no
                    // exit for it. With no EOF, the body is truncated whatever
                    // its framing, as in the `CloseDelimited` arm of
                    // `ConnectionH2::end_stream`
                    // (`crates/proto/src/protocol/mux/h2.rs`).
                    // `end_stream_decision` picks this action only for a
                    // response in its body phase that is not terminated, so
                    // there is something to cut.
                    Self::cut_response(&mut stream.back, stream_id);
                    stream.state = StreamState::Unlinked;
                    self.readiness.arm_writable();
                }
                EndStreamAction::ForwardUnterminated => {
                    debug!("{} CLOSING H1 UNTERMINATED STREAM", log_context!(self));
                    forcefully_terminate_answer(
                        stream,
                        &mut self.readiness,
                        H2Error::InternalError,
                    );
                }
                EndStreamAction::SendDefault(status) => {
                    let answers = answers_rc.borrow();
                    set_default_answer(stream, &mut self.readiness, status, &answers);
                }
                EndStreamAction::Reconnect => {
                    debug!("{} H1 RECONNECT", log_context!(self));
                    stream.relink();
                    context.pending_links.push_back(stream_id);
                }
                EndStreamAction::ReplayOnFreshBackend => match stream.queue_upstream_replay() {
                    Some(len) => {
                        debug!(
                            "{} H1 REPLAY {} request bytes on a fresh backend",
                            log_context!(self),
                            len
                        );
                        incr!(
                            names::backend::RETRY_STALE_UPSTREAM,
                            stream.context.cluster_id.as_deref(),
                            stream.context.backend_id.as_deref(),
                            stream.context.cluster_metrics_incarnation()
                        );
                        stream.state = StreamState::Link;
                        context.pending_links.push_back(stream_id);
                        // `Router::plan_connect` still gates on `stream.attempts`
                        // against `max_connection_attempts`, so a cluster whose backends
                        // are all stale cannot loop: the budget runs out and
                        // the caller answers 503.
                    }
                    None => {
                        // Unreachable while `end_stream_decision` only picks
                        // this action behind `can_replay_on_fresh_upstream`,
                        // which requires the buffer. Degrade to the answer
                        // the old code sent rather than stranding the stream.
                        error!(
                            "{} replay selected with no captured request",
                            log_context!(self)
                        );
                        let answers = answers_rc.borrow();
                        set_default_answer(stream, &mut self.readiness, 502, &answers);
                    }
                },
            },
        }
        H1EndStreamTarget::Done
    }

    /// Pool this backend connection, or drop it, once the exchange it carried
    /// on `stream_id` is complete ([`Self::end_stream`]). `found` is what the
    /// backend sent past its response.
    fn end_exchange<L>(
        &mut self,
        stream_id: GlobalStreamId,
        context: &Context<L>,
        found: UnsolicitedInput,
    ) where
        L: ListenerHandler + L7ListenerHandler,
    {
        // Pre: only a connection that just carried a stream gets here, never
        // one that is being dropped already.
        debug_assert!(
            self.stream.is_none()
                && matches!(
                    self.position,
                    Position::Client(_, _, BackendStatus::Connected)
                ),
            "only a backend connection that just lost its stream is pooled"
        );
        let surplus_buffered = !context.streams[stream_id]
            .back
            .storage
            .unparsed_data()
            .is_empty();
        if found == UnsolicitedInput::Nothing {
            if let Position::Client(_, _, status) = &mut self.position {
                *status = BackendStatus::KeepAlive;
            }
            // Post: a connection enters the pool with nothing read
            // and nothing announced past its last response.
            debug_assert!(
                !surplus_buffered,
                "a pooled connection must hold no byte past its response"
            );
            debug_assert!(
                !self.readiness.event.is_readable(),
                "a pooled connection must have no unread input announced"
            );
            return;
        }
        if found == UnsolicitedInput::Bytes {
            count_unsolicited_backend_data(&self.position);
            warn!(
                "{} H1 backend sent bytes past its response: closing the connection instead of pooling it (already buffered: {})",
                log_context!(self),
                surplus_buffered
            );
        }
        self.drop_backend();
    }

    fn start_stream<L>(&mut self, stream: GlobalStreamId, context: &mut Context<L>) -> bool
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        trace!(
            "{} start H1 stream {} {:?}",
            log_context!(self),
            stream,
            self.readiness
        );
        self.readiness.interest.insert(Ready::ALL);
        self.stream = Some(stream);
        debug_assert_eq!(
            self.stream,
            Some(stream),
            "start_stream must pin the connection's active stream"
        );
        match &mut self.position {
            Position::Client(_, _, status @ BackendStatus::KeepAlive) => {
                *status = BackendStatus::Connected;
                // This stream is being written onto a socket that has been
                // idle in the pool, so the peer may already have closed it
                // without sozu noticing. Record the provenance and arm
                // request capture so the write path above can keep the bytes
                // needed to replay elsewhere (sozu-proxy/sozu#1442).
                self.reused_from_pool = true;
                context.streams[stream].arm_upstream_replay();
                // A keep-alive client transitions to Connected when it picks up
                // a new stream; it must not stay parked in KeepAlive.
                debug_assert!(
                    matches!(
                        self.position,
                        Position::Client(_, _, BackendStatus::Connected)
                    ),
                    "a reused keep-alive client must become Connected on start_stream"
                );
            }
            Position::Client(_, _, BackendStatus::Disconnecting) => {
                error!(
                    "{} start_stream called on Disconnecting H1 client",
                    log_context!(self)
                );
                return false;
            }
            Position::Client(_, _, _) => {}
            Position::Server => {
                error!(
                    "{} start_stream must not be called on H1 server connection",
                    log_context!(self)
                );
                return false;
            }
        }
        true
    }
}

/// A [`ConnectionH1`] and the socket it speaks through: the only socket of
/// the H1 frontend or backend path. `Connection::H1` holds one.
pub struct H1Shell<Front: transport::Transport> {
    /// The socket-free state machine.
    pub core: ConnectionH1,
    pub socket: Front,
    /// The vectored-write scratch of [`Self::transmit`], kept for the
    /// connection's lifetime so a write pass reuses its capacity instead of
    /// allocating and growing a fresh vector (sozu-proxy/sozu#1580).
    ///
    /// Empty outside one `h2_transmit::gather` / `h2_transmit::confirm`
    /// bracket: only the capacity survives a pass, never a descriptor.
    io_slices: Vec<IoSlice<'static>>,
    /// This connection's one `getsockopt(TCP_INFO)` sample, `None` until its
    /// first access log asks for it: through `Connection::rtt`, or through
    /// [`ShellEndpoint`] for a log this connection writes itself. Both go
    /// through [`memoized_rtt`](super::memoized_rtt); never reset, so a
    /// keep-alive connection pays one read, not one per request.
    pub(super) local_rtt: Cell<Option<Option<Duration>>>,
}

/// Renders the core and nothing else: a socket's own `Debug` is a file
/// descriptor and two live address lookups, see `H2Shell`'s.
impl<Front: transport::Transport> std::fmt::Debug for H1Shell<Front> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.core.fmt(f)
    }
}

/// The unit tests read and stage the state machine through the connection
/// they drive.
#[cfg(test)]
impl<Front: transport::Transport> std::ops::Deref for H1Shell<Front> {
    type Target = ConnectionH1;

    fn deref(&self) -> &ConnectionH1 {
        &self.core
    }
}

#[cfg(test)]
impl<Front: transport::Transport> std::ops::DerefMut for H1Shell<Front> {
    fn deref_mut(&mut self) -> &mut ConnectionH1 {
        &mut self.core
    }
}

impl<Front: transport::Transport> H1Shell<Front> {
    /// Wrap a new connection around the socket it speaks through.
    ///
    /// The one read of `peer_addr()` on the connection's whole lifetime is
    /// here: [`ConnectionH1::peer_address`] documents why the answer is
    /// snapshotted, not re-read. On the dial path the handler already carries
    /// the cluster-configured backend address, so it answers even while the
    /// async `connect()` is still in flight and `getpeername(2)` would refuse.
    pub(super) fn new(
        session_ulid: Ulid,
        socket: Front,
        position: Position,
        timeout_duration: Duration,
        readiness_interest: Ready,
        now: Instant,
    ) -> Self {
        H1Shell {
            core: ConnectionH1::new(
                session_ulid,
                socket.peer_addr(),
                position,
                timeout_duration,
                readiness_interest,
                now,
            ),
            socket,
            io_slices: Vec::new(),
            local_rtt: Cell::new(None),
        }
    }

    /// [`ConnectionH1::is_at_rest`], and no read or write found a reset.
    pub(super) fn is_at_rest(&self) -> bool {
        self.core.is_at_rest() && !self.socket.was_reset()
    }

    /// [`ConnectionH1::rebind`], and the socket names the new session too. The sample of
    /// the round-trip time stays: it is about the backend.
    pub(super) fn rebind(&mut self, link: &SessionLink) {
        debug_assert!(
            self.io_slices.is_empty(),
            "no buffer of the last session is named between two passes"
        );
        self.core.rebind(link);
        self.socket.rename_session(link.session_ulid);
        debug_assert!(self.is_at_rest(), "another session may have it");
    }

    /// Drive one read pass: the only `socket_read` of the H1 path sits
    /// between `ConnectionH1::poll_read_target` and
    /// `ConnectionH1::handle_read`.
    pub fn readable<E, L>(&mut self, context: &mut Context<L>, endpoint: E) -> MuxResult
    where
        E: Endpoint,
        L: ListenerHandler + L7ListenerHandler,
    {
        trace!(
            "{} ======= MUX H1 READABLE {:?}",
            log_context!(self.core),
            self.core.position
        );
        if self.core.is_lingering() {
            // Before `arm_timeout`: the linger deadline is never pushed out.
            return self.drain_linger(context.now);
        }
        let (stream_id, size, status, reset) = match self.core.poll_read_target(context) {
            H1ReadTarget::Done(result) => return result,
            H1ReadTarget::Fill { stream_id } => {
                let space = self.core.read_space(context, stream_id);
                let (size, status) = self.socket.socket_read(space);
                record_close_notify(&self.socket, status, &mut self.core.readiness);
                (stream_id, size, status, self.socket.was_reset())
            }
            H1ReadTarget::Parse { stream_id } => (stream_id, 0, SocketResult::WouldBlock, false),
        };
        let step = self
            .core
            .handle_read(context, endpoint, stream_id, size, status, reset);
        self.settled(step)
    }

    /// Drive one write pass: at most one write, between
    /// `ConnectionH1::poll_write_target` and `ConnectionH1::handle_write`.
    pub fn writable<E, L>(&mut self, context: &mut Context<L>, endpoint: E) -> MuxResult
    where
        E: Endpoint,
        L: ListenerHandler + L7ListenerHandler,
    {
        trace!(
            "{} ======= MUX H1 WRITABLE {:?}",
            log_context!(self.core),
            self.core.position
        );
        match self.core.poll_write_target(context) {
            H1WriteTarget::Done(result) => result,
            H1WriteTarget::FlushTls => {
                let flushed = self
                    .socket
                    .socket_wants_write()
                    .then(|| self.socket.socket_write_vectored(&[]));
                let tls_wants_write = self.socket.socket_wants_write();
                self.core.handle_tls_flush(flushed, tls_wants_write)
            }
            H1WriteTarget::Transmit { stream_id, ended } => {
                self.transmit(context, endpoint, stream_id, ended)
            }
        }
    }

    /// Perform the write of an [`H1WriteTarget::Transmit`].
    ///
    /// Private, and in one piece, because it opens and closes the bracket of
    /// `h2_transmit::gather` and `h2_transmit::confirm`.
    fn transmit<E, L>(
        &mut self,
        context: &mut Context<L>,
        mut endpoint: E,
        stream_id: GlobalStreamId,
        ended: bool,
    ) -> MuxResult
    where
        E: Endpoint,
        L: ListenerHandler + L7ListenerHandler,
    {
        debug_assert!(
            self.io_slices.is_empty(),
            "a descriptor outlived the pass that gathered it"
        );
        let kawa = self.core.write_buffer(context, stream_id);
        // SAFETY: the descriptors `gather` pushes borrow memory `kawa` owns:
        // a `Store::Slice` or `Detached` points into `kawa.storage`, while an
        // `Alloc`, `Static` or `Shared` store points at bytes held by the
        // block in `kawa.out` itself. So nothing may mutate `kawa`, neither
        // `storage` nor `out`, while they are live: no `push_out`, no
        // `storage.fill`, no `consume` and no `clear` between this call and
        // the `h2_transmit::confirm` below, which clears `self.io_slices`
        // before its own `Kawa::consume`. In between, the pass only writes
        // the descriptors to the socket, which reborrows them for the call
        // and cannot retain them, and copies them into the replay capture,
        // which mutates `retry_buffer` and never `kawa`. Its one `return` in
        // that window is taken only when the vector is empty, so no
        // descriptor outlives the pass.
        let queued = unsafe { h2_transmit::gather(kawa, &mut self.io_slices) };
        let flush_only = self.io_slices.is_empty();
        if flush_only && !ended && !self.socket.socket_wants_write() {
            self.core.readiness.interest.remove(Ready::WRITABLE);
            return MuxResult::Continue;
        }
        // `queued` is the total the gathered slices offer the socket; a
        // vectored write can never report more consumed than we handed it.
        let (size, status) = self.socket.socket_write_vectored(&self.io_slices);
        debug_assert!(
            size <= queued,
            "socket_write_vectored reported more bytes written than were queued"
        );
        self.core
            .capture_request(context, stream_id, &self.io_slices, size);
        let kawa = self.core.write_buffer(context, stream_id);
        h2_transmit::confirm(kawa, &mut self.io_slices, size);
        let written = H1Written {
            size,
            status,
            flush_only,
            tls_wants_write: self.socket.socket_wants_write(),
        };
        let step = self.core.handle_write(
            context,
            ShellEndpoint::new(&mut endpoint, &self.socket, &self.local_rtt),
            stream_id,
            written,
        );
        self.settled(step)
    }

    /// End a pass as the core decided.
    fn settled(&mut self, step: H1StepTarget) -> MuxResult {
        match step {
            H1StepTarget::Done(result) => result,
            H1StepTarget::Close(reason) => self.defer_close_for_tls_flush(reason),
        }
    }

    /// Close the client connection, once `close_notify` is flushed on a TLS
    /// one, and through a linger when [`ConnectionH1::handle_write`] asked for
    /// one.
    fn defer_close_for_tls_flush(&mut self, reason: &'static str) -> MuxResult {
        if self.initiate_close_notify() {
            trace!(
                "{} H1 writable delaying close after {}: stream={:?}, close_notify_sent={}, wants_write={}, readiness={:?}",
                log_context!(self.core),
                reason,
                self.core.stream,
                self.core.close_notify_sent,
                self.socket.socket_wants_write(),
                self.core.readiness
            );
            MuxResult::Continue
        } else if let Linger::Pending { deadline } = self.core.linger {
            self.start_linger(deadline, reason)
        } else {
            MuxResult::CloseSession
        }
    }

    /// Shut the write side down after a fully flushed response, then read
    /// what the client still sends until [`Self::drain_linger`] closes.
    fn start_linger(&mut self, deadline: Instant, reason: &'static str) -> MuxResult {
        debug_assert!(
            self.core.position.is_server() && !self.socket.socket_wants_write(),
            "a linger starts on a frontend with nothing left to flush"
        );
        // The FIN follows the response; the client reads it all, then EOF.
        if let Err(e) = shutdown_write(&self.socket, false) {
            debug!(
                "{} H1 closing without lingering after {}: shutdown failed: {:?}",
                log_context!(self.core),
                reason,
                e
            );
            return MuxResult::CloseSession;
        }
        debug!(
            "{} H1 lingering after {}: draining the rest of the request",
            log_context!(self.core),
            reason
        );
        self.core.linger = Linger::Draining {
            deadline,
            remaining: LINGER_MAX_BYTES,
        };
        // Fixed, never re-armed: the deadline bounds the whole drain.
        self.core.timeout_deadline = Some(deadline);
        self.core.readiness.interest = Ready::READABLE | Ready::HUP | Ready::ERROR;
        self.core.readiness.event.remove(Ready::WRITABLE);
        // Edge-triggered epoll will not report bytes already queued.
        self.core.readiness.event.insert(Ready::READABLE);
        MuxResult::Continue
    }

    /// Read and drop what the client still sends while lingering. Closes on
    /// the client's EOF, a socket error, the byte budget, or the deadline;
    /// otherwise waits for the next READABLE.
    fn drain_linger(&mut self, now: Instant) -> MuxResult {
        let Linger::Draining {
            deadline,
            mut remaining,
        } = self.core.linger
        else {
            unreachable!("drain_linger runs only while draining");
        };
        if now >= deadline {
            debug!(
                "{} H1 lingering close: deadline reached",
                log_context!(self.core)
            );
            return MuxResult::CloseSession;
        }
        let position = &self.core.position;
        let result = match drain_discard(&mut self.socket, &mut remaining, |size| {
            // Bytes the client sent: counted like any frontend read.
            crate::protocol::mux::h2::record_metric(position.bytes_in_event(size));
        }) {
            LingerRead::Wait => {
                self.core.readiness.event.remove(Ready::READABLE);
                MuxResult::Continue
            }
            LingerRead::Close => {
                debug!(
                    "{} H1 lingering close: EOF, error or {} bytes left of the budget",
                    log_context!(self.core),
                    remaining
                );
                MuxResult::CloseSession
            }
        };
        self.core.linger = Linger::Draining {
            deadline,
            remaining,
        };
        result
    }

    /// Read and drop what the client has sent, just before a drain closes its
    /// connection.
    ///
    /// The end of the last response may still be in the socket, and a close
    /// that leaves input unread resets the connection and takes it away. The
    /// kernel is asked, and not the READABLE event: what arrived since the last
    /// poll has none yet. It is read below TLS, as in [`Self::drain_linger`],
    /// and never parsed: no request starts here.
    ///
    /// The answer changes nothing, as the session closes anyway: nothing there,
    /// the client's EOF, an error, or `LAST_READ_MAX_BYTES` read. An idle
    /// client that sent no request has no response to lose, and costs no system
    /// call.
    pub(super) fn discard_unread_input(&mut self) {
        debug_assert!(self.core.position.is_server(), "a drain closes a frontend");
        if self.core.requests == 0 {
            return;
        }
        let position = &self.core.position;
        let mut remaining = LAST_READ_MAX_BYTES;
        drain_discard(&mut self.socket, &mut remaining, |size| {
            crate::protocol::mux::h2::record_metric(position.bytes_in_event(size));
        });
        // A session is asked once for each of its tokens before it closes: what
        // is dropped here must not start a request at the next one.
        self.core.readiness.event.remove(Ready::READABLE);
    }

    /// Ask the kernel what a backend connection with no outstanding request
    /// has received, when an input edge is recorded for it.
    ///
    /// Such a connection has stopped reading: `ConnectionH1::handle_read` drops
    /// its READABLE interest when the response ends and
    /// `ConnectionH1::end_stream` drops every interest, so nothing consumes
    /// the edge `Mux::update_readiness` (`crates/proto/src/protocol/mux/mod.rs`)
    /// records when the backend writes again. A recorded READABLE is
    /// therefore the only trace of those bytes, and also what a read that
    /// filled its buffer with the last bytes of a response leaves behind
    /// (`plain_socket_read` in `crates/proto/src/socket.rs` answers `Continue` for
    /// it, and the response ended before a further read could clear it).
    /// One `recv(MSG_PEEK)` tells the two apart without consuming anything.
    /// It asks for the twelve bytes of `HTTP/1.x 408` rather than for one, so
    /// the same call also recognises the notice of a backend timing the
    /// connection out ([`is_request_timeout_status_line`]).
    ///
    /// No edge recorded, no system call: a connection whose response ended
    /// on a short read, which is nearly all of them, is pooled for free.
    /// When the socket turns out to be empty the recorded READABLE is
    /// cleared, so the pooled connection carries no stale edge and the next
    /// byte the backend sends raises a new one (the sockets are registered
    /// edge-triggered).
    ///
    /// An associated function over the two fields it needs, so a test can
    /// probe a socket without a connection around it.
    fn probe_unsolicited_input(socket: &Front, readiness: &mut Readiness) -> UnsolicitedInput {
        if !readiness.event.is_readable() {
            return UnsolicitedInput::Nothing;
        }
        #[cfg(test)]
        UNSOLICITED_PROBES.with(|probes| probes.set(probes.get() + 1));
        let mut probe = [0u8; STATUS_CODE_PREFIX_LEN];
        let found = loop {
            match socket.peek(&mut probe) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Ok(0) => break UnsolicitedInput::Closed,
                Ok(peeked) if is_request_timeout_status_line(&probe[..peeked]) => {
                    break UnsolicitedInput::IdleTimeout;
                }
                Ok(_) => break UnsolicitedInput::Bytes,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break UnsolicitedInput::Nothing,
                Err(_) => break UnsolicitedInput::Closed,
            }
        };
        if found == UnsolicitedInput::Nothing {
            readiness.event.remove(Ready::READABLE);
        }
        // Pair: an empty socket leaves no READABLE recorded, a socket that
        // holds something keeps it for the caller that closes the connection.
        debug_assert_eq!(
            readiness.event.is_readable(),
            found != UnsolicitedInput::Nothing,
            "READABLE must stay recorded exactly when the socket holds input or an EOF"
        );
        found
    }

    /// What this connection received while idle in the keep-alive pool.
    ///
    /// [`UnsolicitedInput::Nothing`] for any connection that is not an idle
    /// pooled backend connection: a frontend, a dial in progress, a
    /// connection being dropped, and a connection carrying a stream, whose
    /// input is its response.
    ///
    /// On [`UnsolicitedInput::Bytes`] the connection is counted and logged
    /// here, once: the caller closes it in the same pass
    /// (the dead-backend sweep of `Mux::ready_inner`,
    /// `crates/proto/src/protocol/mux/mod.rs`). It closes one that answers
    /// [`UnsolicitedInput::IdleTimeout`] as well, which is not counted. A
    /// connection whose readiness already carries HUP or ERROR answers
    /// [`UnsolicitedInput::Closed`] without being examined.
    pub(super) fn unsolicited_input(&mut self) -> UnsolicitedInput {
        if let Some(known) = self.core.known_unsolicited_input() {
            return known;
        }
        let found = Self::probe_unsolicited_input(&self.socket, &mut self.core.readiness);
        self.core.report_unsolicited_input(found);
        found
    }

    /// Drop this connection (`ConnectionH1::force_disconnect`).
    pub fn force_disconnect(&mut self) -> MuxResult {
        let tls_wants_write = self.socket.socket_wants_write();
        self.core.force_disconnect(tls_wants_write)
    }

    pub fn has_pending_write(&self) -> bool {
        !self.core.write_failed && self.socket.socket_wants_write()
    }

    pub fn initiate_close_notify(&mut self) -> bool {
        if !self.core.position.is_server() {
            return false;
        }
        // Past the guard we are always server-side; close_notify is a
        // frontend-only TLS concern.
        debug_assert!(
            self.core.position.is_server(),
            "initiate_close_notify past the guard must be server-side"
        );
        if !self.core.close_notify_sent {
            trace!("{} H1 initiating CLOSE_NOTIFY", log_context!(self.core));
            self.socket.socket_close();
            self.core.close_notify_sent = true;
        }
        // `close_notify` is monotone: once requested it stays sent for the
        // connection's lifetime (a second send would corrupt the TLS stream).
        debug_assert!(
            self.core.close_notify_sent,
            "close_notify_sent must be set once initiate_close_notify has run"
        );
        if self.socket.socket_wants_write() {
            self.core.readiness.arm_writable();
            // arm_writable pairs interest + event so the deferred TLS flush is
            // actually scheduled under edge-triggered epoll.
            debug_assert!(
                self.core.readiness.interest.is_writable()
                    && self.core.readiness.event.is_writable(),
                "arm_writable must set both WRITABLE interest and event"
            );
            true
        } else {
            false
        }
    }

    pub fn close<E, L>(&mut self, context: &mut Context<L>, mut endpoint: E)
    where
        E: Endpoint,
        L: ListenerHandler + L7ListenerHandler,
    {
        match self.core.position {
            Position::Client(_, _, BackendStatus::KeepAlive)
            | Position::Client(_, _, BackendStatus::Disconnecting) => {
                trace!(
                    "{} close detached client ConnectionH1",
                    log_context!(self.core)
                );
                return;
            }
            Position::Client(_, _, BackendStatus::Connecting(_))
            | Position::Client(_, _, BackendStatus::Connected) => {
                debug!(
                    "{} BACKEND CLOSING FOR: {:?} {:?}",
                    log_context!(self.core),
                    self.core.position,
                    self.core.stream
                );
            }
            Position::Server => {
                let tls_pending_before = self.socket.socket_wants_write();
                let (tls_pending_after, drain_rounds) =
                    drain_tls_close_notify(&mut self.socket, &mut self.core.close_notify_sent);
                if tls_pending_after {
                    error!(
                        "{} H1 TLS buffer NOT fully drained on close: pending_before={}, pending_after={}, drain_rounds={}, stream={:?}, close_notify_sent={}, readiness={:?}",
                        log_context!(self.core),
                        tls_pending_before,
                        tls_pending_after,
                        drain_rounds,
                        self.core.stream,
                        self.core.close_notify_sent,
                        self.core.readiness
                    );
                }
                return;
            }
        }
        let Some(stream_id) = self.core.stream else {
            trace!(
                "{} closing detached H1 client with no active stream",
                log_context!(self.core)
            );
            return;
        };
        // reconnection is handled by the server
        let StreamState::Linked(token) = context.streams[stream_id].state else {
            trace!(
                "{} closing detached H1 client in state {:?} on stream {}",
                log_context!(self.core),
                context.streams[stream_id].state,
                stream_id
            );
            return;
        };
        endpoint.end_stream(token, stream_id, context)
    }

    /// Detach `stream` (`ConnectionH1::end_stream`), and settle whether a
    /// backend connection goes back to the pool.
    pub fn end_stream<L>(&mut self, stream: GlobalStreamId, context: &mut Context<L>)
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        match self.core.end_stream(stream, context) {
            H1EndStreamTarget::Done => {}
            H1EndStreamTarget::Probe => {
                let found = Self::probe_unsolicited_input(&self.socket, &mut self.core.readiness);
                self.core.end_exchange(stream, context, found);
            }
        }
    }

    /// Attach `stream` (`ConnectionH1::start_stream`).
    pub fn start_stream<L>(&mut self, stream: GlobalStreamId, context: &mut Context<L>) -> bool
    where
        L: ListenerHandler + L7ListenerHandler,
    {
        self.core.start_stream(stream, context)
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, cell::RefCell, io::Write, rc::Rc};

    use super::*;
    use crate::{
        Protocol as TransportKind, Token,
        over_mio::Router,
        pool::Pool,
        protocol::{
            kawa_h1::editor::HttpContext,
            mux::{
                BackendId, BackendSlot, Connection, Tie,
                connection::{EndpointClient, EndpointServer},
                tcp_info_reads,
                test_support::{connected_socket, test_context, wait_for_input},
            },
        },
        socket::{SessionTcpStream, SocketHandler, transport_over_socket},
    };

    // ── The `peer=` slot of the MUX-H1 log prefix ───────────────────────
    //
    // These pin that the slot is the address the connection snapshotted at
    // construction, not a live `getpeername(2)` taken per expansion. The
    // difference is invisible while a connection is healthy and is the whole
    // story once it is not: `getpeername(2)` answers ENOTCONN after the peer
    // resets, and it reports the transport peer — the load balancer — on a
    // PROXY-protocol frontend.

    /// Address the handler caches. Deliberately non-loopback so it cannot
    /// collide with whatever ephemeral port a live lookup would report.
    const CACHED_PEER: &str = "10.0.0.42:12345";

    fn cached_peer() -> std::net::SocketAddr {
        CACHED_PEER
            .parse()
            .expect("the cached peer literal must parse")
    }

    /// A live, established loopback connection plus the address
    /// `getpeername(2)` reports for it. The listener is returned so the
    /// connection stays up for the whole test: these tests assert the snapshot
    /// wins even while the live lookup is perfectly healthy, so a half-dead
    /// socket would weaken them rather than strengthen them.
    fn connected_loopback_stream() -> (
        std::net::TcpListener,
        mio::net::TcpStream,
        std::net::SocketAddr,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("test listener must bind to a loopback port");
        let live_peer = listener
            .local_addr()
            .expect("test listener must report its local address");
        let stream =
            std::net::TcpStream::connect(live_peer).expect("loopback connect must complete");
        stream
            .set_nonblocking(true)
            .expect("mio requires a nonblocking stream");
        (listener, mio::net::TcpStream::from_std(stream), live_peer)
    }

    /// A socket that was never connected, and therefore one whose
    /// `getpeername(2)` fails with `ENOTCONN` *deterministically*.
    ///
    /// This is the one reliable way to stage a failing live lookup. The
    /// obvious alternative — connect to a closed port and wait for the RST —
    /// is a race: whether the kernel has collected the RST yet, and so whether
    /// `getpeername(2)` has started refusing, is not something a test may
    /// assert on. An unconnected socket is in the refusing state from birth,
    /// which is the state a reset peer leaves behind and the state these
    /// tests are about.
    fn unconnected_stream() -> mio::net::TcpStream {
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )
        .expect("a test socket must be creatable");
        socket
            .set_nonblocking(true)
            .expect("mio requires a nonblocking stream");
        mio::net::TcpStream::from_std(std::net::TcpStream::from(socket))
    }

    /// An opaque backend id for a `Position::Client` connection. The slot is
    /// never resolved by anything under test — `log_context!` renders
    /// `position` and nothing looks the backend up — so a standalone id is
    /// enough and spares these tests a whole `Mux` and backend registry.
    fn test_backend_id(address: std::net::SocketAddr) -> BackendId {
        BackendId {
            slot: BackendSlot(0),
            backend_id: Rc::from("test-backend"),
            address,
            metric_incarnation: Default::default(),
            observe: sozu_command::proto::command::ObserveMode::Connect,
            dial_generation: 0,
            tie: Tie::None,
        }
    }

    /// Unwrap the H1 arm of a freshly built connection.
    fn h1_of<Front: SocketHandler + transport::Transport>(
        connection: Connection<Front>,
    ) -> H1Shell<Front> {
        match connection {
            Connection::H1(connection) => connection,
            Connection::H2(_) => unreachable!("new_h1_* builds an H1 connection"),
        }
    }

    /// Symptom 1 — `getpeername(2)` answers `ENOTCONN` once the peer has
    /// reset, so the pre-fix macro rendered `peer=None` on exactly the
    /// `error!` lines an operator reads during an incident. The address was
    /// least available precisely when it mattered most.
    ///
    /// Staged with a never-connected socket rather than a reset one, because
    /// only the former refuses deterministically — see [`unconnected_stream`].
    /// A peer reset is one way to reach that state; what this pins is the
    /// rendering once the socket is in it, which is the part the macro owns.
    ///
    /// To SEE THIS RED: in `H1Shell::new`, hand the core
    /// `socket.socket_ref().peer_addr().ok()` in place of
    /// `socket.peer_addr()`. The slot collapses to `peer=None`.
    #[test]
    fn log_context_renders_the_peer_when_the_live_lookup_fails() {
        let stream = unconnected_stream();
        let cached = cached_peer();

        // Premise: the live lookup really is refusing, so the assertion below
        // cannot pass for the wrong reason.
        assert_eq!(
            stream.peer_addr().ok(),
            None,
            "an unconnected socket must refuse getpeername(2)"
        );

        let session_ulid = Ulid::generate();
        let connection = h1_of(Connection::new_h1_server(
            session_ulid,
            SessionTcpStream::new(stream, session_ulid, Some(cached)),
            Duration::from_secs(30),
        ));

        let rendered = log_context!(connection);

        assert!(
            rendered.contains(&format!("peer=Some({cached})")),
            "the MUX-H1 peer= slot must survive a failed live lookup: {rendered}"
        );
        assert!(
            !rendered.contains("peer=None"),
            "the MUX-H1 peer= slot must not collapse to None while a snapshot \
             exists: {rendered}"
        );
    }

    /// Symptom 2 — a backend connection is built from a nonblocking
    /// `connect()` that has not completed, so `getpeername(2)` refuses for the
    /// whole window in which an ECONNREFUSED line is emitted. The dial path
    /// caches the cluster-configured backend address into
    /// `SessionTcpStream::configured_peer` for exactly that reason, and the H1
    /// macro has to consult it rather than the raw stream.
    ///
    /// This is the `Position::Client` constructor, which `ConnectionH2` has no
    /// counterpart for: `ConnectionH1` serves backend connections too.
    ///
    /// To SEE THIS RED: in `H1Shell::new`, hand the core
    /// `socket.socket_ref().peer_addr().ok()` in place of
    /// `socket.peer_addr()`. The backend id the operator needs is replaced by
    /// `peer=None`.
    #[test]
    fn log_context_renders_the_backend_peer_while_the_connect_is_in_flight() {
        let stream = unconnected_stream();
        let backend_address = cached_peer();

        // Premise: this is the state a dial in flight really leaves the socket
        // in — the live lookup refuses.
        assert_eq!(
            stream.peer_addr().ok(),
            None,
            "a connect() still in flight must refuse getpeername(2)"
        );

        let session_ulid = Ulid::generate();
        let connection = h1_of(Connection::new_h1_client(
            session_ulid,
            SessionTcpStream::new(stream, session_ulid, Some(backend_address)),
            "test-cluster".into(),
            test_backend_id(backend_address),
            Duration::from_secs(30),
        ));

        let rendered = log_context!(connection);

        assert!(
            rendered.contains(&format!("peer=Some({backend_address})")),
            "a backend MUX-H1 line must name the configured backend: {rendered}"
        );
        assert!(
            !rendered.contains("peer=None"),
            "a backend MUX-H1 line must not collapse to None while the dial is \
             in flight: {rendered}"
        );
    }

    /// Symptom 3 — on a PROXY-protocol frontend the cached address is the
    /// advertised client while the socket's own peer is the load balancer.
    /// `upgrade_expect` adopts the advertised source into the handler's
    /// `configured_peer`, and the pre-fix macro read straight past it: for one
    /// request id the `HTTP` line named the client and the `MUX-H1` line named
    /// the load balancer.
    ///
    /// The live lookup is deliberately HEALTHY here and disagrees with the
    /// cache, which is what separates this from
    /// [`log_context_renders_the_peer_when_the_live_lookup_fails`] — a single
    /// test cannot be red for both reasons.
    ///
    /// This stages the cleartext expect-proxy route, whose handler really is a
    /// `SessionTcpStream`. The TLS route composes the same macro with
    /// `FrontRustls::peer_addr`, whose own PROXY seeding is pinned in
    /// `https.rs` by `front_rustls_peer_snapshot_is_the_session_peer_not_the_accepted_socket`.
    ///
    /// To SEE THIS RED: in `H1Shell::new`, hand the core
    /// `socket.socket_ref().peer_addr().ok()` in place of
    /// `socket.peer_addr()`. The rendered line then carries the
    /// loopback address the socket is really connected to — the load balancer
    /// — so the first assertion fails on the missing advertised client.
    #[test]
    fn log_context_renders_the_proxy_advertised_peer_not_the_load_balancer() {
        let (_listener, stream, live_peer) = connected_loopback_stream();
        let advertised = cached_peer();

        // Premise: the live lookup is healthy and disagrees with the cache, so
        // the assertions below cannot pass for the wrong reason.
        assert_eq!(
            stream.peer_addr().ok(),
            Some(live_peer),
            "the test socket must be genuinely connected, so a live lookup succeeds"
        );
        assert_ne!(
            advertised, live_peer,
            "the advertised and transport addresses must differ for this test to discriminate"
        );

        let session_ulid = Ulid::generate();
        let connection = h1_of(Connection::new_h1_server(
            session_ulid,
            SessionTcpStream::new(stream, session_ulid, Some(advertised)),
            Duration::from_secs(30),
        ));

        let rendered = log_context!(connection);

        assert!(
            rendered.contains(&format!("peer=Some({advertised})")),
            "MUX-H1 must render the PROXY-advertised client: {rendered}"
        );
        assert!(
            !rendered.contains(&live_peer.to_string()),
            "MUX-H1 must not fall back to the transport peer, which is the load \
             balancer on a PROXY frontend: {rendered}"
        );
    }

    /// The per-stream twin fills the same slot from the same snapshot.
    ///
    /// `log_context_stream!` has no production expansion in this file today
    /// and carries `#[allow(unused_macros)]`, so nothing else type-checks its
    /// body at all. That is the reason to pin it rather than a reason to skip
    /// it: leaving twin macros on different sources is how they drift apart,
    /// and the divergence would be worse than either being wrong alone — the
    /// same session would render two different peers depending on whether a
    /// stream happened to be in scope at the callsite.
    ///
    /// To SEE THIS RED: in `log_context_stream!`, put `peer = None::<()>,` in
    /// place of `peer = $self.peer_address,`. The per-stream envelope then
    /// drops the address that the connection envelope still carries.
    #[test]
    fn log_context_stream_renders_the_snapshot_not_a_live_lookup() {
        let (_listener, stream, live_peer) = connected_loopback_stream();
        let advertised = cached_peer();

        assert_eq!(
            stream.peer_addr().ok(),
            Some(live_peer),
            "the test socket must be genuinely connected, so a live lookup succeeds"
        );

        let session_ulid = Ulid::generate();
        let connection = h1_of(Connection::new_h1_server(
            session_ulid,
            SessionTcpStream::new(stream, session_ulid, Some(advertised)),
            Duration::from_secs(30),
        ));
        let http_context = test_http_context(session_ulid);

        let rendered = log_context_stream!(connection, http_context);

        assert!(
            rendered.contains(&format!("peer=Some({advertised})")),
            "the per-stream MUX-H1 envelope must render the snapshot: {rendered}"
        );
        assert!(
            !rendered.contains(&live_peer.to_string()),
            "the per-stream MUX-H1 envelope must not fall back to the live \
             getpeername(2) answer: {rendered}"
        );
    }

    /// A [`SocketHandler`] that counts how often it is asked for the peer
    /// address, delegating every other method to a real loopback stream.
    ///
    /// The tests above pin WHICH address the log prefix renders. None of them
    /// can see how many times the connection reaches into the socket to get
    /// it, because both production handlers answer from a cache and so give
    /// the same answer however often they are asked. This handler makes the
    /// count observable.
    struct PeerAddrCountingSocket {
        stream: mio::net::TcpStream,
        peer: std::net::SocketAddr,
        calls: Rc<Cell<usize>>,
    }

    transport_over_socket!(PeerAddrCountingSocket);
    impl SocketHandler for PeerAddrCountingSocket {
        fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
            self.stream.socket_read(buf)
        }

        fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
            self.stream.socket_write(buf)
        }

        fn socket_write_vectored(&mut self, bufs: &[IoSlice]) -> (usize, SocketResult) {
            self.stream.socket_write_vectored(bufs)
        }

        fn socket_ref(&self) -> &mio::net::TcpStream {
            &self.stream
        }

        fn socket_mut(&mut self) -> &mut mio::net::TcpStream {
            &mut self.stream
        }

        fn peer_addr(&self) -> Option<std::net::SocketAddr> {
            self.calls.set(self.calls.get() + 1);
            Some(self.peer)
        }

        fn protocol(&self) -> crate::socket::TransportProtocol {
            crate::socket::TransportProtocol::Tcp
        }

        fn read_error(&self) {}

        fn write_error(&self) {}
    }

    /// The `peer=` slot is read from the socket exactly ONCE per connection —
    /// at construction — however many log lines the connection renders.
    ///
    /// This is the property that makes `peer_address` worth having. It is not
    /// about which address appears (the tests above own that): a handler that
    /// already caches gives the same answer however often it is asked, and only
    /// a call count can observe that. A log line cannot ask any more, because
    /// `ConnectionH1` holds no socket: what is left to count is what
    /// `H1Shell::new` reads for it.
    ///
    /// TO SEE THIS RED: in `H1Shell::new`, read `socket.peer_addr()` once more
    /// than it does: `construction takes exactly one peer_addr() snapshot`
    /// then fails with `left: 2, right: 1`.
    #[test]
    fn log_context_reads_the_peer_address_once_per_connection() {
        let (_listener, stream, _live_peer) = connected_loopback_stream();
        let calls = Rc::new(Cell::new(0usize));
        let peer = cached_peer();
        let socket = PeerAddrCountingSocket {
            stream,
            peer,
            calls: Rc::clone(&calls),
        };

        let connection = h1_of(Connection::new_h1_server(
            Ulid::generate(),
            socket,
            Duration::from_secs(30),
        ));

        assert_eq!(
            calls.get(),
            1,
            "construction takes exactly one peer_addr() snapshot"
        );

        // Premise: the rendered lines really do carry the address, so a zero
        // count below would mean the slot went missing rather than that it
        // became free.
        for _ in 0..3 {
            let rendered = log_context!(connection);
            assert!(
                rendered.contains(&format!("peer=Some({peer})")),
                "each rendered line must still carry the peer: {rendered}"
            );
        }

        assert_eq!(
            calls.get(),
            1,
            "the peer address must be read once, at construction, not once per log line"
        );
    }

    /// The three fields `log_context_stream!` reads out of an `HttpContext`,
    /// with every other field at an inert default. Built directly rather than
    /// through a `Stream`, because the macro touches no buffer and a real
    /// stream would drag a whole `Pool` in behind it.
    fn test_http_context(session_ulid: Ulid) -> HttpContext {
        HttpContext {
            keep_alive_backend: true,
            keep_alive_frontend: true,
            request_has_two_framings: false,
            request_has_trailers: false,
            response_has_two_framings: false,
            upgrade_closes_backend: false,
            backend_may_close: false,
            authenticates_connection: false,
            client_is_http10: false,
            sticky_session_found: None,
            method: None,
            authority: None,
            path: None,
            status: None,
            reason: None,
            user_agent: None,
            x_request_id: None,
            xff_chain: None,
            #[cfg(feature = "opentelemetry")]
            otel: None,
            closing: false,
            closes_after_grace: false,
            session_id: session_ulid,
            id: Ulid::generate(),
            backend_id: None,
            cluster_id: None,
            cluster_metrics_incarnation: Default::default(),
            affinity_key: None,
            protocol: TransportKind::HTTP,
            public_address: "127.0.0.1:0"
                .parse()
                .expect("the public address literal must parse"),
            session_address: None,
            sticky_name: String::new(),
            sticky_session: None,
            backend_address: None,
            tls_server_name: None,
            tls_cert_names: None,
            strict_sni_binding: false,
            elide_x_real_ip: false,
            send_x_real_ip: false,
            forwarded_headers: sozu_command_lib::proto::command::ForwardedHeaders::Both,
            elide_client_forwarding_headers: false,
            max_trailer_fields: 128,
            trailer_fields: 0,
            tls_version: None,
            tls_cipher: None,
            tls_alpn: None,
            sozu_id_header: String::from("Sozu-Id"),
            redirect_location: None,
            www_authenticate: None,
            original_authority: None,
            headers_response: Vec::new(),
            retry_after_seconds: None,
            frontend_redirect_template: None,
            redirect_status: None,
            tags: None,
            forwarding_hop: None,
            access_log_message: None,
            backends_unavailable: false,
            upgrade_requested: false,
            upgrade_offer: Vec::new(),
        }
    }

    /// `ConnectionH1`'s `Debug` renders the peer address the connection
    /// snapshotted at construction, not the transport address the kernel knows.
    ///
    /// This is the twin of `ConnectionH2`'s `Debug`, which already renders
    /// `peer_address` and names no socket at all. `ConnectionH1` was the last
    /// `Debug` in this module handing `mio::net::TcpStream`'s own `Debug` a
    /// `socket` field through `SocketHandler::socket_ref` — a local address, a
    /// peer address and a file descriptor — and so the last one whose rendered
    /// line could disagree with the `peer=` slot every `log_context!` line of
    /// the same connection already carries.
    ///
    /// Staged like
    /// [`log_context_renders_the_proxy_advertised_peer_not_the_load_balancer`]:
    /// a genuinely connected loopback socket whose live lookup is healthy and
    /// disagrees with the address its handler declares, which is the
    /// PROXY-protocol frontend's shape. This pins the VALUE rendered rather
    /// than a count — the two addresses differ, so only one of them can appear.
    ///
    /// To SEE THIS RED: in `impl Debug for H1Shell`, render
    /// `self.socket.socket_ref()` in place of the core. The rendered struct then
    /// carries the loopback address the socket is really connected to — the
    /// load balancer — so the first assertion fails on the missing advertised
    /// client and the second on the transport address being present.
    #[test]
    fn debug_renders_the_proxy_advertised_peer_not_the_transport_socket() {
        let (_listener, stream, live_peer) = connected_loopback_stream();
        let advertised = cached_peer();

        // Premise: the live lookup is healthy and disagrees with the declared
        // address, so the assertions below cannot pass for the wrong reason.
        assert_eq!(
            stream.peer_addr().ok(),
            Some(live_peer),
            "the test socket must be genuinely connected, so a live lookup succeeds"
        );
        assert_ne!(
            advertised, live_peer,
            "the declared and transport addresses must differ for this test to discriminate"
        );

        let session_ulid = Ulid::generate();
        let connection = h1_of(Connection::new_h1_server(
            session_ulid,
            SessionTcpStream::new(stream, session_ulid, Some(advertised)),
            Duration::from_secs(30),
        ));

        let rendered = format!("{connection:?}");

        assert!(
            rendered.contains(&format!("Some({advertised})")),
            "the ConnectionH1 Debug must render the declared peer: {rendered}"
        );
        assert!(
            !rendered.contains(&live_peer.to_string()),
            "the ConnectionH1 Debug must not render the transport address, which \
             is the load balancer on a PROXY frontend: {rendered}"
        );
    }

    // ── `backend_header_time`, the H1 half (sozu-proxy/sozu#426) ─────────
    //
    // DO NOT READ THESE TESTS AS COVERING H2. They drive
    // `H1Shell::readable` only. The H2 twin lives in
    // `ConnectionH2::handle_headers_frame` (`crates/proto/src/protocol/mux/h2.rs`) and
    // is pinned by its own test there.

    /// A `Position::Client` H1 backend connection whose stream is linked to a
    /// frontend, staged at the exact moment a real dial completes: the
    /// connection is `Connected`, `backend_connected` is armed, and not one
    /// response byte has arrived.
    ///
    /// Both loopback peers are returned and must be held for the whole test —
    /// dropping either tears the connection down and turns the next
    /// `readable()` into a forced disconnect instead of a parse.
    /// Held together rather than returned as a tuple, the way
    /// `LedgerFixture` (`crates/proto/src/protocol/mux/h2.rs`) is: the buffer pool and
    /// both loopback peers are lifetime ballast with no business in a test
    /// body, and a six-element tuple is `clippy::type_complexity`.
    struct BackendReadFixture {
        context: Context<crate::protocol::mux::test_support::TestListener>,
        frontend: Connection<mio::net::TcpStream>,
        client: H1Shell<mio::net::TcpStream>,
        backend_peer: std::net::TcpStream,
        _frontend_peer: std::net::TcpStream,
        _pool: Rc<RefCell<Pool>>,
    }

    fn linked_backend_connection() -> BackendReadFixture {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let mut context = test_context(&pool);
        context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the test pool must hand out stream buffers");

        let (front_socket, front_peer) = connected_socket();
        let frontend =
            Connection::new_h1_server(Ulid::generate(), front_socket, Duration::from_secs(60));

        let (back_socket, back_peer) = connected_socket();
        let session_ulid = Ulid::generate();
        let mut client = h1_of(Connection::new_h1_client(
            session_ulid,
            back_socket,
            "test-cluster".into(),
            test_backend_id(cached_peer()),
            Duration::from_secs(60),
        ));
        // `new_h1_client` opens in `Connecting`; move it the way a completed
        // dial does, so the read path runs its `Connected` accounting.
        if let Position::Client(_, _, status) = &mut client.position {
            *status = BackendStatus::Connected;
        }
        client.stream = Some(0);

        let stream = &mut context.streams[0];
        stream.state = StreamState::Linked(Token(1));
        stream.metrics.backend_id = Some("test-backend".into());
        stream.metrics.backend_start();
        stream.metrics.backend_connected();

        BackendReadFixture {
            context,
            frontend,
            client,
            backend_peer: back_peer,
            _frontend_peer: front_peer,
            _pool: pool,
        }
    }

    /// Hand `bytes` to the backend peer and drive `H1Shell::readable`
    /// until `done` holds, bounded.
    ///
    /// The loop is not a retry papering over a flaky assertion: a loopback
    /// write is a syscall away, not instantaneous, so a single `readable()`
    /// may legitimately see `WouldBlock` and read nothing. The bound is what
    /// keeps a genuine failure a failure instead of a hang.
    fn feed_backend<F>(
        peer: &mut std::net::TcpStream,
        client: &mut H1Shell<mio::net::TcpStream>,
        context: &mut Context<crate::protocol::mux::test_support::TestListener>,
        frontend: &mut Connection<mio::net::TcpStream>,
        bytes: &[u8],
        done: F,
    ) where
        F: Fn(&Context<crate::protocol::mux::test_support::TestListener>) -> bool,
    {
        peer.write_all(bytes)
            .expect("the loopback peer must accept the staged response bytes");
        for _ in 0..64 {
            client.readiness.event.insert(Ready::READABLE);
            client.readable(context, EndpointServer(frontend));
            if done(context) {
                return;
            }
        }
        panic!("the backend read path never reached the staged state");
    }

    /// The whole point of the metric, pinned as an ordering: the H1 backend
    /// time-to-first-header-byte instant is taken when the response HEADERS
    /// finish parsing, which is strictly before the response ENDS.
    ///
    /// Two phases, and the split is what makes this discriminating. After the
    /// headers alone (`Content-Length: 2`, body withheld) the header instant
    /// must already exist while `backend_stop` — the response-end marker every
    /// one of `ConnectionH1::handle_write`'s five sites owns — must still be
    /// absent. An instant placed at any of those sites cannot satisfy that.
    /// After the body, the instant must be UNCHANGED: the transition fires on
    /// the header -> body edge, not on every read.
    ///
    /// The ordering assertion is then `header_time <= response_time` on
    /// `Duration`s, not on the millisecond values the histogram stores: at
    /// millisecond resolution a fast test rounds both to 0 and the relation
    /// would hold however wrong the placement is.
    ///
    /// `backend_stop` is marked by the test rather than driven through
    /// `H1Shell::writable` because that pass calls
    /// `SessionMetrics::reset` immediately after its access log, which wipes
    /// every instant before a test could read one.
    ///
    /// To SEE THIS RED: move `parts.metrics.backend_headers_received();` out
    /// of the `!was_main_phase && self.position.is_client()` branch of
    /// `ConnectionH1::handle_read` and put it immediately after the
    /// `stream.metrics.backend_stop();` that precedes `Some("H1::Complete")`
    /// in `ConnectionH1::handle_write`. Phase one then reports no header time at
    /// all.
    #[test]
    fn the_h1_backend_header_instant_lands_on_the_headers_not_the_response_end() {
        let mut fixture = linked_backend_connection();
        let BackendReadFixture {
            context,
            frontend,
            client,
            backend_peer,
            ..
        } = &mut fixture;

        // Premise: nothing has been received, so neither instant can be stale.
        assert_eq!(context.streams[0].metrics.backend_header_time(), None);
        assert_eq!(context.streams[0].metrics.backend_stop, None);

        feed_backend(
            backend_peer,
            client,
            context,
            frontend,
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n",
            |context| context.streams[0].back.is_main_phase(),
        );

        let after_headers = context.streams[0]
            .metrics
            .backend_headers_received
            .expect("the response headers must arm the backend header instant");
        assert!(
            !context.streams[0].back.is_terminated(),
            "premise: the response is not over — its 2-byte body is still \
             outstanding, so this phase cannot be observing the response end"
        );
        assert_eq!(
            context.streams[0].metrics.backend_stop, None,
            "the response-end marker must still be absent while only the \
             headers have arrived"
        );

        feed_backend(backend_peer, client, context, frontend, b"ok", |context| {
            context.streams[0].back.is_terminated()
        });

        assert_eq!(
            context.streams[0].metrics.backend_headers_received,
            Some(after_headers),
            "the instant is taken on the header -> body edge, so the body \
             reads must not move it"
        );

        // What the `Some("H1::Complete")` arm of `ConnectionH1::handle_write` does
        // once the whole response has been forwarded.
        context.streams[0].metrics.backend_stop();

        let metrics = &context.streams[0].metrics;
        let header_time = metrics
            .backend_header_time()
            .expect("a completed H1 response must report a backend header time");
        let response_time = metrics
            .backend_response_time()
            .expect("a completed H1 response must report a backend response time");
        assert!(
            header_time <= response_time,
            "the first response-header byte arrives before the last response \
             byte: header_time {header_time:?} must not exceed response_time \
             {response_time:?}"
        );
    }

    // ── A backend that closes while its interim 1xx is still queued ─────────
    //
    // DO NOT READ THESE TESTS AS COVERING H2. They drive a `Position::Server`
    // `ConnectionH1` writing a backend's interim response. The H2 frontend
    // forwards an interim through its own converter.

    /// Stage a linked H1 backend that sent `interim` and closed before the
    /// frontend flushed it: the backend read parses the interim, the backend
    /// close ends the stream through `H1Shell::close`, and the frontend
    /// then runs one `writable` pass. Returns the pass's result, the stream
    /// state and whether the back buffer holds anything but an empty status
    /// line afterwards (a queued answer).
    fn frontend_write_after_an_interim_and_a_backend_close(
        interim: &[u8],
    ) -> (MuxResult, StreamState, bool) {
        let mut fixture = linked_backend_connection();
        let BackendReadFixture {
            context,
            frontend,
            client,
            backend_peer,
            ..
        } = &mut fixture;
        if let Connection::H1(server) = frontend {
            server.stream = Some(0);
        }

        feed_backend(
            backend_peer,
            client,
            context,
            frontend,
            interim,
            |context| context.streams[0].back.is_terminated(),
        );
        assert!(
            matches!(context.streams[0].state, StreamState::Linked(_)),
            "premise: the stream is still linked while the interim sits in the back buffer"
        );

        // The sweep of a dead backend: it ends the frontend's stream, and the
        // interim, parsed as terminated, is taken for a final response.
        client.close(context, EndpointServer(frontend));
        assert_eq!(
            context.streams[0].state,
            StreamState::Unlinked,
            "premise: the backend close ends the stream as a terminated response"
        );
        assert!(
            context.streams[0].back.is_terminated() && !context.streams[0].back.is_completed(),
            "premise: the interim has not been flushed to the client yet"
        );

        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let result = frontend.writable(context, EndpointClient(&mut router));
        (
            result,
            context.streams[0].state,
            !context.streams[0].back.is_initial(),
        )
    }

    /// A backend that sends `100 Continue` and closes before the frontend
    /// flushed it must not leave the request with no answer. A `100` arm of
    /// `ConnectionH1::handle_write` that only clears the response, once the 100
    /// is written, waits for a final response from a stream that is
    /// `Unlinked`: nothing ever answers and the client waits for the frontend
    /// timeout. The 102-199 arm right below it closes the session in the same
    /// state; the 100 arm must not leave the stream silent either: it closes,
    /// or it queues an answer.
    ///
    /// The 102 case is the control: it takes the arm that has the
    /// `Unlinked` branch, so it shows the harness reaches the interim
    /// handling and sees the close.
    #[test]
    fn a_backend_close_after_100_continue_does_not_leave_the_request_unanswered() {
        let (result, _, _) =
            frontend_write_after_an_interim_and_a_backend_close(b"HTTP/1.1 102 Processing\r\n\r\n");
        assert!(
            matches!(result, MuxResult::CloseSession),
            "control: an unlinked 102 closes the session, got {result:?}"
        );

        let (result, state, answer_queued) =
            frontend_write_after_an_interim_and_a_backend_close(b"HTTP/1.1 100 Continue\r\n\r\n");
        assert!(
            matches!(result, MuxResult::CloseSession) || answer_queued,
            "an unlinked stream whose backend is gone after the 100 must close the session \
             or queue an answer; got {result:?} with the stream {state:?} and nothing queued"
        );
    }

    /// The interim response of a backend that is gone ends the session after
    /// logging the request, and leaves nothing for `Mux::close` to log again:
    /// that teardown logs every open stream whose metrics still carry a start,
    /// and `Unlinked` is open, so a request logged here and not reset would be
    /// logged a second time as `session close`, counting its status bucket
    /// twice. Covers the 100, which shares the arm with the other interim
    /// responses once its stream is no longer linked.
    #[test]
    fn an_interim_response_whose_backend_is_gone_is_logged_once() {
        for interim in [
            &b"HTTP/1.1 100 Continue\r\n\r\n"[..],
            &b"HTTP/1.1 102 Processing\r\n\r\n"[..],
        ] {
            let mut fixture = linked_backend_connection();
            let BackendReadFixture {
                context,
                frontend,
                client,
                backend_peer,
                ..
            } = &mut fixture;
            if let Connection::H1(server) = frontend {
                server.stream = Some(0);
            }
            context.streams[0].metrics.service_start();
            feed_backend(
                backend_peer,
                client,
                context,
                frontend,
                interim,
                |context| context.streams[0].back.is_terminated(),
            );
            client.close(context, EndpointServer(frontend));
            assert!(
                context.streams[0].metrics.start.is_some(),
                "premise: the request has not been logged yet"
            );

            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            let result = frontend.writable(context, EndpointClient(&mut router));
            let label = String::from_utf8_lossy(interim);
            assert!(
                matches!(result, MuxResult::CloseSession),
                "{label:?}: premise: the session ends, got {result:?}"
            );
            assert!(
                context.streams[0].state.is_open(),
                "{label:?}: premise: the stream is still open for `Mux::close` to visit"
            );
            assert!(
                context.streams[0].metrics.start.is_none(),
                "{label:?}: the request was logged by the interim arm; `Mux::close` must not \
                 find it still carrying a start and log it again"
            );
        }
    }

    /// A TLS frontend defers the close of the session behind its pending
    /// `close_notify`, and `writable` runs again on the same connection once
    /// that flush went through. The interim arm that closes for a backend that
    /// is gone must take the `closing-context` exit on that second pass, as the
    /// close of a completed response does
    /// (`a_deferred_tls_close_completes_the_response_once`): left to run again
    /// it would log the request a second time as `H1::Interim` and count its
    /// status bucket twice.
    #[test]
    fn a_deferred_tls_close_after_an_interim_response_logs_the_request_once() {
        const BACKEND: Token = Token(1);
        for interim in [
            &b"HTTP/1.1 100 Continue\r\n\r\n"[..],
            &b"HTTP/1.1 102 Processing\r\n\r\n"[..],
        ] {
            let (results_sender, results_receiver) = std::sync::mpsc::channel();
            let output = crate::capture_test_logs(move || {
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
                let mut context = test_context(&pool);
                context
                    .create_stream(Ulid::generate(), 1 << 16)
                    .expect("the test pool must hand out stream buffers");
                let (front_socket, _front_peer) = connected_socket();
                let mut frontend = Connection::new_h1_server(
                    Ulid::generate(),
                    PendingCloseNotifySocket {
                        stream: front_socket,
                        closing: false,
                    },
                    Duration::from_secs(60),
                );
                if let Connection::H1(server) = &mut frontend {
                    server.stream = Some(0);
                }
                let (back_socket, mut back_peer) = connected_socket();
                let backend_ulid = Ulid::generate();
                let mut client = h1_of(Connection::new_h1_client(
                    backend_ulid,
                    SessionTcpStream::new(back_socket, backend_ulid, None),
                    "test-cluster".into(),
                    test_backend_id(cached_peer()),
                    Duration::from_secs(60),
                ));
                if let Position::Client(_, _, status) = &mut client.position {
                    *status = BackendStatus::KeepAlive;
                }
                assert!(
                    client.start_stream(0, &mut context),
                    "premise: the backend must accept the request"
                );
                let stream = &mut context.streams[0];
                stream.state = StreamState::Linked(BACKEND);
                stream.front.parsing_phase = kawa::ParsingPhase::Terminated;
                stream.metrics.service_start();
                stream.metrics.backend_id = Some("test-backend".into());
                stream.metrics.backend_start();
                stream.metrics.backend_connected();

                back_peer
                    .write_all(interim)
                    .expect("the loopback backend peer must accept the interim response");
                for _ in 0..64 {
                    client.readiness.event.insert(Ready::READABLE);
                    client.readable(&mut context, EndpointServer(&mut frontend));
                    if context.streams[0].back.is_terminated() {
                        break;
                    }
                }
                assert!(
                    context.streams[0].back.is_terminated(),
                    "premise: the interim response must be read whole"
                );
                // The sweep of the dead backend ends the stream as a
                // terminated response before the interim was flushed.
                client.close(&mut context, EndpointServer(&mut frontend));
                assert_eq!(
                    context.streams[0].state,
                    StreamState::Unlinked,
                    "premise: the backend close ends the stream"
                );

                let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
                let mut results = Vec::new();
                for _ in 0..2 {
                    frontend.readiness_mut().event.insert(Ready::WRITABLE);
                    results.push(frontend.writable(&mut context, EndpointClient(&mut router)));
                }
                results_sender
                    .send(results)
                    .expect("the test thread must report its results");
            });

            let label = String::from_utf8_lossy(interim);
            let results = results_receiver
                .recv()
                .expect("the test thread must report its results");
            assert!(
                matches!(results[0], MuxResult::Continue),
                "{label:?}: the first pass defers the close behind the pending close_notify, got {:?}",
                results[0]
            );
            assert!(
                matches!(results[1], MuxResult::CloseSession),
                "{label:?}: once close_notify is flushed the session closes, got {:?}",
                results[1]
            );
            let logged = output
                .lines()
                .filter(|line| line.contains("H1::Interim"))
                .count();
            assert_eq!(
                logged, 1,
                "{label:?}: the request must be logged once, got: {output}"
            );
        }
    }

    // ── A backend that goes away mid-response without an EOF ────────────────
    //
    // DO NOT READ THESE TESTS AS COVERING H2. They drive the `Position::Server`
    // `ConnectionH1::end_stream`. The H2 frontend takes the same decision in
    // `ConnectionH2::end_stream`, which already errors or terminates the stream.

    /// A backend that announced `Connection: close` and is lost mid-response
    /// without a clean EOF (a socket error such as `ETIMEDOUT` is read as
    /// `SocketResult::Error`, which `ConnectionH1::handle_read` does not turn
    /// into an end of body) is swept by `Mux::ready_inner`, which ends the
    /// frontend's stream with `end_stream_decision` answering `CloseDelimited`.
    /// The H1 frontend must then cut the response (Error phase), as
    /// `ConnectionH2::end_stream` does: a body short of its `Content-Length`,
    /// and a close-delimited one, which only an EOF ends (RFC 9112 §8). An H1
    /// arm that only unlinks the stream leaves the response in its body phase,
    /// neither ended nor failed, and `writable` has no exit for it until the
    /// frontend timeout.
    #[test]
    fn an_h1_frontend_ends_a_response_whose_close_delimited_backend_is_gone() {
        // (response bytes, the response must be cut, not cleanly terminated)
        let cases: [(&[u8], bool); 2] = [
            (
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 10\r\n\r\nabcd",
                true,
            ),
            (b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabcd", true),
        ];
        let mut failures = Vec::new();
        for (response, truncated) in cases {
            let mut fixture = linked_backend_connection();
            let BackendReadFixture {
                context,
                frontend,
                client,
                backend_peer,
                ..
            } = &mut fixture;
            if let Connection::H1(server) = frontend {
                server.stream = Some(0);
            }
            context.streams[0].context.keep_alive_backend = false;

            feed_backend(
                backend_peer,
                client,
                context,
                frontend,
                response,
                |context| {
                    context.streams[0].back.is_main_phase()
                        && context.streams[0].back.storage.unparsed_data().is_empty()
                },
            );
            assert!(
                !context.streams[0].back.is_terminated() && !context.streams[0].back.is_error(),
                "premise: the response is cut in its body phase, got {:?}",
                context.streams[0].back.parsing_phase
            );

            // The sweep of a dead backend, as in the 1xx test above.
            client.close(context, EndpointServer(frontend));
            assert_eq!(
                context.streams[0].state,
                StreamState::Unlinked,
                "premise: the backend close reached the frontend's end_stream"
            );

            let back = &context.streams[0].back;
            let ended = if truncated {
                back.is_error()
            } else {
                back.is_terminated()
            };
            if !ended {
                failures.push(format!(
                    "{}: left in {:?}, expected {}",
                    String::from_utf8_lossy(response).escape_debug(),
                    back.parsing_phase,
                    if truncated { "Error" } else { "Terminated" }
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "the H1 frontend must end a response whose close-delimited backend is gone: {failures:#?}"
        );
    }

    // ── The access log of a request the parse rejected (sozu-proxy/sozu#1085) ──
    //
    // DO NOT READ THESE TESTS AS COVERING H2. They drive a `Position::Server`
    // `ConnectionH1` only. An H2 request whose field block
    // `kawa::h2::headers::decode_head` refuses takes another path,
    // `record_rejected_request`
    // (`crates/kawa/src/protocol/h2/headers.rs`), and is covered by the
    // `h2` tests beside `rejected_request_line`
    // (`crates/proto/src/protocol/mux/stream.rs`).

    /// Drive `request` through a real `Position::Server` `ConnectionH1`, the
    /// way a client socket does: `readable` until the parse is rejected, then
    /// `writable` until the 400 is written and its access log emitted.
    /// Returns every log line the run produced.
    ///
    /// Driving both halves, rather than calling `Stream::generate_access_log`
    /// on a staged stream, is what makes these tests say which site emits the
    /// line and that the request bytes are still in the front buffer when it
    /// does.
    ///
    /// The loops are bounded for the reason `feed_backend` gives: a loopback
    /// write is a syscall away, not instantaneous.
    fn access_log_of_a_rejected_h1_request(request: &'static [u8]) -> String {
        crate::capture_test_logs(move || {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let mut context = test_context(&pool);
            context
                .create_stream(Ulid::generate(), 1 << 16)
                .expect("the test pool must hand out stream buffers");
            let (front_socket, mut front_peer) = connected_socket();
            let mut server = h1_of(Connection::new_h1_server(
                Ulid::generate(),
                front_socket,
                Duration::from_secs(60),
            ));
            server.stream = Some(0);
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

            front_peer
                .write_all(request)
                .expect("the loopback peer must accept the staged request bytes");
            for _ in 0..64 {
                server.readiness.event.insert(Ready::READABLE);
                server.readable(&mut context, EndpointClient(&mut router));
                if context.streams[0].front.is_error() {
                    break;
                }
            }
            assert!(
                context.streams[0].front.is_error(),
                "premise: the staged request must be rejected by the parse"
            );
            assert_eq!(
                context.streams[0].context.method, None,
                "premise: the rejection happened before `HttpContext` captured \
                 the request line, which is the whole defect"
            );

            // `ConnectionH1::handle_write` resets the stream metrics right after
            // it emits the access log, so a cleared start instant is the
            // observable "the line went out".
            for _ in 0..64 {
                server.readiness.event.insert(Ready::WRITABLE);
                server.writable(&mut context, EndpointClient(&mut router));
                if context.streams[0].metrics.start.is_none() {
                    break;
                }
            }
        })
    }

    /// A request that fails to parse after its response started on the wire
    /// (a backend answering early and streaming its body while the client
    /// still uploads a chunked body, then a malformed chunk) must cut that
    /// response, never splice a complete `HTTP/1.1 400` into its body, which
    /// the client would read as part of the first response.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_read`, delete the
    /// `Position::Server if stream.back.consumed` arm. The 400 is then
    /// written: `no 400 may follow a response already on the wire`.
    #[test]
    fn a_request_error_after_the_response_started_cuts_it_instead_of_splicing_a_400() {
        use std::io::Read;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let mut context = test_context(&pool);
        context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the test pool must hand out stream buffers");
        let (front_socket, mut front_peer) = connected_socket();
        front_peer
            .set_nonblocking(true)
            .expect("the loopback peer must switch to non-blocking");
        let mut server = h1_of(Connection::new_h1_server(
            Ulid::generate(),
            front_socket,
            Duration::from_secs(60),
        ));
        server.stream = Some(0);
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        // The early response already put bytes on the client's wire.
        context.streams[0].back.consumed = true;

        front_peer
            .write_all(
                b"POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\nZZ\r\n",
            )
            .expect("the loopback peer must accept the staged request bytes");
        let mut result = MuxResult::Continue;
        for _ in 0..64 {
            server.readiness.event.insert(Ready::READABLE);
            result = server.readable(&mut context, EndpointClient(&mut router));
            if context.streams[0].front.is_error() {
                break;
            }
        }
        assert!(
            context.streams[0].front.is_error(),
            "premise: the malformed chunk must be rejected by the parse"
        );

        let mut received = Vec::new();
        for _ in 0..16 {
            server.readiness.event.insert(Ready::WRITABLE);
            if server.readiness.filter_interest().is_writable() {
                server.writable(&mut context, EndpointClient(&mut router));
            }
            let mut buf = [0u8; 4096];
            if let Ok(n) = front_peer.read(&mut buf) {
                received.extend_from_slice(&buf[..n]);
            }
        }
        assert!(
            !received.windows(12).any(|w| w == b"HTTP/1.1 400"),
            "no 400 may follow a response already on the wire, got {:?}",
            String::from_utf8_lossy(&received)
        );
        assert_ne!(
            context.streams[0].context.status,
            Some(400),
            "the started response must not be replaced by a 400"
        );
        assert!(
            context.streams[0].back.is_error() && matches!(result, MuxResult::CloseSession),
            "the response is cut and the session closes, got {:?} / {:?}",
            context.streams[0].back.parsing_phase,
            result
        );
    }

    /// A request that fails to parse after its stream was linked, and after
    /// the backend's complete response already started on the wire, cuts that
    /// response and also ends the backend stream (sozu-proxy/sozu#1716). The
    /// backend connection holds part of the rejected request, so it must leave
    /// the `backend_streams` reverse index and be disconnected. It must not stay
    /// attached to the stream slot, and must not go back to the keep-alive pool,
    /// although its response is complete.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_read`, delete the block of the
    /// `Position::Server if stream.back.consumed` arm that clears
    /// `keep_alive_backend` and calls `endpoint.end_stream`. The reverse index
    /// then still lists the stream: `the rejected stream must leave the
    /// backend reverse index`. Keeping `end_stream` but not the flag instead
    /// pools the connection: `a backend holding part of a rejected request
    /// must be disconnected, not pooled`.
    #[test]
    fn a_request_error_after_a_linked_response_started_ends_the_backend_stream() {
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let mut context = test_context(&pool);
        context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the test pool must hand out stream buffers");
        let (front_socket, mut front_peer) = connected_socket();
        let mut frontend =
            Connection::new_h1_server(Ulid::generate(), front_socket, Duration::from_secs(60));
        if let Connection::H1(server) = &mut frontend {
            server.stream = Some(0);
        }
        let (back_socket, mut back_peer) = connected_socket();
        let backend_ulid = Ulid::generate();
        let mut client = h1_of(Connection::new_h1_client(
            backend_ulid,
            SessionTcpStream::new(back_socket, backend_ulid, None),
            "test-cluster".into(),
            test_backend_id(cached_peer()),
            Duration::from_secs(60),
        ));
        if let Position::Client(_, _, status) = &mut client.position {
            *status = BackendStatus::KeepAlive;
        }
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        // The request head and a first chunk: the stream is routed.
        front_peer
            .write_all(
                b"POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nHello\r\n",
            )
            .expect("the loopback peer must accept the staged request head");
        for _ in 0..64 {
            frontend.readiness_mut().event.insert(Ready::READABLE);
            frontend.readable(&mut context, EndpointClient(&mut router));
            if context.streams[0].state == StreamState::Link {
                break;
            }
        }
        assert_eq!(
            context.streams[0].state,
            StreamState::Link,
            "premise: the request head must be parsed and queued for linking"
        );

        // What the router does with a pooled backend connection.
        assert!(
            client.start_stream(0, &mut context),
            "premise: the pooled backend must accept the stream"
        );
        context.link_stream(0, BACKEND);
        router.backends.insert(BACKEND, Connection::H1(client));

        // The backend answers early and completely, and that response has
        // started on the client's wire.
        back_peer
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .expect("the loopback backend peer must accept the response");
        for _ in 0..64 {
            let Some(backend) = router.backends.get_mut(&BACKEND) else {
                unreachable!("the backend was inserted")
            };
            backend.readiness_mut().event.insert(Ready::READABLE);
            backend.readable(&mut context, EndpointServer(&mut frontend));
            if context.streams[0].back.is_terminated() {
                break;
            }
        }
        assert!(
            context.streams[0].back.is_terminated(),
            "premise: the backend response must be read whole"
        );
        context.streams[0].back.consumed = true;

        // A malformed chunk-size line rejects the request.
        front_peer
            .write_all(b"ZZ\r\n")
            .expect("the loopback peer must accept the malformed chunk");
        let mut result = MuxResult::Continue;
        for _ in 0..64 {
            frontend.readiness_mut().event.insert(Ready::READABLE);
            result = frontend.readable(&mut context, EndpointClient(&mut router));
            if context.streams[0].front.is_error() {
                break;
            }
        }
        assert!(
            context.streams[0].front.is_error(),
            "premise: the malformed chunk must be rejected by the parse"
        );
        assert!(
            matches!(result, MuxResult::CloseSession),
            "the started response is cut and the session closes, got {result:?}"
        );

        assert!(
            context
                .backend_streams
                .get(&BACKEND)
                .is_none_or(|ids| !ids.contains(&0)),
            "the rejected stream must leave the backend reverse index"
        );
        let Some(Connection::H1(client)) = router.backends.get(&BACKEND) else {
            unreachable!("the backend was inserted as H1")
        };
        assert_eq!(
            client.stream, None,
            "the backend connection must no longer carry the rejected stream"
        );
        assert!(
            matches!(
                client.position,
                Position::Client(_, _, BackendStatus::Disconnecting)
            ),
            "a backend holding part of a rejected request must be disconnected, not pooled"
        );
    }

    /// A request that fails to parse after its stream was linked, before any
    /// byte of the response reached the client, is answered 400 and also ends
    /// the backend stream (sozu-proxy/sozu#1716). The backend connection holds
    /// part of the rejected request, so it must leave the `backend_streams`
    /// reverse index and be disconnected, not stay attached to the stream slot
    /// nor go back to the keep-alive pool, although its response is complete.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_read`, delete the block of the
    /// `Position::Server` arm (the one that answers 400) that clears the
    /// response and calls `endpoint.end_stream`. The reverse index then still
    /// lists the stream: `the rejected stream must leave the backend reverse
    /// index`.
    #[test]
    fn a_request_error_answered_400_after_linking_ends_the_backend_stream() {
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let mut context = test_context(&pool);
        context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the test pool must hand out stream buffers");
        let (front_socket, mut front_peer) = connected_socket();
        let mut frontend =
            Connection::new_h1_server(Ulid::generate(), front_socket, Duration::from_secs(60));
        if let Connection::H1(server) = &mut frontend {
            server.stream = Some(0);
        }
        let (back_socket, mut back_peer) = connected_socket();
        let backend_ulid = Ulid::generate();
        let mut client = h1_of(Connection::new_h1_client(
            backend_ulid,
            SessionTcpStream::new(back_socket, backend_ulid, None),
            "test-cluster".into(),
            test_backend_id(cached_peer()),
            Duration::from_secs(60),
        ));
        if let Position::Client(_, _, status) = &mut client.position {
            *status = BackendStatus::KeepAlive;
        }
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        // The request head and a first chunk: the stream is routed.
        front_peer
            .write_all(
                b"POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nHello\r\n",
            )
            .expect("the loopback peer must accept the staged request head");
        for _ in 0..64 {
            frontend.readiness_mut().event.insert(Ready::READABLE);
            frontend.readable(&mut context, EndpointClient(&mut router));
            if context.streams[0].state == StreamState::Link {
                break;
            }
        }
        assert_eq!(
            context.streams[0].state,
            StreamState::Link,
            "premise: the request head must be parsed and queued for linking"
        );

        // What the router does with a pooled backend connection.
        assert!(
            client.start_stream(0, &mut context),
            "premise: the pooled backend must accept the stream"
        );
        context.link_stream(0, BACKEND);
        router.backends.insert(BACKEND, Connection::H1(client));

        // The backend answers early and completely, but no byte of that
        // response has reached the client yet.
        back_peer
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .expect("the loopback backend peer must accept the response");
        for _ in 0..64 {
            let Some(backend) = router.backends.get_mut(&BACKEND) else {
                unreachable!("the backend was inserted")
            };
            backend.readiness_mut().event.insert(Ready::READABLE);
            backend.readable(&mut context, EndpointServer(&mut frontend));
            if context.streams[0].back.is_terminated() {
                break;
            }
        }
        assert!(
            context.streams[0].back.is_terminated(),
            "premise: the backend response must be read whole"
        );
        assert!(
            !context.streams[0].back.consumed,
            "premise: the response must not have started on the client's wire"
        );

        // A malformed chunk-size line rejects the request.
        front_peer
            .write_all(b"ZZ\r\n")
            .expect("the loopback peer must accept the malformed chunk");
        let mut result = MuxResult::Continue;
        for _ in 0..64 {
            frontend.readiness_mut().event.insert(Ready::READABLE);
            result = frontend.readable(&mut context, EndpointClient(&mut router));
            if context.streams[0].front.is_error() {
                break;
            }
        }
        assert!(
            context.streams[0].front.is_error(),
            "premise: the malformed chunk must be rejected by the parse"
        );
        assert!(
            matches!(result, MuxResult::Continue),
            "the request is answered 400 on the client connection, got {result:?}"
        );

        assert!(
            context
                .backend_streams
                .get(&BACKEND)
                .is_none_or(|ids| !ids.contains(&0)),
            "the rejected stream must leave the backend reverse index"
        );
        let Some(Connection::H1(client)) = router.backends.get(&BACKEND) else {
            unreachable!("the backend was inserted as H1")
        };
        assert_eq!(
            client.stream, None,
            "the backend connection must no longer carry the rejected stream"
        );
        assert!(
            matches!(
                client.position,
                Position::Client(_, _, BackendStatus::Disconnecting)
            ),
            "a backend holding part of a rejected request must be disconnected, not pooled"
        );
    }

    /// The access log of an H1 request carries the frontend round-trip time,
    /// the connection's one sample, taken here because this is its first
    /// line, and no backend one when the request never reached a backend.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_write`, at the `H1::Complete`
    /// access log that writes the rejected request's 400, replace the
    /// `endpoint.local_rtt()` of `client_rtt` with `None`. The
    /// line then carries `-` in that cell and the first assertion fails.
    #[test]
    fn the_h1_access_log_carries_the_frontend_rtt() {
        let output =
            access_log_of_a_rejected_h1_request(b"GET /rtt HTTP/1.1\r\nBad Header: x\r\n\r\n");
        let line = output
            .lines()
            .find(|line| line.contains("GET /rtt 400"))
            .unwrap_or_else(|| panic!("the 400 must be logged, got: {output}"));
        let cells: Vec<&str> = line
            .split_whitespace()
            .find_map(|token| {
                let cells: Vec<&str> = token.split('/').collect();
                (cells.len() == 5).then_some(cells)
            })
            .unwrap_or_else(|| panic!("the line must carry the five durations: {line}"));
        assert_ne!(
            cells[3], "-",
            "the H1 access log must carry the frontend client_rtt, got: {line}"
        );
        assert_eq!(
            cells[4], "-",
            "a request that never reached a backend has no server_rtt, got: {line}"
        );
    }

    /// Twenty keep-alive requests on one frontend connection, each answered
    /// through the same backend connection taken back out of the keep-alive
    /// pool, cost one `getsockopt(TCP_INFO)` per side — not one per request
    /// and side — and every one of the twenty access lines still carries both
    /// RTTs, the same value on each line.
    ///
    /// Driven through the real `H1::Complete` site of
    /// `ConnectionH1::handle_write` and the real `EndpointClient::peer_rtt`, with
    /// the backend recycled by `ConnectionH1::end_stream` and
    /// `ConnectionH1::start_stream` exactly as a `Mux` does between two
    /// requests. The request side is staged rather than parsed: what is under
    /// test is the log emission, not routing.
    ///
    /// TO SEE THIS RED: in `memoized_rtt` (`crates/proto/src/protocol/mux/mod.rs`),
    /// delete the early return on `memo.get()`. Every request then reads both
    /// sockets again and the count assertion fails with `left: 40`,
    /// `right: 2`.
    #[test]
    fn keep_alive_requests_read_tcp_info_once_per_connection() {
        const REQUESTS: usize = 20;
        const BACKEND: Token = Token(1);
        let (reads_sender, reads_receiver) = std::sync::mpsc::channel();

        let output = crate::capture_test_logs(move || {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let mut context = test_context(&pool);
            context
                .create_stream(Ulid::generate(), 1 << 16)
                .expect("the test pool must hand out stream buffers");
            let (front_socket, mut front_peer) = connected_socket();
            front_peer
                .set_nonblocking(true)
                .expect("the frontend peer is drained without blocking");
            let mut frontend =
                Connection::new_h1_server(Ulid::generate(), front_socket, Duration::from_secs(60));
            let (back_socket, mut back_peer) = connected_socket();
            let backend_ulid = Ulid::generate();
            let mut client = h1_of(Connection::new_h1_client(
                backend_ulid,
                SessionTcpStream::new(back_socket, backend_ulid, None),
                "test-cluster".into(),
                test_backend_id(cached_peer()),
                Duration::from_secs(60),
            ));
            // The first request finds the connection freshly dialled; every
            // later one takes it back out of the pool through `start_stream`.
            if let Position::Client(_, _, status) = &mut client.position {
                *status = BackendStatus::KeepAlive;
            }
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            router.backends.insert(BACKEND, Connection::H1(client));

            let before = tcp_info_reads();
            let mut drained = [0u8; 4096];
            for request in 0..REQUESTS {
                let Some(Connection::H1(client)) = router.backends.get_mut(&BACKEND) else {
                    unreachable!("the backend was inserted as H1")
                };
                assert!(
                    client.start_stream(0, &mut context),
                    "premise: the pooled backend must accept request {request}"
                );
                let stream = &mut context.streams[0];
                stream.state = StreamState::Linked(BACKEND);
                stream.context.keep_alive_frontend = true;
                // The staged request is complete and fully written: only then
                // may either connection outlive it (sozu-proxy/sozu#1721).
                stream.front.parsing_phase = kawa::ParsingPhase::Terminated;
                stream.metrics.service_start();
                stream.metrics.backend_id = Some("test-backend".into());
                stream.metrics.backend_start();
                stream.metrics.backend_connected();

                back_peer
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .expect("the loopback backend peer must accept the response");
                for _ in 0..64 {
                    client.readiness.event.insert(Ready::READABLE);
                    client.readable(&mut context, EndpointServer(&mut frontend));
                    if context.streams[0].back.is_terminated() {
                        break;
                    }
                }
                assert!(
                    context.streams[0].back.is_terminated(),
                    "premise: response {request} must be read whole"
                );

                for _ in 0..64 {
                    frontend.readiness_mut().event.insert(Ready::WRITABLE);
                    frontend.writable(&mut context, EndpointClient(&mut router));
                    if context.streams[0].metrics.start.is_none() {
                        break;
                    }
                }
                assert_eq!(
                    context.streams[0].state,
                    StreamState::Idle,
                    "premise: request {request} must complete through the \
                     keep-alive branch of `H1::Complete`"
                );
                while let Ok(read) = std::io::Read::read(&mut front_peer, &mut drained) {
                    if read == 0 {
                        break;
                    }
                }
            }
            reads_sender
                .send(tcp_info_reads() - before)
                .expect("the test thread must report its TCP_INFO reads");
        });

        let lines: Vec<&str> = output
            .lines()
            .filter(|line| line.contains("H1::Complete"))
            .collect();
        assert_eq!(
            lines.len(),
            REQUESTS,
            "every request must be logged, got: {output}"
        );
        let mut rtts = Vec::with_capacity(REQUESTS);
        for line in &lines {
            let cells: Vec<&str> = line
                .split_whitespace()
                .find_map(|token| {
                    let cells: Vec<&str> = token.split('/').collect();
                    (cells.len() == 5).then_some(cells)
                })
                .unwrap_or_else(|| panic!("the line must carry the five durations: {line}"));
            assert_ne!(cells[3], "-", "every line must carry client_rtt: {line}");
            assert_ne!(cells[4], "-", "every line must carry server_rtt: {line}");
            rtts.push((cells[3], cells[4]));
        }
        assert_eq!(
            reads_receiver
                .recv()
                .expect("the test thread must report its TCP_INFO reads"),
            2,
            "{REQUESTS} keep-alive requests must read TCP_INFO once for the \
             frontend and once for the backend"
        );
        assert!(
            rtts.windows(2).all(|pair| pair[0] == pair[1]),
            "every request of one connection reports that connection's one \
             sample, got: {rtts:?}"
        );
    }

    /// The access-log tags of the frontend that matched one request of a
    /// keep-alive connection belong to that request alone. The routing layer
    /// stashes them in `HttpContext::tags` only once a frontend matched, so a
    /// later request of the same connection that is refused before routing (an
    /// unknown host, a TLS SNI/authority mismatch) has no matched frontend and
    /// must log through the listener fallback, as `Stream::generate_access_log`
    /// documents. `HttpContext::reset` (`crates/proto/src/protocol/kawa_h1/editor.rs`)
    /// clears `tags` for that reason: a `reset` that kept them would log that
    /// request with the previous request's tags.
    ///
    /// Driven through the real `H1::Complete` site of
    /// `ConnectionH1::handle_write`, which recycles the stream for the next request
    /// of the connection, twice. Routing is staged: the first request carries
    /// the tags the router would have stashed for its frontend, the second
    /// carries none because the router never ran for it.
    #[test]
    fn a_keep_alive_request_refused_before_routing_does_not_log_the_previous_requests_tags() {
        const BACKEND: Token = Token(1);
        const PREVIOUS_FRONTEND_TAG: &str = "frontend-of-request-one=alpha";

        let output = crate::capture_test_logs(move || {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let mut context = test_context(&pool);
            context
                .create_stream(Ulid::generate(), 1 << 16)
                .expect("the test pool must hand out stream buffers");
            let (front_socket, mut front_peer) = connected_socket();
            front_peer
                .set_nonblocking(true)
                .expect("the frontend peer is drained without blocking");
            let mut frontend =
                Connection::new_h1_server(Ulid::generate(), front_socket, Duration::from_secs(60));
            let (back_socket, mut back_peer) = connected_socket();
            let backend_ulid = Ulid::generate();
            let mut client = h1_of(Connection::new_h1_client(
                backend_ulid,
                SessionTcpStream::new(back_socket, backend_ulid, None),
                "test-cluster".into(),
                test_backend_id(cached_peer()),
                Duration::from_secs(60),
            ));
            if let Position::Client(_, _, status) = &mut client.position {
                *status = BackendStatus::KeepAlive;
            }
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            router.backends.insert(BACKEND, Connection::H1(client));

            let mut drained = [0u8; 4096];
            for request in 0..2 {
                let Some(Connection::H1(client)) = router.backends.get_mut(&BACKEND) else {
                    unreachable!("the backend was inserted as H1")
                };
                assert!(
                    client.start_stream(0, &mut context),
                    "premise: the pooled backend must accept request {request}"
                );
                let stream = &mut context.streams[0];
                stream.state = StreamState::Linked(BACKEND);
                stream.context.keep_alive_frontend = true;
                if request == 0 {
                    // What `route_from_request` stashes once a frontend
                    // matched. The second request is refused before routing,
                    // so nothing stashes anything for it.
                    stream.context.tags = Some(Rc::new(sozu_command::logging::CachedTags::new(
                        std::collections::BTreeMap::from([(
                            "frontend-of-request-one".to_owned(),
                            "alpha".to_owned(),
                        )]),
                    )));
                } else {
                    stream.context.authority = Some("unknown.example.com".to_owned());
                }
                stream.front.parsing_phase = kawa::ParsingPhase::Terminated;
                stream.metrics.service_start();
                stream.metrics.backend_id = Some("test-backend".into());
                stream.metrics.backend_start();
                stream.metrics.backend_connected();

                back_peer
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .expect("the loopback backend peer must accept the response");
                for _ in 0..64 {
                    client.readiness.event.insert(Ready::READABLE);
                    client.readable(&mut context, EndpointServer(&mut frontend));
                    if context.streams[0].back.is_terminated() {
                        break;
                    }
                }
                assert!(
                    context.streams[0].back.is_terminated(),
                    "premise: response {request} must be read whole"
                );

                for _ in 0..64 {
                    frontend.readiness_mut().event.insert(Ready::WRITABLE);
                    frontend.writable(&mut context, EndpointClient(&mut router));
                    if context.streams[0].metrics.start.is_none() {
                        break;
                    }
                }
                assert_eq!(
                    context.streams[0].state,
                    StreamState::Idle,
                    "premise: request {request} must complete through the \
                     keep-alive branch of `H1::Complete`"
                );
                while let Ok(read) = std::io::Read::read(&mut front_peer, &mut drained) {
                    if read == 0 {
                        break;
                    }
                }
            }
        });

        let lines: Vec<&str> = output
            .lines()
            .filter(|line| line.contains("H1::Complete"))
            .collect();
        assert_eq!(
            lines.len(),
            2,
            "every request must be logged, got: {output}"
        );
        assert!(
            lines[0].contains(PREVIOUS_FRONTEND_TAG),
            "premise: the routed request logs its frontend's tags: {}",
            lines[0]
        );
        assert!(
            !lines[1].contains(PREVIOUS_FRONTEND_TAG),
            "a request refused before routing has no matched frontend and \
             must not log the previous request's tags: {}",
            lines[1]
        );
    }

    /// A backend connection that carried the trailers of a request gets no other
    /// request: a backend that does not read them takes them for the next one,
    /// and its answer would pass for the one of the request pooled here. The
    /// trailers that Sōzu leaves out do not count.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::end_stream`, drop
    /// `&& !stream_context.request_has_trailers`.
    #[test]
    fn a_backend_that_was_sent_trailers_is_not_pooled() {
        const HEAD: &str = "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n";
        // (what comes behind the head, pass by pass, pooled?)
        for (passes, expect_pooled) in [
            (&["5\r\nhello\r\n0\r\n\r\n"][..], true),
            (&["5\r\nhello\r\n0\r\nX-Sum: 1\r\n\r\n"], false),
            (&["5\r\nhello\r\n0\r\nHost: b\r\n\r\n"], true),
            (&["0\r\nHost: b\r\nX-Sum: 1\r\nHost: b\r\n", "\r\n"], false),
            (&["0\r\nHost: b\r\n", "X-Sum: 1\r\n", "\r\n"], false),
        ] {
            let mut fixture = linked_backend_connection();
            let BackendReadFixture {
                context,
                frontend,
                client,
                ..
            } = &mut fixture;
            for bytes in [HEAD].iter().chain(passes) {
                let stream = &mut context.streams[0];
                stream
                    .front
                    .storage
                    .write_all(bytes.as_bytes())
                    .expect("the request must fit in its buffer");
                let blocks_before_parse = stream.front.blocks.len();
                kawa::h1::parse(&mut stream.front, &mut stream.context);
                stream
                    .context
                    .filter_request_trailers(&mut stream.front, blocks_before_parse);
                client.readiness.event.insert(Ready::WRITABLE);
                client.writable(context, EndpointServer(frontend));
            }
            let stream = &mut context.streams[0];
            assert!(
                stream.front.is_terminated() && stream.front.is_completed(),
                "premise: the whole request {passes:?} was written"
            );
            stream.back.parsing_phase = kawa::ParsingPhase::Terminated;

            client.end_stream(0, context);

            assert_eq!(
                matches!(
                    client.position,
                    Position::Client(_, _, BackendStatus::KeepAlive)
                ),
                expect_pooled,
                "{passes:?} must {}pool the backend connection",
                if expect_pooled { "" } else { "not " }
            );
            // The next request of the client starts anew.
            let next = &mut context.streams[0].context;
            next.reset(Ulid::generate());
            assert!(!next.request_has_trailers);
        }
    }

    /// The trailers of a response go to the client: they say nothing of the
    /// backend connection, which is pooled as behind any other response.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::poll_write_target`, drop
    /// `self.position.is_client() &&`.
    #[test]
    fn the_trailers_of_a_response_do_not_count_for_its_backend() {
        let mut fixture = linked_backend_connection();
        let BackendReadFixture {
            context, frontend, ..
        } = &mut fixture;
        let Connection::H1(server) = frontend else {
            unreachable!("new_h1_server builds an H1 connection");
        };
        server.stream = Some(0);
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let stream = &mut context.streams[0];
        stream
            .back
            .storage
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-Sum: 1\r\n")
            .expect("the response must fit in its buffer");
        kawa::h1::parse(&mut stream.back, &mut stream.context);
        assert!(
            holds_trailers(&stream.back),
            "premise: the response has a trailer to write"
        );

        server.readiness.event.insert(Ready::WRITABLE);
        server.writable(context, EndpointClient(&mut router));

        let stream = &context.streams[0];
        assert!(!holds_trailers(&stream.back), "premise: it was written");
        assert!(!stream.context.request_has_trailers);
    }

    /// A backend connection that answered before the whole request was
    /// written to it still expects the rest of the body: `end_stream` must not
    /// pool it, or the next request would be read as that body
    /// (sozu-proxy/sozu#1721). The same connection, once the request is
    /// complete too, is pooled: that half pins the guard is not a blanket
    /// refusal.
    ///
    /// A request received whole but not yet fully written upstream is just
    /// as incomplete for that backend.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::end_stream`, drop the two
    /// `stream.front` conditions from the `BackendStatus::Connected` arm. The
    /// incomplete request then leaves the connection `KeepAlive`.
    #[test]
    fn a_backend_that_answered_before_the_whole_request_is_not_pooled() {
        const BACKEND: Token = Token(1);
        // (request phase, request bytes still unwritten, pooled?)
        for (request_phase, unwritten, expect_pooled) in [
            (kawa::ParsingPhase::Body, false, false),
            (kawa::ParsingPhase::Chunks { first: false }, false, false),
            (kawa::ParsingPhase::Terminated, true, false),
            (kawa::ParsingPhase::Terminated, false, true),
        ] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let mut context = test_context(&pool);
            context
                .create_stream(Ulid::generate(), 1 << 16)
                .expect("the test pool must hand out stream buffers");
            let (back_socket, _back_peer) = connected_socket();
            let backend_ulid = Ulid::generate();
            let mut client = h1_of(Connection::new_h1_client(
                backend_ulid,
                SessionTcpStream::new(back_socket, backend_ulid, None),
                "test-cluster".into(),
                test_backend_id(cached_peer()),
                Duration::from_secs(60),
            ));
            if let Position::Client(_, _, status) = &mut client.position {
                *status = BackendStatus::Connected;
            }
            client.stream = Some(0);
            let stream = &mut context.streams[0];
            stream.state = StreamState::Linked(BACKEND);
            stream.context.keep_alive_backend = true;
            // The response is complete; the request is as staged.
            stream.back.parsing_phase = kawa::ParsingPhase::Terminated;
            stream.front.parsing_phase = request_phase;
            if unwritten {
                // Received whole, but its end was never written upstream.
                stream
                    .front
                    .blocks
                    .push_back(kawa::Block::Flags(kawa::Flags {
                        end_body: true,
                        end_chunk: false,
                        end_header: false,
                        end_stream: true,
                    }));
            }

            client.end_stream(0, &mut context);

            let pooled = matches!(
                client.position,
                Position::Client(_, _, BackendStatus::KeepAlive)
            );
            assert_eq!(
                pooled,
                expect_pooled,
                "a request in {request_phase:?} (unwritten bytes: {unwritten}) must {}pool the backend connection",
                if expect_pooled { "" } else { "not " }
            );
        }
    }

    /// A request that ties its connection to its client does so when it leaves, not
    /// when it is answered: the session may die between the two.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::poll_write_target`, drop the call of
    /// `Position::keep_for_client`.
    #[test]
    fn a_request_ties_its_connection_before_its_answer() {
        let cases = [
            ("GET / HTTP/1.1\r\nHost: a\r\n\r\n", false),
            (
                "GET / HTTP/1.1\r\nHost: a\r\nAuthorization: Basic dTpw\r\n\r\n",
                false,
            ),
            (
                "GET / HTTP/1.1\r\nHost: a\r\nAuthorization: NTLM TlRM\r\n\r\n",
                true,
            ),
            (
                "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 2\r\n\r\nok",
                false,
            ),
            (
                "GET / HTTP/1.1\r\nHost: a\r\nContent-Length: 2\r\n\r\nok",
                true,
            ),
        ];
        for (request, is_private) in cases {
            let mut fixture = linked_backend_connection();
            let BackendReadFixture {
                context,
                frontend,
                client,
                ..
            } = &mut fixture;
            let stream = &mut context.streams[0];
            (stream.front.storage.write_all(request.as_bytes())).expect("it fits in a buffer");
            kawa::h1::parse(&mut stream.front, &mut stream.context);
            client.readiness.event.insert(Ready::WRITABLE);
            client.writable(context, EndpointServer(frontend));
            let stream = &context.streams[0];
            assert!(stream.front.is_completed(), "premise: {request:?} left");
            assert!(stream.back.is_initial(), "premise: no answer came");
            let Position::Client(_, backend, _) = &client.position else {
                unreachable!("it leads to a backend");
            };
            assert_eq!(backend.tie == Tie::Client, is_private, "{request:?}");
        }
    }

    /// A backend that was told that the connection closes behind the request
    /// gets no other one, even when its response keeps the connection: RFC 9112
    /// §9.6 lets it ignore what comes next.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::end_stream`, drop
    /// `backend_may_close` from `exchange_complete`.
    #[test]
    fn a_backend_told_that_the_connection_closes_is_not_pooled() {
        for closes in [false, true] {
            let mut fixture = linked_backend_connection();
            let BackendReadFixture {
                context,
                frontend,
                client,
                backend_peer,
                ..
            } = &mut fixture;
            feed_backend(
                backend_peer,
                client,
                context,
                frontend,
                FIRST_RESPONSE,
                |context| context.streams[0].back.is_terminated(),
            );
            let stream = &mut context.streams[0];
            stream.front.parsing_phase = kawa::ParsingPhase::Terminated;
            stream.context.backend_may_close = closes;
            assert!(stream.context.keep_alive_backend, "the response keeps it");
            client.end_stream(0, context);
            let is_pooled = matches!(
                client.position,
                Position::Client(_, _, BackendStatus::KeepAlive)
            );
            assert_eq!(is_pooled, !closes);
            assert_eq!(client.is_at_rest(), !closes, "another client may have it");
        }
    }

    // ── Bytes a backend sends with no request outstanding ───────────────
    //
    // RFC 9112 §9.2: data received on a connection that has no outstanding
    // request is not a valid response, and the connection is closed. HTTP/1.1
    // matches a response to its request by position alone, so a pooled
    // connection that still holds bytes hands them to the next request as
    // its answer, and every later response on it answers the request before
    // its own.

    /// What the backend peer does once its response is on the wire.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum AfterResponse {
        /// Nothing: a well-behaved backend.
        Nothing,
        /// A second response in the same `write` as the first.
        SurplusInTheSameWrite,
        /// A second response once the first was read whole.
        SurplusLater,
        /// Nothing, but READABLE is still recorded, as a read that filled
        /// its buffer with the end of the response leaves it.
        StaleReadableOnly,
        /// A `408 Request Timeout` once the response was read whole, the
        /// connection still open: the notice of a server timing it out,
        /// seen before the FIN that follows it.
        TimeoutNotice,
        /// A FIN once the response was read whole.
        Close,
    }

    const FIRST_RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
    const STRAY_RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nPOISON";
    const TIMEOUT_NOTICE: &[u8] =
        b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

    /// This thread's value of `backend.unsolicited_data` for the fixture's
    /// cluster, cluster-level and per-backend entries summed, `0` when the
    /// cluster has none yet. `METRICS` is a `thread_local!` and libtest gives
    /// each test its own thread, so this reads only what the test emitted.
    fn unsolicited_data_count() -> i64 {
        use sozu_command::proto::command::{
            QueryMetricsOptions, filtered_metrics::Inner, response_content::ContentType,
        };

        const CLUSTER: &str = "test-cluster";
        let name = names::backend::UNSOLICITED_DATA;
        let Ok(response) = crate::metrics::METRICS.with(|metrics| {
            metrics.borrow_mut().query(&QueryMetricsOptions {
                metric_names: vec![name.to_owned()],
                cluster_ids: vec![CLUSTER.to_owned()],
                backend_ids: vec![],
                list: false,
                no_clusters: false,
                workers: false,
            })
        }) else {
            return 0;
        };
        let Some(ContentType::WorkerMetrics(worker)) = response.content_type else {
            return 0;
        };
        let Some(cluster) = worker.clusters.get(CLUSTER) else {
            return 0;
        };
        cluster
            .cluster
            .get(name)
            .into_iter()
            .chain(
                cluster
                    .backends
                    .iter()
                    .filter_map(|backend| backend.metrics.get(name)),
            )
            .filter_map(|metric| match metric.inner {
                Some(Inner::Count(value)) => Some(value),
                _ => None,
            })
            .sum()
    }

    /// Read `FIRST_RESPONSE` on a linked backend connection, let the backend
    /// peer do `after`, then end the stream the way the frontend does once
    /// the response has left. Returns the fixture for the caller to inspect.
    fn end_stream_after(after: AfterResponse) -> BackendReadFixture {
        let mut fixture = linked_backend_connection();
        let BackendReadFixture {
            context,
            frontend,
            client,
            backend_peer,
            ..
        } = &mut fixture;

        // Give the connection the live metrics identity of its cluster, as
        // `Router::connect` does: labelled emissions of a connection without
        // one are fenced off, and `unsolicited_data_count` would read zero
        // whatever the code under test counted.
        if let Position::Client(cluster_id, backend, _) = &mut client.position {
            backend.metric_incarnation = crate::metrics::capture_cluster_metrics(cluster_id);
            assert!(
                matches!(
                    backend.metric_incarnation,
                    crate::metrics::ClusterMetricsCapture::Active(_)
                ),
                "premise: the fixture's cluster has a live metrics identity"
            );
        }

        let mut bytes = FIRST_RESPONSE.to_vec();
        if after == AfterResponse::SurplusInTheSameWrite {
            bytes.extend_from_slice(STRAY_RESPONSE);
        }
        feed_backend(backend_peer, client, context, frontend, &bytes, |context| {
            context.streams[0].back.is_terminated()
        });
        // The request was received and written whole, and the response left:
        // every other condition of the pooling decision holds.
        context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;
        assert!(
            context.streams[0].context.keep_alive_backend,
            "premise: the response asks to keep the connection"
        );
        assert!(
            !client.readiness.event.is_readable(),
            "premise: the short read that ended the response cleared READABLE"
        );

        match after {
            AfterResponse::Nothing | AfterResponse::SurplusInTheSameWrite => {}
            AfterResponse::SurplusLater => {
                backend_peer
                    .write_all(STRAY_RESPONSE)
                    .expect("the backend peer must write its stray bytes");
                wait_for_input(&client.socket);
                // What `Mux::update_readiness` records for the edge the stray
                // bytes raise: nothing reads it, the connection no longer has
                // READABLE in its interest.
                client.readiness.event.insert(Ready::READABLE);
            }
            AfterResponse::StaleReadableOnly => {
                client.readiness.event.insert(Ready::READABLE);
            }
            AfterResponse::TimeoutNotice => {
                backend_peer
                    .write_all(TIMEOUT_NOTICE)
                    .expect("the backend peer must write its timeout notice");
                wait_for_input(&client.socket);
                client.readiness.event.insert(Ready::READABLE);
            }
            AfterResponse::Close => {
                backend_peer
                    .shutdown(std::net::Shutdown::Write)
                    .expect("the backend peer must send its FIN");
                wait_for_input(&client.socket);
                client.readiness.event.insert(Ready::READABLE);
            }
        }

        client.end_stream(0, context);
        fixture
    }

    /// A backend connection is pooled only when its backend sent nothing past
    /// the response: not in the read that ended it, and not afterwards.
    ///
    /// The two surplus rows are the response-queue desynchronisation: with
    /// the connection pooled, `POISON` answers the next request written to
    /// it. `StaleReadableOnly` is the pair: a recorded READABLE with an empty
    /// socket is not evidence, the connection is pooled and the stale edge is
    /// dropped. `Close` is not pooled either, and is not a protocol error;
    /// nor is `TimeoutNotice`, the `408` a server writes on a connection it
    /// times out.
    ///
    /// The third column is the cost: the well-behaved backend of the first
    /// row, whose response ended on a short read, is pooled without a system
    /// call. To see that column red, drop the `!readiness.event.is_readable()`
    /// early return of `probe_unsolicited_input`: `Nothing` then costs one
    /// `recv(MSG_PEEK)` per response.
    ///
    /// The fourth column is `backend.unsolicited_data`: only the two surplus
    /// rows count. To see it red on `TimeoutNotice`, drop the
    /// `is_request_timeout_status_line` arm of `probe_unsolicited_input`:
    /// the notice is then counted like a stray response.
    ///
    /// TO SEE THIS RED: in the `BackendStatus::Connected` arm of
    /// `ConnectionH1::end_stream`, drop the branch that finds unparsed bytes
    /// in the response buffer. The `SurplusInTheSameWrite` row then trips the
    /// post-condition of `ConnectionH1::end_exchange`: `a pooled connection
    /// must hold no byte past its response`. To see `StaleReadableOnly` red, make
    /// `probe_unsolicited_input` answer `Bytes` whenever READABLE is
    /// recorded, without the `peek`: `StaleReadableOnly must pool the
    /// backend connection`.
    #[test]
    fn a_backend_that_sent_bytes_past_its_response_is_not_pooled() {
        // (what the backend does, pooled?, `recv(MSG_PEEK)` calls it costs,
        //  `backend.unsolicited_data` increments)
        for (after, expect_pooled, expect_probes, expect_counted) in [
            (AfterResponse::Nothing, true, 0, 0),
            (AfterResponse::SurplusInTheSameWrite, false, 0, 1),
            (AfterResponse::SurplusLater, false, 1, 1),
            (AfterResponse::StaleReadableOnly, true, 1, 0),
            (AfterResponse::TimeoutNotice, false, 1, 0),
            (AfterResponse::Close, false, 1, 0),
        ] {
            let probes_before = unsolicited_probes();
            let counted_before = unsolicited_data_count();
            let fixture = end_stream_after(after);
            let client = &fixture.client;
            assert_eq!(
                unsolicited_probes() - probes_before,
                expect_probes,
                "{after:?}: the socket is asked only when an input edge is recorded, and a \
                 response that ended on a short read records none"
            );
            assert_eq!(
                unsolicited_data_count() - counted_before,
                expect_counted,
                "{after:?}: only bytes that could have answered a request are counted, \
                 not a close and not the notice of a timeout"
            );
            let pooled = matches!(
                client.position,
                Position::Client(_, _, BackendStatus::KeepAlive)
            );
            assert_eq!(
                pooled,
                expect_pooled,
                "{after:?} must {}pool the backend connection, got {:?}",
                if expect_pooled { "" } else { "not " },
                client.position
            );
            if expect_pooled {
                assert!(
                    !client.readiness.event.is_readable(),
                    "{after:?}: a pooled connection must carry no READABLE edge, or the \
                     next byte the backend sends is indistinguishable from this one"
                );
                assert!(
                    !client.has_unexamined_input(),
                    "{after:?}: a freshly pooled connection has nothing to examine"
                );
            } else {
                assert!(
                    matches!(
                        client.position,
                        Position::Client(_, _, BackendStatus::Disconnecting)
                    ) && client.readiness.event.is_hup(),
                    "{after:?}: the connection must be handed to the dead-backend sweep, \
                     got {:?} {:?}",
                    client.position,
                    client.readiness
                );
            }
        }
    }

    /// The same question asked of a connection already in the pool: the
    /// answer the dead-backend sweep of `Mux::ready_inner` acts on.
    ///
    /// A pooled connection with no edge recorded costs no system call and
    /// answers `Nothing`; so does one whose recorded edge has nothing behind
    /// it, and that edge is dropped. Bytes answer `Bytes` and an EOF answers
    /// `Closed`, both leaving READABLE recorded. A connection that is not in
    /// the pool always answers `Nothing`: its input is its response.
    ///
    /// TO SEE THIS RED: drop the `KeepAlive` guard at the top of
    /// `ConnectionH1::known_unsolicited_input`. The linked connection of the last
    /// block then reaches the probe and trips its pre-condition: `a pooled
    /// connection must not carry a stream`.
    #[test]
    fn a_pooled_connection_reports_what_its_backend_sent_while_idle() {
        for (after, expected) in [
            (AfterResponse::Nothing, UnsolicitedInput::Nothing),
            (AfterResponse::StaleReadableOnly, UnsolicitedInput::Nothing),
            (AfterResponse::SurplusLater, UnsolicitedInput::Bytes),
            (AfterResponse::TimeoutNotice, UnsolicitedInput::IdleTimeout),
            (AfterResponse::Close, UnsolicitedInput::Closed),
        ] {
            // Pool the connection first, then let the backend act: this is
            // the idle case, where `end_stream` has already run.
            let mut fixture = end_stream_after(AfterResponse::Nothing);
            let BackendReadFixture {
                client,
                backend_peer,
                ..
            } = &mut fixture;
            assert!(
                matches!(
                    client.position,
                    Position::Client(_, _, BackendStatus::KeepAlive)
                ),
                "premise: the connection is in the pool"
            );
            match after {
                AfterResponse::Nothing => {}
                AfterResponse::StaleReadableOnly => {
                    client.readiness.event.insert(Ready::READABLE);
                }
                AfterResponse::SurplusLater => {
                    backend_peer
                        .write_all(STRAY_RESPONSE)
                        .expect("the backend peer must write its stray bytes");
                    wait_for_input(&client.socket);
                    client.readiness.event.insert(Ready::READABLE);
                }
                AfterResponse::TimeoutNotice => {
                    backend_peer
                        .write_all(TIMEOUT_NOTICE)
                        .expect("the backend peer must write its timeout notice");
                    wait_for_input(&client.socket);
                    client.readiness.event.insert(Ready::READABLE);
                }
                AfterResponse::Close => {
                    backend_peer
                        .shutdown(std::net::Shutdown::Write)
                        .expect("the backend peer must send its FIN");
                    wait_for_input(&client.socket);
                    client.readiness.event.insert(Ready::READABLE);
                }
                AfterResponse::SurplusInTheSameWrite => {
                    unreachable!("not an idle-connection case")
                }
            }
            assert_eq!(
                client.has_unexamined_input(),
                after != AfterResponse::Nothing,
                "{after:?}: an edge is unexamined exactly when one is recorded"
            );

            let counted_before = unsolicited_data_count();
            assert_eq!(client.unsolicited_input(), expected, "{after:?}");
            assert_eq!(
                unsolicited_data_count() - counted_before,
                i64::from(expected == UnsolicitedInput::Bytes),
                "{after:?}: `backend.unsolicited_data` counts stray bytes, and neither a \
                 close nor the notice of a timeout"
            );
            assert_eq!(
                client.readiness.event.is_readable(),
                expected != UnsolicitedInput::Nothing,
                "{after:?}: READABLE stays recorded exactly when the socket holds something"
            );
        }

        // Not in the pool: a linked connection's input is its response.
        let mut fixture = linked_backend_connection();
        fixture
            .backend_peer
            .write_all(FIRST_RESPONSE)
            .expect("the backend peer must write its response");
        wait_for_input(&fixture.client.socket);
        fixture.client.readiness.event.insert(Ready::READABLE);
        assert_eq!(
            fixture.client.unsolicited_input(),
            UnsolicitedInput::Nothing,
            "the response a linked connection waits for is not unsolicited"
        );
        assert!(
            !fixture.client.has_unexamined_input(),
            "a linked connection is not an idle pooled one"
        );
        assert!(
            fixture.client.readiness.event.is_readable(),
            "the edge of a linked connection is left for `readable`"
        );
    }

    /// A `unix_path` backend is probed like a TCP one.
    ///
    /// `connect_backend` (`crates/proto/src/backends.rs`) hands the mux a UNIX domain
    /// stream as the descriptor of a `mio::net::TcpStream`, on the promise
    /// that every call made on a backend socket answers the same way on both
    /// families. The probe adds `recv(MSG_PEEK)` to those calls, so this
    /// holds it to the promise: the four answers, on a UNIX socket.
    ///
    /// TO SEE THIS RED: make `probe_unsolicited_input` answer `Closed` for
    /// every `Err` of the `peek`, `WouldBlock` included. The first row then
    /// reads an empty socket as closed.
    #[test]
    fn the_probe_reads_a_unix_domain_backend_socket_like_a_tcp_one() {
        use std::os::{fd::OwnedFd, unix::net::UnixStream};

        // (what the backend peer does, what the probe answers)
        for (after, expected) in [
            (AfterResponse::StaleReadableOnly, UnsolicitedInput::Nothing),
            (AfterResponse::SurplusLater, UnsolicitedInput::Bytes),
            (AfterResponse::TimeoutNotice, UnsolicitedInput::IdleTimeout),
            (AfterResponse::Close, UnsolicitedInput::Closed),
        ] {
            let (ours, mut peer) = UnixStream::pair().expect("a UNIX socket pair must open");
            ours.set_nonblocking(true)
                .expect("the backend socket must be nonblocking");
            // As `connect_backend` wraps the UNIX stream it dialed.
            let socket =
                mio::net::TcpStream::from_std(std::net::TcpStream::from(OwnedFd::from(ours)));
            assert_eq!(
                socket2::SockRef::from(&socket).domain().ok(),
                Some(socket2::Domain::UNIX),
                "premise: the probed descriptor is a UNIX domain socket"
            );
            match after {
                AfterResponse::StaleReadableOnly => {}
                AfterResponse::SurplusLater => {
                    peer.write_all(STRAY_RESPONSE)
                        .expect("the backend peer must write its stray bytes");
                    wait_for_input(&socket);
                }
                AfterResponse::TimeoutNotice => {
                    peer.write_all(TIMEOUT_NOTICE)
                        .expect("the backend peer must write its timeout notice");
                    wait_for_input(&socket);
                }
                AfterResponse::Close => {
                    peer.shutdown(std::net::Shutdown::Write)
                        .expect("the backend peer must close its writing side");
                    wait_for_input(&socket);
                }
                AfterResponse::Nothing | AfterResponse::SurplusInTheSameWrite => {
                    unreachable!("not a probe case")
                }
            }
            let mut readiness = Readiness::new();
            readiness.event.insert(Ready::READABLE);

            assert_eq!(
                H1Shell::<mio::net::TcpStream>::probe_unsolicited_input(&socket, &mut readiness),
                expected,
                "{after:?}"
            );
            assert_eq!(
                readiness.event.is_readable(),
                expected != UnsolicitedInput::Nothing,
                "{after:?}: READABLE stays recorded exactly when the socket holds something"
            );
        }
    }

    /// Only a complete `HTTP/1.x 408` prefix is the notice of a timeout.
    ///
    /// Positive space: the status line of a `408`, in either minor version,
    /// with or without what follows it. Negative space: every other status,
    /// a prefix cut before its code, and bytes that only resemble a status
    /// line. What is not recognised is counted in `backend.unsolicited_data`,
    /// so a false positive here would hide a stray response whose status an
    /// attacker picked, and that is the direction this table closes: nothing
    /// but the three digits `408` at their fixed offset is accepted.
    ///
    /// TO SEE THIS RED: compare `input[8..10]` with `b" 4"` instead of the
    /// whole code. `HTTP/1.1 400 Bad Request` is then read as a notice, which
    /// the recogniser's own post-condition catches first: `a recognised
    /// status line must carry the 408 code`.
    #[test]
    fn only_a_408_status_line_is_read_as_a_timeout_notice() {
        for (input, expected) in [
            (&b"HTTP/1.1 408 Request Timeout\r\n\r\n"[..], true),
            (b"HTTP/1.0 408 Request Timeout\r\n\r\n", true),
            (b"HTTP/1.1 408", true),
            (b"HTTP/1.1 408\r\n", true),
            (TIMEOUT_NOTICE, true),
            // A prefix check: the byte after the code is never read, the
            // probe peeks twelve. The connection is closed either way.
            (b"HTTP/1.1 4080", true),
            // Cut before the code is whole.
            (b"HTTP/1.1 40", false),
            (b"HTTP/1.1 ", false),
            (b"H", false),
            (b"", false),
            // Another status, the stray response of the attack among them.
            (STRAY_RESPONSE, false),
            (b"HTTP/1.1 200 OK\r\n\r\n", false),
            (b"HTTP/1.1 400 Bad Request\r\n\r\n", false),
            (b"HTTP/1.1 404 Not Found\r\n\r\n", false),
            (b"HTTP/1.1 418 I'm a teapot\r\n\r\n", false),
            // Not a status line.
            (b"HTTP/2.0 408 Request Timeout", false),
            (b"HTTP/1.x 408 Request Timeout", false),
            (b"http/1.1 408 Request Timeout", false),
            (b"HTTP/1.1  408 Request Timeout", false),
            (b"HTTP/1.1\t408 Request Timeout", false),
            (b"\r\nHTTP/1.1 408 Request Timeout", false),
            (b" 408 Request Timeout", false),
        ] {
            assert_eq!(
                is_request_timeout_status_line(input),
                expected,
                "{:?}",
                String::from_utf8_lossy(input)
            );
        }
    }

    /// A frontend socket whose `close_notify` is left pending by the close and
    /// flushed by the next write, as a TLS socket whose peer had not drained
    /// it yet: the close is deferred, and `writable` runs again on the same
    /// connection once the flush went through.
    #[derive(Debug)]
    struct PendingCloseNotifySocket {
        stream: mio::net::TcpStream,
        closing: bool,
    }

    transport_over_socket!(PendingCloseNotifySocket);
    impl SocketHandler for PendingCloseNotifySocket {
        fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
            self.stream.socket_read(buf)
        }

        fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
            self.stream.socket_write(buf)
        }

        fn socket_write_vectored(&mut self, bufs: &[IoSlice]) -> (usize, SocketResult) {
            // The pending `close_notify` leaves with this write.
            self.closing = false;
            self.stream.socket_write_vectored(bufs)
        }

        fn socket_wants_write(&self) -> bool {
            self.closing
        }

        fn socket_close(&mut self) {
            self.closing = true;
        }

        fn socket_ref(&self) -> &mio::net::TcpStream {
            &self.stream
        }

        fn socket_mut(&mut self) -> &mut mio::net::TcpStream {
            &mut self.stream
        }

        fn peer_addr(&self) -> Option<std::net::SocketAddr> {
            self.stream.peer_addr().ok()
        }

        fn protocol(&self) -> crate::socket::TransportProtocol {
            crate::socket::TransportProtocol::Tcp
        }

        fn read_error(&self) {}

        fn write_error(&self) {}
    }

    /// A frontend socket that still reports buffered TLS records and answers
    /// every write with `status`, as a TLS socket whose peer stopped reading
    /// (`WouldBlock`) or whose write met a socket error (`Error`).
    #[derive(Debug)]
    struct StuckTlsSocket {
        stream: mio::net::TcpStream,
        status: SocketResult,
    }

    transport_over_socket!(StuckTlsSocket);
    impl SocketHandler for StuckTlsSocket {
        fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
            self.stream.socket_read(buf)
        }

        fn socket_write(&mut self, _buf: &[u8]) -> (usize, SocketResult) {
            (0, self.status)
        }

        fn socket_write_vectored(&mut self, _bufs: &[IoSlice]) -> (usize, SocketResult) {
            (0, self.status)
        }

        fn socket_wants_write(&self) -> bool {
            true
        }

        fn socket_ref(&self) -> &mio::net::TcpStream {
            &self.stream
        }

        fn socket_mut(&mut self) -> &mut mio::net::TcpStream {
            &mut self.stream
        }

        fn peer_addr(&self) -> Option<std::net::SocketAddr> {
            self.stream.peer_addr().ok()
        }

        fn protocol(&self) -> crate::socket::TransportProtocol {
            crate::socket::TransportProtocol::Tls1_3
        }

        fn read_error(&self) {}

        fn write_error(&self) {}
    }

    /// A TLS flush that did not answer `Continue` leaves WRITABLE to the next
    /// kernel edge, even while the socket still reports records: re-raising
    /// it would make `Mux::ready_inner` retry the same refused or failed
    /// write on every inner iteration until `MAX_LOOP_ITERATIONS`
    /// (sozu-proxy/sozu#1780).
    ///
    /// Both flushes are covered: the one with no stream, and the TLS-only
    /// flush of a stream with nothing left to write.
    ///
    /// On this server-side connection an `Error` flush instead closes the
    /// session through `ConnectionH1::client_write_failed`, before that check
    /// (sozu-proxy/sozu#1779): it stops reporting pending output, and leaves
    /// WRITABLE unraised too.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_tls_flush` or in
    /// `ConnectionH1::handle_write`, drop the `status == SocketResult::Continue`
    /// condition. The `WouldBlock` case then re-raises WRITABLE.
    #[test]
    fn a_tls_flush_that_did_not_continue_leaves_writable_to_the_kernel() {
        for (status, with_stream) in [
            (SocketResult::WouldBlock, false),
            (SocketResult::Error, false),
            (SocketResult::WouldBlock, true),
            (SocketResult::Error, true),
        ] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
            let mut context = test_context(&pool);
            if with_stream {
                context
                    .create_stream(Ulid::generate(), 1 << 16)
                    .expect("the test pool must hand out stream buffers");
            }
            let (socket, _peer) = connected_socket();
            let mut frontend = Connection::new_h1_server(
                Ulid::generate(),
                StuckTlsSocket {
                    stream: socket,
                    status,
                },
                Duration::from_secs(60),
            );
            if let Connection::H1(server) = &mut frontend {
                server.stream = with_stream.then_some(0);
            }
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            frontend.readiness_mut().interest.insert(Ready::WRITABLE);
            frontend.readiness_mut().event.insert(Ready::WRITABLE);

            let result = frontend.writable(&mut context, EndpointClient(&mut router));

            if status == SocketResult::Error {
                assert!(
                    matches!(result, MuxResult::CloseSession),
                    "a failed flush (stream: {with_stream}) must close the session"
                );
                assert!(
                    !frontend.has_pending_write(),
                    "a failed flush (stream: {with_stream}) must stop reporting output"
                );
            } else {
                assert!(matches!(result, MuxResult::Continue));
                assert!(
                    frontend.has_pending_write(),
                    "premise: the socket must still report records"
                );
            }
            assert!(
                !frontend.readiness().event.is_writable(),
                "a flush that answered {status:?} (stream: {with_stream}) must not re-raise \
                 WRITABLE, got {:?}",
                frontend.readiness()
            );
        }
    }

    /// One H1 frontend whose stream a drain has marked closing, with
    /// `response` read whole from a backend that is gone. Runs two write
    /// passes, a TLS close needing both (`PendingCloseNotifySocket`), and
    /// returns their results.
    fn two_write_passes_of_a_drained_response(response: &[u8]) -> [MuxResult; 2] {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let mut context = test_context(&pool);
        context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the test pool must hand out stream buffers");
        let (socket, _peer) = connected_socket();
        let mut frontend = Connection::new_h1_server(
            Ulid::generate(),
            PendingCloseNotifySocket {
                stream: socket,
                closing: false,
            },
            Duration::from_secs(60),
        );
        if let Connection::H1(server) = &mut frontend {
            server.stream = Some(0);
        }
        let stream = &mut context.streams[0];
        stream.state = StreamState::Unlinked;
        stream.context.closing = true;
        stream.context.keep_alive_frontend = true;
        stream.context.upgrade_requested = true;
        stream.front.parsing_phase = kawa::ParsingPhase::Terminated;
        stream.metrics.service_start();
        stream.back.storage.space()[..response.len()].copy_from_slice(response);
        stream.back.storage.fill(response.len());
        kawa::h1::parse(&mut stream.back, &mut kawa::h1::NoCallbacks);
        assert!(
            stream.back.is_terminated(),
            "premise: the response is whole"
        );

        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        [(); 2].map(|()| {
            frontend.readiness_mut().event.insert(Ready::WRITABLE);
            frontend.writable(&mut context, EndpointClient(&mut router))
        })
    }

    /// A drain marks the stream closing before its response has left. That
    /// response is completed as any other is, on the first pass, and once: the
    /// pass a deferred TLS close brings after it only closes.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_write`, take the
    /// `closing-context` exit whenever the stream is closing: the request is
    /// never logged as complete. Never take it: it is logged twice.
    #[test]
    fn a_drained_response_is_completed_once() {
        let output = crate::capture_test_logs(|| {
            let passes = two_write_passes_of_a_drained_response(
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            );
            assert!(
                matches!(passes, [MuxResult::Continue, MuxResult::CloseSession]),
                "the close waits for `close_notify`, then the drain keeps no connection: {passes:?}"
            );
        });
        assert_eq!(
            output.matches("H1::Complete").count(),
            1,
            "one response, one log: {output}"
        );
    }

    /// A 101 that comes during a drain begins its tunnel, which drains under
    /// its own rule.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_write`, take the
    /// `closing-context` exit whenever the stream is closing.
    #[test]
    fn a_drain_lets_an_upgrade_begin() {
        let [pass, _] = two_write_passes_of_a_drained_response(
            b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n",
        );
        assert!(
            matches!(pass, MuxResult::Upgrade),
            "the listener may leave that tunnel its time: {pass:?}"
        );
    }

    /// Once `writable` decided to close after a response, a deferred TLS
    /// close must not run the completion again: the next pass would log the
    /// request a second time, count it twice, and re-take the keep-alive
    /// decision after `close_notify` — keeping the connection if the body
    /// finished in between (sozu-proxy/sozu#1721).
    ///
    /// Once `close_notify` is flushed, the request still incomplete, the
    /// connection starts its lingering close (RFC 9112 §9.6) and closes the
    /// session once the client closes.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_write`, delete the
    /// `stream.context.closing = true;` of the close path. The second pass
    /// then logs a second `H1::Complete` line and resets the stream to
    /// `Idle` instead of closing the session.
    #[test]
    fn a_deferred_tls_close_completes_the_response_once() {
        const BACKEND: Token = Token(1);
        let (states_sender, states_receiver) = std::sync::mpsc::channel();

        let output = crate::capture_test_logs(move || {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let mut context = test_context(&pool);
            context
                .create_stream(Ulid::generate(), 1 << 16)
                .expect("the test pool must hand out stream buffers");
            let (front_socket, mut front_peer) = connected_socket();
            front_peer
                .set_nonblocking(true)
                .expect("the frontend peer is drained without blocking");
            let mut frontend = Connection::new_h1_server(
                Ulid::generate(),
                PendingCloseNotifySocket {
                    stream: front_socket,
                    closing: false,
                },
                Duration::from_secs(60),
            );
            if let Connection::H1(server) = &mut frontend {
                server.stream = Some(0);
            }
            let (back_socket, mut back_peer) = connected_socket();
            let backend_ulid = Ulid::generate();
            let mut client = h1_of(Connection::new_h1_client(
                backend_ulid,
                SessionTcpStream::new(back_socket, backend_ulid, None),
                "test-cluster".into(),
                test_backend_id(cached_peer()),
                Duration::from_secs(60),
            ));
            if let Position::Client(_, _, status) = &mut client.position {
                *status = BackendStatus::KeepAlive;
            }
            assert!(
                client.start_stream(0, &mut context),
                "premise: the backend must accept the request"
            );
            let stream = &mut context.streams[0];
            stream.state = StreamState::Linked(BACKEND);
            stream.context.keep_alive_frontend = true;
            // An upload still in its body: the response completes first.
            stream.front.parsing_phase = kawa::ParsingPhase::Body;
            stream.metrics.service_start();
            stream.metrics.backend_id = Some("test-backend".into());
            stream.metrics.backend_start();
            stream.metrics.backend_connected();

            back_peer
                .write_all(b"HTTP/1.1 413 Content Too Large\r\nContent-Length: 0\r\n\r\n")
                .expect("the loopback backend peer must accept the response");
            for _ in 0..64 {
                client.readiness.event.insert(Ready::READABLE);
                client.readable(&mut context, EndpointServer(&mut frontend));
                if context.streams[0].back.is_terminated() {
                    break;
                }
            }
            assert!(
                context.streams[0].back.is_terminated(),
                "premise: the early response must be read whole"
            );
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            router.backends.insert(BACKEND, Connection::H1(client));

            let mut states = Vec::new();
            for pass in 0..2 {
                if pass == 1 {
                    // The body finishes after the close began.
                    context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;
                }
                frontend.readiness_mut().event.insert(Ready::WRITABLE);
                let result = frontend.writable(&mut context, EndpointClient(&mut router));
                states.push((result, context.streams[0].state));
                if pass == 0 {
                    assert_eq!(
                        context.streams[0].state,
                        StreamState::Unlinked,
                        "premise: the first pass completes the response and closes"
                    );
                }
            }
            let Connection::H1(server) = &mut frontend else {
                unreachable!("the frontend is H1");
            };
            let lingering = server.is_lingering();
            let peer_eof = read_to_eof(&mut front_peer).is_some();
            // The client closes: the drain meets its EOF and the session closes.
            drop(front_peer);
            let mut after_client_close = MuxResult::Continue;
            for _ in 0..1000 {
                server.readiness.event.insert(Ready::READABLE);
                after_client_close = server.readable(&mut context, EndpointClient(&mut router));
                if matches!(after_client_close, MuxResult::CloseSession) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            states_sender
                .send((states, lingering, peer_eof, after_client_close))
                .expect("the test thread must report its states");
        });

        let (states, lingering, peer_eof, after_client_close) = states_receiver
            .recv()
            .expect("the test thread must report its states");
        let completions = output
            .lines()
            .filter(|line| line.contains("H1::Complete"))
            .count();
        assert_eq!(
            completions, 1,
            "the response must be completed and logged once, got: {output}"
        );
        for (pass, (_, state)) in states.iter().enumerate() {
            assert_ne!(
                *state,
                StreamState::Idle,
                "pass {pass}: no keep-alive reset after the close began"
            );
        }
        assert!(
            matches!(states[0].0, MuxResult::Continue),
            "the first pass defers the close behind the pending close_notify"
        );
        assert!(
            matches!(states[1].0, MuxResult::Continue) && lingering,
            "once close_notify is flushed the connection lingers, got {:?}",
            states[1].0
        );
        assert!(
            peer_eof,
            "the lingering close sends the FIN after the response"
        );
        assert!(
            matches!(after_client_close, MuxResult::CloseSession),
            "the session closes once the client closed, got {after_client_close:?}"
        );
    }

    /// Read `peer` until its EOF, retrying a nonblocking read for up to about
    /// one second. `None` when no EOF arrived in that time.
    fn read_to_eof(peer: &mut std::net::TcpStream) -> Option<Vec<u8>> {
        let mut received = Vec::new();
        let mut buf = [0u8; 4096];
        for _ in 0..1000 {
            match std::io::Read::read(peer, &mut buf) {
                Ok(0) => return Some(received),
                Ok(size) => received.extend_from_slice(&buf[..size]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => return None,
            }
        }
        None
    }

    /// A frontend connection lingering over a live loopback socket, and the
    /// client end of that socket.
    fn lingering_frontend(deadline: Instant) -> (H1Shell<SessionTcpStream>, std::net::TcpStream) {
        let (front_socket, front_peer) = connected_socket();
        let ulid = Ulid::generate();
        let mut server = h1_of(Connection::new_h1_server(
            ulid,
            SessionTcpStream::new(front_socket, ulid, None),
            Duration::from_secs(10),
        ));
        server.linger = Linger::Pending { deadline };
        assert!(
            matches!(
                server.defer_close_for_tls_flush("test"),
                MuxResult::Continue
            ),
            "a pending linger starts instead of closing"
        );
        (server, front_peer)
    }

    /// Drive `readable` until it closes the session or reads everything
    /// queued. Returns the last result.
    fn drain_passes<L: ListenerHandler + L7ListenerHandler>(
        server: &mut H1Shell<SessionTcpStream>,
        context: &mut Context<L>,
        router: &mut Router,
    ) -> MuxResult {
        let mut result = MuxResult::Continue;
        for _ in 0..100 {
            server.readiness.event.insert(Ready::READABLE);
            result = server.readable(context, EndpointClient(router));
            if matches!(result, MuxResult::CloseSession) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        result
    }

    /// RFC 9112 §9.6 lingering close: the write side is shut down first, the
    /// rest of the request is read and dropped without pushing the deadline
    /// out, and the drain ends on the client's EOF.
    ///
    /// TO SEE THIS RED: in `H1Shell::readable`, drop the `is_lingering` early
    /// return. The bytes are then read as a request instead of being drained,
    /// and `every byte sent is drained and counted` fails.
    #[test]
    fn a_lingering_close_half_closes_then_drains_to_the_client_eof() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let mut context = test_context(&pool);
        context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the test pool must hand out stream buffers");
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut server, mut front_peer) = lingering_frontend(deadline);

        assert!(server.is_lingering(), "the connection drains");
        assert_eq!(
            server.poll_timeout(),
            Some(deadline),
            "the drain is bounded"
        );
        assert!(
            !server.readiness.interest.is_writable(),
            "nothing is written while lingering"
        );
        assert_eq!(
            read_to_eof(&mut front_peer),
            Some(Vec::new()),
            "the client sees the FIN while it may still send"
        );

        // The client keeps sending: sozu drops it, and the deadline stays.
        front_peer
            .write_all(&vec![b'y'; 100 * 1024])
            .expect("the client may still send after the FIN");
        context.now = Instant::now();
        let result = drain_passes(&mut server, &mut context, &mut router);
        assert!(
            matches!(result, MuxResult::Continue),
            "the drain waits for more, got {result:?}"
        );
        match server.linger {
            Linger::Draining { remaining, .. } => assert_eq!(
                remaining,
                LINGER_MAX_BYTES - 100 * 1024,
                "every byte sent is drained and counted"
            ),
            other => panic!("the connection must still drain, got {other:?}"),
        }
        assert_eq!(
            server.poll_timeout(),
            Some(deadline),
            "a drained read never pushes the deadline out"
        );

        drop(front_peer);
        let result = drain_passes(&mut server, &mut context, &mut router);
        assert!(
            matches!(result, MuxResult::CloseSession),
            "the client's EOF ends the drain, got {result:?}"
        );
    }

    /// The drain is bounded in bytes and in time: past either bound the
    /// session closes although the client is still sending.
    ///
    /// TO SEE THIS RED: in `shared::drain_discard`, read `buf.len()` bytes
    /// instead of `remaining.min(buf.len())` (the budget case reads past its
    /// budget), or delete the `now >= deadline` check of
    /// `H1Shell::drain_linger` (the deadline case keeps draining).
    #[test]
    fn a_lingering_close_stops_at_its_byte_budget_and_its_deadline() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let mut context = test_context(&pool);
        context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the test pool must hand out stream buffers");
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        // Byte budget: the client sends more than is left of it.
        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut server, mut front_peer) = lingering_frontend(deadline);
        server.linger = Linger::Draining {
            deadline,
            remaining: 1024,
        };
        front_peer
            .write_all(&[b'y'; 4096])
            .expect("the client may still send after the FIN");
        context.now = Instant::now();
        let result = drain_passes(&mut server, &mut context, &mut router);
        assert!(
            matches!(result, MuxResult::CloseSession),
            "past its byte budget the drain closes, got {result:?}"
        );
        assert_eq!(
            server.linger,
            Linger::Draining {
                deadline,
                remaining: 0
            },
            "the drain read exactly its budget"
        );

        // Deadline: the client still sends when it passes.
        let (mut server, mut front_peer) = lingering_frontend(deadline);
        front_peer
            .write_all(&[b'y'; 4096])
            .expect("the client may still send after the FIN");
        context.now = deadline;
        server.readiness.event.insert(Ready::READABLE);
        let result = server.readable(&mut context, EndpointClient(&mut router));
        assert!(
            matches!(result, MuxResult::CloseSession),
            "past its deadline the drain closes, got {result:?}"
        );
    }

    /// A header the parser refuses, after a well-formed request line: the
    /// access log must still name the method and the path.
    ///
    /// The authority is asserted ABSENT, on purpose. This request carries a
    /// `Host` line before the bad one, so a `Host` block exists here — but a
    /// client that puts the bad line first gets no `Host` block at all, so
    /// reading it would log an unvalidated value whenever the client chose
    /// to. Only an authority the request line itself carries is logged.
    ///
    /// To SEE THIS RED: in `Stream::generate_access_log`
    /// (`crates/proto/src/protocol/mux/stream.rs`), replace the
    /// `rejected_request_line(&self.front)` call with
    /// `None::<RejectedRequestLine<'_>>`. The line then renders
    /// `- - - 400`.
    #[test]
    fn a_header_parse_error_keeps_the_method_and_path_in_the_access_log() {
        let output = access_log_of_a_rejected_h1_request(
            b"GET /diag?x=1 HTTP/1.1\r\nHost: example.com\r\nBad Header: x\r\n\r\n",
        );

        assert!(
            output.contains("GET /diag?x=1 400"),
            "the access log of a request rejected on a header must carry its \
             method and path, got: {output}"
        );
        assert!(
            output.contains("- GET /diag?x=1 400"),
            "the authority of an origin-form request rejected on a header must \
             not be read from a `Host` line, got: {output}"
        );
        assert!(
            output.contains("H1::Complete"),
            "the 400 of a parse error is logged by `ConnectionH1::handle_write` once \
             the answer is written, not at session close, got: {output}"
        );
    }

    /// Sōzu's own CL.TE guard in `HttpContext::on_request_headers`
    /// (`crates/proto/src/protocol/kawa_h1/editor.rs`) rejects a request kawa parsed
    /// cleanly, and returns before the request line is captured. Here kawa's
    /// `process_headers` already resolved the authority and the path, so all
    /// three fields are logged.
    ///
    /// `identity` then `chunked` is the pair that reaches that guard: kawa
    /// combines it to a chunked-final coding and accepts it, and the guard
    /// refuses to forward two TE lines. A lone `Transfer-Encoding: gzip`
    /// would not — kawa refuses it itself, before resolving the authority.
    ///
    /// To SEE THIS RED: the same substitution as
    /// `a_header_parse_error_keeps_the_method_and_path_in_the_access_log`.
    #[test]
    fn a_cl_te_rejection_keeps_the_whole_request_line_in_the_access_log() {
        let output = access_log_of_a_rejected_h1_request(
            b"POST /upload HTTP/1.1\r\nHost: example.com\r\n\
              Transfer-Encoding: identity\r\nTransfer-Encoding: chunked\r\n\r\n",
        );

        assert!(
            output.contains("example.com POST /upload 400"),
            "the access log of a request rejected by the CL.TE guard must carry \
             its authority, method and path, got: {output}"
        );
    }

    /// The one authority a header rejection may log: the one the request
    /// line itself carries. An absolute-form target names it, so it is
    /// logged, split from the path the way kawa splits it.
    ///
    /// To SEE THIS RED: the same substitution as
    /// `a_header_parse_error_keeps_the_method_and_path_in_the_access_log`.
    #[test]
    fn a_header_parse_error_logs_the_authority_an_absolute_form_carries() {
        let output = access_log_of_a_rejected_h1_request(
            b"GET http://example.com:8080/abs HTTP/1.1\r\nBad Header: x\r\n\r\n",
        );

        assert!(
            output.contains("example.com:8080 GET /abs 400"),
            "the access log of an absolute-form request rejected on a header \
             must carry the authority of its request-target, got: {output}"
        );
    }

    // ── A warm H1 write pass allocates nothing ───────────────────────────
    //
    // DO NOT READ THESE TESTS AS COVERING H2. `H2Shell::write_streams`
    // (`crates/proto/src/protocol/mux/h2.rs`) is a separate write path with its own
    // allocation test.

    /// `Store` blocks each measured pass queues. A fresh `Vec<IoSlice>`
    /// reserves four descriptors on its first push, so a pass over more than
    /// four blocks also exercises the growth a per-pass vector would pay.
    /// One H1 header block is already dozens of them: the `BlockConverter`
    /// emits every name, separator, value and CRLF as its own `Store`.
    const WARM_PASS_BLOCKS: usize = 16;

    /// Queue [`WARM_PASS_BLOCKS`] blocks on `kawa`, drive two write passes
    /// through `write`, and return the heap allocations each one made.
    ///
    /// The first pass is the cold one of a fresh connection and may grow
    /// whatever the connection keeps; the second queues the same blocks again
    /// and is the warm measurement.
    /// Both go to a live loopback peer, so the write is a real `writev(2)`.
    /// The blocks are `Store::Static`, so queueing them touches no storage
    /// and the kawa never terminates: the pass stops after the write, before
    /// the completion arm and its access log, which is not the hot path.
    fn allocations_of_two_write_passes(
        context: &mut Context<crate::protocol::mux::test_support::TestListener>,
        outgoing: fn(
            &mut crate::protocol::mux::Stream,
        ) -> &mut crate::protocol::mux::GenericHttpStream,
        mut write: impl FnMut(&mut Context<crate::protocol::mux::test_support::TestListener>),
    ) -> [usize; 2] {
        let mut measured = [0; 2];
        for (pass, slot) in measured.iter_mut().enumerate() {
            let kawa = outgoing(&mut context.streams[0]);
            for _ in 0..WARM_PASS_BLOCKS {
                kawa.out
                    .push_back(kawa::OutBlock::Store(kawa::Store::Static(
                        b"x-warm: pass\r\n",
                    )));
            }
            let before = crate::test_allocations::allocations();
            write(context);
            let allocations = crate::test_allocations::allocations() - before;
            assert!(
                outgoing(&mut context.streams[0]).out.is_empty(),
                "premise: write pass {pass} must drain every queued block, or \
                 the measured pass would start from a different state"
            );
            *slot = allocations;
        }
        measured
    }

    /// The frontend side: a `Position::Server` pass writing the response.
    ///
    /// TO SEE THIS RED: in `H1Shell::transmit`, declare
    /// `let mut io_slices: Vec<IoSlice<'static>> = Vec::new();` above the
    /// `gather` call and hand that local to `gather`, the emptiness checks,
    /// the write, the replay capture and `confirm` in place of
    /// `self.io_slices`. Measured with 16 blocks: `left: 3, right: 0` under
    /// both `cargo test` and `cargo test --release` — one allocation and two
    /// `realloc`s per pass, as the per-pass vector grows 4 → 8 → 16.
    #[test]
    fn a_warm_h1_response_write_pass_allocates_nothing() {
        let mut fixture = linked_backend_connection();
        let BackendReadFixture {
            context, frontend, ..
        } = &mut fixture;
        let Connection::H1(server) = frontend else {
            unreachable!("new_h1_server builds an H1 connection");
        };
        server.stream = Some(0);
        let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));

        let [_, warm] = allocations_of_two_write_passes(
            context,
            |stream| &mut stream.back,
            |context| {
                server.readiness.event.insert(Ready::WRITABLE);
                server.writable(context, EndpointClient(&mut router));
            },
        );

        assert_eq!(warm, 0, "a warm H1 response write pass must not allocate");
    }

    /// The backend side: a `Position::Client` pass writing the request.
    ///
    /// The fixture's connection was dialled fresh, not taken from the
    /// keep-alive pool, so the replay capture stays off: its `reserve` is the
    /// one allocation a pooled upstream is documented to pay, and it is not
    /// what this pins.
    ///
    /// TO SEE THIS RED: the same substitution as
    /// `a_warm_h1_response_write_pass_allocates_nothing`.
    #[test]
    fn a_warm_h1_request_write_pass_allocates_nothing() {
        let mut fixture = linked_backend_connection();
        let BackendReadFixture {
            context,
            frontend,
            client,
            ..
        } = &mut fixture;
        assert!(
            !client.reused_from_pool,
            "premise: a freshly dialled upstream does not capture for replay"
        );

        let [_, warm] = allocations_of_two_write_passes(
            context,
            |stream| &mut stream.front,
            |context| {
                client.readiness.event.insert(Ready::WRITABLE);
                client.writable(context, EndpointServer(frontend));
            },
        );

        assert_eq!(warm, 0, "a warm H1 request write pass must not allocate");
    }

    /// #1610: an H1 frontend sizes its session's link queue for the one
    /// request it has in flight, not the four a first `push_back` reserves.
    ///
    /// Measured against a control whose queue already holds room for one
    /// link, so the difference is the queue's own allocation and nothing else
    /// the parse allocates.
    ///
    /// TO SEE THIS RED: drop the `reserve_exact(1)` before the
    /// `context.pending_links.push_back(stream_id)` that queues a parsed
    /// request in `ConnectionH1::handle_read`. The queue then allocates four
    /// slots.
    #[test]
    fn a_parsed_h1_request_queues_its_link_in_a_queue_sized_for_one() {
        use crate::test_allocations::bytes;

        let parse = |presized: bool| {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let mut context = test_context(&pool);
            context
                .create_stream(Ulid::generate(), 1 << 16)
                .expect("the test pool must hand out stream buffers");
            if presized {
                context.pending_links.reserve_exact(1);
            }
            let (front_socket, mut front_peer) = connected_socket();
            let mut server = h1_of(Connection::new_h1_server(
                Ulid::generate(),
                front_socket,
                Duration::from_secs(60),
            ));
            server.stream = Some(0);
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            front_peer
                .write_all(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n")
                .expect("the loopback peer must accept the staged request bytes");

            let before = bytes();
            for _ in 0..64 {
                server.readiness.event.insert(Ready::READABLE);
                server.readable(&mut context, EndpointClient(&mut router));
                if !context.pending_links.is_empty() {
                    break;
                }
            }
            let parsed = bytes() - before;
            assert_eq!(
                context.pending_links,
                [0],
                "premise: the parsed request must be queued for linking"
            );
            parsed
        };

        // The thread's first parse also initialises state that outlives the
        // session; run one before measuring.
        let _ = parse(true);
        assert_eq!(
            parse(false) - parse(true),
            std::mem::size_of::<GlobalStreamId>(),
            "an H1 frontend must queue its link in a queue sized for one"
        );
    }

    /// #1610: the first write pass of a fresh connection sizes its descriptor
    /// vector in ONE allocation, on both sides.
    ///
    /// Measured against a control that is the same pass on a connection whose
    /// `io_slices` already holds [`WARM_PASS_BLOCKS`] descriptors, so the
    /// difference is the vector's own cost and nothing else the first pass
    /// sets up (which differs between debug and release builds).
    ///
    /// TO SEE THIS RED: drop the `io_slices.reserve(kawa.out.len())` in
    /// `h2_transmit::gather`. The fresh vector then doubles 4 → 8 → 16 over the
    /// [`WARM_PASS_BLOCKS`] blocks: three allocations per side.
    #[test]
    fn a_cold_h1_write_pass_sizes_its_descriptor_vector_once() {
        let response = |presized: bool| {
            let mut fixture = linked_backend_connection();
            let BackendReadFixture {
                context, frontend, ..
            } = &mut fixture;
            let Connection::H1(server) = frontend else {
                unreachable!("new_h1_server builds an H1 connection");
            };
            if presized {
                server.io_slices.reserve(WARM_PASS_BLOCKS);
            }
            server.stream = Some(0);
            let mut router = Router::new(Duration::from_secs(10), Duration::from_secs(10));
            allocations_of_two_write_passes(
                context,
                |stream| &mut stream.back,
                |context| {
                    server.readiness.event.insert(Ready::WRITABLE);
                    server.writable(context, EndpointClient(&mut router));
                },
            )[0]
        };
        let request = |presized: bool| {
            let mut fixture = linked_backend_connection();
            let BackendReadFixture {
                context,
                frontend,
                client,
                ..
            } = &mut fixture;
            if presized {
                client.io_slices.reserve(WARM_PASS_BLOCKS);
            }
            allocations_of_two_write_passes(
                context,
                |stream| &mut stream.front,
                |context| {
                    client.readiness.event.insert(Ready::WRITABLE);
                    client.writable(context, EndpointServer(frontend));
                },
            )[0]
        };

        // The thread's first pass also initialises state that outlives the
        // connection; run one of each before measuring.
        let _ = (response(true), request(true));
        assert_eq!(
            response(false) - response(true),
            1,
            "a fresh H1 frontend must size its descriptor vector in one allocation"
        );
        assert_eq!(
            request(false) - request(true),
            1,
            "a fresh H1 backend must size its descriptor vector in one allocation"
        );
    }

    /// What kawa's H1 serializer writes for a `kind` message framed by
    /// `Content-Length: 5`, holding `hello`, after `pkawa::handle_trailer`
    /// queued an H2 trailer block of `fields` and the H1 write path ran
    /// `drop_length_framed_trailers`, which returns whether it dropped one.
    fn h1_bytes_of_a_length_framed_message(
        kind: kawa::Kind,
        fields: &[(&[u8], &[u8])],
    ) -> (bool, String) {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let checkout = pool
            .checkout()
            .expect("the test pool must hand out a buffer");
        let mut kawa: super::super::GenericHttpStream =
            kawa::Kawa::new(kind, kawa::Buffer::new(checkout));
        kawa.body_size = kawa::BodySize::Length(5);
        // One DATA frame, as `handle_data` queues it for a length-framed
        // message.
        kawa.push_block(kawa::Block::Chunk(kawa::Chunk {
            data: kawa::Store::Static(b"hello"),
        }));
        let mut encoder = super::super::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for &(name, value) in fields {
            encoder.encode_header_into((name, value), &mut encoded);
        }
        let result = super::super::pkawa::handle_trailer(
            &mut kawa,
            &encoded,
            true,
            &mut super::super::hpack::Decoder::new(),
            super::super::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
            &mut Vec::new(),
        );
        assert!(result.is_ok(), "handle_trailer failed: {:?}", result.err());

        let dropped = ConnectionH1::drop_length_framed_trailers(&mut kawa);
        kawa.prepare(&mut kawa::h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let bytes: Vec<u8> = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect();
        (dropped, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// An H2 trailer block on a Content-Length-framed message adds nothing
    /// after the body on HTTP/1.1, which carries trailers only with chunked
    /// coding (RFC 9112 §6.3, §7.1): the fields and the empty line are
    /// dropped, for a request towards an H1 backend and for a response
    /// towards an H1 client, with one trailer field or none.
    ///
    /// TO SEE THIS RED: make `drop_length_framed_trailers` return `false`
    /// before touching the block queue.
    #[test]
    fn a_length_framed_message_writes_no_trailer_to_an_h1_peer() {
        let with_field: &[(&[u8], &[u8])] = &[(b"grpc-status", b"0")];
        for kind in [kawa::Kind::Request, kawa::Kind::Response] {
            for fields in [with_field, &[]] {
                assert_eq!(
                    h1_bytes_of_a_length_framed_message(kind, fields),
                    (true, "hello".to_owned()),
                    "{kind:?} with {} trailer field(s)",
                    fields.len()
                );
            }
        }
    }

    /// What `H1Shell::writable` writes to an H1 client for a response
    /// from an H2 backend whose header section `head` arrived without
    /// END_STREAM, ended by a trailer HEADERS block of `trailer` fields when
    /// `trailer` is `Some`, or by an empty DATA frame with END_STREAM
    /// otherwise. `body_size`, when `Some`, overrides the framing
    /// `pkawa::handle_header` resolved. Returns the resolved framing and the
    /// bytes, written in one pass like a backend that sent the whole
    /// response before the client side became writable.
    fn h1_bytes_of_a_bodiless_response(
        head: &[(&[u8], &[u8])],
        body_size: Option<kawa::BodySize>,
        trailer: Option<&[(&[u8], &[u8])]>,
    ) -> (kawa::BodySize, String) {
        struct NoCallbacks;
        impl kawa::h1::ParserCallbacks<crate::pool::Checkout> for NoCallbacks {
            fn on_headers(&mut self, _kawa: &mut super::super::GenericHttpStream) {}
        }
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let checkout = pool
            .checkout()
            .expect("the test pool must hand out a buffer");
        let mut kawa: super::super::GenericHttpStream =
            kawa::Kawa::new(kawa::Kind::Response, kawa::Buffer::new(checkout));
        let mut decoder = super::super::hpack::Decoder::new();
        let mut encoder = super::super::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for &(name, value) in head {
            encoder.encode_header_into((name, value), &mut encoded);
        }
        let (_, result) = super::super::pkawa::handle_header(
            &mut decoder,
            &mut crate::protocol::mux::h2_scheduler::Prioriser::default(),
            1,
            &mut kawa,
            &encoded,
            false,
            &mut NoCallbacks,
            super::super::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
        );
        assert!(result.is_ok(), "handle_header failed: {:?}", result.err());
        if let Some(body_size) = body_size {
            kawa.body_size = body_size;
        }
        match trailer {
            Some(fields) => {
                let mut encoded = Vec::new();
                for &(name, value) in fields {
                    encoder.encode_header_into((name, value), &mut encoded);
                }
                let result = super::super::pkawa::handle_trailer(
                    &mut kawa,
                    &encoded,
                    true,
                    &mut decoder,
                    super::super::h2::MAX_HEADER_LIST_SIZE as u32,
                    u32::MAX,
                    false,
                    &mut Vec::new(),
                );
                assert!(result.is_ok(), "handle_trailer failed: {:?}", result.err());
            }
            // The blocks `kawa::h2::body` queues for an empty DATA frame with
            // END_STREAM.
            None => {
                kawa.push_block(kawa::Block::Chunk(kawa::Chunk {
                    data: kawa::Store::Static(b""),
                }));
                let end_chunk = kawa.is_streaming();
                kawa.push_block(kawa::Block::Flags(kawa::Flags {
                    end_body: true,
                    end_chunk,
                    end_header: false,
                    end_stream: true,
                }));
            }
        }
        let body_size = kawa.body_size;

        ConnectionH1::drop_length_framed_trailers(&mut kawa);
        ConnectionH1::drop_bodiless_response_framing(&mut kawa);
        kawa.prepare(&mut kawa::h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let bytes: Vec<u8> = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect();
        (body_size, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// A response to HEAD, a 204 or a 304 ends with its header section on
    /// HTTP/1.1 (RFC 9112 §6.3 rule 1): whatever its framing, nothing
    /// follows the head towards an H1 client, neither a last chunk nor a
    /// trailer section (RFC 9110 §6.5.1), so the next response on a
    /// keep-alive connection starts right after it. Covers chunked framing,
    /// `Content-Length` framing and `BodySize::Empty`, each ended by a
    /// trailer block with one field or none, or by an empty DATA frame. A
    /// `:status 200` stands for the response to a HEAD: with no callbacks,
    /// `pkawa::handle_header` does not know the method and frames it chunked,
    /// with `Transfer-Encoding`, while it gives a 204 or a 304 no framing and
    /// removes a 204's `content-length` (RFC 9110 §8.6).
    ///
    /// TO SEE THIS RED: make `drop_bodiless_response_framing` return `false`
    /// before touching the block queue.
    #[test]
    fn a_bodiless_response_writes_nothing_after_its_head_to_an_h1_client() {
        let with_field: &[(&[u8], &[u8])] = &[(b"grpc-status", b"0")];
        for status in [&b"204"[..], b"304", b"200"] {
            let status_line = String::from_utf8_lossy(status);
            let (unframed_size, unframed) = if status == b"200" {
                (kawa::BodySize::Chunked, "Transfer-Encoding: chunked\r\n")
            } else {
                (kawa::BodySize::Empty, "")
            };
            let length_framed = |length: usize, field: &'static str| {
                if status == b"204" {
                    (kawa::BodySize::Empty, "")
                } else {
                    (kawa::BodySize::Length(length), field)
                }
            };
            let (zero_size, zero) = length_framed(0, "content-length: 0\r\n");
            let (five_size, five) = length_framed(5, "content-length: 5\r\n");
            for (content_length, body_size, expected_size, framing) in [
                (None, None, unframed_size, unframed),
                (
                    None,
                    Some(kawa::BodySize::Chunked),
                    kawa::BodySize::Chunked,
                    unframed,
                ),
                (Some(&b"0"[..]), None, zero_size, zero),
                (Some(b"5"), None, five_size, five),
                (
                    None,
                    Some(kawa::BodySize::Empty),
                    kawa::BodySize::Empty,
                    unframed,
                ),
            ] {
                let mut head: Vec<(&[u8], &[u8])> = vec![(b":status", status)];
                if let Some(length) = content_length {
                    head.push((b"content-length", length));
                }
                let expected = format!("HTTP/1.1 {status_line} FromH2\r\n{framing}\r\n");
                for trailer in [Some(with_field), Some(&[][..]), None] {
                    assert_eq!(
                        h1_bytes_of_a_bodiless_response(&head, body_size, trailer),
                        (expected_size, expected.clone()),
                        "{status_line} {expected_size:?} ended by {trailer:?}"
                    );
                }
            }
        }
    }

    /// The trailer block of a bodiless response queued alone, its header
    /// section written in an earlier pass, is dropped whole and counted;
    /// a queue with no trailer block reports none.
    #[test]
    fn a_bodiless_response_trailer_block_queued_after_its_head_is_dropped() {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let checkout = pool
            .checkout()
            .expect("the test pool must hand out a buffer");
        let mut kawa: super::super::GenericHttpStream =
            kawa::Kawa::new(kawa::Kind::Response, kawa::Buffer::new(checkout));
        kawa.body_size = kawa::BodySize::Chunked;
        let mut encoded = Vec::new();
        super::super::hpack::Encoder::new()
            .encode_header_into((b"grpc-status", b"0"), &mut encoded);
        let result = super::super::pkawa::handle_trailer(
            &mut kawa,
            &encoded,
            true,
            &mut super::super::hpack::Decoder::new(),
            super::super::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
            &mut Vec::new(),
        );
        assert!(result.is_ok(), "handle_trailer failed: {:?}", result.err());
        assert!(ConnectionH1::drop_bodiless_response_framing(&mut kawa));
        assert!(
            !kawa
                .blocks
                .iter()
                .any(|block| matches!(block, kawa::Block::Header(_))),
            "the trailer fields are removed"
        );
        kawa.prepare(&mut kawa::h1::BlockConverter);
        assert!(kawa.out.is_empty(), "nothing is written after the head");
        assert!(!ConnectionH1::drop_bodiless_response_framing(&mut kawa));
    }

    /// A client that speaks HTTP/1.0 is sent neither the head of an interim
    /// response nor the chunks of the final one, which come behind each other
    /// from the backend. The head that is dropped leaves its place in the
    /// buffer to what follows.
    ///
    /// TO SEE THIS RED, make `ConnectionH1::fit_http10_client` do nothing.
    #[test]
    fn an_http10_client_is_sent_neither_an_interim_head_nor_chunks() {
        const INTERIM: &str = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\n";
        const RESPONSE: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                                2\r\nok\r\n0\r\nX-Sum: 1\r\n\r\n";
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let checkout = pool
            .checkout()
            .expect("the test pool must hand out a buffer");
        let mut kawa: super::super::GenericHttpStream =
            kawa::Kawa::new(kawa::Kind::Response, kawa::Buffer::new(checkout));
        let wire = format!("{INTERIM}{INTERIM}{RESPONSE}");
        kawa.storage.space()[..wire.len()].copy_from_slice(wire.as_bytes());
        kawa.storage.fill(wire.len());

        for left in [&wire[INTERIM.len()..], RESPONSE] {
            kawa::h1::parse(&mut kawa, &mut kawa::h1::NoCallbacks);
            assert!(holds_interim_head(&kawa), "premise: one head at a time");
            ConnectionH1::fit_http10_client(&mut kawa);
            kawa.prepare(&mut kawa::h1::BlockConverter);
            assert!(kawa.is_completed(), "nothing of an interim head is written");
            assert!(holds_interim_head(&kawa), "what it was can still be told");
            // The end of the pass, for `ConnectionH1::handle_write`.
            kawa.consume(0);
            assert_eq!(kawa.storage.data(), left.as_bytes());
            kawa.clear();
        }

        kawa::h1::parse(&mut kawa, &mut kawa::h1::NoCallbacks);
        assert!(kawa.is_terminated(), "premise: the response is whole");
        ConnectionH1::fit_http10_client(&mut kawa);
        kawa.prepare(&mut kawa::h1::BlockConverter);
        let sent: Vec<u8> = kawa
            .as_io_slice()
            .iter()
            .flat_map(|slice| slice.to_vec())
            .collect();
        assert_eq!(String::from_utf8_lossy(&sent), "HTTP/1.1 200 OK\r\n\r\nok");
    }

    /// An HTTP/2 backend sends the head of a `204` or a `304` before it ends the
    /// stream, and its status is what tells that nothing follows: an HTTP/1.0
    /// client that asked for `keep-alive` keeps its connection. Nothing tells
    /// where a `200` without a length ends.
    ///
    /// TO SEE THIS RED, leave `status_has_no_content` out of
    /// `HttpContext::on_response_headers`
    /// (`crates/proto/src/protocol/kawa_h1/editor.rs`).
    #[test]
    fn an_http10_client_keeps_its_connection_behind_a_bodiless_h2_response() {
        for (status, is_kept) in [("204", true), ("304", true), ("200", false)] {
            let mut pool = Pool::with_capacity(1, 1, 4096);
            let checkout = pool
                .checkout()
                .expect("the test pool must hand out a buffer");
            let mut kawa: super::super::GenericHttpStream =
                kawa::Kawa::new(kawa::Kind::Response, kawa::Buffer::new(checkout));
            let mut context = test_http_context(Ulid::generate());
            context.client_is_http10 = true;
            let mut head = Vec::new();
            super::super::hpack::Encoder::new()
                .encode_header_into((b":status", status.as_bytes()), &mut head);
            let (_, result) = kawa::h2::headers::decode_head(
                &mut super::super::hpack::Decoder::new(),
                &mut kawa,
                &head,
                false,
                kawa::h2::headers::FieldBlockLimits {
                    max_list_size: 4096,
                    max_fields: 1,
                },
                &mut context,
            );
            assert_eq!(result, Ok(()), "{status}");
            assert_eq!(context.keep_alive_frontend, is_kept, "{status}");
        }
    }

    /// An H1 client keeps its connection behind the response of an HTTP/2
    /// backend, unless it may end that response early. The head is judged
    /// before its framing is settled, so a length of zero and a status without
    /// content are read from the head itself, and a `content-range` is held
    /// against `content-length` in whichever order the two fields come. A `205`
    /// that states no length may still have content.
    ///
    /// TO SEE THIS RED, leave `BodySize::Length(0)` or `status_has_no_content`
    /// out of `may_have_content` in `HttpContext::on_response_headers`
    /// (`crates/proto/src/protocol/kawa_h1/editor.rs`).
    #[test]
    fn an_h1_client_keeps_its_connection_behind_an_h2_response_it_reads_whole() {
        // (fields of the response, keeps the client connection)
        let cases = [
            (
                ":status: 206\ncontent-length: 5\ncontent-range: bytes 0-4/5",
                true,
            ),
            (
                ":status: 206\ncontent-range: bytes 0-4/5\ncontent-length: 5",
                true,
            ),
            (
                ":status: 206\ncontent-length: 5\ncontent-range: bytes 0-0/1",
                false,
            ),
            (
                ":status: 206\ncontent-range: bytes 0-0/1\ncontent-length: 5",
                false,
            ),
            (
                ":status: 416\ncontent-range: bytes */5\ncontent-length: 0",
                true,
            ),
            (":status: 304\ncontent-range: bytes 0-0/1", true),
            (":status: 103\ncontent-range: bytes 0-0/1", true),
            (":status: 205\ncontent-length: 0", true),
            (":status: 205\ncontent-length: 5", false),
            (":status: 205", false),
        ];
        for (fields, is_kept) in cases {
            let mut pool = Pool::with_capacity(1, 1, 4096);
            let checkout = pool
                .checkout()
                .expect("the test pool must hand out a buffer");
            let mut kawa: super::super::GenericHttpStream =
                kawa::Kawa::new(kawa::Kind::Response, kawa::Buffer::new(checkout));
            let mut context = test_http_context(Ulid::generate());
            let mut head = Vec::new();
            let mut encoder = super::super::hpack::Encoder::new();
            for field in fields.lines() {
                let (name, value) = field.rsplit_once(": ").expect("premise: a field");
                encoder.encode_header_into((name.as_bytes(), value.as_bytes()), &mut head);
            }
            let (_, result) = kawa::h2::headers::decode_head(
                &mut super::super::hpack::Decoder::new(),
                &mut kawa,
                &head,
                false,
                kawa::h2::headers::FieldBlockLimits {
                    max_list_size: 4096,
                    max_fields: 3,
                },
                &mut context,
            );
            assert_eq!(result, Ok(()), "{fields:?}");
            assert_eq!(context.keep_alive_frontend, is_kept, "{fields:?}");
        }
    }

    /// What kawa's H1 serializer writes to an H1 client for the header
    /// section `head` of an H2 backend response to a `method` request, whose
    /// HEADERS frame carries END_STREAM if `end_stream`, and whether the
    /// response was then complete (`ParsingPhase::Terminated`).
    fn h1_head_of_an_h2_response(
        method: crate::protocol::kawa_h1::parser::Method,
        head: &[(&[u8], &[u8])],
        end_stream: bool,
    ) -> (String, bool) {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let checkout = pool
            .checkout()
            .expect("the test pool must hand out a buffer");
        let mut kawa: super::super::GenericHttpStream =
            kawa::Kawa::new(kawa::Kind::Response, kawa::Buffer::new(checkout));
        let mut context = test_http_context(Ulid::generate());
        context.method = Some(method);
        let mut encoded = Vec::new();
        let mut encoder = super::super::hpack::Encoder::new();
        for &(name, value) in head {
            encoder.encode_header_into((name, value), &mut encoded);
        }
        let (_, result) = super::super::pkawa::handle_header(
            &mut super::super::hpack::Decoder::new(),
            &mut crate::protocol::mux::h2_scheduler::Prioriser::default(),
            1,
            &mut kawa,
            &encoded,
            end_stream,
            &mut context,
            super::super::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
        );
        assert!(result.is_ok(), "handle_header failed: {:?}", result.err());
        let terminated = kawa.is_terminated();
        kawa.prepare(&mut kawa::h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let bytes: Vec<u8> = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect();
        (String::from_utf8_lossy(&bytes).into_owned(), terminated)
    }

    /// An H2 response whose header section arrives without END_STREAM gains
    /// no `Transfer-Encoding` towards an H1 client when it has no content by
    /// definition (RFC 9110 §6.4.1): a 1xx or a 204 (RFC 9112 §6.1 MUST NOT),
    /// a 304 or a response to HEAD. A 1xx or a 204 also loses the
    /// `content-length` the backend sent, which a server MUST NOT send in
    /// them (RFC 9110 §8.6), while a 304 or a response to HEAD keeps it. A
    /// 1xx is complete at its head (`ParsingPhase::Terminated`), the final
    /// response following on the same stream; any other response waits for
    /// the END_STREAM of its stream (RFC 9113 §8.1). A `200` to GET still
    /// gains chunked framing.
    ///
    /// TO SEE THIS RED: drop the `no_content` guard of the chunked upgrade in
    /// `read_head` (`crates/kawa/src/protocol/h2/headers.rs`), or its removal
    /// of a 1xx or 204 `content-length`.
    #[test]
    fn a_bodiless_h2_response_gains_no_transfer_encoding_towards_an_h1_client() {
        use crate::protocol::kawa_h1::parser::Method;
        /// The header fields of a response, `:status` first.
        type Head = &'static [(&'static [u8], &'static [u8])];
        let cases: [(Method, Head, &str, bool); 10] = [
            (
                Method::Get,
                &[(b":status", b"204")],
                "HTTP/1.1 204 FromH2\r\n",
                false,
            ),
            (
                Method::Get,
                &[(b":status", b"204"), (b"content-length", b"0")],
                "HTTP/1.1 204 FromH2\r\n",
                false,
            ),
            (
                Method::Get,
                &[(b":status", b"304")],
                "HTTP/1.1 304 FromH2\r\n",
                false,
            ),
            (
                Method::Get,
                &[(b":status", b"304"), (b"content-length", b"5")],
                "HTTP/1.1 304 FromH2\r\ncontent-length: 5\r\n",
                false,
            ),
            (
                Method::Get,
                &[(b":status", b"103"), (b"link", b"</a.css>")],
                "HTTP/1.1 103 FromH2\r\nlink: </a.css>\r\n",
                true,
            ),
            (
                Method::Get,
                &[
                    (b":status", b"103"),
                    (b"content-length", b"5"),
                    (b"link", b"</a.css>"),
                ],
                "HTTP/1.1 103 FromH2\r\nlink: </a.css>\r\n",
                true,
            ),
            (
                Method::Head,
                &[(b":status", b"200")],
                "HTTP/1.1 200 FromH2\r\n",
                false,
            ),
            (
                Method::Head,
                &[(b":status", b"200"), (b"content-length", b"5")],
                "HTTP/1.1 200 FromH2\r\ncontent-length: 5\r\n",
                false,
            ),
            (
                Method::Head,
                &[(b":status", b"200"), (b"content-length", b"0")],
                "HTTP/1.1 200 FromH2\r\ncontent-length: 0\r\n",
                false,
            ),
            (
                Method::Get,
                &[(b":status", b"200")],
                "HTTP/1.1 200 FromH2\r\nTransfer-Encoding: chunked\r\n",
                false,
            ),
        ];
        for (method, head, status_and_fields, terminated) in cases {
            let (bytes, complete) = h1_head_of_an_h2_response(method.clone(), head, false);
            let bytes = bytes
                .split("\r\n")
                .filter(|line| !line.starts_with("Sozu-Id: "))
                .collect::<Vec<_>>()
                .join("\r\n");
            assert_eq!(
                (bytes, complete),
                (format!("{status_and_fields}\r\n"), terminated),
                "{method:?} {head:?}"
            );
        }
    }

    /// The same head carried by a HEADERS frame flagged END_STREAM reaches an
    /// H1 client unchanged, and the response is complete there, whatever
    /// `content-length` it states: it describes a body that never comes.
    ///
    /// TO SEE THIS RED: in `read_head`
    /// (`crates/kawa/src/protocol/h2/headers.rs`), pick the parsing phase of a
    /// message that ends its stream from its framing alone.
    #[test]
    fn a_bodiless_h2_response_that_ends_its_stream_is_complete() {
        use crate::protocol::kawa_h1::parser::Method;
        for (method, status) in [
            (Method::Get, &b"204"[..]),
            (Method::Get, b"304"),
            (Method::Head, b"200"),
        ] {
            for length in [None, Some(&b"0"[..]), Some(b"5")] {
                // RFC 9110 §8.6: a 204 has no `content-length`.
                if status == b"204" && length.is_some() {
                    continue;
                }
                let mut head = vec![(&b":status"[..], status)];
                head.extend(length.map(|length| (&b"content-length"[..], length)));
                let (open, _) = h1_head_of_an_h2_response(method.clone(), &head, false);
                let (ended, complete) = h1_head_of_an_h2_response(method.clone(), &head, true);
                let fields = |wire: &str| {
                    wire.split("\r\n")
                        .filter(|line| !line.starts_with("Sozu-Id: "))
                        .map(ToOwned::to_owned)
                        .collect::<Vec<_>>()
                };
                assert_eq!(fields(&ended), fields(&open), "{method:?} {head:?}");
                assert!(complete, "{method:?} {head:?}");
            }
        }
    }

    /// Which responses `response_has_no_body` treats as bodiless.
    #[test]
    fn a_response_has_no_body_for_head_204_and_304_only() {
        use crate::protocol::kawa_h1::parser::Method;
        let cases = [
            (Some(Method::Head), Some(200), true),
            (Some(Method::Get), Some(204), true),
            (Some(Method::Get), Some(304), true),
            (Some(Method::Get), Some(200), false),
            (Some(Method::Post), Some(205), false),
            (None, None, false),
        ];
        for (method, status, expected) in cases {
            let mut context = test_http_context(Ulid::generate());
            context.method = method.clone();
            context.status = status;
            assert_eq!(
                ConnectionH1::response_has_no_body(&context),
                expected,
                "{method:?} {status:?}"
            );
        }
    }

    /// The header section of a length-framed message closed with
    /// `end_stream` (a message with no body) is not a trailer block: it is
    /// written whole.
    #[test]
    fn a_length_framed_header_section_is_not_taken_for_trailers() {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let checkout = pool
            .checkout()
            .expect("the test pool must hand out a buffer");
        let mut kawa: super::super::GenericHttpStream =
            kawa::Kawa::new(kawa::Kind::Response, kawa::Buffer::new(checkout));
        kawa.body_size = kawa::BodySize::Length(0);
        kawa.push_block(kawa::Block::StatusLine);
        kawa.push_block(kawa::Block::Header(kawa::Pair {
            key: kawa::Store::Static(b"Content-Length"),
            val: kawa::Store::Static(b"0"),
        }));
        kawa.push_block(kawa::Block::Flags(kawa::Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: true,
        }));
        assert!(!ConnectionH1::drop_length_framed_trailers(&mut kawa));
        assert_eq!(kawa.blocks.len(), 3, "the header section stays whole");
    }

    /// A `Cookies` block belongs to a header section: a length-framed
    /// request whose header section ends with its cookies and closes with
    /// `end_stream` is not a trailer block, and is written whole.
    ///
    /// TO SEE THIS RED: drop the `kawa::Block::Cookies` arm from the
    /// header-section guard of `drop_length_framed_trailers`.
    #[test]
    fn a_length_framed_header_section_ending_with_cookies_is_not_taken_for_trailers() {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let checkout = pool
            .checkout()
            .expect("the test pool must hand out a buffer");
        let mut kawa: super::super::GenericHttpStream =
            kawa::Kawa::new(kawa::Kind::Request, kawa::Buffer::new(checkout));
        kawa.body_size = kawa::BodySize::Length(0);
        kawa.push_block(kawa::Block::StatusLine);
        kawa.push_block(kawa::Block::Header(kawa::Pair {
            key: kawa::Store::Static(b"Content-Length"),
            val: kawa::Store::Static(b"0"),
        }));
        kawa.push_block(kawa::Block::Cookies);
        kawa.push_block(kawa::Block::Flags(kawa::Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: true,
        }));
        assert!(!ConnectionH1::drop_length_framed_trailers(&mut kawa));
        assert_eq!(kawa.blocks.len(), 4, "the header section stays whole");
        assert!(
            matches!(
                kawa.blocks.back(),
                Some(kawa::Block::Flags(kawa::Flags {
                    end_header: true,
                    ..
                }))
            ),
            "the header section keeps its closing empty line"
        );
    }

    /// A response to HEAD declares the length of the body it does not carry
    /// (RFC 9110 §9.3.2): its header section alone ends the message with
    /// `end_stream`, under a non-zero `Content-Length`. It is not a trailer
    /// block, and is written whole.
    ///
    /// TO SEE THIS RED: drop the `kawa::Block::StatusLine` arm from the
    /// header-section guard of `drop_length_framed_trailers`.
    #[test]
    fn a_header_only_head_response_is_not_taken_for_trailers() {
        let mut pool = Pool::with_capacity(1, 1, 4096);
        let checkout = pool
            .checkout()
            .expect("the test pool must hand out a buffer");
        let mut kawa: super::super::GenericHttpStream =
            kawa::Kawa::new(kawa::Kind::Response, kawa::Buffer::new(checkout));
        kawa.body_size = kawa::BodySize::Length(5);
        kawa.push_block(kawa::Block::StatusLine);
        kawa.push_block(kawa::Block::Header(kawa::Pair {
            key: kawa::Store::Static(b"Content-Length"),
            val: kawa::Store::Static(b"5"),
        }));
        kawa.push_block(kawa::Block::Flags(kawa::Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: true,
        }));
        assert!(!ConnectionH1::drop_length_framed_trailers(&mut kawa));
        assert_eq!(kawa.blocks.len(), 3, "the header section stays whole");
        assert!(
            matches!(
                kawa.blocks.back(),
                Some(kawa::Block::Flags(kawa::Flags {
                    end_header: true,
                    ..
                }))
            ),
            "the header section keeps its closing empty line"
        );
    }

    /// `ConnectionH1::terminate_close_delimited` at a backend EOF: only a body
    /// with neither `Content-Length` nor chunked coding is delimited by the
    /// close (RFC 9112 §6.3 rule 8). A `Content-Length` body still missing
    /// bytes (rule 5) and a chunked body without its terminating zero chunk
    /// (§7.1) are truncated and end in the Error phase, which the H2
    /// converter turns into RST_STREAM and the H1 frontend into a close.
    ///
    /// Red on `d5161919`: the `Content-Length` case ended `Terminated`
    /// (sozu-proxy/sozu#1633).
    #[test]
    fn only_a_close_delimited_body_ends_cleanly_at_the_backend_eof() {
        let cases: [(&[u8], bool); 3] = [
            (b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabcd", true),
            (
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n",
                true,
            ),
            (b"HTTP/1.1 200 OK\r\n\r\nabcd", false),
        ];
        for (bytes, truncated) in cases {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let mut context = test_context(&pool);
            let id = context
                .create_stream(Ulid::generate(), 1 << 16)
                .expect("the test pool must hand out stream buffers");
            let kawa = &mut context.streams[id].back;
            kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
            kawa.storage.fill(bytes.len());
            kawa::h1::parse(kawa, &mut kawa::h1::NoCallbacks);
            assert!(
                kawa.is_main_phase() && !kawa.is_terminated(),
                "premise: {:?} is in its body phase",
                kawa.body_size
            );
            ConnectionH1::terminate_close_delimited(kawa, id);
            if truncated {
                assert!(
                    kawa.is_error(),
                    "a truncated {:?} body must end in Error, got {:?}",
                    kawa.body_size,
                    kawa.parsing_phase
                );
            } else {
                assert!(
                    kawa.is_terminated(),
                    "a close-delimited body ends cleanly, got {:?}",
                    kawa.parsing_phase
                );
            }
        }
    }

    /// An HTTP/1.1 response with neither `Content-Length` nor chunked coding
    /// is delimited by the close of the connection (RFC 9112 §6.3 rule 8),
    /// whether or not it also carries `Connection: close`: that header is
    /// advisory (RFC 9112 §9.6) and the framing rule does not depend on it.
    /// The backend's EOF is therefore the end of a complete response, not a
    /// truncation: the stream must end cleanly, not in the Error phase that
    /// makes an H2 frontend send RST_STREAM(INTERNAL_ERROR) and an H1
    /// frontend drop the parsed-but-unwritten tail.
    ///
    /// Driven through the real `H1Shell::readable` (which runs the
    /// `on_response_headers` callback that decides `keep_alive_backend`)
    /// over a loopback backend that sends the response and closes, then
    /// through `H1Shell::close`, which is what the dead-backend sweep
    /// calls on the backend's HUP. The first case is the control: with
    /// `Connection: close` the same path already ends cleanly.
    #[test]
    fn an_unframed_http11_response_without_connection_close_is_not_truncated_by_the_backend_eof() {
        const FRONTEND: Token = Token(0);
        let cases: [(&[u8], &str); 2] = [
            (
                b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabcd",
                "with Connection: close",
            ),
            (b"HTTP/1.1 200 OK\r\n\r\nabcd", "without Connection: close"),
        ];
        for (response, label) in cases {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let mut context = test_context(&pool);
            context
                .create_stream(Ulid::generate(), 1 << 16)
                .expect("the test pool must hand out stream buffers");
            let (front_socket, _front_peer) = connected_socket();
            let mut frontend =
                Connection::new_h1_server(Ulid::generate(), front_socket, Duration::from_secs(60));
            let (back_socket, mut back_peer) = connected_socket();
            let backend_ulid = Ulid::generate();
            let mut client = h1_of(Connection::new_h1_client(
                backend_ulid,
                SessionTcpStream::new(back_socket, backend_ulid, None),
                "test-cluster".into(),
                test_backend_id(cached_peer()),
                Duration::from_secs(60),
            ));
            if let Position::Client(_, _, status) = &mut client.position {
                *status = BackendStatus::Connected;
            }
            assert!(
                client.start_stream(0, &mut context),
                "{label}: premise: the backend connection must accept the stream"
            );
            context.streams[0].state = StreamState::Linked(FRONTEND);
            context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;

            back_peer
                .write_all(response)
                .expect("the loopback backend peer must accept the response");
            back_peer
                .shutdown(std::net::Shutdown::Both)
                .expect("the loopback backend peer must close after its response");

            // The backend read stops on a short read, so the bytes and the EOF
            // come back from successive reads. Bounded: a read that never
            // reports the EOF fails the premise below instead of hanging.
            for _ in 0..64 {
                client.readiness.event.insert(Ready::READABLE);
                client.readable(&mut context, EndpointServer(&mut frontend));
                if client.readiness.event.is_hup() {
                    break;
                }
            }
            assert!(
                client.readiness.event.is_hup(),
                "{label}: premise: the backend EOF must have been read"
            );
            let stream = &context.streams[0];
            assert!(
                !stream.back.is_error(),
                "{label}: premise: a complete response is not an error, got {:?}",
                stream.back.parsing_phase
            );
            assert_eq!(
                stream.back.body_size,
                kawa::BodySize::Empty,
                "{label}: premise: the response has neither Content-Length nor chunked coding"
            );
            let keep_alive_backend = stream.context.keep_alive_backend;

            client.close(&mut context, EndpointServer(&mut frontend));

            let back = &context.streams[0].back;
            assert!(
                !back.is_error(),
                "{label}: a close-delimited response complete at the backend EOF must \
                 not be ended as truncated (keep_alive_backend={keep_alive_backend}), \
                 got {:?}",
                back.parsing_phase
            );
            assert!(
                back.is_terminated(),
                "{label}: a close-delimited response complete at the backend EOF must \
                 end cleanly, got {:?}",
                back.parsing_phase
            );
        }
    }

    /// Two H1 cores and nothing else: the backend of a client connection is
    /// the client connection of the other.
    #[derive(Debug)]
    struct PeerCore<'a>(&'a mut ConnectionH1);

    impl Endpoint for PeerCore<'_> {
        fn readiness(&self, _: Token) -> &Readiness {
            &self.0.readiness
        }

        fn readiness_mut(&mut self, _: Token) -> &mut Readiness {
            &mut self.0.readiness
        }

        fn peer_rtt(&self, _: Token) -> Option<Duration> {
            None
        }

        fn local_rtt(&self) -> Option<Duration> {
            None
        }

        fn is_http2(&self, _: Token) -> bool {
            false
        }

        fn end_stream<L: ListenerHandler + L7ListenerHandler>(
            &mut self,
            _: Token,
            stream: GlobalStreamId,
            context: &mut Context<L>,
        ) {
            if self.0.end_stream(stream, context) == H1EndStreamTarget::Probe {
                self.0
                    .end_exchange(stream, context, UnsolicitedInput::Nothing);
            }
        }

        fn start_stream<L: ListenerHandler + L7ListenerHandler>(
            &mut self,
            _: Token,
            stream: GlobalStreamId,
            context: &mut Context<L>,
        ) -> bool {
            self.0.start_stream(stream, context)
        }
    }

    /// The core of a client connection and the one of a backend connection,
    /// over a stream that no request uses yet.
    fn two_h1_cores<L: ListenerHandler + L7ListenerHandler>(
        context: &mut Context<L>,
    ) -> (ConnectionH1, ConnectionH1) {
        context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the test pool must hand out stream buffers");
        let new_core = |position| {
            ConnectionH1::new(
                Ulid::generate(),
                Some(cached_peer()),
                position,
                Duration::from_secs(60),
                Ready::READABLE | Ready::HUP | Ready::ERROR,
                Instant::now(),
            )
        };
        let backend = Position::Client(
            "test-cluster".into(),
            test_backend_id(cached_peer()),
            BackendStatus::Connected,
        );
        (new_core(Position::Server), new_core(backend))
    }

    /// One read pass of `core` that receives `bytes` and then has nothing more
    /// to read.
    fn read_pass<L: ListenerHandler + L7ListenerHandler>(
        core: &mut ConnectionH1,
        peer: &mut ConnectionH1,
        context: &mut Context<L>,
        bytes: &[u8],
    ) {
        let H1ReadTarget::Fill { stream_id } = core.poll_read_target(context) else {
            panic!("a connection with a stream and room in its buffer must read");
        };
        core.read_space(context, stream_id)[..bytes.len()].copy_from_slice(bytes);
        let step = core.handle_read(
            context,
            PeerCore(peer),
            stream_id,
            bytes.len(),
            SocketResult::WouldBlock,
            false,
        );
        assert!(
            matches!(step, H1StepTarget::Done(MuxResult::Continue)),
            "a read of a valid message goes on"
        );
    }

    /// One write pass of `core` towards something that takes at most `room`
    /// bytes. Returns the bytes it took.
    fn write_pass<L: ListenerHandler + L7ListenerHandler>(
        core: &mut ConnectionH1,
        peer: &mut ConnectionH1,
        context: &mut Context<L>,
        room: usize,
    ) -> Vec<u8> {
        let H1WriteTarget::Transmit { stream_id, .. } = core.poll_write_target(context) else {
            panic!("a connection whose stream has bytes to send must write");
        };
        let kawa = core.write_buffer(context, stream_id);
        let mut sent: Vec<u8> = kawa
            .as_io_slice()
            .iter()
            .flat_map(|slice| slice.iter().copied())
            .collect();
        let queued = sent.len();
        sent.truncate(room);
        kawa.consume(sent.len());
        let written = H1Written {
            size: sent.len(),
            status: if sent.len() < queued {
                SocketResult::WouldBlock
            } else {
                SocketResult::Continue
            },
            flush_only: false,
            tls_wants_write: false,
        };
        let step = core.handle_write(context, PeerCore(peer), stream_id, written);
        assert!(
            matches!(step, H1StepTarget::Done(MuxResult::Continue)),
            "a write on a connection both sides keep goes on"
        );
        sent
    }

    /// [`ConnectionH1`] needs no socket: driven over byte slices, two of them
    /// carry a request to a backend and its response back, and both
    /// connections are ready for the next one.
    ///
    /// The request arrives in two reads and the response leaves in two writes,
    /// so each half of a pass is told once that the other side took less than
    /// there was.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_read`, fill the storage with
    /// 0 bytes in place of `size`. Nothing that was read is then parsed, and
    /// `the whole request is queued for a backend` fails.
    #[test]
    fn two_h1_cores_carry_an_exchange_over_byte_slices() {
        const FRONTEND: Token = Token(0);
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let mut context = test_context(&pool);
        let (mut client_side, mut backend_side) = two_h1_cores(&mut context);

        read_pass(
            &mut client_side,
            &mut backend_side,
            &mut context,
            b"GET /path HTTP/1.1\r\nHost: exam",
        );
        assert!(
            context.pending_links.is_empty(),
            "half a request goes nowhere"
        );
        read_pass(
            &mut client_side,
            &mut backend_side,
            &mut context,
            b"ple.com\r\n\r\n",
        );
        assert_eq!(
            context.pending_links.pop_front(),
            Some(0),
            "the whole request is queued for a backend"
        );

        // What the router does once it has picked the connection.
        context.link_stream(0, BACKEND);
        assert!(
            PeerCore(&mut backend_side).start_stream(FRONTEND, 0, &mut context),
            "a connected backend connection takes the stream"
        );
        let request = write_pass(
            &mut backend_side,
            &mut client_side,
            &mut context,
            usize::MAX,
        );
        assert!(
            request.starts_with(b"GET /path HTTP/1.1\r\nHost: example.com\r\n")
                && request.ends_with(b"\r\n\r\n"),
            "the backend receives the request: {}",
            String::from_utf8_lossy(&request)
        );

        read_pass(
            &mut backend_side,
            &mut client_side,
            &mut context,
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello",
        );
        assert!(
            client_side.readiness.interest.is_writable()
                && client_side.readiness.event.is_writable(),
            "the response wakes the client side: no socket will"
        );
        let mut response = write_pass(&mut client_side, &mut backend_side, &mut context, 12);
        assert_eq!(
            context.streams[0].state,
            StreamState::Linked(BACKEND),
            "a response cut by a full socket keeps its backend"
        );
        response.extend(write_pass(
            &mut client_side,
            &mut backend_side,
            &mut context,
            usize::MAX,
        ));
        assert!(
            response.starts_with(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n")
                && response.ends_with(b"\r\n\r\nhello"),
            "the client receives the response: {}",
            String::from_utf8_lossy(&response)
        );

        assert_eq!(
            context.streams[0].state,
            StreamState::Idle,
            "the client connection waits for its next request"
        );
        assert!(
            matches!(
                backend_side.position,
                Position::Client(_, _, BackendStatus::KeepAlive)
            ),
            "the backend connection goes back to the pool: {backend_side:?}"
        );
    }

    /// The end of the backend's stream ends a body with neither
    /// `Content-Length` nor chunked coding. A reset does not: "considered
    /// complete unless an error was indicated by the underlying connection"
    /// (RFC 9112 §8). The client keeps what came of it, and the response ends
    /// in error, for which an HTTP/2 client gets a RST_STREAM.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_read`, call
    /// `Self::terminate_close_delimited` whatever `reset` is, in either of the
    /// two places that ask.
    #[test]
    fn a_reset_cuts_a_body_that_only_the_end_of_the_stream_delimits() {
        const FRONTEND: Token = Token(0);
        const BACKEND: Token = Token(1);
        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\n\r\nabcd";

        for reset in [false, true] {
            // The socket tells the end behind the last bytes, or with them.
            for together in [false, true] {
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
                let mut context = test_context(&pool);
                let (mut client_side, mut backend_side) = two_h1_cores(&mut context);
                read_pass(
                    &mut client_side,
                    &mut backend_side,
                    &mut context,
                    b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n",
                );
                context.link_stream(0, BACKEND);
                assert!(
                    PeerCore(&mut backend_side).start_stream(FRONTEND, 0, &mut context),
                    "premise: a connected backend connection takes the stream"
                );
                write_pass(
                    &mut backend_side,
                    &mut client_side,
                    &mut context,
                    usize::MAX,
                );

                let last = if together {
                    RESPONSE
                } else {
                    read_pass(&mut backend_side, &mut client_side, &mut context, RESPONSE);
                    b""
                };
                let H1ReadTarget::Fill { stream_id } = backend_side.poll_read_target(&mut context)
                else {
                    panic!("premise: the backend connection goes on reading");
                };
                backend_side.read_space(&mut context, stream_id)[..last.len()]
                    .copy_from_slice(last);
                backend_side.handle_read(
                    &mut context,
                    PeerCore(&mut client_side),
                    stream_id,
                    last.len(),
                    SocketResult::Closed,
                    reset,
                );

                let back = &context.streams[0].back;
                assert_eq!(
                    (back.is_error(), back.is_terminated()),
                    (reset, !reset),
                    "reset: {reset}, together: {together}: {:?}",
                    back.parsing_phase
                );
                assert!(
                    !back.blocks.is_empty() || !back.out.is_empty(),
                    "reset: {reset}, together: {together}: what came is forwarded"
                );
            }
        }
    }

    // ── A backend connection that serves one session after the other ──────

    /// What a second session says of the backend of [`linked_backend_connection`].
    fn link_to_another_session(now: Instant) -> SessionLink {
        SessionLink {
            session_ulid: Ulid::generate(),
            backend: BackendId {
                slot: BackendSlot(7),
                observe: sozu_command::proto::command::ObserveMode::Layer7,
                ..test_backend_id(cached_peer())
            },
            timeout_duration: Duration::from_secs(7),
            now,
            stream_idle_timeout: Duration::from_secs(11),
            stream_read_grace: Duration::from_secs(2),
            flood_config: Default::default(),
            graceful_shutdown_deadline: None,
        }
    }

    /// Another session gets the connection under its own name, and its request is
    /// answered on it. The close of the connection still counts where its open did.
    ///
    /// TO SEE THIS RED: in `BackendId::rebind` (`crates/proto/src/protocol/mux/mod.rs`),
    /// replace the whole identity (`*self = minted.clone()`). Its own assertion fires
    /// first, and without it: `the metrics lifetime of the open`.
    #[test]
    fn another_session_gets_the_connection_under_its_own_name() {
        let BackendReadFixture {
            context: _first_session,
            mut client,
            mut backend_peer,
            _pool,
            ..
        } = end_stream_after(AfterResponse::Nothing);
        assert!(client.is_at_rest());
        let last_session = client.core.session_ulid;
        let opened_in = match &client.core.position {
            Position::Client(_, backend, _) => backend.metric_incarnation(),
            Position::Server => unreachable!("the fixture dials a backend"),
        };
        let served = client.core.requests;
        let link = link_to_another_session(Instant::now() + Duration::from_secs(60));

        client.rebind(&link);

        assert_eq!(client.core.session_ulid, link.session_ulid);
        assert_eq!(client.core.timeout_duration, link.timeout_duration);
        assert_eq!(
            client.core.poll_timeout(),
            Some(link.now + link.timeout_duration)
        );
        assert_eq!(client.core.requests, served);
        let Position::Client(cluster, backend, BackendStatus::KeepAlive) = &client.core.position
        else {
            panic!("it waits for a request: {:?}", client.core.position);
        };
        assert_eq!(&**cluster, "test-cluster");
        assert_eq!(
            backend.slot(),
            BackendSlot(7),
            "it charges the slot of the new session"
        );
        assert!(
            backend.observes(Observation::ResponseStatus(500)),
            "it observes what the new session does"
        );
        assert_eq!(
            backend.metric_incarnation(),
            opened_in,
            "the metrics lifetime of the open"
        );
        let line = log_context!(client.core);
        assert!(
            line.contains(&link.session_ulid.to_string())
                && !line.contains(&last_session.to_string()),
            "its log lines name the new session alone: {line}"
        );

        // The request of the second session.
        let mut context = test_context(&_pool);
        let gid = context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the test pool must hand out stream buffers");
        context.streams[gid].state = StreamState::Linked(Token(1));
        assert!(client.start_stream(gid, &mut context));
        assert!(!client.is_at_rest(), "a request waits for its answer");
        assert!(client.core.reused_from_pool);
        let (front_socket, _front_peer) = connected_socket();
        let mut frontend =
            Connection::new_h1_server(link.session_ulid, front_socket, Duration::from_secs(60));
        feed_backend(
            &mut backend_peer,
            &mut client,
            &mut context,
            &mut frontend,
            FIRST_RESPONSE,
            |context| context.streams[gid].back.is_terminated(),
        );
    }

    /// The socket names the session in its own log lines.
    #[test]
    fn the_socket_of_the_connection_names_its_new_session() {
        let (socket, _peer) = connected_socket();
        let first = Ulid::generate();
        let mut client = h1_of(Connection::new_h1_client(
            first,
            SessionTcpStream::new(socket, first, Some(cached_peer())),
            "test-cluster".into(),
            test_backend_id(cached_peer()),
            Duration::from_secs(60),
        ));
        if let Position::Client(_, _, status) = &mut client.core.position {
            *status = BackendStatus::KeepAlive;
        }
        let link = link_to_another_session(Instant::now());
        client.rebind(&link);
        assert_eq!(client.socket.session_ulid(), Some(link.session_ulid));
        assert_eq!(
            SocketHandler::peer_addr(&client.socket),
            Some(cached_peer())
        );
    }

    /// A connection whose backend sent nothing past its response is at rest, and no
    /// other one: the same rows as `a_backend_that_sent_bytes_past_its_response_is_not_pooled`.
    /// Then, one at a time, what a session may leave behind.
    #[test]
    fn a_connection_with_something_left_of_its_session_is_not_at_rest() {
        for (after, is_at_rest) in [
            (AfterResponse::Nothing, true),
            (AfterResponse::SurplusInTheSameWrite, false),
            (AfterResponse::SurplusLater, false),
            (AfterResponse::StaleReadableOnly, true),
            (AfterResponse::TimeoutNotice, false),
            (AfterResponse::Close, false),
        ] {
            assert_eq!(
                end_stream_after(after).client.is_at_rest(),
                is_at_rest,
                "{after:?}"
            );
        }

        type Leave = fn(&mut ConnectionH1);
        let left: [(&str, Leave); 10] = [
            ("a frontend", |c| c.position = Position::Server),
            ("a request", |c| c.stream = Some(0)),
            ("a full buffer", |c| c.parked_on_buffer_pressure = true),
            ("a failed write", |c| c.write_failed = true),
            ("a close_notify", |c| c.close_notify_sent = true),
            ("a linger", |c| {
                c.linger = Linger::Pending {
                    deadline: Instant::now(),
                };
            }),
            ("bytes", |c| c.readiness.event.insert(Ready::READABLE)),
            ("a hang-up", |c| c.readiness.event.insert(Ready::HUP)),
            ("an error", |c| c.readiness.event.insert(Ready::ERROR)),
            ("a closed side", |c| {
                c.readiness.event.insert(Ready::WRITE_CLOSED);
            }),
        ];
        for (what, leave) in left {
            let mut client = end_stream_after(AfterResponse::Nothing).client;
            leave(&mut client.core);
            assert!(!client.is_at_rest(), "{what} is left");
        }
    }
}
