//! HTTP/1.1 and HTTP/2 multiplexing layer.
//!
//! This module unifies HTTP/1.1 and HTTP/2 behind a single [`Mux`] session
//! state machine that integrates with sozu's mio event loop. The key types:
//!
//! - [`Mux`]: The top-level session state, generic over socket (`TcpStream` or
//!   `FrontRustls`) and listener. Implements `SessionState`.
//! - [`Connection`]: Enum dispatching to [`ConnectionH1`] or [`ConnectionH2`]
//!   for protocol-specific readable/writable logic.
//! - [`Stream`]: Per-request state with front/back kawa buffers, metrics, and
//!   lifecycle tracking. Shared between H1 and H2 paths.
//! - [`Context`]: Per-session context (cluster, backends, routing, timeouts).
//!
//! The H2 implementation handles RFC 9113 framing, HPACK (RFC 7541), flow
//! control, flood detection (CVE-2023-44487, CVE-2019-9512/9514/9515/9518,
//! CVE-2024-27316), and graceful shutdown (double-GOAWAY per RFC 9113 §6.8).

use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    fmt::Debug,
    io::ErrorKind,
    net::{Shutdown, SocketAddr},
    rc::{Rc, Weak},
    sync::Arc,
    time::{Duration, Instant},
};

use kawa::response::{
    holds_bytes_behind_interim_head, holds_protocol_switch, holds_whole_response,
};
use rand::rngs::StdRng;
use rusty_ulid::Ulid;
use sozu_command::{
    logging::ansi_palette, proto::command::ObserveMode, ready::Ready, state::ClusterId,
};

/// Protocol label + session descriptor used as a prefix on every [`Mux`] log
/// line. Matches the RUSTLS log-context convention:
/// `[<ulid> - - -]\tMUX\tSession(...)\t >>>`. When colored output is enabled
/// (via [`ansi_palette`]) the label is wrapped in bold bright-white ANSI
/// (uniform across every protocol) and the session detail block is rendered
/// in light grey.
///
/// Fields included in the session block:
/// - `frontend` — mio token of the frontend socket
/// - `peer` — [`Connection::peer_address`]: a snapshot, not a live lookup
/// - `streams` — number of streams currently held by the [`Context`]
/// - `backends` — number of backend connections in the [`Router`]
/// - `pending_links` — streams waiting to be linked to a backend
/// - `readiness` — frontend mio readiness snapshot
macro_rules! log_context {
    ($self:expr) => {{
        let (open, reset, grey, gray, white) = ansi_palette();
        format!(
            "[{ulid} - - -]\t{open}MUX{reset}\t{grey}Session{reset}({gray}frontend{reset}={white}{frontend}{reset}, {gray}peer{reset}={white}{peer:?}{reset}, {gray}streams{reset}={white}{streams}{reset}, {gray}backends{reset}={white}{backends}{reset}, {gray}pending_links{reset}={white}{pending_links}{reset}, {gray}readiness{reset}={white}{readiness}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            ulid = $self.session_ulid,
            frontend = $self.frontend_token.0,
            peer = $self.frontend.peer_address(),
            streams = $self.context.streams.len(),
            backends = $self.router.backends.len(),
            pending_links = $self.context.pending_links.len(),
            readiness = $self.frontend.readiness(),
        )
    }};
}

/// Lighter variant of [`log_context!`] that omits the
/// `streams`/`backends`/`pending_links` counts. Used at sites where the
/// borrow checker forbids reading `self.router.backends` or
/// `self.context.streams` (e.g. inside a method that already holds a mutable
/// borrow on one of them). The ULID and frontend snapshot still carry enough
/// context to correlate the line back to the rest of the session.
macro_rules! log_context_lite {
    ($self:expr) => {{
        let (open, reset, grey, gray, white) = ansi_palette();
        format!(
            "[{ulid} - - -]\t{open}MUX{reset}\t{grey}Session{reset}({gray}frontend{reset}={white}{frontend}{reset}, {gray}peer{reset}={white}{peer:?}{reset}, {gray}readiness{reset}={white}{readiness}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            ulid = $self.session_ulid,
            frontend = $self.frontend_token.0,
            peer = $self.frontend.peer_address(),
            readiness = $self.frontend.readiness(),
        )
    }};
}

/// Module-level prefix for logs emitted from free functions or routing
/// blocks where no [`Mux`] is in scope. Honours the colored flag.
///
/// Two arms:
/// * `log_module_context!()` — zero-arg, legacy `MUX\t >>>` output. Kept
///   for sites without an `HttpContext` in scope (e.g. the generic
///   `trace!` that fires before the variant-specific match).
/// * `log_module_context!($http_context)` — rich form. `$http_context`
///   must be `&HttpContext`. Produces the same
///   `[session req cluster backend]` bracket as RUSTLS/PIPE/TCP followed
///   by a `Session(...)` block, so MUX lines emitted from variant match
///   arms stay filterable by session ULID or request ULID. Mirrors
///   `router.rs:log_module_context!($http_context)` (see there). Custom
///   methods render only their byte length, and authority renders only its
///   byte length.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}MUX{reset}\t >>>", open = open, reset = reset)
    }};
    ($http_context:expr) => {{
        let (open, reset, grey, gray, white) = ansi_palette();
        let http_ctx: &HttpContext = &$http_context;
        let ctx = http_ctx.log_context();
        format!(
            "{gray}{ctx}{reset}\t{open}MUX{reset}\t{grey}Session{reset}({gray}frontend{reset}={white}{frontend:?}{reset}, {gray}method{reset}={white}{method:?}{reset}, {gray}authority_bytes{reset}={white}{authority_bytes:?}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            ctx = ctx,
            frontend = http_ctx.session_address,
            method = http_ctx.method,
            authority_bytes = http_ctx.authority.as_ref().map(String::len),
        )
    }};
}

use self::h1::UnsolicitedInput;
use self::h2::{LateStreams, MetricEvent};

pub mod answers;
pub mod auth;
pub mod buffer_source;
pub mod connection;
mod converter;
pub mod debug;
mod h1;
mod h2;
mod h2_close;
mod h2_control_tx;
mod h2_drain;
mod h2_flood_detector;
mod h2_flow_control;
mod h2_output;
mod h2_scheduler;
mod h2_stream_table;
mod h2_write_pass;
mod hpack_state;
pub mod idle_backends;
pub mod idle_pool;
pub mod parser;
mod pkawa;
pub mod router;
mod shared;
pub mod stream;

use crate::metrics::names;
use crate::{
    BackendConnectionError, FrontendFromRequestError, Http1Exchange, Interest, L7ListenerHandler,
    L7Proxy, ListenerHandler, Protocol, ProxySession, Readiness, RetrieveClusterError,
    SessionIsToBeClosed, SessionMetrics, SessionResult, StateResult, Token,
    backends::{
        Backend, BackendError, BackendMap, PassiveError, PassiveOutcome, PassiveTransition,
        publish_passive_outcome,
    },
    clock,
    http::HttpListener,
    https::HttpsListener,
    pool::{Checkout, Pool},
    protocol::{SessionState, http::editor::HttpContext},
    retry::RetryPolicy,
    socket::SocketResult,
    timer::TimeoutContainer,
    transport,
};

use crate::protocol::mux::answers::silent_close_answer;
pub(crate) use crate::protocol::mux::answers::{
    forcefully_terminate_answer, set_default_answer, set_default_answer_after,
    set_default_answer_with_retry_after,
};
use crate::protocol::mux::buffer_source::OneBuffer;
use crate::protocol::mux::connection::{EndpointClient, EndpointServer};
use crate::protocol::mux::idle_backends::IdleBackends;
pub(crate) use crate::protocol::mux::shared::drain_tls_close_notify;
pub use crate::protocol::mux::{
    answers::terminate_default_answer,
    buffer_source::{BufferSource, PoolBufferSource},
    connection::Connection,
    debug::{DebugEvent, DebugHistory},
    h1::{ConnectionH1, H1Shell},
    h2::CLIENT_PREFACE_SIZE,
    h2::ConnectionH2,
    h2::H2ByteAccounting,
    h2::H2ConnectionConfig,
    h2::{
        H2ControlFlushTarget, H2FinalizeTarget, H2ForceDisconnectTarget, H2ReadOutcome,
        H2ReadTarget, H2Shell, H2StreamId, H2WritableStateTarget, H2WriteTarget, H2Written,
    },
    h2_flood_detector::H2FloodConfig,
    h2_write_pass::H2WritePass,
    parser::H2Error,
    router::Router,
    stream::{Stream, StreamParts, StreamState},
};
pub(crate) use kawa::h2::serializer;
pub use kawa::h2::{hpack, transmit as h2_transmit};

// ── Tuning Constants ─────────────────────────────────────────────────────────

/// Maximum inner-loop iterations of one `Mux::ready_inner` call, a bound
/// that keeps one session from holding the single-threaded worker. A call
/// that moved stream bytes yields there, counted in
/// `http.mux.loop_budget_yield`, and the event loop resumes it on its next
/// turn (sozu-proxy/sozu#1906). Reaching it without moving a byte is a
/// bug: it increments `http.infinite_loop.error` and logs a warning. A
/// session with output still queued for the client then waits for its next
/// writable event; any other session is closed.
const MAX_LOOP_ITERATIONS: i32 = 10_000;

/// Whether a response in progress waits on the CLIENT rather than on its
/// backend: Sōzu still holds response bytes for this stream that the client
/// has not taken, queued or read behind an interim head whose last bytes the
/// frontend connection has yet to send. `front_pending_write` is that
/// connection's own pending output (`Connection::has_pending_write`, a TLS
/// record for instance); it is stream-specific only on an H1 frontend, so an
/// H2 frontend passes `false` and only the stream's own bytes count.
///
/// `back_timeout` and `front_timeout` bound the inactivity of one socket
/// each (`doc/configure.md`). The two timeout arms of `Mux::timeout_inner`
/// read this predicate with opposite polarity, so exactly one of the two
/// timers can cut a response at any moment: a backend whose bytes Sōzu has
/// stopped reading because a slow client left them queued is not inactive,
/// and neither is a client waiting on a slow backend (sozu-proxy/sozu#1906).
fn response_waits_on_client(stream: &Stream, front_pending_write: bool) -> bool {
    let queued = !stream.back.out.is_empty() || !stream.back.blocks.is_empty();
    debug_assert!(
        stream.back.consumed,
        "only a response in progress can wait on either peer"
    );
    debug_assert_eq!(
        queued,
        !stream.back.is_completed(),
        "kawa's `is_completed` is exactly \"nothing queued\""
    );
    queued || front_pending_write || holds_bytes_behind_interim_head(&stream.back)
}

/// How long a silent stream of a client lives when the listener does not say
/// (`h2_stream_idle_timeout_seconds`): its backend has all of `back`, its
/// `back_timeout`, after the slowest dials that its request may make.
///
/// Those are worth `front`, the `front_timeout`, at most. A client that sends
/// nothing at all is answered by then, and 255 attempts would have one that
/// sends PINGs hold a stream for more than 13 minutes.
///
/// `ConnectionH2::set_idle_deadline` (`crates/proto/src/protocol/mux/h2.rs`) gives
/// no stream less than what the listener has for all of them.
#[inline]
fn default_idle_deadline(
    back: Duration,
    connect: Duration,
    attempts: u32,
    front: Duration,
) -> Duration {
    /// For the timer of the backend to answer first.
    const MARGIN: Duration = Duration::from_secs(1);

    let dials = connect
        // The timer wheel is late by a tick at most, at each dial.
        .saturating_add(crate::timer::DEFAULT_TICK)
        .saturating_mul(attempts)
        .min(front);
    let deadline = back.saturating_add(dials).saturating_add(MARGIN);
    debug_assert!(deadline >= back, "the backend has all of its time");
    debug_assert!(
        deadline <= back.saturating_add(front).saturating_add(MARGIN),
        "never over the dials that `front` allows"
    );
    deadline
}

/// Whether a `Mux::ready_inner` call that reached `MAX_LOOP_ITERATIONS`
/// moved enough stream bytes to be a transfer whose peers keep up, which
/// yields to the event loop, rather than a spin, which the loop budget
/// exists to catch (sozu-proxy/sozu#1906). A real transfer moves up to a
/// buffer per iteration; at least one byte per budgeted iteration on average
/// is required, so a spin that trickles a few bytes still reaches
/// `Mux::wait_for_client_at_loop_limit` instead of yielding forever.
/// `Context::stream_bytes_moved` wraps, hence the wrapping difference.
fn progressed_through_loop_budget(bytes_at_entry: usize, bytes_now: usize) -> bool {
    let moved = bytes_now.wrapping_sub(bytes_at_entry);
    let progressed = moved >= MAX_LOOP_ITERATIONS as usize;
    debug_assert!(
        !progressed || moved > 0,
        "a call judged as progressing must have moved bytes"
    );
    debug_assert!(
        progressed || moved < MAX_LOOP_ITERATIONS as usize,
        "a call that moved a byte per iteration must be judged as progressing"
    );
    progressed
}
// ─────────────────────────────────────────────────────────────────────────────

/// Debug tripwire for the one-active-stream invariant that
/// `ConnectionH1::end_stream`'s early-return guard rests on.
///
/// `Mux::timeout` retires streams through `Connection::end_stream`, and its
/// proof that no linked stream survives (LIFECYCLE invariant 22) depends on
/// that call actually unlinking. `ConnectionH2::end_stream` always does.
/// `ConnectionH1::end_stream` does NOT: it guards `self.stream != Some(stream)`
/// and returns early, skipping the `Context::unlink_stream`. The guard is safe
/// only because an H1 connection carries at most one linked stream and it
/// equals `self.stream` — `self.stream = Some(..)` occurs only in
/// `ConnectionH1::start_stream`, paired with `Context::link_stream`, and
/// `self.stream = None` only inside `end_stream` itself, after the unlink.
///
/// This is the tripwire for that invariant: a drift between
/// `context.backend_streams` (or a stream's `StreamState::Linked`) and
/// `ConnectionH1::stream` fires here, in every debug / test / e2e build,
/// instead of silently leaving a stream in the reverse index with no backend
/// timer.
///
/// To SEE THIS FIRE: in
/// `a_backend_timeout_leaves_no_linked_stream_behind_on_the_close_path`, set
/// `h1.stream = Some(1)` instead of `Some(0)` while still linking stream 0 to
/// the backend.
///
/// Deliberately at the CALL SITE rather than inside `ConnectionH1::end_stream`,
/// and the reason is scope, not risk. That function has around a dozen callers
/// reaching it through `Connection::end_stream` and the two `Endpoint`
/// adaptors, and the H2-driven ones are precisely the ones this proof never
/// traced: `H2Shell::close` and `ConnectionH2::end_stream` iterate their
/// OWN wire map (`for global_stream_id in self.streams.values()`, `h2.rs`) and
/// hand each `StreamState::Linked` gid to the peer, which on an H2-frontend /
/// H1-backend session is a `ConnectionH1`. Add the reset and HUP paths and the
/// set is wider than the claim.
///
/// Asserting inside the function would therefore assert something broader than
/// what was traced. Note what does NOT justify the placement: running the full
/// e2e suite with a `debug_assert_eq!` in that mismatch arm passes with zero
/// hits, and green e2e shows absence of COVERAGE, not absence of the path. The
/// claim is about the two `Mux::timeout` loops, so the assertion is too.
#[cfg(debug_assertions)]
fn debug_assert_h1_owns_stream<Front: transport::Transport>(
    connection: &Connection<Front>,
    stream_id: GlobalStreamId,
) {
    if let Connection::H1(h1) = connection {
        debug_assert_eq!(
            h1.core.stream,
            Some(stream_id),
            "ConnectionH1::end_stream would skip its unlink: the connection's \
             active stream is {:?}, not the {stream_id} Mux::timeout is ending \
             — the backend index and ConnectionH1::stream have drifted",
            h1.core.stream,
        );
    }
}

/// Generic Http representation using the Kawa crate using the Checkout of Sozu as buffer
type GenericHttpStream = kawa::Kawa<Checkout>;
type StreamId = u32;
type GlobalStreamId = usize;
pub type MuxClear<S> =
    Mux<<S as transport::HttpStream>::Named, HttpListener, <S as transport::HttpStream>::Named>;
pub type MuxTls<S> =
    Mux<<S as transport::HttpsStream>::Secured, HttpsListener, <S as transport::HttpStream>::Named>;

/// An opaque, session-scoped name for one entry of the worker's backend
/// registry.
///
/// It is an index into `Mux::backend_registry` and nothing else: the core
/// can carry it, compare it and hand it back, and cannot turn it into a
/// `Backend`. Only the embedder resolves it, which is what keeps
/// `Rc<RefCell<Backend>>` out of the core (#1340, Question 12).
///
/// Session-scoped rather than derived from `(cluster_id, backend_id)` on
/// purpose. A reload that replaces a registry entry mid-session builds a NEW
/// `Rc`, which takes a NEW slot, so connections opened before it keep charging
/// the handle they were dialled against — exactly what holding the `Rc`
/// inside `Position::Client` used to do. Keying on the backend's name instead
/// would split a balanced start/end pair across two `Backend` values: the
/// superseded one would keep a charge forever and the fresh one would
/// saturate at zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BackendSlot(usize);

/// A backend as the core sees it: the opaque slot, plus the two identity
/// fields the datapath renders.
///
/// `backend_id` and `address` are copied once, when the session first interns
/// the backend in its `BackendRegistry`, and every later dial of it clones
/// them from there. Both are immutable for the life of a registry entry, so
/// carrying them is not a cached view of mutable state — no load state
/// crosses this boundary.
/// The mutable half (`active_connections`, `active_requests`, `failures`,
/// `connection_time`, `health`, `status`) stays behind the slot, and the core
/// reaches it only by emitting a [`BackendDelta`].
///
/// `backend_id` is an `Rc<str>` so that no step past interning copies it:
/// rebuilding `Position::Client` on `Connecting` -> `Connected` once per dial,
/// minting the id for a redial (the registry keeps the `Rc<str>` it built at
/// interning, #1564), and stamping a request with the backend it runs on,
/// dialled or reused, into `HttpContext::backend_id` and
/// `SessionMetrics::backend_id` (#1579) are each a reference-count increment.
/// A `String` would make every one of them a heap copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendId {
    /// Private to this module: [`Mux::backend`] is the only way out.
    slot: BackendSlot,
    /// `Backend::backend_id`, for log lines and per-backend metric labels.
    pub backend_id: Rc<str>,
    /// `Backend::address`, for log lines and `push_event` payloads.
    pub address: SocketAddr,
    /// Metrics lifetime captured by the request that opened this connection.
    /// It stays with the connection through draining so its close cannot
    /// mutate a replacement cluster with the same labels.
    metric_incarnation: crate::metrics::ClusterMetricsCapture,
    /// The cluster's `observe` when this connection was dialled, read from
    /// the backend by the selection: which [`Observation`]s the core records
    /// for it. `Connect`, the default, records none, so a cluster without
    /// passive layer-4/7 detection pays nothing per response. A change of
    /// `observe` reaches the connections dialled after it.
    observe: ObserveMode,
    /// `Backend::dial_generation` when this connection was dialled. Once the backend is
    /// dialled another way, no other session may have the connection
    /// ([`idle_backends::IdleConnection`]).
    dial_generation: u64,
    /// What ties this connection to the session that holds it.
    tie: Tie,
}

/// What keeps a connection to a backend out of the pool of the worker. The strongest one
/// stays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Tie {
    /// Nothing: once it is at rest, whoever asks next may have it.
    #[default]
    None,
    /// The backend received a request that ended without an answer, and said nothing since:
    /// it may be gone without a word ([`Position::keep_unanswered`]). The session still uses
    /// the connection when its next request goes to this backend, which is selected first as
    /// for any request. The next byte of the backend unties it
    /// ([`Position::hear_backend`]).
    Unheard,
    /// The backend knows the client of this session there
    /// ([`Position::keep_for_client`]). The requests of that client go there before any
    /// selection, and those of no other one ever do.
    Client,
}

impl BackendId {
    /// An id for the backend at `address`, named `backend_id`, in `slot` of
    /// whichever registry mints it (#1684).
    ///
    /// The worker's mux never calls this: its ids come from the session's
    /// `BackendRegistry`, which interns the backend it names and is the only
    /// thing that can resolve a slot back to it. This is for an embedder that
    /// owns its own selector — a simulator implementing
    /// [`router::BackendSelector`] — and numbers its backends itself. A slot
    /// means something only to the registry that issued it.
    pub fn new(slot: usize, backend_id: Rc<str>, address: SocketAddr) -> Self {
        BackendId {
            slot: BackendSlot(slot),
            backend_id,
            address,
            metric_incarnation: Default::default(),
            observe: ObserveMode::Connect,
            dial_generation: 0,
            tie: Tie::None,
        }
    }

    pub(crate) fn metric_incarnation(&self) -> crate::metrics::ClusterMetricsCapture {
        self.metric_incarnation
    }

    /// Queue `observation`, seen at `now`, onto `deltas` (the session's
    /// [`Context::backend_deltas`]) when this connection records it. Takes the
    /// ledger rather than the context so a caller holding a stream of the
    /// same context borrowed can still record.
    pub(super) fn observe_into(
        &self,
        deltas: &mut Vec<BackendDelta>,
        observation: Observation,
        now: Instant,
    ) {
        if self.observes(observation) {
            deltas.push(BackendDelta {
                slot: self.slot,
                change: BackendChange::Observed(observation, now),
            });
        }
    }

    /// Whether the core records `observation` for this connection: a status
    /// under `observe = layer7`, a complete response under `layer4`, a broken
    /// exchange under either.
    pub(crate) fn observes(&self, observation: Observation) -> bool {
        match observation {
            Observation::ResponseStatus(_) => self.observe == ObserveMode::Layer7,
            Observation::ResponseComplete => self.observe == ObserveMode::Layer4,
            Observation::ExchangeBroken => self.observe != ObserveMode::Connect,
        }
    }

    fn set_metric_incarnation(&mut self, incarnation: crate::metrics::ClusterMetricsCapture) {
        self.metric_incarnation = incarnation;
    }

    /// Name the same backend as the registry of another session does: `minted` is what
    /// that registry answers for it. The slot is the one to charge from now on, and
    /// `observe` that of the selection which chose the connection.
    ///
    /// The metrics lifetime stays the one that the connection was opened in: its close
    /// takes back what its open added to the gauges, and both have to name the same one.
    fn rebind(&mut self, minted: &BackendId) {
        debug_assert_eq!(
            (&self.backend_id, self.address),
            (&minted.backend_id, minted.address),
            "a connection never changes backend"
        );
        debug_assert_eq!(
            self.dial_generation, minted.dial_generation,
            "a session takes a connection that leads where a new one would"
        );
        debug_assert_eq!(
            self.tie,
            Tie::None,
            "a connection tied to its session never leaves it"
        );
        let opened_in = self.metric_incarnation;
        self.slot = minted.slot;
        self.observe = minted.observe;
        debug_assert_eq!(
            self.metric_incarnation, opened_in,
            "the close of the connection is counted where its open was"
        );
    }

    /// The slot this id names. Module-private on purpose — see [`Mux::backend`]
    /// for the crate-visible resolution path.
    fn slot(&self) -> BackendSlot {
        self.slot
    }
}

/// What a backend connection takes from the session that it serves next
/// ([`Connection::rebind`]).
///
/// The rest of the connection belongs to its backend and stays: the bytes counted, the
/// HTTP/2 settings announced to it, its HPACK tables, its stream ids, its windows.
#[derive(Clone, Debug)]
pub struct SessionLink {
    /// The session that the log lines name, those of the socket included.
    pub session_ulid: Ulid,
    /// The backend of the connection, as the registry of the new session names it.
    pub backend: BackendId,
    /// How long the backend may stay silent: the `back_timeout` of the listener.
    pub timeout_duration: Duration,
    /// The clock of the pass that hands the connection over. The deadline of
    /// `timeout_duration` counts from it, as after a connect.
    pub now: Instant,
    /// HTTP/2: how long a stream may stay silent.
    pub stream_idle_timeout: Duration,
    /// HTTP/2: how long a silent stream may stay until what its peer sent is read.
    pub stream_read_grace: Duration,
    /// HTTP/2: the limits of the listener on what a peer may send. What was counted on
    /// the connection so far still counts.
    pub flood_config: H2FloodConfig,
    /// HTTP/2: how long a soft stop waits for the streams of the connection.
    pub graceful_shutdown_deadline: Option<Duration>,
}

impl SessionLink {
    /// What the session of `router` and `context` gives to a connection to `backend`, as
    /// its registry names it.
    fn new<Back, L>(router: &Router<Back>, context: &Context<L>, backend: BackendId) -> Self
    where
        Back: transport::Transport + Debug,
        L: ListenerHandler + L7ListenerHandler,
    {
        let listener = context.listener.borrow();
        SessionLink {
            session_ulid: context.session_ulid,
            backend,
            timeout_duration: router.configured_backend_timeout,
            now: context.now,
            stream_idle_timeout: listener.get_h2_stream_idle_timeout(),
            stream_read_grace: listener.get_h2_stream_read_grace(),
            flood_config: listener.get_h2_flood_config(),
            graceful_shutdown_deadline: listener.get_h2_graceful_shutdown_deadline(),
        }
    }
}

/// One accounting change the core decided and the embedder performs.
///
/// LIFECYCLE §9 invariant 14 is a balance, and this is the ledger it balances:
/// every [`BackendChange::StreamsStarted`] unit the mux emits is covered by
/// exactly one [`BackendChange::StreamsEnded`] unit against the same slot.
/// Because every write to `Backend::active_requests` and
/// `Backend::active_connections` on the mux path now goes through
/// `Mux::apply_backend_deltas`, reconciling the emitted stream to zero is a
/// direct test of the invariant rather than a proxy for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackendDelta {
    /// The registry entry to charge.
    pub slot: BackendSlot,
    /// What to charge it.
    pub change: BackendChange,
}

/// The accounting operations [`BackendDelta`] can carry.
///
/// The two counters invariant 14 is about, plus the release of a
/// reservation whose dial never started, plus what passive failure detection
/// observed on an established connection ([`BackendChange::Observed`]). The
/// other health and latency writes the mux makes (`failures` and
/// `retry_policy` on an asynchronous connect failure or success,
/// `connection_time`) are NOT here: they stay immediate at their existing
/// embedder-side call sites rather than being deferred to a drain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendChange {
    /// `Backend::active_requests += n` — `n` streams started on this backend.
    StreamsStarted(usize),
    /// `Backend::active_requests -= n`, saturating — `n` streams left it.
    StreamsEnded(usize),
    /// `Backend::dec_connections()` — the connection to this backend closed,
    /// or a dial that connected was abandoned before its connection was
    /// registered (`Mux::dial_backend`, #1713): either way the reservation
    /// selection took is released, and no failure is recorded.
    ConnectionClosed,
    /// The `connect(2)` of a dial failed at this instant (#1684): release the
    /// reservation selection took (`Backend::dec_connections()`), and record
    /// the failure (`failures += 1`, `retry_policy.fail`), as
    /// `Backend::release_failed_dial` does. The drain before the next
    /// selection applies it, so that selection sees the backend exactly as a
    /// failed `Backend::try_connect` left it.
    DialFailed(Instant),
    /// Passive failure detection (sozu-proxy/sozu#1985): what the core saw at
    /// this instant on an established connection to this backend, for
    /// `Backend::record_observed_error` / `Backend::record_observed_success`
    /// (`crates/proto/src/backends.rs`). Deferred like the other changes so the
    /// observations of one pass reach the backend in the order they
    /// happened, before the next selection reads its retry policy.
    Observed(Observation, Instant),
}

/// What the mux observed on an established backend connection, for the
/// backend's passive failure detection. The core records one only when the
/// connection's `BackendId::observes` accepts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observation {
    /// The backend's final response headers parsed with this status (never
    /// a 1xx): a 5xx is a layer-7 failure, anything else a layer-7 success.
    /// A response Sōzu answers itself is never observed.
    ResponseStatus(u16),
    /// The last byte of the backend's response was read: a layer-4 success.
    ResponseComplete,
    /// The backend connection died — reset, socket error or close — while a
    /// stream on it still owed its response: a layer-4 failure.
    ExchangeBroken,
}

/// The embedder's table of registry handles, indexed by [`BackendSlot`].
///
/// A newtype rather than a bare `Vec` so the two operations that may cross
/// Question 12's perimeter — minting a slot for a freshly dialled backend,
/// and performing a [`BackendDelta`] against one — are the only ones there
/// are. Nothing hands a `&Rc<RefCell<Backend>>` out of here except
/// [`Mux::backend`], whose one caller is the WebSocket upgrade.
#[derive(Debug, Default)]
pub(crate) struct BackendRegistry {
    entries: Vec<RegistryEntry>,
    /// How many of `entries` keep their backend ([`RegistryEntry::kept`]).
    kept: usize,
    /// The backend of the last connection that this session gave to the pool of the
    /// worker. A client at rest holds no connection, and a `CloseSessions` order finds
    /// it by this one (`Mux::targets`), also once the backend is gone.
    last_rested: Option<BackendSlot>,
    /// Whether this session keeps its connections until it closes, instead of giving them
    /// to the pool. It was ordered to end (`Mux::shutting_down`): whoever drains a
    /// backend, or stops the worker, wants to see them gone. Or its proxy has no pool,
    /// which only a test without a worker makes.
    keeps_connections: bool,
}

/// One slot of the [`BackendRegistry`]: the handle, plus the [`BackendId`]
/// identity fields read from it once, when it was interned.
///
/// The session keeps the backend as long as it has a connection to it, and no longer
/// ([`BackendRegistry::release_unused`]). Each request chooses a backend, so a client that
/// stays has been to all of them, and a backend that is removed ends with its last
/// connection: its `Drop` says `RemovedBackendHasNoConnections`. The slot of a backend
/// that is gone names the next one ([`BackendRegistry::intern`]).
///
/// The cached `backend_id` is what keeps `BackendRegistry::id_for`
/// allocation-free on every dial after a backend's first (#1564). It cannot go
/// stale: `Backend::backend_id` and `Backend::address` are never written after
/// construction, and a reload that replaces the backend builds a new `Rc`,
/// which takes a new slot with its own entry.
#[derive(Debug)]
struct RegistryEntry {
    /// The backend, if anybody keeps it.
    handle: Weak<RefCell<Backend>>,
    /// The same one, when this session keeps it.
    kept: Option<Rc<RefCell<Backend>>>,
    backend_id: Rc<str>,
    address: SocketAddr,
    /// The cluster the backend belongs to, which labels what the drain
    /// publishes for it ([`BackendChange::DialFailed`],
    /// [`BackendChange::Observed`]). Bound by [`BackendRegistry::bind_cluster`]
    /// once the backend is selected, before a request goes on any connection to it; a
    /// backend belongs to one cluster for the life of its `Rc`, so it never changes once
    /// set.
    cluster_id: Option<ClusterId>,
}

impl BackendRegistry {
    /// Name `backend` with a slot, reusing the one it already has, and keep it until
    /// [`Self::release_unused`] finds no connection to it.
    ///
    /// Identity is `Rc::ptr_eq`, not the backend's id or address: two dials
    /// separated by a reload that replaced the registry entry are two
    /// different `Backend` values, and each must keep its own accounting.
    /// The scan is linear over the backends ONE session has dialled, which
    /// is the cluster's backend count at worst — the same order as the
    /// `Router::backends` walk the caller has just done.
    ///
    /// A new slot copies the backend's id into an `Rc<str>` here, once per
    /// session and backend; that copy and the table's own growth are the only
    /// allocations this path makes.
    fn intern(&mut self, backend: &Rc<RefCell<Backend>>) -> BackendSlot {
        let slot = self.slot_of(backend).unwrap_or_else(|| self.name(backend));
        let entry = &mut self.entries[slot.0];
        if entry.kept.is_none() {
            entry.kept = Some(Rc::clone(backend));
            self.kept += 1;
        }
        debug_assert!(
            entry
                .kept
                .as_ref()
                .is_some_and(|it| Rc::ptr_eq(it, backend)),
            "a slot names one backend as long as it is there"
        );
        slot
    }

    /// Give `backend`, which has no slot, that of a backend that is gone, or a new one.
    ///
    /// Nothing names the former one any more: the session has no connection to it, and a
    /// charge is applied before the next selection. But `last_rested` keeps its own.
    fn name(&mut self, backend: &Rc<RefCell<Backend>>) -> BackendSlot {
        let (backend_id, address) = {
            let borrow = backend.borrow();
            (Rc::from(borrow.backend_id.as_str()), borrow.address)
        };
        let entry = RegistryEntry {
            handle: Rc::downgrade(backend),
            kept: None,
            backend_id,
            address,
            cluster_id: None,
        };
        let is_free = |(slot, known): (usize, &RegistryEntry)| {
            known.handle.strong_count() == 0 && self.last_rested != Some(BackendSlot(slot))
        };
        if let Some(slot) = self.entries.iter().enumerate().position(is_free) {
            debug_assert!(self.entries[slot].kept.is_none(), "a kept backend is there");
            self.entries[slot] = entry;
            return BackendSlot(slot);
        }
        // A session almost always dials one backend: its first entry
        // sizes the table for exactly one instead of four (#1610),
        // and a second distinct backend grows it as usual.
        if self.entries.capacity() == 0 {
            self.entries.reserve_exact(1);
        }
        self.entries.push(entry);
        BackendSlot(self.entries.len() - 1)
    }

    /// The slot of `backend`, `None` when this session never chose it.
    fn slot_of(&self, backend: &Rc<RefCell<Backend>>) -> Option<BackendSlot> {
        let mut entries = self.entries.iter();
        entries
            .position(|known| std::ptr::eq(known.handle.as_ptr(), Rc::as_ptr(backend)))
            .map(BackendSlot)
    }

    /// Keep the backends that one of `connections` leads to, and no other. Every charge was
    /// applied ([`Self::apply_all`]), and no selection is under way.
    fn release_unused<Back: transport::Transport + Debug>(
        &mut self,
        connections: &router::BackendConnections<Back>,
    ) {
        if self.kept == 0 {
            return;
        }
        for (slot, entry) in self.entries.iter_mut().enumerate() {
            let leads_there = |connection: &Connection<Back>| {
                matches!(connection.position(), Position::Client(_, backend, _)
                    if backend.slot() == BackendSlot(slot))
            };
            if entry.kept.is_some() && !connections.iter().any(|(_, it)| leads_there(it)) {
                entry.kept = None;
                self.kept -= 1;
            }
        }
        debug_assert_eq!(
            self.kept,
            self.entries.iter().filter(|it| it.kept.is_some()).count(),
            "the count is that of the table"
        );
        debug_assert!(
            self.kept <= connections.len(),
            "a session keeps a backend for a connection to it"
        );
    }

    /// Build the core's view of a backend it is about to be handed.
    ///
    /// Runs once per backend dial. Past a backend's first dial in this
    /// session it clones the id cached in its slot and allocates nothing.
    fn id_for(&mut self, backend: &Rc<RefCell<Backend>>) -> BackendId {
        let slot = self.intern(backend);
        let entry = &self.entries[slot.0];
        BackendId {
            slot,
            backend_id: entry.backend_id.clone(),
            address: entry.address,
            metric_incarnation: Default::default(),
            observe: ObserveMode::Connect,
            dial_generation: backend.borrow().dial_generation,
            tie: Tie::None,
        }
    }

    /// Record that `backend` belongs to `cluster_id`, for the labels of what
    /// the drain publishes about it. A reference-count increment, once per
    /// selection; the first one sets it and the others find it set.
    fn bind_cluster(&mut self, backend: &BackendId, cluster_id: &ClusterId) {
        if let Some(entry) = self.entries.get_mut(backend.slot().0)
            && entry.cluster_id.is_none()
        {
            entry.cluster_id = Some(cluster_id.clone());
        }
        debug_assert!(
            self.entries
                .get(backend.slot().0)
                .is_none_or(|entry| entry.cluster_id.as_deref() == Some(&**cluster_id)),
            "a backend belongs to one cluster for the life of its registry entry"
        );
    }

    fn get(&self, slot: BackendSlot) -> Option<&Rc<RefCell<Backend>>> {
        self.entries.get(slot.0)?.kept.as_ref()
    }

    /// Resolve one of the core's opaque [`BackendId`]s to the registry handle
    /// it names.
    ///
    /// The single crate-visible way back from an id to an
    /// `Rc<RefCell<Backend>>`, so the perimeter Question 12 draws has one
    /// door rather than a `pub` slot every caller can walk through. Its only
    /// caller is `Pipe::from_mux` (`crates/proto/src/protocol/pipe.rs`), which gives
    /// the live handle to the WebSocket `Pipe` that takes the backend over.
    ///
    /// It sits here rather than on [`Mux`] because that caller has already
    /// moved `Mux::frontend` out by the time it needs it; a field access
    /// borrows disjointly where a `&self` method on `Mux` could not.
    ///
    /// `None` cannot happen for the id of a connection that this session has, which
    /// keeps its backend ([`Self::release_unused`]), so a caller treats it as the desync
    /// it would be.
    pub(crate) fn handle(&self, backend: &BackendId) -> Option<&Rc<RefCell<Backend>>> {
        self.get(backend.slot())
    }

    /// Whether the backend `backend` names has left the configuration, or is dialled
    /// another way since ([`Backend::dial_generation`]).
    ///
    /// `BackendList::remove_backend` and `BackendMap::remove_cluster`
    /// (`crates/proto/src/backends.rs`) mark a backend `Closing` as they drop it, and
    /// the registry still holds that very `Rc`, as `backend` is the one of a connection. A
    /// backend added again later, even at the same address, is a new `Rc` in another slot,
    /// so a connection dialled to the old one stays retired. Reads one `RefCell`
    /// borrow and allocates nothing.
    pub(crate) fn is_retired(&self, backend: &BackendId) -> bool {
        let Some(entry) = self.entries.get(backend.slot().0) else {
            return false;
        };
        debug_assert!(
            entry.kept.is_some(),
            "{backend:?} has a connection, so it is kept"
        );
        entry.kept.as_ref().is_none_or(|handle| {
            let handle = handle.borrow();
            handle.status != crate::backends::BackendStatus::Normal
                || handle.dial_generation != backend.dial_generation
        })
    }

    /// Whether `target` selects the connection that this session gave back last.
    fn last_rested_matches(&self, target: &crate::SessionTarget) -> bool {
        let last = self.last_rested.and_then(|slot| self.entries.get(slot.0));
        last.is_some_and(|entry| {
            entry.cluster_id.as_ref().is_some_and(|cluster_id| {
                target.matches(cluster_id, Some(&entry.backend_id), Some(entry.address))
            })
        })
    }

    /// Perform every accounting change in `deltas`, in the order they were
    /// pushed, and leave the ledger empty.
    ///
    /// The one drain both `Mux::apply_backend_deltas` and the pre-plan settle
    /// in `Mux::ready_inner` go through.
    ///
    /// Drained in place rather than taken, so the ledger keeps its capacity
    /// for the next change: the charge `Connection::start_stream` records on
    /// every request would otherwise reallocate it each time (#1583). The
    /// capacity is bounded by the most deltas a single pass has pushed.
    ///
    /// `backends` is the worker's backend map, borrowed only to draw the
    /// backoff jitter of a [`BackendChange::DialFailed`] from its generator;
    /// every other change leaves it untouched.
    pub(crate) fn apply_all(&self, deltas: &mut Vec<BackendDelta>, backends: &RefCell<BackendMap>) {
        for delta in deltas.drain(..) {
            self.apply(delta, backends);
        }
    }

    /// Perform one accounting change the core decided.
    ///
    /// The before/after pair-assertions that used to sit at each emitting
    /// site live here now: this is where both halves are observable, and one
    /// copy covers every emitter instead of each carrying its own.
    fn apply(&self, delta: BackendDelta, backends: &RefCell<BackendMap>) {
        let entry = self.entries.get(delta.slot.0);
        let Some((entry, handle)) = entry.and_then(|entry| Some((entry, entry.kept.as_ref()?)))
        else {
            // Unreachable: a session keeps the backend until each charge is applied
            // (`BackendRegistry::release_unused`). Report
            // rather than panic: losing one charge is a drifting gauge, and
            // dropping a session over it would be worse.
            error!(
                "{} backend accounting delta {:?} names a backend this session does not keep",
                log_module_context!(),
                delta
            );
            return;
        };
        let mut backend = handle.borrow_mut();
        match delta.change {
            BackendChange::StreamsStarted(count) => {
                let before = backend.active_requests;
                backend.active_requests += count;
                debug_assert_eq!(
                    backend.active_requests,
                    before + count,
                    "a StreamsStarted delta must raise active_requests by exactly its count"
                );
            }
            BackendChange::StreamsEnded(count) => {
                // `saturating_sub` is the network-safe floor a desynced peer
                // needs, so the post-relation is all that can be asserted —
                // not that `before >= count`.
                let before = backend.active_requests;
                backend.active_requests = backend.active_requests.saturating_sub(count);
                debug_assert_eq!(
                    backend.active_requests,
                    before.saturating_sub(count),
                    "a StreamsEnded delta must lower active_requests by its count (saturating)"
                );
                debug_assert!(
                    backend.active_requests <= before,
                    "active_requests must not grow on a StreamsEnded delta"
                );
            }
            BackendChange::ConnectionClosed => {
                // `dec_connections` floors at 0 (a double close from a
                // desynced peer must not panic), so the post-relation is
                // "decreased by one, unless already at zero".
                let before = backend.active_connections;
                backend.dec_connections();
                debug_assert_eq!(
                    backend.active_connections,
                    before.saturating_sub(1),
                    "a ConnectionClosed delta must release exactly one backend connection \
                     (saturating at 0)"
                );
            }
            BackendChange::DialFailed(at) => {
                // A change that draws randomness, so one that borrows the
                // map. `release_failed_dial` carries the before/after
                // assertions for both halves.
                let outcome = backend.release_failed_dial(at, backends.borrow_mut().rng());
                Self::report_passive_outcome(entry, &backend, outcome);
            }
            BackendChange::Observed(observation, at) => {
                let count_before = backend.retry_policy.current_tries();
                let outcome = match observation {
                    Observation::ResponseStatus(status) if status >= 500 => backend
                        .record_observed_error(
                            PassiveError::Layer7,
                            at,
                            backends.borrow_mut().rng(),
                        ),
                    Observation::ResponseStatus(_) => backend
                        .record_observed_success(ObserveMode::Layer7, at)
                        .into(),
                    Observation::ResponseComplete => backend
                        .record_observed_success(ObserveMode::Layer4, at)
                        .into(),
                    Observation::ExchangeBroken => backend.record_observed_error(
                        PassiveError::Layer4,
                        at,
                        backends.borrow_mut().rng(),
                    ),
                };
                // Pair: a counted failure never lowers the count, and a
                // success never counts a failure.
                debug_assert!(
                    outcome.counted.is_none()
                        || backend.retry_policy.current_tries() >= count_before,
                    "a counted observation never lowers the failure count"
                );
                debug_assert!(
                    outcome.counted.is_none()
                        || matches!(
                            observation,
                            Observation::ExchangeBroken | Observation::ResponseStatus(500..)
                        ),
                    "only a broken exchange or a 5xx counts a failure"
                );
                Self::report_passive_outcome(entry, &backend, outcome);
            }
        }
        trace!(
            "{} backend accounting {:?} applied: {:#?}",
            log_module_context!(),
            delta.change,
            backend
        );
    }

    /// Log and publish what passive detection made of a change the drain
    /// applied, labelled with the cluster [`Self::bind_cluster`] recorded.
    fn report_passive_outcome(entry: &RegistryEntry, backend: &Backend, outcome: PassiveOutcome) {
        if outcome == PassiveTransition::Unchanged.into() {
            return;
        }
        let cluster_id = entry.cluster_id.as_deref();
        // Unbound only before the first request that goes to the backend: `-` then.
        let cluster_label = cluster_id.unwrap_or("-");
        match outcome.transition.describe() {
            None => {}
            Some((true, what)) => error!(
                "{} cluster {}: backend server {} at {} {}",
                log_module_context!(),
                cluster_label,
                backend.backend_id,
                backend.address,
                what
            ),
            Some((false, what)) => info!(
                "{} cluster {}: backend server {} at {} {}",
                log_module_context!(),
                cluster_label,
                backend.backend_id,
                backend.address,
                what
            ),
        }
        publish_passive_outcome(outcome, cluster_id, backend, None);
    }
}

pub enum Position {
    Client(sozu_command::state::ClusterId, BackendId, BackendStatus),
    Server,
}

impl Debug for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Client(cluster_id, _, status) => f
                .debug_tuple("Client")
                .field(cluster_id)
                .field(status)
                .finish(),
            Self::Server => write!(f, "Server"),
        }
    }
}

impl Position {
    /// Keep this connection to a backend for the client that `exchange` is with, when what
    /// goes over it ties it to that client
    /// ([`HttpContext::makes_connection_private`]). `request` is about to be written to
    /// the backend, or was, and its answer came: either of them can tie it. Nothing unties
    /// it. Nothing to do on the connection of a client.
    fn keep_for_client<T: kawa::AsBuffer>(
        &mut self,
        exchange: &HttpContext,
        request: &kawa::Kawa<T>,
    ) {
        if let Position::Client(_, backend, _) = self {
            if exchange.makes_connection_private(request) {
                backend.tie = Tie::Client;
            }
            debug_assert!(
                backend.tie == Tie::Client || !exchange.authenticates_connection,
                "no other client may use the identity of this one"
            );
        }
    }

    /// Keep this connection to a backend out of the pool when `exchange`, whose request the
    /// backend received, ends and nothing of the response came, until the backend says
    /// something ([`Self::hear_backend`]). It may be gone without a word (a machine that lost
    /// its power, a path that drops packets), and only a new connection tells. Shared, this
    /// one would be handed to every next client, and each of them would wait until the same
    /// deadline. A response in error says nothing either, unless it came whole: Sōzu marks
    /// one so when it gives the request up, whatever came (`forcefully_terminate_answer`).
    /// Nothing to do on the connection of a client, nor over HTTP/1.1, where such a
    /// connection is closed.
    fn keep_unanswered(&mut self, exchange: &Stream) {
        if let Position::Client(_, backend, _) = self {
            let response = &exchange.back;
            let is_unanswered = !exchange.back_received_end_of_stream
                && (response.is_initial() || response.is_error());
            let before = backend.tie;
            if is_unanswered {
                backend.tie = before.max(Tie::Unheard);
            }
            debug_assert!(
                backend.tie != Tie::None || !is_unanswered,
                "no other client may wait for a backend that says nothing"
            );
            debug_assert!(backend.tie >= before, "a request that ends unties nothing");
        }
    }

    /// The backend of this connection said something: it is there, which is all that a
    /// request without an answer made doubtful ([`Self::keep_unanswered`]). Nothing to do
    /// on the connection of a client.
    fn hear_backend(&mut self) {
        if let Position::Client(_, backend, _) = self
            && backend.tie == Tie::Unheard
        {
            backend.tie = Tie::None;
        }
        debug_assert!(
            !matches!(self, Position::Client(_, backend, _) if backend.tie == Tie::Unheard),
            "a backend that speaks is there"
        );
    }

    fn is_server(&self) -> bool {
        match self {
            Position::Client(..) => false,
            Position::Server => true,
        }
    }
    fn is_client(&self) -> bool {
        !self.is_server()
    }

    /// The bytes-read event for this side.
    ///
    /// Returns exactly one event — never zero, never two — because both arms
    /// of the match below emit one, so the caller needs no container to carry
    /// it. A caller that is its own shell records it at once; a caller inside
    /// the H2 core queues it. `#[must_use]` is what makes that a compiler
    /// obligation rather than a convention: this leaf is reached from a core
    /// AND from shells, and an event silently dropped here is an upward
    /// drift that never underflows, so nothing would log and nothing would
    /// saturate.
    #[must_use]
    fn bytes_in_event(&self, size: usize) -> MetricEvent {
        match self {
            Position::Client(..) => MetricEvent::BackendBytesIn(size as i64),
            Position::Server => MetricEvent::FrontendBytesIn(size as i64),
        }
    }

    /// The bytes-written event for this side. Same one-event guarantee and
    /// same reason for `#[must_use]` as [`Self::bytes_in_event`].
    #[must_use]
    fn bytes_out_event(&self, size: usize) -> MetricEvent {
        match self {
            Position::Client(..) => MetricEvent::BackendBytesOut(size as i64),
            Position::Server => MetricEvent::FrontendBytesOut(size as i64),
        }
    }

    /// Attribute `size` bytes read to the appropriate `SessionMetrics` field.
    pub fn count_bytes_in(&self, metrics: &mut SessionMetrics, size: usize) {
        match self {
            Position::Client(..) => metrics.backend_bin += size,
            Position::Server => metrics.bin += size,
        }
    }

    /// Attribute `size` bytes written to the appropriate `SessionMetrics` field.
    pub fn count_bytes_out(&self, metrics: &mut SessionMetrics, size: usize) {
        match self {
            Position::Client(..) => metrics.backend_bout += size,
            Position::Server => metrics.bout += size,
        }
    }
}

#[derive(Debug)]
pub enum BackendStatus {
    Connecting(Instant),
    Connected,
    KeepAlive,
    Disconnecting,
}

#[derive(Debug, Clone, Copy)]
pub enum MuxResult {
    Continue,
    Upgrade,
    CloseSession,
}

pub trait Endpoint: Debug {
    fn readiness(&self, token: Token) -> &Readiness;
    fn readiness_mut(&mut self, token: Token) -> &mut Readiness;
    /// Smoothed round-trip time of the peer side of a stream, already
    /// sampled.
    ///
    /// Used by access-log emission to report TCP_INFO RTT for the side the
    /// caller does NOT own directly: a frontend connection (Position::Server)
    /// reports the backend's RTT through this method, and a backend connection
    /// (Position::Client) reports the frontend's the same way. `token` is
    /// ignored by `connection::EndpointServer` (which has a single
    /// frontend connection) and used as a key by
    /// `connection::EndpointClient` (which keys backends by token).
    /// Returns `None` when the token doesn't resolve, mirroring the existing
    /// fallback paths in `readiness`/`readiness_mut`, and also when the
    /// platform declines to answer. The value is the peer connection's one
    /// sample, taken by `memoized_rtt` the first time it is asked for.
    ///
    /// This returns the VALUE, not the socket it came from. The predecessor,
    /// `fn socket(&self, token) -> Option<&TcpStream>`, handed out a
    /// `mio::net::TcpStream` — a concrete OS type — so any connection could
    /// reach any other connection's socket for any purpose, and no in-memory
    /// transport could ever satisfy the trait. RTT is intrinsically a live
    /// socket property and stays on the embedder's side of the boundary; the
    /// cores receive an `Option<Duration>` that was captured for them.
    fn peer_rtt(&self, token: Token) -> Option<Duration>;
    /// Smoothed round-trip time of the connection this endpoint was handed
    /// TO — the local side, where [`Self::peer_rtt`] reports the other one.
    ///
    /// Asked by `ConnectionH2::snapshot_rtts` and by the access logs of
    /// `ConnectionH1::handle_write` for the `client_rtt` cell, at the moment
    /// a stream is logged and at no other time, so a pass that logs nothing
    /// costs no `getsockopt(TCP_INFO)`. Neither `EndpointClient` nor
    /// `EndpointServer` owns the local socket, so both answer `None`: the
    /// value comes from `shared::ShellEndpoint`, the wrapper `H1Shell` and
    /// `H2Shell` put around them, which samples their own socket once per
    /// connection through `memoized_rtt`. The cores still never reach a
    /// socket.
    fn local_rtt(&self) -> Option<Duration>;
    /// Whether the connection behind `token` speaks HTTP/2, which ends one
    /// request and not the others (RST_STREAM). An HTTP/1.1 client learns what
    /// became of its request from a response only. `token` is ignored as in
    /// [`Self::peer_rtt`].
    fn is_http2(&self, token: Token) -> bool;
    /// If end_stream is called on a client it means the stream has PROPERLY finished,
    /// the server has completed serving the response and informs the endpoint that this stream won't be used anymore.
    /// If end_stream is called on a server it means the stream was BROKEN, the client was most likely disconnected or encountered an error
    /// it is for the server to decide if the stream can be retried or an error should be sent. It should be GUARANTEED that all bytes from
    /// the backend were read. However it is almost certain that all bytes were not already sent to the client.
    fn end_stream<L: ListenerHandler + L7ListenerHandler>(
        &mut self,
        token: Token,
        stream: GlobalStreamId,
        context: &mut Context<L>,
    );
    /// If start_stream is called on a client it means the stream should be attached to this endpoint,
    /// the stream might be recovering from a disconnection, in any case at this point its response MUST be empty.
    /// If the start_stream is called on a H2 server it means the stream is a server push and its request MUST be empty.
    /// Returns false if the stream could not be started (e.g. max concurrent streams reached).
    fn start_stream<L: ListenerHandler + L7ListenerHandler>(
        &mut self,
        token: Token,
        stream: GlobalStreamId,
        context: &mut Context<L>,
    ) -> bool;
}

/// Every `getsockopt(TCP_INFO)` the mux issues for an access log goes through
/// here, and only through [`memoized_rtt`]: once per connection, frontend and
/// backend alike.
///
/// One function so the tests can count the reads: under `cfg(test)` each call
/// bumps a thread-local counter, read back by [`tcp_info_reads`]. The
/// production body is the bare [`rtt`](transport::Transport::rtt) call.
pub(super) fn sample_rtt<S: transport::Transport>(socket: &S) -> Option<Duration> {
    #[cfg(test)]
    TCP_INFO_READS.with(|reads| reads.set(reads.get() + 1));
    socket.rtt()
}

/// The smoothed RTT of `socket`, read at most once for the connection that
/// owns `memo` and reused by every later access log of that connection.
///
/// `memo` is `None` until the connection's first access log asks for its RTT
/// — the first request completed on a frontend, the first response logged
/// through a backend — and holds that one sample, `Some(None)` included when
/// the platform declined, for the rest of the connection's life. Nothing
/// resets it: a keep-alive frontend serving twenty requests, or a backend
/// connection taken back out of the keep-alive pool, costs one
/// `getsockopt(TCP_INFO)`, not one per request.
///
/// The first access log and not `accept`/`connect`: Linux already has a
/// handshake RTT at `accept` (on loopback, 27–34 µs straight out of
/// `accept`), so an earlier sample would be valid, but a lazy one is free on
/// a connection that never logs, and a backend dial is still in flight when
/// its `connect(2)` returns. The price is a frozen value: the kernel's SRTT
/// keeps moving over the connection's life and the access log reports the
/// sample taken at its first request. A `Cell` because `Endpoint::peer_rtt`
/// and `Endpoint::local_rtt` take `&self`.
pub(super) fn memoized_rtt<S: transport::Transport>(
    memo: &std::cell::Cell<Option<Option<Duration>>>,
    socket: &S,
) -> Option<Duration> {
    if let Some(sample) = memo.get() {
        return sample;
    }
    let sample = sample_rtt(socket);
    memo.set(Some(sample));
    debug_assert_eq!(memo.get(), Some(sample), "the first sample must be kept");
    sample
}

#[cfg(test)]
thread_local! {
    static TCP_INFO_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `getsockopt(TCP_INFO)` reads the calling thread has made through
/// [`sample_rtt`] so far.
#[cfg(test)]
pub(super) fn tcp_info_reads() -> usize {
    TCP_INFO_READS.with(std::cell::Cell::get)
}

/// `shutdown(SHUT_WR)` on a socket whose descriptor is about to be closed,
/// unless the peer has already closed its side.
///
/// Every write-side shutdown of the HTTP and HTTPS close paths goes through
/// here: the frontend in `HttpSession::close` (`crates/proto/src/http.rs`) and
/// `HttpsSession::close` (`crates/proto/src/https.rs`), the backends in `Mux::close`
/// and in the dead-backend sweep of `Mux::ready_inner`. A frontend's
/// lingering close (`H1Shell::start_linger`, `h1.rs`, and
/// `H2Shell::linger_instead_of_closing`, `h2.rs`) calls it earlier, before
/// it drains what the client still sends; the session close then repeats
/// it: a no-op once the FIN is queued, or `ENOTCONN` once the connection is
/// gone, which both callers already ignore. `peer_closed` comes
/// from [`Connection::peer_closed`], which `HttpsSession::close` widens with
/// `FrontRustls::peer_disconnected`.
///
/// Skipping it changes nothing on the wire. None of these descriptors is
/// shared (no `dup`, `try_clone` or fork; see `doc/lifetime_of_a_session.md`
/// §11), so the `close(2)` that follows is the last one, and Linux's
/// `tcp_close` then sends the FIN after the queued bytes itself when the
/// receive queue is empty, or a RST when it is not — whether or not a
/// `shutdown(SHUT_WR)` came first. Once the peer has closed, the shutdown is
/// therefore a syscall that only reports what the close would do, and on a
/// peer that has also reset it fails with `ENOTCONN`. HAProxy draws the same
/// line: `conn_sock_shutw` (`include/haproxy/connection.h`) skips the socket
/// shutdown once `CO_FL_SOCK_RD_SH` records the read0. The TLS
/// `close_notify` is not affected: it is written before this call, and RFC
/// 8446 §6.1 requires it before the write side closes whether or not the
/// peer sent its own.
///
/// Under `cfg(test)` each shutdown actually issued bumps a thread-local
/// counter, read back by `shutdown_writes`.
pub fn shutdown_write<S: transport::Transport>(
    socket: &S,
    peer_closed: bool,
) -> std::io::Result<()> {
    if peer_closed {
        return Ok(());
    }
    #[cfg(test)]
    SHUTDOWN_WRITES.with(|writes| writes.set(writes.get() + 1));
    socket.shutdown(Shutdown::Write)
}

#[cfg(test)]
thread_local! {
    static SHUTDOWN_WRITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `shutdown(SHUT_WR)` calls the calling thread has issued through
/// [`shutdown_write`] so far.
#[cfg(test)]
pub(crate) fn shutdown_writes() -> usize {
    SHUTDOWN_WRITES.with(std::cell::Cell::get)
}

/// Shared logic for half-close accounting: clear `bit` from `readiness.event` on
/// socket errors/would-block, and return `true` (yield) when no bytes were
/// transferred so the caller can park the half. Rationale for clearing only
/// `bit` (not both halves) on `Closed`: the opposite half may still need one
/// last pass to flush queued frames or the TLS close_notify.
fn update_readiness(
    size: usize,
    status: SocketResult,
    readiness: &mut Readiness,
    bit: Ready,
) -> bool {
    trace!(
        "{}   size={}, status={:?}",
        log_module_context!(),
        size,
        status
    );
    match status {
        SocketResult::Continue => {}
        SocketResult::Closed | SocketResult::Error | SocketResult::WouldBlock => {
            readiness.event.remove(bit);
        }
    }
    if size > 0 {
        false
    } else {
        readiness.event.remove(bit);
        true
    }
}

/// [`update_readiness`] for a read, with one exception: a short read after HUP.
///
/// The socket layer stops on a short read and answers `(n, WouldBlock)`
/// without reading on to EOF (`plain_socket_read`, `rustls_socket_read` in
/// `crates/proto/src/socket.rs`). A FIN that arrived with the data raised its edge
/// already, and HUP is that edge (`Ready::from(&Event)` in
/// `crates/command/src/ready.rs`); no later event will announce the EOF, so dropping
/// READABLE here would leave it unread. Keeping READABLE makes the next pass
/// read it as `(0, Closed)`, which the H1 close-delimited response path
/// needs. HAProxy reads `read0` on the same condition (`src/raw_sock.c`,
/// `FD_POLL_HUP` after `ret < try`), and tokio keeps closed readiness through
/// `clear_readiness` (`tokio/src/runtime/io/scheduled_io.rs`). The next read
/// returns bytes or answers with `size == 0`, which drops READABLE, so the
/// exception cannot spin.
fn update_readiness_after_read(
    size: usize,
    status: SocketResult,
    readiness: &mut Readiness,
) -> bool {
    if size > 0 && status == SocketResult::WouldBlock && readiness.event.is_hup() {
        return false;
    }
    update_readiness(size, status, readiness, Ready::READABLE)
}

fn update_readiness_after_write(
    size: usize,
    status: SocketResult,
    readiness: &mut Readiness,
) -> bool {
    update_readiness(size, status, readiness, Ready::WRITABLE)
}
pub struct Context<L: ListenerHandler + L7ListenerHandler> {
    pub streams: Vec<Stream>,
    /// Streams whose state is `StreamState::Link` and need backend connection.
    /// Replaces the O(n) scan of `streams` in the ready loop.
    pub pending_links: VecDeque<GlobalStreamId>,
    /// Reverse index: backend token -> global stream IDs currently in
    /// `StreamState::Linked(token)`. Eliminates O(n) scans of `streams`
    /// when handling backend connect/disconnect/timeout/close events.
    ///
    /// An entry may be empty: `remove_backend_stream` keeps an emptied `Vec`
    /// for the next link on the same live connection (#1583), so "has linked
    /// streams" is the entry's emptiness, not the key's presence.
    pub backend_streams: InlineTokenMap<LinkedStreams>,
    /// Where every buffer this session's streams and connections need comes
    /// from, and the only thing allowed to refuse one.
    ///
    /// Boxed rather than concrete so the core names the contract rather than
    /// the worker's [`Pool`]: a refusal is the same event whatever stands
    /// behind it, and the `REFUSED_STREAM` answer to one is the same answer.
    /// [`Context::new`] installs the [`PoolBufferSource`] the proxy runs on.
    pub buffers: Box<dyn BufferSource>,
    pub listener: Rc<RefCell<L>>,
    /// Connection/session ULID — mirrors `Mux.session_ulid`. Stored here so
    /// per-stream `HttpContext` construction in [`Self::create_stream`] can
    /// stamp the session slot of the log-context bracket without reaching
    /// back into the parent [`Mux`].
    pub session_ulid: Ulid,
    pub session_address: Option<SocketAddr>,
    pub public_address: SocketAddr,
    pub debug: DebugHistory,
    /// Shrink threshold ratio for recycled stream slots.
    /// Vec is shrunk when total_slots > active_streams * ratio.
    pub h2_stream_shrink_ratio: usize,
    /// TLS SNI value negotiated at handshake, propagated to every
    /// per-stream [`HttpContext`] so the routing layer can enforce
    /// the SNI ↔ `:authority` binding on every H2 stream (and the
    /// single H1 request). `None` for plaintext listeners or when
    /// the client omitted the SNI extension. Stored pre-lowercased
    /// and without a port for cheap exact-match comparison.
    pub tls_server_name: Option<String>,
    /// Snapshot of the SAN set of the certificate Sōzu actually served at
    /// the TLS handshake. Captured once in `https.rs::upgrade_handshake`
    /// from the resolver and frozen for the connection lifetime so H2
    /// stream coalescing (RFC 7540 §9.1.1 / RFC 9113 §9.1.1) accepts any
    /// `:authority` covered by the certificate, with RFC 6125 §6.4.3
    /// wildcard handling. `None` for plaintext listeners, and when no
    /// certificate covered the SNI: the router then compares `:authority`
    /// with `tls_server_name`. `Arc` so the snapshot is shared across
    /// every per-stream `HttpContext` without re-allocation.
    pub tls_cert_names: Option<Arc<Vec<String>>>,
    /// Whether this session's listener speaks HTTPS or plaintext HTTP.
    ///
    /// The one listener value that is genuinely per-connection rather than
    /// per-request: a listener's protocol is fixed by its type and no
    /// `update_config` patch can change it, so capturing it once in
    /// [`Self::new`] frees both readers — [`Self::create_stream`] and the H2
    /// write pass's `:scheme` decision — from borrowing the listener at all.
    /// Contrast the per-request knobs, which [`Self::create_stream`] re-reads
    /// on every stream precisely because a reload *can* change them
    /// (`LIFECYCLE.md` §2.5).
    pub protocol: Protocol,
    /// Negotiated TLS protocol version short-form (e.g. `"TLSv1.3"`).
    /// Captured once at handshake completion in `https.rs` and propagated
    /// to every per-stream [`HttpContext`] so the access log can record it
    /// without reaching back into the rustls session per request. `None`
    /// for plaintext listeners.
    pub tls_version: Option<&'static str>,
    /// Negotiated TLS cipher suite short-form (e.g.
    /// `"TLS_AES_128_GCM_SHA256"`). Captured once at handshake completion
    /// and propagated to every per-stream [`HttpContext`]. `None` for
    /// plaintext listeners.
    pub tls_cipher: Option<&'static str>,
    /// Negotiated ALPN protocol short-form (e.g. `"h2"`, `"http/1.1"`).
    /// Captured once at handshake completion and propagated to every
    /// per-stream [`HttpContext`]. `None` for plaintext listeners or when
    /// no ALPN was negotiated.
    pub tls_alpn: Option<&'static str>,
    /// Clock snapshot for the pass currently executing.
    ///
    /// [`Mux`] is the only clock sampler in the mux: it refreshes this field
    /// once per outer [`Mux::ready`] pass and at the top of [`Mux::timeout`]
    /// and [`Mux::shutting_down`]. Every time-based decision in the H2 core
    /// reads this snapshot — mirrored into
    /// `h2::ConnectionH2::now` at each public entry point — instead of
    /// reading the clock itself, so one pass sees one consistent
    /// "now". Every deadline armed or evaluated inside a pass is therefore
    /// accurate to within that pass — **in either direction**. The error is
    /// not one-sided: an arm site runs at an arbitrary depth into its pass
    /// (a DATA or HEADERS refresh, an outbound-byte refresh) and stamps the
    /// snapshot taken at the START of that pass, so the stored instant is
    /// older than the event it records; an eval site runs near the top of a
    /// pass (`cancel_timed_out_streams` is the first thing
    /// `h2::ConnectionH2::poll_read_target` does). The measured age is therefore
    /// inflated by the arm site's depth, and a deadline can fire up to one
    /// pass EARLY as well as one pass late. At base both ends read the real
    /// clock and the comparison was exact; this is the cost of the snapshot.
    ///
    /// The flood and back-pressure windows are the one asymmetric case, and
    /// they fail closed: `now` is constant for the whole pass, so a window
    /// cannot decay part-way through one. A burst arriving during a pass is
    /// weighed in full against the window that was open when the pass
    /// started, where before the change a long pass could decay the counters
    /// under the burst. The window BOUNDARY still carries the same
    /// one-pass error in either direction as every other deadline.
    ///
    /// Note that [`crate::SessionMetrics`] and [`crate::timer::TimeoutContainer`]
    /// deliberately read [`crate::clock`] rather than this snapshot: metrics
    /// want true elapsed time, and the timeout containers are the embedder's
    /// timer, held by the [`Mux`] adapter in [`Mux::timeouts`] and never touched
    /// by a core — which publishes a deadline stamped from this snapshot instead.
    pub now: Instant,
    /// Wall-clock sibling of [`Self::now`]: Unix milliseconds for the pass
    /// currently executing.
    ///
    /// [`Self::now`] is an [`Instant`] — an opaque monotonic point with no
    /// epoch and no defined conversion to civil time — so it cannot supply
    /// the 48-bit Unix-millisecond prefix a ULID carries in its high bits
    /// (see [`Self::next_request_id`]). This field is that value, and it is
    /// refreshed by [`Mux`] at exactly the three sites that refresh
    /// [`Self::now`], from the same pass. The two are siblings: a site that
    /// sets one and not the other lets a request id carry the timestamp of
    /// an older pass.
    ///
    /// It is a snapshot rather than a provider closure for the same reason
    /// [`Self::now`] is: the mux's discipline is one clock sample per pass,
    /// read by the core from a field, and a boxed provider would let the
    /// core reach the host at an arbitrary depth into a pass instead.
    pub now_wall_ms: u64,
    /// Entropy source for the 80-bit random suffix of a request ULID.
    ///
    /// `Ulid::generate()` is exactly
    /// `Ulid::from_timestamp_with_rng(unix_epoch_ms(), &mut rand::rng())` —
    /// two ambient reaches (the wall clock and a thread-local RNG) hidden
    /// inside a dependency, invisible to any grep over this module for
    /// `Instant::now` / `SystemTime::now` / `rand`. Holding the RNG here
    /// replaces the second with a field the embedder owns, exactly as
    /// [`Self::now_wall_ms`] replaces the first.
    ///
    /// Seeded once per session in [`Self::new`] from `clock::entropy`: in a
    /// worker, `rand::rng()`, the same OS-backed reseeding CSPRNG
    /// `Ulid::generate()` draws from, so the unpredictability of a request id is
    /// unchanged. A request id that repeats across sessions would be a
    /// regression, so nothing in the mux re-seeds it. A deterministic simulator
    /// holds the clock ([`clock::GivenClock`]), or assigns this field directly
    /// after construction.
    pub request_id_rng: StdRng,
    /// Backend accounting the core decided and the embedder has not performed
    /// yet (#1340, Question 12).
    ///
    /// The core's outbound channel for registry writes, in the same place
    /// `udp`'s `Output` queue sits: a site that used to reach a
    /// `Rc<RefCell<Backend>>` through `Position::Client` and mutate it pushes
    /// a [`BackendDelta`] here instead. `Mux::apply_backend_deltas` is the
    /// only drain, and the only writer of `Backend::active_requests` /
    /// `Backend::active_connections` on the mux path.
    ///
    /// Entries are applied in the order they were pushed, and the drain runs
    /// before anything reads backend load state — in practice, before each
    /// `Router::plan_connect`, whose load balancer is that sole reader. FIFO plus
    /// drain-before-read leaves the counters at every read point exactly
    /// where mutating in place left them, saturation included.
    pub backend_deltas: Vec<BackendDelta>,
    /// Response bytes this session's frontend has handed to its socket, over
    /// the whole session. Only ever grows (wrapping), unlike the per-stream
    /// `SessionMetrics::bout`, which `SessionMetrics::reset` zeroes when a
    /// stream ends and its slot is reused. `ConnectionH1::handle_write` and
    /// `H2Shell::write_streams` add every stream byte a server-position
    /// write accepted.
    pub(super) client_bytes_out: usize,
    /// [`Self::client_bytes_out`] when the inner loop of `Mux::ready_inner`
    /// last reached `MAX_LOOP_ITERATIONS` and waited for the client instead
    /// of closing. A second time with no byte written to the client since
    /// closes the session: waiting is only worth it while the client drains
    /// (`Mux::wait_for_client_at_loop_limit`).
    pub(super) loop_limit_bytes_out: Option<usize>,
    /// Stream bytes this session has handed to any socket, the client's or
    /// a backend's, over the whole session. Only ever grows (wrapping).
    /// `ConnectionH1::handle_write` and `H2Shell::write_streams` add every stream
    /// byte a write accepted, whatever the connection's position; H2 control
    /// frames are not stream bytes and do not count.
    pub(super) stream_bytes_out: usize,
    /// Bytes of the HTTP/2 DATA frames this session has read from any peer,
    /// the client or a backend, header and payload, over the whole session.
    /// Only ever grows (wrapping). [`Self::count_data_frame_read`] adds a frame
    /// when its header is read, whatever then becomes of its payload: that of
    /// a stream already answered is read and dropped, and moves nothing out.
    pub(super) data_bytes_in: usize,
    /// Set when the last `Mux::ready_inner` call yielded at
    /// `MAX_LOOP_ITERATIONS` with its readiness left as it was. The session
    /// reports it through `ProxySession::yielded`, which takes it, and
    /// `Worker::resume_yielded_sessions` runs `ready` again on the next turn
    /// of the event loop: no socket edge would come back for work the loop
    /// left unread.
    pub(super) loop_budget_yielded: bool,
    /// Set when the last `Mux::ready_inner` call stopped at a request that needs a
    /// new HTTP/2 connection to its backend, for want of a buffer in the pool. That
    /// request stays at the head of [`Self::pending_links`]. The session yields
    /// (`Mux::yielded`) and asks for the buffer (`ProxySession::buffers_to_serve`),
    /// so on its next turn `Worker::serve` closes silent sessions for it and runs
    /// `ready` again. That call takes this, and a request which still finds no
    /// buffer is answered 503.
    pub(super) dial_lacks_buffer: bool,
    /// Set when an HTTP/2 client opened a stream that found no buffers, while the worker
    /// has connections to close for it (`BufferSource::can_be_refilled`). Its frontend
    /// reads no further, and the session yields. The worker closes them and runs
    /// `ready` again, which reads the HEADERS of that stream anew.
    pub(super) stream_lacks_buffers: bool,
}

impl<L: ListenerHandler + L7ListenerHandler> Context<L> {
    pub fn new(
        session_ulid: Ulid,
        pool: Weak<RefCell<Pool>>,
        listener: Rc<RefCell<L>>,
        session_address: Option<SocketAddr>,
        public_address: SocketAddr,
    ) -> Self {
        let h2_stream_shrink_ratio = listener
            .borrow()
            .get_h2_connection_config()
            .stream_shrink_ratio as usize;
        let protocol = listener.borrow().protocol();
        Self {
            streams: Vec::new(),
            pending_links: VecDeque::new(),
            backend_streams: InlineTokenMap::new(),
            buffers: Box::new(PoolBufferSource::new(pool)),
            listener,
            session_ulid,
            session_address,
            public_address,
            debug: DebugHistory::new(),
            h2_stream_shrink_ratio,
            tls_server_name: None,
            tls_cert_names: None,
            protocol,
            tls_version: None,
            tls_cipher: None,
            tls_alpn: None,
            now: clock::now(),
            now_wall_ms: clock::unix_millis(),
            request_id_rng: clock::entropy(),
            backend_deltas: Vec::new(),
            client_bytes_out: 0,
            loop_limit_bytes_out: None,
            stream_bytes_out: 0,
            data_bytes_in: 0,
            loop_budget_yielded: false,
            dial_lacks_buffer: false,
            stream_lacks_buffers: false,
        }
    }

    /// Record one backend accounting change for the embedder to perform.
    ///
    /// The single push site, so every emitter reads the same way and a
    /// `grep` for `record_backend_delta` enumerates the ledger's inputs.
    pub(super) fn record_backend_delta(&mut self, backend: &BackendId, change: BackendChange) {
        self.backend_deltas.push(BackendDelta {
            slot: backend.slot(),
            change,
        });
    }

    /// Mint the request ULID for a stream this session is about to open, or
    /// for the next request of an H1 keep-alive connection.
    ///
    /// The mux's two production ULID sites call it: `ConnectionH2::create_stream`
    /// (`crates/proto/src/protocol/mux/h2.rs`) for each H2 stream, and the keep-alive
    /// branch of `ConnectionH1::handle_write` (`crates/proto/src/protocol/mux/h1.rs`), which
    /// hands it to `HttpContext::reset`. It replaces `Ulid::generate()` there.
    /// `generate()` composes two ambient reaches — the wall clock and a
    /// thread-local RNG — inside `rusty_ulid`; this composes the same ULID
    /// from [`Self::now_wall_ms`] and [`Self::request_id_rng`], the two
    /// sources the embedder owns. Same bytes, same layout, no host reach
    /// from inside the core.
    ///
    /// `Ulid::from_timestamp_with_rng` panics above `0xFFFF_FFFF_FFFF` ms
    /// (year 10889); [`Self::now_wall_ms`] is a Unix-millisecond count, so
    /// reaching it requires a host clock set eight millennia ahead.
    pub fn next_request_id(&mut self) -> Ulid {
        Ulid::from_timestamp_with_rng(self.now_wall_ms, &mut self.request_id_rng)
    }

    /// Count an HTTP/2 DATA frame whose header was just read
    /// ([`Self::data_bytes_in`]).
    pub(super) fn count_data_frame_read(&mut self, payload_len: u32) {
        let frame = parser::FRAME_HEADER_SIZE + payload_len as usize;
        self.data_bytes_in = self.data_bytes_in.wrapping_add(frame);
    }

    /// How far this session has moved stream bytes, out
    /// ([`Self::stream_bytes_out`]) and in ([`Self::data_bytes_in`]). Only the
    /// difference between two readings means something: both counts wrap.
    ///
    /// When the inner loop of `Mux::ready_inner` reaches `MAX_LOOP_ITERATIONS`
    /// and this moved by at least one byte per budgeted iteration during the
    /// call (`progressed_through_loop_budget`), the session is progressing,
    /// not spinning: it yields to the event loop instead of closing
    /// (sozu-proxy/sozu#1906).
    pub(super) fn stream_bytes_moved(&self) -> usize {
        self.stream_bytes_out.wrapping_add(self.data_bytes_in)
    }

    pub fn active_len(&self) -> usize {
        self.streams
            .iter()
            .filter(|s| !matches!(s.state, StreamState::Recycle))
            .count()
    }

    /// Shared accessor for the [`HttpContext`] owned by a stream.
    ///
    /// Prefer this over `&self.streams[stream_id].context` at call sites
    /// that only need read access — it keeps the `Stream`/`HttpContext`
    /// relationship encapsulated and reads the same regardless of whether
    /// the caller is inside `Router::plan_connect`, the H2 mux, or a free
    /// helper. Panics on an out-of-bounds `stream_id`, which is the same
    /// behaviour as the raw `streams[sid]` indexing it replaces.
    pub fn http_context(&self, stream_id: GlobalStreamId) -> &HttpContext {
        &self.streams[stream_id].context
    }

    /// Mutable sibling of [`Self::http_context`]. Use when routing
    /// decisions need to stamp `cluster_id` / `backend_id` on the stream's
    /// [`HttpContext`] (e.g. `Router::plan_connect` at the fill-cluster /
    /// fill-backend points).
    pub fn http_context_mut(&mut self, stream_id: GlobalStreamId) -> &mut HttpContext {
        &mut self.streams[stream_id].context
    }

    /// Register a stream as linked to a backend token in the reverse index.
    pub fn link_stream(&mut self, stream_id: GlobalStreamId, token: Token) {
        self.streams[stream_id].state = StreamState::Linked(token);
        // An H1 backend carries one stream at a time, which a new entry
        // holds inline (#1613); an H2 backend spills into a `Vec`.
        self.backend_streams
            .get_or_insert_with(token, LinkedStreams::default)
            .push(stream_id);
    }

    /// Remove a stream from the backend reverse index if it is currently
    /// `Linked`. Returns the backend token if one was removed.
    pub fn unlink_stream(&mut self, stream_id: GlobalStreamId) -> Option<Token> {
        if let StreamState::Linked(token) = self.streams[stream_id].state {
            remove_backend_stream(&mut self.backend_streams, token, stream_id);
            Some(token)
        } else {
            None
        }
    }

    /// Whether [`Self::create_stream`] would find no buffers that the worker can still
    /// make room for. The caller waits then ([`Self::stream_lacks_buffers`]).
    pub(super) fn stream_waits_for_buffers(&mut self) -> bool {
        let recycles = |stream: &Stream| stream.state == StreamState::Recycle;
        self.stream_lacks_buffers =
            self.buffers.can_be_refilled() && !self.streams.iter().any(recycles);
        self.stream_lacks_buffers
    }

    /// Open (or recycle) the stream slot for a request that has just arrived,
    /// capturing the listener configuration it will run on.
    ///
    /// This is the mux's single listener-snapshot point. `ConnectionH2` calls
    /// it from its HEADERS branch, so an H2 stream captures the listener as
    /// the operator had it configured when that request's HEADERS landed, and
    /// finishes on that capture whatever a concurrent reload does; the next
    /// HEADERS on the same connection takes a fresh one. The H1 sessions in
    /// `http.rs` / `https.rs` call it once per connection instead, because one
    /// H1 connection owns one slot that `HttpContext::reset` deliberately
    /// carries across keep-alive requests. `LIFECYCLE.md` §2.5 states the
    /// resulting staleness window for both.
    ///
    /// Every value read under the borrow below is re-read on each call for
    /// that reason. The two that are NOT read here — [`Self::protocol`] and
    /// the TLS fields — are connection-scoped by nature and captured once.
    ///
    /// `window` seeds [`Stream::front_window`], the stream's send window on
    /// the frontend connection. The backend leg's window is the backend's to
    /// size: `ConnectionH2::start_stream` sets [`Stream::back_window`].
    pub fn create_stream(&mut self, request_id: Ulid, window: u32) -> Option<GlobalStreamId> {
        let (http_context, answers) = {
            let listener = self.listener.borrow();
            let mut http_context = HttpContext::new(
                self.session_ulid,
                request_id,
                self.protocol,
                self.public_address,
                self.session_address,
                listener.get_sticky_name().to_string(),
                listener.get_sozu_id_header().to_string(),
                listener.get_elide_x_real_ip(),
                listener.get_send_x_real_ip(),
            );
            // Propagate the connection-scoped TLS SNI onto every per-stream
            // HttpContext so `route_from_request` can enforce the SNI ↔
            // `:authority` binding for each H2 stream independently.
            http_context.tls_server_name = self.tls_server_name.clone();
            // Mirror the frozen-at-handshake SAN snapshot. `Arc` clone is a
            // refcount bump, not a deep copy — every per-stream
            // `HttpContext` shares the same `Vec<String>`.
            http_context.tls_cert_names = self.tls_cert_names.clone();
            // Mirror the listener's strict_sni_binding flag onto each
            // HttpContext so the routing layer can honor operator opt-outs
            // without reaching back into the listener on every request.
            http_context.strict_sni_binding = listener.get_strict_sni_binding();
            // Mirror the listener's forwarding header family the same way:
            // a hot update reaches the next stream (H2) or connection (H1).
            http_context.forwarded_headers = listener.get_forwarded_headers();
            http_context.elide_client_forwarding_headers =
                listener.get_elide_client_forwarding_headers();
            // The H1 trailer field bound is the listener's H2 one, so both
            // frontends admit the same number of trailer fields (#1701).
            http_context.max_trailer_fields = listener.get_h2_flood_config().max_header_fields();
            // Propagate the connection-scoped TLS metadata onto every
            // per-stream HttpContext so the access log can record it without
            // touching the rustls session on every request. These are
            // `&'static str` borrows from the rustls label tables — copy is
            // a pointer move.
            http_context.tls_version = self.tls_version;
            http_context.tls_cipher = self.tls_cipher;
            http_context.tls_alpn = self.tls_alpn;
            // The answer registry this request will render any default answer
            // from. Cloning the handle here — rather than borrowing the
            // listener again at each `set_default_answer` site — is what binds
            // a stream to the templates that were installed when it started.
            (http_context, listener.get_answers().clone())
        };
        let recycle_slot = self
            .streams
            .iter()
            .position(|s| s.state == StreamState::Recycle);
        if let Some(stream_id) = recycle_slot {
            let stream = &mut self.streams[stream_id];
            trace!("{} Reuse stream: {}", log_module_context!(), stream_id);
            stream.state = StreamState::Idle;
            stream.attempts = 0;
            stream.tried_backends.clear();
            stream.front_received_end_of_stream = false;
            stream.back_received_end_of_stream = false;
            stream.front_data_received = 0;
            stream.back_data_received = 0;
            // The ONE place `request_counted` is cleared without emitting the
            // paired `http.active_requests` decrement, and it must stay the
            // only one. A slot reaches `StreamState::Recycle` only after
            // `Stream::generate_access_log` emitted the `-1` and cleared the
            // flag — a frontend stream Sōzu resets included:
            // `ConnectionH2::tear_down_reset_stream`
            // (`crates/proto/src/protocol/mux/h2.rs`) logs every request no log has
            // reached yet, whatever the slot's state, before it recycles —
            // or with the flag never set, as an `Idle` slot
            // `ConnectionH2::prune_inactive_streams_while_closing` recycles.
            // Either way this is re-initialisation of an already-false field
            // rather than a decrement that went missing.
            // `Stream::new` asserts the same invariant for a fresh slot
            // ("new stream must not have a counted request"); this is its
            // reuse-path counterpart. A future site that clears this flag
            // without accounting for the gauge is a silent upward leak: the
            // `+1` stays in the aggregate with nothing left to pair it, and
            // an aggregate that only drifts up never underflows, so nothing
            // logs and nothing saturates.
            stream.request_counted = false;
            stream.front_window = i32::try_from(window).unwrap_or(i32::MAX);
            stream.back_window = i32::try_from(h2::DEFAULT_INITIAL_WINDOW_SIZE).unwrap_or(i32::MAX);
            stream.context = http_context;
            // A recycled slot takes the fresh capture too: the request that
            // released it ran on whatever the listener held then, and the one
            // taking it over must not inherit that.
            stream.answers = answers;
            stream.back.clear();
            stream.back.storage.clear();
            stream.front.clear();
            stream.front.storage.clear();
            // The request that released the slot may have been encoded for
            // an H2 backend; the one taking it over was not.
            stream.front_bound_to_backend = false;
            stream.forget_upstream_replay();
            stream.metrics.reset();
            stream.metrics.mark_request_start();
            // After recycling a slot, check if the Vec has excessive trailing
            // Recycle entries (more than 2x active streams of total capacity).
            let active = self.active_len();
            let total = self.streams.len();
            if total > 1 && active > 0 && total > active * self.h2_stream_shrink_ratio {
                self.shrink_trailing_recycle();
            }
            return Some(stream_id);
        }
        let stream = Stream::new(&mut *self.buffers, http_context, answers, window)?;
        self.streams.push(stream);
        Some(self.streams.len() - 1)
    }

    /// Remove consecutive `Recycle` entries from the end of the streams Vec.
    ///
    /// This prevents unbounded growth when H2 streams are created and recycled
    /// over time, reclaiming memory from slots that are no longer needed.
    pub fn shrink_trailing_recycle(&mut self) {
        while self
            .streams
            .last()
            .is_some_and(|s| s.state == StreamState::Recycle)
        {
            self.streams.pop();
        }
    }

    /// Whether [`Self::release_idle_slots`] has anything to look at: the
    /// session holds more slots than it always keeps, and the last one is
    /// recycled. Two comparisons, false on every pass that recycles nothing
    /// and for every HTTP/1.1 session, with its one slot.
    pub fn has_idle_slots(&self) -> bool {
        self.streams.len() > self.h2_stream_shrink_ratio.max(1)
            && self
                .streams
                .last()
                .is_some_and(|s| s.state == StreamState::Recycle)
    }

    /// Drop the trailing `Recycle` slots the session holds beyond what its
    /// open streams justify, and hand their pool buffers back.
    ///
    /// A `Recycle` slot keeps its two pool buffers for the request that will
    /// reuse it, and [`Self::create_stream`] was the only caller that ever
    /// dropped one: a connection that opened many streams and then opened no
    /// other kept every slot, and its buffers, until it closed. Five HTTP/2
    /// connections that had each opened a hundred streams once held the whole
    /// default pool of 1000 buffers with no stream open, and the worker
    /// accepted nobody for as long as they stayed connected.
    ///
    /// Called through `Mux::release_idle_slots`, by `Mux::ready` and
    /// `Mux::timeout` on their way out, once the pass is over and nothing on
    /// the stack names a slot any more. The session keeps
    /// `h2_stream_shrink_ratio` slots per open stream, the bound
    /// [`Self::create_stream`] shrinks to, and that many when no stream is
    /// open, so a connection that sends one request after the other keeps
    /// reusing a slot instead of rebuilding one. Only trailing slots go, as in
    /// [`Self::shrink_trailing_recycle`]: a slot below an open stream stays,
    /// because every `GlobalStreamId` is an index into the Vec.
    ///
    /// `named` is one past the highest slot a connection of the session still
    /// names (`Connection::slots_named`, `crates/proto/src/protocol/mux/connection.rs`),
    /// and no slot below it goes, whatever its state: a stream table entry
    /// outlives the recycling of its slot for a whole error-GOAWAY linger,
    /// and an index left past the end of the Vec panics on its next use.
    pub fn release_idle_slots(&mut self, named: usize) {
        if !self.has_idle_slots() {
            return;
        }
        let before = self.streams.len();
        let active = self.active_len();
        let keep = active
            .max(1)
            .saturating_mul(self.h2_stream_shrink_ratio.max(1))
            .max(named);
        while self.streams.len() > keep
            && self
                .streams
                .last()
                .is_some_and(|s| s.state == StreamState::Recycle)
        {
            self.streams.pop();
        }
        // POSTCONDITIONS: only recycled slots went, so every open stream is
        // still there; and neither a slot a connection names nor one the
        // session keeps for its next requests went.
        debug_assert_eq!(
            self.active_len(),
            active,
            "releasing idle slots dropped a stream that was not recycled"
        );
        debug_assert!(
            self.streams.len() >= keep.min(before),
            "released more slots than the session keeps: {} left, {keep} kept of {before}",
            self.streams.len()
        );
    }
}

/// A map keyed by [`Token`] that holds its lowest-token entry inline.
///
/// A session almost always has exactly one backend connection, so the two
/// per-backend indexes a mux session keeps — [`Context::backend_streams`] and
/// the backend half of [`MuxTimeouts`] — almost always hold one entry. A
/// `HashMap` allocated its table on that first insert, once per session and
/// so once per request on a one-request connection (#1613). Here the first
/// entry costs nothing and only a second backend reaches the overflow map.
///
/// The shape is [`BackendConnections`](router::BackendConnections)'s: `first`
/// is `None` only when `rest` is empty, and its token is below every token in
/// `rest`, so iteration runs in ascending `Token` order.
pub struct InlineTokenMap<V> {
    first: Option<(Token, V)>,
    rest: BTreeMap<Token, V>,
}

impl<V> InlineTokenMap<V> {
    pub const fn new() -> Self {
        Self {
            first: None,
            rest: BTreeMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    pub fn contains_key(&self, token: &Token) -> bool {
        self.get(token).is_some()
    }

    pub fn get(&self, token: &Token) -> Option<&V> {
        match &self.first {
            Some((first, value)) if first == token => Some(value),
            _ => self.rest.get(token),
        }
    }

    pub fn get_mut(&mut self, token: &Token) -> Option<&mut V> {
        match &mut self.first {
            Some((first, value)) if first == token => Some(value),
            _ => self.rest.get_mut(token),
        }
    }

    /// The value under `token`, inserting `default()` first when there is none.
    pub fn get_or_insert_with(&mut self, token: Token, default: impl FnOnce() -> V) -> &mut V {
        let first_token = self.first.as_ref().map(|(first, _)| *first);
        if first_token.is_some_and(|first| token > first) {
            return self.rest.entry(token).or_insert_with(default);
        }
        if first_token.is_some_and(|first| token < first)
            && let Some((displaced_token, displaced)) = self.first.take()
        {
            self.rest.insert(displaced_token, displaced);
        }
        &mut self.first.get_or_insert_with(|| (token, default())).1
    }

    /// Remove and return the value under `token`.
    pub fn remove(&mut self, token: &Token) -> Option<V> {
        match &self.first {
            Some((first, _)) if first == token => {
                let removed = std::mem::replace(&mut self.first, self.rest.pop_first());
                removed.map(|(_, value)| value)
            }
            _ => self.rest.remove(token),
        }
    }

    /// Keep only the entries `keep` answers `true` for.
    pub fn retain(&mut self, mut keep: impl FnMut(&Token, &mut V) -> bool) {
        let keep_first = match &mut self.first {
            Some((token, value)) => keep(token, value),
            None => true,
        };
        self.rest.retain(|token, value| keep(token, value));
        if !keep_first {
            self.first = self.rest.pop_first();
        }
    }

    pub fn clear(&mut self) {
        self.first = None;
        self.rest.clear();
    }

    /// The entries in ascending `Token` order.
    pub fn iter(&self) -> impl Iterator<Item = (&Token, &V)> {
        self.first
            .iter()
            .map(|(token, value)| (token, value))
            .chain(self.rest.iter())
    }

    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }
}

impl<V> Default for InlineTokenMap<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V: Debug> Debug for InlineTokenMap<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

/// The streams linked to one backend connection, in link order.
///
/// An H1 backend carries one stream at a time, so the first link is held
/// inline and allocates nothing; a second concurrent link (an H2 backend)
/// moves both into a `Vec` sized for four — the allocation the `Vec` this
/// replaces made at the same point — and the entry keeps that capacity for
/// the rest of the connection's life (#1583).
pub enum LinkedStreams {
    Inline(Option<GlobalStreamId>),
    Spilled(Vec<GlobalStreamId>),
}

impl LinkedStreams {
    pub fn push(&mut self, stream_id: GlobalStreamId) {
        match self {
            LinkedStreams::Inline(None) => *self = LinkedStreams::Inline(Some(stream_id)),
            LinkedStreams::Inline(Some(held)) => {
                let mut ids = Vec::with_capacity(4);
                ids.push(*held);
                ids.push(stream_id);
                *self = LinkedStreams::Spilled(ids);
            }
            LinkedStreams::Spilled(ids) => ids.push(stream_id),
        }
    }

    /// Drop `stream_id` from the list, keeping the order of the others.
    pub fn remove(&mut self, stream_id: GlobalStreamId) {
        match self {
            LinkedStreams::Inline(held) => {
                if *held == Some(stream_id) {
                    *held = None;
                }
            }
            LinkedStreams::Spilled(ids) => ids.retain(|&id| id != stream_id),
        }
    }
}

impl Default for LinkedStreams {
    fn default() -> Self {
        LinkedStreams::Inline(None)
    }
}

impl std::ops::Deref for LinkedStreams {
    type Target = [GlobalStreamId];

    fn deref(&self) -> &[GlobalStreamId] {
        match self {
            LinkedStreams::Inline(held) => held.as_slice(),
            LinkedStreams::Spilled(ids) => ids,
        }
    }
}

impl Debug for LinkedStreams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// The `Mux` adapter's timer-wheel handles: the frontend's, and one per live
/// backend connection.
///
/// The frontend's key never changes for the life of a session, so its handle
/// is a named field; the backends' are an open set, held in an
/// [`InlineTokenMap`] so the usual single backend costs no allocation. The
/// `HashMap<Token, TimeoutContainer>` this replaces allocated its table when
/// the session was built (#1613).
///
/// HAProxy goes further: a stream's deadlines are fixed fields (`conn_exp` in
/// `include/haproxy/stream-t.h`, each channel's `analyse_exp` in
/// `include/haproxy/channel-t.h`) that `process_stream` folds into its one
/// task's `expire` with `tick_first` (`src/stream.c`), so there is no table at
/// all. A sozu session keeps one wheel entry per connection instead, because
/// each connection's core publishes its own deadline.
#[derive(Debug)]
pub struct MuxTimeouts {
    pub frontend: TimeoutContainer,
    pub backends: InlineTokenMap<TimeoutContainer>,
    /// The idle deadline of the frontend that `Mux::reschedule` last saw, and what the
    /// kernel had taken for the client by then ([`SocketHandler::bytes_sent`]). They
    /// move together, so once that deadline has passed the count tells
    /// whether the client took anything while it ran
    /// (`Mux::client_stopped_reading`).
    frontend_mark: (Option<Instant>, Option<usize>),
    /// A deadline closed the session, which stays open only until its last bytes
    /// are out (`Mux::delay_close_for_frontend_flush`).
    is_over: bool,
    /// The timer of the client ended the time that its late streams had, and a pass has
    /// yet to write what that left (`ConnectionH2::judge_streams`).
    judged_streams: bool,
}

impl MuxTimeouts {
    pub const fn new(frontend: TimeoutContainer) -> Self {
        Self {
            frontend,
            backends: InlineTokenMap::new(),
            frontend_mark: (None, None),
            is_over: false,
            judged_streams: false,
        }
    }
}

/// Remove `stream_id` from the backend-token reverse index for `token`.
/// Free function to allow split borrows when `context.streams` is already
/// mutably borrowed (preventing a `Context::unlink_stream` call).
///
/// An emptied entry is kept, not removed: the next `Context::link_stream` on
/// the same backend connection — every request on a keep-alive socket or an
/// H2 multiplex slot — pushes into its retained capacity instead of
/// allocating a fresh `Vec` (#1583). The key leaves with the connection
/// itself, in the dead-backend sweep of `Mux::ready_inner`, and `Mux::close`
/// clears the whole index, so the index stays bounded by the session's live
/// backend connections.
/// [`connect_outcome`] against the three states a dialled socket can be in
/// when sozu sees WRITABLE on it (sozu-proxy/sozu#1800).
#[cfg(test)]
mod connect_outcome_tests {
    use std::{
        net::{SocketAddr, TcpListener},
        os::fd::AsRawFd,
        time::{Duration, Instant},
    };

    use super::{ConnectOutcome, connect_outcome};

    /// Poll `connect_outcome` until it leaves `Pending` or `deadline` passes.
    fn settle(socket: &mio::net::TcpStream, deadline: Duration) -> ConnectOutcome {
        let started = Instant::now();
        loop {
            let outcome = connect_outcome(socket);
            if outcome != ConnectOutcome::Pending || started.elapsed() >= deadline {
                return outcome;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn an_accepted_dial_is_connected() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = mio::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        assert_eq!(
            settle(&socket, Duration::from_secs(2)),
            ConnectOutcome::Connected
        );
    }

    /// A `unix_path` backend's socket carries an AF_UNIX peer, which std's
    /// `peer_addr` refuses: the outcome must still read Connected.
    #[test]
    fn an_accepted_unix_dial_is_connected() {
        let path =
            std::env::temp_dir().join(format!("sozu-connect-outcome-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let unused: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let socket = crate::network::connect_backend(unused, path.to_str()).unwrap();
        let outcome = settle(&socket, Duration::from_secs(2));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(outcome, ConnectOutcome::Connected);
    }

    #[test]
    fn a_refused_dial_failed() {
        let address: SocketAddr = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        // A loopback refusal may also be reported by `connect(2)` itself, in
        // which case there is no socket to read the outcome from.
        let Ok(socket) = mio::net::TcpStream::connect(address) else {
            return;
        };
        assert_eq!(
            settle(&socket, Duration::from_secs(2)),
            ConnectOutcome::Failed
        );
    }

    #[test]
    fn a_dial_nobody_answers_is_pending() {
        // A full accept queue drops the SYN, so the dial stays in flight.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // SAFETY: shrinks the backlog of a socket this test owns.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let address = listener.local_addr().unwrap();
        let mut queued = Vec::new();
        while let Ok(stream) =
            std::net::TcpStream::connect_timeout(&address, Duration::from_millis(300))
        {
            queued.push(stream);
            assert!(queued.len() < 16, "the accept queue never filled");
        }
        let socket = mio::net::TcpStream::connect(address).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(connect_outcome(&socket), ConnectOutcome::Pending);
    }
}

/// Where the non-blocking `connect(2)` behind a connecting backend socket
/// stands when its readiness carries WRITABLE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectOutcome {
    /// The connection is established.
    Connected,
    /// The connect is still in progress: the WRITABLE was not the kernel's
    /// completion edge but one sozu raised itself (`Readiness::
    /// signal_pending_write` to flush queued output). The completion edge is
    /// still to come.
    Pending,
    /// The connect failed.
    Failed,
}

/// Read the outcome of the non-blocking `connect(2)` behind `socket`.
///
/// A WRITABLE edge means the attempt finished, not that it succeeded, and it may
/// also be one sozu signalled itself while the dial is still in flight:
/// [`Transport::connect_outcome`](transport::Transport::connect_outcome) tells
/// the three apart. An error reading it is a failed connect: nothing past it could
/// use the socket (sozu-proxy/sozu#1800).
fn connect_outcome<S: transport::Transport>(socket: &S) -> ConnectOutcome {
    match socket.connect_outcome() {
        Ok(true) => ConnectOutcome::Connected,
        Ok(false) => ConnectOutcome::Pending,
        Err(error) => {
            // The level of the synchronous refusal the pending-links loop
            // of `Mux::ready_inner` logs before it retries.
            debug!(
                "{} backend connect failed, retrying: {}",
                log_module_context!(),
                error
            );
            ConnectOutcome::Failed
        }
    }
}

/// Whether the first event of a dial carries an answer and its end: the backend
/// took the connection, sent some bytes and closed it before Sōzu saw it open,
/// as one that refuses work at once does.
///
/// Nothing is written to a connection that its peer closed, so the WRITABLE
/// edge that marks a dial established does not count then. The bytes prove as
/// much: a dial that failed holds none. Without any, the close is a failed dial,
/// and the request goes to another backend.
fn answered_and_closed_while_connecting<S: transport::Transport + std::fmt::Debug>(
    client: &mut Connection<S>,
) -> bool {
    let event = client.readiness().event;
    if !matches!(
        client.position(),
        Position::Client(_, _, BackendStatus::Connecting(_))
    ) || !event.is_hup()
        || event.is_error()
        || !event.is_readable()
    {
        return false;
    }
    let socket = client.socket_handler_mut();
    loop {
        match socket.peek(&mut [0; 1]) {
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            peeked => return peeked.is_ok_and(|size| size > 0),
        }
    }
}

pub(super) fn remove_backend_stream(
    index: &mut InlineTokenMap<LinkedStreams>,
    token: Token,
    stream_id: GlobalStreamId,
) {
    if let Some(ids) = index.get_mut(&token) {
        ids.remove(stream_id);
    }
}

/// `Back` is a connection to a backend: the socket of a worker, unless a
/// simulation gives its own.
pub struct Mux<
    Front: transport::Transport,
    L: ListenerHandler + L7ListenerHandler,
    Back: transport::Transport,
> {
    pub configured_frontend_timeout: Duration,
    pub frontend_token: Token,
    pub frontend: Connection<Front>,
    pub router: Router<Back>,
    pub context: Context<L>,
    /// The adapter's wheel handles, one per live token (the frontend plus
    /// every backend in `router.backends`).
    ///
    /// The H1/H2 cores no longer own a `TimeoutContainer`: they publish the
    /// instant they want to be called back at through `Connection::poll_timeout`
    /// and `Mux::reschedule` reflects that onto `crate::timer`, arming only
    /// when what the wheel holds differs from what the core wants. This map is
    /// the ONLY thing in the mux that talks to the timer wheel.
    ///
    /// A handle for a token that has left `router.backends` is dropped by
    /// `reschedule`'s `retain`, and `TimeoutContainer::drop` cancels its entry
    /// — which is why no backend-removal site has to remember to cancel.
    pub timeouts: MuxTimeouts,
    /// The registry handles the core's [`BackendSlot`]s stand for.
    ///
    /// The embedder's half of Question 12's perimeter: the core carries an
    /// opaque slot, this resolves it, and `Mux::apply_backend_deltas` is
    /// what turns the core's [`BackendDelta`]s into writes on the worker's
    /// `Backend` values. Indexed by slot.
    ///
    /// A dial reuses an existing slot when `Rc::ptr_eq` matches, so the
    /// vector is bounded by the number of DISTINCT backends a session dials
    /// rather than by its request count. Entries are never removed while the
    /// session lives: a delta pushed before a backend connection closed must
    /// still resolve when the drain reaches it, and an index that moved would
    /// silently mis-charge it.
    pub(crate) backend_registry: BackendRegistry,
    /// The worker's backend set, which `Mux::dial_backend` lends to
    /// `Router::backend_from_request` through a `RegistrySelector`.
    ///
    /// Handed over when the session is built rather than read through
    /// `L7Proxy` on every dial: `HttpProxy` and `HttpsProxy` never reassign
    /// their `backends` field, so this is the same map, and a dial no longer
    /// borrows the proxy or clones the handle to reach it.
    pub(crate) backends: Rc<RefCell<BackendMap>>,
    /// Per-session correlation ID generated at construction time. Included in
    /// every log line emitted from this module so all events for a single
    /// frontend connection can be reassembled (independent of the ephemeral
    /// per-stream request id used by access logs).
    pub session_ulid: Ulid,
}

/// What an HTTP session starts with, besides the socket of its client.
pub struct MuxSetup<L: ListenerHandler + L7ListenerHandler> {
    pub frontend_token: Token,
    /// Without any stream yet. It names the session and holds its listener.
    pub context: Context<L>,
    /// Armed when the client connected, or ended its TLS handshake, and carried into
    /// the session rather than armed again: the time given to the first request runs
    /// from there.
    pub timeout: TimeoutContainer,
    /// The backends of the worker. `HttpProxy` and `HttpsProxy` never replace
    /// theirs, so this is the one that every dial of the session would find.
    pub backends: Rc<RefCell<BackendMap>>,
    pub configured_frontend_timeout: Duration,
    pub configured_backend_timeout: Duration,
    pub configured_connect_timeout: Duration,
}

impl<L: ListenerHandler + L7ListenerHandler> MuxSetup<L> {
    /// Speak HTTP/1 with the client. The one stream is there before the first
    /// request, which will be `request_id`. `None` when the pool has no buffer left
    /// for it.
    pub fn http1<Front, Back>(
        mut self,
        socket: Front,
        request_id: Ulid,
    ) -> Option<Mux<Front, L, Back>>
    where
        Front: transport::Transport,
        Back: transport::Transport + std::fmt::Debug,
    {
        self.context.create_stream(request_id, 1 << 16)?;
        let frontend =
            Connection::new_h1_server(self.context.session_ulid, socket, self.timeout.duration());
        Some(self.build(frontend))
    }

    /// Speak HTTP/2 with the client, within the limits that the listener sets. The
    /// streams come with the requests. `None` when the pool has no buffer left for
    /// the connection.
    pub fn http2<Front, Back>(mut self, socket: Front) -> Option<Mux<Front, L, Back>>
    where
        Front: transport::Transport,
        Back: transport::Transport + std::fmt::Debug,
    {
        let listener = Rc::clone(&self.context.listener);
        let listener = listener.borrow();
        let mut frontend = Connection::new_h2_server(
            self.context.session_ulid,
            socket,
            &mut *self.context.buffers,
            self.timeout.duration(),
            listener.get_h2_flood_config(),
            listener.get_h2_connection_config(),
            listener.get_h2_stream_idle_timeout(),
            listener.get_h2_graceful_shutdown_deadline(),
        )?;
        if let Connection::H2(h2) = &mut frontend {
            // With the deadline itself: both are those of the listener when the
            // connection begins, and a patch is for the next ones.
            h2.core.idle_covers_dials = listener.h2_stream_idle_timeout_is_default();
            h2.core.stream_read_grace = listener.get_h2_stream_read_grace();
        }
        Some(self.build(frontend))
    }

    fn build<Front, Back>(self, mut frontend: Connection<Front>) -> Mux<Front, L, Back>
    where
        Front: transport::Transport,
        Back: transport::Transport + std::fmt::Debug,
    {
        // What the stages before this one left of that time, and not all of it again.
        frontend.set_deadline(self.timeout.deadline());
        Mux {
            configured_frontend_timeout: self.configured_frontend_timeout,
            frontend_token: self.frontend_token,
            frontend,
            router: Router::with_timeouts(
                self.configured_backend_timeout,
                self.configured_connect_timeout,
            ),
            session_ulid: self.context.session_ulid,
            context: self.context,
            timeouts: MuxTimeouts::new(self.timeout),
            backend_registry: BackendRegistry::default(),
            backends: self.backends,
        }
    }
}

/// Answer the per-`(cluster, source-IP)` limit step the core paused at.
///
/// The embedder half of [`router::ConnectStep::CheckIpLimit`]. The core
/// cannot do this itself: it is a consult of
/// `SessionManager::cluster_ip_at_limit` **and**, on the admitting path, a
/// call to `SessionManager::track_cluster_ip`, which mutates
/// `connections_per_cluster_ip` — worker-global state keyed on
/// `(cluster, ip)` across every session, and read again by
/// `crates/proto/src/tcp.rs`'s own gate for the TCP proxy.
///
/// **The track happens here, before the decision resumes, and that ordering
/// is the point.** An `Admitted` verdict asserts to the core that the slot
/// has been taken. Resuming as `Admitted` without having tracked would let
/// the stream through uncounted, and because the counter is worker-global
/// the next session from the same IP would find a slot that should already
/// be gone. `an_admitted_stream_is_counted_before_the_decision_resumes`
/// pins it.
///
/// A free function rather than a `Mux` method so it can be driven directly:
/// the ordering above is the thing worth testing, and testing it through a
/// copy of this logic would prove nothing about this logic.
fn consult_ip_gate(
    sessions: &Rc<RefCell<crate::server::SessionManager>>,
    frontend_token: Token,
    // The cluster routing resolved, borrowed from the stream's `HttpContext`
    // where `Router::plan_connect` stored it (#1583).
    cluster_id: &sozu_command::state::ClusterId,
    resume: &router::ConnectResume,
) -> router::IpGateVerdict {
    // BOTH caps are consulted here, through the one combined gate:
    // the pre-existing per-(cluster, source-IP) cap and the
    // per-(cluster, source-SUBNET) cap that stands beside it. A
    // connection is admitted only when both allow it, which is what
    // makes "10 per IP AND 100 per /64" expressible. The subnet cap is
    // `0` (disabled) by default, in which case this is byte-for-byte
    // the previous per-IP consult.
    let at_limit = sessions.borrow().cluster_connection_at_limit(
        frontend_token,
        cluster_id,
        &resume.ip(),
        resume.max_connections_per_ip(),
        resume.max_connections_per_subnet(),
    );
    if at_limit {
        let retry_after = sessions
            .borrow()
            .effective_retry_after(resume.cluster_retry_after());
        return router::IpGateVerdict::AtLimit { retry_after };
    }
    // Idempotent track — H2 streams to the same `(cluster, ip)` share a
    // single slot in the per-token set. The decrement happens wholesale on
    // session close, via `untrack_all_cluster_ip`.
    sessions.borrow_mut().track_cluster_connection(
        frontend_token,
        cluster_id.clone(),
        resume.ip(),
        resume.max_connections_per_subnet(),
    );
    router::IpGateVerdict::Admitted
}

impl<
    Front: transport::Transport,
    L: ListenerHandler + L7ListenerHandler,
    Back: transport::Transport,
> Mux<Front, L, Back>
{
    /// Whether the last `ready` pass stopped with work left that no event will
    /// announce: it spent its budget ([`Self::take_loop_budget_yield`]), or a request
    /// waits for a buffer (`Context::dial_lacks_buffer`, `Context::stream_lacks_buffers`).
    /// The session answers `ProxySession::yielded` with this.
    pub fn yielded(&mut self) -> bool {
        self.take_loop_budget_yield()
            || self.context.dial_lacks_buffer
            || self.context.stream_lacks_buffers
    }

    /// Take the flag the last `ready` pass set when it yielded at
    /// `MAX_LOOP_ITERATIONS` with work left (`Context::loop_budget_yielded`).
    pub fn take_loop_budget_yield(&mut self) -> bool {
        std::mem::take(&mut self.context.loop_budget_yielded)
    }

    /// Whether a backend connection carries a HUP or ERROR event that no
    /// socket readiness will deliver again: the flag `Mux::timeout_inner`
    /// sets on a dial whose connect timed out. A `ready` pass counts the failure
    /// and fails the request over (sozu-proxy/sozu#1800).
    pub fn has_pending_backend_failure(&self) -> bool {
        self.router.backends.iter().any(|(_, backend)| {
            let event = backend.readiness().event;
            event.is_error() || event.is_hup()
        })
    }

    /// The request that keeps the frontend from reading
    /// ([`h2::ConnectionH2::stream_without_room`]) when no backend will take what
    /// it holds, so that nothing else can make room in it: it was answered
    /// without its backend or its backend is gone, or that backend has closed
    /// its side behind the beginning of its answer, and `Mux::ready_inner`
    /// writes nothing more to it.
    fn abandoned_request(&self) -> Option<GlobalStreamId> {
        let Connection::H2(h2) = &self.frontend else {
            return None;
        };
        let stream_id = h2.core.stream_without_room(&self.context.streams)?;
        let stream = &self.context.streams[stream_id];
        let abandoned = match stream.state {
            StreamState::Unlinked => true,
            StreamState::Linked(token) => {
                let backend = self.router.backends.get(&token);
                !stream.back.is_initial()
                    && backend.is_some_and(|backend| backend.readiness().event.is_hup())
            }
            _ => false,
        };
        abandoned.then_some(stream_id)
    }

    /// Drop what an abandoned request holds, so that the frontend reads on: the
    /// rest of that request, which goes the same way, and what the client sent
    /// behind it. That may be the WINDOW_UPDATE its own answer waits for.
    fn make_room_in_abandoned_request(&mut self) {
        let Some(stream_id) = self.abandoned_request() else {
            return;
        };
        let request = &mut self.context.streams[stream_id].front;
        request.blocks.clear();
        request.out.clear();
        request.storage.clear();
        self.frontend.try_resume_reading(&self.context);
    }

    /// Wake the backends whose reads wait for room in the buffer of a response
    /// ([`Connection::try_resume_reading`]). The answer is whether one of them
    /// has work for the inner loop of `Mux::ready_inner`.
    ///
    /// No event announces that room. It comes when the client takes what the
    /// buffer held, or when it sends SETTINGS, whose acknowledgement follows
    /// what the buffer held (`ConnectionH2::queue_parked_frames`,
    /// `crates/proto/src/protocol/mux/h2.rs`). `Mux::ready_inner` asks after each
    /// of its own reads and writes, and at the start of each pass for those made
    /// outside of one, by a timeout (`Mux::timeout_inner`) or by a drain
    /// (`Mux::drive_frontend_shutdown_io`). The event that let the client's
    /// socket take what was written brings that pass, but the pass has nothing
    /// left to write: the backend slept until its timeout, or was closed with the rest
    /// of its response unread if it had closed behind it.
    fn resume_backends(&mut self) -> bool {
        let context = &self.context;
        let mut has_work = false;
        for backend in self.router.backends.values_mut() {
            has_work |= backend.try_resume_reading(context) || backend.has_loop_work(context);
        }
        has_work
    }

    /// Whether the client has closed its side of the frontend connection, the
    /// `peer_closed` argument the session's close path hands to
    /// `shutdown_write`. See [`Connection::peer_closed`].
    pub fn frontend_peer_closed(&self) -> bool {
        self.frontend.peer_closed()
    }

    /// Perform every backend accounting change the core has decided since the
    /// last drain, in the order it decided them.
    ///
    /// The ONLY writer of `Backend::active_requests` and
    /// `Backend::active_connections` on the mux path. The drain leaves the
    /// queue empty, so running this twice in a row is idempotent — the second
    /// call finds nothing and performs nothing.
    ///
    /// Called from the four `Mux` wrappers that already owe the timer wheel a
    /// `reschedule` on every exit, and once more immediately before each
    /// `Router::plan_connect`, because that call's load balancer is the only
    /// reader of the counters this drains.
    pub(crate) fn apply_backend_deltas(&mut self) {
        self.backend_registry
            .apply_all(&mut self.context.backend_deltas, &self.backends);
    }
}

impl<
    Front: transport::Transport + std::fmt::Debug,
    L: ListenerHandler + L7ListenerHandler,
    Back: transport::Transport + std::fmt::Debug + 'static,
> Mux<Front, L, Back>
{
    /// Consume the wheel entry that delivered a timeout and say whether it was
    /// really due.
    ///
    /// Three things happen here, in this order, and all three are load-bearing.
    ///
    /// 1. **Consume.** The wheel has already handed the entry over, so
    ///    [`TimeoutContainer::triggered`] records that the handle holds
    ///    nothing. This is the consume-then-reschedule step, the direct
    ///    counterpart of `UdpManager::handle_timeout` clearing `armed_deadline`
    ///    on entry (`crates/proto/src/protocol/udp/manager.rs`). It matters because
    ///    [`Mux::sync_timeout`] memoizes on "the handle already holds this
    ///    deadline": without the clearing, a delivery that changes nothing is
    ///    memoized away and the session is left with NO wheel entry at all — a
    ///    lost wakeup.
    ///
    /// 2. **Re-validate.** `crate::timer` rounds a delay to the NEAREST tick
    ///    (`timer.rs` `duration_to_tick`) and `Timer::poll` fires everything
    ///    whose tick has come, so an entry armed for deadline `D` is delivered
    ///    from `tick * round(D / tick) - tick/2` onwards. The earliness is
    ///    `(D_ms + 50) mod 100` at the default 100 ms tick, i.e. up to **99 ms**
    ///    — a full tick minus a millisecond, not half a tick; see
    ///    `timer.rs::duration_to_tick` for the two halves of that bound. An
    ///    early delivery is not an expiry: returning
    ///    `false` here leaves the core's deadline untouched, and the
    ///    `reschedule` on the way out of [`SessionState::timeout`] therefore
    ///    puts the entry straight back at the SAME instant.
    ///
    /// 3. **Clear the core's deadline on a real expiry.** The core asked to be
    ///    called back at `D` and has been; leaving `D` in place would have
    ///    `reschedule` re-arm an already-elapsed instant, which the wheel
    ///    re-delivers immediately — a busy loop. The timeout branches re-arm
    ///    with `arm_timeout` on every path that keeps the session alive, which
    ///    is what the old `triggered()` + `set(token)` pair did.
    ///
    /// A token with no core (an unknown token, or a backend already evicted)
    /// is reported due and handled by the caller's unknown-token branch.
    fn consume_timer_entry(&mut self, token: Token) -> bool {
        if token == self.frontend_token {
            self.timeouts.frontend.triggered();
        } else if let Some(container) = self.timeouts.backends.get_mut(&token) {
            container.triggered();
        }
        let core_deadline = if token == self.frontend_token {
            self.frontend.poll_timeout()
        } else {
            match self.router.backends.get(&token) {
                Some(backend) => backend.poll_timeout(),
                None => return true,
            }
        };
        if core_deadline.is_some_and(|deadline| self.context.now < deadline) {
            return false;
        }
        if token == self.frontend_token {
            self.frontend.clear_timeout();
        } else if let Some(backend) = self.router.backends.get_mut(&token) {
            backend.clear_timeout();
        }
        true
    }

    /// Reflect every core's next deadline onto the timer wheel.
    ///
    /// This is the adapter half of the `poll_timeout()` split, and the direct
    /// analogue of `UdpManager::reschedule` (`crates/proto/src/protocol/udp/manager.rs`).
    /// It runs at the end of every `SessionState` entry point that can change a
    /// deadline — `ready`, `timeout`, `shutting_down`, `cancel_timeouts` —
    /// through wrappers, so no early `return` inside those bodies can skip it.
    /// That structural placement is the point: a hand-placed re-arm at each
    /// exit is exactly what used to be forgotten.
    ///
    /// Departed tokens need no explicit cancel: `retain` drops their handle and
    /// `TimeoutContainer::drop` cancels the entry.
    fn reschedule(&mut self) {
        // Compared with the mark's own deadline rather than with the wheel
        // handle's, which `consume_timer_entry` clears on an early delivery:
        // the deadline has not moved then, and neither must the count. Nor does it
        // move when the deadline of a SETTINGS acknowledgement, which came first, is
        // there no more: what the client took meanwhile still counts.
        let deadline = self.frontend.idle_deadline();
        if self.timeouts.frontend_mark.0 != deadline {
            self.timeouts.frontend_mark = (deadline, self.frontend.bytes_sent());
        }
        Self::sync_timeout(
            &mut self.timeouts.frontend,
            self.frontend_token,
            self.frontend.poll_timeout(),
            self.frontend.timeout_duration(),
        );
        for (token, backend) in &self.router.backends {
            let duration = backend.timeout_duration();
            Self::sync_timeout(
                self.timeouts
                    .backends
                    .get_or_insert_with(*token, || TimeoutContainer::new_empty(duration)),
                *token,
                backend.poll_timeout(),
                duration,
            );
        }
        let backends = &self.router.backends;
        self.timeouts
            .backends
            .retain(|token, _| backends.contains_key(token));

        self.debug_assert_timer_coherence();
    }

    /// Arm, re-arm or cancel one token's wheel entry so it matches `next`.
    ///
    /// The memoization — skip the wheel when nothing changed — is what makes
    /// this cheap enough to run on every pass, and it is also where the lost
    /// wakeup lives if it is written carelessly. It is guarded on BOTH halves:
    ///
    /// * `deadline() == next` — the instant has not moved; and
    /// * `is_armed() == next.is_some()` — the wheel actually still HOLDS it.
    ///
    /// The second is not redundant. A delivered entry is gone from the wheel,
    /// and `TimeoutContainer::triggered` clears the deadline alongside it, so
    /// the pair stays honest — that clearing is this design's
    /// consume-then-reschedule step, the same one `UdpManager::handle_timeout`
    /// performs by setting `armed_deadline = None` on entry. Memoize on the
    /// deadline alone, against a mirror that a firing does not clear, and every
    /// wheel delivery that changes nothing becomes a session with no timer.
    fn sync_timeout(
        container: &mut TimeoutContainer,
        token: Token,
        next: Option<Instant>,
        duration: Duration,
    ) {
        if container.duration() != duration {
            // Keep the handle's configured duration current without moving the
            // armed entry: the WebSocket upgrade hands these containers to
            // `Pipe`, which re-arms from `duration()`.
            container.retune(duration);
        }
        if container.deadline() == next && container.is_armed() == next.is_some() {
            return;
        }
        match next {
            Some(deadline) => container.set_at(token, deadline),
            None => {
                container.cancel();
            }
        }
    }

    /// Timer coherence, carried over from `UdpManager::check_invariants` (6):
    /// for every live token the wheel handle must hold exactly what the core
    /// asked for — armed iff the core wants a timer, at the core's instant when
    /// it does — and no handle may outlive its connection.
    ///
    /// This is the invariant a missed `reschedule` breaks, and it is the reason
    /// the entry points are wrapped rather than trusted.
    fn debug_assert_timer_coherence(&self) {
        #[cfg(debug_assertions)]
        {
            let frontend_token = self.frontend_token;
            let frontend = std::iter::once((&frontend_token, &self.timeouts.frontend));
            for (token, container) in frontend.chain(self.timeouts.backends.iter()) {
                let core = if *token == frontend_token {
                    self.frontend.poll_timeout()
                } else {
                    match self.router.backends.get(token) {
                        Some(backend) => backend.poll_timeout(),
                        None => {
                            panic!("timer handle for {token:?} outlived its connection")
                        }
                    }
                };
                debug_assert_eq!(
                    container.is_armed(),
                    core.is_some(),
                    "timer coherence for {token:?}: armed={} but the core wants {core:?}",
                    container.is_armed(),
                );
                debug_assert_eq!(
                    container.deadline(),
                    core,
                    "timer coherence for {token:?}: the wheel holds {:?}, the core wants {core:?}",
                    container.deadline(),
                );
            }
        }
    }

    /// Whether the client hung up for good: it will read nothing more.
    ///
    /// That is ERROR (`EPOLLERR`, a reset) or WRITE_CLOSED (mio's
    /// `is_write_closed`: `EPOLLHUP` or `EPOLLERR`). ERROR alone is not
    /// enough: a reset whose error sozu's own `read` or `write` consumed
    /// first is reported as `EPOLLHUP` without `EPOLLERR`, which only
    /// WRITE_CLOSED tells from a half-close. A lingering frontend is the one
    /// exception: sozu shut its write side itself, so `EPOLLHUP` follows the
    /// client's FIN, and its drain still reads to that EOF.
    fn client_is_gone(&self) -> bool {
        let event = self.frontend.readiness().event;
        event.is_error() || (event.is_write_closed() && !self.frontend.is_lingering())
    }

    /// Whether a frontend HUP still leaves an exchange to serve.
    ///
    /// The frontend HUP is not always a hang-up: `Ready::from(&Event)`
    /// (`crates/command/src/ready.rs`) also raises it for `is_read_closed()`, the
    /// `EPOLLRDHUP` a client's half-close (`shutdown(SHUT_WR)`, RFC 9293
    /// §3.6) produces. Such a client has stopped sending, not receiving, and
    /// still expects the response to what it sent:
    ///
    /// - input not read yet may hold a request, or the rest of one: the FIN
    ///   can arrive with the request itself (`Connection::has_unread_input`);
    /// - a stream whose request was received whole is answered, as far as the
    ///   client left it a window to send in. An HTTP/2 one can stay open behind
    ///   its response, for an END_STREAM that the client may never have sent
    ///   (`h2::is_answered`): nothing is left to do for it. Over HTTP/1.1, the
    ///   tunnel that a 101 begins is;
    /// - a page that Sōzu wrote for a request that it refused, or that was late,
    ///   is on its way.
    ///
    /// Nothing else is: once the client's EOF is read, a request it left
    /// incomplete can never complete, no WINDOW_UPDATE can open a window it
    /// left closed, and the session closes as on a hang-up instead of waiting
    /// for its backend or for its deadline.
    ///
    /// A full hang-up is never in flight ([`Self::client_is_gone`]).
    fn frontend_exchange_in_flight(&self) -> bool {
        if self.client_is_gone() {
            return false;
        }
        let is_http2 = matches!(self.frontend, Connection::H2(_));
        self.frontend.has_unread_input()
            || self.context.streams.iter().any(|stream| {
                let is_told = stream.state == StreamState::Unlinked && !stream.back.is_completed();
                stream.state.is_open()
                    && (stream.front.is_terminated() || is_told)
                    && !(is_http2 && h2::is_answered(stream))
                    && !self.frontend.waits_for_window(stream)
            })
    }

    /// Whether the last `Mux::timeout` left work that only `Mux::ready` can do and
    /// that no socket event will announce: a backend connection to give back, a dial
    /// that failed, a request the timeout answered, whose frames still hold the
    /// frontend back, the RST_STREAM that tells an HTTP/2 backend that its request is
    /// over, a linger that it started behind a GOAWAY, a read that decides whether an
    /// HTTP/2 client acknowledged the SETTINGS in time, or a session to close, whose
    /// time is over or whose client ended its stream and waits for nothing more. The
    /// session answers `ProxySession::needs_ready_pass` with this, and
    /// `Worker::timeout` then runs the pass.
    pub fn needs_ready_pass(&self) -> bool {
        self.has_pending_backend_failure()
            || self.backend_at_rest().is_some()
            || self.abandoned_request().is_some()
            || self.has_backend_to_write()
            || self.timeouts.is_over
            || self.timeouts.judged_streams
            || self.has_unread_h2_linger()
            || matches!(&self.frontend, Connection::H2(h2) if h2.core.owes_settings_ack_read())
            || (self.frontend.readiness().event.is_hup() && !self.frontend_exchange_in_flight())
    }

    /// Whether the client of this connection has sent no request yet: none whose head
    /// is whole over HTTP/1.1, no stream over HTTP/2. One that made a mistake instead,
    /// or that said that it leaves, is not waited for.
    pub fn awaits_first_request(&self) -> bool {
        match &self.frontend {
            Connection::H1(h1) => {
                let is_idle = |stream: &Stream| stream.state == StreamState::Idle;
                h1.core.requests == 0 && self.context.streams.iter().all(is_idle)
            }
            Connection::H2(h2) => h2.core.awaits_first_stream(),
        }
    }

    /// Whether something waits to be written to a backend whose socket has room. A
    /// pass writes until no backend is in that case, so a timeout left it: the
    /// RST_STREAM of a request that `ConnectionH2::end_stream` ended
    /// (`crates/proto/src/protocol/mux/h2.rs`).
    fn has_backend_to_write(&self) -> bool {
        let mut backends = self.router.backends.iter();
        backends.any(|(_, backend)| backend.readiness().filter_interest().is_writable())
    }

    /// Whether an HTTP/2 frontend lingers and has yet to look for what its client
    /// sent meanwhile. The pass that does also releases the streams and the
    /// backends of the session
    /// (`Self::release_streams_and_backends_for_error_linger`).
    fn has_unread_h2_linger(&self) -> bool {
        matches!(self.frontend, Connection::H2(_))
            && self.frontend.is_lingering()
            && self.frontend.readiness().filter_interest().is_readable()
    }

    /// Whether the close waits until what is left for the client is written.
    ///
    /// Never for a client that is gone. A write to it would fail and end the
    /// wait, but there may be none: what the client's flow-control window holds
    /// back is not written, and nothing opens that window any more. The inner
    /// loop of `Mux::ready_inner` then found the same bytes pending until it
    /// reached `MAX_LOOP_ITERATIONS`.
    ///
    /// Never for a frontend that lingers either: its write side is shut, so
    /// what a stream still holds behind an error GOAWAY stays there. The drain
    /// decides alone when the session closes.
    fn delay_close_for_frontend_flush(&mut self, reason: &'static str) -> bool {
        if self.client_is_gone() || self.frontend.is_lingering() {
            return false;
        }
        let _ = self.frontend.initiate_close_notify();
        // LIFECYCLE §9 invariant 16: consult per-stream back-buffers in
        // addition to the connection-level pending-write predicate so
        // shutdown does not close while any open H2 stream still has
        // kawa bytes queued after a voluntary scheduler yield.
        if self
            .frontend
            .has_pending_write_including_streams(&self.context)
        {
            let readiness = self.frontend.readiness_mut();
            readiness.interest = Ready::WRITABLE | Ready::HUP | Ready::ERROR;
            readiness.signal_pending_write();
            debug!(
                "{} Mux delaying close on {}: {:?}",
                log_context!(self),
                reason,
                self.frontend
            );
            true
        } else {
            false
        }
    }

    /// Whether Sōzu holds output that only the client can release, by reading.
    ///
    /// The response queued in the stream of an H1 frontend counts:
    /// `Connection::has_pending_write` does not see it. That of an H2 stream
    /// does not: once the connection has nothing to flush, it waits for the
    /// client's WINDOW_UPDATE, and the stream idle timeout bounds that wait
    /// (`ConnectionH2::cancel_timed_out_streams`,
    /// `crates/proto/src/protocol/mux/h2.rs`).
    fn holds_output(&self) -> bool {
        self.frontend.has_pending_write()
            || (matches!(self.frontend, Connection::H1(_))
                && self
                    .context
                    .streams
                    .iter()
                    .any(|stream| stream.state.is_open() && !stream.back.is_completed()))
    }

    /// Whether the client stopped reading: Sōzu still holds output for it,
    /// and the kernel took none of it since the frontend's deadline was
    /// armed. Asked once that deadline has passed and the output has been
    /// offered again, so a client that reads too slowly to raise a WRITABLE
    /// edge is not taken for one that stopped.
    fn client_stopped_reading(&self) -> bool {
        let taken = self.frontend.bytes_sent();
        let (deadline, taken_when_armed) = self.timeouts.frontend_mark;
        debug_assert!(
            deadline.is_none_or(|deadline| deadline <= clock::now()),
            "the client still has time: the count is not the one of the deadline that passed"
        );
        debug_assert!(
            deadline.is_none() || taken.is_some() == taken_when_armed.is_some(),
            "a socket handler that counts what the kernel takes must always do"
        );
        self.holds_output() && taken.is_some() && taken == taken_when_armed
    }

    /// Bound the wait for a client that holds up its output, when no deadline
    /// does.
    ///
    /// Nothing else ends that wait: no write pass runs before the client
    /// reads, and the timeout of the backend defers to it
    /// ([`response_waits_on_client`]). Each read and write pass arms the
    /// deadline of an H1 client, but the end of its request clears it
    /// (`ConnectionH1::handle_read`, `crates/proto/src/protocol/mux/h1.rs`), since
    /// its backend usually owes the next byte. Not when the response came
    /// before that end: held up already, it would wait forever.
    fn bound_client_that_holds_output(&mut self) {
        if self.frontend.poll_timeout().is_none()
            && !self.frontend.readiness().event.is_writable()
            && self.holds_output()
        {
            self.frontend.arm_timeout(self.context.now);
        }
    }

    /// The inner loop of `Mux::ready_inner` reached `MAX_LOOP_ITERATIONS`.
    /// Count and log it, then tell the loop whether to wait for the client
    /// (`true`) or close the session (`false`).
    ///
    /// Output still queued for the client, in the connection or in an open
    /// stream's response buffer, is not dropped while the client drains it.
    /// An H1 frontend's `has_pending_write_including_streams` does not see
    /// its stream's buffer, so the open streams are probed here
    /// (sozu-proxy/sozu#1819). The session then waits for the frontend's next
    /// writable event, with the frontend timeout as the bound if none comes.
    ///
    /// Waiting stays bounded: reaching the limit again with no byte written
    /// to the client since the last time (`Context::client_bytes_out`)
    /// closes the session, so a loop that spins on every wake-up without
    /// progress costs at most two budgets.
    fn wait_for_client_at_loop_limit(&mut self) -> bool {
        incr!(names::http::INFINITE_LOOP_ERROR);
        #[cfg(test)]
        LOOP_LIMIT_HITS.with(|hits| hits.set(hits.get() + 1));
        let bytes_out = self.context.client_bytes_out;
        let progressed = self.context.loop_limit_bytes_out != Some(bytes_out);
        let output_queued = progressed
            && (self
                .frontend
                .has_pending_write_including_streams(&self.context)
                || self.context.streams.iter().any(|stream| {
                    stream.state.is_open()
                        && (!stream.back.out.is_empty() || !stream.back.blocks.is_empty())
                }));
        warn!(
            "{} Mux loop reached {} iterations, {}: frontend={:?} backends={:?}",
            log_context!(self),
            MAX_LOOP_ITERATIONS,
            if output_queued {
                "waiting for the client to drain the queued output"
            } else if progressed {
                "closing"
            } else {
                "closing: no byte reached the client since the last time"
            },
            self.frontend.readiness(),
            self.router
                .backends
                .iter()
                .map(|(token, backend)| (*token, backend.readiness().clone()))
                .collect::<Vec<_>>()
        );
        if output_queued {
            self.context.loop_limit_bytes_out = Some(bytes_out);
            let readiness = self.frontend.readiness_mut();
            readiness.interest.insert(Ready::WRITABLE);
            readiness.event.remove(Ready::WRITABLE);
            self.frontend.arm_timeout(self.context.now);
        }
        output_queued
    }

    /// Drive the frontend I/O path during shutdown, when the server is polling
    /// `shutting_down()` outside the normal epoll readiness loop.
    ///
    /// This is required for H2 graceful shutdown because a stream may still
    /// need one last readable pass to observe the peer's END_STREAM or one last
    /// writable pass to retire the stream, emit GOAWAY, or flush TLS records.
    ///
    /// An H2 frontend always gets that one writable pass. Further passes run
    /// only while the connection still has output queued AND the socket took
    /// the last write: the loop stops as soon as either is false. It must not
    /// wait for the WRITABLE *event* to clear, because the forced pass sets
    /// that bit itself (`signal_pending_write`) and `writable()` clears it only
    /// on `WouldBlock`. An idle draining session therefore never cleared it,
    /// and every `shut_down_sessions()` tick spun `MAX_LOOP_ITERATIONS` empty
    /// `writable()` calls per draining H2 session.
    ///
    /// The `101` of an upgrade is left alone. Its last byte begins a tunnel, which
    /// `Mux::ready` and a timer can hand over, and this pass cannot. The kernel
    /// refused that head to a client without room, so it announces the room.
    fn drive_frontend_shutdown_io(&mut self) -> SessionIsToBeClosed {
        let force_h2_read = matches!(self.frontend, Connection::H2(_));
        let force_h2_write = matches!(self.frontend, Connection::H2(_));
        let mut streams = self.context.streams.iter();
        if !force_h2_write && streams.any(|stream| holds_protocol_switch(&stream.back)) {
            return false;
        }
        let readiness = self.frontend.readiness().clone();
        if !force_h2_read
            && !force_h2_write
            && readiness.event.is_empty()
            && !self.frontend.has_pending_write()
        {
            return false;
        }

        // An H1 client may have sent its next request behind the one in
        // flight. It will never be served, but it is read: a close that
        // leaves input unread resets the connection, and the client loses the
        // end of its response.
        if force_h2_read || self.frontend.readiness().event.is_readable() {
            self.frontend
                .readiness_mut()
                .interest
                .insert(Ready::READABLE);
            match self
                .frontend
                .readable(&mut self.context, EndpointClient(&mut self.router))
            {
                MuxResult::Continue => {}
                MuxResult::CloseSession | MuxResult::Upgrade => return true,
            }
        }

        if !force_h2_write
            && !self.frontend.has_pending_write()
            && !self.frontend.readiness().event.is_writable()
        {
            return false;
        }

        let deadline = self.frontend.poll_timeout();
        let taken = self.frontend.bytes_sent();
        let mut iterations = 0;
        loop {
            self.frontend
                .readiness_mut()
                .interest
                .insert(Ready::WRITABLE);
            if force_h2_write {
                self.frontend.readiness_mut().signal_pending_write();
            }
            #[cfg(test)]
            SHUTDOWN_WRITABLE_PASSES.with(|passes| passes.set(passes.get() + 1));
            match self
                .frontend
                .writable(&mut self.context, EndpointClient(&mut self.router))
            {
                MuxResult::Continue => {}
                MuxResult::CloseSession | MuxResult::Upgrade => return true,
            }

            iterations += 1;
            if iterations >= MAX_LOOP_ITERATIONS
                || !self.frontend.has_pending_write()
                || !self.frontend.readiness().event.is_writable()
            {
                break;
            }
        }
        // `ConnectionH1::poll_write_target` arms the frontend timeout, and
        // `shut_down_sessions()` calls this on every tick: left there, the
        // deadline of a client that stopped reading would move at each of
        // them, never pass, and the worker would never stop. An H2
        // connection arms its own only for the bytes it moved.
        let moved = self.frontend.bytes_sent() != taken;
        if let Connection::H1(h1) = &mut self.frontend
            && !moved
            && h1.has_pending_write()
            && deadline.is_some()
        {
            h1.core.timeout_deadline = deadline;
        }
        false
    }
}

impl<
    Front: transport::Transport + std::fmt::Debug,
    L: ListenerHandler + L7ListenerHandler,
    Back: transport::Transport + std::fmt::Debug + 'static,
> SessionState<Back> for Mux<Front, L, Back>
{
    /// Thin wrapper over `Mux::ready_inner` whose only job is to run
    /// `Mux::reschedule` on the way out. `ready_inner` has a dozen `return`
    /// sites; arming the wheel at each of them by hand is precisely the
    /// discipline this refactor exists to remove.
    fn ready(
        &mut self,
        session: Rc<RefCell<dyn ProxySession>>,
        proxy: Rc<RefCell<dyn L7Proxy<Back>>>,
        metrics: &mut SessionMetrics,
    ) -> SessionResult {
        let result = self.ready_inner(session, Rc::clone(&proxy), metrics);
        self.apply_backend_deltas();
        if result == SessionResult::Continue {
            self.bound_client_that_holds_output();
            self.rest_backends(&proxy);
        }
        self.backend_registry.release_unused(&self.router.backends);
        self.reschedule();
        // The pass is over: slots it recycled give their buffers back now,
        // not when this connection next opens a stream, which may be never.
        self.release_idle_slots();
        result
    }

    fn update_readiness(&mut self, token: Token, events: Ready) {
        trace!("{} EVENTS: {:?} on {:?}", log_context!(self), events, token);
        self.context.debug.push(DebugEvent::EV(token, events));
        if token == self.frontend_token {
            self.frontend.readiness_mut().event |= events;
        } else if let Some(c) = self.router.backends.get_mut(&token) {
            c.readiness_mut().event |= events;
        }
    }

    /// Thin wrapper over `Mux::timeout_inner`: reschedule on the way out,
    /// then check the two properties carried over from `UdpManager`.
    fn timeout(&mut self, token: Token, metrics: &mut SessionMetrics) -> StateResult {
        let result = self.timeout_inner(token, metrics);
        self.apply_backend_deltas();
        self.backend_registry.release_unused(&self.router.backends);
        self.reschedule();
        // A timeout recycles streams too (the stream idle deadline, the
        // frontend timeout): same release as on the way out of `Mux::ready`.
        self.release_idle_slots();

        // Strict-advance guard, carried over from `UdpManager::handle_timeout`
        // (`crates/proto/src/protocol/udp/manager.rs`). After handling a firing at
        // `now`, the entry re-armed for the SAME token must be strictly in the
        // future. A deadline `<= now` makes the wheel re-deliver immediately
        // and the session spins — the canonical sans-io busy loop. The one
        // legitimate way to reach it is a configured timeout of zero, which is
        // an operator asking for exactly that.
        //
        // A lingering close is no such loop: its next firing closes the session. It
        // can begin here with its deadline already behind, when the client took that
        // long to make room for the `close_notify` (`Linger::Pending`).
        #[cfg(debug_assertions)]
        if token != self.frontend_token || !self.frontend.is_lingering() {
            let now = self.context.now;
            let (duration, container) = if token == self.frontend_token {
                (
                    Some(self.frontend.timeout_duration()),
                    Some(&self.timeouts.frontend),
                )
            } else {
                (
                    self.router
                        .backends
                        .get(&token)
                        .map(|b| b.timeout_duration()),
                    self.timeouts.backends.get(&token),
                )
            };
            if let Some(container) = container
                && let Some(next) = container.deadline()
                && duration.is_some_and(|d| !d.is_zero())
            {
                debug_assert!(
                    next > now,
                    "Mux::timeout must strictly advance past a firing on {token:?}: \
                     armed {next:?} <= fired_at {now:?} (busy-loop)"
                );
            }
        }

        result
    }

    fn cancel_timeouts(&mut self) {
        trace!("{} MuxState::cancel_timeouts", log_context!(self));
        self.frontend.clear_timeout();
        for backend in self.router.backends.values_mut() {
            backend.clear_timeout();
        }
        // Push the cleared deadlines onto the wheel in the same call: the
        // adapter's handles are the only thing holding real entries.
        self.reschedule();
    }

    fn print_state(&self, _context: &str) {
        // The trait-required `context: &str` parameter (protocol tag like
        // "HTTPS"/"HTTP" passed by callers) predates the unified
        // `log_context!(self)` envelope. The canonical `MUX` tag lives
        // inside `log_context!`, so we ignore the parameter here and emit
        // the bracketed Session(...) block instead, mirroring the second
        // `error!` in this function.
        error!(
            "{} Session(Mux) frontend: token: {:?}, readiness: {:?}",
            log_context!(self),
            self.frontend_token,
            self.frontend.readiness()
        );
        for (backend_token, backend) in &self.router.backends {
            error!(
                "{} Session(Mux) backend: token: {:?}, readiness: {:?}",
                log_context!(self),
                backend_token,
                backend.readiness()
            )
        }
    }

    fn close(&mut self, proxy: Rc<RefCell<dyn L7Proxy<Back>>>, _metrics: &mut SessionMetrics) {
        if self.context.debug.is_interesting() {
            warn!("{} {:?}", log_context!(self), self.context.debug.events);
        }
        debug!("{} MUX CLOSE", log_context!(self));
        trace!("{} FRONTEND: {:#?}", log_context!(self), self.frontend);
        trace!(
            "{} BACKENDS: {:#?}",
            log_context!(self),
            self.router.backends
        );

        self.log_and_recycle_open_streams();

        self.frontend
            .close(&mut self.context, EndpointClient(&mut self.router));

        // Release every wheel handle: the session is going away and
        // `TimeoutContainer::drop` cancels each entry. This replaces the
        // per-backend `timeout_container().cancel()` the loop below used to do
        // and additionally covers the frontend, which it never did. The
        // frontend's handle is a field rather than a map entry, so it is
        // replaced by an unarmed one, which is what a later `reschedule`
        // would have inserted in its place.
        self.timeouts.frontend = TimeoutContainer::new_empty(self.timeouts.frontend.duration());
        self.timeouts.backends.clear();

        // The others can serve the next client. Over HTTP/2, the pass that read the end of an
        // answer may be the one that closes this session, and did not see that nothing
        // comes behind.
        if !self.backend_registry.keeps_connections {
            for connection in self.router.backends.values_mut() {
                if connection.serves_nobody() {
                    idle_backends::hear_out(connection, &mut self.context);
                }
            }
        }
        self.rest_backends(&proxy);
        self.close_backend_connections(&proxy, None);

        // The session is going away, so this is the last chance to settle the
        // ledger against the worker's registry. Everything the frontend close
        // and the loop above decided is performed here.
        self.apply_backend_deltas();
    }

    /// Thin wrapper over `Mux::shutting_down_inner`: it drives frontend I/O
    /// and can change a core deadline, so it owes the wheel a reschedule on
    /// every exit.
    fn shutting_down(&mut self) -> SessionIsToBeClosed {
        self.backend_registry.keeps_connections = true;
        let result = self.shutting_down_inner();
        // The session closes now: nothing reads its client after this.
        if let (true, Connection::H1(h1)) = (result, &mut self.frontend) {
            h1.discard_unread_input();
        }
        self.apply_backend_deltas();
        self.backend_registry.release_unused(&self.router.backends);
        self.reschedule();
        result
    }

    /// A mux session is targeted when one of its backend connections,
    /// connecting or connected, is: an H2 frontend multiplexing several
    /// clusters is targeted by each of them. So is one that holds none any more, by the
    /// backend whose connection it gave back last: that one answered its last request.
    fn targets(&self, target: &crate::SessionTarget) -> bool {
        let holds_one =
            self.router
                .backends
                .iter()
                .any(|(_, connection)| match connection.position() {
                    Position::Client(cluster_id, backend, _) => {
                        target.matches(cluster_id, Some(&backend.backend_id), Some(backend.address))
                    }
                    Position::Server => false,
                });
        holds_one
            || self.router.backends.is_empty() && self.backend_registry.last_rested_matches(target)
    }

    /// Two buffers per stream slot, recycled ones included, and the one each
    /// HTTP/2 connection reads its frames into. An HTTP/2 client that opened
    /// no stream yet holds that one alone.
    fn pool_buffers(&self) -> usize {
        let h2_backends = self
            .router
            .backends
            .iter()
            .filter(|(_, backend)| matches!(backend, Connection::H2(_)))
            .count();
        2 * self.context.streams.len()
            + usize::from(matches!(self.frontend, Connection::H2(_)))
            + h2_backends
    }

    /// The two buffers of a new stream slot, unless the connection is HTTP/1,
    /// which keeps its only one, or has one to recycle; and the one of an
    /// HTTP/2 backend connection, unless the session had a connection to a backend
    /// before, which the next request most often goes to as well, over HTTP/1.1 for
    /// instance. One that goes elsewhere, or over HTTP/2, asks for its buffer when it
    /// finds none (`Context::dial_lacks_buffer`).
    ///
    /// None once the client is read to the end: only a request takes a buffer.
    /// A frontend that stops reading, for want of room in a stream or in its
    /// output, keeps its READABLE event.
    fn buffers_to_serve(&self, http2_backends: bool) -> usize {
        let dial_waits = self.context.dial_lacks_buffer;
        if !self.frontend.readiness().event.is_readable() {
            return usize::from(dial_waits);
        }
        let new_slot = matches!(self.frontend, Connection::H2(_))
            && !self
                .context
                .streams
                .iter()
                .any(|stream| stream.state == StreamState::Recycle);
        let new_backend = dial_waits || http2_backends && !self.had_backend();
        2 * usize::from(new_slot) + usize::from(new_backend)
    }
}

/// The bodies the `SessionState` wrappers above drive. They are inherent
/// methods rather than trait methods so the wrappers can own the one thing
/// every exit path needs: the [`Mux::reschedule`] that pushes the cores'
/// deadlines onto the timer wheel.
impl<
    Front: transport::Transport + std::fmt::Debug,
    L: ListenerHandler + L7ListenerHandler,
    Back: transport::Transport + std::fmt::Debug + 'static,
> Mux<Front, L, Back>
{
    /// Hand back the slots, and their pool buffers, that the pass just ended
    /// left recycled past what the session keeps: see
    /// `Context::release_idle_slots`. The connections are asked which slots
    /// they still name only when there is a slot to drop, so a pass that
    /// recycled nothing pays the two comparisons of `Context::has_idle_slots`.
    fn release_idle_slots(&mut self) {
        if !self.context.has_idle_slots() {
            return;
        }
        let named = (&self.router.backends)
            .into_iter()
            .map(|(_, backend)| backend.slots_named())
            .fold(self.frontend.slots_named(), usize::max);
        self.context.release_idle_slots(named);
        // Pair: every slot a connection names is still there.
        debug_assert!(
            self.context.streams.len() >= named,
            "a slot still named by a connection was released: {} slots left, {named} named",
            self.context.streams.len()
        );
    }

    /// Emit the access log of every stream still open with a request start,
    /// with the connection overhead shared among them, and recycle it.
    /// Called by `Mux::close` at teardown and by
    /// [`Self::release_streams_and_backends_for_error_linger`].
    fn log_and_recycle_open_streams(&mut self) {
        // Log active streams at session teardown for timeout diagnosis
        let active_count = self
            .context
            .streams
            .iter()
            .filter(|s| s.state.is_open() && s.metrics.start.is_some())
            .count();
        if active_count > 0 {
            debug!(
                "{} Session close with {} active stream(s)",
                log_context!(self),
                active_count
            );
            for (idx, stream) in self
                .context
                .streams
                .iter()
                .enumerate()
                .filter(|(_, s)| s.state.is_open() && s.metrics.start.is_some())
            {
                let elapsed = stream.metrics.service_time();
                debug!(
                    "{}   active stream[{}]: state={:?} service_time={:?} method={:?} path={:?} status={:?}",
                    log_context!(self),
                    idx,
                    stream.state,
                    elapsed,
                    stream.context.method,
                    stream.context.path,
                    stream.context.status,
                );
            }
            incr!(names::h2::CLOSE_WITH_ACTIVE_STREAMS);
        }

        // Distribute H2 connection-level overhead (control frames) across in-flight
        // streams so that access log bytes_in/bytes_out reflect actual wire cost.
        // Integer division may lose up to (active_count - 1) bytes, which is acceptable.
        let active_count = active_count.max(1);
        let (total_overhead_in, total_overhead_out) = self.frontend.overhead_bytes();
        let share_in = total_overhead_in / active_count;
        let share_out = total_overhead_out / active_count;

        // Generate access logs for in-flight streams on session teardown.
        // Skip streams that already had their access log emitted (metrics.start is
        // set to None by metrics.reset() after generate_access_log in the happy path).
        // Each connection's RTT is its one memoized sample (`memoized_rtt`):
        // asked for only for a stream that still owes a log, so the ordinary
        // close, where every stream has already been logged, reads nothing
        // (issue #1590), and a connection that logged before reads nothing
        // either.
        for stream in &mut self.context.streams {
            if stream.state.is_open() && stream.metrics.start.is_some() {
                let client_rtt = self.frontend.rtt();
                stream.metrics.bin += share_in;
                stream.metrics.bout += share_out;
                stream.metrics.service_stop();
                if stream.metrics.backend_stop.is_none() {
                    stream.metrics.backend_stop();
                }
                // Only mark as error if the stream had an actual protocol/processing failure
                // (kawa parse error, backend error). Normal timeouts, client disconnects,
                // and graceful connection closures are not errors.
                let is_error = stream.front.is_error() || stream.back.is_error();
                let server_rtt = stream
                    .linked_token()
                    .and_then(|token| self.router.backends.get(&token).and_then(Connection::rtt));
                for event in stream
                    .generate_access_log(
                        is_error,
                        Some("session close"),
                        self.context.listener.clone(),
                        client_rtt,
                        server_rtt,
                    )
                    .into_iter()
                    .flatten()
                {
                    crate::protocol::mux::h2::record_metric(event);
                }
                stream.recycle();
            }
        }
    }

    /// Shut down, deregister from the session slab and account for every
    /// backend connection (`StreamsEnded`, `ConnectionClosed`, the backend
    /// gauges), then clear the backend-stream reverse index. The connections
    /// stay in `router.backends`: at teardown they drop with the `Mux`.
    ///
    /// `except` names the one connection to leave alone: the one a WebSocket
    /// upgrade moves into its `Pipe`, which releases it itself
    /// (`Pipe::close`). Every other caller passes `None`.
    fn close_backend_connections(
        &mut self,
        proxy: &Rc<RefCell<dyn L7Proxy<Back>>>,
        except: Option<Token>,
    ) {
        for (token, client) in &mut self.router.backends {
            if except == Some(*token) {
                continue;
            }
            let proxy_borrow = proxy.borrow();
            let peer_closed = client.peer_closed();
            let socket = client.socket_handler_mut();
            // No `EPOLL_CTL_DEL`: the socket stays in `router.backends` until
            // this `Mux` drops with its session, before the event loop's next
            // `epoll_wait`, and its last close removes it from the epoll set —
            // the same invariant as the front socket in `HttpsSession::close`
            // (`crates/proto/src/https.rs`).
            // invariant: write-only shutdown — Shutdown::Both on a TLS frontend
            // discards the receive buffer and elicits TCP RST, truncating the
            // already-queued response. Canonical write-up: `HttpsSession::close`
            // (`crates/proto/src/https.rs`). Backend sockets follow the same discipline for symmetry.
            // Skipped once the backend has closed: see `shutdown_write`.
            if let Err(e) = shutdown_write(socket, peer_closed)
                && e.kind() != ErrorKind::NotConnected
            {
                error!(
                    "{} error shutting down back socket({:?}): {:?}",
                    log_context_lite!(self),
                    socket,
                    e
                );
            }
            if !proxy_borrow.remove_session(*token) {
                error!(
                    "{} session {:?} was already removed!",
                    log_context_lite!(self),
                    token
                );
            }

            match client.position() {
                Position::Client(cluster_id, backend, status) => {
                    // Session teardown iterates the backends map directly
                    // instead of routing through `Connection::close`, so it
                    // emits the same two accounting changes that path emits.
                    // Going through the ledger rather than mutating here is
                    // what lets the invariant-14 balance be read off one
                    // stream of deltas — see `Mux::apply_backend_deltas`.
                    let slot = backend.slot();
                    // A dial that has not completed charged nothing to
                    // `active_requests`: its streams are charged at the
                    // connect edge in `Mux::ready_inner`, so releasing them
                    // here would eat into the charges other sessions took on
                    // the same backend. The dead-backend sweep skips the
                    // release for a `Connecting` connection for the same
                    // reason.
                    if !matches!(status, BackendStatus::Connecting(_)) {
                        let count = self
                            .context
                            .backend_streams
                            .get(token)
                            .map_or(0, |ids| ids.len());
                        self.context.backend_deltas.push(BackendDelta {
                            slot,
                            change: BackendChange::StreamsEnded(count),
                        });
                    }
                    self.context.backend_deltas.push(BackendDelta {
                        slot,
                        change: BackendChange::ConnectionClosed,
                    });
                    connection::uncount_backend_connection(cluster_id, backend);
                    trace!(
                        "{} connection (session) closed: {:?}",
                        log_context_lite!(self),
                        backend
                    );
                }
                Position::Server => {
                    error!(
                        "{} close_backend called on Server position",
                        log_context_lite!(self)
                    );
                }
            }
        }
        // Clear the reverse index after all backends have charged their
        // `StreamsEnded` deltas (whose counts come from that index).
        self.context.backend_streams.clear();
    }

    /// Release every backend connection of a mux that a WebSocket upgrade is
    /// about to take apart, except `kept`, the one the upgrading stream is
    /// linked to.
    ///
    /// `Pipe::from_mux` (`crates/proto/src/protocol/pipe.rs`) consumes the `Mux`
    /// without ever running `Mux::close`, so the connections the session
    /// still pools for other clusters would drop with their reservation and
    /// their backend gauges held. The kept connection moves
    /// into the `Pipe` along with its `Backend` handle, and `Pipe::close`
    /// releases it, so releasing it here too would count it twice.
    ///
    /// The ledger is applied before returning, because the mux does not
    /// outlive the upgrade to apply it later.
    pub(crate) fn release_backend_connections_except(
        &mut self,
        kept: Option<Token>,
        proxy: &Rc<RefCell<dyn L7Proxy<Back>>>,
    ) {
        self.rest_backends(proxy);
        self.close_backend_connections(proxy, kept);
        self.apply_backend_deltas();
    }

    /// Whether this session has a connection to a backend, or gave one to the pool.
    fn had_backend(&self) -> bool {
        !self.router.backends.is_empty() || self.backend_registry.last_rested.is_some()
    }

    /// A backend connection of this session that waits for a request, which may be that
    /// of any other session: the next pass gives it back ([`Self::rest_backends`]).
    fn backend_at_rest(&self) -> Option<Token> {
        if self.backend_registry.keeps_connections {
            return None;
        }
        let mut backends = self.router.backends.iter();
        let at_rest = backends.find(|(_, backend)| backend.is_at_rest());
        at_rest.map(|(token, _)| *token)
    }

    /// Give the backend connections that this session is done with to the pool of the
    /// worker, where the next request to their backend finds them
    /// ([`IdleBackends::check_in`]). Those in use, and those that are tied to the client
    /// ([`Connection::is_at_rest`]), stay. A session that was ordered to end keeps them
    /// all: they close with it.
    ///
    /// A connection leaves with nothing of this session: neither a stream, nor a timer,
    /// nor a charge on its backend that is still to be applied.
    fn rest_backends(&mut self, proxy: &Rc<RefCell<dyn L7Proxy<Back>>>) {
        let mut next = self.backend_at_rest();
        if next.is_none() {
            return;
        }
        let Some(idle_backends) = proxy.borrow().idle_backends() else {
            self.backend_registry.keeps_connections = true;
            return;
        };
        self.apply_backend_deltas();
        while let Some(token) = next {
            debug_assert!(
                (self.context.backend_streams.get(&token)).is_none_or(|ids| ids.is_empty()),
                "{token:?} leaves a session that still has a stream on it"
            );
            self.context.backend_streams.remove(&token);
            // Dropping the handle cancels its entry in the wheel.
            drop(self.timeouts.backends.remove(&token));
            let position = self.router.backends.get(&token).map(Connection::position);
            let known = match position {
                Some(Position::Client(cluster_id, backend, _)) => {
                    let handle = self.backend_registry.handle(backend);
                    handle.map(|handle| (cluster_id, backend.slot(), Rc::clone(handle)))
                }
                Some(Position::Server) | None => None,
            };
            let Some((cluster_id, slot, handle)) = known else {
                debug_assert!(false, "{token:?} leads to a backend that nobody chose");
                self.router.backends.remove(&token);
                next = self.backend_at_rest();
                continue;
            };
            // A limit is one connection at least: the only one is never above it.
            let limit = match handle.borrow().active_connections {
                0 | 1 => None,
                _ => (self.backends.borrow()).connection_limit(cluster_id, &handle.borrow()),
            };
            self.backend_registry.last_rested = Some(slot);
            if let Some(connection) = self.router.backends.remove(&token) {
                let expires = self.context.now + self.router.configured_backend_timeout;
                IdleBackends::check_in(&idle_backends, &handle, limit, token, expires, connection);
            }
            next = self.backend_at_rest();
        }
        debug_assert!(
            self.backend_at_rest().is_none(),
            "each of them went to the pool"
        );
    }

    /// Release the streams and backends of an H2 frontend that lingers after
    /// a final GOAWAY carrying an error code, or one that an idle timeout sent
    /// (`ConnectionH2::goaway_before_idle_close`), in the pass that decides the
    /// linger rather than at its end, the order
    /// `ngx_http_v2_finalize_connection` follows. A linger still pending on
    /// its TLS `close_notify` counts as decided
    /// (`Connection::lingers_after_error_goaway`): the pass that queues the
    /// alert can end with the kernel refusing it and nothing re-armed, and
    /// then reach the `pending_links` pass with its streams still open.
    ///
    /// Such a GOAWAY can leave streams open (a flood, a protocol or flow
    /// control error, a SETTINGS timeout, or an idle client that never ended a
    /// request that has its answer), unlike the final GOAWAY of a drain, which
    /// waits for the stream table to empty. None of them will be
    /// answered, so their access logs are emitted now with the same outcome
    /// the immediate close gave them before (`session close`), the slots
    /// recycled, and the backend connections shut down, accounted for and
    /// dropped, closing their sockets. With every stream recycled, nothing
    /// can be re-linked: the `pending_links` pass of `Mux::ready_inner`
    /// skips any stream not in `StreamState::Link`, and no backend is left
    /// to report a failure that would queue one. The recycled slots keep
    /// their buffers until the `Mux` drops, at the latest when the linger's
    /// short deadline (`shared::ERROR_GOAWAY_LINGER_TIMEOUT`) closes it.
    ///
    /// Idempotent: a second call finds nothing open and no backend. A
    /// graceful linger is left alone: its stream table is already empty.
    fn release_streams_and_backends_for_error_linger(
        &mut self,
        proxy: &Rc<RefCell<dyn L7Proxy<Back>>>,
    ) {
        if !self.frontend.lingers_after_error_goaway() {
            return;
        }
        // Pre: the `metrics.start` filter below cannot skip a stream that
        // could reach a backend. Every entry into `StreamState::Link` arms
        // the start first (`SessionMetrics::service_start`) or re-links a
        // stream that was already linked, and no `SessionMetrics::reset`
        // leaves a stream in either state.
        debug_assert!(
            !self.context.streams.iter().any(|s| {
                matches!(s.state, StreamState::Link | StreamState::Linked(_))
                    && s.metrics.start.is_none()
            }),
            "a stream queued for or linked to a backend carries its request start"
        );
        let has_open_stream = self
            .context
            .streams
            .iter()
            .any(|s| s.state.is_open() && s.metrics.start.is_some());
        if !has_open_stream && self.router.backends.is_empty() {
            return;
        }
        debug!(
            "{} H2 brief linger behind a GOAWAY: releasing {} backend connection(s) and the open streams",
            log_context!(self),
            self.router.backends.len()
        );
        self.log_and_recycle_open_streams();
        self.close_backend_connections(proxy, None);
        let tokens: Vec<Token> = (&self.router.backends)
            .into_iter()
            .map(|(token, _)| *token)
            .collect();
        for token in tokens {
            // Dropping the connection closes its socket, which leaves the
            // epoll set with its last close (see `Mux::close`).
            drop(self.router.backends.remove(&token));
        }
        self.timeouts.backends.clear();
        debug_assert!(
            self.router.backends.is_empty() && self.context.backend_streams.is_empty(),
            "an error-GOAWAY linger holds no backend connection"
        );
        debug_assert!(
            !self
                .context
                .streams
                .iter()
                .any(|s| matches!(s.state, StreamState::Link | StreamState::Linked(_))),
            "an error-GOAWAY linger keeps no stream that could reach a backend"
        );
    }

    /// Fulfil a [`router::ConnectPlan::Dial`]: select a backend, then put the request of
    /// `stream_id` on the first of these that there is:
    ///
    /// 1. a connection that this session holds to that backend, and that takes one more
    ///    request (`own_connection`);
    /// 2. one at rest in the worker ([`IdleBackends::check_out`]);
    /// 3. a new one ([`Self::dial_backend`]), which alone raises what the backend has
    ///    open.
    ///
    /// A connection at rest may be dead, and the next one just as much, so a request that
    /// was lost on one goes on a new one: the second step is for its first attempt only,
    /// and the first one too over HTTP/1.1 ([`Stream::wants_new_connection`]), unless
    /// the backend may have no more.
    ///
    /// The backend comes first, so it is the one that the client's cookie names or that
    /// the policy of the cluster picks, whatever is open to the others. At its
    /// `max_connections`, a backend is picked as long as one of the two first steps can
    /// serve ([`BackendMap::select_for_request`]).
    ///
    /// `Context::dial_lacks_buffer` is set when an HTTP/2 connection needs a buffer to
    /// read into and there is none. Nothing was taken then, and the request can wait.
    ///
    /// Taken as free functions over `&mut` fields rather than `&mut self` so
    /// the caller can keep its `&mut self.context` binding across the call.
    #[allow(clippy::too_many_arguments)]
    fn connect_to_backend(
        router: &mut Router<Back>,
        backend_registry: &mut BackendRegistry,
        backends: &RefCell<BackendMap>,
        stream_id: GlobalStreamId,
        context: &mut Context<L>,
        session: &Rc<RefCell<dyn ProxySession>>,
        proxy: &Rc<RefCell<dyn L7Proxy<Back>>>,
        // Owned: moved into the new connection's `Position::Client`, a handle
        // on the stream's routed id rather than a copy of it (#1583).
        cluster_id: sozu_command::state::ClusterId,
        h2: bool,
        frontend_should_stick: bool,
    ) -> Result<(), BackendConnectionError> {
        // One `borrow_mut` of the worker's `BackendMap` for exactly the
        // selection, and no longer: nobody may hold it while a connection of
        // the pool moves.
        let selected = {
            let mut backends = backends.borrow_mut();
            let stream = &mut context.streams[stream_id];
            let mut selector = RegistrySelector {
                backends: &mut backends,
                registry: backend_registry,
                router,
                h2,
                now: context.now,
                exclude: &stream.tried_backends,
            };
            router.backend_from_request(
                &cluster_id,
                frontend_should_stick,
                &mut stream.context,
                &mut selector,
            )
        };
        let mut backend = match selected {
            Ok(backend) => backend,
            Err(error) => {
                // No connection was there for it: see `backend.pool.miss` below.
                incr!(names::backend::POOL_MISS);
                return Err(error);
            }
        };
        backend.set_metric_incarnation(
            context.streams[stream_id]
                .context
                .cluster_metrics_incarnation(),
        );
        backend_registry.bind_cluster(&backend, &cluster_id);
        let Some(handle) = backend_registry.handle(&backend).cloned() else {
            error!(
                "{} selected backend names a slot this session never minted: {:?}",
                log_module_context!(context.http_context(stream_id)),
                backend
            );
            return Err(BackendConnectionError::MaxSessionsMemory);
        };

        let own = own_connection(router, backend_registry, h2, &handle);
        let wants_new = context.streams[stream_id].wants_new_connection(h2);
        if let Some(token) = own.filter(|_| !wants_new) {
            return router.attach(stream_id, context, token);
        }

        // Taken before anything else: a connection without a buffer would be closed as
        // soon as it is read.
        let mut buffer = OneBuffer::default();
        if h2 {
            buffer.0 = context.buffers.checkout();
        }
        if h2 && buffer.0.is_none() {
            // The request may go elsewhere, once there is a buffer.
            let http_context = &mut context.streams[stream_id].context;
            http_context.backend_id = None;
            http_context.backend_address = None;
            context.dial_lacks_buffer = true;
            return Err(BackendConnectionError::MaxBuffers);
        }

        let idle_backends = proxy.borrow().idle_backends();
        let has_idle = handle.borrow().idle_connections > 0;
        if let Some(idle_backends) = idle_backends.filter(|_| has_idle) {
            if context.streams[stream_id].attempts == 1 {
                let link = SessionLink::new(router, context, backend.clone());
                let taken =
                    idle_backends
                        .borrow_mut()
                        .check_out(&handle, session, h2, &link, &mut buffer);
                if let Some((token, connection)) = taken {
                    router.backends.insert(token, connection);
                    return router.attach(stream_id, context, token);
                }
            }
            // A backend at its cap was picked for what it has at rest, and the request
            // takes none of that: one of them closes in favor of the new connection.
            let limit = backends
                .borrow()
                .connection_limit(&cluster_id, &handle.borrow());
            let room_for_one = limit.map(|limit| limit.saturating_sub(1));
            idle_backends.borrow_mut().settle(&handle, room_for_one);
        }
        // It may have no more, and was picked for the one that this session holds.
        if let Some(token) = own
            && !backends
                .borrow()
                .has_connection_room(&cluster_id, &handle.borrow())
        {
            return router.attach(stream_id, context, token);
        }
        // It was the last one, maybe, and the new connection asks for its own.
        drop(buffer);

        // No open connection serves this request. `backend.pool.hit`, its
        // counterpart (`Router::attach`), and this one give together the ratio of
        // the requests that saved a dial. Counted here rather than behind the
        // dial, so it includes those whose dial fails: `backend.pool.size` is never
        // bumped then.
        incr!(names::backend::POOL_MISS);
        backends
            .borrow()
            .reserve_chosen(&cluster_id, &handle)
            .map_err(BackendConnectionError::Backend)?;
        Self::dial_backend(
            router,
            backend_registry,
            stream_id,
            context,
            session,
            proxy,
            cluster_id,
            h2,
            backend,
        )
    }

    /// Dial `backend`, on which [`Self::connect_to_backend`] has just reserved a
    /// connection, build the connection, register it, and hand it to
    /// `Router::commit_dialed`.
    ///
    /// This is the embedder half of Question 6's split
    /// ([#1340](https://github.com/sozu-proxy/sozu/issues/1340)). Every step
    /// here reaches something the core has no business holding — a `connect(2)`,
    /// `setsockopt`, the session slab, the mio registry — and the order is the one
    /// `Router::plan_connect` used, unchanged.
    ///
    /// The one side-effect taken before the dial is that reservation
    /// (`active_connections += 1`, `BackendMap::reserve_chosen`), and this
    /// function releases it on every exit that returns `Err`: a failed `connect(2)`
    /// through `BackendChange::DialFailed`, which also records the backend's
    /// failure, and every later exit — all of [`Self::attach_dialed`]'s —
    /// through one `BackendChange::ConnectionClosed`, which records none,
    /// because there the backend did not fail (#1713).
    #[allow(clippy::too_many_arguments)]
    fn dial_backend(
        router: &mut Router<Back>,
        backend_registry: &BackendRegistry,
        stream_id: GlobalStreamId,
        context: &mut Context<L>,
        session: &Rc<RefCell<dyn ProxySession>>,
        proxy: &Rc<RefCell<dyn L7Proxy<Back>>>,
        cluster_id: sozu_command::state::ClusterId,
        h2: bool,
        backend: BackendId,
    ) -> Result<(), BackendConnectionError> {
        // The reservation is taken; the dial is ours (#1684). A `connect(2)`
        // that fails releases that reservation and records the failure through
        // the ledger, which the drain before the next selection applies — the
        // backend is then exactly where a failed `Backend::try_connect` used to
        // leave it.
        // A backend with a `unix_path` is dialed over that UNIX socket, and
        // TCP_NODELAY means nothing there. An id without a registry handle
        // (an embedder's own selector) names a TCP backend. Nobody holds a backend while
        // it dials (`Network::make_room_with`, `crates/proto/src/transport.rs`).
        let unix_path = (backend_registry.handle(&backend))
            .and_then(|handle| handle.borrow().unix_path.clone());
        let nodelay = unix_path.is_none();
        let dialed =
            (proxy.borrow()).dial(context.session_ulid, backend.address, unix_path.as_deref());
        let socket = match dialed {
            Ok(socket) => socket,
            Err(io_error) => {
                incr!(
                    names::backend::CONNECTIONS_ERROR,
                    Some(&cluster_id),
                    Some(&backend.backend_id),
                    backend.metric_incarnation()
                );
                context.backend_deltas.push(BackendDelta {
                    slot: backend.slot(),
                    change: BackendChange::DialFailed(context.now),
                });
                context.streams[stream_id]
                    .tried_backends
                    .push(backend.address);
                // The count the backend will hold once the delta is applied,
                // as `Backend::try_connect`'s error reported it.
                let failures = backend_registry
                    .handle(&backend)
                    .map_or(1, |handle| handle.borrow().failures + 1);
                return Err(BackendConnectionError::Backend(
                    BackendError::ConnectionFailures {
                        cluster_id: cluster_id.to_string(),
                        backend_address: backend.address,
                        failures,
                        error: io_error.to_string(),
                    },
                ));
            }
        };

        // Past the connect, the reservation belongs to the connection built
        // on `socket`. An exit that abandons it drops the connection
        // unregistered, and `Connection` has no `Drop` that would release
        // anything, so the release is taken here, once, for every such exit:
        // `Connection::new_h2_client` finding no buffer, a refused
        // `Connection::start_stream`, and the `register_socket` rollback
        // (#1713). It is `ConnectionClosed`, not `DialFailed`: each of those
        // is a local failure, and charging it to the backend's failure count
        // and backoff would steer traffic away from a healthy backend.
        let slot = backend.slot();
        let attached = Self::attach_dialed(
            router, stream_id, context, session, proxy, cluster_id, h2, backend, socket, nodelay,
        );
        if attached.is_err() {
            context.backend_deltas.push(BackendDelta {
                slot,
                change: BackendChange::ConnectionClosed,
            });
            debug_assert!(
                !matches!(context.streams[stream_id].state, StreamState::Linked(_)),
                "an abandoned dial must not have linked its stream"
            );
        }
        attached
    }

    /// Build, start and register the connection of a dial whose `connect(2)`
    /// succeeded, and hand it to `Router::commit_dialed`.
    ///
    /// SECURITY (CWE-400): every stateful side-effect (the
    /// `backend.connections` / `backend.pool.size` /
    /// `connections_per_backend` gauges, the slab session, the mio
    /// registration, the router-map entry, `stream.metrics.backend_start`) is
    /// deferred until AFTER both the `Connection` constructor and
    /// `start_stream` have succeeded. If either fails this returns `Err`
    /// without leaking a slab entry, an epoll registration, a gauge counter
    /// or a router-map entry. The `TcpStream` lives on the stack and is moved
    /// into the `Connection`; on failure the `Connection` — or the raw
    /// `TcpStream`, for the pool-exhaustion branch that drops inside
    /// `Connection::new_h2_client` — is dropped, closing the fd. No token is
    /// allocated before that point, so there is nothing to roll back. The
    /// backend's reservation is the caller's to release: every `Err` here
    /// drops the connection, and [`Self::dial_backend`] releases it once for
    /// all of them.
    #[allow(clippy::too_many_arguments)]
    fn attach_dialed(
        router: &mut Router<Back>,
        stream_id: GlobalStreamId,
        context: &mut Context<L>,
        session: &Rc<RefCell<dyn ProxySession>>,
        proxy: &Rc<RefCell<dyn L7Proxy<Back>>>,
        cluster_id: sozu_command::state::ClusterId,
        h2: bool,
        backend: BackendId,
        socket: Back,
        nodelay: bool,
    ) -> Result<(), BackendConnectionError> {
        if nodelay && let Err(e) = socket.set_nodelay(true) {
            error!(
                "{} error setting nodelay on back socket({:?}): {:?}",
                log_module_context!(context.http_context(stream_id)),
                socket,
                e
            );
        }

        let flood_config = context.listener.borrow().get_h2_flood_config();
        let connection_config = context.listener.borrow().get_h2_connection_config();
        let stream_idle_timeout = context.listener.borrow().get_h2_stream_idle_timeout();
        let stream_read_grace = context.listener.borrow().get_h2_stream_read_grace();
        let graceful_shutdown_deadline = context
            .listener
            .borrow()
            .get_h2_graceful_shutdown_deadline();
        let backend_id_for_gauge = Rc::clone(&backend.backend_id);
        let metric_incarnation = backend.metric_incarnation();
        let mut connection = if h2 {
            match Connection::new_h2_client(
                context.session_ulid,
                socket,
                cluster_id,
                backend,
                &mut *context.buffers,
                router.configured_connect_timeout,
                flood_config,
                connection_config,
                stream_idle_timeout,
                graceful_shutdown_deadline,
            ) {
                Some(mut connection) => {
                    if let Connection::H2(h2) = &mut connection {
                        h2.core.stream_read_grace = stream_read_grace;
                    }
                    connection
                }
                // Pool exhaustion: the socket was already dropped by
                // `new_h2_client` and no side-effect has been committed.
                None => return Err(BackendConnectionError::MaxBuffers),
            }
        } else {
            Connection::new_h1_client(
                context.session_ulid,
                socket,
                cluster_id,
                backend,
                router.configured_connect_timeout,
            )
        };

        // Check the backend can accept a new stream BEFORE committing any
        // registry state. `start_stream` records its `StreamsStarted` delta
        // only once the start has succeeded, so a refusal leaves the backend
        // accounting untouched rather than needing a rollback.
        if !connection.start_stream(stream_id, context) {
            error!(
                "{} Backend rejected stream start (max concurrent streams reached)",
                log_module_context!(context.http_context(stream_id))
            );
            // `connection` (socket + pending timeout deadline) drops here; no
            // wheel entry was ever armed for it.
            return Err(BackendConnectionError::MaxSessionsMemory);
        }

        // --- Happy path: commit side-effects in one atomic-ish block ---
        let stream = &mut context.streams[stream_id];
        stream.metrics.backend_start();
        stream.metrics.backend_id = stream.context.backend_id.clone();
        gauge_add!(names::backend::CONNECTIONS, 1);
        // `backend.pool.size` mirrors `backend.connections` exactly: one entry
        // per `Router::backends` token. The `-1` partner is
        // `connection::uncount_backend_connection`, for the graceful close, the
        // session teardown and a connection at rest, and `Pipe::close`
        // (`crates/proto/src/protocol/pipe.rs`) for the one connection a
        // WebSocket upgrade moves out of the map. Symmetric pairing with every
        // decrement site is the only defence against the gauge underflow
        // class of bug fixed by ff401b54 / aadb3fa4.
        gauge_add!(names::backend::POOL_SIZE, 1);
        // The cluster id moved into the connection; the stream's own copy,
        // stored by `Router::plan_connect`, names the same cluster.
        gauge_add!(
            names::backend::CONNECTIONS_PER_BACKEND,
            1,
            stream.context.cluster_id.as_deref(),
            Some(&backend_id_for_gauge),
            metric_incarnation
        );

        let token = proxy.borrow().add_session(session.clone());

        {
            if let Err(e) = proxy.borrow().register_socket(
                connection.socket_handler_mut(),
                token,
                Interest::READABLE | Interest::WRITABLE,
            ) {
                // SECURITY (CWE-400): treat mio registration failure as a hard
                // connect failure. Without this rollback the gauges
                // (`backend.connections`, `backend.pool.size`,
                // `connections_per_backend`) and the slab session leak until
                // the connect timeout fires. Under fd pressure
                // (EMFILE/ENFILE) this can occur in tight bursts and poison
                // capacity dashboards.
                error!(
                    "{} error registering back socket: {:?} — rolling back",
                    log_module_context!(context.http_context(stream_id)),
                    e
                );
                // Undo the gauge increments committed above.
                gauge_add!(names::backend::CONNECTIONS, -1);
                gauge_add!(names::backend::POOL_SIZE, -1);
                gauge_add!(
                    names::backend::CONNECTIONS_PER_BACKEND,
                    -1,
                    context.http_context(stream_id).cluster_id.as_deref(),
                    Some(&backend_id_for_gauge),
                    metric_incarnation
                );
                // Release the `active_requests` charge `start_stream` took.
                //
                // The comment this replaces claimed the drop released it "via
                // the regular session drop path
                // (`pre_close_client_bookkeeping`)". That was never true:
                // `Connection` has no `impl Drop`, so dropping it runs no
                // bookkeeping at all. It was harmless only because the charge
                // is guarded on `BackendStatus::Connected` and a
                // freshly-dialled connection is `Connecting`, so there was
                // nothing to release. Emitting the release explicitly, under
                // the same guard the charge uses, makes the pair hold however
                // the status is reached rather than by accident.
                connection.release_start_stream_charge(stream_id, context);
                proxy.borrow().remove_session(token);
                return Err(BackendConnectionError::MaxSessionsMemory);
            }
        }

        router.commit_dialed(stream_id, context, token, connection);
        Ok(())
    }

    /// Judge the HTTP/2 streams past their deadline, once the session has nothing to
    /// read or write (`ConnectionH2::judge_streams`), and answer whether that gave it work.
    ///
    /// A stream may be late for what a peer on the other side of the proxy sent in time,
    /// and the event of that socket may be later in the batch that woke this pass, or in
    /// the next one. So every connection that carries a stream is asked for a read first.
    fn judge_late_streams(&mut self) -> bool {
        let backends = self.router.backends.iter_mut();
        let late = std::iter::once(self.frontend.late_streams())
            .chain(backends.map(|(_, backend)| backend.late_streams()));
        match late.flatten().min() {
            None => return false,
            Some(LateStreams::AskTheOthers) => {
                self.frontend.ask_for_a_read();
                for (token, backend) in self.router.backends.iter_mut() {
                    let streams = self.context.backend_streams.get(token);
                    if streams.is_some_and(|streams| !streams.is_empty()) {
                        backend.ask_for_a_read();
                    }
                }
            }
            Some(LateStreams::Judge) => {
                if let Connection::H2(h2) = &mut self.frontend {
                    h2.cancel_late_streams(
                        &mut self.context,
                        &mut EndpointClient(&mut self.router),
                    );
                }
                for (_, backend) in self.router.backends.iter_mut() {
                    if let Connection::H2(h2) = backend {
                        h2.cancel_late_streams(
                            &mut self.context,
                            &mut EndpointServer(&mut self.frontend),
                        );
                    }
                }
            }
        }
        true
    }

    fn ready_inner(
        &mut self,
        session: Rc<RefCell<dyn ProxySession>>,
        proxy: Rc<RefCell<dyn L7Proxy<Back>>>,
        _metrics: &mut SessionMetrics,
    ) -> SessionResult {
        let mut counter = 0;
        // How far this call moved stream bytes, read at the loop budget:
        // a session that reaches `MAX_LOOP_ITERATIONS` while progressing
        // yields to the event loop instead of closing (sozu-proxy/sozu#1906).
        let bytes_moved_at_entry = self.context.stream_bytes_moved();
        self.context.loop_budget_yielded = false;
        self.timeouts.judged_streams = false;
        // Whether the worker made what room it could before this pass: for the
        // request that waited for a buffer, or for the first one of an HTTP/1.1
        // client (`Self::buffers_to_serve`). A request does not wait after that.
        let mut room_was_made = std::mem::take(&mut self.context.dial_lacks_buffer)
            || matches!(self.frontend, Connection::H1(_))
                && self.frontend.readiness().event.is_readable()
                && !self.had_backend();

        // A linger decided outside this function (a timeout, a soft stop)
        // releases at the next pass; see the call after the frontend write.
        self.release_streams_and_backends_for_error_linger(&proxy);

        if self.frontend.is_lingering() && self.frontend.readiness().event.is_hup() {
            // A lingering frontend reads to the client's EOF before it closes:
            // a close with its last bytes unread would still reset.
            self.frontend.readiness_mut().event.insert(Ready::READABLE);
        } else if self.frontend.readiness().event.is_hup() && self.frontend_exchange_in_flight() {
            // A half-closed client still gets the response to what it sent:
            // neither close nor queue `close_notify` while it is in flight.
            // What is already pending is flushed as a delayed close would.
            if self
                .frontend
                .has_pending_write_including_streams(&self.context)
            {
                self.frontend.readiness_mut().arm_writable();
            }
        } else if self.frontend.readiness().event.is_hup()
            && !self.delay_close_for_frontend_flush("frontend HUP")
        {
            debug!(
                "{} Mux closing on frontend HUP: {:?}",
                log_context!(self),
                self.frontend
            );
            return SessionResult::Close;
        }

        // What a timeout or a drain wrote to the client since the last pass left
        // room to a backend that waits for it.
        self.resume_backends();

        // Start service timers on all active streams after the HUP check.
        // This mirrors session-level service_start/service_stop in Http(s)Session::ready()
        // to measure only CPU processing time, excluding epoll wait between cycles.
        // A request that is logged already has no start any more. Its stream can
        // stay open, behind a linger, a `close_notify` or a reset that waits for
        // room, and a new start would have it logged again at the close.
        for stream in &mut self.context.streams {
            if stream.state.is_open() && stream.metrics.start.is_some() {
                stream.metrics.service_start();
            }
        }

        let start = clock::now();
        self.context
            .debug
            .push(DebugEvent::ReadyTimestamp(clock::unix_millis() as usize));
        trace!("{} {:?}", log_context!(self), start);
        // Set once the inner loop has spent its budget and waits for the
        // client. The outer loop then re-enters the inner one at most once
        // more, for a stream this sweep just linked (an open connection
        // is armed by a synthetic event no epoll edge repeats), and
        // that iteration stops at the spent budget without counting or
        // logging the same limit again.
        let mut budget_spent = false;
        let mut budget_extra_pass = false;
        loop {
            // The mux's clock sample for this pass. Everything time-based
            // below — flood and back-pressure windows, the SETTINGS-ACK
            // deadline, per-stream liveness and flow-control-stall deadlines
            // — reads `context.now` (mirrored into `ConnectionH2::now` at
            // each entry point) rather than reading the clock itself.
            //
            // Sampled per OUTER iteration so the inner loop DELIBERATELY
            // shares one instant: that is the property the snapshot exists
            // for — every frame processed in one inner sweep is weighed
            // against the same "now", so a burst cannot decay a rate window
            // out from under itself mid-sweep. It is not a bound on how long
            // the sweep may take: `MAX_LOOP_ITERATIONS` is a count, and a
            // count bounds iterations, not wall clock. `counter` is declared
            // above BOTH loops, so that budget is shared across every outer
            // iteration of one `ready()` call rather than reset per pass.
            // `start` above stays a separate sample so the trace reports the
            // true entry instant.
            self.context.now = clock::now();
            self.context.now_wall_ms = clock::unix_millis();
            self.context.debug.push(DebugEvent::LoopStart);
            loop {
                self.context.debug.push(DebugEvent::LoopIteration(counter));
                if self.frontend.readiness().filter_interest().is_readable() {
                    let res = {
                        let context = &mut self.context;
                        let res = self
                            .frontend
                            .readable(context, EndpointClient(&mut self.router));
                        context.debug.push(DebugEvent::SR(
                            self.frontend_token,
                            res,
                            self.frontend.readiness().clone(),
                        ));
                        res
                    };
                    match res {
                        MuxResult::Continue => {}
                        MuxResult::CloseSession => {
                            if !self.delay_close_for_frontend_flush("frontend readable") {
                                debug!(
                                    "{} Mux close from frontend readable: {:?}",
                                    log_context!(self),
                                    self.frontend
                                );
                                return SessionResult::Close;
                            }
                        }
                        MuxResult::Upgrade => return SessionResult::Upgrade,
                    }
                    // SETTINGS make room in the response that waits for the
                    // client. A backend that hung up reads on into it, or the
                    // check below would close it with the rest unread.
                    self.resume_backends();
                }

                let mut all_backends_readiness_are_empty = true;
                self.router.dead_backends.clear();
                let mut backend_close: Option<(&'static str, Token)> = None;
                for (token, client) in self.router.backends.iter_mut() {
                    // A WRITABLE on a connecting socket is not proof it
                    // connected: a dial that failed can surface as WRITABLE
                    // alone, its error in `SO_ERROR`, and sozu raises
                    // WRITABLE itself to flush queued output, as an HTTP/2
                    // backend's preface, while the dial is still in flight.
                    // Read the outcome before the WRITABLE arm below would
                    // mark the connection established: a failure takes the
                    // same connect-failure branch as a refused dial, a dial
                    // still in flight waits for the kernel's completion edge
                    // (sozu-proxy/sozu#1800).
                    if client.readiness().event.is_writable()
                        && matches!(
                            client.position(),
                            Position::Client(_, _, BackendStatus::Connecting(_))
                        )
                    {
                        match connect_outcome(client.socket_handler_mut()) {
                            ConnectOutcome::Connected => {}
                            ConnectOutcome::Pending => {
                                client.readiness_mut().event.remove(Ready::WRITABLE);
                            }
                            ConnectOutcome::Failed => {
                                client.readiness_mut().event.insert(Ready::ERROR);
                            }
                        }
                    }
                    // An idle keep-alive connection that received something
                    // is dead as well, whatever it received: bytes no request
                    // asked for (RFC 9112 §9.2), which would otherwise answer
                    // the next request written to it, or an EOF. Asked before
                    // the borrow below; `Connection::unsolicited_input`
                    // answers `Nothing`, with no system call, for every
                    // connection that has no input edge recorded and for
                    // every connection that carries a request. The pool of the
                    // worker asks the same of the connections that it holds
                    // (`IdleBackends::begin_turn`,
                    // `crates/proto/src/protocol/mux/idle_backends.rs`).
                    let unsolicited = client.unsolicited_input();
                    let answered_and_closed = answered_and_closed_while_connecting(client);
                    let readiness = client.readiness_mut();
                    if unsolicited == UnsolicitedInput::Closed {
                        // The probe read the EOF itself; record it the way a
                        // read that met it does, so `Connection::peer_closed`
                        // answers for this connection as for any other.
                        readiness.event.insert(Ready::HUP);
                    }
                    // Check the raw event for HUP/ERROR, not filter_interest():
                    // the event is what the poller reported, whatever the
                    // interest holds.
                    let dead = readiness.event.is_hup()
                        || readiness.event.is_error()
                        || unsolicited != UnsolicitedInput::Nothing;
                    // Read now, before the read and write passes below touch
                    // the event: a reset raises ERROR, which passive layer-4
                    // detection counts whatever the connection still owes.
                    let socket_error = readiness.event.is_error();
                    if dead {
                        trace!(
                            "{} Backend({:?}) -> {:?}",
                            log_context_lite!(self),
                            token,
                            readiness
                        );
                        readiness.event.remove(Ready::WRITABLE);
                        client.drop_output();
                    }

                    let writable = client.readiness().filter_interest().is_writable();
                    if writable || answered_and_closed {
                        let position = client.position_mut();
                        match position {
                            Position::Client(
                                cluster_id,
                                backend,
                                BackendStatus::Connecting(start),
                            ) => {
                                #[cfg(debug_assertions)]
                                self.context
                                    .debug
                                    .push(DebugEvent::CCS(*token, cluster_id.clone()));

                                // Health and latency are not invariant 14 and
                                // the load balancer READS `retry_policy`, so
                                // these three writes stay immediate, against
                                // the handle the slot resolves to. Only the
                                // `active_requests` charge below is a delta.
                                let Some(handle) = self.backend_registry.get(backend.slot()) else {
                                    error!(
                                        "{} connected backend names a slot this session never minted: {:?}",
                                        log_context_lite!(self),
                                        backend
                                    );
                                    continue;
                                };
                                let mut backend_borrow = handle.borrow_mut();
                                // Successful connection: resets the failure
                                // counter, and the passive count too under
                                // `observe = connect`.
                                backend_borrow.set_connection_time(
                                    clock::now().saturating_duration_since(*start),
                                    self.context.now,
                                );
                                let transition =
                                    backend_borrow.record_connect_success(self.context.now);
                                if let Some((_, what)) = transition.describe() {
                                    info!(
                                        "{} backend server {} at {} {}",
                                        log_context_lite!(self),
                                        backend.backend_id,
                                        backend.address,
                                        what
                                    );
                                    publish_passive_outcome(
                                        transition.into(),
                                        Some(cluster_id),
                                        &backend_borrow,
                                        Some(backend.metric_incarnation()),
                                    );
                                }
                                drop(backend_borrow);

                                // These streams linked while the connection
                                // was still `Connecting`, so
                                // `Connection::start_stream`'s `Connected`
                                // guard skipped their charge. This is where
                                // every first stream of a fresh dial is
                                // charged — which is why the ledger cannot be
                                // core-only and still balance.
                                let mut started = 0;
                                if let Some(ids) = self.context.backend_streams.get(token) {
                                    started = ids.len();
                                    for &stream_id in ids.iter() {
                                        self.context.streams[stream_id].metrics.backend_connected();
                                    }
                                }
                                if started > 0 {
                                    let slot = backend.slot();
                                    self.context.backend_deltas.push(BackendDelta {
                                        slot,
                                        change: BackendChange::StreamsStarted(started),
                                    });
                                }
                                trace!(
                                    "{} connection success: {:?}",
                                    log_context_lite!(self),
                                    backend
                                );
                                *position = Position::Client(
                                    std::mem::take(cluster_id),
                                    backend.clone(),
                                    BackendStatus::Connected,
                                );
                                client.set_timeout_duration(
                                    self.router.configured_backend_timeout,
                                    self.context.now,
                                );
                            }
                            Position::Client(..) => {}
                            Position::Server => {
                                error!(
                                    "{} backend connection cannot be in Server position",
                                    log_context_lite!(self)
                                );
                            }
                        }
                    }
                    if writable {
                        let res = {
                            let context = &mut self.context;
                            let res = client.writable(context, EndpointServer(&mut self.frontend));
                            context.debug.push(DebugEvent::CW(
                                *token,
                                res,
                                client.readiness().clone(),
                            ));
                            res
                        };
                        match res {
                            MuxResult::Continue => {}
                            MuxResult::Upgrade => {
                                error!(
                                    "{} only frontend connections can trigger Upgrade",
                                    log_context_lite!(self)
                                );
                            }
                            MuxResult::CloseSession => {
                                backend_close = Some(("backend writable", *token));
                                break;
                            }
                        }
                        // Cross-readiness: backend wrote → wake frontend reader
                        let context = &mut self.context;
                        self.frontend.try_resume_reading(context);
                    }

                    if client.readiness().filter_interest().is_readable() {
                        let res = {
                            let context = &mut self.context;
                            let res = client.readable(context, EndpointServer(&mut self.frontend));
                            context.debug.push(DebugEvent::CR(
                                *token,
                                res,
                                client.readiness().clone(),
                            ));
                            res
                        };
                        match res {
                            MuxResult::Continue => {}
                            MuxResult::Upgrade => {
                                error!(
                                    "{} only frontend connections can trigger Upgrade (readable)",
                                    log_context_lite!(self)
                                );
                            }
                            MuxResult::CloseSession => {
                                backend_close = Some(("backend readable", *token));
                                break;
                            }
                        }
                        // SETTINGS make room in the request that waits for this
                        // backend. Nothing is written to a backend that hung up,
                        // so the client reads on from here or not at all.
                        self.frontend.try_resume_reading(&self.context);
                    }

                    if dead
                        && !client.readiness().filter_interest().is_readable()
                        && !client.has_buffer_pressure(&self.context)
                    {
                        self.context
                            .debug
                            .push(DebugEvent::CH(*token, client.readiness().clone()));
                        trace!("{} Closing {:#?}", log_context_lite!(self), client);
                        match client.position() {
                            Position::Client(cluster_id, backend, BackendStatus::Connecting(_)) => {
                                // A dial that never completed charged nothing
                                // to `active_requests`, so this arm touches
                                // only the health counters — not the ledger.
                                let Some(handle) = self.backend_registry.get(backend.slot()) else {
                                    error!(
                                        "{} failed backend names a slot this session never minted: {:?}",
                                        log_context_lite!(self),
                                        backend
                                    );
                                    continue;
                                };
                                // The jitter comes from the worker's backend
                                // map, the one generator selection draws
                                // from; nothing else borrows the map here.
                                let outcome = handle.borrow_mut().record_connect_failure(
                                    self.context.now,
                                    self.backends.borrow_mut().rng(),
                                );
                                incr!(
                                    names::backend::CONNECTIONS_ERROR,
                                    Some(cluster_id),
                                    Some(&backend.backend_id),
                                    backend.metric_incarnation()
                                );
                                if let Some((_, what)) = outcome.transition.describe() {
                                    error!(
                                        "{} backend server {} at {} {}",
                                        log_context_lite!(self),
                                        backend.backend_id,
                                        backend.address,
                                        what
                                    );
                                }
                                publish_passive_outcome(
                                    outcome,
                                    Some(cluster_id),
                                    &handle.borrow(),
                                    Some(backend.metric_incarnation()),
                                );
                                // Every stream this dial carried failed to
                                // reach `backend`: a retry of any of them
                                // prefers another one (sozu-proxy/sozu#1800).
                                if let Some(ids) = self.context.backend_streams.get(token) {
                                    for &stream_id in ids.iter() {
                                        self.context.streams[stream_id]
                                            .tried_backends
                                            .push(backend.address);
                                    }
                                }
                                trace!(
                                    "{} connection fail: {:?}",
                                    log_context_lite!(self),
                                    backend
                                );
                            }
                            Position::Client(_, backend, _) => {
                                // Passive layer-4 detection: the connection
                                // died owing a response — a stream on it has
                                // not read its backend's last byte — or with
                                // a socket error (a reset raises ERROR).
                                // Queued before the `StreamsEnded` below, in
                                // the order it happened.
                                if backend.observes(Observation::ExchangeBroken) {
                                    let owes_response =
                                        self.context.backend_streams.get(token).is_some_and(
                                            |ids| {
                                                ids.iter().any(|&stream_id| {
                                                    let stream = &self.context.streams[stream_id];
                                                    !stream.back_received_end_of_stream
                                                        && !holds_whole_response(&stream.back)
                                                })
                                            },
                                        );
                                    if owes_response || socket_error {
                                        self.context.record_backend_delta(
                                            backend,
                                            BackendChange::Observed(
                                                Observation::ExchangeBroken,
                                                self.context.now,
                                            ),
                                        );
                                    }
                                }
                                // A backend that dies past `Connecting` still
                                // owes the charge every stream it carries
                                // took — the same `StreamsEnded(count)` the
                                // teardown path emits.
                                let count = self
                                    .context
                                    .backend_streams
                                    .get(token)
                                    .map_or(0, |ids| ids.len());
                                self.context.backend_deltas.push(BackendDelta {
                                    slot: backend.slot(),
                                    change: BackendChange::StreamsEnded(count),
                                });
                            }
                            Position::Server => {
                                error!(
                                    "{} dead backend cannot be in Server position",
                                    log_context_lite!(self)
                                );
                            }
                        }
                        client.close(&mut self.context, EndpointServer(&mut self.frontend));
                        self.router.dead_backends.push(*token);
                    }

                    if client.has_loop_work(&self.context) {
                        all_backends_readiness_are_empty = false;
                    }
                }
                // Remove dead backends from the map BEFORE handling
                // backend_close. client.close() already decremented
                // connections_per_backend / backend.connections gauges in
                // the loop above; if we return SessionResult::Close before
                // removing them, Mux::close() would decrement again
                // (double-decrement → gauge underflow).
                if !self.router.dead_backends.is_empty() {
                    for token in &self.router.dead_backends {
                        let proxy_borrow = proxy.borrow();
                        // The reverse-index entry `remove_backend_stream`
                        // kept for its capacity leaves with its connection.
                        // Only an emptied one: an entry still naming a stream
                        // is the drift the debug check at the end of this
                        // pass reports, and removing it here would hide it.
                        if self
                            .context
                            .backend_streams
                            .get(token)
                            .is_some_and(|ids| ids.is_empty())
                        {
                            self.context.backend_streams.remove(token);
                        }
                        if let Some(mut client) = self.router.backends.remove(token) {
                            // No explicit timer cancel: the token has left
                            // `router.backends`, so `Mux::reschedule` drops its
                            // handle on the way out of `ready` and
                            // `TimeoutContainer::drop` cancels the entry.
                            // No `EPOLL_CTL_DEL`: `client` drops at the end of
                            // this block, and closing its socket removes it from
                            // the epoll set — see `HttpsSession::close`
                            // (`crates/proto/src/https.rs`).
                            let peer_closed = client.peer_closed();
                            let socket = client.socket_handler_mut();
                            // invariant: write-only shutdown — Shutdown::Both on a TLS frontend
                            // discards the receive buffer and elicits TCP RST, truncating the
                            // already-queued response. Canonical write-up: `HttpsSession::close`
                            // (`crates/proto/src/https.rs`). Backend sockets follow the same discipline for symmetry.
                            // Skipped once the backend has closed: see `shutdown_write`.
                            if let Err(e) = shutdown_write(socket, peer_closed)
                                && e.kind() != ErrorKind::NotConnected
                            {
                                error!(
                                    "{} error shutting down back socket({:?}): {:?}",
                                    log_context!(self),
                                    socket,
                                    e
                                );
                            }
                        } else {
                            error!("{} session {:?} has no backend!", log_context!(self), token);
                        }
                        if !proxy_borrow.remove_session(*token) {
                            error!(
                                "{} session {:?} was already removed!",
                                log_context!(self),
                                token
                            );
                        }
                    }
                    trace!("{} FRONTEND: {:#?}", log_context!(self), self.frontend);
                    trace!(
                        "{} BACKENDS: {:#?}",
                        log_context!(self),
                        self.router.backends
                    );
                }
                if let Some((reason, token)) = backend_close {
                    if !self.delay_close_for_frontend_flush(reason) {
                        debug!(
                            "{} Mux close from {} token={:?}: frontend={:?}",
                            log_context!(self),
                            reason,
                            token,
                            self.frontend
                        );
                        return SessionResult::Close;
                    }
                    all_backends_readiness_are_empty = false;
                }

                if self.frontend.readiness().filter_interest().is_writable() {
                    let res = {
                        let context = &mut self.context;
                        let res = self
                            .frontend
                            .writable(context, EndpointClient(&mut self.router));
                        context.debug.push(DebugEvent::SW(
                            self.frontend_token,
                            res,
                            self.frontend.readiness().clone(),
                        ));
                        res
                    };
                    match res {
                        MuxResult::Continue => {}
                        MuxResult::CloseSession => {
                            if !self.delay_close_for_frontend_flush("frontend writable") {
                                debug!(
                                    "{} Mux close from frontend writable: {:?}",
                                    log_context!(self),
                                    self.frontend
                                );
                                return SessionResult::Close;
                            }
                        }
                        MuxResult::Upgrade => return SessionResult::Upgrade,
                    }
                    // The pass that decides an error-GOAWAY linger, pending
                    // on `close_notify` or already draining, releases its
                    // streams and backends before anything below can touch
                    // them, `pending_links` included.
                    self.release_streams_and_backends_for_error_linger(&proxy);
                    // Cross-readiness: the frontend write can hand work back to
                    // a backend — a parked one resumes once its peer drained
                    // buffer space, and forwarding an interim 1xx re-arms the
                    // backend read so the response bytes already buffered
                    // behind it get parsed (`ConnectionH1::handle_write`'s interim
                    // arms, `ConnectionH2::handle_1xx_reset`). The
                    // `all_backends_readiness_are_empty` flag was recorded
                    // before this write, so it is refreshed from every
                    // backend's readiness now: a stale `true` would exit the
                    // loop with a backend armed and no socket event left to
                    // bring it back.
                    if self.resume_backends() {
                        all_backends_readiness_are_empty = false;
                    }
                }

                // A connection whose backend left the configuration is never
                // reused (`Router::decide_after_gate`), nor given to the pool;
                // once it carries no stream it has nothing left to do, so drop
                // it rather than leave it idle until the session ends. The HUP
                // `force_disconnect` raises sends it through the dead-backend
                // sweep above on the next iteration, which releases its
                // connection on the backend and lets a `Closing` backend
                // reach `Closed`.
                for (token, backend) in self.router.backends.iter_mut() {
                    let retired = backend
                        .idle_pooled_backend()
                        .is_some_and(|id| self.backend_registry.is_retired(id))
                        && self
                            .context
                            .backend_streams
                            .get(token)
                            .is_none_or(|ids| ids.is_empty());
                    if retired {
                        debug!(
                            "{} closing idle backend connection {:?}: its backend was removed",
                            log_context_lite!(self),
                            token
                        );
                        backend.force_disconnect();
                        all_backends_readiness_are_empty = false;
                    }
                }

                // A frontend HUP is handled here as it is on entry: nothing
                // else in this loop acts on one. Once no output is left to
                // flush, this check closes the session, including after a
                // flush the entry check delayed the close for and the
                // writable arm above completed. A lingering frontend is left
                // to its drain: `H1Shell::start_linger` raises READABLE,
                // which `Mux::frontend_exchange_in_flight` counts as unread
                // input until the drain reads the client's EOF, so the
                // client's last bytes are never left unread to reset the
                // connection. While output is
                // pending, the HUP alone is not work this loop can progress:
                // it stops when the frontend has nothing to read or write,
                // and the next readiness event resumes the flush. Counting
                // the HUP as work spun the loop to `MAX_LOOP_ITERATIONS`
                // after every client hang-up. A HUP that comes from a
                // half-close leaves the exchange in flight to be served
                // (`Mux::frontend_exchange_in_flight`): the session closes
                // here once its response is complete. One that a deadline
                // closed ends here too, behind its last bytes.
                let end = if self.timeouts.is_over {
                    Some("timeout")
                } else if self.frontend.readiness().event.is_hup()
                    && !self.frontend_exchange_in_flight()
                {
                    Some("frontend HUP")
                } else {
                    None
                };
                if let Some(reason) = end
                    && !self
                        .frontend
                        .has_pending_write_including_streams(&self.context)
                    && !self.delay_close_for_frontend_flush(reason)
                {
                    debug!(
                        "{} Mux closing on {}: {:?}",
                        log_context!(self),
                        reason,
                        self.frontend
                    );
                    return SessionResult::Close;
                }
                self.make_room_in_abandoned_request();
                // Streams that ended since may have left it their buffers.
                if self.context.stream_lacks_buffers && !self.context.stream_waits_for_buffers() {
                    let readiness = self.frontend.readiness_mut();
                    readiness.interest.insert(Ready::READABLE);
                }
                let frontend_work = self.frontend.readiness().filter_interest();
                if !frontend_work.is_readable()
                    && !frontend_work.is_writable()
                    && !frontend_work.is_error()
                    && all_backends_readiness_are_empty
                    && !self.judge_late_streams()
                {
                    break;
                }

                counter += 1;
                if counter >= MAX_LOOP_ITERATIONS {
                    if budget_spent {
                        break;
                    }
                    // A call that moved at least a byte per budgeted
                    // iteration is a transfer whose peers
                    // keep up, not a spin. Closing it cut a fast download or
                    // upload at a random offset with a clean close
                    // (sozu-proxy/sozu#1906); running on would hold the
                    // single-threaded worker for the whole transfer. Leave
                    // every readiness bit as it is and yield:
                    // `Worker::resume_yielded_sessions` calls `ready` again
                    // after the next poll, which serves the other sessions
                    // first.
                    if progressed_through_loop_budget(
                        bytes_moved_at_entry,
                        self.context.stream_bytes_moved(),
                    ) {
                        incr!(names::http::MUX_LOOP_BUDGET_YIELD);
                        debug!(
                            "{} Mux loop reached {} iterations while progressing, yielding: frontend={:?}",
                            log_context!(self),
                            MAX_LOOP_ITERATIONS,
                            self.frontend.readiness()
                        );
                        self.context.loop_budget_yielded = true;
                        budget_spent = true;
                        break;
                    }
                    if self.wait_for_client_at_loop_limit() {
                        budget_spent = true;
                        break;
                    }
                    return SessionResult::Close;
                }
            }

            // The next request of a client can take the connection of the one before.
            if !self.context.pending_links.is_empty() {
                self.rest_backends(&proxy);
            }
            let context = &mut self.context;
            let mut dirty = false;
            // The requests behind one that waits for a buffer wait with it.
            while !context.dial_lacks_buffer
                && let Some(stream_id) = context.pending_links.pop_front()
            {
                let Some(stream) = context.streams.get(stream_id) else {
                    continue;
                };
                if stream.state != StreamState::Link {
                    continue;
                }
                // Before the first request triggers a stream Link, the frontend timeout is set
                // to a shorter request_timeout, here we switch to the longer nominal timeout.
                //
                // Only on a request's first link. A re-link — failover after a
                // failed dial, a stale-upstream replay — keeps the deadline armed
                // then, so `front_timeout` bounds the whole failover: re-arming it
                // on every attempt let a request spend `max_connection_attempts`
                // times `connect_timeout` before any answer. When it expires
                // during failover, the frontend-timeout branch of
                // `Mux::timeout_inner` answers as for any request still waiting on
                // a backend (sozu-proxy/sozu#1800).
                if stream.attempts == 0 {
                    self.frontend
                        .set_timeout_duration(self.configured_frontend_timeout, context.now);
                }
                let front_readiness = self.frontend.readiness_mut();
                dirty = true;
                // Settle the ledger before the ONLY reader of backend load
                // state on this path runs: the load balancer reached from
                // `Mux::dial_backend` below weighs `active_requests` and
                // `connection_time`. Draining here is what keeps a second
                // stream linking in the same pass seeing the first stream's
                // charge, exactly as it did when the charge was applied in
                // place. It is also what makes the view each selection reads
                // current: selection reserves `active_connections` itself
                // (`BackendMap::reserve_backend`), and a `connect(2)` that
                // failed in the previous iteration left a `DialFailed`
                // release on the ledger, applied here before the next
                // selection reads the counters (#1684).
                self.backend_registry
                    .apply_all(&mut context.backend_deltas, &self.backends);
                // Build the routing view once for this decision, from a single
                // `proxy.borrow()`. Holding one `Ref` for the call is what
                // gives every read inside it the same cluster map; the two
                // sites used to take separate borrows. A second immutable
                // borrow inside (`plan_connect`'s limit gate, and
                // `attach_dialed`'s `add_session` / `register_socket`) is fine
                // — nothing on this path borrows the proxy mutably.
                let proxy_ref = proxy.borrow();
                let backend_registry = &self.backend_registry;
                let retired = |backend: &BackendId| backend_registry.is_retired(backend);
                let backends = &self.backends;
                let draw_below = |total| backends.borrow_mut().draw_below(total);
                let max_connection_attempts = proxy_ref.sessions().borrow().max_connection_attempts;
                let view = router::RoutingView::new(proxy_ref.clusters(), proxy_ref.kind())
                    .with_backend_retired(&retired)
                    .with_draw(&draw_below)
                    .with_max_connection_attempts(max_connection_attempts);
                let linked = self
                    .router
                    .plan_connect(stream_id, context, &view)
                    .and_then(|step| match step {
                        router::ConnectStep::Decided(plan) => Ok(plan),
                        // The core resolved a cluster and paused: the
                        // per-(cluster, source-IP) gate is a consult AND a
                        // mutation of worker-global session state, so the core
                        // cannot perform it. Answer it here, then resume.
                        //
                        // The track must land BEFORE the decision resumes, not
                        // after: `cluster_ip_at_limit` is read by every other
                        // session on this worker and by `crates/proto/src/tcp.rs`'s own
                        // gate, so a stream admitted but not yet counted is a
                        // slot a concurrent stream can take twice.
                        router::ConnectStep::CheckIpLimit(resume) => {
                            // `plan_connect` stored the routed cluster before
                            // it paused; an unset one is refused, not gated
                            // against an empty key.
                            let Some(cluster_id) =
                                context.http_context(stream_id).cluster_id.as_ref()
                            else {
                                return Err(BackendConnectionError::MaxSessionsMemory);
                            };
                            let verdict = consult_ip_gate(
                                &proxy.borrow().sessions(),
                                self.frontend_token,
                                cluster_id,
                                &resume,
                            );
                            self.router
                                .plan_connect_resume(stream_id, context, &view, resume, verdict)
                        }
                    })
                    .and_then(|plan| match plan {
                        router::ConnectPlan::Attached => Ok(()),
                        router::ConnectPlan::Dial {
                            cluster_id,
                            h2,
                            frontend_should_stick,
                        } => Self::connect_to_backend(
                            &mut self.router,
                            &mut self.backend_registry,
                            &self.backends,
                            stream_id,
                            context,
                            &session,
                            &proxy,
                            cluster_id,
                            h2,
                            frontend_should_stick,
                        ),
                    });
                let lacks_buffer = std::mem::take(&mut context.dial_lacks_buffer);
                match linked {
                    Ok(_) => {
                        // The next request may wait for its own buffer.
                        room_was_made = false;
                        if let Connection::H2(h2) = &mut self.frontend
                            && h2.core.idle_covers_dials
                        {
                            // The router has just found the cluster, which
                            // may have its own budget of attempts.
                            let cluster = context.streams[stream_id].context.cluster_id.as_deref();
                            // `view` lends the registry that a dial changes.
                            let attempts =
                                router::RoutingView::new(proxy_ref.clusters(), proxy_ref.kind())
                                    .with_max_connection_attempts(max_connection_attempts)
                                    .max_connection_attempts(cluster);
                            let idle = default_idle_deadline(
                                self.router.configured_backend_timeout,
                                self.router.configured_connect_timeout,
                                attempts,
                                self.configured_frontend_timeout,
                            );
                            h2.core.set_idle_deadline(stream_id, idle);
                        }
                        let state = context.streams[stream_id].state;
                        context.debug.push(DebugEvent::CC(stream_id, state));
                    }
                    // The sessions of silent clients may hold the buffer that this
                    // request needs, and only the worker can close them: go back to
                    // it, once. No backend was dialled, so the attempt does not count.
                    Err(error) if lacks_buffer && !room_was_made => {
                        let stream = &mut context.streams[stream_id];
                        debug!(
                            "{} no buffer for a connection to the backend, waiting for the worker to make room",
                            log_module_context!(stream.context)
                        );
                        debug_assert_eq!(stream.state, StreamState::Link);
                        debug_assert!(stream.attempts > 0, "it was planned without an attempt");
                        stream.attempts -= 1;
                        context.pending_links.push_front(stream_id);
                        context.dial_lacks_buffer = true;
                        context.debug.push(DebugEvent::CCF(stream_id, error));
                    }
                    Err(error) => {
                        trace!("{} Connection error: {}", log_module_context!(), error);
                        let stream = &mut context.streams[stream_id];
                        // The registry this stream captured when its request
                        // arrived, not whatever the listener holds now.
                        let answers_rc = stream.answers.clone();
                        let answers = answers_rc.borrow();
                        use BackendConnectionError as BE;
                        match error {
                            BE::MaxConnectionRetries(_)
                            | BE::MaxSessionsMemory
                            | BE::MaxBuffers => {
                                warn!(
                                    "{} backend retry budget exhausted: {}",
                                    log_module_context!(stream.context),
                                    error
                                );
                                set_default_answer(stream, front_readiness, 503, &answers);
                            }
                            BE::Backend(BackendError::NoBackendForCluster(ref cluster_id)) => {
                                // A cluster that has backends, none of them
                                // selectable, is in an outage: its backends
                                // failed their health checks or the
                                // connections Sōzu opened to them. Or it is
                                // saturated, every backend at its
                                // `max_connections` (sozu-proxy/sozu#1984),
                                // which counts the same way for the H2 RST
                                // caps. A cluster with no backend at all is
                                // a routing miss.
                                stream.context.backends_unavailable = self
                                    .backends
                                    .borrow()
                                    .backends
                                    .get(cluster_id.as_str())
                                    .is_some_and(|list| !list.backends.is_empty());
                                set_default_answer(stream, front_readiness, 503, &answers);
                            }
                            BE::RetrieveClusterError(RetrieveClusterError::RetrieveFrontend(
                                ref err,
                            )) => {
                                // RFC 9110 §15.5.1: a malformed authority is a
                                // 400. A syntactically valid authority that
                                // simply has no matching frontend stays on the
                                // historical 404 path.
                                let code = match err {
                                    FrontendFromRequestError::HostParse { .. }
                                    | FrontendFromRequestError::InvalidCharsAfterHost(_)
                                    | FrontendFromRequestError::PathDivergence(_) => 400,
                                    FrontendFromRequestError::NoClusterFound(_) => 404,
                                };
                                set_default_answer(stream, front_readiness, code, &answers);
                            }
                            BE::RetrieveClusterError(RetrieveClusterError::UnauthorizedRoute) => {
                                set_default_answer(stream, front_readiness, 401, &answers);
                            }
                            BE::RetrieveClusterError(RetrieveClusterError::FrontendAnswer(
                                status,
                            )) => {
                                // The frontend's configured answer
                                // (sozu-proxy/sozu#1962), rendered from the
                                // listener's template for that status. The
                                // access log and the status metrics read it
                                // from `HttpContext::status`, set there.
                                set_default_answer(stream, front_readiness, status, &answers);
                            }
                            BE::RetrieveClusterError(
                                RetrieveClusterError::RewrittenPathRefused(_)
                                | RetrieveClusterError::RewrittenHostRefused(_),
                            ) => {
                                // RFC 9110 §15.5.1: the target the frontend's
                                // `rewrite_path`, or the authority its
                                // `rewrite_host`, built from this request is not
                                // one Sōzu forwards or redirects to. The
                                // http.rewritten_path_refused or
                                // http.rewritten_host_refused metric and the
                                // log line are emitted in `route_from_request`.
                                set_default_answer(stream, front_readiness, 400, &answers);
                            }
                            BE::RetrieveClusterError(RetrieveClusterError::SilentClose) => {
                                // No response byte (sozu-proxy/sozu#767): an
                                // H2 frontend resets this stream with
                                // RST_STREAM(CANCEL) while the connection's
                                // other streams continue; an H1 frontend
                                // closes the connection without writing.
                                // The RTT is sampled for this refusal only,
                                // as the access-log sites do (#1590).
                                let client_rtt = self.frontend.rtt();
                                for event in silent_close_answer(
                                    stream,
                                    self.frontend.readiness_mut(),
                                    context.listener.clone(),
                                    client_rtt,
                                )
                                .into_iter()
                                .flatten()
                                {
                                    crate::protocol::mux::h2::record_metric(event);
                                }
                            }
                            BE::RetrieveClusterError(
                                RetrieveClusterError::SniAuthorityMismatch { .. },
                            ) => {
                                // RFC 9110 §15.5.20: 421 Misdirected Request is the
                                // semantically correct status for an authority that
                                // does not belong to this TLS connection. The
                                // http.sni_authority_mismatch metric emitted in
                                // `route_from_request` remains the durable signal;
                                // the 421 body here is what a client sees and may
                                // retry on a fresh TLS connection with a matching SNI.
                                set_default_answer(stream, front_readiness, 421, &answers);
                            }
                            BE::RetrieveClusterError(RetrieveClusterError::HttpsRedirect) => {
                                // Use the redirect status stashed by `Router::route_from_request`
                                // (#1009). Falls back to 301 for the legacy
                                // `cluster.https_redirect = true` path that does
                                // not set the field.
                                let code = stream.context.redirect_status.unwrap_or(301);
                                set_default_answer(stream, front_readiness, code, &answers);
                            }

                            // `connect(2)` itself failed: the dial was refused
                            // before it could be registered. `Mux::dial_backend`
                            // recorded the failure and the address; like a dial
                            // refused later, the request goes to another
                            // backend while its attempts last, and
                            // `Router::plan_connect` answers 503 once they are
                            // spent (sozu-proxy/sozu#1800). The stream is still
                            // `Link`.
                            BE::Backend(BackendError::ConnectionFailures { ref error, .. }) => {
                                debug!(
                                    "{} backend connect failed, retrying: {}",
                                    log_module_context!(stream.context),
                                    error
                                );
                                debug_assert_eq!(stream.state, StreamState::Link);
                                context.pending_links.push_back(stream_id);
                            }
                            BE::Backend(ref e) => {
                                error!("{} backend connection error: {}", log_module_context!(), e);
                                set_default_answer(stream, front_readiness, 503, &answers);
                            }
                            BE::RetrieveClusterError(
                                RetrieveClusterError::NoMethod
                                | RetrieveClusterError::NoHost
                                | RetrieveClusterError::NoPath,
                            ) => {
                                // RFC 9110 §15.5.1: the router could not read
                                // the request's method, authority or path, so
                                // the request is malformed. Only an HTTP/2
                                // request gets here: the HPACK decoder accepts
                                // a `:path` or `:authority` that is not UTF-8,
                                // and `HttpContext::on_request_headers`
                                // (`crates/proto/src/protocol/kawa_h1/editor.rs`) leaves
                                // such a field unset. `ConnectionH1::handle_read`
                                // (`crates/proto/src/protocol/mux/h1.rs`) already
                                // answers 400 to an HTTP/1.1 request missing
                                // one of the three. The client sent it, so it
                                // is a 400 here too: a 503 let any client
                                // raise the proxy's 5xx count at will.
                                set_default_answer(stream, front_readiness, 400, &answers);
                            }
                            // TCP specific error
                            BE::NotFound(ref msg) => {
                                error!(
                                    "{} NotFound is TCP-specific, not reachable in mux: {:?}",
                                    log_module_context!(),
                                    msg
                                );
                                set_default_answer(stream, front_readiness, 503, &answers);
                            }
                            // Per-(cluster, source-IP) connection limit reached.
                            // Emit HTTP 429 with the resolved `Retry-After`. The
                            // value is computed in `Router::plan_connect` (where the
                            // SessionManager + cluster override are reachable)
                            // and stashed on the stream context just before the
                            // error is returned, so the answer engine can render
                            // (or elide) the header without re-deriving the
                            // resolution chain here.
                            BE::TooManyConnectionsPerIp { ref cluster_id } => {
                                debug!(
                                    "{} per-(cluster, source-IP) limit hit for cluster {:?}",
                                    log_module_context!(),
                                    cluster_id
                                );
                                let retry_after = stream.context.retry_after_seconds;
                                set_default_answer_with_retry_after(
                                    stream,
                                    front_readiness,
                                    429,
                                    &answers,
                                    retry_after,
                                );
                            }
                            // A stale-upstream replay whose preconditions no
                            // longer hold (sozu-proxy/sozu#1442). 502 is the
                            // answer this stream received before the replay
                            // existed, so refusing costs the client nothing it
                            // would not already have paid — and costs it far
                            // less than H1 wire bytes framed as an HTTP/2 DATA
                            // payload, or a second partial copy of the request
                            // trailing the first.
                            BE::ReplayRefused(reason) => {
                                warn!(
                                    "{} stale-upstream replay refused: {}",
                                    log_module_context!(stream.context),
                                    reason
                                );
                                set_default_answer(stream, front_readiness, 502, &answers);
                            }
                        }
                        context.debug.push(DebugEvent::CCF(stream_id, error));
                    }
                }
                // Every routing error arm sets a default answer, or for a
                // silent close an errored empty one, moving the stream out of
                // Link state, except a failed `connect(2)`, which re-queues it
                // above for another backend, and a missing buffer, the first time.
            }
            if !dirty || budget_extra_pass {
                break;
            }
            budget_extra_pass = budget_spent;
        }

        // Stop service timers before yielding to epoll, so idle wait time is excluded
        // from the service_time metric. For Close/Upgrade returns, close() handles cleanup.
        for stream in &mut self.context.streams {
            if stream.state.is_open() {
                stream.metrics.service_stop();
            }
        }

        #[cfg(debug_assertions)]
        {
            use std::collections::HashMap;

            // Verify backend_streams index matches actual stream states.
            let mut expected: HashMap<Token, Vec<GlobalStreamId>> = HashMap::new();
            for (id, stream) in self.context.streams.iter().enumerate() {
                if let StreamState::Linked(token) = stream.state {
                    expected.entry(token).or_default().push(id);
                }
            }
            // An emptied entry is capacity kept for the next link on the same
            // connection (#1583), not a link: it is left out of the count,
            // and it must name a connection the router still holds, which is
            // what keeps the index bounded by the live backends.
            for (token, ids) in self.context.backend_streams.iter() {
                assert!(
                    !ids.is_empty() || self.router.backends.contains_key(token),
                    "backend_streams keeps an emptied entry for {token:?}, \
                     which is not a live backend connection"
                );
            }
            assert_eq!(
                expected.len(),
                self.context
                    .backend_streams
                    .values()
                    .filter(|ids| !ids.is_empty())
                    .count(),
                "backend_streams index key count mismatch: expected={:?}, actual={:?}",
                expected,
                self.context.backend_streams
            );
            for (token, mut expected_ids) in expected {
                let mut actual_ids = self
                    .context
                    .backend_streams
                    .get(&token)
                    .map_or_else(Vec::new, |ids| ids.to_vec());
                expected_ids.sort();
                actual_ids.sort();
                assert_eq!(
                    expected_ids, actual_ids,
                    "backend_streams index mismatch for token {token:?}",
                );
            }
        }

        SessionResult::Continue
    }

    fn timeout_inner(&mut self, token: Token, _metrics: &mut SessionMetrics) -> StateResult {
        trace!("{} MuxState::timeout({:?})", log_context!(self), token);
        // `timeout` runs outside `ready()`, so it is its own sampling point.
        // `cancel_timed_out_streams` below reaps on this snapshot.
        self.context.now = clock::now();
        self.context.now_wall_ms = clock::unix_millis();
        // A client whose acknowledgement of the SETTINGS is overdue may have it in
        // the socket: `Self::needs_ready_pass` asks for a read, and the timer goes
        // on to the end of the time for it (`ConnectionH2::poll_timeout`). The idle
        // deadline stays as it is, due once the acknowledgement is there: clearing
        // it here would leave an idle client without a timer.
        if token == self.frontend_token
            && let Connection::H2(h2) = &mut self.frontend
            && h2.read_before_settings_ack_timeout(self.context.now)
        {
            self.timeouts.frontend.triggered();
            return StateResult::Continue;
        }
        // The read that the late streams of a client waited for did not end: they have had
        // their time, and the connection keeps its own deadline.
        if token == self.frontend_token
            && let Connection::H2(h2) = &mut self.frontend
            && h2.core.is_due_for_late_streams_only(self.context.now)
        {
            self.timeouts.frontend.triggered();
            h2.cancel_timed_out_streams(&mut self.context, &mut EndpointClient(&mut self.router));
            self.timeouts.judged_streams = true;
            return StateResult::Continue;
        }
        // Consume the wheel entry and re-validate it BEFORE the per-token
        // branches, so both of them share one gate. See
        // `Mux::consume_timer_entry`.
        if !self.consume_timer_entry(token) {
            trace!(
                "{} MuxState::timeout: early wheel delivery on {:?}, re-armed",
                log_context!(self),
                token
            );
            return StateResult::Continue;
        }
        let front_is_h2 = match self.frontend {
            Connection::H1(_) => false,
            Connection::H2(_) => true,
        };
        if self.frontend_token == token && self.frontend.is_lingering() {
            // The lingering close's deadline: stop draining and close.
            debug!(
                "{} Mux lingering close deadline reached: {:?}",
                log_context!(self),
                self.frontend
            );
            return StateResult::CloseSession;
        }
        let mut should_close = true;
        let mut should_write = false;
        // Set when this is the frontend's own timeout: a client that stopped
        // reading is closed by the shared tail below.
        let mut front_timed_out = false;
        // RFC 9113 §6.5: the frontend's timer also carries the deadline of
        // the SETTINGS acknowledgement (`ConnectionH2::poll_timeout`), which
        // the read and write passes only check when the client sends or
        // reads something. A client whose reads stay paused to the end of the
        // time above is answered GOAWAY(SETTINGS_TIMEOUT) here, by the flush below,
        // instead of the idle-timeout handling of its streams: the GOAWAY
        // ends the connection and every stream on it.
        let settings_ack_expired = if self.frontend_token == token
            && let Connection::H2(h2) = &mut self.frontend
        {
            h2.expire_settings_ack(self.context.now)
        } else {
            None
        };
        if let Some(result) = settings_ack_expired {
            // A GOAWAY that could not be serialised force-disconnects.
            if matches!(result, MuxResult::CloseSession) {
                return StateResult::CloseSession;
            }
            should_write = true;
        } else if self.frontend_token == token {
            front_timed_out = true;
            trace!(
                "{} MuxState::timeout_frontend({:#?})",
                log_context!(self),
                self.frontend
            );
            // The per-stream reaper (bidirectional-idle + outbound
            // flow-control-stall guards) normally runs only from `readable()`,
            // but a fully-silent peer never triggers a read event. Run it on the
            // connection-timeout path too so a window-stalled stream — a buffered
            // response the peer refuses to drain by holding its receive window
            // shut — is reaped and its MAX_CONCURRENT_STREAMS slot freed, instead
            // of lingering until the 30-minute zombie checker. The reaper queues
            // an RST_STREAM; because `has_pending_write()` does NOT
            // observe the `H2ControlTx` queue (it gates connection close, so a
            // queued RST must not read as "keep open"), set `should_write` via
            // the dedicated `has_pending_control_write()` probe so the reset is
            // actually flushed to the peer before the connection closes — without
            // it, a fully-silent peer's stalled stream is freed but the peer sees
            // only EOF, never the reset.
            if let Connection::H2(h2) = &mut self.frontend {
                h2.cancel_timed_out_streams(
                    &mut self.context,
                    &mut EndpointClient(&mut self.router),
                );
                if h2.core.has_pending_control_write() {
                    should_write = true;
                }
            }
            if self.frontend.has_pending_write() {
                should_write = true;
            }
            // Stream-specific on an H1 frontend only; see
            // `response_waits_on_client`.
            let front_pending_write = !front_is_h2 && self.frontend.has_pending_write();
            // Streams whose response waits on their backend, not on the
            // client: the frontend timeout leaves them linked, to their
            // backend's timeout (sozu-proxy/sozu#1906).
            let mut waiting_on_backend: Vec<GlobalStreamId> = Vec::new();
            // A head has `request_timeout`, the rest `front_timeout`.
            let front_timeout = self.configured_frontend_timeout;
            let (first_request, request_timeout) = match &self.frontend {
                Connection::H1(h1) => (h1.core.requests == 0, h1.core.request_timeout),
                Connection::H2(_) => (false, front_timeout),
            };
            let front_readiness = self.frontend.readiness_mut();
            for stream_id in 0..self.context.streams.len() {
                match self.context.streams[stream_id].state {
                    StreamState::Idle => {
                        // In h1 an Idle stream waits for a request, the first of the
                        // connection or a later one, so we can send a 408.
                        // In h2 an Idle stream doesn't necessarily hold a request yet,
                        // in most cases it was just reserved, so we can just ignore them.
                        if !front_is_h2 {
                            // Each stream answers out of the registry it
                            // captured when its request arrived; a listener
                            // reload since then belongs to the next one.
                            let answers_rc = self.context.streams[stream_id].answers.clone();
                            let answers = answers_rc.borrow();
                            let stream = &mut self.context.streams[stream_id];
                            stream.context.access_log_message = Some("client_timeout");
                            let elapsed = if first_request || !stream.front.storage.is_empty() {
                                request_timeout
                            } else {
                                front_timeout
                            };
                            set_default_answer_after(
                                stream,
                                front_readiness,
                                408,
                                &answers,
                                elapsed,
                            );
                            should_write = true;
                        }
                    }
                    StreamState::Link => {
                        // This is an unusual case, as we have both a complete request and no
                        // available backend yet. For now, we answer with 503.
                        // Not a timeout-driven outcome from the operator's
                        // perspective — leave access_log_message as None.
                        let answers_rc = self.context.streams[stream_id].answers.clone();
                        let answers = answers_rc.borrow();
                        let stream = &mut self.context.streams[stream_id];
                        set_default_answer(stream, front_readiness, 503, &answers);
                        should_write = true;
                    }
                    StreamState::Linked(back_token) => {
                        // The frontend timed out while a stream is linked to a backend.
                        // The backend timeout should handle this, but in case the backend
                        // is also stalled, send a 504 and terminate the stream. Not in the
                        // place of a whole response: that one waits for the client, which
                        // may still be taking the response before it.
                        let response = &self.context.streams[stream_id].back;
                        if !response.consumed && !holds_whole_response(response) {
                            // The backend still holds the request: end its
                            // stream before the answer replaces the response,
                            // as the backend-timeout branch below does for the
                            // same request. Answered first, the stream is
                            // `Unlinked` and the second pass below skips it,
                            // so an H1 backend kept naming the slot after the
                            // slot was recycled: its late answer was read into
                            // the request that reused the slot, or indexed
                            // past `Context::streams` once
                            // `Context::shrink_trailing_recycle` dropped it.
                            // Ended before the 504 is installed, the response
                            // is not terminated, so `ConnectionH1::end_stream`
                            // (`crates/proto/src/protocol/mux/h1.rs`) disconnects the
                            // connection instead of pooling it with a request
                            // in flight.
                            if let Some(backend) = self.router.backends.get_mut(&back_token) {
                                #[cfg(debug_assertions)]
                                debug_assert_h1_owns_stream(backend, stream_id);
                                backend.end_stream(stream_id, &mut self.context);
                            }
                            self.context.unlink_stream(stream_id);
                            let answers_rc = self.context.streams[stream_id].answers.clone();
                            let answers = answers_rc.borrow();
                            let stream = &mut self.context.streams[stream_id];
                            stream.context.access_log_message =
                                Some("client_timeout_during_response");
                            set_default_answer_after(
                                stream,
                                front_readiness,
                                504,
                                &answers,
                                front_timeout,
                            );
                            should_write = true;
                        } else if self.context.streams[stream_id].back.is_completed()
                            && (holds_whole_response(&self.context.streams[stream_id].back)
                                || self.context.streams[stream_id].back.is_error())
                        {
                            // Response fully proxied, stream can be closed.
                            // kawa's `is_completed` only says nothing is queued:
                            // without the whole/error half, a response still
                            // waiting on its backend, behind an interim head
                            // or not, took this arm and was cut, silently
                            // (sozu-proxy/sozu#1906).
                        } else if holds_whole_response(&self.context.streams[stream_id].back)
                            || self.context.streams[stream_id].back.is_error()
                        {
                            // Response is terminated/error but not fully written to frontend.
                            // Keep the session alive to flush the rest, for as long as the
                            // client takes some of it: an H1 frontend offers it again below.
                            // An H2 one with nothing to flush waits for a WINDOW_UPDATE.
                            should_close = false;
                            should_write |= !front_is_h2;
                        } else if !response_waits_on_client(
                            &self.context.streams[stream_id],
                            front_pending_write,
                        ) {
                            // The client has taken every byte so far: the
                            // response waits on its backend, whose own
                            // timeout bounds that wait. Cutting it here
                            // charged a slow backend to the client.
                            trace!(
                                "{} frontend timeout while stream {} waits on its backend, deferring to back_timeout",
                                log_module_context!(),
                                stream_id
                            );
                            waiting_on_backend.push(stream_id);
                            should_close = false;
                        } else {
                            // Partial response in progress — forcefully terminate.
                            // The backend is still sending it: end its stream
                            // first, for the reason given in the 504 arm above.
                            if let Some(backend) = self.router.backends.get_mut(&back_token) {
                                #[cfg(debug_assertions)]
                                debug_assert_h1_owns_stream(backend, stream_id);
                                backend.end_stream(stream_id, &mut self.context);
                            }
                            self.context.unlink_stream(stream_id);
                            let stream = &mut self.context.streams[stream_id];
                            stream.context.access_log_message =
                                Some("client_timeout_during_response");
                            forcefully_terminate_answer(
                                stream,
                                front_readiness,
                                H2Error::InternalError,
                            );
                            should_write = true;
                        }
                        // The arms that leave the stream `Linked` have its
                        // backend stream ended in the second pass below.
                    }
                    StreamState::Unlinked => {
                        // A stream Unlinked already has a response and its backend closed.
                        // In case it hasn't finished proxying we wait, on the terms of the
                        // whole response of a linked stream above. Otherwise it is a stream
                        // kept alive for a new request, which can be killed.
                        if !self.context.streams[stream_id].back.is_completed() {
                            should_close = false;
                            should_write |= !front_is_h2;
                        }
                    }
                    StreamState::Recycle => {
                        // A recycled stream is an h2 stream which doesn't hold a request anymore.
                        // We can ignore it.
                    }
                }
            }
            // Second pass: end streams that were linked to backends.
            // This is done separately to avoid borrow conflicts on context.streams.
            // The backend of a `101` stays: it is the other end of the tunnel that
            // starts once the client has that head.
            let linked_streams: Vec<(GlobalStreamId, Token)> = self
                .context
                .streams
                .iter()
                .enumerate()
                .filter_map(|(id, stream)| {
                    if let StreamState::Linked(back_token) = stream.state
                        && !waiting_on_backend.contains(&id)
                        && !holds_protocol_switch(&stream.back)
                    {
                        Some((id, back_token))
                    } else {
                        None
                    }
                })
                .collect();
            for (stream_id, back_token) in linked_streams {
                if let Some(backend) = self.router.backends.get_mut(&back_token) {
                    #[cfg(debug_assertions)]
                    debug_assert_h1_owns_stream(backend, stream_id);
                    backend.end_stream(stream_id, &mut self.context);
                }
            }
        } else if let Some(backend) = self.router.backends.get_mut(&token) {
            // Captured before the backend borrow so the re-arm below can reach
            // the pass's clock snapshot.
            let now = self.context.now;
            trace!(
                "{} MuxState::timeout_backend({:#?})",
                log_context_lite!(self),
                backend
            );
            // A dial still `Connecting` when its timer fires is the
            // `connect_timeout` armed by `Mux::dial_backend`: the backend
            // accepted nothing, so no byte of any request reached it. That is
            // a backend connect failure exactly like a refused dial, and it
            // takes the same path: flag the connection dead as the kernel
            // flags a refused one, and let `ready_inner`'s dead-backend branch
            // count the failure (`failures`, `retry_policy`, `backend.down`),
            // close the connection and re-queue its streams for another
            // backend through `end_stream_decision`'s `Reconnect`. Answering
            // 504 here left the failure uncounted, so the load balancer kept
            // choosing the dead backend (sozu-proxy/sozu#1800).
            //
            // The pass that does this runs right after this timeout:
            // `Mux::needs_ready_pass` reports the flag and `Worker::timeout`
            // calls `ready` on it (`ProxySession::needs_ready_pass`). Nothing
            // is re-armed for this backend: that pass removes it.
            if matches!(
                backend.position(),
                Position::Client(_, _, BackendStatus::Connecting(_))
            ) {
                debug!(
                    "{} backend connect timeout on {:?}, failing over",
                    log_context_lite!(self),
                    token
                );
                backend.readiness_mut().event.insert(Ready::ERROR);
                return StateResult::Continue;
            }
            // A backend's timer bounds the inactivity of the streams linked to
            // it, and the loop below is its whole handling: it answers or
            // reaps each of them. An H2 connection that this session keeps for
            // its client (`Position::keep_for_client`) has, once its last
            // stream ended, the deadline that the last byte of that stream
            // armed (`ConnectionH1` clears its own when the response terminates;
            // an H2 connection carries many streams and has no such edge), so
            // the deadline elapses with nothing linked. There is then nothing
            // to answer or reap, and the shared tail below, which closes the
            // session unless a stream asked to keep it, must not run: it would
            // close the session and cut every stream the other backends still
            // serve.
            //
            // `consume_timer_entry` has already cleared the elapsed deadline,
            // and `Mux::reschedule` cancels its wheel entry on the way out.
            // The idle connection stays without a timer, as an H1
            // keep-alive connection does, and the first write that moves a
            // stream's bytes on it arms the deadline again
            // (`ConnectionH2::handle_write` in `crates/proto/src/protocol/mux/h2.rs`).
            // The frontend timer is left alone, as for a deferral to the
            // client below: re-armed on every backend timeout, it would keep
            // an idle client from ever timing out.
            if self
                .context
                .backend_streams
                .get(&token)
                .is_none_or(|ids| ids.is_empty())
            {
                debug!(
                    "{} idle backend connection timeout on {:?}, no stream linked: session kept",
                    log_context_lite!(self),
                    token
                );
                return StateResult::Continue;
            }
            // Stream-specific on an H1 frontend only; see
            // `response_waits_on_client`.
            let front_pending_write = !front_is_h2 && self.frontend.has_pending_write();
            // Set when a stream's response waits on the client: the backend
            // timeout leaves it linked, to the frontend's timeout
            // (sozu-proxy/sozu#1906).
            let mut waiting_on_client = false;
            let back_timeout = self.router.configured_backend_timeout;
            let front_readiness = self.frontend.readiness_mut();
            let linked_ids: Vec<GlobalStreamId> = self
                .context
                .backend_streams
                .get(&token)
                .map_or_else(Vec::new, |ids| ids.to_vec());
            for stream_id in linked_ids {
                // This stream is linked to the backend that timedout
                // The backend's own response is whole, or failed: it owes
                // this stream nothing more.
                let settled = holds_whole_response(&self.context.streams[stream_id].back)
                    || self.context.streams[stream_id].back.is_error();
                let stream = &self.context.streams[stream_id];
                let waits_on_client = holds_bytes_behind_interim_head(&stream.back)
                    || (stream.back.consumed
                        && response_waits_on_client(stream, front_pending_write));
                if holds_protocol_switch(&stream.back) || (!settled && waits_on_client) {
                    // Sōzu holds response bytes the client has not taken, so
                    // it stopped reading this backend itself: the backend is
                    // not inactive, the client is slow. The frontend timeout
                    // bounds that; cutting here truncated a large download to
                    // a client that paused longer than `back_timeout`, and
                    // left nobody behind the `101` of an upgrade.
                    trace!(
                        "{} backend timeout while stream {} waits on the client, deferring to front_timeout",
                        log_module_context!(),
                        stream_id
                    );
                    waiting_on_client = true;
                    should_close = false;
                    continue;
                }
                // End the backend's stream while `Stream::back` still holds
                // what the backend sent, before an arm below replaces it with
                // an answer. `ConnectionH1::end_stream`
                // (`crates/proto/src/protocol/mux/h1.rs`) keeps the connection when
                // the response is terminated. Called after the 504 was
                // installed, it read the 504 as the backend's own whole
                // response and kept a connection whose request the backend
                // had not answered: the next request, of any client, was written
                // behind it and read its late answer.
                #[cfg(debug_assertions)]
                debug_assert_h1_owns_stream(backend, stream_id);
                backend.end_stream(stream_id, &mut self.context);
                debug_assert!(
                    settled
                        || !matches!(
                            backend.position(),
                            Position::Client(_, _, BackendStatus::KeepAlive)
                        ),
                    "backend {token:?} still owes stream {stream_id} an answer and was \
                     kept for the next request"
                );
                if settled {
                    trace!(
                        "{} Stream terminated or in error, do nothing, just wait a bit more",
                        log_module_context!()
                    );
                    // Nothing to do, simply wait for the remaining bytes to be proxied
                    if !self.context.streams[stream_id].back.is_completed() {
                        should_close = false;
                    }
                } else if !self.context.streams[stream_id].back.consumed {
                    // The response has not started yet
                    trace!(
                        "{} Stream still waiting for response, send 504",
                        log_module_context!()
                    );
                    self.context.unlink_stream(stream_id);
                    let answers_rc = self.context.streams[stream_id].answers.clone();
                    let answers = answers_rc.borrow();
                    let stream = &mut self.context.streams[stream_id];
                    stream.context.access_log_message = Some("backend_timeout");
                    set_default_answer_after(stream, front_readiness, 504, &answers, back_timeout);
                    should_write = true;
                } else {
                    trace!(
                        "{} Stream waiting for end of response, forcefully terminate it",
                        log_module_context!()
                    );
                    self.context.unlink_stream(stream_id);
                    let stream = &mut self.context.streams[stream_id];
                    stream.context.access_log_message = Some("backend_response_timeout");
                    forcefully_terminate_answer(stream, front_readiness, H2Error::InternalError);
                    should_write = true;
                }
            }
            // The client has every one of these responses whole, and was still
            // sending the requests. An HTTP/2 connection carries others: as
            // for the idle connection above, its own timer closes it.
            if front_is_h2 && should_close && !should_write {
                return StateResult::Continue;
            }
            // Re-arm the backend timeout if the session stays alive (draining streams).
            // Without this, the timeout is consumed and the session becomes immortal
            // until the zombie checker runs.
            //
            // The `!should_close` condition looks like a hole, and is not. On
            // `should_close`, control falls through to the shared tail below,
            // which can still return `Continue` — through the `should_write`
            // writable loop, or through `delay_close_for_frontend_flush` —
            // having re-armed only the FRONTEND container. That would be a
            // lost wakeup if this backend could still be carrying work with no
            // timer of its own. It cannot, and the chain is four links, all in
            // this file and `connection.rs`/`h1.rs`/`h2.rs`:
            //
            // 1. the loop above iterates `context.backend_streams[&token]` —
            //    every stream currently linked to this backend, and nothing
            //    else — and calls `Connection::end_stream` on every iteration
            //    that does not defer to the client (`waiting_on_client`),
            //    ahead of the if/else chain, so no arm can skip it;
            // 2. `ConnectionH2::end_stream` (`h2.rs`) starts with
            //    `context.unlink_stream(...)` unconditionally.
            //    `ConnectionH1::end_stream` (`h1.rs`) does NOT: it first guards
            //    `if self.stream != Some(stream) { error!(..); return; }` and
            //    that early return skips the unlink. The two are dispatched by
            //    `Connection::end_stream` in `connection.rs`;
            // 3. the H1 guard cannot reject a stream this loop passes it,
            //    because an H1 connection carries at most one linked stream and
            //    it is exactly `self.stream`. That holds because
            //    `self.stream = Some(..)` occurs only in
            //    `ConnectionH1::start_stream`, paired with
            //    `Context::link_stream`, and `self.stream = None` occurs only
            //    inside `end_stream` itself, after the unlink has run. So while
            //    `backend_streams[&token]` names a stream, `self.stream` names
            //    the same one — and `debug_assert_h1_owns_stream`, called
            //    just above every `end_stream` in this function, is the
            //    tripwire that fires if it ever stops being true;
            // 4. so by the time the tail runs, this backend has no linked
            //    stream left. The index-consistency `assert_eq!` at the end of
            //    `Mux::ready` pins the other direction (`backend_streams` is
            //    exactly the set of `StreamState::Linked` streams).
            //
            // `Context::unlink_stream` is the eviction point this path relies
            // on, not the only one in the module: `remove_backend_stream` also
            // has direct callers in `h1.rs` and `h2.rs`. Extra eviction can
            // only strengthen the conclusion, but the premise is "this loop
            // evicts", not "nothing else can".
            //
            // Work attached to this backend AFTERWARDS does not depend on
            // this site either, and since the adapter landed it no longer even
            // depends on the connection doing I/O: a kept backend stays in
            // `router.backends`, so `Mux::reschedule` keeps its handle armed at
            // whatever deadline the core holds, every pass. (`arm_timeout()` at
            // the top of `ConnectionH1::{readable,writable}` and in
            // `ConnectionH2::{handle_write,handle_headers_frame}` pushes that
            // deadline out on the first pass that moves a stream's bytes — not
            // on every pass, LIFECYCLE §9 invariant 9 — but nothing hangs on
            // it.) That is what covers `Router::attach`
            // never arming a timeout, unlike the fresh-dial
            // branch. The early return above drops an idle H2
            // connection's elapsed deadline without re-arming it, so a stream
            // linked to that connection afterwards has no backend timer until
            // the first pass that moves its bytes arms one.
            //
            // The assertion below is the cheap tripwire for link 3: if the
            // impossible becomes possible (a new arm that skips `end_stream`,
            // or an `end_stream` that stops unlinking), it fires here rather
            // than as an immortal backend in production.
            #[cfg(debug_assertions)]
            debug_assert!(
                waiting_on_client
                    || self
                        .context
                        .backend_streams
                        .get(&token)
                        .is_none_or(|ids| ids.is_empty()),
                "backend {token:?} still holds linked streams {:?} after its \
                 timeout reaped them: on the should_close path nothing re-arms \
                 its container, so those streams would have no backend timer",
                self.context.backend_streams.get(&token),
            );
            if !should_close {
                backend.arm_timeout(now);
            }
            // A deferral must not reach the shared tail, which re-arms the
            // FRONTEND timer: re-armed on every backend timeout, a client that
            // stopped reading would never time out at all.
            if waiting_on_client && !should_write {
                return StateResult::Continue;
            }
        } else {
            // Session received a timeout for an unknown token, ignore it
            return StateResult::Continue;
        }
        // RFC 9113 §6.8: an HTTP/2 client hears that its time is over, and which
        // of its requests sozu may have acted on.
        if front_timed_out && should_close && !should_write && !self.client_is_gone() {
            should_write = self.frontend.goaway_before_idle_close(&self.context);
        }
        if should_write {
            // Drain as much pending data as possible before closing.
            // A single writable() call is insufficient for large responses —
            // the TLS buffer may need multiple flushes. Without this loop,
            // the session is killed with unflushed TLS data, causing the
            // client to receive a truncated TLS record ("decode error").
            //
            // The constant 16 is empirical: it papers over a missing
            // invariant-15 hop in the H2 mux state machine where the
            // writable readiness signal is not always re-armed after a
            // partial flush. Long-term plan: reach invariant-15 closure
            // and remove this loop. See `crates/proto/src/protocol/mux/LIFECYCLE.md`.
            let mut result = StateResult::Continue;
            for _ in 0..16 {
                result = match self
                    .frontend
                    .writable(&mut self.context, EndpointClient(&mut self.router))
                {
                    MuxResult::Continue => StateResult::Continue,
                    MuxResult::Upgrade => StateResult::Upgrade,
                    MuxResult::CloseSession => StateResult::CloseSession,
                };
                if result != StateResult::Continue
                    || !self.frontend.readiness_mut().interest.is_writable()
                {
                    break;
                }
            }
            // The client took nothing for a whole `front_timeout`, nor from the
            // attempts just made: waiting longer would only hand it another
            // `front_timeout`, for as long as it keeps the connection open.
            if result == StateResult::Continue && front_timed_out && self.client_stopped_reading() {
                debug!(
                    "{} Mux timeout closing a client that stopped reading: {:?}",
                    log_context!(self),
                    self.frontend
                );
                self.frontend.socket_handler_mut().discard_pending();
                return StateResult::CloseSession;
            }
            // Re-arm the frontend timeout so the session doesn't become immortal.
            // The writable call may have partially flushed the response — we need
            // the timeout to fire again if the flush stalls.
            if result == StateResult::Continue {
                self.frontend.arm_timeout(self.context.now);
            }
            return result;
        }
        if should_close {
            if self.delay_close_for_frontend_flush("timeout") {
                debug!(
                    "{} Mux timeout delaying close for frontend flush: token={:?}, frontend={:?}",
                    log_context!(self),
                    token,
                    self.frontend
                );
                self.timeouts.is_over = true;
                self.frontend.arm_timeout(self.context.now);
                return StateResult::Continue;
            }
            if front_is_h2 {
                debug!(
                    "{} Mux timeout returning CloseSession: token={:?}, frontend={:?}",
                    log_context!(self),
                    token,
                    self.frontend
                );
                for (idx, stream) in self.context.streams.iter().enumerate() {
                    if stream.state != StreamState::Recycle {
                        debug!(
                            "{}   timeout stream[{}]: state={:?}, front_phase={:?}, back_phase={:?}, front_completed={}, back_completed={}",
                            log_context!(self),
                            idx,
                            stream.state,
                            stream.front.parsing_phase,
                            stream.back.parsing_phase,
                            stream.front.is_completed(),
                            stream.back.is_completed()
                        );
                    }
                }
            }
            StateResult::CloseSession
        } else {
            // Re-arm the frontend timeout. Without this, the timeout is consumed
            // by triggered() and the session stays alive indefinitely until the
            // zombie checker runs (default: 30 minutes).
            self.frontend.arm_timeout(self.context.now);
            StateResult::Continue
        }
    }

    /// What a soft stop finds an HTTP/1.1 client doing. The next response that
    /// starts is the last one of the connection, and announces it with
    /// `Connection: close` (`HttpContext::closing`). A response whose head was
    /// read already cannot say so: the connection outlives it, for one more.
    ///
    /// It moves no byte and no deadline: the event loop serves the session as
    /// before. An HTTP/2 client has its GOAWAY instead.
    pub(crate) fn announce_last_exchange(&mut self) -> Http1Exchange {
        let Connection::H1(h1) = &mut self.frontend else {
            return Http1Exchange::Other;
        };
        let stream = h1
            .core
            .stream
            .and_then(|id| self.context.streams.get_mut(id));
        let Some(stream) = stream.filter(|_| !h1.core.is_lingering()) else {
            return Http1Exchange::Other;
        };
        h1.core.closes_after_next = true;
        let exchange = match stream.state {
            StreamState::Idle => {
                stream.context.close_after_grace();
                Http1Exchange::Awaited
            }
            StreamState::Unlinked if stream.is_quiesced() => Http1Exchange::Other,
            StreamState::Link | StreamState::Linked(_) | StreamState::Unlinked => {
                Http1Exchange::UnderWay
            }
            StreamState::Recycle => Http1Exchange::Other,
        };
        let awaits_response = matches!(stream.state, StreamState::Link | StreamState::Linked(_));
        let head_is_to_come = matches!(
            stream.back.parsing_phase,
            kawa::ParsingPhase::StatusLine
                | kawa::ParsingPhase::Headers
                | kawa::ParsingPhase::Cookies { .. }
        );
        if awaits_response && head_is_to_come {
            stream.context.close_after_grace();
        }
        // POST: the client of a stream that waits for a request will be told,
        // and it alone is said to have none.
        debug_assert!(
            stream.context.closing || stream.state != StreamState::Idle,
            "the next answer must announce the close"
        );
        debug_assert_eq!(
            stream.state == StreamState::Idle,
            exchange == Http1Exchange::Awaited
        );
        exchange
    }

    /// Whether [`Self::announce_last_exchange`] found or left the client of this
    /// connection between two requests, and it still is.
    pub(crate) fn is_kept_idle(&self) -> bool {
        let Connection::H1(h1) = &self.frontend else {
            return false;
        };
        let stream = h1.core.stream.and_then(|id| self.context.streams.get(id));
        h1.core.closes_after_next
            && !h1.core.is_lingering()
            && stream.is_some_and(|stream| stream.state == StreamState::Idle)
    }

    fn shutting_down_inner(&mut self) -> SessionIsToBeClosed {
        // `shut_down_sessions()` drives this outside `ready()`, so it is its
        // own sampling point, and it is load-bearing rather than belt-and-braces.
        // The chain is: this line refreshes `context.now`;
        // `drive_frontend_shutdown_io` below always reaches `readable()` for an
        // H2 frontend (`force_h2_read` is unconditionally true, so the
        // early return above it cannot fire), and `readable` mirrors
        // `context.now` into `ConnectionH2::now`; the forced-close check that
        // follows then reads a fresh snapshot. Drop this line and a silent
        // draining session propagates the snapshot of its last `ready()` pass
        // forever, so the graceful-shutdown budget never expires. Pinned by
        // `shutting_down_refreshes_the_snapshot_so_the_drain_budget_expires`.
        let now = clock::now();
        self.context.now = now;
        self.context.now_wall_ms = clock::unix_millis();
        // RFC 9113 §6.8: initiate graceful shutdown with double-GOAWAY pattern.
        // Only send the initial GOAWAY once. The final GOAWAY (with the real
        // last_stream_id) is handled by finalize_write() when all streams drain.
        // Calling graceful_goaway() again would send the final GOAWAY
        // prematurely and force-disconnect before in-flight streams complete.
        if !self.frontend.is_draining() {
            match self.frontend.graceful_goaway(now) {
                MuxResult::CloseSession => return true,
                MuxResult::Continue => {
                    // graceful_goaway() queued a GOAWAY frame. Flush it directly
                    // since the event loop uses edge-triggered epoll and won't
                    // deliver a new WRITABLE event for an already-writable socket.
                    self.frontend.flush_output_buffer();
                }
                _ => {}
            }
        } else {
            trace!(
                "{} shutting_down: already draining, skipping duplicate GOAWAY",
                log_context!(self)
            );
            // A peer GOAWAY drains without arming the graceful-shutdown
            // budget, which only `graceful_goaway` arms: arm it here, once,
            // so the forced-close check below still bounds this session.
            self.frontend.arm_graceful_shutdown_deadline(now);
            // shut_down_sessions() runs outside ready(), so retry flushing any
            // previously-buffered GOAWAY/TLS records on each pass.
            self.frontend.flush_output_buffer();
        }
        if self.drive_frontend_shutdown_io() {
            return true;
        }
        // Forced-close deadline: once the H2 listener's
        // `h2_graceful_shutdown_deadline_seconds` budget has elapsed from
        // the moment `graceful_goaway` armed `drain.started_at`, stop
        // waiting for streams and tear the session down. `drive_frontend_
        // shutdown_io` above already had a chance to flush any pending
        // TLS/GOAWAY records; this branch accepts that some bytes may be
        // lost in exchange for honoring the operator-configured SLA.
        // Listeners that disable the knob (`= 0` → `None`) short-circuit
        // the check inside `graceful_shutdown_deadline_elapsed`.
        //
        // RFC 9113 §6.8: the close is still preceded by the final GOAWAY, so
        // the peer learns which streams were processed; the advisory one at
        // `2^31-1` says nothing about it (sozu-proxy/sozu#1647). It is flushed
        // once, best effort, like the advisory GOAWAY above.
        if self.frontend.graceful_shutdown_deadline_elapsed() {
            debug!(
                "{} Mux shutting_down: graceful-shutdown deadline elapsed, forcing close",
                log_context!(self)
            );
            // A lingering connection already sent its final GOAWAY and shut
            // its write side down: the operator's budget closes it as is.
            if !self.frontend.is_lingering() {
                let _ = self.frontend.goaway_before_forced_close(&self.context);
                self.frontend.flush_output_buffer();
            }
            return true;
        }
        if self.frontend.is_lingering() {
            // Bounded by its own deadline (`request_timeout` from the
            // linger's start), which the timer enforces. For H2 also by the
            // graceful-shutdown budget just above, once that budget is armed:
            // `graceful_goaway` arms it when this soft stop sends the first
            // GOAWAY, and the lingering passes keep the connection's clock
            // fresh so it can elapse. A drain the client's own GOAWAY started
            // never armed it, so such a linger runs to its own deadline.
            //
            // An HTTP/1.1 client whose request came whole has nothing more to
            // send but requests that nobody will serve. Those that came are
            // read before the close, and a drain waits for no other.
            let mut streams = self.context.streams.iter();
            return matches!(self.frontend, Connection::H1(_))
                && streams.all(|stream| stream.front.is_terminated());
        }
        // The write pass keeps a stream whose response is complete until the
        // client ends its request. A drain does not wait for that.
        if self.frontend.is_draining() {
            self.frontend
                .refuse_the_rest_of_answered_requests(&self.context.streams);
        }
        // An H2 request that has not reached a backend yet still holds the
        // session, bounded by the forced-close deadline above: a field block
        // still arriving (its stream is `StreamState::Idle`), and a
        // complete one awaiting `Mux::ready`'s link pass (`StreamState::Link`),
        // which is where a CONTINUATION read by `drive_frontend_shutdown_io`
        // leaves it. Closing on either loses a request the advisory GOAWAY
        // invited, and skips the final GOAWAY `ConnectionH2::finalize_write`
        // sends once the stream is done (sozu-proxy/sozu#1647). So does closing
        // in the middle of a frame that is dropped: that GOAWAY comes behind it.
        // Over HTTP/1.1, a request in `StreamState::Link` waits for a buffer
        // (`Context::dial_lacks_buffer`), and has its answer on the next turn.
        let front_is_h2 = matches!(self.frontend, Connection::H2(_));
        let mut can_stop =
            !self.frontend.peer_header_block_in_progress() && !self.frontend.is_discarding();
        for stream in &mut self.context.streams {
            match stream.state {
                StreamState::Link | StreamState::Linked(_) => {
                    // An HTTP/1.1 response still to come announces the close
                    // (`Connection: close`, in `HttpContext::on_response_headers`
                    // of `crates/proto/src/protocol/kawa_h1/editor.rs`), and the
                    // frontend closes once it is sent instead of waiting for
                    // the next pass. HTTP/2 announces it with the GOAWAY.
                    if !front_is_h2 {
                        stream.context.closing = true;
                    }
                    can_stop = false;
                }
                StreamState::Unlinked => {
                    if stream.is_quiesced() {
                        continue;
                    }
                    stream.context.closing = true;
                    can_stop = false;
                }
                _ => {}
            }
        }
        if self.frontend.has_pending_write() || self.frontend.has_pending_control_write() {
            return false;
        }
        if can_stop {
            let active_h2_streams = self
                .context
                .streams
                .iter()
                .enumerate()
                .filter(|(_, s)| {
                    if s.state == StreamState::Recycle {
                        return false;
                    }
                    if s.state == StreamState::Unlinked && s.is_quiesced() {
                        return false;
                    }
                    true
                })
                .collect::<Vec<_>>();
            if matches!(self.frontend, Connection::H2(_)) && !active_h2_streams.is_empty() {
                debug!(
                    "{} Mux shutting_down returning true with active H2 streams: {:?}",
                    log_context!(self),
                    self.frontend
                );
                for (idx, stream) in active_h2_streams {
                    debug!(
                        "{}   shutdown stream[{}]: state={:?}, front_phase={:?}, back_phase={:?}, front_completed={}, back_completed={}",
                        log_context!(self),
                        idx,
                        stream.state,
                        stream.front.parsing_phase,
                        stream.back.parsing_phase,
                        stream.front.is_completed(),
                        stream.back.is_completed()
                    );
                }
            }
        }
        can_stop
    }
}

/// The embedder's [`router::BackendSelector`]: the worker's backend set and
/// this session's registry, lent together for one selection.
///
/// It is the one place a registry handle becomes an opaque [`BackendId`]: the
/// backend is chosen by the `BackendMap`, named by the session's table, and the core
/// never sees the `Rc`. Every `Position::Client` built from it holds the id, never the
/// handle.
struct RegistrySelector<'a, Back: transport::Transport> {
    backends: &'a mut BackendMap,
    registry: &'a mut BackendRegistry,
    /// The connections of this session: a backend at its `max_connections` can still
    /// take a request on one of them.
    router: &'a Router<Back>,
    /// Whether the cluster speaks HTTP/2.
    h2: bool,
    /// The pass's clock sample, [`Context::now`]: selection judges backoff
    /// windows and connection-time decay against it rather than reading a
    /// clock (#1684).
    now: Instant,
    /// The backends the stream being linked already failed to connect to,
    /// [`Stream::tried_backends`]: selection prefers any other one
    /// (sozu-proxy/sozu#1800).
    exclude: &'a [std::net::SocketAddr],
}

/// The connection that this session holds to `backend`, and that takes one more request
/// now ([`Router::open_connection`]). Not one that was dialled before `backend` moved.
fn own_connection<Back: transport::Transport + Debug>(
    router: &Router<Back>,
    registry: &BackendRegistry,
    h2: bool,
    backend: &Rc<RefCell<Backend>>,
) -> Option<Token> {
    if router.backends.is_empty() {
        return None;
    }
    let slot = registry.slot_of(backend)?;
    router.open_connection(h2, |_, held| {
        held.slot() == slot && !registry.is_retired(held)
    })
}

impl<Back: transport::Transport + Debug> router::BackendSelector for RegistrySelector<'_, Back> {
    fn select(
        &mut self,
        cluster_id: &str,
        affinity: router::Affinity<'_>,
        key: Option<u64>,
    ) -> Result<router::SelectedBackend, BackendError> {
        let cookie = match affinity {
            router::Affinity::Sticky(cookie) => cookie,
            router::Affinity::Unpinned => None,
        };
        let registry = &*self.registry;
        let has_stream_room = |backend: &Rc<RefCell<Backend>>| {
            own_connection(self.router, registry, self.h2, backend).is_some()
        };
        let handle = self.backends.select_for_request(
            cluster_id,
            cookie,
            key,
            self.now,
            self.exclude,
            &has_stream_room,
        )?;
        let sticky_session = match affinity {
            router::Affinity::Sticky(_) => Some(handle.borrow().sticky_cookie().to_owned()),
            router::Affinity::Unpinned => None,
        };
        let mut backend = self.registry.id_for(&handle);
        // The cluster's `observe`, as the backend applies it now: what the
        // core records on this connection for passive detection.
        backend.observe = handle.borrow().passive_detection().observe;
        // The id names the handle the map just chose, not a copy of it.
        debug_assert!(
            self.registry
                .get(backend.slot())
                .is_some_and(|known| Rc::ptr_eq(known, &handle)),
            "the minted id must resolve to the very backend that was chosen"
        );
        Ok(router::SelectedBackend {
            backend,
            sticky_session,
        })
    }
}

/// Minimal listener + `Mux` scaffolding shared by the `mod.rs` and `h2.rs`
/// test modules. Lives here rather than in either test module because
/// `Context<L>` is generic over the listener and both need the same `L`.
#[cfg(test)]
pub(crate) mod test_support {
    use std::{
        cell::RefCell,
        collections::BTreeMap,
        net::{SocketAddr, TcpListener as StdTcpListener},
        rc::Rc,
    };

    use sozu_command::logging::CachedTags;

    use super::*;
    use crate::{
        FrontendFromRequestError, L7ListenerHandler, ListenerHandler, Protocol,
        over_mio::Mux,
        protocol::http::{answers::HttpAnswers, parser::Method},
        router::RouteResult,
        socket::SocketHandler,
    };

    /// Implements exactly the nine required methods of `ListenerHandler` +
    /// `L7ListenerHandler`; every other knob keeps its trait default.
    pub(crate) struct TestListener {
        address: SocketAddr,
        answers: Rc<RefCell<HttpAnswers>>,
        sticky_name: String,
        elide_x_real_ip: bool,
    }

    pub(crate) const TEST_STICKY_NAME: &str = "SOZUBALANCEID";

    impl TestListener {
        pub(crate) fn new() -> Self {
            Self {
                address: "127.0.0.1:1".parse().expect("test address must parse"),
                answers: test_answers(),
                sticky_name: TEST_STICKY_NAME.to_owned(),
                elide_x_real_ip: false,
            }
        }

        /// Stand in for an operator listener reload: change the per-request
        /// knobs and publish a brand-new answer registry under a new `Rc`,
        /// exactly as `HttpListener::update_config` does. Returns the newly
        /// published registry.
        ///
        /// The registry must be *published*, not edited: a test that mutated
        /// the existing one in place would prove nothing about the per-stream
        /// capture, because both streams would still be holding the same
        /// object.
        pub(crate) fn reload(
            &mut self,
            sticky_name: &str,
            elide_x_real_ip: bool,
        ) -> Rc<RefCell<HttpAnswers>> {
            self.sticky_name = sticky_name.to_owned();
            self.elide_x_real_ip = elide_x_real_ip;
            self.answers = test_answers();
            self.answers.clone()
        }
    }

    /// A fresh, empty answer registry — what a test `Stream` renders from
    /// when the test is not about templates.
    pub(crate) fn test_answers() -> Rc<RefCell<HttpAnswers>> {
        Rc::new(RefCell::new(
            HttpAnswers::new(&BTreeMap::new()).expect("default answers must build"),
        ))
    }

    impl ListenerHandler for TestListener {
        fn get_addr(&self) -> &SocketAddr {
            &self.address
        }
        fn get_tags(&self, _key: &str) -> Option<&CachedTags> {
            None
        }
        fn set_tags(&mut self, _key: String, _tags: Option<BTreeMap<String, String>>) {}
        fn protocol(&self) -> Protocol {
            Protocol::HTTP
        }
        fn public_address(&self) -> SocketAddr {
            self.address
        }
    }

    impl L7ListenerHandler for TestListener {
        fn get_sticky_name(&self) -> &str {
            &self.sticky_name
        }
        fn get_elide_x_real_ip(&self) -> bool {
            self.elide_x_real_ip
        }
        fn get_connect_timeout(&self) -> u32 {
            10
        }
        fn frontend_from_request(
            &self,
            _host: &str,
            _uri: &str,
            _method: &Method,
            _headers: &dyn crate::router::RequestHeaders,
        ) -> Result<RouteResult, FrontendFromRequestError> {
            Err(FrontendFromRequestError::InvalidCharsAfterHost(
                "test listener routes nothing".to_owned(),
            ))
        }
        fn get_answers(&self) -> &Rc<RefCell<HttpAnswers>> {
            &self.answers
        }
    }

    /// A backend agrees to an upgrade, and says `hello` at once.
    pub(crate) const SWITCH: &[u8] =
        b"HTTP/1.1 101 OK\r\nUpgrade: echo\r\nConnection: Upgrade\r\n\r\nhello";

    /// Give the only stream of `mux` a backend that sent [`SWITCH`], whose head
    /// the client began to take. The peer of that backend must outlive the
    /// session.
    pub(crate) fn hold_a_switch<Front, L>(mux: &mut Mux<Front, L>) -> std::net::TcpStream
    where
        Front: transport::Transport,
        L: ListenerHandler + L7ListenerHandler,
    {
        let back_timeout = Duration::from_secs(30);
        let (mut backend, peer) = super::tests::test_backend_connection(mux, back_timeout);
        let Connection::H1(h1) = &mut backend else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        h1.stream = Some(0);
        super::tests::mark_connected(h1);
        mux.router.backends.insert(Token(1), backend);
        mux.context.link_stream(0, Token(1));

        let stream = &mut mux.context.streams[0];
        stream.context.upgrade_requested = true;
        stream.front.parsing_phase = kawa::ParsingPhase::Terminated;
        stream.back.clear();
        stream.back.storage.space()[..SWITCH.len()].copy_from_slice(SWITCH);
        stream.back.storage.fill(SWITCH.len());
        kawa::h1::parse(&mut stream.back, &mut kawa::h1::NoCallbacks);
        stream.back.consumed = true;
        assert!(holds_protocol_switch(&stream.back));
        mux.frontend
            .readiness_mut()
            .interest
            .insert(Ready::WRITABLE);
        peer
    }

    /// Whether the epoll instance behind `epoll` watches descriptor `fd`,
    /// read from the `tfd:` lines Linux lists in `/proc/self/fdinfo`.
    ///
    /// Reading the kernel's own table, rather than counting calls, is what
    /// lets a test tell "never deregistered" from "removed by the close".
    #[cfg(target_os = "linux")]
    pub(crate) fn epoll_watches(epoll: &impl std::os::fd::AsRawFd, fd: std::os::fd::RawFd) -> bool {
        let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", epoll.as_raw_fd()))
            .expect("the epoll instance must expose its fdinfo");
        fdinfo.lines().any(|line| {
            line.strip_prefix("tfd:")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|target| target.parse::<std::os::fd::RawFd>().ok())
                == Some(fd)
        })
    }

    /// A live, connected, non-blocking loopback socket. Reads return
    /// `WouldBlock` rather than `ECONNREFUSED`, so a `readable()` pass over it
    /// is a no-op instead of a forced disconnect. The accepted peer is returned
    /// so the caller can keep it alive for the duration of the test.
    pub(crate) fn connected_socket() -> (mio::net::TcpStream, std::net::TcpStream) {
        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let address = listener.local_addr().expect("listener local addr");
        let client = mio::net::TcpStream::connect(address).expect("connect test client");
        let (peer, _) = listener.accept().expect("accept test peer");
        peer.set_nonblocking(true).expect("peer nonblocking");
        (client, peer)
    }

    /// The socket of the kernel under a [`Connection`]. The connection itself does not know
    /// that it runs over one.
    pub(crate) trait SocketBeneath {
        fn socket(&self) -> &mio::net::TcpStream;
        fn socket_mut(&mut self) -> &mut mio::net::TcpStream;
    }

    impl<S: SocketHandler + transport::Transport> SocketBeneath for Connection<S> {
        fn socket(&self) -> &mio::net::TcpStream {
            self.socket_handler().socket_ref()
        }

        fn socket_mut(&mut self) -> &mut mio::net::TcpStream {
            SocketHandler::socket_mut(self.socket_handler_mut())
        }
    }

    /// Block until `socket` has input or an EOF to report, bounded.
    ///
    /// A test that writes on one end of a loopback pair and then asks the
    /// other end what it holds needs the bytes to have crossed. The loopback
    /// delivers before `write` returns on the kernels this runs on; `poll(2)`
    /// states that instead of assuming it, consumes nothing, and the bound
    /// keeps a kernel that never delivers from hanging the test.
    pub(crate) fn wait_for_input(socket: &mio::net::TcpStream) {
        use std::os::fd::AsRawFd;
        let mut pollfd = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pollfd` is one valid, initialised `pollfd` that outlives
        // the call, and the count passed is 1.
        let ready = unsafe { libc::poll(&mut pollfd, 1, 5_000) };
        assert_eq!(ready, 1, "the peer's bytes or FIN never arrived");
    }

    /// A `Context` backed by [`TestListener`] and a small buffer pool.
    pub(crate) fn test_context(pool: &Rc<RefCell<Pool>>) -> Context<TestListener> {
        Context::new(
            Ulid::generate(),
            Rc::downgrade(pool),
            Rc::new(RefCell::new(TestListener::new())),
            None,
            "127.0.0.1:1".parse().expect("public address must parse"),
        )
    }
}

// Counts `writable()` calls made by `Mux::drive_frontend_shutdown_io`, so a
// test can pin how much work one shutdown pass does. Thread-local: each test
// runs on its own thread.
#[cfg(test)]
thread_local! {
    static SHUTDOWN_WRITABLE_PASSES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Times `Mux::wait_for_client_at_loop_limit` ran on this thread, in
    /// every build (the debug history is empty in release builds).
    static LOOP_LIMIT_HITS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use mio::net::TcpStream;

    use super::test_support::{SocketBeneath, TEST_STICKY_NAME, connected_socket, test_context};
    use super::*;
    use crate::{
        over_mio::{Mux, Router},
        pool::Pool,
        protocol::http::parser::Method,
        protocol::mux::{
            h2::{H2ConnectionConfig, H2State},
            h2_flood_detector::H2FloodConfig,
        },
        socket::{MioStream, SessionTcpStream, SocketHandler, transport_over_socket},
        timer::TimeoutContainer,
    };

    /// After its final GOAWAY, an H2 frontend closes while the client may
    /// still be sending frames. A close with those frames unread, or followed
    /// by more, makes the kernel reset the connection and discard the part of
    /// the response still queued in the frontend's socket. The connection
    /// must shut its write side down and drain instead (RFC 9112 §9.6, the
    /// same lingering close as H1), so the client reads all of it, then EOF.
    ///
    /// The test emulates the session close `HttpsSession::close` performs —
    /// `shutdown_write`, then `close(2)` — whenever `writable` asks for it.
    #[test]
    fn an_h2_frontend_lingers_after_its_final_goaway_so_the_client_reads_everything() {
        use std::io::{Read, Write};

        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (socket, mut peer) = connected_socket();
        // A client that is slow to read: most of the response stays queued
        // in the frontend's socket.
        socket2::SockRef::from(&peer)
            .set_recv_buffer_size(32 * 1024)
            .expect("the client receive buffer must be settable");

        let mut h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Server,
            &mut PoolBufferSource::new(Rc::downgrade(&pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            Duration::from_secs(30),
            None,
            Duration::from_secs(10),
            None,
            Ready::WRITABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");
        // The final GOAWAY is out: the next writable pass closes.
        h2.core.state = H2State::GoAway;
        h2.core.drain.__test_set_draining();
        h2.core.graceful_goaway = true;

        // The response, already handed to the kernel.
        let mut queued = 0;
        let chunk = [b'r'; 16 * 1024];
        loop {
            match (&h2.socket).write(&chunk) {
                Ok(size) => queued += size,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("the response write failed: {e}"),
            }
            if queued >= 1024 * 1024 {
                break;
            }
        }
        // The client still sends frames after the GOAWAY.
        peer.write_all(&[0u8; 1024])
            .expect("the client may still send after the GOAWAY");
        std::thread::sleep(Duration::from_millis(20));

        let mut frontend = Connection::H2(Box::new(h2));
        let mut context = test_context(&pool);
        let mut router = Router::new(Duration::from_secs(30), Duration::from_secs(30));
        context.now = Instant::now();
        let result = frontend.writable(&mut context, EndpointClient(&mut router));
        let lingering = frontend.is_lingering();
        let mut frontend = Some(frontend);
        if matches!(result, MuxResult::CloseSession)
            && let Some(closed) = frontend.take()
        {
            let _ = shutdown_write(closed.socket(), false);
            drop(closed);
        }

        peer.set_nonblocking(false)
            .expect("the client reads blocking");
        peer.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("the client read is bounded");
        let mut received = 0;
        let mut buf = [0u8; 16 * 1024];
        let end = loop {
            match peer.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(size) => received += size,
                Err(e) => break Err(e),
            }
        };
        assert_eq!(
            received, queued,
            "the client reads the whole response (end: {end:?})"
        );
        assert!(
            end.is_ok(),
            "the response ends with a clean EOF, got {end:?}"
        );
        assert!(
            lingering && matches!(result, MuxResult::Continue),
            "the frontend lingers instead of closing, got {result:?}"
        );

        // The client closes: the drain meets its EOF and the session closes.
        let mut frontend = frontend.expect("a lingering frontend is kept");
        drop(peer);
        let mut after_client_close = MuxResult::Continue;
        for _ in 0..1000 {
            frontend.readiness_mut().event.insert(Ready::READABLE);
            after_client_close = frontend.readable(&mut context, EndpointClient(&mut router));
            if matches!(after_client_close, MuxResult::CloseSession) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            matches!(after_client_close, MuxResult::CloseSession),
            "the client's EOF ends the drain, got {after_client_close:?}"
        );
    }

    /// Start the lingering close of an H2 frontend that queued its final
    /// GOAWAY through `ConnectionH2::goaway` — `NO_ERROR` when `graceful`,
    /// `ENHANCE_YOUR_CALM` (a flood) otherwise — with
    /// a 10 s `request_timeout`; then have its client send `sent` bytes
    /// without closing, move the drain's clock `elapsed` past the linger's
    /// start, and drive the drain until it closes or 200 passes go by. Answers the linger the close started with, the instants that
    /// bracket it, and whether the drain closed.
    fn h2_linger_after_goaway(
        graceful: bool,
        sent: usize,
        elapsed: Duration,
    ) -> (shared::Linger, Instant, Instant, bool) {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (socket, peer) = connected_socket();
        let mut h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Server,
            &mut PoolBufferSource::new(Rc::downgrade(&pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            Duration::from_secs(30),
            None,
            Duration::from_secs(10),
            None,
            Ready::WRITABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");
        // The real entry point: `goaway` queues the final GOAWAY, records
        // its error code and asks for the write that flushes it.
        let queued = h2.core.goaway(if graceful {
            H2Error::NoError
        } else {
            H2Error::EnhanceYourCalm
        });
        assert!(
            matches!(queued, MuxResult::Continue),
            "the GOAWAY is queued"
        );

        let mut frontend = Connection::H2(Box::new(h2));
        let mut context = test_context(&pool);
        let mut router = Router::new(Duration::from_secs(30), Duration::from_secs(30));
        let before = Instant::now();
        context.now = before;
        let result = frontend.writable(&mut context, EndpointClient(&mut router));
        let after = Instant::now();
        assert!(
            frontend.is_lingering() && matches!(result, MuxResult::Continue),
            "premise: the frontend lingers after its final GOAWAY, got {result:?}"
        );
        let Connection::H2(h2) = &frontend else {
            unreachable!("built as H2")
        };
        let linger = h2.core.linger;

        // The client keeps sending and never closes; it is kept open until
        // the drain has decided.
        peer.set_nonblocking(false)
            .expect("the client writes blocking");
        let mut writer = peer.try_clone().expect("the client socket clones");
        let sender = std::thread::spawn(move || {
            let _ = writer.write_all(&vec![0u8; sent]);
        });
        context.now = after + elapsed;
        let mut closed = false;
        for _ in 0..200 {
            frontend.readiness_mut().event.insert(Ready::READABLE);
            if matches!(
                frontend.readable(&mut context, EndpointClient(&mut router)),
                MuxResult::CloseSession
            ) {
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(frontend);
        let _ = sender.join();
        drop(peer);
        (linger, before, after, closed)
    }

    /// The lingering close after a GOAWAY carrying an error code exists only
    /// to deliver that GOAWAY (sozu-proxy/sozu#1861): its deadline is
    /// `shared::ERROR_GOAWAY_LINGER_TIMEOUT` from its start and its byte
    /// budget `shared::ERROR_GOAWAY_LINGER_MAX_BYTES`, so a client that keeps
    /// sending is cut off once that much is read. A graceful GOAWAY keeps the
    /// listener's `request_timeout` and `shared::LINGER_MAX_BYTES`, and the
    /// same traffic does not close it. With no traffic at all, the short
    /// deadline closes the error linger and leaves the graceful one open.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::linger_budget` (`h2.rs`), return
    /// the graceful pair for every GOAWAY.
    #[test]
    fn an_error_goaway_lingers_under_the_short_budget_and_a_graceful_one_keeps_its_own() {
        let sent = shared::ERROR_GOAWAY_LINGER_MAX_BYTES + 64 * 1024;

        let (linger, before, after, closed) = h2_linger_after_goaway(false, sent, Duration::ZERO);
        let shared::Linger::Draining {
            deadline,
            remaining,
        } = linger
        else {
            panic!("an error GOAWAY drains at once on a plain socket, got {linger:?}");
        };
        assert_eq!(remaining, shared::ERROR_GOAWAY_LINGER_MAX_BYTES);
        assert!(
            deadline >= before + shared::ERROR_GOAWAY_LINGER_TIMEOUT
                && deadline <= after + shared::ERROR_GOAWAY_LINGER_TIMEOUT,
            "the error linger's deadline is the short one, {:?} past its start",
            deadline.saturating_duration_since(before)
        );
        assert!(
            closed,
            "the byte budget ends the error linger while the client still sends"
        );

        let (linger, before, after, closed) = h2_linger_after_goaway(true, sent, Duration::ZERO);
        let shared::Linger::Draining {
            deadline,
            remaining,
        } = linger
        else {
            panic!("a graceful GOAWAY drains at once on a plain socket, got {linger:?}");
        };
        assert_eq!(remaining, shared::LINGER_MAX_BYTES);
        assert!(
            deadline >= before + Duration::from_secs(10)
                && deadline <= after + Duration::from_secs(10),
            "the graceful linger keeps request_timeout, {:?} past its start",
            deadline.saturating_duration_since(before)
        );
        assert!(
            !closed,
            "a graceful linger keeps draining a client that is still sending"
        );

        let (.., closed) = h2_linger_after_goaway(false, 0, shared::ERROR_GOAWAY_LINGER_TIMEOUT);
        assert!(closed, "the short deadline ends a silent error linger");
        let (.., closed) = h2_linger_after_goaway(true, 0, shared::ERROR_GOAWAY_LINGER_TIMEOUT);
        assert!(!closed, "the short deadline does not end a graceful linger");
    }

    /// Run one `Mux::ready` pass over an H2 frontend that queued its final
    /// GOAWAY (`NO_ERROR` when `graceful`, `ENHANCE_YOUR_CALM` otherwise)
    /// while one stream is still linked to a backend. Answers the `Mux`
    /// after the pass and the backend's peer socket.
    fn mux_after_final_goaway_with_a_linked_stream(
        pool: &Rc<RefCell<Pool>>,
        graceful: bool,
    ) -> (
        Mux<mio::net::TcpStream, test_support::TestListener>,
        std::net::TcpStream,
        std::net::TcpStream,
    ) {
        let (socket, front_peer) = connected_socket();
        let mut h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Server,
            &mut PoolBufferSource::new(Rc::downgrade(pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            Duration::from_secs(30),
            None,
            Duration::from_secs(10),
            None,
            Ready::WRITABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");
        let queued = h2.core.goaway(if graceful {
            H2Error::NoError
        } else {
            H2Error::EnhanceYourCalm
        });
        assert!(
            matches!(queued, MuxResult::Continue),
            "the GOAWAY is queued"
        );

        let mut context = test_context(pool);
        let stream_id = context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("test context must create a stream");
        // A frontend slot is named by its wire id, as
        // `ConnectionH2::create_stream` (`crates/proto/src/protocol/mux/h2.rs`) leaves it.
        h2.core.__test_insert_wire_mapping_only(1, stream_id);
        let mut mux = Mux {
            configured_frontend_timeout: Duration::from_secs(10),
            frontend_token: Token(0),
            frontend: Connection::H2(Box::new(h2)),
            router: Router::new(Duration::from_secs(30), Duration::from_secs(30)),
            context,
            session_ulid: Ulid::generate(),
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(Duration::from_secs(10))),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        };
        let (backend, back_peer) = test_backend_connection(&mut mux, Duration::from_secs(30));
        mux.router.backends.insert(Token(1), backend);
        mux.context.link_stream(0, Token(1));
        mux.timeouts.backends.get_or_insert_with(Token(1), || {
            TimeoutContainer::new_empty(Duration::from_secs(30))
        });

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        let result = mux.ready(session, proxy, &mut metrics);
        assert!(
            matches!(result, SessionResult::Continue) && mux.frontend.is_lingering(),
            "premise: the pass that flushes the final GOAWAY starts the linger, got {result:?}"
        );
        (mux, front_peer, back_peer)
    }

    /// A final GOAWAY carrying an error code can leave streams open, and none
    /// of them will be answered: the pass that starts its linger logs and
    /// recycles them and shuts down, accounts for and drops their backend
    /// connections, instead of holding them until the linger ends. A graceful
    /// linger is left as it was.
    ///
    /// TO SEE THIS RED: remove both calls to
    /// `Mux::release_streams_and_backends_for_error_linger` from
    /// `Mux::ready_inner`.
    #[test]
    fn an_error_goaway_linger_releases_its_streams_and_backends_when_it_starts() {
        use std::io::Read;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mux, _front_peer, mut back_peer) =
            mux_after_final_goaway_with_a_linked_stream(&pool, false);
        assert!(
            mux.router.backends.is_empty(),
            "the backend connection is released when the error linger starts"
        );
        assert!(
            mux.context.backend_streams.is_empty() && mux.timeouts.backends.is_empty(),
            "no reverse-index entry or backend timer survives the release"
        );
        assert_eq!(
            mux.context.streams[0].state,
            StreamState::Recycle,
            "the stream that will get no answer is logged and recycled"
        );
        back_peer
            .set_nonblocking(false)
            .expect("the backend peer reads blocking");
        back_peer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("the backend peer read is bounded");
        let mut buf = [0u8; 64];
        assert_eq!(
            back_peer.read(&mut buf).ok(),
            Some(0),
            "the backend socket is closed: its peer reads EOF"
        );

        let (mux, _front_peer, _back_peer) =
            mux_after_final_goaway_with_a_linked_stream(&pool, true);
        assert_eq!(
            mux.router.backends.len(),
            1,
            "a graceful linger keeps its backend, as before"
        );
        assert_eq!(mux.context.streams[0].state, StreamState::Linked(Token(1)));
    }

    /// A WebSocket upgrade consumes the `Mux` without running `Mux::close`,
    /// so `Mux::release_backend_connections_except` is what gives back the
    /// connections the session still pools for other clusters: the
    /// `active_connections` reservation each one's selection took, through
    /// the ledger, drained before the mux is dropped. The connection the
    /// upgrade keeps moves into the `Pipe`, whose close releases it
    /// (`Pipe::close` in `crates/proto/src/protocol/pipe.rs`), so it is left alone.
    ///
    /// TO SEE THIS RED: drop the `Mux::apply_backend_deltas` call from
    /// `Mux::release_backend_connections_except` (the pooled reservation is
    /// never given back), or have it pass `None` to
    /// `Mux::close_backend_connections` (the kept one is released as well).
    #[test]
    fn a_websocket_upgrade_releases_the_pooled_connections_but_not_the_kept_one() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let mut handles = Vec::new();
        let mut backend_peers = Vec::new();
        for token in [Token(1), Token(2)] {
            let (connection, backend_peer) =
                test_backend_connection(&mut mux, Duration::from_secs(30));
            let Position::Client(_, backend_id, _) = connection.position() else {
                unreachable!("new_h1_client builds a client connection")
            };
            let handle = mux
                .backend_registry
                .handle(backend_id)
                .cloned()
                .expect("test_backend_connection mints its id through the registry");
            // What selection did before the dial: one reservation each.
            assert_eq!(handle.borrow_mut().inc_connections(), Some(1));
            handles.push(handle);
            backend_peers.push(backend_peer);
            mux.router.backends.insert(token, connection);
        }

        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        mux.release_backend_connections_except(Some(Token(1)), &proxy);

        assert_eq!(
            (
                handles[0].borrow().active_connections,
                handles[1].borrow().active_connections,
            ),
            (1, 0),
            "the pooled connection's reservation is given back and the kept one's \
             is left for `Pipe::close`: (kept, pooled)"
        );
        assert!(
            mux.context.backend_deltas.is_empty(),
            "the ledger is drained before the mux is dropped"
        );
    }

    /// A backend agrees to an upgrade before it took the whole request:
    /// `Pipe::from_mux` (`crates/proto/src/protocol/pipe.rs`) hands the rest over.
    /// When no buffer holds that rest, here because of a field that Sōzu adds to a
    /// head which has not left, the session gets no pipe. Nobody else is left to
    /// give the reservation of the backend back.
    ///
    /// TO SEE THIS RED: in `Pipe::from_mux`, ask for `inherited_bytes` once the
    /// connections that it does not keep are released.
    #[test]
    fn a_tunnel_takes_the_rest_of_its_request_or_gives_its_backend_back() {
        use std::io::{Read, Write};

        use crate::protocol::pipe::{Pipe, UpgradeError};

        for fits in [true, false] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 4096)));
            let (mut mux, _client) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
            let (mut connection, mut peer) =
                test_backend_connection(&mut mux, Duration::from_secs(30));
            let Connection::H1(h1) = &mut connection else {
                unreachable!("new_h1_client builds an H1 connection")
            };
            h1.stream = Some(0);
            mark_connected(h1);
            let Position::Client(_, backend_id, _) = connection.position() else {
                unreachable!("new_h1_client builds a client connection")
            };
            let backend = mux.backend_registry.handle(backend_id).cloned();
            let backend = backend.expect("test_backend_connection mints its id");
            assert_eq!(backend.borrow_mut().inc_connections(), Some(1));
            mux.router.backends.insert(Token(1), connection);
            mux.context.link_stream(0, Token(1));

            let mut sent = b"POST / HTTP/1.1\r\nHost: localhost\r\nUpgrade: echo\r\n\
                             Connection: Upgrade\r\nContent-Length: 10000\r\n\r\n"
                .to_vec();
            let request = &mut mux.context.streams[0].front;
            sent.resize(request.storage.capacity(), b'x');
            request.storage.write_all(&sent).expect("room for it");
            kawa::h1::parse(request, &mut kawa::h1::NoCallbacks);
            if !fits {
                request.push_block(kawa::Block::Header(kawa::Pair {
                    key: kawa::Store::Static(b"X-Added"),
                    val: kawa::Store::Static(b"by Sozu"),
                }));
            }

            let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
                Rc::new(RefCell::new(RemoveOnlyProxy));
            let mut metrics = SessionMetrics::new(None);
            match Pipe::<_, _, MioStream>::from_mux(mux, Protocol::HTTP, &proxy) {
                Ok(mut pipe) => {
                    assert!(fits, "a request that does not fit was cut");
                    let session = Rc::new(RefCell::new(NoDialSession));
                    let result = pipe.ready(session, proxy.clone(), &mut metrics);
                    assert_eq!(result, SessionResult::Continue);
                    let mut got = vec![0; sent.len() + 1];
                    let size = peer.read(&mut got).expect("the backend gets the request");
                    assert!(got[..size] == sent, "the backend gets each byte of it");
                    assert_eq!(backend.borrow().active_connections, 1);
                    pipe.close(proxy, &mut metrics);
                }
                Err(error) => {
                    assert!(!fits && matches!(error, UpgradeError::NoRoom(_)), "{error}");
                }
            }
            assert_eq!(backend.borrow().active_connections, 0, "fits: {fits}");
        }
    }

    /// The session of an upgrade whose backend connection cannot carry a tunnel
    /// ends without a pipe, and that connection is given back as the others are.
    ///
    /// TO SEE THIS RED: in `Pipe::from_mux`
    /// (`crates/proto/src/protocol/pipe.rs`), keep the linked connection whatever
    /// its status.
    #[test]
    fn an_upgrade_that_gets_no_pipe_gives_its_backend_back() {
        use crate::protocol::pipe::{Pipe, UpgradeError};

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 4096)));
        let (mut mux, _client) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        // `Connecting`, as a dial starts.
        let (connection, _peer) = test_backend_connection(&mut mux, Duration::from_secs(30));
        let Position::Client(_, backend_id, _) = connection.position() else {
            unreachable!("new_h1_client builds a client connection")
        };
        let backend = mux.backend_registry.handle(backend_id).cloned();
        let backend = backend.expect("test_backend_connection mints its id");
        assert_eq!(backend.borrow_mut().inc_connections(), Some(1));
        mux.router.backends.insert(Token(1), connection);
        mux.context.link_stream(0, Token(1));

        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let pipe = Pipe::<_, _, MioStream>::from_mux(mux, Protocol::HTTP, &proxy);
        assert!(matches!(pipe, Err(UpgradeError::BackendGone)));
        assert_eq!(backend.borrow().active_connections, 0);
    }

    /// A TLS frontend whose final GOAWAY carries an error code and leaves a
    /// stream open sends that GOAWAY without `close_notify` behind it
    /// (`ConnectionH2::output_flush_closes_connection` wants an empty stream
    /// table). The close its next writable pass decides queues the alert and
    /// turns into a pending linger (`H2Shell::linger_instead_of_closing`);
    /// when the kernel then refuses the alert's record, nothing re-arms the
    /// write and `Mux::ready_inner`'s loop ends with the linger still
    /// pending. The release must already have run by then: a stream queued
    /// in `pending_links` by the same pass is never routed nor dialed.
    ///
    /// TO SEE THIS RED: gate `Connection::lingers_after_error_goaway` on
    /// `is_lingering()` alone, as before. The `pending_links` pass then
    /// reaches the routing view for the stream and panics in
    /// `NoRoutingProxy` ("pending_links routed a stream of an error-GOAWAY
    /// linger").
    #[test]
    fn an_error_goaway_linger_pending_on_close_notify_releases_before_pending_links() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut h2, _peer, _client) = h2::tests::rustls_h2_connection(&pool, H2State::Header);
        let mut context = test_context(&pool);
        let stream_id = context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("test context must create a stream");
        // A request the same read pass parsed whole and queued for a backend.
        context.streams[stream_id].state = StreamState::Link;
        context.pending_links.push_back(stream_id);
        h2.core.__test_insert_wire_mapping_only(1, stream_id);

        assert!(
            matches!(
                h2.core.goaway(H2Error::EnhanceYourCalm),
                MuxResult::Continue
            ),
            "the GOAWAY is queued"
        );
        h2.flush_output_buffer();
        assert!(
            h2.core.output_pending().is_empty() && !h2.socket.socket_wants_write(),
            "premise: the GOAWAY reached the kernel, with no close_notify behind it"
        );
        // The client stops reading: fill the frontend's send queue so the
        // kernel refuses the close_notify record.
        let junk = [0u8; 4096];
        let mut filled = false;
        for _ in 0..4096 {
            match h2.socket.stream.write(&junk) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    filled = true;
                    break;
                }
                Err(e) => panic!("filling the frontend send queue failed: {e:?}"),
            }
        }
        assert!(filled, "premise: the frontend send queue is full");
        h2.core.readiness.event.insert(Ready::WRITABLE);

        let mut mux = Mux {
            configured_frontend_timeout: Duration::from_secs(10),
            frontend_token: Token(0),
            frontend: Connection::H2(Box::new(h2)),
            router: Router::new(Duration::from_secs(30), Duration::from_secs(30)),
            context,
            session_ulid: Ulid::generate(),
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(Duration::from_secs(10))),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        };
        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(NoRoutingProxy));
        let mut metrics = SessionMetrics::new(None);
        let result = mux.ready(session, proxy, &mut metrics);

        let Connection::H2(h2) = &mux.frontend else {
            unreachable!("the frontend was built as H2")
        };
        assert!(
            matches!(result, SessionResult::Continue)
                && matches!(h2.core.linger, shared::Linger::Pending { .. }),
            "premise: the pass ends with the linger pending on close_notify, got \
             {result:?} with {:?}",
            h2.core.linger
        );
        assert_eq!(
            mux.context.streams[stream_id].state,
            StreamState::Recycle,
            "the stream that will get no answer is released, not linked"
        );
        assert!(
            mux.context.pending_links.is_empty() && mux.router.backends.is_empty(),
            "nothing is left to link and no backend was dialed"
        );
    }

    /// A soft stop must still close a lingering H2 session once the H2
    /// listener's graceful-shutdown budget has elapsed, even when the linger
    /// began before the budget ran out. The lingering `readable`/`writable`
    /// passes must adopt the pass's clock: `graceful_shutdown_deadline_elapsed`
    /// reads the connection's own snapshot, and one frozen at the linger's
    /// start would only ever see the budget as it stood then.
    ///
    /// TO SEE THIS RED: drop the `self.core.adopt_now(context.now)` from the
    /// lingering early returns of `H2Shell::readable` and `H2Shell::writable`.
    /// `shutting_down` then keeps the session.
    #[test]
    fn a_soft_stop_closes_a_lingering_h2_session_once_its_budget_elapses() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (socket, _peer) = connected_socket();

        let mut h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Server,
            &mut PoolBufferSource::new(Rc::downgrade(&pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            Duration::from_secs(30),
            Some(Duration::from_secs(1)),
            Duration::from_secs(30),
            None,
            Ready::READABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");

        // A 1 s budget armed 3 s ago; the linger began 100 ms into it, with a
        // linger deadline far away.
        let armed_at = Instant::now() - Duration::from_secs(3);
        let linger_started = armed_at + Duration::from_millis(100);
        h2.core.state = H2State::Error;
        h2.core.drain.__test_arm_draining(armed_at);
        h2.core.adopt_now(linger_started);
        h2.core.linger = shared::Linger::Draining {
            deadline: linger_started + Duration::from_secs(60),
            remaining: shared::LINGER_MAX_BYTES,
        };
        let frontend = Connection::H2(Box::new(h2));
        assert!(frontend.is_lingering(), "premise: the session lingers");

        let mut mux = Mux {
            configured_frontend_timeout: Duration::from_secs(30),
            frontend_token: Token(0),
            frontend,
            router: Router::new(Duration::from_secs(30), Duration::from_secs(30)),
            context: test_context(&pool),
            session_ulid: Ulid::generate(),
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(Duration::from_secs(30))),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        };

        assert!(
            mux.shutting_down(),
            "the elapsed graceful-shutdown budget closes the lingering session"
        );
    }

    /// `Mux::shutting_down` runs outside `ready()`, driven by
    /// `shut_down_sessions()`. It is therefore its own clock-sampling point,
    /// and that sample is load-bearing: it refreshes `context.now`, which
    /// `drive_frontend_shutdown_io` -> `readable()` mirrors into
    /// `ConnectionH2::now`, which the forced-close check then reads.
    ///
    /// A silent draining session gets no read/write events, so nothing else
    /// refreshes the snapshot. Without this sample the connection would carry
    /// the snapshot of its last `ready()` pass forever and the
    /// graceful-shutdown budget would never expire — the session would hang
    /// past the operator-configured SLA, which is the exact failure the
    /// forced-close deadline exists to prevent.
    ///
    /// The frontend is already draining, so `graceful_goaway` is NOT called on
    /// this path — that is what makes the test discriminating, because the
    /// `now` parameter of `graceful_goaway` cannot cover it.
    ///
    /// To SEE THIS RED: delete `self.context.now = now;` from
    /// `Mux::shutting_down` (keeping `let now` so `graceful_goaway(now)` still
    /// compiles). `readable()` then mirrors the frozen snapshot, the budget
    /// reads as 0s elapsed against a 5s deadline, and the final assertion fails
    /// with `assertion failed: mux.shutting_down()`.
    /// One `shutting_down()` pass on an idle draining H2 session makes exactly
    /// one `writable()` call: the forced pass, with nothing queued after it.
    ///
    /// `shut_down_sessions()` calls `shutting_down()` on every draining session
    /// at each 100 ms shutdown tick, so the work in one pass is multiplied by
    /// both. The loop in `Mux::drive_frontend_shutdown_io` used to wait for the
    /// WRITABLE event bit to clear, a bit that its own `signal_pending_write`
    /// had just set and that `writable()` clears only on `WouldBlock`, so an
    /// idle session with a writable socket ran all `MAX_LOOP_ITERATIONS`.
    /// Measured on the e2e drain test in a debug build: 10 000 calls and about
    /// 29 ms of CPU per pass, uncontended.
    ///
    /// To SEE THIS RED: restore the old exit condition,
    /// `!has_pending_write() && !readiness().event.is_writable()`; the count
    /// becomes `MAX_LOOP_ITERATIONS`.
    #[test]
    fn an_idle_draining_h2_session_makes_one_writable_pass_per_shutdown_tick() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (socket, _peer) = connected_socket();

        let mut h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Server,
            &mut PoolBufferSource::new(Rc::downgrade(&pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            Duration::from_secs(30),
            Some(Duration::from_secs(3600)),
            Duration::from_secs(30),
            None,
            Ready::READABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");

        // Already draining, budget far from elapsed: the pass must neither
        // send a GOAWAY nor force-close, only drive the frontend I/O.
        let armed_at = Instant::now();
        h2.core.state = H2State::Header;
        h2.core.drain.__test_arm_draining(armed_at);
        let mut frontend = Connection::H2(Box::new(h2));

        let mut context = test_context(&pool);
        context.now = armed_at;
        // One live stream, so the session keeps draining instead of closing.
        let stream_id = context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("test context must create a stream");
        context.streams[stream_id].state = StreamState::Linked(Token(1));
        let Connection::H2(h2) = &mut frontend else {
            unreachable!("frontend was built as H2")
        };
        h2.core.__test_insert_wire_mapping_only(1, stream_id);

        let mut mux = Mux {
            configured_frontend_timeout: Duration::from_secs(30),
            frontend_token: Token(0),
            frontend,
            router: Router::new(Duration::from_secs(30), Duration::from_secs(30)),
            context,
            session_ulid: Ulid::generate(),
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(Duration::from_secs(30))),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        };
        assert!(
            !mux.frontend.has_pending_write(),
            "precondition: the idle draining session has nothing queued"
        );

        SHUTDOWN_WRITABLE_PASSES.with(|passes| passes.set(0));
        assert!(
            !mux.shutting_down(),
            "a draining session with a live stream and budget left must stay open"
        );
        let passes = SHUTDOWN_WRITABLE_PASSES.with(|passes| passes.get());
        assert_eq!(
            passes, 1,
            "one shutdown pass on an idle draining H2 session must make exactly the \
             one forced writable() call, not spin until MAX_LOOP_ITERATIONS \
             ({MAX_LOOP_ITERATIONS}); got {passes}"
        );
        assert!(
            !mux.frontend.has_pending_write(),
            "the pass must leave nothing queued behind"
        );
    }

    /// A refused stream's field block that is still in flight must leave
    /// `Mux::ready` idle, not spinning to `MAX_LOOP_ITERATIONS`.
    ///
    /// The client's HEADERS frame opens a stream past the concurrency limit:
    /// Sōzu queues RST_STREAM(REFUSED_STREAM), which arms WRITABLE, and
    /// drops the field block through `H2State::Discard`. Only the 9-byte
    /// frame header has arrived; the block follows in a later segment. The
    /// pass flushes the RST_STREAM and finds nothing more to read, so it must
    /// stop and wait for the next readable event. It used to leave the WRITABLE
    /// interest and event armed: every inner iteration called the same
    /// no-op `writable()` until the loop limit, and the session was then
    /// closed, with every other stream on the connection and without a
    /// GOAWAY.
    ///
    /// The payload is withheld on purpose: `feed_and_drive` in the `h2`
    /// tests re-raises the WRITABLE event on every iteration, which hides
    /// this, and a block that arrives with its header is read before the
    /// loop can spin.
    #[test]
    fn a_discarded_field_block_still_in_flight_does_not_spin_the_loop_to_its_limit() {
        use std::io::Write;

        const BLOCK_LEN: u32 = 64;
        const REFUSED_STREAM: u32 = 7;
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut peer) = h2_mux_past_preface(&pool);
        {
            let Connection::H2(h2) = &mut mux.frontend else {
                unreachable!("the fixture builds an H2 frontend")
            };
            // No stream may open: the first HEADERS is refused.
            h2.core.local_settings.settings_max_concurrent_streams = 0;
        }
        // A quiet connection asks the poller for reads only.
        mux.frontend
            .readiness_mut()
            .interest
            .remove(Ready::WRITABLE);

        // HEADERS, END_HEADERS | END_STREAM, stream 1, a 64-byte field block
        // that has not arrived.
        let mut frame_header = Vec::new();
        frame_header.extend_from_slice(&BLOCK_LEN.to_be_bytes()[1..]);
        frame_header.push(1);
        frame_header.push(parser::FLAG_END_HEADERS | parser::FLAG_END_STREAM);
        frame_header.extend_from_slice(&1u32.to_be_bytes());
        peer.write_all(&frame_header)
            .expect("the client must be able to send a frame header");
        // Loopback delivery is not synchronous with `write_all`: wait until
        // the whole header is readable, or the pass below would find nothing
        // and the test could not tell that from a fixed pass.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut probe = [0u8; 9];
        while !matches!(mux.frontend.socket().peek(&mut probe), Ok(9)) {
            assert!(
                Instant::now() < deadline,
                "premise: the frame header must reach the frontend socket"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        mux.update_readiness(Token(0), Ready::READABLE);

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        LOOP_LIMIT_HITS.with(|hits| hits.set(0));
        let result = mux.ready(session, proxy, &mut metrics);
        let hits = LOOP_LIMIT_HITS.with(|hits| hits.get());

        // Premise: the pass did refuse the stream, so the RST_STREAM is what
        // armed WRITABLE, and it reached the client.
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            drain_into(&mut peer, &mut received);
            if h2_frames(&received)
                .iter()
                .any(|&(kind, _, id, _)| kind == 3 && id == 1)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "premise: RST_STREAM(REFUSED_STREAM) for stream 1 must reach the client, got {:?}",
                h2_frames(&received)
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let reset: Vec<&[u8]> = h2_frames(&received)
            .into_iter()
            .filter(|&(kind, _, id, _)| kind == 3 && id == 1)
            .map(|(_, _, _, payload)| payload)
            .collect();
        assert_eq!(
            reset,
            vec![&REFUSED_STREAM.to_be_bytes()[..]],
            "premise: stream 1 is refused with REFUSED_STREAM"
        );

        assert_eq!(
            hits, 0,
            "a pass with nothing left to read or write must stop, not run to \
             MAX_LOOP_ITERATIONS ({MAX_LOOP_ITERATIONS})"
        );
        assert_ne!(
            result,
            SessionResult::Close,
            "a client whose refused stream's field block is still in flight must \
             keep its connection"
        );
    }

    /// A client that resets its connection while a response waits for its
    /// flow-control window is gone, and the pass that learns it closes the
    /// session.
    ///
    /// Nothing is written to that client, so no failed write ends the wait for
    /// the flush. The pass used to run to `MAX_LOOP_ITERATIONS`, then to leave
    /// the session open, with its buffers and its backend connections. An
    /// iteration walks all of them: with a hundred responses left behind, one
    /// client held the worker for some 40 ms.
    ///
    /// TO SEE THIS RED: in `Mux::delay_close_for_frontend_flush`, drop the
    /// `Mux::client_is_gone` check. The pass reaches the limit and answers
    /// `Continue`.
    #[test]
    fn a_client_that_resets_behind_its_closed_window_closes_the_session_at_once() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, client, _backend) = response_behind_a_closed_window(&pool);

        socket2::SockRef::from(&client)
            .set_linger(Some(Duration::ZERO))
            .expect("the client must be able to reset its connection");
        drop(client);
        // What epoll reports for a reset.
        mux.update_readiness(
            Token(0),
            Ready::READABLE | Ready::WRITABLE | Ready::HUP | Ready::ERROR | Ready::WRITE_CLOSED,
        );

        assert_eq!(
            counted_ready_pass(&mut mux),
            (SessionResult::Close, 0),
            "the session of a client that is gone must close at once, not wait for a flush"
        );
    }

    /// An H2 frontend whose client gave no window: the head of the response on
    /// stream 1 is sent, its body waits for a WINDOW_UPDATE. Answers the
    /// session, the client and the backend of that response.
    fn response_behind_a_closed_window(
        pool: &Rc<RefCell<Pool>>,
    ) -> (
        Mux<mio::net::TcpStream, test_support::TestListener>,
        std::net::TcpStream,
        std::net::TcpStream,
    ) {
        response_behind_a_closed_window_to(pool, true)
    }

    /// [`response_behind_a_closed_window`], for a request that has ended or not.
    fn response_behind_a_closed_window_to(
        pool: &Rc<RefCell<Pool>>,
        request_has_ended: bool,
    ) -> (
        Mux<mio::net::TcpStream, test_support::TestListener>,
        std::net::TcpStream,
        std::net::TcpStream,
    ) {
        /// SETTINGS_INITIAL_WINDOW_SIZE = 0.
        const NO_WINDOW: [u8; 15] = [0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0];
        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody";
        const BACKEND: Token = Token(1);

        let (mut mux, mut client) = h2_mux_past_preface(pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut frames = NO_WINDOW.to_vec();
        let mut request = h2_get_frame(&mut encoder, 1, b"/held");
        if !request_has_ended {
            request[4] &= !parser::FLAG_END_STREAM;
        }
        frames.extend(request);
        let slots = read_h2_requests(&mut mux, &mut client, &frames, 1);
        let mut backend = link_to_new_h1_backend(&mut mux, slots[0], BACKEND);
        backend_reads_request(&mut mux, &mut backend, "/held");
        deliver_to_backend(&mut mux, BACKEND, &mut backend, RESPONSE);
        mux.update_readiness(Token(0), Ready::WRITABLE);
        ready_pass(&mut mux);
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !h2_frames(&received).iter().any(|frame| frame.0 == 1) {
            assert!(
                Instant::now() < deadline,
                "premise: the client must receive the head of the response"
            );
            drain_into(&mut client, &mut received);
        }
        assert!(
            mux.frontend
                .has_pending_write_including_streams(&mux.context)
                && h2_stream_data(&received, 1).is_empty(),
            "premise: the body waits for the window of the client"
        );
        (mux, client, backend)
    }

    /// A client that does not take its response keeps the stream from idling with
    /// what it sends now and then: a byte of its request, or room for one byte of
    /// the response. The stream is reset all the same, once the response has waited
    /// for the idle timeout. The metrics tell this reset from that of an idle
    /// stream, and the second drip from the first.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::poll_write_target`
    /// (`crates/proto/src/protocol/mux/h2.rs`), do not call `arm_fc_stall`. Or make
    /// `fc_stall_budget_decision` (same file) clear the stall as soon as `consumed`
    /// is over 0: the second drip then holds the stream.
    #[test]
    fn a_response_that_waits_for_a_dripping_client_is_reset() {
        const ONE_OF_THE_REQUEST: &[u8] = &[0, 0, 1, 0, 0, 0, 0, 0, 1, b'x'];
        const ROOM_FOR_ONE: &[u8] = &[0, 0, 4, 8, 0, 0, 0, 0, 1, 0, 0, 0, 1];
        /// Two drips are closer than the idle timeout, and the third comes after it.
        const BETWEEN_TWO: Duration = Duration::from_secs(50);
        assert!(BETWEEN_TWO * 2 < STAGED_BACK_TIMEOUT && BETWEEN_TWO * 3 > STAGED_BACK_TIMEOUT);

        // What each drip adds to `reaped`, in its order.
        let reaped = || {
            [
                names::h2::STREAMS_REAPED_WINDOW_STALL,
                names::h2::STREAMS_REAPED_STALL_BUDGET,
                names::h2::STREAMS_REAPED_IDLE_TIMEOUT,
            ]
            .map(h2::tests::proxy_counter)
        };
        for (drip, added) in [(ONE_OF_THE_REQUEST, [1, 0, 0]), (ROOM_FOR_ONE, [1, 1, 0])] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16_384)));
            let (mut mux, mut client, _backend) = response_behind_a_closed_window_to(&pool, false);
            let before = reaped();
            let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
            for _ in 0..2 {
                clock.advance(BETWEEN_TWO);
                deliver(&mut mux, Token(0), &mut client, drip);
                serve(&mut mux);
                assert_eq!(reaped(), before, "the response has not waited long enough");
            }
            clock.advance(BETWEEN_TWO);
            deliver(&mut mux, Token(0), &mut client, drip);
            serve(&mut mux);
            let expected: [i64; 3] = std::array::from_fn(|at| before[at] + added[at]);
            assert_eq!(reaped(), expected, "the drip {drip:?}");

            let mut received = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while h2_reset_codes(&received, 1).is_empty() && Instant::now() < deadline {
                drain_into(&mut client, &mut received);
            }
            const CANCEL: u32 = 8;
            assert_eq!(h2_reset_codes(&received, 1), [CANCEL], "{received:?}");
        }
    }

    /// One `Mux::ready` pass, and how many times it reached
    /// `MAX_LOOP_ITERATIONS`.
    fn counted_ready_pass(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
    ) -> (SessionResult, u32) {
        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        LOOP_LIMIT_HITS.with(|hits| hits.set(0));
        let result = mux.ready(session, proxy, &mut metrics);
        (result, LOOP_LIMIT_HITS.with(|hits| hits.get()))
    }

    /// Shut the write side of `client`, and raise on the frontend what epoll
    /// reports for the FIN.
    fn half_close(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        client: &std::net::TcpStream,
    ) {
        client
            .shutdown(std::net::Shutdown::Write)
            .expect("the client must be able to half-close");
        let Connection::H2(h2) = &mut mux.frontend else {
            unreachable!("the frontend speaks HTTP/2")
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(h2.socket.peek(&mut [0u8; 1]), Ok(0)) {
            assert!(
                Instant::now() < deadline,
                "premise: the FIN must reach the frontend socket"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        mux.update_readiness(Token(0), Ready::READABLE | Ready::HUP);
    }

    /// A client that stops sending while its window holds a response back has
    /// all it will ever get: no WINDOW_UPDATE follows its FIN. The pass that
    /// reads that FIN closes the session, which used to wait for the frontend
    /// timeout with its buffers and its backend connection.
    ///
    /// TO SEE THIS RED: in `Mux::frontend_exchange_in_flight`, drop
    /// `!self.frontend.waits_for_window(stream)`; the pass answers `Continue`.
    /// Or, in `ConnectionH2::holds_stream_output`, drop the clause on
    /// `input_ended`: the close then waits for a flush that cannot happen.
    #[test]
    fn a_client_that_half_closes_behind_its_closed_window_closes_the_session_at_once() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, client, _backend) = response_behind_a_closed_window(&pool);

        half_close(&mut mux, &client);

        assert_eq!(
            counted_ready_pass(&mut mux),
            (SessionResult::Close, 0),
            "nothing more can be sent to a client whose window can no longer open"
        );
    }

    /// A client that goes away in the middle of its request is owed nothing,
    /// however far its backend is in an answer. The pass that reads its FIN closes
    /// the session, which used to wait for the rest of a head or of trailers,
    /// until the backend timeout. Behind a whole request, the answer still comes.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::holds_stream_output`, drop
    /// `waits_for_fields`; the pass answers `Continue` for each piece but the first.
    #[test]
    fn a_client_that_leaves_its_request_unfinished_does_not_wait_for_its_backend() {
        const BACKEND: Token = Token(1);
        const REST: &[u8] = b"\r\nContent-Length: 4\r\n\r\nbody";

        let half_closed = |ended: bool, piece: &[u8]| {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, mut client) = h2_mux_past_preface(&pool);
            let mut encoder = crate::protocol::mux::hpack::Encoder::new();
            let mut request = h2_get_frame(&mut encoder, 1, b"/cut");
            if !ended {
                request[4] &= !parser::FLAG_END_STREAM;
            }
            let slots = read_h2_requests(&mut mux, &mut client, &request, 1);
            let mut backend = link_to_new_h1_backend(&mut mux, slots[0], BACKEND);
            backend_reads_request(&mut mux, &mut backend, "/cut");
            if !piece.is_empty() {
                deliver_to_backend(&mut mux, BACKEND, &mut backend, piece);
                ready_pass(&mut mux);
            }
            half_close(&mut mux, &client);
            let result = counted_ready_pass(&mut mux);
            (mux, client, backend, result)
        };

        let pieces: [&[u8]; 5] = [
            b"",
            b"HTTP/1.1 100 Continue\r\nX-Long: a",
            b"HTTP/1.1 100 Continue\r\nX-Long: a\r\nX-Lon",
            b"HTTP/1.1 200 OK\r\nX-Long: a",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nbody\r\n0\r\nX-End: a\r\nX-",
        ];
        let kept: Vec<_> = pieces
            .iter()
            .filter(|piece| half_closed(false, piece).3 != (SessionResult::Close, 0))
            .map(|piece| String::from_utf8_lossy(piece))
            .collect();
        assert!(kept.is_empty(), "the session waits behind {kept:?}");

        let (mut mux, mut client, mut backend, result) = half_closed(true, pieces[3]);
        assert_eq!(result, (SessionResult::Continue, 0), "the answer is owed");
        deliver_to_backend(&mut mux, BACKEND, &mut backend, REST);
        mux.update_readiness(Token(0), Ready::WRITABLE);
        assert_eq!(counted_ready_pass(&mut mux), (SessionResult::Close, 0));
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !h2_stream_ended(&received, 1) {
            assert!(Instant::now() < deadline, "the answer must come whole");
            drain_into(&mut client, &mut received);
        }
        assert_eq!(h2_stream_data(&received, 1), b"body");
    }

    /// A `Content-Length: 0` makes a request whole at the end of its head: it is
    /// answered before the client ends its stream. A client that then goes away
    /// without having ended it has all it will ever get, and the pass that reads
    /// its FIN closes the session. It used to wait for the frontend timeout, for
    /// the END_STREAM that a closed connection cannot bring.
    ///
    /// TO SEE THIS RED: in `Mux::frontend_exchange_in_flight`, drop the condition on
    /// `h2::is_answered`; the last pass answers `Continue`.
    #[test]
    fn a_client_that_half_closes_behind_its_whole_answer_closes_the_session_at_once() {
        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody";
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        let block = crate::protocol::mux::hpack::Encoder::new().encode([
            (&b":method"[..], &b"GET"[..]),
            (&b":scheme"[..], &b"https"[..]),
            (&b":authority"[..], &b"example.com"[..]),
            (&b":path"[..], &b"/empty"[..]),
            (&b"content-length"[..], &b"0"[..]),
        ]);
        let mut request = (block.len() as u32).to_be_bytes()[1..].to_vec();
        request.extend([1, parser::FLAG_END_HEADERS]);
        request.extend(1u32.to_be_bytes());
        request.extend(block);
        let slots = read_h2_requests(&mut mux, &mut client, &request, 1);
        let mut backend = link_to_new_h1_backend(&mut mux, slots[0], BACKEND);
        backend_reads_request(&mut mux, &mut backend, "/empty");
        deliver_to_backend(&mut mux, BACKEND, &mut backend, RESPONSE);
        mux.update_readiness(Token(0), Ready::WRITABLE);
        assert_eq!(
            counted_ready_pass(&mut mux),
            (SessionResult::Continue, 0),
            "a client that did not end its stream keeps its session"
        );
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while h2_stream_data(&received, 1) != b"body" {
            assert!(
                Instant::now() < deadline,
                "premise: the client must receive the whole response"
            );
            drain_into(&mut client, &mut received);
        }

        half_close(&mut mux, &client);

        assert_eq!(
            counted_ready_pass(&mut mux),
            (SessionResult::Close, 0),
            "nothing more can be said to a client that has its whole answer"
        );
    }

    /// An error GOAWAY gives up on the streams, whatever they still hold, and
    /// the lingering close behind it has shut the write side. The client's EOF
    /// ends the drain, and the pass that reads it closes the session, which
    /// used to stay until the deadline of the linger for output that could not
    /// leave any more.
    ///
    /// TO SEE THIS RED: in `Mux::delay_close_for_frontend_flush`, drop
    /// `self.frontend.is_lingering()`; the pass answers `Continue`.
    #[test]
    fn a_lingering_session_closes_at_the_clients_eof_whatever_its_streams_hold() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, client, _backend) = response_behind_a_closed_window(&pool);
        let Connection::H2(h2) = &mut mux.frontend else {
            unreachable!("the frontend speaks HTTP/2")
        };
        let queued = h2.core.goaway(H2Error::EnhanceYourCalm);
        assert!(
            matches!(queued, MuxResult::Continue),
            "premise: the GOAWAY is queued, got {queued:?}"
        );
        assert_eq!(
            counted_ready_pass(&mut mux),
            (SessionResult::Continue, 0),
            "premise: the session waits for the end of what the client sends"
        );
        assert!(
            mux.frontend.is_lingering()
                && mux
                    .frontend
                    .has_pending_write_including_streams(&mux.context),
            "premise: the frontend lingers, and a stream still holds its response"
        );

        half_close(&mut mux, &client);

        assert_eq!(
            counted_ready_pass(&mut mux),
            (SessionResult::Close, 0),
            "nothing is left to read, and nothing can be written"
        );
    }

    /// A response held back by a closed window does not end the session of a
    /// half-closed client that is still owed another one: that one is
    /// delivered, then the session closes.
    #[test]
    fn a_half_closed_client_gets_the_responses_its_window_lets_through() {
        const OTHER: Token = Token(2);
        const NO_BODY: &[u8] = b"HTTP/1.1 204 No Content\r\n\r\n";

        let pool = Rc::new(RefCell::new(Pool::with_capacity(6, 12, 16384)));
        let (mut mux, mut client, _backend) = response_behind_a_closed_window(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 3, b"/other");
        let slots = read_h2_requests(&mut mux, &mut client, &request, 1);
        let mut other = link_to_new_h1_backend(&mut mux, slots[0], OTHER);
        backend_reads_request(&mut mux, &mut other, "/other");

        half_close(&mut mux, &client);
        assert_eq!(
            counted_ready_pass(&mut mux),
            (SessionResult::Continue, 0),
            "a request whose backend has not answered yet is in flight"
        );

        deliver_to_backend(&mut mux, OTHER, &mut other, NO_BODY);
        mux.update_readiness(Token(0), Ready::WRITABLE);
        assert_eq!(
            counted_ready_pass(&mut mux),
            (SessionResult::Close, 0),
            "the session closes once the last response it could deliver is sent"
        );
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let ended = |received: &[u8]| {
            h2_frames(received)
                .iter()
                .any(|&(kind, flags, id, _)| kind == 1 && id == 3 && flags & 1 == 1)
        };
        while !ended(&received) {
            assert!(
                Instant::now() < deadline,
                "the client must receive the whole response on stream 3, got {:?}",
                h2_frames(&received)
            );
            drain_into(&mut client, &mut received);
        }
    }

    #[test]
    fn shutting_down_refreshes_the_snapshot_so_the_drain_budget_expires() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (socket, _peer) = connected_socket();
        let deadline = Duration::from_secs(5);

        let mut h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Server,
            &mut PoolBufferSource::new(Rc::downgrade(&pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            Duration::from_secs(30),
            Some(deadline),
            Duration::from_secs(30),
            None,
            Ready::READABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");

        // A connection that already sent its initial GOAWAY and armed the
        // budget well over the deadline ago. `shutting_down` takes the
        // already-draining branch, which never calls `graceful_goaway`.
        let armed_at = Instant::now() - Duration::from_secs(60);
        h2.core.state = H2State::Header;
        h2.core.drain.__test_arm_draining(armed_at);
        let mut frontend = Connection::H2(Box::new(h2));

        let mut context = test_context(&pool);
        // Freeze the snapshot at the instant the budget was armed, as a
        // session that has seen no event since then would carry it.
        context.now = armed_at;
        // One live stream, so `can_stop` stays false and the forced-close
        // deadline is the only path that can return `true`.
        let stream_id = context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("test context must create a stream");
        context.streams[stream_id].state = StreamState::Linked(Token(1));
        // Give the connection a live WIRE stream too: with an empty
        // `ConnectionH2::streams`, `finalize_write` sends the FINAL GOAWAY and
        // force-disconnects, so `drive_frontend_shutdown_io` would return true
        // and short-circuit `shutting_down` before the deadline check. The
        // per-stream activity maps are deliberately left empty so
        // `cancel_timed_out_streams` early-returns and cannot queue an RST.
        let Connection::H2(h2) = &mut frontend else {
            unreachable!("frontend was built as H2")
        };
        h2.core.__test_insert_wire_mapping_only(1, stream_id);

        let mut mux = Mux {
            configured_frontend_timeout: Duration::from_secs(30),
            frontend_token: Token(0),
            frontend,
            router: Router::new(Duration::from_secs(30), Duration::from_secs(30)),
            context,
            session_ulid: Ulid::generate(),
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(Duration::from_secs(30))),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        };

        assert!(
            mux.frontend.is_draining(),
            "precondition: the frontend must already be draining, so this test \
             exercises the branch that never reaches graceful_goaway"
        );

        assert!(
            mux.shutting_down(),
            "shutting_down must refresh the clock snapshot itself, so a silent \
             draining session's forced-close budget still expires"
        );
    }

    /// sozu-proxy/sozu#1647: a CONTINUATION that `drive_frontend_shutdown_io`
    /// reads completes the block outside `Mux::ready`, so its stream is left
    /// `StreamState::Link` until the next `ready` pass links it. A draining
    /// H2 session must stay open for it, within budget, rather than drop a
    /// request the advisory GOAWAY invited.
    #[test]
    fn a_draining_h2_session_waits_for_a_stream_awaiting_its_link() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (socket, _peer) = connected_socket();

        let mut h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Server,
            &mut PoolBufferSource::new(Rc::downgrade(&pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            Duration::from_secs(30),
            Some(Duration::from_secs(60)),
            Duration::from_secs(30),
            None,
            Ready::READABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");
        // Already draining, budget armed now: nothing but the stream below
        // can keep the session open.
        h2.core.state = H2State::Header;
        h2.core.drain.__test_arm_draining(Instant::now());
        let mut frontend = Connection::H2(Box::new(h2));

        let mut context = test_context(&pool);
        let stream_id = context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("test context must create a stream");
        context.streams[stream_id].state = StreamState::Link;
        // A live wire stream, so `finalize_write` does not send the final
        // GOAWAY and close through `drive_frontend_shutdown_io`.
        let Connection::H2(h2) = &mut frontend else {
            unreachable!("frontend was built as H2")
        };
        h2.core.__test_insert_wire_mapping_only(1, stream_id);

        let mut mux = Mux {
            configured_frontend_timeout: Duration::from_secs(30),
            frontend_token: Token(0),
            frontend,
            router: Router::new(Duration::from_secs(30), Duration::from_secs(30)),
            context,
            session_ulid: Ulid::generate(),
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(Duration::from_secs(30))),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        };
        assert!(
            !mux.frontend.graceful_shutdown_deadline_elapsed(),
            "precondition: the forced-close budget has not elapsed"
        );

        assert!(
            !mux.shutting_down(),
            "a draining H2 session must stay open for a stream awaiting its link"
        );
        assert_eq!(
            mux.context.streams[stream_id].state,
            StreamState::Link,
            "the shutdown pass must leave the stream for `Mux::ready` to link"
        );
    }

    #[test]
    fn a_short_read_after_hup_keeps_readable_to_read_the_eof() {
        let mut readiness = Readiness {
            event: Ready::READABLE | Ready::HUP,
            interest: Ready::READABLE,
        };

        let should_yield =
            update_readiness_after_read(17, SocketResult::WouldBlock, &mut readiness);

        assert!(!should_yield);
        assert!(
            readiness.event.is_readable(),
            "no edge will announce the queued EOF: READABLE must stay"
        );
    }

    /// The case the HUP exception exists for, on a real loopback socket
    /// registered edge-triggered with mio: the data and the FIN arrive before
    /// the worker polls, so ONE event carries both `readable` and
    /// `read_closed`. The short read returns the data and stops before the
    /// EOF, and no later event will ever announce it. READABLE must survive
    /// `update_readiness_after_read` so the next pass reads `(0, Closed)`.
    ///
    /// To SEE THIS RED: remove the `is_hup()` exception from
    /// `update_readiness_after_read`; READABLE is dropped after the short read
    /// and the queued EOF is never read.
    #[test]
    fn data_and_fin_in_one_edge_keep_readable_until_the_eof_is_read() {
        use std::io::Write as _;

        use crate::socket::SocketHandler as _;

        let token = mio::Token(9);
        let mut poll = mio::Poll::new().expect("a poll instance must open");
        let mut events = mio::Events::with_capacity(8);
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("test listener must bind to a loopback port");
        let mut client = std::net::TcpStream::connect(
            listener
                .local_addr()
                .expect("test listener must report its local address"),
        )
        .expect("loopback connect must complete");
        let (accepted, _) = listener.accept().expect("the connection must be accepted");
        accepted
            .set_nonblocking(true)
            .expect("mio requires a nonblocking stream");
        let mut server = mio::net::TcpStream::from_std(accepted);

        // Data and FIN are both queued before the socket is registered, so
        // the first poll reports them in a single edge.
        client.write_all(b"DATA").expect("the client must write");
        client
            .shutdown(std::net::Shutdown::Write)
            .expect("the client must half-close");
        poll.registry()
            .register(&mut server, token, mio::Interest::READABLE)
            .expect("the stream must register");
        poll.poll(&mut events, Some(std::time::Duration::from_secs(5)))
            .expect("poll must succeed");
        let event = events
            .iter()
            .find(|event| event.token() == token)
            .expect("the arrival must raise an event");
        assert!(
            event.is_readable() && event.is_read_closed(),
            "premise: data and FIN must share one edge, got {event:?}"
        );
        let mut readiness = Readiness {
            event: Ready::from(event),
            interest: Ready::READABLE,
        };

        let mut buf = vec![0u8; 16 * 1024];
        let (size, status) = server.socket_read(&mut buf);
        assert_eq!((size, status), (4, SocketResult::WouldBlock));
        assert!(!update_readiness_after_read(size, status, &mut readiness));
        assert!(
            readiness.event.is_readable(),
            "HUP was seen: READABLE must stay so the EOF is read"
        );

        poll.poll(&mut events, Some(std::time::Duration::from_millis(300)))
            .expect("poll must succeed");
        assert!(
            events.iter().all(|event| event.token() != token),
            "edge-triggered: no further event announces the queued EOF"
        );

        let (size, status) = server.socket_read(&mut buf);
        assert_eq!((size, status), (0, SocketResult::Closed));
        assert!(update_readiness_after_read(size, status, &mut readiness));
        assert!(!readiness.event.is_readable());
    }

    #[test]
    fn a_short_read_without_hup_drops_readable() {
        let mut readiness = Readiness {
            event: Ready::READABLE,
            interest: Ready::READABLE,
        };

        let should_yield =
            update_readiness_after_read(17, SocketResult::WouldBlock, &mut readiness);

        assert!(!should_yield);
        assert!(!readiness.event.is_readable(), "the next edge re-arms it");
    }

    #[test]
    fn an_empty_read_after_hup_still_drops_readable() {
        let mut readiness = Readiness {
            event: Ready::READABLE | Ready::HUP,
            interest: Ready::READABLE,
        };

        let should_yield = update_readiness_after_read(0, SocketResult::WouldBlock, &mut readiness);

        assert!(should_yield);
        assert!(
            !readiness.event.is_readable(),
            "the exception must not spin"
        );
    }

    #[test]
    fn update_readiness_after_read_closed_keeps_writable() {
        let mut readiness = Readiness {
            event: Ready::READABLE | Ready::WRITABLE | Ready::HUP,
            interest: Ready::READABLE | Ready::WRITABLE | Ready::HUP,
        };

        let should_yield = update_readiness_after_read(17, SocketResult::Closed, &mut readiness);

        assert!(!should_yield);
        assert!(!readiness.event.is_readable());
        assert!(readiness.event.is_writable());
        assert!(readiness.event.is_hup());
    }

    /// Build a minimal H1 frontend `Mux` with one `Idle` stream. The returned
    /// peer socket must be kept alive for the duration of the test, otherwise
    /// the loopback connection is torn down and `readable()` sees a forced
    /// disconnect.
    ///
    /// An H1 frontend is deliberate: the `StreamState::Idle` arm of
    /// `Mux::timeout` writes a 408 and stamps
    /// `stream.context.access_log_message = Some("client_timeout")`, which is
    /// the crispest available witness that the timeout BODY ran. The H2 `Idle`
    /// arm is silently ignored and would witness nothing.
    fn h1_mux_with_idle_stream(
        pool: &Rc<RefCell<Pool>>,
        frontend_timeout: Duration,
    ) -> (
        Mux<mio::net::TcpStream, test_support::TestListener>,
        std::net::TcpStream,
    ) {
        let (socket, peer) = connected_socket();
        let frontend = Connection::new_h1_server(Ulid::generate(), socket, frontend_timeout);
        let mut context = test_context(pool);
        context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("test context must create a stream");
        let mux = Mux {
            configured_frontend_timeout: frontend_timeout,
            frontend_token: Token(0),
            frontend,
            router: Router::new(Duration::from_secs(30), Duration::from_secs(30)),
            context,
            session_ulid: Ulid::generate(),
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(frontend_timeout)),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        };
        (mux, peer)
    }

    /// Stage the exact shape of sozu-proxy/sozu#1442: a request fully written
    /// onto a REUSED keep-alive upstream that then closed without answering.
    ///
    /// `front.consumed` is what `end_stream_decision` reads to mean "the
    /// request left the front buffer"; the armed `retry_buffer` is what
    /// `ConnectionH1::capture_request` fills, and only ever on a connection whose
    /// `reused_from_pool` is set.
    fn stale_pooled_upstream_stream(
        pool: &Rc<RefCell<Pool>>,
        method: Method,
    ) -> (
        Mux<mio::net::TcpStream, test_support::TestListener>,
        std::net::TcpStream,
    ) {
        let (mut mux, peer) = h1_mux_with_idle_stream(pool, Duration::from_secs(60));
        let stream = &mut mux.context.streams[0];
        // The capture is armed while the method is still `Get`, and the method
        // under test is set afterwards. Since sozu-proxy/sozu#1450
        // `arm_upstream_replay` refuses to capture a non-idempotent request at
        // all, so arming under `method` would leave the POST and `PATCH` cases
        // below with no capture — and they would then be observing the ARM
        // guard rather than the conjunct they exist to pin. Staging it this way
        // keeps `Stream::can_replay_on_fresh_upstream`'s own idempotence
        // conjunct as the thing under test: dropping that conjunct still
        // reddens them. Production cannot reach this state any more, because a
        // request's method does not change after its headers are parsed, which
        // is exactly why the conjunct is now defense in depth and why these
        // tests are what keep it honest.
        stream.context.method = Some(Method::Get);
        stream.arm_upstream_replay();
        stream
            .retry_buffer
            .as_mut()
            .expect("arm_upstream_replay must install a buffer")
            .extend_from_slice(b"GET /api HTTP/1.1\r\nHost: localhost\r\n\r\n");
        stream.context.method = Some(method);
        stream.front.consumed = true;
        // The upstream produced nothing: not in body phase, nothing forwarded,
        // nothing buffered.
        assert!(
            !stream.back.is_main_phase() && !stream.back.consumed && stream.back.storage.is_empty(),
            "precondition: the upstream must have produced no response at all"
        );
        (mux, peer)
    }

    /// Concatenate every byte `H1Shell::writable` would hand the socket,
    /// in queue order. Mirrors its own `kawa.out` walk.
    fn queued_request_bytes(front: &GenericHttpStream) -> Vec<u8> {
        let buffer = front.storage.buffer();
        front
            .out
            .iter()
            .map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect::<Vec<_>>()
            .concat()
    }

    /// Stage the partial-write shape of sozu-proxy/sozu#1442 on the front
    /// kawa: a real request, parsed and serialized exactly as
    /// `ConnectionH1::poll_write_target` serializes it, of which the socket accepted
    /// everything but the last `unwritten_tail` bytes.
    ///
    /// `kawa::Kawa::consume` pushes the partially consumed store back to the
    /// FRONT of `out` (kawa-0.7.1 `storage/repr.rs`), so the refused tail
    /// stays queued ahead of anything appended afterwards. That is what makes
    /// the queue position of the replay load-bearing.
    ///
    /// Returns the complete serialization, which a correct replay reproduces
    /// byte-for-byte.
    fn stage_partially_written_pooled_request(
        stream: &mut Stream,
        unwritten_tail: usize,
    ) -> Vec<u8> {
        let request: &[u8] = b"GET /api HTTP/1.1\r\nHost: localhost\r\nX-Tail: unwritten\r\n\r\n";
        stream.front.storage.space()[..request.len()].copy_from_slice(request);
        stream.front.storage.fill(request.len());
        kawa::h1::parse(&mut stream.front, &mut stream.context);
        assert!(
            stream.front.is_main_phase(),
            "the staged request must parse"
        );
        stream.front.prepare(&mut kawa::h1::BlockConverter);
        assert!(
            stream.front.blocks.is_empty(),
            "prepare must drain blocks, as it has by the time writable writes"
        );

        let serialized = queued_request_bytes(&stream.front);
        let accepted = serialized
            .len()
            .checked_sub(unwritten_tail)
            .expect("the unwritten tail must fit inside the serialized request");
        stream.context.method = Some(Method::Get);
        // Through `arm_upstream_replay` rather than by assigning the field:
        // the capture owns a charge against `MAX_ARMED_REPLAY_CAPTURES`, so a
        // hand-built one would release a charge it never took.
        stream.arm_upstream_replay();
        stream
            .retry_buffer
            .as_mut()
            .expect("arm_upstream_replay must install a buffer")
            .extend_from_slice(&serialized[..accepted]);
        stream.front.consume(accepted);
        stream.front.consumed = true;
        serialized
    }

    /// The replay must be queued AHEAD of the bytes the kernel refused.
    ///
    /// `ConnectionH1::handle_write` handles a partial `socket_write_vectored` by
    /// calling `signal_pending_write()` and returning `MuxResult::Continue`,
    /// which leaves the unwritten remainder queued: `kawa::Kawa::consume`
    /// pushes the partially consumed store back to the FRONT of `out`
    /// (kawa-0.7.1 `storage/repr.rs`). `Kawa::push_out` APPENDS, so queueing
    /// the capture with it would hand the healthy backend `[tail][head]` — a
    /// request mangled mid-token, on the wire, to a backend that never saw
    /// the first attempt.
    ///
    /// Reachable on an idempotent request large enough that the kernel
    /// accepts only part of one write to a pooled upstream, followed by that
    /// stale peer EOFing without answering.
    ///
    /// The remainder spans zero, one, three and thirteen `out` entries across
    /// the cases below: `consume` pushes back at most ONE partially consumed
    /// store and drops every entry before it, so how many survive depends on
    /// where the split falls. Prepending is correct for all of them because
    /// `VecDeque::push_front` preserves the relative order of what is already
    /// queued, and the capture is exactly the complementary prefix.
    ///
    /// To SEE THIS RED: in `Stream::queue_upstream_replay`, swap the
    /// `front.out.push_front(...)` back for `self.front.push_out(...)`.
    #[test]
    fn a_replay_is_queued_ahead_of_the_unwritten_tail() {
        for (unwritten_tail, queued_entries) in [(0, 0), (2, 1), (21, 3), (100, 13)] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
            let stream = &mut mux.context.streams[0];
            let serialized = stage_partially_written_pooled_request(stream, unwritten_tail);
            assert_eq!(
                stream.front.out.len(),
                queued_entries,
                "staging a {unwritten_tail}-byte tail must leave {queued_entries} queued entries"
            );
            assert_eq!(
                shared::end_stream_decision(stream),
                shared::EndStreamAction::ReplayOnFreshBackend,
                "a partially written request on a stale pooled upstream is still replayable"
            );

            stream
                .queue_upstream_replay()
                .expect("the staged stream carries a capture");

            assert_eq!(
                queued_request_bytes(&stream.front),
                serialized,
                "with a {unwritten_tail}-byte unwritten tail the fresh backend must \
                 receive the request in its original order, not the tail first"
            );
        }
    }

    /// The defect of sozu-proxy/sozu#1442. A request written onto a pooled
    /// keep-alive upstream that the peer had already closed must be replayed
    /// on a fresh backend, not answered `502 Bad Gateway`: nothing was
    /// observed by the client, so re-issuing it is unobservable. Measured
    /// 2026-09-22 with only the replay decision reverted: 25 failures over
    /// 576 pooled `test_issue_806` trials (4.3% per trial), 25 red runs of
    /// 25; green on 25 of 25 with the replay in place.
    ///
    /// To SEE THIS RED: in `super::shared::end_stream_decision`, replace the
    /// `can_replay_on_fresh_upstream()` branch with a bare
    /// `EndStreamAction::SendDefault(502)` — the pre-fix shape.
    #[test]
    fn a_stale_pooled_upstream_that_never_answered_is_replayed_not_502() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mux, _peer) = stale_pooled_upstream_stream(&pool, Method::Get);
        assert_eq!(
            shared::end_stream_decision(&mux.context.streams[0]),
            shared::EndStreamAction::ReplayOnFreshBackend,
        );
    }

    /// The method veto. nginx keeps `non_idempotent` out of the
    /// `proxy_next_upstream` default so `POST, LOCK, PATCH` are "not passed
    /// to the next server if a request has been sent to an upstream server";
    /// pingora's default `error_while_proxy` calls `set_retry(false)` on
    /// `!method.is_idempotent()`. Replaying a POST can duplicate a write the
    /// origin may already have committed.
    ///
    /// To SEE THIS RED: drop the `Method::is_idempotent` conjunct from
    /// `Stream::can_replay_on_fresh_upstream`.
    #[test]
    fn a_non_idempotent_request_is_never_replayed_on_a_stale_upstream() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mux, _peer) = stale_pooled_upstream_stream(&pool, Method::Post);
        assert_eq!(
            shared::end_stream_decision(&mux.context.streams[0]),
            shared::EndStreamAction::SendDefault(502),
        );
    }

    /// An extension method sozu does not know the semantics of is treated
    /// like POST. nginx's list is a closed `POST, LOCK, PATCH`; sozu parses
    /// `PATCH` as `Method::Custom`, so refusing every `Custom` is what makes
    /// PATCH non-replayable here without maintaining a second list.
    #[test]
    fn an_unknown_method_is_never_replayed_on_a_stale_upstream() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mux, _peer) = stale_pooled_upstream_stream(&pool, Method::new(b"PATCH"));
        assert!(matches!(
            mux.context.streams[0].context.method,
            Some(Method::Custom(_))
        ));
        assert_eq!(
            shared::end_stream_decision(&mux.context.streams[0]),
            shared::EndStreamAction::SendDefault(502),
        );
    }

    /// pingora's `RetryType::ReusedOnly`. The same EOF means "the pool handed
    /// out a socket the peer had already closed" on a reused connection and
    /// "the origin accepted the request and then died" on a fresh dial; only
    /// the first is replayable. A fresh dial never arms the capture, so the
    /// absent buffer IS the provenance check.
    ///
    /// To SEE THIS RED: drop the `retry_buffer.is_some()` conjunct from
    /// `Stream::can_replay_on_fresh_upstream` — the provenance check itself.
    /// NOT `ConnectionH1::capture_request`'s `reused_from_pool` guard: this test
    /// never calls `writable`. It stages the capture through
    /// `stale_pooled_upstream_stream` and clears it with
    /// `Stream::forget_upstream_replay`, so a recipe naming the write path
    /// cannot redden it however plausible it reads.
    #[test]
    fn a_request_written_to_a_freshly_dialled_upstream_is_not_replayed() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = stale_pooled_upstream_stream(&pool, Method::Get);
        mux.context.streams[0].forget_upstream_replay();
        assert_eq!(
            shared::end_stream_decision(&mux.context.streams[0]),
            shared::EndStreamAction::SendDefault(502),
        );
    }

    /// The boundary itself: once a response byte exists the request is no
    /// longer replayable. nginx — "passing a request to the next server is
    /// only possible if nothing has been sent to a client yet". A byte merely
    /// BUFFERED is already refused here, which is stricter: a partial status
    /// line is HAProxy's `junk-response`, absent from every default.
    ///
    /// To SEE THIS RED: drop the `back.storage.is_empty()` conjunct from
    /// `Stream::can_replay_on_fresh_upstream`.
    #[test]
    fn a_buffered_response_byte_forecloses_the_replay() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = stale_pooled_upstream_stream(&pool, Method::Get);
        let back = &mut mux.context.streams[0].back;
        back.storage.space()[..4].copy_from_slice(b"HTTP");
        back.storage.fill(4);
        assert!(!back.is_main_phase(), "a bare `HTTP` is not yet a response");
        assert_eq!(
            shared::end_stream_decision(&mux.context.streams[0]),
            shared::EndStreamAction::SendDefault(502),
        );
    }

    /// A response byte already FORWARDED to the client is the same refusal,
    /// reached through the other conjunct.
    ///
    /// To SEE THIS RED: drop the `!back.consumed` conjunct from
    /// `Stream::can_replay_on_fresh_upstream`.
    #[test]
    fn a_forwarded_response_byte_forecloses_the_replay() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = stale_pooled_upstream_stream(&pool, Method::Get);
        mux.context.streams[0].back.consumed = true;
        assert_eq!(
            shared::end_stream_decision(&mux.context.streams[0]),
            shared::EndStreamAction::SendDefault(502),
        );
    }

    /// The replay re-serializes the captured bytes and nothing else: they go
    /// back into `front.out` as an owned store, `front.blocks` stays empty so
    /// `kawa::Kawa::prepare` contributes nothing, and the buffer is taken so
    /// one capture cannot be replayed twice. That is not a per-REQUEST bound:
    /// `ConnectionH1::start_stream` arms a fresh capture on the next pooled
    /// attempt, and `max_connection_attempts` is what bounds the request as a
    /// whole.
    ///
    /// To SEE THIS RED: make `Stream::queue_upstream_replay` clone the buffer
    /// instead of taking it.
    #[test]
    fn queueing_a_replay_moves_the_captured_bytes_into_the_front_buffer() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = stale_pooled_upstream_stream(&pool, Method::Get);
        let stream = &mut mux.context.streams[0];
        let captured = stream
            .retry_buffer
            .as_ref()
            .expect("the staged stream carries a capture")
            .to_vec();

        assert_eq!(stream.queue_upstream_replay(), Some(captured.len()));

        assert!(
            stream.retry_buffer.is_none(),
            "the capture must be taken, not cloned: it cannot outlive its replay"
        );
        assert!(
            stream.front.blocks.is_empty(),
            "prepare must have nothing to convert, or it would prepend a \
             second copy of the request line"
        );
        let buffer = stream.front.storage.buffer();
        let queued: Vec<u8> = stream
            .front
            .out
            .iter()
            .map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect::<Vec<_>>()
            .concat();
        assert_eq!(
            queued, captured,
            "the replayed request must be byte-identical to the first attempt"
        );
        assert_eq!(
            shared::end_stream_decision(stream),
            shared::EndStreamAction::SendDefault(502),
            "with the capture spent and nothing re-arming it, a second stale \
             upstream falls back to 502"
        );
    }

    /// Park the frontend core's next deadline at an exact instant, then push it
    /// onto the wheel the way a real pass would.
    ///
    /// Writes `ConnectionH1::timeout_deadline` directly rather than going
    /// through `arm_timeout`, so a test can stage a deadline in the past ("the
    /// wheel is late") as easily as one in the future, without disturbing the
    /// configured duration the re-arm will use.
    fn arm_frontend_at(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        deadline: Option<Instant>,
    ) {
        let Connection::H1(h1) = &mut mux.frontend else {
            unreachable!("the helper builds an H1 frontend")
        };
        h1.timeout_deadline = deadline;
        mux.reschedule();
    }

    /// Same, for a backend connection that has not been inserted yet.
    fn park_backend_deadline(connection: &mut Connection<SessionTcpStream>, deadline: Instant) {
        let Connection::H1(h1) = connection else {
            unreachable!("the helper builds an H1 backend")
        };
        h1.timeout_deadline = Some(deadline);
    }

    /// Fire the frontend timeout of `mux` now, on an H1 frontend whose
    /// lingering close may take `request_timeout`, after `partial` request
    /// bytes arrived. Returns the result, the instants bracketing the call,
    /// and the frontend's linger state and deadline afterwards.
    fn fire_frontend_timeout_after(
        partial: &[u8],
        request_timeout: Duration,
    ) -> (
        StateResult,
        Instant,
        Instant,
        h1::Linger,
        Option<Instant>,
        std::net::TcpStream,
    ) {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let mut metrics = SessionMetrics::new(None);
        {
            let Connection::H1(h1) = &mut mux.frontend else {
                unreachable!("the helper builds an H1 frontend")
            };
            h1.request_timeout = request_timeout;
        }
        let storage = &mut mux.context.streams[0].front.storage;
        storage.space()[..partial.len()].copy_from_slice(partial);
        storage.fill(partial.len());
        arm_frontend_at(&mut mux, Some(Instant::now() - Duration::from_millis(1)));

        let before = Instant::now();
        let result = mux.timeout(Token(0), &mut metrics);
        let after = Instant::now();
        let Connection::H1(h1) = &mux.frontend else {
            unreachable!("the helper builds an H1 frontend")
        };
        (
            result,
            before,
            after,
            h1.linger,
            mux.frontend.poll_timeout(),
            peer,
        )
    }

    /// A frontend timeout answers a partly received request (408), and the
    /// write pass that sends the answer starts the lingering close. The
    /// re-arm `Mux::timeout_inner` runs after that pass must not replace the
    /// linger deadline (`request_timeout`, 5 s here) with the frontend
    /// timeout (60 s).
    ///
    /// TO SEE THIS RED: remove the `is_lingering()` guard of
    /// `ConnectionH1::arm_timeout`. The deadline is then about 60 s out.
    #[test]
    fn a_linger_started_by_a_timeout_write_keeps_its_own_deadline() {
        let linger = Duration::from_secs(5);
        let (result, before, after, state, deadline, _peer) =
            fire_frontend_timeout_after(b"POST /upl", linger);

        assert_eq!(result, StateResult::Continue, "the session lingers");
        assert!(
            matches!(state, h1::Linger::Draining { .. }),
            "a partly received request is drained after its answer, got {state:?}"
        );
        let deadline = deadline.expect("a lingering frontend has a deadline");
        assert!(
            deadline >= before + linger && deadline <= after + linger,
            "the deadline is the linger's, {:?} from the call",
            deadline.saturating_duration_since(before)
        );
    }

    /// A linger can begin with its time already up. The pass that starts it is no busy
    /// loop: it leaves the deadline behind, and the next firing closes the session.
    ///
    /// TO SEE THIS RED: guard a lingering frontend too in `Mux::timeout`, whose
    /// assertion then stops a debug build.
    #[test]
    fn a_linger_that_begins_with_its_time_up_is_no_busy_loop() {
        let (result, _, after, state, deadline, _peer) =
            fire_frontend_timeout_after(b"POST /upl", Duration::ZERO);

        assert_eq!(result, StateResult::Continue, "the session lingers");
        assert!(
            matches!(state, h1::Linger::Draining { .. }),
            "a partly received request is drained after its answer, got {state:?}"
        );
        let deadline = deadline.expect("a lingering frontend has a deadline");
        assert!(deadline <= after, "the next firing is due");
    }

    /// A silent client — no byte of a request — gets its 408 and an
    /// immediate close: nothing is in flight to drain.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_write`, set the linger on
    /// `!request_complete` alone, without `request_started`.
    #[test]
    fn a_408_to_a_silent_client_closes_without_lingering() {
        let (result, _, _, state, _, mut peer) =
            fire_frontend_timeout_after(b"", Duration::from_secs(5));

        assert_eq!(
            result,
            StateResult::CloseSession,
            "nothing was received: the 408 closes at once"
        );
        assert_eq!(state, h1::Linger::Off, "no linger for a silent client");
        peer.set_nonblocking(false)
            .expect("the peer reads blocking");
        peer.set_read_timeout(Some(Duration::from_secs(1)))
            .expect("the peer read is bounded");
        let mut head = [0u8; 12];
        std::io::Read::read_exact(&mut peer, &mut head).expect("the 408 reaches the client");
        assert_eq!(&head, b"HTTP/1.1 408", "the client gets its 408");
    }

    /// A frontend socket standing for TLS: its output is buffered behind the
    /// socket (`socket_wants_write`) until the next write flushes it, and a
    /// close queues a `close_notify` the same way.
    #[derive(Debug)]
    struct BufferedTlsSocket {
        stream: mio::net::TcpStream,
        buffered: bool,
    }

    transport_over_socket!(BufferedTlsSocket);
    impl SocketHandler for BufferedTlsSocket {
        fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
            self.stream.socket_read(buf)
        }

        fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
            // What was buffered leaves with this write.
            self.buffered = false;
            self.stream.socket_write(buf)
        }

        fn socket_write_vectored(&mut self, bufs: &[std::io::IoSlice]) -> (usize, SocketResult) {
            self.buffered = false;
            self.stream.socket_write_vectored(bufs)
        }

        fn socket_wants_write(&self) -> bool {
            self.buffered
        }

        fn socket_close(&mut self) {
            self.buffered = true;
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

    /// A TLS client half-closes while the answer to its partly received
    /// request is still buffered (a 408 from `Mux::timeout_inner`): the
    /// answer is flushed, then the `close_notify`, and the lingering close
    /// starts inside the loop (RFC 9112 §9.6, `H1Shell::start_linger`).
    /// The in-loop HUP check must leave that frontend to its drain: closing it
    /// with the client's last bytes unread resets the connection.
    ///
    /// What is asserted is the socket, not the reader: whichever path
    /// consumed the client's last bytes, the request reader or the linger
    /// drain, none may be left unread at the close.
    ///
    /// TO SEE THIS RED: drop `c.readiness.filter_interest().is_readable() ||`
    /// from `Connection::has_unread_input`, which is what keeps a lingering
    /// frontend (READABLE raised by `H1Shell::start_linger`) from the
    /// in-loop close: 4 bytes are left unread. Before sozu-proxy/sozu#1779 the
    /// `!self.frontend.is_lingering()` guard of that check did this.
    #[test]
    fn a_lingering_frontend_reads_the_clients_last_bytes_before_closing() {
        use std::io::{Read, Write};

        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (socket, mut peer) = connected_socket();
        let frontend_timeout = Duration::from_secs(60);
        let mut frontend = Connection::new_h1_server(
            Ulid::generate(),
            BufferedTlsSocket {
                stream: socket,
                buffered: true,
            },
            frontend_timeout,
        );
        let mut context = test_context(&pool);
        context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("test context must create a stream");
        let partial = b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 64\r\n\r\npart";
        {
            let Connection::H1(h1) = &mut frontend else {
                unreachable!("new_h1_server builds an H1 connection")
            };
            h1.stream = Some(0);
            let stream = &mut context.streams[0];
            let storage = &mut stream.front.storage;
            storage.space()[..partial.len()].copy_from_slice(partial);
            storage.fill(partial.len());
            let answers_rc = stream.answers.clone();
            let answers = answers_rc.borrow();
            set_default_answer(stream, &mut h1.readiness, 408, &answers);
        }
        let mut mux = Mux {
            configured_frontend_timeout: frontend_timeout,
            frontend_token: Token(0),
            frontend,
            router: Router::new(Duration::from_secs(30), Duration::from_secs(30)),
            context,
            session_ulid: Ulid::generate(),
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(frontend_timeout)),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        };

        // The client sends more of its body, then hangs up: one edge
        // carries both, as `EPOLLIN|EPOLLRDHUP`.
        peer.write_all(b"more").expect("the client peer writes");
        peer.shutdown(std::net::Shutdown::Write)
            .expect("the client peer sends its FIN");
        std::thread::sleep(Duration::from_millis(20));
        mux.frontend.readiness_mut().event = Ready::READABLE | Ready::HUP;

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        let result = mux.ready(session, proxy, &mut metrics);
        let Connection::H1(h1) = &mux.frontend else {
            unreachable!("the frontend is H1")
        };
        // What the close must not leave behind: a byte the client sent and
        // sozu never read, which turns the close into a reset. Whichever
        // reader consumed them, the request reader or the linger drain, a
        // peek on the socket must meet the client's EOF, not data.
        let mut probe = [0u8; 16];
        let unread = match h1.socket.stream.peek(&mut probe) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => 0,
            Err(e) => panic!("the frontend socket peek failed: {e}"),
        };
        assert!(
            matches!(result, SessionResult::Close),
            "the drain meets the client's EOF and closes, got {result:?}"
        );
        assert_eq!(
            unread, 0,
            "the session must read the rest of the request before it closes, {unread} bytes \
             left unread, {:?}",
            h1.linger
        );
        drop(mux);

        peer.set_nonblocking(false)
            .expect("the peer reads blocking");
        peer.set_read_timeout(Some(Duration::from_secs(1)))
            .expect("the peer read is bounded");
        let mut received = Vec::new();
        let outcome = peer.read_to_end(&mut received);
        assert!(
            received.starts_with(b"HTTP/1.1 408"),
            "the client gets its answer, got {:?}",
            String::from_utf8_lossy(&received)
        );
        assert!(
            outcome.is_ok(),
            "the response ends with the FIN, not a reset: {outcome:?}"
        );
    }

    /// A request answered before its head was whole (a 408 from
    /// `Mux::timeout_inner` on an `Idle` stream) is never linked to a backend
    /// when the rest of its head arrives afterwards: the answer is final, and
    /// the bytes behind it are drained after it, never forwarded.
    ///
    /// TO SEE THIS RED: drop `&& !answered` from the first-seen-request branch
    /// of `ConnectionH1::handle_read`.
    #[test]
    fn an_answered_request_is_never_linked() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (socket, mut peer) = connected_socket();
        let frontend_timeout = Duration::from_secs(60);
        let mut frontend = Connection::new_h1_server(Ulid::generate(), socket, frontend_timeout);
        let mut context = test_context(&pool);
        context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("test context must create a stream");
        let head_start = b"GET /slow HTTP/1.1\r\nHost: loc";
        {
            let Connection::H1(h1) = &mut frontend else {
                unreachable!("new_h1_server builds an H1 connection")
            };
            h1.stream = Some(0);
            let stream = &mut context.streams[0];
            let storage = &mut stream.front.storage;
            storage.space()[..head_start.len()].copy_from_slice(head_start);
            storage.fill(head_start.len());
            let answers_rc = stream.answers.clone();
            let answers = answers_rc.borrow();
            set_default_answer(stream, &mut h1.readiness, 408, &answers);
        }
        assert_eq!(
            context.streams[0].state,
            StreamState::Unlinked,
            "premise: the 408 leaves the stream answered"
        );

        peer.write_all(b"alhost\r\n\r\n")
            .expect("the client peer writes the rest of its head");
        std::thread::sleep(Duration::from_millis(20));
        frontend.readiness_mut().event.insert(Ready::READABLE);
        let mut router = Router::new(Duration::from_secs(30), Duration::from_secs(30));
        let _ = frontend.readable(&mut context, EndpointClient(&mut router));

        assert!(
            context.streams[0].front.is_main_phase(),
            "premise: the rest of the head was read and parsed"
        );
        assert_eq!(
            context.streams[0].state,
            StreamState::Unlinked,
            "an answered request must stay answered"
        );
        assert!(
            context.pending_links.is_empty(),
            "an answered request must not be queued for a backend"
        );
    }

    /// An H1 frontend whose request was received whole and whose response
    /// has not started, as one waiting for its backend, with nothing queued
    /// for the client. `event` is the readiness the next pass sees.
    fn waiting_request_pass(event: Ready) -> SessionResult {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        {
            let stream = &mut mux.context.streams[0];
            let request = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
            let storage = &mut stream.front.storage;
            storage.space()[..request.len()].copy_from_slice(request);
            storage.fill(request.len());
            kawa::h1::parse(&mut stream.front, &mut stream.context);
            assert!(
                stream.front.is_terminated(),
                "premise: the request is whole"
            );
            stream.state = StreamState::Unlinked;
        }
        let readiness = mux.frontend.readiness_mut();
        readiness.interest.remove(Ready::READABLE);
        readiness.event = event;
        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        mux.ready(session, proxy, &mut metrics)
    }

    /// A full hang-up whose reset a `read` or `write` already consumed comes
    /// as `EPOLLHUP` without `EPOLLERR`: HUP and WRITE_CLOSED, no ERROR. It
    /// closes the session at once, even with a request in flight and no write
    /// pending to fail; a half-close (HUP alone) keeps it for the response.
    ///
    /// TO SEE THIS RED: drop the `event.is_write_closed()` clause from
    /// `Mux::frontend_exchange_in_flight`.
    #[test]
    fn a_hang_up_without_error_closes_a_waiting_request() {
        assert!(
            matches!(
                waiting_request_pass(Ready::READABLE | Ready::HUP | Ready::WRITE_CLOSED),
                SessionResult::Close
            ),
            "a hang-up must close the session at once"
        );
        assert!(
            matches!(
                waiting_request_pass(Ready::READABLE | Ready::HUP),
                SessionResult::Continue
            ),
            "a half-close keeps the session for the response"
        );
    }

    /// A write that meets the client's reset before `epoll` reports it fails
    /// (`ECONNRESET`/`EPIPE`): the session closes at once, instead of
    /// waiting for an event that only says what the write already learned.
    /// Any failed write closes it, since nothing more can be flushed.
    ///
    /// TO SEE THIS RED: make `ConnectionH1::client_write_failed` return
    /// `None`.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_failed_write_to_the_client_closes_the_session() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        {
            let Connection::H1(h1) = &mut mux.frontend else {
                unreachable!("the helper builds an H1 frontend")
            };
            let stream = &mut mux.context.streams[0];
            let request = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
            let storage = &mut stream.front.storage;
            storage.space()[..request.len()].copy_from_slice(request);
            storage.fill(request.len());
            kawa::h1::parse(&mut stream.front, &mut stream.context);
            let answers_rc = stream.answers.clone();
            let answers = answers_rc.borrow();
            set_default_answer(stream, &mut h1.readiness, 503, &answers);
        }
        // The client resets: `SO_LINGER` zero, then close.
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: `linger` is a valid `libc::linger` and `peer` owns the
        // descriptor for the duration of the call.
        let rc = unsafe {
            libc::setsockopt(
                std::os::fd::AsRawFd::as_raw_fd(&peer),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                &linger as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "SO_LINGER zero must set");
        drop(peer);
        std::thread::sleep(Duration::from_millis(20));
        // The pass runs on a WRITABLE edge only: the reset is learned by the
        // write, not from the event.
        mux.frontend.readiness_mut().event = Ready::WRITABLE;

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        let result = mux.ready(session, proxy, &mut metrics);
        assert!(
            matches!(result, SessionResult::Close),
            "a failed write to the client must close the session, got {result:?}"
        );
    }

    /// A client that never sends its EOF is closed at the linger deadline.
    #[test]
    fn a_silent_client_is_closed_at_the_linger_deadline() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let mut metrics = SessionMetrics::new(None);
        let deadline = Instant::now() - Duration::from_millis(1);
        {
            let Connection::H1(h1) = &mut mux.frontend else {
                unreachable!("the helper builds an H1 frontend")
            };
            h1.linger = h1::Linger::Draining {
                deadline,
                remaining: h1::LINGER_MAX_BYTES,
            };
        }
        arm_frontend_at(&mut mux, Some(deadline));

        assert_eq!(
            mux.timeout(Token(0), &mut metrics),
            StateResult::CloseSession,
            "the linger deadline closes the session"
        );
        assert_eq!(
            mux.context.streams[0].context.access_log_message, None,
            "no per-stream timeout answer for a lingering frontend"
        );
    }

    /// The timer wheel rounds a delay to the NEAREST tick and `Timer::poll`
    /// fires everything whose tick has come, so an entry armed for deadline `D`
    /// is handed over from `tick * round(D / tick) - tick/2` onwards — up to
    /// 99 ms early with the default 100 ms tick. An early delivery is not an
    /// expiry: `Mux::timeout` must leave the session alone.
    ///
    /// To SEE THIS RED: make `Mux::consume_timer_entry` return `true`
    /// unconditionally (drop its `core_deadline.is_some_and(...)` early
    /// return). The body then runs on an early delivery and this fails with
    /// `access_log_message == Some("client_timeout")` — a session closed up to
    /// 99 ms before its configured `front_timeout`.
    #[test]
    fn an_early_wheel_delivery_does_not_run_the_timeout_body() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let mut metrics = SessionMetrics::new(None);

        // A minute out, then delivered immediately: early, exaggerated so the
        // test cannot be flaky.
        arm_frontend_at(&mut mux, Some(Instant::now() + Duration::from_secs(60)));

        let result = mux.timeout(Token(0), &mut metrics);

        assert_eq!(
            result,
            StateResult::Continue,
            "an early delivery must leave the session running"
        );
        assert_eq!(
            mux.context.streams[0].context.access_log_message, None,
            "the timeout body must not run for a delivery before the deadline"
        );
    }

    /// **The ordering test.** This is the one that proves why the
    /// `poll_timeout()` split (stored deadline first, memoized reschedule
    /// second) must land in that order and not the other way round.
    ///
    /// `Mux::sync_timeout` memoizes: it touches the wheel only when what the
    /// handle holds differs from what the core wants. On an early delivery the
    /// core's deadline has NOT moved — it still wants `D` — so a naive memo
    /// says "nothing to do" and emits nothing. But the wheel entry is already
    /// gone: the delivery consumed it. The session is then left with no timer
    /// at all and nothing to arm one. That is the LOST WAKEUP, and it is
    /// exactly the bug fixed for the UDP shell in `UdpManager::handle_timeout`,
    /// where `reschedule` emitted `ArmTimer` only when the minimum deadline had
    /// MOVED.
    ///
    /// What prevents it here is consume-then-reschedule:
    /// `Mux::consume_timer_entry` calls `TimeoutContainer::triggered`, which
    /// clears the handle's deadline, so the memo correctly reads "the wheel
    /// holds nothing" and re-arms at the same instant.
    ///
    /// To SEE THIS RED — this is the C2-without-C1 tree:
    /// 1. delete `self.deadline = None;` from `TimeoutContainer::triggered`
    ///    (`timer.rs`), and
    /// 2. delete the `&& container.is_armed() == next.is_some()` half of the
    ///    memo in `Mux::sync_timeout`.
    ///
    /// `sync_timeout` then sees `deadline() == Some(D) == next` and emits
    /// nothing, leaving the session alive with no wheel entry. In a DEBUG build
    /// `Mux::debug_assert_timer_coherence` catches it first, inside the
    /// `reschedule` on the way out of `timeout`, with `timer coherence for
    /// Token(0): armed=false but the core wants Some(..)`; the `is_armed()`
    /// assertion below is what catches it with debug assertions off. Either
    /// mutation alone is enough; both together are the shape the refactor would
    /// have had if the memoized reschedule had landed before the stored
    /// deadline.
    #[test]
    fn an_early_wheel_delivery_leaves_a_live_entry_at_the_same_deadline() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let mut metrics = SessionMetrics::new(None);

        let deadline = Instant::now() + Duration::from_secs(60);
        arm_frontend_at(&mut mux, Some(deadline));

        let result = mux.timeout(Token(0), &mut metrics);
        assert_eq!(result, StateResult::Continue);

        let container = &mux.timeouts.frontend;
        assert!(
            container.is_armed(),
            "the wheel entry was consumed by the delivery; if the memoized \
             reschedule does not put one back the session has no timer at all \
             — a lost wakeup"
        );
        assert_eq!(
            container.deadline(),
            Some(deadline),
            "the entry must go back at the SAME instant: a later one is a \
             silently extended timeout, a different one is a moved deadline"
        );
        assert_eq!(
            mux.frontend.poll_timeout(),
            Some(deadline),
            "an early delivery must not disturb what the core asked for"
        );
    }

    /// The mirror: a delivery at or past the deadline is a real expiry and must
    /// run the timeout body. Without this, "treat everything as early" would
    /// pass the two tests above and never time anything out.
    ///
    /// To SEE THIS RED: make `Mux::consume_timer_entry` return `false`
    /// unconditionally.
    #[test]
    fn a_delivery_past_the_deadline_runs_the_timeout_body() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let mut metrics = SessionMetrics::new(None);

        arm_frontend_at(&mut mux, Some(Instant::now() - Duration::from_secs(1)));

        let _ = mux.timeout(Token(0), &mut metrics);

        assert_eq!(
            mux.context.streams[0].context.access_log_message,
            Some("client_timeout"),
            "a delivery at or past the deadline is a real expiry and must run \
             the timeout body"
        );
    }

    /// A firing for a core that wants no timer at all must fail OPEN — be
    /// reported due — rather than being re-validated away. Failing closed there
    /// would make such a session immortal, which is strictly worse than the
    /// up-to-99 ms-early close the re-validation exists to prevent.
    ///
    /// To SEE THIS RED: change `Mux::consume_timer_entry` to return `false`
    /// when `core_deadline` is `None`.
    #[test]
    fn a_firing_with_no_deadline_is_treated_as_due() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let mut metrics = SessionMetrics::new(None);

        arm_frontend_at(&mut mux, None);
        assert_eq!(mux.frontend.poll_timeout(), None, "precondition: no timer");

        let _ = mux.timeout(Token(0), &mut metrics);

        assert_eq!(
            mux.context.streams[0].context.access_log_message,
            Some("client_timeout"),
            "a firing with no deadline must fail open and run the body"
        );
    }

    /// A real expiry must CLEAR the core's elapsed deadline rather than leave
    /// it in place for `reschedule` to re-arm.
    ///
    /// The core asked to be called back at `D` and has been. Leaving `D` there
    /// makes the memoized reschedule arm an already-elapsed instant, which the
    /// wheel re-delivers on the very next tick, and the session spins — the
    /// canonical sans-io busy loop that `UdpManager::handle_timeout`'s
    /// strict-advance `debug_assert!` exists to catch. Every branch of
    /// `Mux::timeout` that keeps the session alive re-arms explicitly with
    /// `arm_timeout`, which is what the old `triggered()` + `set(token)` pair
    /// did.
    ///
    /// Staged on a BACKEND token deliberately. A frontend firing runs
    /// `ConnectionH1::poll_write_target`, whose first act is `arm_timeout`, so the
    /// frontend re-arms as a side effect and cannot witness the difference. The
    /// backend `should_close` path re-arms nothing — it is the one place the
    /// elapsed deadline would survive.
    ///
    /// To SEE THIS RED: delete the `clear_timeout()` block from
    /// `Mux::consume_timer_entry`. The strict-advance `debug_assert!` in
    /// `SessionState::timeout` fires first (which is the point of it); with
    /// debug assertions off, these assertions catch it.
    #[test]
    fn a_real_expiry_clears_the_elapsed_deadline_instead_of_re_arming_it() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let mut metrics = SessionMetrics::new(None);
        let backend_token = Token(1);

        let (mut connection, _backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        h1.stream = Some(0);
        let fired_at = Instant::now();
        park_backend_deadline(&mut connection, fired_at - Duration::from_secs(1));
        mux.router.backends.insert(backend_token, connection);
        mux.reschedule();

        // One linked stream whose response is already terminated and fully
        // proxied: the arm that leaves `should_close` true, so nothing re-arms
        // the backend.
        mux.context.link_stream(0, backend_token);
        mux.context.streams[0].back.consumed = true;
        mux.context.streams[0].back.parsing_phase = kawa::ParsingPhase::Terminated;

        let _ = mux.timeout(backend_token, &mut metrics);

        let core = mux
            .router
            .backends
            .get(&backend_token)
            .and_then(Connection::poll_timeout);
        assert!(
            core.is_none_or(|next| next > fired_at),
            "after a real expiry the core must want no timer or a strictly \
             later one, never the instant that just fired ({core:?})"
        );
        assert!(
            mux.timeouts
                .backends
                .get(&backend_token)
                .and_then(TimeoutContainer::deadline)
                .is_none_or(|next| next > fired_at),
            "and the wheel must not be holding the elapsed instant either"
        );
    }

    /// A backend that leaves `router.backends` must take its wheel handle with
    /// it. Nothing cancels it explicitly any more — `reschedule`'s `retain`
    /// drops the handle and `TimeoutContainer::drop` cancels the entry — so the
    /// eviction has to be pinned somewhere.
    ///
    /// To SEE THIS RED: delete the `self.timeouts.backends.retain(...)` call from
    /// `Mux::reschedule`. The handle then outlives its connection and
    /// `debug_assert_timer_coherence` panics with "timer handle for Token(1)
    /// outlived its connection".
    #[test]
    fn a_departed_backend_releases_its_wheel_handle() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let backend_token = Token(1);
        let (connection, _backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        mux.router.backends.insert(backend_token, connection);

        mux.reschedule();
        assert!(
            mux.timeouts.backends.contains_key(&backend_token),
            "a live backend must hold a wheel handle"
        );

        mux.router.backends.remove(&backend_token);
        mux.reschedule();

        assert!(
            !mux.timeouts.backends.contains_key(&backend_token),
            "a departed backend must not leave a wheel handle behind"
        );
    }

    // ── Endpoint::peer_rtt is keyed by token ────────────────────────────
    //
    // `EndpointClient` keys backends by token; `EndpointServer` has a single
    // frontend and ignores the token. The pair matters because the two sides
    // populate DIFFERENT access-log cells — `snapshot_rtts` reads the local
    // socket for `client_rtt` and this trait method for `server_rtt` — so a
    // lookup that returned the wrong connection's RTT would mislabel the
    // value rather than lose it, which no downstream assertion would catch.

    /// An unknown token yields `None`, not some other backend's RTT.
    ///
    /// The premise is asserted first: on a live loopback socket
    /// `getsockopt(TCP_INFO)` succeeds, so a KNOWN token really does return
    /// `Some`. Without that half, this test would pass against a
    /// `peer_rtt` that always answered `None`.
    ///
    /// TO SEE THIS RED: in `EndpointClient::peer_rtt` (`connection.rs`),
    /// replace `.get(&token)` with `.values().next()`. The unknown token then
    /// resolves to the only backend in the map and the final assertion fails
    /// with `an unknown token must not resolve to another backend's RTT`.
    #[test]
    fn endpoint_client_peer_rtt_is_keyed_by_token() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, _frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(30));
        let backend_token = Token(1);
        let (connection, _backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        mux.router.backends.insert(backend_token, connection);

        let endpoint = EndpointClient(&mut mux.router);

        assert!(
            endpoint.peer_rtt(backend_token).is_some(),
            "premise: TCP_INFO answers on a live loopback backend, so a known \
             token returns Some — otherwise the assertion below proves nothing"
        );
        assert!(
            endpoint.peer_rtt(Token(99)).is_none(),
            "an unknown token must not resolve to another backend's RTT"
        );
    }

    /// `EndpointServer` ignores the token: it holds one frontend, and every
    /// token must report that frontend's RTT rather than `None`.
    ///
    /// TO SEE THIS RED: in `EndpointServer::peer_rtt` (`connection.rs`),
    /// return `None` instead of `self.0.rtt()`. It fails on
    /// the first loop iteration with `EndpointServer must report its single
    /// frontend's RTT for any token` — the second never runs, which is why
    /// the loop is two tokens rather than an assertion about "any".
    #[test]
    fn endpoint_server_peer_rtt_ignores_the_token() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, _frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(30));

        let endpoint = EndpointServer(&mut mux.frontend);

        for token in [Token(0), Token(7)] {
            assert!(
                endpoint.peer_rtt(token).is_some(),
                "EndpointServer must report its single frontend's RTT for any token"
            );
        }
    }

    /// A `Mux` pass keeps the connection's frontend-RTT sample, and takes
    /// none when nothing in the pass is logged.
    ///
    /// Until the per-connection sample, every `Mux` entry point expired the
    /// frontend's sample so the next pass read a fresh one: twenty keep-alive
    /// requests cost twenty `getsockopt(TCP_INFO)` on the frontend alone. The
    /// sample is now the connection's (`memoized_rtt`), so a pass must leave
    /// it exactly where the previous one put it.
    ///
    /// Entered through [`SessionState::timeout`] rather than
    /// [`SessionState::ready`]: `ready` takes `Rc<RefCell<dyn ProxySession>>`
    /// and `Rc<RefCell<dyn L7Proxy>>` and this crate has no test
    /// implementation of either — `L7Proxy::sessions` alone would require a
    /// live `SessionManager`. `timeout` needs no mock and is not a lesser
    /// path: it is where `cancel_timed_out_streams` reaps a silent peer's
    /// streams and emits their access logs, and it was one of the three entry
    /// points that used to expire the sample.
    ///
    /// TO SEE THIS RED: at the top of [`Mux::timeout_inner`], below the
    /// early-delivery gate, clear the frontend's `local_rtt` again
    /// (`if let Connection::H2(h2) = &self.frontend { h2.local_rtt.set(None) }`),
    /// which is what `Mux::expire_client_rtt` did. The first assertion then
    /// fails with `a Mux pass must keep the connection's frontend RTT`,
    /// `left: None`.
    #[test]
    fn a_mux_pass_keeps_the_connection_sample_and_reads_none_without_a_log() {
        /// A value no loopback SRTT can take, standing for the sample an
        /// earlier pass of the connection took.
        const CONNECTION_SAMPLE: Duration = Duration::from_secs(4321);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (socket, _peer) = connected_socket();
        let h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Server,
            &mut PoolBufferSource::new(Rc::downgrade(&pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            Duration::from_secs(30),
            None,
            Duration::from_secs(30),
            None,
            Ready::READABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");

        let mut frontend = Connection::H2(Box::new(h2));
        let Connection::H2(h2) = &mut frontend else {
            unreachable!("frontend was built as H2")
        };
        h2.local_rtt.set(Some(Some(CONNECTION_SAMPLE)));
        // A deadline already in the past, so `Mux::consume_timer_entry`
        // accepts the firing as a real expiry and the body below it runs.
        // Without this the connection carries the 30 s deadline it armed at
        // construction, the firing re-validates as an early wheel delivery,
        // and `timeout_inner` returns before reaching anything this test is
        // about.
        h2.core.timeout_deadline = Some(Instant::now() - Duration::from_secs(1));

        let mut mux = Mux {
            configured_frontend_timeout: Duration::from_secs(30),
            frontend_token: Token(0),
            frontend,
            router: Router::new(Duration::from_secs(30), Duration::from_secs(30)),
            context: test_context(&pool),
            session_ulid: Ulid::generate(),
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(Duration::from_secs(30))),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        };

        let mut metrics = SessionMetrics::new(None);
        let before = tcp_info_reads();
        let _ = mux.timeout(Token(0), &mut metrics);

        let Connection::H2(h2) = &mux.frontend else {
            unreachable!("frontend was built as H2")
        };
        assert_eq!(
            h2.local_rtt.get(),
            Some(Some(CONNECTION_SAMPLE)),
            "a Mux pass must keep the connection's frontend RTT"
        );
        assert_eq!(
            tcp_info_reads() - before,
            0,
            "a Mux pass that logs no stream must not read TCP_INFO"
        );
    }

    /// An `L7Proxy` for [`Mux::close`] on a session that holds no backend:
    /// the teardown only borrows the proxy per backend, so no method runs.
    struct NoBackendProxy;

    impl L7Proxy<SessionTcpStream> for NoBackendProxy {
        fn kind(&self) -> sozu_command::proto::command::ListenerType {
            unreachable!("Mux::close without a backend never asks the proxy")
        }
        fn dial(
            &self,
            _session: Ulid,
            _address: SocketAddr,
            _unix_path: Option<&str>,
        ) -> Result<SessionTcpStream, std::io::Error> {
            unreachable!("Mux::close without a backend never asks the proxy")
        }
        fn register_socket(
            &self,
            _socket: &mut SessionTcpStream,
            _token: Token,
            _interest: Interest,
        ) -> Result<(), std::io::Error> {
            unreachable!("Mux::close without a backend never asks the proxy")
        }
        fn add_session(&self, _session: Rc<RefCell<dyn ProxySession>>) -> Token {
            unreachable!("Mux::close without a backend never asks the proxy")
        }
        fn remove_session(&self, _token: Token) -> bool {
            unreachable!("Mux::close without a backend never asks the proxy")
        }
        fn clusters(
            &self,
        ) -> &HashMap<sozu_command::state::ClusterId, sozu_command::proto::command::Cluster>
        {
            unreachable!("Mux::close without a backend never asks the proxy")
        }
        fn sessions(&self) -> Rc<RefCell<crate::server::SessionManager>> {
            unreachable!("Mux::close without a backend never asks the proxy")
        }
    }

    /// Close a mux whose only stream is in `state`, still owing its access log
    /// or not, and return the `getsockopt(TCP_INFO)` reads the close made.
    ///
    /// `SessionMetrics::reset` is what every access-log site runs right after
    /// the line goes out, so a reset stream is one whose log was written.
    fn tcp_info_reads_of_a_close(state: StreamState, owes_a_log: bool) -> usize {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(30));
        mux.context.streams[0].state = state;
        if !owes_a_log {
            mux.context.streams[0].metrics.reset();
        }
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(NoBackendProxy));
        let mut metrics = SessionMetrics::new(None);
        let before = tcp_info_reads();
        mux.close(proxy, &mut metrics);
        tcp_info_reads() - before
    }

    /// `Mux::close` reads the frontend RTT only when a stream still owes an
    /// access log — the ordinary close, where every stream was logged when it
    /// finished, reads nothing (issue #1590).
    ///
    /// TO SEE THIS RED: in `Mux::close`, hoist the sample above the loop
    /// (`let client_rtt = self.frontend.rtt();`). The first assertion then
    /// fails with `left: 1`, `right: 0`.
    #[test]
    fn mux_close_reads_the_frontend_rtt_only_for_a_stream_it_logs() {
        assert_eq!(
            tcp_info_reads_of_a_close(StreamState::Link, false),
            0,
            "a close with every stream already logged must not read TCP_INFO"
        );
        assert_eq!(
            tcp_info_reads_of_a_close(StreamState::Recycle, true),
            0,
            "a recycled stream is not logged at close, so it costs no read"
        );
        assert_eq!(
            tcp_info_reads_of_a_close(StreamState::Link, true),
            1,
            "an open stream logged at close costs exactly the frontend read: \
             it has no backend, so no server_rtt read"
        );
    }

    /// #1564: naming an already-interned backend for another dial allocates
    /// nothing. `BackendRegistry::id_for` runs once per backend connection a
    /// session opens; the first dial of a backend pays for its slot, every
    /// later one must only bump reference counts. Two backends, so a cache
    /// that held a single id instead of one per slot fails too.
    #[test]
    fn a_redial_of_an_interned_backend_allocates_nothing() {
        use std::hint::black_box;

        use crate::test_allocations::allocations;

        const DIALS: usize = 64;
        let new_backend = |id: &str, port: u16| {
            Rc::new(RefCell::new(Backend::new(
                id,
                SocketAddr::from(([127, 0, 0, 1], port)),
                None,
                None,
                None,
            )))
        };
        let first = new_backend("redial-first", 7001);
        let second = new_backend("redial-second", 7002);

        let mut registry = BackendRegistry::default();
        // Warm-up: the first dial of each backend interns it.
        let warm = [registry.id_for(&first), registry.id_for(&second)];

        let before = allocations();
        for _ in 0..DIALS {
            black_box(registry.id_for(black_box(&first)));
            black_box(registry.id_for(black_box(&second)));
        }
        let allocated = allocations() - before;
        assert_eq!(
            allocated, 0,
            "{DIALS} redials of two interned backends made {allocated} heap \
             allocations, expected none"
        );

        // The redial still names the right slot, id and address.
        let again = registry.id_for(&second);
        assert_eq!(again, warm[1]);
        assert_eq!(&*again.backend_id, "redial-second");
        assert_eq!(again.address, SocketAddr::from(([127, 0, 0, 1], 7002)));
        assert_ne!(warm[0].slot(), warm[1].slot());
    }

    /// #1610: a session's first interned backend sizes the registry for one
    /// entry, not the four a first `Vec::push` reserves.
    ///
    /// The interning pays for the entry and for the `Rc<str>` copy of its id,
    /// and for nothing else; the id copy is measured on its own, so the
    /// assertion carries no size literal.
    ///
    /// TO SEE THIS RED: drop the `reserve_exact(1)` in
    /// `BackendRegistry::name`. The first entry then allocates four
    /// `RegistryEntry` slots.
    #[test]
    fn the_first_interned_backend_sizes_the_registry_for_one() {
        use crate::test_allocations::bytes;

        let backend = Rc::new(RefCell::new(Backend::new(
            "interned-first",
            SocketAddr::from(([127, 0, 0, 1], 7003)),
            None,
            None,
            None,
        )));
        let before = bytes();
        let id_copy: Rc<str> = Rc::from(backend.borrow().backend_id.as_str());
        let id_bytes = bytes() - before;
        drop(id_copy);

        let mut registry = BackendRegistry::default();
        let before = bytes();
        let id = registry.id_for(&backend);
        let interned = bytes() - before;

        assert_eq!(
            interned,
            std::mem::size_of::<RegistryEntry>() + id_bytes,
            "the first interned backend must size the registry for one entry"
        );
        assert_eq!(&*id.backend_id, "interned-first");
    }

    /// The configuration adds and removes a backend 1,000 times while one client stays, and
    /// each of them serves it once. The session keeps none of them, and its table does not
    /// grow. What the last one was called stays known, for a `CloseSessions` order.
    ///
    /// TO SEE THIS RED: in `BackendRegistry::name`, never take the slot of a backend that is
    /// gone. The table ends with 1,000 entries.
    #[test]
    fn a_registry_keeps_no_backend_that_is_gone() {
        let no_connection =
            router::BackendConnections::<crate::transport::MemoryTransport>::default();
        let mut registry = BackendRegistry::default();
        for round in 0..1000 {
            let backend = Rc::new(RefCell::new(Backend::new(
                &format!("round-{round}"),
                SocketAddr::from(([127, 0, 0, 1], 7005)),
                None,
                None,
                None,
            )));
            let id = registry.id_for(&backend);
            registry.bind_cluster(&id, &ClusterId::from("reloaded"));
            assert!(
                registry
                    .handle(&id)
                    .is_some_and(|it| Rc::ptr_eq(it, &backend))
            );
            registry.last_rested = Some(id.slot());
            registry.release_unused(&no_connection);
            assert_eq!(
                Rc::strong_count(&backend),
                1,
                "it is that of the configuration"
            );
            drop(backend);
            let name = |backend_id: &str| crate::SessionTarget {
                cluster_id: "reloaded".to_owned(),
                backend_id: Some(backend_id.to_owned()),
                address: None,
            };
            assert!(registry.last_rested_matches(&name(&format!("round-{round}"))));
            assert!(!registry.last_rested_matches(&name("round-none")));
        }
        assert_eq!(registry.kept, 0);
        assert!(
            registry.entries.len() <= 2,
            "{} entries",
            registry.entries.len()
        );
    }

    /// #1985: what the core observes on a backend connection reaches the
    /// backend's passive detection through the delta drain, and only what
    /// the connection's `observe` asks for is recorded at all: under the
    /// default `connect` nothing is pushed.
    ///
    /// TO SEE THIS RED: make `BackendId::observes` answer true for
    /// `ResponseStatus` under every mode; the `connect` connection then
    /// queues a delta.
    #[test]
    fn observed_responses_drive_passive_detection_through_the_drain() {
        use crate::backends::{BackendMap, PassiveDetection};
        use sozu_command::proto::command::OnError;

        let backends = RefCell::new(BackendMap::new());
        let backend = Rc::new(RefCell::new(Backend::new(
            "observed",
            SocketAddr::from(([127, 0, 0, 1], 7004)),
            None,
            None,
            None,
        )));
        backend
            .borrow_mut()
            .set_passive_detection(PassiveDetection {
                error_limit: 2,
                on_error: OnError::Backoff,
                observe: ObserveMode::Layer7,
            });
        let mut registry = BackendRegistry::default();
        let mut id = registry.id_for(&backend);
        let now = Instant::now();
        let mut deltas = Vec::new();

        assert_eq!(
            id.observe,
            ObserveMode::Connect,
            "a minted id observes nothing"
        );
        id.observe_into(&mut deltas, Observation::ResponseStatus(503), now);
        id.observe_into(&mut deltas, Observation::ExchangeBroken, now);
        assert!(deltas.is_empty(), "connect records no observation");

        id.observe = ObserveMode::Layer7;
        id.observe_into(&mut deltas, Observation::ResponseComplete, now);
        assert!(
            deltas.is_empty(),
            "layer7 waits for the status, not the body"
        );
        id.observe_into(&mut deltas, Observation::ResponseStatus(503), now);
        registry.apply_all(&mut deltas, &backends);
        assert_eq!(backend.borrow().retry_policy.current_tries(), 1);
        assert!(deltas.is_empty(), "the drain empties the ledger");

        id.observe_into(&mut deltas, Observation::ResponseStatus(404), now);
        registry.apply_all(&mut deltas, &backends);
        assert_eq!(
            backend.borrow().retry_policy.current_tries(),
            0,
            "a 4xx is the backend answering: a layer-7 success"
        );

        id.observe_into(&mut deltas, Observation::ResponseStatus(502), now);
        id.observe_into(&mut deltas, Observation::ExchangeBroken, now);
        registry.apply_all(&mut deltas, &backends);
        assert!(
            backend.borrow().retry_policy.is_down(),
            "a 5xx then a broken exchange reach the limit of two"
        );
        assert!(!backend.borrow().is_available());
    }

    /// #1613: the first backend entry of a session's reverse index holds its
    /// one stream inline, so linking it allocates nothing. The `HashMap` of
    /// `Vec`s it replaces allocated its table and the entry's vector here —
    /// two allocations, 156 bytes — once per session, so once per request
    /// on a one-request connection. (#1610 had already cut that vector from
    /// four slots to one.)
    ///
    /// TO SEE THIS RED: in `LinkedStreams::push`, spill into the `Vec` on
    /// the first link as well (1 allocation); or in
    /// `InlineTokenMap::get_or_insert_with`, send every token to `rest`
    /// (the `BTreeMap` leaf is allocated).
    #[test]
    fn a_new_backend_entry_in_the_reverse_index_is_sized_for_one_stream() {
        use crate::test_allocations::{allocations, bytes};

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));

        let (before, before_bytes) = (allocations(), bytes());
        mux.context.link_stream(0, Token(1));
        let linked = (allocations() - before, bytes() - before_bytes);

        assert_eq!(
            linked,
            (0, 0),
            "the first reverse-index entry must hold its one stream without allocating"
        );
        assert_eq!(
            mux.context
                .backend_streams
                .get(&Token(1))
                .map(|ids| ids.to_vec()),
            Some(vec![0])
        );
    }

    /// The other side of the inline slot: a second stream linked to the same
    /// backend (an H2 backend multiplexing) moves both into one `Vec` sized
    /// for four, in link order — the single 32-byte allocation the `Vec` the
    /// slot replaced made at the same point — and a later link on that
    /// connection reuses it.
    #[test]
    fn a_second_stream_on_one_backend_spills_the_reverse_index_entry_once() {
        use crate::test_allocations::{allocations, bytes};

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let second = mux
            .context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the test pool must hand out a second stream");
        mux.context.link_stream(0, Token(1));

        let (before, before_bytes) = (allocations(), bytes());
        mux.context.link_stream(second, Token(1));
        let spilled = (allocations() - before, bytes() - before_bytes);
        assert_eq!(
            spilled,
            (1, 4 * std::mem::size_of::<GlobalStreamId>()),
            "the second stream must spill both into one four-slot vector"
        );
        assert_eq!(
            mux.context
                .backend_streams
                .get(&Token(1))
                .map(|ids| ids.to_vec()),
            Some(vec![0, second]),
            "the spill must keep the link order"
        );

        mux.context.unlink_stream(0);
        let before = allocations();
        mux.context.link_stream(0, Token(1));
        assert_eq!(
            allocations() - before,
            0,
            "a spilled entry keeps its capacity for the next link (#1583)"
        );
    }

    /// #1613: the wheel handles of the usual session — the frontend's and one
    /// backend's — cost no allocation, because the frontend's is a field of
    /// `MuxTimeouts` and the first backend's is held inline. The
    /// `HashMap<Token, TimeoutContainer>` they replace allocated its table
    /// (one allocation, 340 bytes) once per session.
    ///
    /// Neither core wants a deadline here, so `reschedule` never reaches the
    /// timer wheel, and what is measured is the handles' storage alone.
    ///
    /// TO SEE THIS RED: in `InlineTokenMap::get_or_insert_with`, send every
    /// token to `rest` (the `BTreeMap` leaf is allocated).
    #[test]
    fn a_session_holds_its_frontend_and_first_backend_wheel_handles_without_allocating() {
        use crate::test_allocations::{allocations, bytes};

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let backend_token = Token(1);
        let (mut connection, _backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        connection.clear_timeout();
        mux.frontend.clear_timeout();

        let (before, before_bytes) = (allocations(), bytes());
        mux.router.backends.insert(backend_token, connection);
        mux.reschedule();
        let held = (allocations() - before, bytes() - before_bytes);

        assert_eq!(
            held,
            (0, 0),
            "the frontend and first backend handles must not allocate"
        );
        assert!(
            mux.timeouts.backends.contains_key(&backend_token),
            "the live backend must hold a wheel handle"
        );
    }

    /// Move a client connection built `Connecting` to `Connected`, as the
    /// WRITABLE edge of an established dial does in `Mux::ready_inner`.
    pub(super) fn mark_connected(h1: &mut H1Shell<impl transport::Transport>) {
        let Position::Client(_, _, status) = &mut h1.position else {
            unreachable!("a backend connection is in client position")
        };
        *status = BackendStatus::Connected;
    }

    /// A backend timer that fires while the dial is still `Connecting` is a
    /// connect timeout (sozu-proxy/sozu#1800): no byte reached the backend,
    /// so the request is neither answered 504 nor unlinked here. The
    /// connection is flagged dead as a refused dial is, its streams stay
    /// linked for the `ready` pass that counts the failure and re-links them,
    /// and the session asks for that pass.
    ///
    /// To SEE THIS RED: delete the `Connecting` early return from the
    /// backend-token branch of `Mux::timeout_inner`.
    #[test]
    fn a_connect_timeout_flags_the_dial_dead_instead_of_answering_504() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let mut metrics = SessionMetrics::new(None);
        let backend_token = Token(1);

        let (mut connection, _backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(3));
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        h1.stream = Some(0);
        assert!(
            matches!(
                h1.position,
                Position::Client(_, _, BackendStatus::Connecting(_))
            ),
            "precondition: the dial has not completed"
        );
        park_backend_deadline(&mut connection, Instant::now() - Duration::from_secs(1));
        mux.router.backends.insert(backend_token, connection);
        mux.reschedule();
        mux.context.link_stream(0, backend_token);
        assert!(!mux.has_pending_backend_failure());

        let result = mux.timeout(backend_token, &mut metrics);

        assert_eq!(result, StateResult::Continue, "the session stays open");
        assert!(
            mux.has_pending_backend_failure(),
            "the dial is flagged dead for the ready pass"
        );
        assert_eq!(
            mux.context.streams[0].state,
            StreamState::Linked(backend_token),
            "the stream stays linked until the ready pass re-links it"
        );
        assert_eq!(
            mux.context.streams[0].context.access_log_message, None,
            "no backend_timeout answer"
        );
        assert!(
            mux.context.streams[0].back.blocks.is_empty()
                && mux.context.streams[0].back.out.is_empty(),
            "no default answer was written"
        );
    }

    /// An H1 backend connection on a live loopback socket, plus the peer the
    /// caller must keep alive.
    pub(super) fn test_backend_connection<Front, L>(
        mux: &mut Mux<Front, L>,
        duration: Duration,
    ) -> (Connection<SessionTcpStream>, std::net::TcpStream)
    where
        Front: transport::Transport,
        L: ListenerHandler + L7ListenerHandler,
    {
        let (backend_socket, backend_peer) = connected_socket();
        let backend_address = "127.0.0.1:2".parse().expect("backend address must parse");
        let backend = Rc::new(RefCell::new(Backend::new(
            "test-backend",
            backend_address,
            None,
            None,
            None,
        )));
        // Through the embedder's table, exactly as a real dial does: the
        // handle stops here and the connection carries the opaque id.
        let backend = mux.backend_registry.id_for(&backend);
        let connection = Connection::new_h1_client(
            Ulid::generate(),
            SessionTcpStream::new(backend_socket, mux.session_ulid, Some(backend_address)),
            "test-cluster".into(),
            backend,
            duration,
        );
        (connection, backend_peer)
    }

    /// The loose end flagged as UNVERIFIED in the `poll_timeout` series: in the
    /// backend-token branch of `Mux::timeout`, the backend's timer is consumed
    /// unconditionally but re-armed only when `!should_close`, while the shared
    /// tail can still return `Continue`. If a backend could reach that tail
    /// still holding linked streams, those streams would be left with no
    /// backend timer at all — a lost wakeup.
    ///
    /// It cannot, and this pins the reason: the branch calls
    /// `Connection::end_stream` for every id in `context.backend_streams`.
    /// `ConnectionH2::end_stream` starts with `Context::unlink_stream`;
    /// `ConnectionH1::end_stream` guards `self.stream != Some(stream)` and
    /// returns early first, which is safe only because an H1 connection carries
    /// at most one linked stream and it equals `self.stream` (the comment at
    /// the re-arm site has the full chain). This test sets
    /// `h1.stream = Some(0)` by hand, so it exercises the MATCHED path only —
    /// the mismatch arm is unreached here. It is covered by that invariant plus
    /// the `debug_assert_h1_owns_stream` tripwire that runs at every
    /// `end_stream` call in `Mux::timeout`, not by a test that drives the arm
    /// itself. It drives the exact shape the issue asked for — a backend
    /// stalled after a PARTIAL response (`back.consumed`, not terminated),
    /// which is the arm that sets `should_write` while leaving `should_close`
    /// true, i.e. the arm that skips the re-arm.
    ///
    /// To SEE THIS RED: delete the `self.context.unlink_stream(stream_id);`
    /// from the "forcefully terminate it" arm AND the
    /// `backend.end_stream(stream_id, &mut self.context);` ahead of the arms
    /// of that loop — this arm evicts through both, so either alone still clears
    /// the index. The companion test
    /// `a_completed_backend_response_timeout_unlinks_through_end_stream_alone`
    /// covers the arm where `end_stream` IS the sole eviction.
    #[test]
    fn a_backend_timeout_leaves_no_linked_stream_behind_on_the_close_path() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let mut metrics = SessionMetrics::new(None);
        let backend_token = Token(1);

        let (mut connection, _backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        h1.stream = Some(0);
        // A backend that has sent part of a response is connected. Left
        // `Connecting`, as `new_h1_client` builds it, the timer would be a
        // connect timeout, which fails the request over instead
        // (sozu-proxy/sozu#1800).
        mark_connected(h1);
        // Due, not early: the entry really elapsed.
        park_backend_deadline(&mut connection, Instant::now() - Duration::from_secs(1));
        mux.router.backends.insert(backend_token, connection);
        mux.reschedule();

        mux.context.link_stream(0, backend_token);
        // A response that started but never finished.
        mux.context.streams[0].back.consumed = true;
        assert_eq!(
            mux.context
                .backend_streams
                .get(&backend_token)
                .map(|ids| ids.len()),
            Some(1),
            "precondition: the backend carries exactly one linked stream"
        );

        let _ = mux.timeout(backend_token, &mut metrics);

        assert!(
            mux.context
                .backend_streams
                .get(&backend_token)
                .is_none_or(|ids| ids.is_empty()),
            "every stream linked to a timed-out backend must be unlinked before \
             the shared tail runs, because the tail may return Continue with \
             only the frontend timer re-armed"
        );
        assert_eq!(
            mux.context.streams[0].context.access_log_message,
            Some("backend_response_timeout"),
            "precondition: this is the partial-response arm, the one that \
             leaves should_close true and therefore skips the backend re-arm"
        );
    }

    /// A frontend whose stream 0 is linked to a connected H1 backend, with a
    /// response in progress (`back.consumed`, not terminated). `queued`
    /// leaves response bytes waiting for the client; the two deadlines are
    /// staged exactly. Shared by the sozu-proxy/sozu#1906 timeout tests.
    fn mux_with_response_in_progress(
        pool: &Rc<RefCell<Pool>>,
        queued: bool,
        frontend_deadline: Instant,
        backend_deadline: Instant,
    ) -> (
        Mux<mio::net::TcpStream, test_support::TestListener>,
        Token,
        std::net::TcpStream,
        std::net::TcpStream,
    ) {
        let (mut mux, peer) = h1_mux_with_idle_stream(pool, Duration::from_secs(60));
        let backend_token = Token(1);
        let (mut connection, backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        h1.stream = Some(0);
        mark_connected(h1);
        park_backend_deadline(&mut connection, backend_deadline);
        mux.router.backends.insert(backend_token, connection);
        mux.context.link_stream(0, backend_token);
        mux.context.streams[0].back.consumed = true;
        if queued {
            mux.context.streams[0]
                .back
                .out
                .push_back(kawa::OutBlock::Store(kawa::Store::Static(b"pending")));
        }
        arm_frontend_at(&mut mux, Some(frontend_deadline));
        (mux, backend_token, peer, backend_peer)
    }

    /// A backend timeout on a response whose bytes wait for a slow client
    /// does not cut it: Sōzu stopped reading that backend itself, so the
    /// backend is not inactive. The stream stays linked, the backend is
    /// re-armed, and the FRONTEND deadline is left exactly where it was, so
    /// a client that stopped reading still meets `front_timeout`
    /// (sozu-proxy/sozu#1906).
    ///
    /// To SEE THIS RED: drop the `response_waits_on_client` arm of the
    /// backend-timeout branch of `Mux::timeout_inner` — the stream is cut
    /// with `backend_response_timeout` — or drop its early
    /// `return StateResult::Continue`, and the frontend deadline moves.
    #[test]
    fn a_backend_timeout_defers_to_the_client_while_response_bytes_wait_for_it() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let frontend_deadline = Instant::now() + Duration::from_secs(45);
        let (mut mux, backend_token, _peer, _backend_peer) = mux_with_response_in_progress(
            &pool,
            true,
            frontend_deadline,
            Instant::now() - Duration::from_secs(1),
        );
        mux.reschedule();
        let mut metrics = SessionMetrics::new(None);

        let before = Instant::now();
        let result = mux.timeout(backend_token, &mut metrics);

        assert_eq!(result, StateResult::Continue);
        assert_eq!(
            mux.context.streams[0].state,
            StreamState::Linked(backend_token),
            "a response waiting on the client must stay linked to its backend"
        );
        assert_eq!(mux.context.streams[0].context.access_log_message, None);
        assert!(
            mux.router
                .backends
                .get(&backend_token)
                .and_then(|backend| backend.poll_timeout())
                .is_some_and(|deadline| deadline > before),
            "the deferred backend timer must be re-armed"
        );
        assert_eq!(
            mux.frontend.poll_timeout(),
            Some(frontend_deadline),
            "a deferral must not push the frontend deadline out"
        );
    }

    /// A frontend timeout on a response the client has fully taken does not
    /// cut it: the response waits on its backend, and `back_timeout` bounds
    /// that wait. The stream stays linked to its backend and the frontend is
    /// re-armed (sozu-proxy/sozu#1906).
    ///
    /// To SEE THIS RED: drop the `!response_waits_on_client` arm of the
    /// frontend-timeout branch of `Mux::timeout_inner`.
    #[test]
    fn a_frontend_timeout_defers_to_the_backend_while_the_client_waits_on_it() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, backend_token, _peer, _backend_peer) = mux_with_response_in_progress(
            &pool,
            false,
            Instant::now() - Duration::from_secs(1),
            Instant::now() + Duration::from_secs(20),
        );
        let mut metrics = SessionMetrics::new(None);

        let before = Instant::now();
        let result = mux.timeout(Token(0), &mut metrics);

        assert_eq!(result, StateResult::Continue);
        assert_eq!(
            mux.context.streams[0].state,
            StreamState::Linked(backend_token),
            "a response waiting on its backend must stay linked"
        );
        assert_eq!(mux.context.streams[0].context.access_log_message, None);
        assert!(
            mux.frontend
                .poll_timeout()
                .is_some_and(|deadline| deadline > before),
            "the deferred frontend timer must be re-armed"
        );
    }

    /// The complement: a frontend timeout on a response whose bytes wait for
    /// the client still cuts it, so a client that stopped reading cannot
    /// hold the session through the backend-side deferral
    /// (sozu-proxy/sozu#1906).
    #[test]
    fn a_frontend_timeout_still_cuts_a_response_waiting_on_the_client() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, backend_token, _peer, _backend_peer) = mux_with_response_in_progress(
            &pool,
            true,
            Instant::now() - Duration::from_secs(1),
            Instant::now() + Duration::from_secs(20),
        );
        let mut metrics = SessionMetrics::new(None);

        let _ = mux.timeout(Token(0), &mut metrics);

        assert_eq!(
            mux.context.streams[0].context.access_log_message,
            Some("client_timeout_during_response")
        );
        assert_ne!(
            mux.context.streams[0].state,
            StreamState::Linked(backend_token),
            "the cut stream must be unlinked"
        );
    }

    /// An interim head whose last bytes wait in the frontend connection is
    /// not a finished response: the frontend timeout leaves the stream to its
    /// backend, which owes the response, or ends it with a word to the client
    /// when the backend sent more behind that head.
    ///
    /// To SEE THIS RED: ask `is_terminated` instead of `holds_whole_response`
    /// in the frontend-timeout branch of `Mux::timeout_inner`: both streams
    /// are cut in silence. Drop the bytes held behind an interim head from
    /// `response_waits_on_client` and the second one is never cut, each timer
    /// leaving it to the other.
    #[test]
    fn a_frontend_timeout_does_not_take_an_interim_head_for_the_response() {
        const EARLY_HINTS: &[u8] = b"HTTP/1.1 103 Early Hints\r\n\r\n";
        for behind in [&b""[..], b"HTTP/1.1 204 No Content\r\n\r\n"] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, backend_token, _peer, _backend_peer) = mux_with_response_in_progress(
                &pool,
                false,
                Instant::now() - Duration::from_secs(1),
                Instant::now() + Duration::from_secs(20),
            );
            let back = &mut mux.context.streams[0].back;
            for bytes in [EARLY_HINTS, behind] {
                back.storage.space()[..bytes.len()].copy_from_slice(bytes);
                back.storage.fill(bytes.len());
                kawa::h1::parse(back, &mut kawa::h1::NoCallbacks);
            }
            back.prepare(&mut kawa::h1::BlockConverter);
            back.consume(EARLY_HINTS.len());
            assert!(back.is_completed() && back.is_terminated(), "premise");
            assert_eq!(holds_bytes_behind_interim_head(back), !behind.is_empty());
            let mut metrics = SessionMetrics::new(None);

            let result = mux.timeout(Token(0), &mut metrics);

            let stream = &mux.context.streams[0];
            let linked = stream.state == StreamState::Linked(backend_token);
            if behind.is_empty() {
                assert_eq!(result, StateResult::Continue);
                assert!(linked, "the backend still owes the response");
                assert_eq!(stream.context.access_log_message, None);
            } else {
                assert!(!linked, "the client is what the response waits for");
                assert_eq!(
                    stream.context.access_log_message,
                    Some("client_timeout_during_response")
                );
            }
        }
    }

    /// A session whose sockets are in memory.
    type MemoryMux = super::Mux<
        crate::transport::MemoryTransport,
        test_support::TestListener,
        crate::transport::MemoryTransport,
    >;

    /// The backend of [`memory_exchange`].
    const MEMORY_BACKEND: Token = Token(1);

    /// A session whose client asked for `/`, over HTTP/2 if `front_http2`, in the
    /// slot answered. Its backend has that request, over HTTP/2 if `back_http2`.
    fn memory_exchange(
        pool: &Rc<RefCell<Pool>>,
        front_http2: bool,
        back_http2: bool,
    ) -> (MemoryMux, GlobalStreamId) {
        let mut mux = memory_client(pool, front_http2, &memory_request(front_http2, 1));
        let slot = memory_dial(&mut mux, pool, back_http2, MEMORY_BACKEND);
        (mux, slot)
    }

    /// A request for `/`, over HTTP/2 if `http2`, then on `wire_stream`.
    fn memory_request(http2: bool, wire_stream: u32) -> Vec<u8> {
        if http2 {
            h2_get_frame(
                &mut crate::protocol::mux::hpack::Encoder::new(),
                wire_stream,
                b"/",
            )
        } else {
            b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n".to_vec()
        }
    }

    /// A session whose client sent `bytes`, over HTTP/2 if `http2`, then behind what
    /// starts such a connection. It read them, and no request has a backend yet.
    fn memory_client(pool: &Rc<RefCell<Pool>>, http2: bool, bytes: &[u8]) -> MemoryMux {
        if http2 {
            let settings = &[0, 0, 0, 4, 0, 0, 0, 0, 0][..];
            memory_session(pool, http2, [H2_PREFACE, settings, bytes].concat())
        } else {
            memory_session(pool, http2, bytes.to_vec())
        }
    }

    const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

    /// A session, over HTTP/2 if `http2`, that read `bytes`, the first ones of its
    /// client.
    fn memory_session(pool: &Rc<RefCell<Pool>>, http2: bool, bytes: Vec<u8>) -> MemoryMux {
        let socket = |arrived| crate::transport::MemoryTransport {
            arrived,
            room: usize::MAX,
            ..Default::default()
        };
        let setup = MuxSetup {
            frontend_token: Token(0),
            context: test_context(pool),
            timeout: TimeoutContainer::new_empty(STAGED_FRONT_TIMEOUT),
            backends: Rc::default(),
            configured_frontend_timeout: STAGED_FRONT_TIMEOUT,
            configured_backend_timeout: STAGED_BACK_TIMEOUT,
            configured_connect_timeout: STAGED_BACK_TIMEOUT,
        };
        let mux = if http2 {
            setup.http2(socket(bytes))
        } else {
            setup.http1(socket(bytes), Ulid::generate())
        };
        let mut mux: MemoryMux = mux.expect("the pool has free buffers");
        memory_io(&mut mux);
        mux
    }

    /// Have the session read and write, as `Mux::ready` does, without the end of that
    /// pass: it routes the requests, and [`memory_dial`] stands for it here.
    fn memory_io(mux: &mut MemoryMux) {
        for _ in 0..16 {
            mux.frontend.readiness_mut().event = Ready::READABLE | Ready::WRITABLE;
            let work = mux.frontend.readiness().filter_interest();
            if work.is_writable() {
                let endpoint = EndpointClient(&mut mux.router);
                mux.frontend.writable(&mut mux.context, endpoint);
            } else if work.is_readable() {
                let endpoint = EndpointClient(&mut mux.router);
                mux.frontend.readable(&mut mux.context, endpoint);
            }
            for (_, backend) in &mut mux.router.backends {
                backend.readiness_mut().event = Ready::READABLE;
                if backend.readiness().filter_interest().is_readable() {
                    let endpoint = EndpointServer(&mut mux.frontend);
                    backend.readable(&mut mux.context, endpoint);
                }
            }
        }
    }

    /// Send the next request that waits, whose slot is answered, to a new backend
    /// behind `token`, over HTTP/2 if `http2`.
    fn memory_dial(
        mux: &mut MemoryMux,
        pool: &Rc<RefCell<Pool>>,
        http2: bool,
        token: Token,
    ) -> GlobalStreamId {
        let socket = crate::transport::MemoryTransport {
            room: usize::MAX,
            ..Default::default()
        };
        let address = "192.0.2.1:80".parse().expect("a valid address");
        let connection = if http2 {
            connected_h2_backend(mux, pool, address, socket)
        } else {
            memory_h1_backend(mux, address, socket)
        };
        memory_send(mux, connection, token)
    }

    /// A connection to an HTTP/1.1 backend at `address`, over `socket`.
    fn memory_h1_backend(
        mux: &mut MemoryMux,
        address: SocketAddr,
        socket: crate::transport::MemoryTransport,
    ) -> Connection<crate::transport::MemoryTransport> {
        let backend = Backend::new("test-backend", address, None, None, None);
        let backend = mux.backend_registry.id_for(&Rc::new(RefCell::new(backend)));
        let mut connection = Connection::new_h1_client(
            mux.session_ulid,
            socket,
            "test-cluster".into(),
            backend,
            STAGED_BACK_TIMEOUT,
        );
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        mark_connected(h1);
        connection
    }

    /// Send the next request that waits, whose slot is answered, over `connection`.
    fn memory_send(
        mux: &mut MemoryMux,
        mut connection: Connection<crate::transport::MemoryTransport>,
        token: Token,
    ) -> GlobalStreamId {
        let slot = mux.context.pending_links.pop_front();
        let slot = slot.expect("premise: the request was read");
        let already_sent = connection.socket_handler_mut().sent.len();
        assert!(
            connection.start_stream(slot, &mut mux.context),
            "premise: the backend takes the stream"
        );
        attach_backend(mux, slot, token, connection);
        memory_pass(mux, usize::MAX);
        let connection = mux.router.backends.get_mut(&token);
        let connection = connection.expect("the session keeps its backend");
        assert!(
            connection.socket_handler_mut().sent.len() > already_sent,
            "premise: the backend has the request"
        );
        slot
    }

    fn memory_backend(mux: &mut MemoryMux) -> &mut Connection<crate::transport::MemoryTransport> {
        let backend = mux.router.backends.get_mut(&MEMORY_BACKEND);
        backend.expect("the session keeps its backend")
    }

    /// Give the client `room` more bytes, and let the session run.
    fn memory_pass(mux: &mut MemoryMux, room: usize) {
        mux.frontend.socket_handler_mut().room = room;
        assert_eq!(memory_turn(mux), SessionResult::Continue);
    }

    /// Let the session run, with an event on each of its sockets.
    fn memory_turn(mux: &mut MemoryMux) -> SessionResult {
        let backends: Vec<Token> = mux
            .router
            .backends
            .iter()
            .map(|(token, _)| *token)
            .collect();
        for token in std::iter::once(Token(0)).chain(backends) {
            mux.update_readiness(token, Ready::READABLE | Ready::WRITABLE);
        }
        mux.ready(
            Rc::new(RefCell::new(NoDialSession)),
            Rc::new(RefCell::new(RemoveOnlyProxy)),
            &mut SessionMetrics::new(None),
        )
    }

    /// What a backend answers on its first stream, in pieces of 1000 octets: over
    /// HTTP/2, or over HTTP/1.1 with chunks or up to the end of the connection.
    fn memory_responses(body: usize) -> [(&'static str, Vec<u8>); 3] {
        let piece = [b'r'; 1000];
        let mut http2 = vec![0, 0, 0, 4, 0, 0, 0, 0, 0];
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let block = encoder.encode([(&b":status"[..], &b"200"[..])]);
        http2.extend_from_slice(&(block.len() as u32).to_be_bytes()[1..]);
        http2.extend([1, parser::FLAG_END_HEADERS, 0, 0, 0, 1]);
        http2.extend_from_slice(&block);
        let mut chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        let mut until_close = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        for _ in 0..body / piece.len() {
            http2.extend([0, 3, 0xe8, 0, 0, 0, 0, 0, 1]);
            http2.extend(piece);
            chunked.extend(b"3e8\r\n");
            chunked.extend(piece);
            chunked.extend(b"\r\n");
            until_close.extend(piece);
        }
        http2.extend([0, 0, 0, 0, parser::FLAG_END_STREAM, 0, 0, 0, 1]);
        chunked.extend(b"0\r\n\r\n");
        [
            ("http2", http2),
            ("chunked", chunked),
            ("until close", until_close),
        ]
    }

    /// A client awaits its first request until all of its head is there, and never again:
    /// not while the answer comes, nor behind it. Nor does one that made a mistake, or
    /// that said that it leaves.
    ///
    /// TO SEE THIS RED: in `Mux::awaits_first_request`, leave out the requests that were
    /// served, or the state of the streams. In `ConnectionH2::awaits_first_stream`
    /// (`crates/proto/src/protocol/mux/h2.rs`), leave out the drain.
    #[test]
    fn a_client_awaits_its_first_request_until_it_has_sent_it() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        for http2 in [false, true] {
            let awaits = |bytes: &[u8]| memory_client(&pool, http2, bytes).awaits_first_request();
            let request = memory_request(http2, 1);
            // A stream begins behind the nine bytes of the header of its first frame.
            let begun = if http2 { 9 } else { request.len() };
            assert!(awaits(b""), "http2={http2}");
            assert!(awaits(&request[..begun - 1]), "http2={http2}");
            assert!(!awaits(&request[..begun]), "http2={http2}");

            let (mut mux, _) = memory_exchange(&pool, http2, false);
            assert!(!mux.awaits_first_request(), "in flight, http2={http2}");
            let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
            memory_backend(&mut mux).socket_handler_mut().arrived = answer.to_vec();
            memory_pass(&mut mux, usize::MAX);
            let streams = &mux.context.streams;
            let is_over =
                |stream: &Stream| matches!(stream.state, StreamState::Idle | StreamState::Recycle);
            assert!(
                streams.iter().all(is_over),
                "premise: answered, http2={http2}"
            );
            assert!(!mux.awaits_first_request(), "answered, http2={http2}");
        }

        let no_host = b"GET / HTTP/1.1\r\n\r\n";
        assert!(!memory_client(&pool, false, no_host).awaits_first_request());
        let goaway = [0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(!memory_client(&pool, true, &goaway).awaits_first_request());
    }

    /// A client sends SETTINGS while its socket has no room for its response, whose
    /// end waits in the socket of a backend that hung up. The frames that go in front
    /// of the acknowledgement make room in the buffer of the response, and the backend
    /// reads on. It was closed instead, and the client got the beginning of its
    /// response, then a reset.
    ///
    /// TO SEE THIS RED: remove the `resume_backends` behind the frontend read in
    /// `Mux::ready_inner`.
    #[test]
    fn settings_do_not_cut_the_response_of_a_backend_that_hung_up() {
        const BODY: usize = 20_000;

        let mut wrong = Vec::new();
        for (hung_up, settings) in [(false, false), (false, true), (true, false), (true, true)] {
            for (framing, response) in memory_responses(BODY) {
                let case = format!("{framing}, hung_up={hung_up}, settings={settings}");
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
                let (mut mux, _) = memory_exchange(&pool, true, framing == "http2");
                // The write cuts the head, and what is encoded behind it keeps the
                // buffer of the response full. An HTTP/2 backend is read one frame at
                // a time: only the head is encoded by then, the rest by the next write.
                memory_backend(&mut mux).socket_handler_mut().arrived = response;
                memory_pass(&mut mux, 5);
                if framing == "http2" {
                    memory_pass(&mut mux, 100);
                }
                if hung_up {
                    memory_backend(&mut mux).socket_handler_mut().ended = true;
                    mux.update_readiness(MEMORY_BACKEND, Ready::READABLE | Ready::HUP);
                }
                memory_pass(&mut mux, 0);
                let left = memory_backend(&mut mux).socket_handler_mut().arrived.len();
                assert!(left > 0, "premise: the backend waits for room, {case}");

                if settings {
                    let client = mux.frontend.socket_handler_mut();
                    client.arrived.extend([0, 0, 0, 4, 0, 0, 0, 0, 0]);
                }
                // The SETTINGS come before the client makes room.
                for (room, event) in [
                    (0, Ready::READABLE),
                    (usize::MAX, Ready::READABLE | Ready::WRITABLE),
                    (usize::MAX, Ready::READABLE | Ready::WRITABLE),
                ] {
                    mux.frontend.socket_handler_mut().room = room;
                    mux.update_readiness(Token(0), event);
                    let result = mux.ready(
                        Rc::new(RefCell::new(NoDialSession)),
                        Rc::new(RefCell::new(RemoveOnlyProxy)),
                        &mut SessionMetrics::new(None),
                    );
                    assert_eq!(result, SessionResult::Continue, "{case}");
                    // With nothing else to make room, the backend reads on at once.
                    if settings && !hung_up && room == 0 {
                        let waits = memory_backend(&mut mux).socket_handler_mut().arrived.len();
                        if waits >= left {
                            wrong.push(format!("{case}: the SETTINGS made no room"));
                        }
                    }
                }

                let sent = &mux.frontend.socket_handler_mut().sent;
                let body = h2_stream_data(sent, 1).len();
                let ended = h2_stream_ended(sent, 1);
                let resets = h2_reset_codes(sent, 1);
                let ends = hung_up || framing != "until close";
                if (body, ended, resets.is_empty()) != (BODY, ends, true) {
                    wrong.push(format!(
                        "{case}: {body} octets, ended={ended}, resets={resets:?}"
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A backend that takes nothing of an upload sends SETTINGS, then answers. The
    /// frames that wait for its socket go in front of the acknowledgement. They can
    /// fill a whole buffer of output, but it is not the backend that made them: it
    /// is read on. It was not, until it would read again, and the client got a 504
    /// in place of the answer.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::output_is_full`
    /// (`crates/proto/src/protocol/mux/h2.rs`), compare `self.output.len()` with the
    /// cap.
    #[test]
    fn settings_of_a_backend_that_takes_no_upload_do_not_hide_its_answer() {
        /// Room for one DATA frame of the largest size, header included.
        const BUFFER: usize = 16_393;
        const SETTINGS: &[u8] = &[0, 0, 0, 4, 0, 0, 0, 0, 0];
        const PING: &[u8] = b"\0\0\x08\x06\0\0\0\0\0pingpong";

        let mut wrong = Vec::new();
        // One DATA frame the socket takes nothing of, and small ones behind a cut one.
        for (piece, room) in [(16_384, 0), (100, 1), (9, 1)] {
            for settings in [false, true] {
                let case = format!("piece={piece}, settings={settings}");
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, BUFFER)));
                let mut encoder = crate::protocol::mux::hpack::Encoder::new();
                let mut upload = h2_get_frame(&mut encoder, 1, b"/upload");
                upload[4] = parser::FLAG_END_HEADERS;
                let mut mux = memory_client(&pool, true, &upload);
                memory_dial(&mut mux, &pool, true, MEMORY_BACKEND);
                let backend = memory_backend(&mut mux).socket_handler_mut();
                backend.arrived.extend(SETTINGS);
                memory_pass(&mut mux, usize::MAX);

                // The request takes all the pieces it has room for before the backend
                // is written to.
                let client = mux.frontend.socket_handler_mut();
                for _ in 0..BUFFER / piece {
                    client.arrived.extend(&(piece as u32).to_be_bytes()[1..]);
                    client.arrived.extend([0, 0, 0, 0, 0, 1]);
                    client.arrived.extend(std::iter::repeat_n(b'u', piece));
                }
                while !mux.frontend.socket_handler_mut().arrived.is_empty() {
                    mux.frontend.readiness_mut().event = Ready::READABLE;
                    if !mux.frontend.readiness().filter_interest().is_readable() {
                        break;
                    }
                    let endpoint = EndpointClient(&mut mux.router);
                    mux.frontend.readable(&mut mux.context, endpoint);
                }
                for room in [room, 0] {
                    memory_backend(&mut mux).socket_handler_mut().room = room;
                    memory_pass(&mut mux, usize::MAX);
                }
                let parked: usize = mux.context.streams[0]
                    .front
                    .out
                    .iter()
                    .map(|block| match block {
                        kawa::OutBlock::Delimiter => 0,
                        kawa::OutBlock::Store(store) => store.len(),
                    })
                    .sum();
                let Connection::H2(h2) = memory_backend(&mut mux) else {
                    unreachable!("an HTTP/2 backend")
                };
                let cap = h2.core.zero.storage.capacity();
                assert!(
                    parked + serializer::SETTINGS_ACKNOWLEDGEMENT.len() >= cap,
                    "premise: {parked} octets and an acknowledgement reach the read cap of \
                     {cap}, {case}"
                );

                let mut encoder = crate::protocol::mux::hpack::Encoder::new();
                let block = encoder.encode([(&b":status"[..], &b"413"[..])]);
                let backend = memory_backend(&mut mux).socket_handler_mut();
                if settings {
                    backend.arrived.extend(SETTINGS);
                }
                backend.arrived.extend([0, 0, block.len() as u8]);
                let flags = parser::FLAG_END_HEADERS;
                backend.arrived.extend([1, flags, 0, 0, 0, 1]);
                backend.arrived.extend(&block);
                let flags = parser::FLAG_END_STREAM;
                backend
                    .arrived
                    .extend([0, 0, 2, 0, flags, 0, 0, 0, 1, b'n', b'o']);
                backend.arrived.extend(PING);
                for _ in 0..4 {
                    memory_pass(&mut mux, usize::MAX);
                }

                let unread = memory_backend(&mut mux).socket_handler_mut().arrived.len();
                let sent = &mux.frontend.socket_handler_mut().sent;
                let answer = h2_stream_data(sent, 1);
                if (unread, &answer[..]) != (0, b"no") {
                    wrong.push(format!("{case}: {unread} octets unread, answer={answer:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A backend may send an interim head and its final response at once. What
    /// follows the interim head waits until the client has that head, and each
    /// write of it leaves room, which the next bytes of the backend fill. By the
    /// time all of the head has left, the response can fill the buffer from its
    /// very start: it is parsed then, although there is no room for a read.
    ///
    /// Only a read had it parsed. The response stayed there until the backend's
    /// timeout, and the client got a 504.
    ///
    /// TO SEE THIS RED: answer `Done` for every full buffer in
    /// `ConnectionH1::poll_read_target` (`crates/proto/src/protocol/mux/h1.rs`).
    #[test]
    fn a_response_that_fills_the_buffer_behind_an_interim_head_is_delivered() {
        const BODY: usize = 40_000;

        // Longer than half of the buffer, so that an HTTP/1.1 client makes room
        // before it has the whole head.
        let link = "a".repeat(10_000);
        let mut response = format!(
            "HTTP/1.1 103 Early Hints\r\nLink: {link}\r\n\r\n\
             HTTP/1.1 200 OK\r\nContent-Length: {BODY}\r\n\r\n"
        )
        .into_bytes();
        response.resize(response.len() + BODY, b'b');

        for http2 in [true, false] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, slot) = memory_exchange(&pool, http2, false);
            memory_backend(&mut mux).socket_handler_mut().arrived = response.clone();
            // The head leaves in three times. HTTP/2 keeps the rest of a frame
            // apart, so that nothing of it is left in the stream after the first.
            memory_pass(&mut mux, 100);
            let rest = mux.context.streams[slot].back.as_io_slice();
            let rest: usize = rest.iter().map(|slice| slice.len()).sum();
            memory_pass(&mut mux, rest.saturating_sub(2));
            memory_pass(&mut mux, usize::MAX);

            let sent = &mux.frontend.socket_handler_mut().sent;
            let body = if http2 {
                assert!(h2_stream_ended(sent, 1), "the response is whole");
                h2_stream_data(sent, 1)
            } else {
                let start = sent.len().saturating_sub(BODY);
                sent[start..].to_vec()
            };
            assert_eq!(body, vec![b'b'; BODY], "http2: {http2}");
        }
    }

    /// The parser keeps nothing of the `HTTP/1.1 ` in front of a head: one that is longer
    /// than a buffer by these nine bytes fits. When it waits behind an interim head, it
    /// fills the buffer before it is parsed, and its end stays in the socket. That end is
    /// read once the parser has made room.
    ///
    /// No write makes that room, so nothing resumed the read. The client got a 502 from a
    /// backend that had closed behind its response, and a 504 from another one, once its
    /// timeout had passed.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_read` (`crates/proto/src/protocol/mux/h1.rs`),
    /// drop the `signal_pending_read` of a pass that found no room to read.
    #[test]
    fn a_head_that_fits_without_its_version_is_delivered_behind_an_interim_head() {
        const BUFFER: usize = 16384;
        let hint = "a".repeat(10_000);
        let interim = format!("HTTP/1.1 103 Early Hints\r\nLink: {hint}\r\n\r\n");
        let head = |filler: &str| {
            format!("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Long: {filler}\r\n\r\n")
        };

        for (http2, closes) in [(true, false), (true, true), (false, false), (false, true)] {
            for (length, fits) in [(0, true), (1, true), (9, true), (10, false)] {
                let filler = "b".repeat(BUFFER + length - head("").len());
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, BUFFER)));
                let (mut mux, slot) = memory_exchange(&pool, http2, false);
                let backend = memory_backend(&mut mux);
                let response = [&interim, &head(&filler), "hello"].concat();
                backend.socket_handler_mut().arrived = response.into_bytes();
                if closes {
                    backend.socket_handler_mut().ended = true;
                    backend.readiness_mut().event.insert(Ready::HUP);
                }
                // As above, the interim head leaves in three times.
                memory_pass(&mut mux, 100);
                let rest = mux.context.streams[slot].back.as_io_slice();
                let rest: usize = rest.iter().map(|slice| slice.len()).sum();
                memory_pass(&mut mux, rest.saturating_sub(2));
                memory_pass(&mut mux, usize::MAX);

                let sent = &mux.frontend.socket_handler_mut().sent;
                let whole = if http2 {
                    h2_stream_ended(sent, 1) && h2_stream_data(sent, 1) == b"hello"
                } else {
                    let filled = sent.iter().filter(|byte| **byte == b'b').count();
                    filled >= filler.len() && sent.ends_with(b"\r\n\r\nhello")
                };
                let case = format!("{length} more, http2: {http2}, closes: {closes}");
                assert_eq!(whole, fits, "{case}");
                let page = sent.windows(5).any(|bytes| bytes == b" 507 ");
                assert_eq!(page, !fits && !http2, "{case}");
            }
        }
    }

    /// A backend may send its response without reading what sozu tells it
    /// meanwhile, a WINDOW_UPDATE for each DATA frame. Past one buffer of those,
    /// sozu reads no more until some have left. None ever does once the backend
    /// has left: the rest of the response is read then.
    ///
    /// The connection was closed with that rest unread, and the client got a
    /// reset, INTERNAL_ERROR, in the middle of a response that sozu had whole.
    ///
    /// TO SEE THIS RED: remove the `drop_output` of a dead backend in
    /// `Mux::ready_inner`.
    #[test]
    fn a_response_whose_h2_backend_left_without_reading_is_delivered() {
        /// One buffer holds 1,261 WINDOW_UPDATE frames.
        const FRAMES: usize = 2000;

        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let block = encoder.encode([(&b":status"[..], &b"200"[..])]);
        let mut response = (block.len() as u32).to_be_bytes()[1..].to_vec();
        response.extend([1, parser::FLAG_END_HEADERS, 0, 0, 0, 1]);
        response.extend_from_slice(&block);
        for frame in 1..=FRAMES {
            let flags = if frame == FRAMES {
                parser::FLAG_END_STREAM
            } else {
                0
            };
            response.extend([0, 0, 1, 0, flags, 0, 0, 0, 1, b'*']);
        }

        for http2 in [true, false] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
            let (mut mux, _) = memory_exchange(&pool, http2, true);
            let backend = memory_backend(&mut mux).socket_handler_mut();
            backend.arrived = response.clone();
            backend.room = 0;
            memory_pass(&mut mux, usize::MAX);

            let backend = memory_backend(&mut mux);
            let socket = backend.socket_handler_mut();
            assert!(!socket.arrived.is_empty(), "premise: sozu reads no more");
            socket.ended = true;
            backend.readiness_mut().event.insert(Ready::HUP);
            memory_pass(&mut mux, usize::MAX);

            let sent = &mux.frontend.socket_handler_mut().sent;
            if http2 {
                assert_eq!(h2_stream_data(sent, 1).len(), FRAMES);
                assert!(h2_stream_ended(sent, 1), "the response is whole");
            } else {
                assert_eq!(sent.iter().filter(|byte| **byte == b'*').count(), FRAMES);
                assert!(sent.ends_with(b"0\r\n\r\n"), "the response is whole");
            }
        }
    }

    /// A backend that hung up can have the beginning of a frame: the rest was dropped with all
    /// that waited for it, and it would take whatever came behind for that rest. So it gets
    /// nothing more, not even from a session that closes on the end of its response, and
    /// hears out the backends that serve nobody any more.
    ///
    /// TO SEE THIS RED: in `Connection::serves_nobody`, leave the hang-up out. The backend
    /// gets a WINDOW_UPDATE in the middle of the one that was cut.
    #[test]
    fn a_backend_that_hung_up_gets_nothing_behind_a_cut_frame() {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let block = encoder.encode([(&b":status"[..], &b"200"[..])]);
        let mut begins = (block.len() as u32).to_be_bytes()[1..].to_vec();
        begins.extend([1, parser::FLAG_END_HEADERS, 0, 0, 0, 1]);
        begins.extend_from_slice(&block);
        let data = |flags| [0, 0, 1, 0, flags, 0, 0, 0, 1, b'*'];
        begins.extend(data(0));
        let ends = [data(0), data(parser::FLAG_END_STREAM)].concat();

        for hangs_up in [false, true] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
            let (mut mux, _) = memory_exchange(&pool, true, true);
            let backend = memory_backend(&mut mux).socket_handler_mut();
            let before = backend.sent.len();
            backend.arrived = begins.clone();
            backend.room = 5;
            memory_pass(&mut mux, usize::MAX);
            let backend = memory_backend(&mut mux);
            let socket = backend.socket_handler_mut();
            assert_eq!(socket.sent.len() - before, 5, "premise: a frame is cut");

            // The backend reads again. Its client will ask for nothing more.
            socket.room = usize::MAX;
            socket.arrived = ends.clone();
            socket.ended = hangs_up;
            if hangs_up {
                backend.readiness_mut().event.insert(Ready::HUP);
            }
            mux.frontend.socket_handler_mut().ended = true;
            mux.update_readiness(Token(0), Ready::HUP);
            assert_eq!(memory_turn(&mut mux), SessionResult::Close);
            let proxy = Rc::new(RefCell::new(RemoveOnlyProxy));
            mux.close(proxy, &mut SessionMetrics::new(None));

            let client = &mux.frontend.socket_handler_mut().sent;
            assert!(h2_stream_ended(client, 1), "premise: the response is over");
            let sent = &memory_backend(&mut mux).socket_handler_mut().sent[before..];
            if hangs_up {
                assert_eq!(sent.len(), 5, "nothing comes behind: {sent:?}");
            } else {
                let frames = h2_frames(sent);
                let whole: usize = frames.iter().map(|frame| 9 + frame.3.len()).sum();
                assert_eq!(whole, sent.len(), "it has whole frames: {sent:?}");
            }
        }
    }

    /// An HTTP/2 backend is read while the client still takes an interim head: its
    /// response can come behind that head, and be as long as a buffer all the same.
    ///
    /// The two had one buffer to share for an HTTP/1.1 client. A response that did not
    /// fit in what the interim head left was refused: the client got a 502, or saw its
    /// connection close behind the interim head.
    ///
    /// TO SEE THIS RED: in `kawa::response::reopen_behind_interim_head`
    /// (`crates/kawa/src/protocol/response.rs`), empty the storage only when nothing
    /// is queued; the HTTP/1.1 client gets a 502, or 100 octets.
    #[test]
    fn a_long_response_behind_a_long_interim_head_is_delivered() {
        // With the rest of its head, a buffer.
        const LONG: usize = 16384 - b"103x-long".len();

        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut head = |status: &[u8], filler: u8, flags: u8| {
            let block = encoder.encode([
                (&b":status"[..], status),
                (&b"x-long"[..], &[filler; LONG][..]),
            ]);
            // It does not fit in one frame.
            let (first, rest) = block.split_at(16_000);
            let parts = [(1, flags, first), (9, parser::FLAG_END_HEADERS, rest)];
            let frames = parts.map(|(kind, flags, part)| {
                let mut frame = (part.len() as u32).to_be_bytes()[1..].to_vec();
                frame.extend([kind, flags, 0, 0, 0, 1]);
                frame.extend_from_slice(part);
                frame
            });
            frames.concat()
        };
        let interim = head(b"103", b'a', 0);
        let response = head(b"200", b'b', parser::FLAG_END_STREAM);

        for (http2, room) in [(true, 0), (true, 100), (false, 0), (false, 100)] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _) = memory_exchange(&pool, http2, true);
            memory_backend(&mut mux).socket_handler_mut().arrived = interim.clone();
            memory_pass(&mut mux, room);
            memory_backend(&mut mux).socket_handler_mut().arrived = response.clone();
            memory_pass(&mut mux, 0);
            memory_pass(&mut mux, usize::MAX);

            let sent = &mux.frontend.socket_handler_mut().sent;
            let mut fields = Vec::new();
            if http2 {
                let mut decoder = crate::protocol::mux::hpack::Decoder::new();
                let mut block = Vec::new();
                let frames = h2_frames(sent).into_iter();
                for (_, flags, _, part) in frames.filter(|frame| matches!(frame.0, 1 | 9)) {
                    block.extend_from_slice(part);
                    if flags & parser::FLAG_END_HEADERS != 0 {
                        let decoded = decoder.decode_with_cb(&block, |name, value| {
                            if &*name == b"x-long" {
                                fields.push(value.to_vec());
                            }
                        });
                        decoded.expect("the client reads every field block");
                        block.clear();
                    }
                }
                assert!(h2_stream_ended(sent, 1), "the response is whole");
            } else {
                let lines = sent.split(|byte| *byte == b'\n');
                let lines = lines.filter_map(|line| line.strip_prefix(b"x-long: "));
                fields.extend(lines.map(|value| value.trim_ascii_end().to_vec()));
                assert!(sent.ends_with(b"\r\n\r\n"), "the response is whole");
            }
            let whole = [vec![b'a'; LONG], vec![b'b'; LONG]];
            assert!(fields == whole, "both heads reach it: {http2} {room}");
        }
    }

    /// Each request that does not parse counts once in `http.frontend_parse_errors`, and
    /// each response in `http.backend_parse_errors`, over HTTP/1.1 and HTTP/2. A
    /// `Content-Length` that is not only digits is enough.
    ///
    /// TO SEE THIS RED: drop one of the increments that `ConnectionH1::handle_read` and
    /// `ConnectionH1::handle_write` (`crates/proto/src/protocol/mux/h1.rs`) make, or one of
    /// the two events of `ConnectionH2::handle_headers_frame`
    /// (`crates/proto/src/protocol/mux/h2.rs`).
    #[test]
    fn a_message_that_does_not_parse_is_counted_on_its_side() {
        type Fields = [(&'static str, &'static str)];
        const REQUEST: &Fields = &[
            (":method", "GET"),
            (":scheme", "https"),
            (":authority", "example.com"),
            (":path", "/"),
        ];
        let http1 = |start: &str, length: &str| {
            format!("{start}\r\nHost: example.com\r\nContent-Length: {length}\r\n\r\n").into_bytes()
        };
        let http2 = |start: &Fields, length: &'static str| {
            let fields = start.iter().copied().chain([("content-length", length)]);
            let fields = fields.map(|(name, value)| (name.as_bytes(), value.as_bytes()));
            let block = crate::protocol::mux::hpack::Encoder::new().encode(fields);
            let mut frame = (block.len() as u32).to_be_bytes()[1..].to_vec();
            let flags = parser::FLAG_END_STREAM | parser::FLAG_END_HEADERS;
            frame.extend([1, flags, 0, 0, 0, 1]);
            frame.extend_from_slice(&block);
            frame
        };
        let counts = || {
            [
                names::http::FRONTEND_PARSE_ERRORS,
                names::http::BACKEND_PARSE_ERRORS,
            ]
            .map(h2::tests::proxy_counter)
        };
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));

        for (is_http2, request, refused) in [
            (false, http1("GET / HTTP/1.1", "0"), 0),
            (false, http1("NOT A REQUEST", "0"), 1),
            (false, http1("GET / HTTP/1.1", "+5"), 1),
            (true, http2(REQUEST, "0"), 0),
            (true, http2(&REQUEST[1..], "0"), 1),
            (true, http2(REQUEST, "+5"), 1),
        ] {
            let [requests, responses] = counts();
            let mux = memory_client(&pool, is_http2, &request);
            let request = String::from_utf8_lossy(&request);
            assert_eq!(counts(), [requests + refused, responses], "{request:?}");
            let waiting = mux.context.pending_links.len() as i64;
            assert_eq!(waiting, 1 - refused, "{request:?}");
        }

        // What is wrong may come behind another request, or behind the start of the
        // response.
        for (request, length, body, rest) in [
            (
                "GET / HTTP/1.1\r\nHost: example.com\r\n\r\nNOT A REQUEST\r\n\r\n",
                2,
                "ok",
                "",
            ),
            (
                "POST / HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\n\r\n",
                5,
                "ok",
                "NOT A CHUNK\r\n",
            ),
        ] {
            let [requests, responses] = counts();
            let mut mux = memory_client(&pool, false, request.as_bytes());
            memory_dial(&mut mux, &pool, false, MEMORY_BACKEND);
            memory_backend(&mut mux).socket_handler_mut().arrived =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{body}").into_bytes();
            memory_io(&mut mux);
            let client = mux.frontend.socket_handler_mut();
            assert!(!client.sent.is_empty(), "premise: the response began");
            client.arrived = rest.as_bytes().to_vec();
            memory_io(&mut mux);
            assert_eq!(counts(), [requests + 1, responses], "{request:?}, {rest:?}");
        }

        for (is_http2, response, refused) in [
            (false, http1("HTTP/1.1 200 OK", "0"), 0),
            (false, http1("NOT A RESPONSE", "0"), 1),
            (false, http1("HTTP/1.1 200 OK", "+5"), 1),
            (true, http2(&[(":status", "200")], "0"), 0),
            (true, http2(&[], "0"), 1),
            (true, http2(&[(":status", "200")], "+5"), 1),
        ] {
            for front_http2 in [false, true] {
                let (mut mux, _) = memory_exchange(&pool, front_http2, is_http2);
                let [requests, responses] = counts();
                memory_backend(&mut mux).socket_handler_mut().arrived = response.clone();
                memory_io(&mut mux);
                let response = String::from_utf8_lossy(&response);
                assert_eq!(counts(), [requests, responses + refused], "{response:?}");
            }
        }
    }

    /// When a backend ends its response with its connection, one that it leaves unfinished
    /// counts once in `h1.backend_eof_before_message_complete`, for a client of either
    /// version. A body that only the end of the connection ends is whole, unless the
    /// backend resets it.
    ///
    /// TO SEE THIS RED: drop the increment from `ConnectionH1::terminate_close_delimited`
    /// or from `ConnectionH1::cut_response` (`crates/proto/src/protocol/mux/h1.rs`).
    #[test]
    fn a_response_that_its_backend_cuts_is_counted() {
        let cut = || h2::tests::proxy_counter(names::h1::BACKEND_EOF_BEFORE_MESSAGE_COMPLETE);
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        for (rest, reset, counted) in [
            ("Content-Length: 5\r\n\r\nhello", false, 0),
            ("Content-Length: 9\r\n\r\nhello", false, 1),
            ("Content-Length: 9\r\n\r\nhello", true, 1),
            (
                "Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                false,
                0,
            ),
            ("Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n", false, 1),
            ("\r\nhello", false, 0),
            ("\r\nhello", true, 1),
        ] {
            for http2 in [false, true] {
                let (mut mux, _) = memory_exchange(&pool, http2, false);
                let backend = memory_backend(&mut mux);
                let socket = backend.socket_handler_mut();
                socket.arrived =
                    format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{rest}").into_bytes();
                socket.ended = !reset;
                socket.reset = reset;
                socket
                    .error
                    .set(reset.then_some(ErrorKind::ConnectionReset));
                backend.readiness_mut().event.insert(Ready::HUP);
                let before = cut();
                memory_turn(&mut mux);
                assert_eq!(
                    cut() - before,
                    counted,
                    "{rest:?}, reset: {reset}, to HTTP/2: {http2}"
                );
            }
        }
    }

    /// A client whose connection closes because its response came before the end of its
    /// request counts in `http.close.request_incomplete`. It loses a connection that it
    /// asked to keep.
    ///
    /// TO SEE THIS RED: drop `incr!(names::http::CLOSE_REQUEST_INCOMPLETE)` from
    /// `ConnectionH1::handle_write` (`crates/proto/src/protocol/mux/h1.rs`).
    #[test]
    fn a_client_closed_behind_half_a_request_is_counted() {
        let closed = || h2::tests::proxy_counter(names::http::CLOSE_REQUEST_INCOMPLETE);
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        for (body, asked, counted) in [
            ("hello", "keep-alive", 0),
            ("he", "keep-alive", 1),
            ("he", "close", 0),
        ] {
            let request = format!(
                "POST / HTTP/1.1\r\nHost: example.com\r\nConnection: {asked}\r\n\
                 Content-Length: 5\r\n\r\n{body}"
            );
            let mut mux = memory_client(&pool, false, request.as_bytes());
            memory_dial(&mut mux, &pool, false, MEMORY_BACKEND);
            memory_backend(&mut mux).socket_handler_mut().arrived =
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
            let before = closed();
            memory_turn(&mut mux);
            let sent = &mux.frontend.socket_handler_mut().sent;
            assert!(
                sent.ends_with(b"\r\n\r\nok"),
                "premise: it has its response"
            );
            assert_eq!(closed() - before, counted, "{body:?}, {asked}");
        }
    }

    /// A request that a client sent behind another one counts once in
    /// `http.active_requests`, from the moment that it is read to the end of its
    /// response, as one that comes alone does.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_write`
    /// (`crates/proto/src/protocol/mux/h1.rs`), drop the `gauge_add!` of the request that
    /// waited in the buffer, or its `request_counted`.
    #[test]
    fn each_pipelined_request_is_active_once() {
        const REQUESTS: usize = 3;
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let requests = memory_request(false, 1).repeat(REQUESTS);
        let mut mux = memory_client(&pool, false, &requests);
        for request in 1..=REQUESTS {
            assert_eq!(
                active_requests(),
                1,
                "request {request} waits for a backend"
            );
            let backend = Token(request);
            memory_dial(&mut mux, &pool, false, backend);
            assert_eq!(active_requests(), 1, "request {request} has its backend");
            let backend = mux.router.backends.get_mut(&backend);
            let backend = backend.expect("the session keeps its backend");
            backend.socket_handler_mut().arrived =
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
            memory_io(&mut mux);
            let sent = String::from_utf8_lossy(&mux.frontend.socket_handler_mut().sent);
            let answers = sent.matches("\r\n\r\nok").count();
            assert_eq!(answers, request, "premise: request {request} is answered");
        }
        assert_eq!(active_requests(), 0, "no request is left");
    }

    /// The value of `http.active_requests`.
    fn active_requests() -> u64 {
        use sozu_command::proto::command::filtered_metrics::Inner;

        let metrics =
            crate::metrics::METRICS.with(|metrics| metrics.borrow_mut().dump_local_proxy_metrics());
        let active = metrics.get(names::http::ACTIVE_REQUESTS);
        match active.and_then(|active| active.inner.as_ref()) {
            Some(Inner::Gauge(active)) => *active,
            other => panic!("no request was ever counted: {other:?}"),
        }
    }

    /// A request sent again, because the connection that its backend had kept open was
    /// closed, counts once in `backend.retry.stale_upstream`.
    ///
    /// TO SEE THIS RED: drop the increment of `RETRY_STALE_UPSTREAM` from
    /// `ConnectionH1::end_stream` (`crates/proto/src/protocol/mux/h1.rs`), or from
    /// `ConnectionH2::end_stream` (`crates/proto/src/protocol/mux/h2.rs`).
    #[test]
    fn a_request_sent_again_behind_a_closed_connection_is_counted() {
        let sent_again = || h2::tests::proxy_counter(names::backend::RETRY_STALE_UPSTREAM);
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        for http2 in [false, true] {
            let (mut mux, _) = memory_exchange(&pool, http2, false);
            memory_backend(&mut mux).socket_handler_mut().arrived =
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
            memory_io(&mut mux);
            let next = memory_request(http2, 3);
            mux.frontend.socket_handler_mut().arrived.extend(next);
            memory_io(&mut mux);
            let kept = mux.router.backends.remove(&MEMORY_BACKEND);
            let kept = kept.expect("premise: the backend keeps its connection");
            let slot = memory_send(&mut mux, kept, MEMORY_BACKEND);

            let before = sent_again();
            // What `Mux::ready` does with a connection that its backend closed.
            let closed = mux.router.backends.remove(&MEMORY_BACKEND);
            let mut closed = closed.expect("premise: the request is on that connection");
            closed.close(&mut mux.context, EndpointServer(&mut mux.frontend));
            assert_eq!(mux.context.pending_links, [slot], "http2: {http2}");
            assert_eq!(sent_again() - before, 1, "http2: {http2}");
        }
    }

    /// A connection that its backend had kept open is reset before the next request leaves,
    /// behind what answers nobody: the start of a head, a head that fills its buffer, or no
    /// HTTP. Another backend takes the request, and the client gets its response alone.
    ///
    /// TO SEE THIS RED: in `Stream::relink` (`crates/proto/src/protocol/mux/stream.rs`),
    /// leave `Stream::back` as it is, then its storage only; or do without `Stream::relink`
    /// in `ConnectionH1::end_stream`, or in `ConnectionH2::end_stream`. The client gets the
    /// two heads in one, a 507 or a 502.
    #[test]
    fn a_request_sent_elsewhere_gets_nothing_of_the_first_backend() {
        const RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        const START: &str = "HTTP/1.1 200 OK\r\nX-Stray: ";
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let strays = [
            START.to_owned(),
            START.to_owned() + &"x".repeat(16384),
            "no HTTP\r\n\r\n".to_owned(),
        ];
        for (http2, stray) in [false, true]
            .into_iter()
            .flat_map(|http2| strays.each_ref().map(|stray| (http2, stray)))
        {
            let (mut mux, _) = memory_exchange(&pool, http2, false);
            memory_backend(&mut mux).socket_handler_mut().arrived = RESPONSE.into();
            memory_io(&mut mux);
            let next = memory_request(http2, 3);
            mux.frontend.socket_handler_mut().arrived.extend(next);
            memory_io(&mut mux);
            let slot = mux.context.pending_links.pop_front();
            let slot = slot.expect("premise: the next request was read");

            let kept = mux.router.backends.remove(&MEMORY_BACKEND);
            let mut kept = kept.expect("premise: the backend keeps its connection");
            let socket = kept.socket_handler_mut();
            (socket.arrived, socket.reset) = (stray.as_bytes().to_vec(), true);
            socket.error.set(Some(ErrorKind::ConnectionReset));
            assert!(
                kept.start_stream(slot, &mut mux.context),
                "premise: nothing tells yet that the connection is over"
            );
            attach_backend(&mut mux, slot, MEMORY_BACKEND, kept);
            memory_io(&mut mux);
            // What `Mux::ready` does with a connection that its backend closed.
            let closed = mux.router.backends.remove(&MEMORY_BACKEND);
            let mut closed = closed.expect("premise: the request is on that connection");
            closed.close(&mut mux.context, EndpointServer(&mut mux.frontend));
            assert_eq!(mux.context.pending_links, [slot], "another one takes it");

            memory_dial(&mut mux, &pool, false, MEMORY_BACKEND);
            memory_backend(&mut mux).socket_handler_mut().arrived = RESPONSE.into();
            memory_io(&mut mux);
            let sent = &mux.frontend.socket_handler_mut().sent;
            let mut responses = Vec::new();
            if http2 {
                let mut decoder = hpack::Decoder::new();
                for (kind, _, _, payload) in h2_frames(sent) {
                    if kind == 0 {
                        responses.push(payload.to_vec());
                    } else if kind == 1 {
                        let decoded = decoder.decode_with_cb(payload, |name, value| {
                            if &*name != b"sozu-id" {
                                responses.push([&*name, b" ", &*value].concat());
                            }
                        });
                        decoded.expect("the client reads every field block");
                    }
                }
            } else {
                let lines = sent.split_inclusive(|byte| *byte == b'\n');
                let lines = lines.filter(|line| !line.starts_with(b"Sozu-Id: "));
                responses.push(lines.flatten().copied().collect());
            }
            let expected: Vec<&[u8]> = if http2 {
                [&b":status 200"[..], b"content-length 2", b"ok"].repeat(2)
            } else {
                vec![RESPONSE.as_bytes(), RESPONSE.as_bytes()]
            };
            assert_eq!(
                String::from_utf8_lossy(&responses.concat()),
                String::from_utf8_lossy(&expected.concat()),
                "over HTTP/2: {http2}, behind {:?}",
                &stray[..stray.len().min(40)]
            );
        }
    }

    /// A transfer that stops at the work limit of a pass, to go on in the next one,
    /// counts once in `http.mux.loop_budget_yield` for each such pass.
    ///
    /// TO SEE THIS RED: drop `incr!(names::http::MUX_LOOP_BUDGET_YIELD)` from
    /// `Mux::ready_inner`.
    #[test]
    fn a_transfer_that_stops_at_the_work_limit_of_a_pass_is_counted() {
        /// What an iteration of the pass moves at most, a buffer.
        const BUFFER: usize = 64;
        let yields = || h2::tests::proxy_counter(names::http::MUX_LOOP_BUDGET_YIELD);
        for (iterations, counted) in [(100, 0), (MAX_LOOP_ITERATIONS as usize + 100, 1)] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, BUFFER)));
            let (mut mux, _) = memory_exchange(&pool, false, false);
            let body = iterations * BUFFER;
            let mut response =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {body}\r\n\r\n").into_bytes();
            response.resize(response.len() + body, b'b');
            memory_backend(&mut mux).socket_handler_mut().arrived = response;
            let before = yields();
            for pass in 0..=counted {
                assert_eq!(yields() - before, pass);
                memory_turn(&mut mux);
            }
            let sent = &mux.frontend.socket_handler_mut().sent;
            let received = sent.iter().filter(|byte| **byte == b'b').count();
            assert_eq!(received, body, "premise: the client has it all");
            assert_eq!(yields() - before, counted, "{iterations} iterations");
        }
    }

    /// The access log of a request that a timer ended names that timer, not
    /// the place that retired the stream: a 504 sent after `back_timeout`
    /// reads `backend_timeout`, where `H1::Complete` would read like any
    /// answered request.
    ///
    /// TO SEE THIS RED: in `Stream::generate_access_log`
    /// (`crates/proto/src/protocol/mux/stream.rs`), prefer the message of the
    /// caller. The three answers read `H1::Complete` and the two cut
    /// responses `session close`.
    #[test]
    fn the_access_log_names_the_timer_that_ended_an_h1_request() {
        let output = crate::capture_test_logs(|| {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
            arm_frontend_at(&mut mux, Some(Instant::now() - Duration::from_secs(1)));
            let _ = mux.timeout(Token(0), &mut SessionMetrics::new(None));
        });
        assert!(output.contains(" 408 | client_timeout"), "{output}");
        assert!(!output.contains("H1::Complete"), "{output}");

        for (backend_fires, started, expected) in [
            (false, false, " 504 | client_timeout_during_response"),
            (false, true, " - | client_timeout_during_response"),
            (true, false, " 504 | backend_timeout"),
            (true, true, " - | backend_response_timeout"),
        ] {
            let output = crate::capture_test_logs(move || {
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
                let due = Instant::now() - Duration::from_secs(1);
                let later = Instant::now() + Duration::from_secs(20);
                let (front, back) = if backend_fires {
                    (later, due)
                } else {
                    (due, later)
                };
                // A response the client holds up is cut by the frontend's
                // timer, one the backend holds up by the backend's.
                let (mut mux, backend_token, _peer, _backend_peer) =
                    mux_with_response_in_progress(&pool, started && !backend_fires, front, back);
                mux.reschedule();
                let stream = &mut mux.context.streams[0];
                stream.back.consumed = started;
                stream.metrics.mark_request_start();
                let token = if backend_fires {
                    backend_token
                } else {
                    Token(0)
                };
                let _ = mux.timeout(token, &mut SessionMetrics::new(None));
                // What `Mux::close` logs of the streams still open.
                mux.log_and_recycle_open_streams();
            });
            assert!(output.contains(expected), "{expected}: {output}");
            assert_eq!(
                output.matches(" | ").count(),
                1,
                "one request, one access log: {output}"
            );
        }
    }

    /// The page of a timeout gives the time that ran out: `request_timeout` for
    /// the head of a request, `back_timeout` for a silent backend, and
    /// `front_timeout` for a connection between two requests, or for a request
    /// that it ends before `back_timeout` does.
    ///
    /// TO SEE THIS RED: in `Mux::timeout_inner`, swap `request_timeout` and
    /// `front_timeout` in the 408 arm, or `front_timeout` and `back_timeout`
    /// in the two 504 arms.
    #[test]
    fn the_page_of_a_timeout_gives_the_time_that_ran_out() {
        let due = || Instant::now() - Duration::from_secs(1);
        let page = |mux: &mut Mux<_, _>, token, client: &mut std::net::TcpStream| {
            let _ = mux.timeout(token, &mut SessionMetrics::new(None));
            let mut received = Vec::new();
            drain_into(client, &mut received);
            String::from_utf8_lossy(&received).into_owned()
        };

        for (served, head, expected) in [
            (false, "", STAGED_REQUEST_TIMEOUT),
            (false, "GET /", STAGED_REQUEST_TIMEOUT),
            (true, "", STAGED_FRONT_TIMEOUT),
            (true, "GET /", STAGED_REQUEST_TIMEOUT),
        ] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
            let (mut mux, mut client) = h1_mux_with_idle_stream(&pool, STAGED_FRONT_TIMEOUT);
            if served {
                mark_served_once(&mut mux);
            } else if let Connection::H1(h1) = &mut mux.frontend {
                h1.request_timeout = STAGED_REQUEST_TIMEOUT;
            }
            if !head.is_empty() {
                deliver(&mut mux, Token(0), &mut client, head.as_bytes());
                serve(&mut mux);
            }
            arm_frontend_at(&mut mux, Some(due()));
            let answer = page(&mut mux, Token(0), &mut client);
            assert!(answer.starts_with("HTTP/1.1 408 "), "{answer}");
            assert!(
                answer.contains(&format!("Request timed out after {expected:?}.")),
                "served {served}, head {head:?}: {answer}"
            );
        }

        for (backend_fires, expected) in [(false, "60s"), (true, "30s")] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let later = Instant::now() + Duration::from_secs(20);
            let (front, back) = if backend_fires {
                (later, due())
            } else {
                (due(), later)
            };
            let (mut mux, backend_token, mut client, _backend_peer) =
                mux_with_response_in_progress(&pool, false, front, back);
            mux.reschedule();
            mux.context.streams[0].back.consumed = false;
            let token = if backend_fires {
                backend_token
            } else {
                Token(0)
            };
            let answer = page(&mut mux, token, &mut client);
            assert!(answer.starts_with("HTTP/1.1 504 "), "{answer}");
            assert!(
                answer.contains(&format!("Response timed out after {expected}.")),
                "backend {backend_fires}: {answer}"
            );
        }
    }

    // ── a client that stopped reading ─────────────────────────────────

    /// A client's socket whose kernel buffer is scripted: it takes `room`
    /// more bytes, then answers `WouldBlock`. A TLS one (`tls`) accepts up to
    /// [`Self::TLS_BUFFER`] bytes past that and holds them back, as rustls
    /// does with the records the kernel refuses.
    #[derive(Debug)]
    struct MeteredSocket {
        stream: mio::net::TcpStream,
        room: usize,
        sent: usize,
        tls: bool,
        held: usize,
        /// What [`SocketHandler::socket_close`] holds back: the size of a
        /// `close_notify`.
        close_notify: usize,
    }

    impl MeteredSocket {
        const TLS_BUFFER: usize = 64;

        fn accept(&mut self, len: usize) -> (usize, SocketResult) {
            let buffer = if self.tls { Self::TLS_BUFFER } else { 0 };
            let accepted = len.min((self.room + buffer).saturating_sub(self.held));
            self.held += accepted;
            let taken = self.held.min(self.room);
            self.held -= taken;
            self.room -= taken;
            self.sent += taken;
            if accepted < len || self.held > 0 {
                (accepted, SocketResult::WouldBlock)
            } else {
                (accepted, SocketResult::Continue)
            }
        }
    }

    transport_over_socket!(MeteredSocket);
    impl SocketHandler for MeteredSocket {
        fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
            self.stream.socket_read(buf)
        }

        fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
            self.accept(buf.len())
        }

        fn socket_write_vectored(&mut self, bufs: &[std::io::IoSlice]) -> (usize, SocketResult) {
            self.accept(bufs.iter().map(|buf| buf.len()).sum())
        }

        fn socket_wants_write(&self) -> bool {
            self.held > 0
        }

        fn socket_close(&mut self) {
            self.held += self.close_notify;
        }

        fn bytes_sent(&self) -> Option<usize> {
            Some(self.sent)
        }

        fn discard_pending(&mut self) {
            self.held = 0;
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

    /// A session over `frontend`, with no stream and no backend.
    fn mux_over<Front: transport::Transport>(
        pool: &Rc<RefCell<Pool>>,
        frontend: Connection<Front>,
    ) -> Mux<Front, test_support::TestListener> {
        Mux {
            configured_frontend_timeout: STAGED_FRONT_TIMEOUT,
            frontend_token: Token(0),
            frontend,
            router: Router::new(STAGED_BACK_TIMEOUT, Duration::from_secs(3)),
            context: test_context(pool),
            session_ulid: Ulid::generate(),
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(STAGED_FRONT_TIMEOUT)),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        }
    }

    /// An H1 session whose client asked for a page, over TLS or not, and
    /// takes none of it. Its backend sent the page whole: `linked` says
    /// whether the stream still names that backend. The peer socket must
    /// outlive the session.
    fn h1_mux_holding_a_page(
        pool: &Rc<RefCell<Pool>>,
        tls: bool,
        linked: bool,
    ) -> (
        Mux<MeteredSocket, test_support::TestListener>,
        std::net::TcpStream,
    ) {
        let (stream, peer) = connected_socket();
        let socket = MeteredSocket {
            stream,
            room: 0,
            sent: 0,
            tls,
            held: 0,
            close_notify: 0,
        };
        let mut frontend =
            Connection::new_h1_server(Ulid::generate(), socket, STAGED_FRONT_TIMEOUT);
        let Connection::H1(h1) = &mut frontend else {
            unreachable!("new_h1_server builds an H1 connection")
        };
        h1.stream = Some(0);
        let mut mux = mux_over(pool, frontend);
        mux.context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("test context must create a stream");
        let stream = &mut mux.context.streams[0];
        stream.state = if linked {
            StreamState::Linked(Token(1))
        } else {
            StreamState::Unlinked
        };
        stream.front.parsing_phase = kawa::ParsingPhase::Terminated;
        stream.back.parsing_phase = kawa::ParsingPhase::Terminated;
        stream.back.consumed = true;
        // More than `MeteredSocket::TLS_BUFFER`, so part of it stays here.
        stream
            .back
            .push_out(kawa::Store::from_vec(vec![b'x'; 1000]));
        (mux, peer)
    }

    /// Make the frontend deadline of `mux` one that has just passed, armed
    /// with what the client has taken so far.
    fn front_timeout_elapsed<Front, Back>(
        mux: &mut super::Mux<Front, test_support::TestListener, Back>,
    ) where
        Front: transport::Transport + std::fmt::Debug,
        Back: transport::Transport + std::fmt::Debug + 'static,
    {
        let deadline = Some(Instant::now() - Duration::from_millis(1));
        match &mut mux.frontend {
            Connection::H1(h1) => h1.timeout_deadline = deadline,
            Connection::H2(h2) => h2.core.timeout_deadline = deadline,
        }
        mux.reschedule();
    }

    /// Fire the frontend timer of `mux` and say whether the session goes on.
    /// One that does must have armed its next deadline.
    fn survives_its_front_timeout(
        mux: &mut Mux<MeteredSocket, test_support::TestListener>,
    ) -> bool {
        let before = Instant::now();
        let result = mux.timeout(Token(0), &mut SessionMetrics::new(None));
        if result == StateResult::CloseSession {
            assert!(
                !mux.frontend.socket_handler_mut().socket_wants_write(),
                "the socket still holds records no write will deliver"
            );
            return false;
        }
        assert_eq!(result, StateResult::Continue);
        assert!(
            mux.frontend
                .poll_timeout()
                .is_some_and(|deadline| deadline > before),
            "a session kept past its deadline needs another one"
        );
        true
    }

    /// A request that Sōzu answers itself is logged once, even when its client
    /// takes nothing of the answer. The request behind another one of its
    /// connection had no start of its own, which `Mux::close` took for one that
    /// was logged.
    ///
    /// TO SEE THIS RED: in `set_default_answer_with`
    /// (`crates/proto/src/protocol/mux/answers.rs`), leave a stream without a
    /// start as it is: no line is logged.
    #[test]
    fn a_request_whose_answer_is_not_taken_is_logged_once() {
        let output = crate::capture_test_logs(|| {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _client) = h1_mux_holding_a_page(&pool, false, false);
            let stream = &mut mux.context.streams[0];
            stream.state = StreamState::Idle;
            stream.front.parsing_phase = kawa::ParsingPhase::StatusLine;
            stream.back.consumed = false;
            // The request before it has been logged.
            stream.metrics.reset();
            front_timeout_elapsed(&mut mux);
            let _ = mux.timeout(Token(0), &mut SessionMetrics::new(None));
            assert_eq!(
                mux.frontend.socket_handler_mut().sent,
                0,
                "premise: the client takes nothing"
            );
            // What `Mux::close` logs of the streams still open.
            mux.log_and_recycle_open_streams();
        });
        assert_eq!(
            output.matches(" 408 | client_timeout").count(),
            1,
            "{output}"
        );
    }

    /// Over TLS, a connection that closes behind an early answer waits until
    /// its `close_notify` has left. What the client sends meanwhile belongs to
    /// the request that was answered and logged, and starts no other.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::poll_read_target`
    /// (`crates/proto/src/protocol/mux/h1.rs`), start the clock of every stream
    /// that has no start, whatever its state: `session close` is logged behind
    /// `H1::Complete`.
    #[test]
    fn a_request_answered_before_its_end_is_logged_once_while_close_notify_waits() {
        use std::io::Write;

        let output = crate::capture_test_logs(|| {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, mut client) = h1_mux_holding_a_page(&pool, true, false);
            // The client is still sending its request.
            mux.context.streams[0].front.parsing_phase = kawa::ParsingPhase::Headers;
            // It takes the page, and nothing of what comes behind it.
            let socket = mux.frontend.socket_handler_mut();
            socket.room = 1000;
            socket.close_notify = 24;
            mux.frontend.readiness_mut().arm_writable();
            for input in [&b""[..], b"st: localhost\r\n"] {
                client.write_all(input).expect("the client must send");
                for _ in 0..200 {
                    if !input.is_empty() {
                        mux.update_readiness(Token(0), Ready::READABLE);
                    }
                    let result = mux.ready(
                        Rc::new(RefCell::new(NoDialSession)),
                        Rc::new(RefCell::new(RemoveOnlyProxy)),
                        &mut SessionMetrics::new(None),
                    );
                    assert_eq!(result, SessionResult::Continue);
                    if mux.context.streams[0].front.storage.data().len() == input.len() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            assert_eq!(
                (
                    mux.frontend.socket_handler_mut().held,
                    mux.context.streams[0].front.storage.data().len()
                ),
                (24, 15),
                "premise: the alert waits, and the client was read"
            );
            // What `Mux::close` logs of the streams still open.
            mux.log_and_recycle_open_streams();
        });
        assert_eq!(output.matches(" | H1::Complete").count(), 1, "{output}");
        assert_eq!(output.matches(" | ").count(), 1, "{output}");
    }

    /// `front_timeout` closes a client that takes nothing of the page Sōzu
    /// holds for it, whether the page waits in its stream or, over TLS, in
    /// part behind the socket. Re-armed at each deadline instead, the session
    /// lasted as long as the client kept its connection open, and a soft stop
    /// waited for it.
    ///
    /// TO SEE THIS RED: drop the `client_stopped_reading` close from the
    /// `should_write` tail of `Mux::timeout_inner`, or the `should_write` of
    /// one of the two arms that keep a session for its whole response.
    #[test]
    fn a_client_that_takes_nothing_is_closed_at_its_deadline() {
        for tls in [false, true] {
            for linked in [false, true] {
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
                let (mut mux, _peer) = h1_mux_holding_a_page(&pool, tls, linked);
                front_timeout_elapsed(&mut mux);

                assert!(
                    !survives_its_front_timeout(&mut mux),
                    "kept a client that takes nothing, tls: {tls}, linked: {linked}"
                );
            }
        }
    }

    /// A client that takes anything is kept for another `front_timeout`: from
    /// the attempt made at the deadline, which is what finds a client too slow
    /// to raise a WRITABLE edge, or at any time since the deadline was armed.
    /// Once it takes nothing, it is closed.
    ///
    /// TO SEE THIS RED: make `Mux::client_stopped_reading` return
    /// `holds_output` alone, or ask it before the write loop of the
    /// `should_write` tail of `Mux::timeout_inner`.
    #[test]
    fn a_client_that_takes_a_byte_is_kept_past_its_deadline() {
        for tls in [false, true] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _peer) = h1_mux_holding_a_page(&pool, tls, false);

            front_timeout_elapsed(&mut mux);
            mux.frontend.socket_handler_mut().room = 1;
            assert!(
                survives_its_front_timeout(&mut mux),
                "closed a client that takes a byte at its deadline, tls: {tls}"
            );

            front_timeout_elapsed(&mut mux);
            mux.frontend.socket_handler_mut().sent += 1;
            assert!(
                survives_its_front_timeout(&mut mux),
                "closed a client that took a byte before its deadline, tls: {tls}"
            );

            front_timeout_elapsed(&mut mux);
            assert!(
                !survives_its_front_timeout(&mut mux),
                "kept a client that takes nothing any more, tls: {tls}"
            );
        }
    }

    /// A client that pipelines gets its responses one behind the other, so one of
    /// them can be whole here while the client still takes the one before.
    /// `front_timeout` leaves it as it is, and the client gets it, for as long as it
    /// keeps reading. A `504` used to take its place.
    ///
    /// TO SEE THIS RED: drop `holds_whole_response` from the first arm of
    /// `StreamState::Linked` in the frontend branch of `Mux::timeout_inner`.
    #[test]
    fn a_whole_response_waits_for_a_client_that_takes_the_one_before() {
        for tls in [false, true] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _peer) = h1_mux_holding_a_page(&pool, tls, false);
            let (mut backend, _backend_peer) =
                test_backend_connection(&mut mux, STAGED_BACK_TIMEOUT);
            let Connection::H1(h1) = &mut backend else {
                unreachable!("new_h1_client builds an H1 connection")
            };
            h1.stream = Some(0);
            mark_connected(h1);
            mux.router.backends.insert(Token(1), backend);
            mux.context.link_stream(0, Token(1));
            mux.context.streams[0].back.consumed = false;
            let interest = &mut mux.frontend.readiness_mut().interest;
            interest.insert(Ready::WRITABLE);

            front_timeout_elapsed(&mut mux);
            // It took a byte of the response before since then.
            mux.frontend.socket_handler_mut().sent += 1;
            assert!(survives_its_front_timeout(&mut mux), "tls: {tls}");
            let stream = &mux.context.streams[0];
            assert_eq!(stream.context.access_log_message, None, "tls: {tls}");

            let socket = mux.frontend.socket_handler_mut();
            socket.room = 10_000;
            let before = socket.sent;
            pass(&mut mux, Token(0), Ready::WRITABLE);
            let page = mux.frontend.socket_handler_mut().sent - before;
            assert_eq!(page, 1000, "another response took its place, tls: {tls}");
        }
    }

    /// A request can end after its response has started: a backend answers
    /// without waiting for the body, or `request_timeout` answers `408` and
    /// the rest of the head comes. A client that holds up that response is
    /// still closed at `front_timeout`, whether the response waits in its
    /// stream or, whole or not, behind the TLS socket. The end of the request
    /// used to clear its deadline, and nothing armed another one: the client
    /// kept its connection for as long as it wanted.
    ///
    /// TO SEE THIS RED: drop the `bound_client_that_holds_output` call from
    /// `Mux::ready`.
    #[test]
    fn a_request_that_ends_behind_a_held_up_response_leaves_its_client_a_deadline() {
        use std::io::Write;

        for (tls, page, whole) in [
            (false, 1000, false),
            (false, 1000, true),
            (true, 1000, false),
            (true, 1000, true),
            (true, 10, false),
        ] {
            let case = format!("tls: {tls}, {page} bytes, whole: {whole}");
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, mut client) = h1_mux_holding_a_page(&pool, tls, false);
            let (mut backend, _backend_peer) =
                test_backend_connection(&mut mux, STAGED_BACK_TIMEOUT);
            let Connection::H1(h1) = &mut backend else {
                unreachable!("new_h1_client builds an H1 connection")
            };
            h1.stream = Some(0);
            mark_connected(h1);
            mux.router.backends.insert(Token(1), backend);
            mux.context.link_stream(0, Token(1));
            let stream = &mut mux.context.streams[0];
            stream.front.parsing_phase = kawa::ParsingPhase::Body;
            stream.front.body_size = kawa::BodySize::Length(1);
            stream.front.expects = 1;
            stream.back.clear();
            stream.back.consumed = true;
            stream.back.parsing_phase = if whole {
                kawa::ParsingPhase::Terminated
            } else {
                kawa::ParsingPhase::Body
            };
            stream
                .back
                .push_out(kawa::Store::from_vec(vec![b'x'; page]));

            mux.frontend.readiness_mut().interest = Ready::READABLE | Ready::WRITABLE;
            let pass = |mux: &mut Mux<MeteredSocket, test_support::TestListener>, event| {
                mux.update_readiness(Token(0), event);
                mux.ready(
                    Rc::new(RefCell::new(NoDialSession)),
                    Rc::new(RefCell::new(RemoveOnlyProxy)),
                    &mut SessionMetrics::new(None),
                )
            };
            assert_eq!(
                pass(&mut mux, Ready::WRITABLE),
                SessionResult::Continue,
                "{case}"
            );
            assert!(
                !mux.frontend.readiness().event.is_writable(),
                "premise: the client takes nothing, {case}"
            );
            client.write_all(b"!").expect("the client must write");
            while mux.frontend.socket().peek(&mut [0; 1]).is_err() {
                std::thread::yield_now();
            }
            assert_eq!(
                pass(&mut mux, Ready::READABLE),
                SessionResult::Continue,
                "{case}"
            );
            assert!(
                mux.context.streams[0].front.is_terminated(),
                "premise: the request ends, {case}"
            );

            assert!(
                mux.frontend.poll_timeout().is_some(),
                "nothing bounds a client that takes nothing, {case}"
            );
            front_timeout_elapsed(&mut mux);
            assert!(
                !survives_its_front_timeout(&mut mux),
                "kept a client that takes nothing, {case}"
            );
        }
    }

    /// An H1 session whose client has no room for the `101` it holds. That head
    /// waits in the stream or, over TLS, behind the socket, which takes that much.
    /// The peer sockets must outlive the session.
    fn h1_mux_holding_a_switch(
        pool: &Rc<RefCell<Pool>>,
        tls: bool,
    ) -> (
        Mux<MeteredSocket, test_support::TestListener>,
        [std::net::TcpStream; 2],
    ) {
        let (mut mux, client) = h1_mux_holding_a_page(pool, tls, false);
        let backend = test_support::hold_a_switch(&mut mux);
        let blocked = pass(&mut mux, Token(0), Ready::WRITABLE);
        assert_eq!(blocked, SessionResult::Continue, "premise: it has no room");
        assert_eq!(
            mux.context.streams[0].back.is_completed(),
            tls,
            "premise: TLS takes the whole head, and the kernel does not"
        );
        (mux, [client, backend])
    }

    /// Give `mux` an event and let it run.
    fn pass<Front: transport::Transport + std::fmt::Debug>(
        mux: &mut Mux<Front, test_support::TestListener>,
        token: Token,
        event: Ready,
    ) -> SessionResult {
        mux.update_readiness(token, event);
        mux.ready(
            Rc::new(RefCell::new(NoDialSession)),
            Rc::new(RefCell::new(RemoveOnlyProxy)),
            &mut SessionMetrics::new(None),
        )
    }

    /// The backend of a `101` is the other end of the tunnel that begins once
    /// the client has that head. A client slow to make room for it does not lose
    /// that backend, whether the backend left in the meantime or a timer
    /// elapsed: let go, the client got its `101` with nobody behind it, and what
    /// the backend had said was lost.
    ///
    /// TO SEE THIS RED: drop `holds_protocol_switch` from
    /// `Connection::has_buffer_pressure`, from the backend branch of
    /// `Mux::timeout_inner`, or from the second pass of its frontend branch.
    /// Each fails the case of its own.
    #[test]
    fn the_backend_of_a_101_is_kept_until_the_client_has_it() {
        for tls in [false, true] {
            for meanwhile in [
                "the backend leaves",
                "its timer elapses",
                "the client's does",
            ] {
                let case = format!("{meanwhile}, tls: {tls}");
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
                let (mut mux, _peers) = h1_mux_holding_a_switch(&pool, tls);
                match meanwhile {
                    "the backend leaves" => assert_eq!(
                        pass(&mut mux, Token(1), Ready::HUP),
                        SessionResult::Continue,
                        "{case}"
                    ),
                    "its timer elapses" => {
                        let backend = mux.router.backends.get_mut(&Token(1));
                        let backend = backend.expect("the backend is still there");
                        park_backend_deadline(backend, Instant::now() - Duration::from_millis(1));
                        mux.reschedule();
                        let result = mux.timeout(Token(1), &mut SessionMetrics::new(None));
                        assert_eq!(result, StateResult::Continue, "{case}");
                    }
                    _ => {
                        front_timeout_elapsed(&mut mux);
                        mux.frontend.socket_handler_mut().room = 1;
                        assert!(survives_its_front_timeout(&mut mux), "{case}");
                    }
                }
                assert_eq!(
                    mux.context.streams[0].state,
                    StreamState::Linked(Token(1)),
                    "{case}"
                );
                assert!(mux.router.backends.contains_key(&Token(1)), "{case}");

                mux.frontend.socket_handler_mut().room = 1_000;
                assert_eq!(
                    pass(&mut mux, Token(0), Ready::WRITABLE),
                    SessionResult::Upgrade,
                    "{case}"
                );
            }
        }
    }

    /// The kernel announces the room of a client once a third of its buffer is
    /// free, so the last bytes of a `101` can leave with a timer. The tunnel
    /// begins there as it does behind a WRITABLE event, with what the backend
    /// already said.
    ///
    /// TO SEE THIS RED: answer `StateResult::CloseSession` for a
    /// `MuxResult::Upgrade` in the write loop of `Mux::timeout_inner`.
    #[test]
    fn a_timer_that_ends_a_101_hands_over_what_came_behind_it() {
        for tls in [false, true] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _peers) = h1_mux_holding_a_switch(&pool, tls);
            front_timeout_elapsed(&mut mux);
            mux.frontend.socket_handler_mut().room = 1_000;

            let result = mux.timeout(Token(0), &mut SessionMetrics::new(None));
            assert_eq!(result, StateResult::Upgrade, "tls: {tls}");
            let stream = &mux.context.streams[0];
            assert_eq!(stream.state, StreamState::Linked(Token(1)), "tls: {tls}");
            assert_eq!(stream.back.storage.unparsed_data(), b"hello", "tls: {tls}");
        }
    }

    /// A session that is told to end keeps the upgrade under way: the tunnel drains
    /// under its own rule (`SoftStopDrain::for_pipe`), and is counted from its first
    /// pass on. The pass of the drain writes nothing of the `101`, since it could not
    /// hand the tunnel over.
    ///
    /// TO SEE THIS RED: take the `closing-context` exit of
    /// `ConnectionH1::handle_write` whenever the stream is closing, or drop
    /// `holds_protocol_switch` from `Mux::drive_frontend_shutdown_io`.
    #[test]
    fn a_soft_stop_waits_for_the_tunnel_of_an_upgrade_under_way() {
        for tls in [false, true] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _peers) = h1_mux_holding_a_switch(&pool, tls);
            assert!(!mux.shutting_down(), "the client has no room, tls: {tls}");
            mux.frontend.socket_handler_mut().room = 1_000;
            assert!(
                !mux.shutting_down(),
                "nobody announced its room, tls: {tls}"
            );

            assert_eq!(
                pass(&mut mux, Token(0), Ready::WRITABLE),
                SessionResult::Upgrade,
                "tls: {tls}"
            );
        }
    }

    /// An H2 session past its preface, over TLS or not, whose client takes
    /// nothing. The peer socket must outlive the session.
    fn h2_mux_over_a_metered_socket(
        pool: &Rc<RefCell<Pool>>,
        tls: bool,
    ) -> (
        Mux<MeteredSocket, test_support::TestListener>,
        std::net::TcpStream,
    ) {
        let (stream, peer) = connected_socket();
        let socket = MeteredSocket {
            stream,
            room: 0,
            sent: 0,
            tls,
            held: 0,
            close_notify: 0,
        };
        (h2_mux_past_its_preface_over(pool, socket), peer)
    }

    /// An H2 session past its preface, without any stream.
    fn h2_mux_past_its_preface_over<Front: transport::Transport>(
        pool: &Rc<RefCell<Pool>>,
        socket: Front,
    ) -> Mux<Front, test_support::TestListener> {
        let mut h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Server,
            &mut PoolBufferSource::new(Rc::downgrade(pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            STAGED_BACK_TIMEOUT,
            None,
            STAGED_FRONT_TIMEOUT,
            Some((h2::H2StreamId::Zero, 9)),
            Ready::READABLE | Ready::WRITABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");
        h2.core.state = H2State::Header;
        mux_over(pool, Connection::H2(Box::new(h2)))
    }

    /// The same bound on an HTTP/2 connection, for the records TLS holds and,
    /// in clear text, for the frames the connection has queued.
    ///
    /// TO SEE THIS RED: drop the `client_stopped_reading` close from the
    /// `should_write` tail of `Mux::timeout_inner`.
    #[test]
    fn an_h2_client_that_takes_nothing_is_closed_at_its_deadline() {
        for tls in [false, true] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _peer) = h2_mux_over_a_metered_socket(&pool, tls);
            // Any frame does: this one needs no stream.
            assert!(matches!(
                mux.frontend.graceful_goaway(Instant::now()),
                MuxResult::Continue
            ));
            assert!(
                mux.frontend.has_pending_write(),
                "premise: a frame waits for the client"
            );

            front_timeout_elapsed(&mut mux);
            mux.frontend.socket_handler_mut().room = 1;
            assert!(
                survives_its_front_timeout(&mut mux),
                "closed a client that takes a byte at its deadline, tls: {tls}"
            );

            front_timeout_elapsed(&mut mux);
            assert!(
                !survives_its_front_timeout(&mut mux),
                "kept a client that takes nothing any more, tls: {tls}"
            );
        }
    }

    /// What an HTTP/2 client takes counts for the whole of its time, its SETTINGS
    /// acknowledged or not. Their deadline comes before the one of an idle client, and is
    /// gone once the acknowledgement is there.
    ///
    /// TO SEE THIS RED: in `Mux::reschedule`, take the mark from `Connection::poll_timeout`:
    /// it starts again with the acknowledgement, and forgets what left before.
    #[test]
    fn what_a_client_took_before_it_acknowledged_the_settings_counts() {
        let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16_384)));
        let mut mux = memory_client(&pool, true, b"");
        let client = mux.frontend.socket_handler_mut();
        (client.counts, client.room) = (true, 0);
        // Any frame does: this one needs no stream.
        let queued = mux.frontend.graceful_goaway(clock::now());
        assert!(matches!(queued, MuxResult::Continue), "{queued:?}");
        mux.frontend.arm_timeout(clock::now());
        mux.reschedule();
        let end = mux.frontend.idle_deadline().expect("the client has a time");
        assert!(
            mux.frontend.poll_timeout() < Some(end),
            "premise: the SETTINGS come first"
        );

        clock.advance(Duration::from_secs(1));
        memory_pass(&mut mux, 1);
        mux.frontend.socket_handler_mut().arrived = SETTINGS_ACK.to_vec();
        memory_pass(&mut mux, 0);
        assert_eq!(mux.frontend.poll_timeout(), Some(end), "premise: no other");

        for goes_on in [true, false] {
            let end = mux.frontend.idle_deadline().expect("the client has a time");
            clock.advance(end.duration_since(clock::now()));
            let result = mux.timeout(Token(0), &mut SessionMetrics::new(None));
            assert_eq!(result == StateResult::Continue, goes_on, "{result:?}");
        }
    }

    /// A session over TLS that a deadline closes has a `close_notify` to write, and
    /// closes behind it. No event of a socket asks for that write, so the timeout asks
    /// for the pass that makes it: the session used to stay for two more timeouts.
    ///
    /// An idle HTTP/2 client gets its `close_notify` behind a GOAWAY, in the timeout
    /// itself, and an HTTP/1.1 one behind a 408. One that never sent its SETTINGS is
    /// closed by the timeout, and `Mux::close` sends its `close_notify`
    /// (`H2Shell::initiate_close_notify`). What is left for this path is a
    /// connection with nothing more to say, such as this one, whose stream is done with.
    /// The passes of Sōzu recycle or close such a stream at once: it is set up here.
    ///
    /// TO SEE THIS RED: drop `self.timeouts.is_over` from `Mux::needs_ready_pass`, or
    /// from the last check of the loop of `Mux::ready_inner`.
    #[test]
    fn a_session_over_tls_with_nothing_to_say_leaves_when_its_time_is_over() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (stream, _peer) = connected_socket();
        let socket = BufferedTlsSocket {
            stream,
            buffered: false,
        };
        let mut frontend =
            Connection::new_h1_server(Ulid::generate(), socket, STAGED_FRONT_TIMEOUT);
        let Connection::H1(h1) = &mut frontend else {
            unreachable!("new_h1_server builds an H1 connection")
        };
        h1.stream = Some(0);
        let mut mux = mux_over(&pool, frontend);
        mux.context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("test context must create a stream");
        mux.context.streams[0].state = StreamState::Unlinked;
        front_timeout_elapsed(&mut mux);

        let result = mux.timeout(Token(0), &mut SessionMetrics::new(None));
        assert_eq!(result, StateResult::Continue, "a close_notify has to leave");
        assert!(mux.needs_ready_pass(), "nothing else will wake the session");
        assert_eq!(
            pass(&mut mux, Token(0), Ready::EMPTY),
            SessionResult::Close,
            "nothing is left to say"
        );
        assert!(
            !mux.frontend.socket_handler_mut().socket_wants_write(),
            "the client has its close_notify"
        );
    }

    /// Acknowledges the SETTINGS of Sōzu.
    const SETTINGS_ACK: [u8; 9] = [0, 0, 0, 4, 1, 0, 0, 0, 0];

    /// Fire the frontend timer of `mux`, then run the pass that the timeout asks for,
    /// as `Worker::timeout` does. Whether the session goes on, and the GOAWAYs that
    /// left.
    fn fire_front_timer(mux: &mut MemoryMux) -> (bool, Vec<(u32, u32)>) {
        let already_sent = mux.frontend.socket_handler_mut().sent.len();
        front_timeout_elapsed(mux);
        let result = mux.timeout(Token(0), &mut SessionMetrics::new(None));
        let goes_on = result != StateResult::CloseSession
            && (!mux.needs_ready_pass() || quiet_pass(mux) != SessionResult::Close);
        let sent = &mux.frontend.socket_handler_mut().sent[already_sent..];
        (goes_on, h2_goaways(sent))
    }

    /// Past the idle timeout of a stream, and not that of its connection.
    const TOO_LATE: Duration = Duration::from_secs(31);
    const CANCEL: u32 = 8;
    const PAGE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npage";
    /// The SETTINGS of a client that has no room for a response.
    const NO_WINDOW: &[u8] = &[0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0];
    /// A byte of stream 1.
    const DATA: &[u8] = &[0, 0, 1, 0, 0, 0, 0, 0, 1, b'x'];

    /// [`PAGE`] on stream 1, behind the SETTINGS of its server.
    fn h2_page() -> Vec<u8> {
        let mut page = vec![0, 0, 0, 4, 0, 0, 0, 0, 0];
        // `:status: 200` is the entry 8 of the static table.
        page.extend([0, 0, 1, 1, parser::FLAG_END_HEADERS, 0, 0, 0, 1, 0x88]);
        page.extend([0, 0, 4, 0, parser::FLAG_END_STREAM, 0, 0, 0, 1]);
        page.extend(b"page");
        page
    }

    /// A session over HTTP/2 whose client sent `bytes` and a request on stream 1, which has
    /// `ended` or not, and has a backend over HTTP/2 if `http2`. The clock is given.
    fn memory_stream(bytes: &[u8], ended: bool, http2: bool) -> (MemoryMux, clock::GivenClock) {
        let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16_384)));
        let mut request = memory_request(true, 1);
        if !ended {
            request[4] &= !parser::FLAG_END_STREAM;
        }
        let mut mux = memory_client(&pool, true, &[&SETTINGS_ACK, bytes, &request].concat());
        memory_dial(&mut mux, &pool, http2, MEMORY_BACKEND);
        (mux, clock)
    }

    /// The bytes and the resets that the client got on stream 1.
    fn on_stream_1(mux: &mut MemoryMux) -> (Vec<u8>, Vec<u32>) {
        let sent = &mux.frontend.socket_handler_mut().sent;
        (h2_stream_data(sent, 1), h2_reset_codes(sent, 1))
    }

    /// A worker that was held up reads what a client sent before it resets the streams of
    /// that client: DATA puts the deadline of an upload off, and room for a response lets it
    /// go. A client that sent nothing for its stream loses it in the same pass, and so does
    /// one that gives room for a byte now and then.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::poll_read_target`, call `cancel_timed_out_streams`
    /// in the place of `judge_streams`; or drop `judge_late_streams` from
    /// `Mux::ready_inner`.
    #[test]
    fn a_client_is_read_before_its_streams_are_reset() {
        const ROOM: &[u8] = &[0, 0, 4, 8, 0, 0, 0, 0, 1, 0, 1, 0, 0];
        const ROOM_FOR_ONE: &[u8] = &[0, 0, 4, 8, 0, 0, 0, 0, 1, 0, 0, 0, 1];
        let second = Duration::from_secs(1);

        for (grace, sent, is_on_time) in [
            (second, DATA, true),
            (second, &PING, false),
            (Duration::ZERO, DATA, false),
        ] {
            let (mut mux, clock) = memory_stream(b"", false, false);
            let Connection::H2(h2) = &mut mux.frontend else {
                unreachable!("the frontend speaks HTTP/2")
            };
            h2.core.stream_read_grace = grace;
            clock.advance(TOO_LATE);
            mux.frontend.socket_handler_mut().arrived = sent.to_vec();
            memory_pass(&mut mux, usize::MAX);
            let resets = if is_on_time { vec![] } else { vec![CANCEL] };
            assert_eq!(on_stream_1(&mut mux).1, resets, "{sent:?} within {grace:?}");
        }

        for (sent, expected) in [
            (ROOM, (b"page".to_vec(), vec![])),
            (ROOM_FOR_ONE, (b"p".to_vec(), vec![CANCEL])),
            (&PING, (vec![], vec![CANCEL])),
        ] {
            let (mut mux, clock) = memory_stream(NO_WINDOW, true, false);
            memory_backend(&mut mux).socket_handler_mut().arrived = PAGE.to_vec();
            memory_pass(&mut mux, usize::MAX);
            assert_eq!(on_stream_1(&mut mux), (vec![], vec![]), "premise: no room");
            clock.advance(TOO_LATE);
            mux.frontend.socket_handler_mut().arrived = sent.to_vec();
            memory_pass(&mut mux, usize::MAX);
            assert_eq!(on_stream_1(&mut mux), expected, "{sent:?}");
        }
    }

    /// What a client sent says nothing of a stream that waits for its backend, whose answer
    /// may be unread too, and its event later in the batch. The backend is read in the pass
    /// that finds the stream late: its answer goes, and the stream of a silent one is reset
    /// then and there.
    ///
    /// TO SEE THIS RED: in `Mux::judge_late_streams`, judge where the others are to be
    /// asked, or leave the backends out of that.
    #[test]
    fn a_backend_is_read_before_a_stream_that_waits_for_it_is_reset() {
        for http2 in [false, true] {
            for (answer, expected) in [
                (true, (b"page".to_vec(), vec![])),
                (false, (vec![], vec![CANCEL])),
            ] {
                let (mut mux, clock) = memory_stream(b"", true, http2);
                clock.advance(TOO_LATE);
                if answer {
                    let page = if http2 { h2_page() } else { PAGE.to_vec() };
                    memory_backend(&mut mux).socket_handler_mut().arrived = page;
                }
                mux.frontend.socket_handler_mut().arrived = PING.to_vec();
                mux.update_readiness(Token(0), Ready::READABLE | Ready::WRITABLE);
                assert_eq!(quiet_pass(&mut mux), SessionResult::Continue);
                assert_eq!(on_stream_1(&mut mux), expected, "over HTTP/2: {http2}");
            }
        }
    }

    /// To look for what a backend sent does not count as activity of that backend: when a
    /// stream of the client is late, the `back_timeout` of the others goes on. Bytes count.
    ///
    /// TO SEE THIS RED: drop `reads_without_event` from `ConnectionH1::poll_read_target` and
    /// from `ConnectionH2::poll_read_target`, or `arm_timeout` from their `handle_read`.
    #[test]
    fn a_silent_backend_keeps_its_timeout_when_it_is_asked_for_a_read() {
        for http2 in [false, true] {
            let (mut mux, clock) = memory_stream(b"", true, http2);
            let page = if http2 { h2_page() } else { PAGE.to_vec() };
            let (start, end) = page.split_at(page.len() - 2);
            memory_backend(&mut mux).socket_handler_mut().arrived = start.to_vec();
            memory_pass(&mut mux, usize::MAX);
            let deadline = memory_backend(&mut mux).poll_timeout();

            for (bytes, is_put_off) in [(&b""[..], false), (&end[..1], true)] {
                clock.advance(Duration::from_secs(5));
                let backend = memory_backend(&mut mux);
                backend.socket_handler_mut().arrived = bytes.to_vec();
                backend.ask_for_a_read();
                assert_eq!(quiet_pass(&mut mux), SessionResult::Continue);
                let backend = memory_backend(&mut mux);
                assert!(!backend.readiness().event.is_readable(), "it was read");
                let now = backend.poll_timeout();
                assert_eq!(now != deadline, is_put_off, "over HTTP/2: {http2}");
            }
        }
    }

    /// A backend that resets the connection cuts a response which only the end of the
    /// connection ends. The kernel tells of the reset once, so the read that looks for the
    /// answer of a late stream has to be the one that is told: the client gets what it gets
    /// when an event announced the reset, and never a response that looks whole.
    ///
    /// TO SEE THIS RED: `peek` at the socket in `Connection::ask_for_a_read`.
    #[test]
    fn a_response_cut_by_a_reset_is_not_whole_when_its_stream_is_late() {
        let [told_by_an_event, asked] = [true, false].map(|has_event| {
            let (mut mux, clock) = memory_stream(b"", true, false);
            memory_backend(&mut mux).socket_handler_mut().arrived =
                b"HTTP/1.1 200 OK\r\n\r\npa".to_vec();
            memory_pass(&mut mux, usize::MAX);
            assert_eq!(on_stream_1(&mut mux), (b"pa".to_vec(), vec![]), "premise");

            clock.advance(TOO_LATE);
            let backend = memory_backend(&mut mux).socket_handler_mut();
            (backend.reset, backend.ended) = (true, true);
            backend.error.set(Some(ErrorKind::ConnectionReset));
            if has_event {
                let events = Ready::READABLE | Ready::HUP | Ready::ERROR;
                mux.update_readiness(MEMORY_BACKEND, events);
            } else {
                mux.frontend.socket_handler_mut().arrived = PING.to_vec();
                mux.update_readiness(Token(0), Ready::READABLE | Ready::WRITABLE);
            }
            assert_eq!(quiet_pass(&mut mux), SessionResult::Continue);
            let sent = &mux.frontend.socket_handler_mut().sent;
            let ends = h2_frames(sent)
                .iter()
                .any(|&(_, flags, id, _)| id == 1 && flags & parser::FLAG_END_STREAM != 0);
            assert!(
                !ends,
                "a cut response looks whole, with an event: {has_event}"
            );
            on_stream_1(&mut mux)
        });
        assert_eq!(
            told_by_an_event.1.len(),
            1,
            "the client is told: {told_by_an_event:?}"
        );
        assert_eq!(asked, told_by_an_event);
    }

    /// An upload to a backend over HTTP/2 waits for its client: when the backend is read
    /// first, the DATA of that client may be unread still. A silent client loses its stream
    /// in the same pass.
    ///
    /// TO SEE THIS RED: in `Mux::judge_late_streams`, leave the frontend out of those that
    /// are asked, or the backends out of those that are judged.
    #[test]
    fn a_client_is_read_before_its_upload_to_a_backend_is_reset() {
        for (sent, resets) in [(DATA, vec![]), (b"", vec![CANCEL])] {
            let (mut mux, clock) = memory_stream(b"", false, true);
            let Connection::H2(h2) = memory_backend(&mut mux) else {
                unreachable!("the backend speaks HTTP/2")
            };
            // The values of a listener, which `memory_dial` does not read.
            h2.core.stream_idle_timeout = TOO_LATE - Duration::from_secs(1);
            h2.core.stream_read_grace = Duration::from_secs(1);
            clock.advance(TOO_LATE);
            mux.frontend.socket_handler_mut().arrived = sent.to_vec();
            memory_backend(&mut mux).socket_handler_mut().arrived = PING.to_vec();
            mux.update_readiness(MEMORY_BACKEND, Ready::READABLE | Ready::WRITABLE);
            assert_eq!(quiet_pass(&mut mux), SessionResult::Continue);
            let told = &memory_backend(&mut mux).socket_handler_mut().sent;
            assert_eq!(h2_reset_codes(told, 1), resets, "{sent:?}");
        }
    }

    /// A client that never stops sending, or whose reads are paused, does not keep its late
    /// streams past the time of the read, which counts once from the first pass that finds
    /// one late. The timer of the client ends it when no event does, and leaves the
    /// connection its own deadline.
    ///
    /// TO SEE THIS RED: leave the time out of `ConnectionH2::judge_streams`, or begin the read
    /// again at each pass; or drop `late_read_deadline` from `ConnectionH2::poll_timeout`,
    /// `is_due_for_late_streams_only` from `Mux::timeout_inner`, or `judged_streams` from
    /// `Mux::needs_ready_pass`.
    #[test]
    fn a_read_that_does_not_end_keeps_late_streams_for_a_second() {
        // An upload, or a response that waits for its window and has no backend any more.
        for (is_upload, has_events) in [(true, true), (true, false), (false, false)] {
            let window = if is_upload { b"" } else { NO_WINDOW };
            let (mut mux, clock) = memory_stream(window, !is_upload, false);
            if !is_upload {
                memory_backend(&mut mux).socket_handler_mut().arrived = PAGE.to_vec();
                memory_pass(&mut mux, usize::MAX);
                assert_eq!(on_stream_1(&mut mux), (vec![], vec![]), "premise: no room");
            }
            let connection_deadline = mux.frontend.poll_timeout();
            clock.advance(TOO_LATE);
            let end = clock::now() + Duration::from_secs(1);
            // Its socket is never found empty.
            let find_late = |mux: &mut MemoryMux| {
                mux.context.now = clock::now();
                let Connection::H2(h2) = &mut mux.frontend else {
                    unreachable!("the frontend speaks HTTP/2")
                };
                h2.core
                    .judge_streams(&mut mux.context, &mut EndpointClient(&mut mux.router));
                mux.update_readiness(Token(0), Ready::WRITABLE);
                assert_eq!(quiet_pass(mux), SessionResult::Continue);
            };
            find_late(&mut mux);
            assert_eq!(mux.timeouts.frontend.deadline(), Some(end));
            clock.advance(Duration::from_millis(999));
            find_late(&mut mux);
            assert_eq!(on_stream_1(&mut mux).1, [0; 0], "it has a millisecond left");

            clock.advance(Duration::from_millis(1));
            if has_events {
                find_late(&mut mux);
            } else {
                let result = mux.timeout(Token(0), &mut SessionMetrics::new(None));
                assert_eq!(result, StateResult::Continue);
                assert!(mux.needs_ready_pass(), "nobody writes the reset");
                assert_eq!(quiet_pass(&mut mux), SessionResult::Continue);
            }
            assert_eq!(on_stream_1(&mut mux).1, [CANCEL], "events: {has_events}");
            assert!(!mux.needs_ready_pass());
            assert_eq!(mux.frontend.poll_timeout(), connection_deadline);
        }
    }

    /// A soft stop finds a stream late on a connection that ends on an error, whose client
    /// has no room for the GOAWAY yet. The pass that writes that GOAWAY releases the stream,
    /// and logs its request: judging the stream as well would log it a second time.
    ///
    /// TO SEE THIS RED: let `ConnectionH2::timed_out_streams` judge a connection that
    /// lingers. The request is logged as `session close`, then as `H2::IdleTimeout`.
    #[test]
    fn a_late_stream_of_a_connection_in_error_is_logged_once() {
        let output = crate::capture_test_logs(|| {
            let (mut mux, clock) = memory_stream(b"", false, false);
            mux.frontend.socket_handler_mut().room = 0;
            let Connection::H2(h2) = &mut mux.frontend else {
                unreachable!("the frontend speaks HTTP/2")
            };
            let queued = h2.core.goaway(H2Error::EnhanceYourCalm);
            assert!(matches!(queued, MuxResult::Continue), "{queued:?}");
            clock.advance(TOO_LATE);
            assert!(!mux.shutting_down(), "premise: the GOAWAY waits for room");
            memory_pass(&mut mux, usize::MAX);
            assert!(mux.frontend.is_lingering(), "{:?}", mux.frontend);
            let proxy = Rc::new(RefCell::new(RemoveOnlyProxy));
            mux.close(proxy, &mut SessionMetrics::new(None));
        });
        let lines: Vec<&str> = output
            .split('\n')
            .filter(|line| line.contains("-ACCESS"))
            .collect();
        assert!(
            matches!(*lines, [line] if line.contains("session close")),
            "one line: {lines:#?}"
        );
    }

    /// The pass of [`Mux::needs_ready_pass`]: no socket has an event.
    fn quiet_pass(mux: &mut MemoryMux) -> SessionResult {
        mux.ready(
            Rc::new(RefCell::new(NoDialSession)),
            Rc::new(RefCell::new(RemoveOnlyProxy)),
            &mut SessionMetrics::new(None),
        )
    }

    /// An HTTP/2 client that asked for `/` and has the answer. Its backend, over
    /// HTTP/1.1, is kept for the next request. `ended` says whether the client ended
    /// its request.
    fn answered_memory_client(pool: &Rc<RefCell<Pool>>, ended: bool) -> MemoryMux {
        let mut request = memory_request(true, 1);
        if !ended {
            request[4] &= !parser::FLAG_END_STREAM;
        }
        let mut mux = memory_client(pool, true, &[&SETTINGS_ACK[..], &request].concat());
        memory_dial(&mut mux, pool, false, MEMORY_BACKEND);
        memory_backend(&mut mux).socket_handler_mut().arrived =
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody".to_vec();
        memory_pass(&mut mux, usize::MAX);
        memory_pass(&mut mux, usize::MAX);
        let sent = &mux.frontend.socket_handler_mut().sent;
        assert_eq!(h2_stream_data(sent, 1), b"body", "premise: it is answered");
        mux
    }

    /// The idle timeout of an HTTP/2 client that closes its session says so in a
    /// GOAWAY(NO_ERROR), with the last stream that Sōzu may have acted on (RFC 9113
    /// §6.8). A client that waits for an answer gets that first. One that never greeted
    /// has no SETTINGS of Sōzu yet, which come before all the rest, and hears nothing.
    ///
    /// TO SEE THIS RED: drop the call of `Connection::goaway_before_idle_close` from
    /// `Mux::timeout_inner`, or `awaits_client_settings` from
    /// `ConnectionH2::goaway_before_idle_close`, for the last three.
    #[test]
    fn an_idle_http2_client_is_told_which_stream_was_the_last() {
        const CANCEL_1: [u8; 13] = [0, 0, 4, 3, 0, 0, 0, 0, 1, 0, 0, 0, 8];

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 256, 16384)));
        let greeted = |bytes: &[u8]| memory_client(&pool, true, &[&SETTINGS_ACK, bytes].concat());
        let ungreeted = |bytes: &[u8]| memory_session(&pool, true, bytes.to_vec());
        let asked = |bytes: &[u8]| {
            let (mut mux, _) = memory_exchange(&pool, true, false);
            mux.frontend.socket_handler_mut().arrived = [&SETTINGS_ACK, bytes].concat();
            memory_pass(&mut mux, usize::MAX);
            mux
        };
        let mut unfinished = memory_request(true, 1);
        unfinished[4] &= !parser::FLAG_END_HEADERS;

        // How many timeouts pass before the one that closes, and the last stream.
        let cases = [
            ("it asked for nothing", greeted(&[]), 0, Some(0)),
            (
                "it is answered",
                answered_memory_client(&pool, true),
                0,
                Some(1),
            ),
            (
                "it is answered, and never ended its request",
                answered_memory_client(&pool, false),
                0,
                Some(1),
            ),
            ("it cancelled its request", asked(&CANCEL_1), 0, Some(1)),
            (
                "its field block is unfinished",
                greeted(&unfinished),
                0,
                Some(0),
            ),
            ("its backend is silent", asked(&[]), 1, Some(1)),
            (
                "its request has no backend yet",
                greeted(&memory_request(true, 1)),
                1,
                Some(1),
            ),
            ("it said nothing", ungreeted(&[]), 0, None),
            (
                "its preface is unfinished",
                ungreeted(&H2_PREFACE[..10]),
                0,
                None,
            ),
            ("its SETTINGS never came", ungreeted(H2_PREFACE), 0, None),
        ];
        for (case, mut mux, before, last_stream) in cases {
            for _ in 0..before {
                assert_eq!(fire_front_timer(&mut mux), (true, vec![]), "{case}");
            }
            let told: Vec<_> = last_stream.map(|last| (last, 0)).into_iter().collect();
            let lingers = last_stream.is_some();
            assert_eq!(fire_front_timer(&mut mux), (lingers, told), "{case}");
            assert_eq!(mux.frontend.is_lingering(), lingers, "{case}");
        }

        let mut mux = greeted(&[]);
        mux.frontend
            .readiness_mut()
            .event
            .insert(Ready::WRITE_CLOSED);
        assert_eq!(fire_front_timer(&mut mux), (false, vec![]), "it hung up");
        let Connection::H2(h2) = &mux.frontend else {
            unreachable!("the client speaks HTTP/2")
        };
        let is_counted = matches!(h2.core.state, H2State::GoAway);
        assert!(!is_counted, "no GOAWAY is counted when nobody can get it");
    }

    /// The client of an idle session that closes has a second to read the GOAWAY, as
    /// behind an error, and the session keeps no backend meanwhile. Nothing else wakes
    /// it before, so the timeout asks for the pass that lets go of them. What the client
    /// sends in that second is dropped, and its end closes the session.
    ///
    /// TO SEE THIS RED: leave `graceful_goaway` as it is in
    /// `ConnectionH2::goaway_before_idle_close` (the deadline is then
    /// `request_timeout`, and the pass keeps the backend), or drop
    /// `Mux::has_unread_h2_linger` from `Mux::needs_ready_pass`.
    #[test]
    fn an_idle_http2_client_has_a_second_to_read_its_goaway() {
        const SECOND: Duration = Duration::from_secs(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
        for client_ends in [false, true] {
            let mut mux = answered_memory_client(&pool, true);
            assert!(!mux.router.backends.is_empty(), "premise: one is kept");
            let before = Instant::now();
            front_timeout_elapsed(&mut mux);
            let result = mux.timeout(Token(0), &mut SessionMetrics::new(None));
            let after = Instant::now();
            assert_eq!(result, StateResult::Continue);
            let Connection::H2(h2) = &mux.frontend else {
                unreachable!("the frontend speaks HTTP/2")
            };
            let shared::Linger::Draining {
                deadline,
                remaining,
            } = h2.core.linger
            else {
                panic!("the session lingers, got {:?}", h2.core.linger)
            };
            assert!(
                deadline >= before + SECOND && deadline <= after + SECOND,
                "{:?} for the client",
                deadline.saturating_duration_since(before)
            );
            assert_eq!(remaining, shared::ERROR_GOAWAY_LINGER_MAX_BYTES);

            assert!(mux.needs_ready_pass(), "the backend waits for the client");
            assert_eq!(quiet_pass(&mut mux), SessionResult::Continue);
            assert!(mux.router.backends.is_empty(), "the backend is still there");
            assert!(!mux.needs_ready_pass(), "nothing is left to do");
            assert_eq!(mux.frontend.poll_timeout(), Some(deadline));

            // A request that crossed the GOAWAY.
            mux.frontend.socket_handler_mut().arrived = memory_request(true, 3);
            let already_sent = mux.frontend.socket_handler_mut().sent.len();
            assert_eq!(memory_turn(&mut mux), SessionResult::Continue);
            let socket = mux.frontend.socket_handler_mut();
            assert!(socket.arrived.is_empty(), "a close would reset the client");
            assert_eq!(socket.sent.len(), already_sent, "its write side is shut");

            if client_ends {
                socket.ended = true;
                mux.update_readiness(Token(0), Ready::HUP);
                assert_eq!(memory_turn(&mut mux), SessionResult::Close);
            } else {
                assert_eq!(fire_front_timer(&mut mux), (false, vec![]));
            }
        }
    }

    /// Which timer of a session fires.
    #[derive(Debug, Clone, Copy)]
    enum Fires {
        /// The backend was silent for `back_timeout`.
        Backend,
        /// The client was silent for `front_timeout`.
        Client,
        /// The same, and the stream was idle, or its window shut, for
        /// `h2_stream_idle_timeout_seconds`.
        IdleStream,
    }

    /// Make `which` the timer of `mux` that has just elapsed, and fire it.
    fn fire(mux: &mut MemoryMux, which: Fires) {
        if let (Fires::IdleStream, Connection::H2(h2)) = (which, &mut mux.frontend) {
            h2.core.stream_idle_timeout = Duration::ZERO;
            std::thread::sleep(Duration::from_millis(1));
        }
        let token = if let Fires::Backend = which {
            let deadline = Some(Instant::now() - Duration::from_millis(1));
            match memory_backend(mux) {
                Connection::H1(h1) => h1.timeout_deadline = deadline,
                Connection::H2(h2) => h2.core.timeout_deadline = deadline,
            }
            mux.reschedule();
            MEMORY_BACKEND
        } else {
            front_timeout_elapsed(mux);
            Token(0)
        };
        let result = mux.timeout(token, &mut SessionMetrics::new(None));
        assert_eq!(
            result,
            StateResult::Continue,
            "premise: the session goes on"
        );
    }

    /// The codes of the RST_STREAM frames that the backend of `mux` got on stream 1.
    fn resets_of_the_backend(mux: &mut MemoryMux) -> Vec<u32> {
        h2_reset_codes(&memory_backend(mux).socket_handler_mut().sent, 1)
    }

    /// The deadlines of the client and of the backend.
    fn deadlines(mux: &MemoryMux) -> [Option<Instant>; 2] {
        let backend = mux.router.backends.get(&MEMORY_BACKEND);
        let backend = backend.expect("the session keeps its backend");
        [mux.frontend.poll_timeout(), backend.poll_timeout()]
    }

    /// A timer that ends a request tells its HTTP/2 backend at once, with a
    /// RST_STREAM(CANCEL), that nobody waits for the answer: no event of a socket
    /// will come to have it written. The backend used to work on until the client
    /// said something, or until its session ended. The pass that writes it moves no
    /// deadline and closes nothing, and a timer that leaves nothing to write asks for
    /// no pass.
    ///
    /// TO SEE THIS RED: drop `Mux::has_backend_to_write` from `Mux::needs_ready_pass`.
    #[test]
    fn a_timer_that_ends_a_request_tells_its_http2_backend_at_once() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 256, 16384)));
        let [(_, whole), ..] = memory_responses(1000);
        let [(_, long), ..] = memory_responses(100_000);
        let half = &whole[..whole.len() - parser::FRAME_HEADER_SIZE];
        let (none, whole) = (&[][..], &whole[..]);
        // More than the client takes, or than its window lets through.
        let long = &long[..];

        // Whether the client speaks HTTP/2, whether it ended its request, what the
        // backend answered so far, the timer, and whether the backend has to be told.
        let (http1, http2) = (false, true);
        let cases = [
            ("no answer", http1, true, none, Fires::Backend, true),
            ("no answer", http2, true, none, Fires::Backend, true),
            ("no answer", http1, true, none, Fires::Client, true),
            ("no answer", http2, true, none, Fires::Client, true),
            ("no answer", http2, true, none, Fires::IdleStream, true),
            ("half", http1, true, half, Fires::Backend, true),
            ("half", http2, true, half, Fires::Backend, true),
            ("half", http2, true, half, Fires::IdleStream, true),
            ("upload", http2, false, whole, Fires::Backend, true),
            ("upload", http2, false, whole, Fires::IdleStream, true),
            ("not read", http1, true, long, Fires::Client, true),
            ("not read", http2, true, long, Fires::Client, true),
            ("not read", http2, true, long, Fires::IdleStream, true),
            // The backend may still go on.
            ("half", http1, true, half, Fires::Client, false),
            ("half", http2, true, half, Fires::Client, false),
            ("not read", http1, true, long, Fires::Backend, false),
            ("not read", http2, true, long, Fires::Backend, false),
            // It has nothing left to do.
            ("whole", http1, true, whole, Fires::Backend, false),
            ("whole", http2, true, whole, Fires::Backend, false),
        ];
        for (answer, http2, ended, response, timer, is_told) in cases {
            let case = format!("{answer}, http2={http2}, ended={ended}, {timer:?}");
            let mut request = memory_request(http2, 1);
            if !ended {
                request[4] &= !parser::FLAG_END_STREAM;
            }
            if http2 {
                request.splice(0..0, SETTINGS_ACK);
            }
            let mut mux = memory_client(&pool, http2, &request);
            memory_dial(&mut mux, &pool, true, MEMORY_BACKEND);
            memory_backend(&mut mux).socket_handler_mut().arrived = response.to_vec();
            for _ in 0..8 {
                memory_pass(&mut mux, 8000);
            }
            assert!(resets_of_the_backend(&mut mux).is_empty(), "{case}");

            fire(&mut mux, timer);
            assert_eq!(mux.needs_ready_pass(), is_told, "{case}");
            let before = deadlines(&mux);
            assert_eq!(quiet_pass(&mut mux), SessionResult::Continue, "{case}");
            let expected: &[u32] = if is_told {
                &[H2Error::Cancel as u32]
            } else {
                &[]
            };
            assert_eq!(resets_of_the_backend(&mut mux), expected, "{case}");
            assert_eq!(deadlines(&mux), before, "{case}: a deadline moved");
            assert!(!mux.needs_ready_pass(), "{case}: nothing is left to do");
        }
    }

    /// The pass that tells a backend that its request is over leaves the other
    /// requests of the client alone: their backend keeps its deadline, and answers.
    /// A backend whose socket has no room is told once it has some, and meanwhile the
    /// session waits for that event.
    ///
    /// TO SEE THIS RED: drop `Mux::has_backend_to_write` from `Mux::needs_ready_pass`.
    #[test]
    fn a_request_that_a_timer_ends_leaves_the_others_alone() {
        const OTHER: Token = Token(2);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
        for has_room in [true, false] {
            let mut mux = memory_client(&pool, true, &memory_request(true, 1));
            memory_dial(&mut mux, &pool, true, MEMORY_BACKEND);
            mux.frontend.socket_handler_mut().arrived =
                [&SETTINGS_ACK, &memory_request(true, 3)[..]].concat();
            memory_io(&mut mux);
            let other = memory_dial(&mut mux, &pool, true, OTHER);
            if !has_room {
                memory_backend(&mut mux).socket_handler_mut().room = 0;
            }
            let deadline = |mux: &MemoryMux| mux.router.backends.get(&OTHER)?.poll_timeout();
            let before = deadline(&mux);
            assert!(before.is_some(), "premise: the other one has a deadline");

            fire(&mut mux, Fires::Backend);
            assert!(mux.needs_ready_pass(), "has_room={has_room}");
            assert_eq!(quiet_pass(&mut mux), SessionResult::Continue);
            assert!(!mux.needs_ready_pass(), "the next event is soon enough");
            if !has_room {
                assert!(resets_of_the_backend(&mut mux).is_empty(), "no room");
                memory_backend(&mut mux).socket_handler_mut().room = usize::MAX;
                mux.update_readiness(MEMORY_BACKEND, Ready::WRITABLE);
                assert_eq!(quiet_pass(&mut mux), SessionResult::Continue);
            }
            assert_eq!(resets_of_the_backend(&mut mux), [H2Error::Cancel as u32]);
            assert_eq!(deadline(&mux), before, "has_room={has_room}");
            assert_eq!(
                mux.context.streams[other].state,
                StreamState::Linked(OTHER),
                "has_room={has_room}"
            );

            let [(_, response), ..] = memory_responses(1000);
            let backend = mux.router.backends.get_mut(&OTHER);
            let backend = backend.expect("the session keeps its backends");
            backend.socket_handler_mut().arrived = response;
            memory_pass(&mut mux, usize::MAX);
            memory_pass(&mut mux, usize::MAX);
            let sent = &mux.frontend.socket_handler_mut().sent;
            assert_eq!(h2_stream_data(sent, 3), [b'r'; 1000], "has_room={has_room}");
        }
    }

    /// The linger behind a GOAWAY(SETTINGS_TIMEOUT) starts with a timer as well, and
    /// lets go of the backends in the same way. That of an HTTP/1.1 client whose request
    /// came too late has nothing to let go of, and asks for no pass.
    ///
    /// TO SEE THIS RED: drop `Mux::has_unread_h2_linger` from `Mux::needs_ready_pass`,
    /// or have it answer for an HTTP/1.1 frontend too.
    #[test]
    fn a_linger_that_a_timer_starts_asks_for_a_pass_over_http2_alone() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
        let (mut mux, _) = memory_exchange(&pool, true, false);
        let Connection::H2(h2) = &mut mux.frontend else {
            unreachable!("the frontend speaks HTTP/2")
        };
        h2.core.settings_sent_at = Some(Instant::now() - Duration::from_secs(6));
        let settings_timeout = H2Error::SettingsTimeout as u32;
        assert_eq!(
            fire_front_timer(&mut mux),
            (true, vec![(1, settings_timeout)])
        );
        assert!(mux.frontend.is_lingering(), "the client may still send");
        assert!(mux.router.backends.is_empty(), "the backend is still there");
        assert!(!mux.needs_ready_pass(), "nothing is left to do");

        let mut mux = memory_client(&pool, false, b"POST /upl");
        front_timeout_elapsed(&mut mux);
        let result = mux.timeout(Token(0), &mut SessionMetrics::new(None));
        assert_eq!(result, StateResult::Continue);
        assert!(mux.frontend.is_lingering(), "the client may still send");
        assert!(!mux.needs_ready_pass(), "its next event is soon enough");
    }

    /// The timer of a client reaches its SETTINGS deadline before the event of the
    /// acknowledgement that waits in the socket: the session reads it and goes on. When its
    /// reads are paused, it has one more second, which the timer ends without any event.
    ///
    /// TO SEE THIS RED: for the first half, drop the call of
    /// `read_before_settings_ack_timeout` from `Mux::timeout_inner`. For the second one,
    /// drop `settings_ack_read_until` from `ConnectionH2::poll_timeout`.
    #[test]
    fn the_settings_deadline_of_a_client_waits_for_one_read() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
        let overdue = || {
            let mut mux = memory_client(&pool, true, b"");
            let Connection::H2(h2) = &mut mux.frontend else {
                unreachable!("the frontend speaks HTTP/2")
            };
            h2.core.settings_sent_at = Some(Instant::now() - Duration::from_secs(60));
            h2.core.readiness.event = Ready::EMPTY;
            h2.socket.arrived = SETTINGS_ACK.to_vec();
            mux
        };
        let mut mux = overdue();
        assert_eq!(fire_front_timer(&mut mux), (true, vec![]));
        let Connection::H2(h2) = &mux.frontend else {
            unreachable!("the frontend speaks HTTP/2")
        };
        assert_eq!(h2.core.settings_sent_at, None, "the session read it");
        // Its idle timeout passed as well, and still ends it.
        assert!(mux.frontend.poll_timeout().is_some(), "no timer is left");
        assert_eq!(
            mux.timeouts.frontend.deadline(),
            mux.frontend.poll_timeout()
        );

        let mut mux = overdue();
        mux.frontend
            .readiness_mut()
            .interest
            .remove(Ready::READABLE);
        let before = Instant::now();
        assert_eq!(fire_front_timer(&mut mux), (true, vec![]));
        assert!(!mux.needs_ready_pass(), "its reads are paused");
        let end = mux.frontend.poll_timeout().expect("a timer is set");
        let second = Duration::from_secs(1);
        assert!(end >= before + second && end <= Instant::now() + second);
        std::thread::sleep(end.saturating_duration_since(Instant::now()));
        let already_sent = mux.frontend.socket_handler_mut().sent.len();
        mux.timeout(Token(0), &mut SessionMetrics::new(None));
        quiet_pass(&mut mux);
        let sent = &mux.frontend.socket_handler_mut().sent[already_sent..];
        assert_eq!(h2_goaways(sent), [(0, H2Error::SettingsTimeout as u32)]);
    }

    /// A read over TLS that found the socket empty is remembered until the next event
    /// (`RecvMemory`). The read that a late SETTINGS deadline asks for comes without one,
    /// from the timer as from a pass that another socket woke, and has to ask the socket.
    ///
    /// TO SEE THIS RED: in `H2Shell::read_before_settings_ack_timeout`, drop the call of
    /// `forget_empty_socket`.
    #[test]
    fn the_settings_deadline_of_a_tls_client_reads_the_socket_without_an_event() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        for timer in [true, false] {
            let (mut mux, mut wire, mut client) = mux_over_tls(&pool, true);
            let mut send = |mux: &mut Mux<_, _>, frame: &[u8]| {
                use std::io::Write;
                client.writer().write_all(frame).expect("room for a frame");
                client.write_tls(&mut wire).expect("the record must leave");
                test_support::wait_for_input(mux.frontend.socket());
            };
            // A PING, whose read finds the socket empty behind it.
            send(
                &mut mux,
                &[&[0, 0, 8, 6, 0, 0, 0, 0, 0][..], &[0; 8]].concat(),
            );
            let read = pass(&mut mux, Token(0), Ready::READABLE | Ready::WRITABLE);
            assert_eq!(read, SessionResult::Continue, "timer: {timer}");

            let Connection::H2(h2) = &mut mux.frontend else {
                unreachable!("the frontend speaks HTTP/2")
            };
            h2.core.settings_sent_at = Some(Instant::now() - Duration::from_secs(60));
            send(&mut mux, &SETTINGS_ACK);
            if timer {
                front_timeout_elapsed(&mut mux);
                let result = mux.timeout(Token(0), &mut SessionMetrics::new(None));
                assert_eq!(result, StateResult::Continue);
                assert!(mux.needs_ready_pass(), "nothing asks for the read");
            }
            let woken = if timer { Ready::EMPTY } else { Ready::WRITABLE };
            mux.frontend.readiness_mut().interest.insert(woken);
            let read = pass(&mut mux, Token(0), woken);
            assert_eq!(read, SessionResult::Continue, "timer: {timer}");
            let Connection::H2(h2) = &mux.frontend else {
                unreachable!("the frontend speaks HTTP/2")
            };
            assert_eq!(h2.core.settings_sent_at, None, "timer: {timer}");
            // A GOAWAY ends that wait as well, and moves the state.
            let goes_on = matches!(h2.core.state, h2::H2State::Header);
            assert!(goes_on, "timer: {timer}, {:?}", h2.core.state);
        }
    }

    /// The same goes for the client of a session whose backend has late streams: it is
    /// asked for a read without an event.
    ///
    /// TO SEE THIS RED: drop `forget_empty_socket` from `Connection::ask_for_a_read`.
    #[test]
    fn a_tls_client_that_is_asked_for_a_read_is_read_without_an_event() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut wire, mut client) = mux_over_tls(&pool, true);
        // The read of a PING finds the socket empty behind it, then the client goes on.
        for (frame, event) in [
            (&PING[..], Ready::READABLE | Ready::WRITABLE),
            (&SETTINGS_ACK[..], Ready::EMPTY),
        ] {
            client.writer().write_all(frame).expect("room for a frame");
            client.write_tls(&mut wire).expect("the record must leave");
            test_support::wait_for_input(mux.frontend.socket());
            if event.is_empty() {
                mux.frontend.ask_for_a_read();
            }
            let read = pass(&mut mux, Token(0), event);
            assert_eq!(read, SessionResult::Continue, "{frame:?}");
            let Connection::H2(h2) = &mut mux.frontend else {
                unreachable!("the frontend speaks HTTP/2")
            };
            if event.is_empty() {
                assert_eq!(h2.core.settings_sent_at, None, "the SETTINGS ACK is unread");
            }
            h2.core.settings_sent_at = Some(Instant::now());
        }
    }

    /// A soft stop and an idle timeout that meet send no GOAWAY twice: the advisory one
    /// of the drain, if it came first, then the last one. Whichever sent that, the client
    /// has a second.
    ///
    /// TO SEE THIS RED: drop the call of `Connection::goaway_before_idle_close` from
    /// `Mux::timeout_inner`, for the first half. For the second one, drop the
    /// `is_lingering` return of `Mux::shutting_down_inner`.
    #[test]
    fn an_idle_timeout_and_a_soft_stop_send_one_last_goaway() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
        let mut unfinished = memory_request(true, 1);
        unfinished[4] &= !parser::FLAG_END_HEADERS;
        let bytes = [&SETTINGS_ACK[..], &unfinished].concat();
        let mut mux = memory_client(&pool, true, &bytes);
        assert!(!mux.shutting_down(), "the rest of a request may come");
        assert_eq!(fire_front_timer(&mut mux), (true, vec![(0, 0)]));
        let sent = &mux.frontend.socket_handler_mut().sent;
        assert_eq!(h2_goaways(sent), drained_after(0));
        assert!(mux.frontend.is_lingering());

        let mut mux = memory_client(&pool, true, &SETTINGS_ACK);
        assert_eq!(fire_front_timer(&mut mux), (true, vec![(0, 0)]));
        let deadline = mux.frontend.poll_timeout();
        for _ in 0..3 {
            assert!(!mux.shutting_down(), "the client may still read");
        }
        assert_eq!(mux.frontend.poll_timeout(), deadline, "it has no more time");
        let sent = &mux.frontend.socket_handler_mut().sent;
        assert_eq!(h2_goaways(sent), [(0, 0)]);
        assert_eq!(fire_front_timer(&mut mux), (false, vec![]));
    }

    /// An idle client that has no room for the GOAWAY is closed at once. One that takes
    /// the GOAWAY, or a part of it, but not all of the `close_notify` behind it has one
    /// more `front_timeout` for the rest, and another one each time that it takes some of
    /// it. A timeout in which it takes nothing is the last.
    ///
    /// TO SEE THIS RED: drop the call of `Connection::goaway_before_idle_close` from
    /// `Mux::timeout_inner`: what waits is a `close_notify`, for one more timeout even
    /// without any room.
    ///
    /// The last assertion fails without the check of `H2State::GoAway` in
    /// `ConnectionH2::goaway_before_idle_close`. No timeout gets there today: it writes
    /// what waits first, then the session lingers.
    #[test]
    fn an_idle_http2_client_without_room_is_not_waited_for_twice() {
        /// The size of a `close_notify`, less than the buffer of the socket.
        const CLOSE_NOTIFY: usize = 24;

        for (tls, room, waits) in [
            (false, 0, false),
            (true, 0, false),
            (false, 5, true),
            (true, 5, true),
            (true, 20, true),
        ] {
            let case = format!("tls: {tls}, room for {room}");
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _peer) = h2_mux_over_a_metered_socket(&pool, tls);
            mux.frontend.socket_handler_mut().close_notify = if tls { CLOSE_NOTIFY } else { 0 };
            front_timeout_elapsed(&mut mux);
            mux.frontend.socket_handler_mut().room = room;
            assert_eq!(survives_its_front_timeout(&mut mux), waits, "{case}");
            if waits {
                assert!(!mux.frontend.is_lingering(), "{case}");
                for (room, waits) in [(1, true), (0, false)] {
                    front_timeout_elapsed(&mut mux);
                    mux.frontend.socket_handler_mut().room = room;
                    assert_eq!(survives_its_front_timeout(&mut mux), waits, "{case}");
                }
            }
        }

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 256, 16384)));
        let mut mux = memory_client(&pool, true, &SETTINGS_ACK);
        let greeting = mux.frontend.socket_handler_mut().sent.len();
        for room in [5, usize::MAX] {
            mux.frontend.socket_handler_mut().room = room;
            front_timeout_elapsed(&mut mux);
            let result = mux.timeout(Token(0), &mut SessionMetrics::new(None));
            assert_eq!(result, StateResult::Continue, "room for {room}");
        }
        assert_eq!(quiet_pass(&mut mux), SessionResult::Continue);
        let sent = &mux.frontend.socket_handler_mut().sent[greeting..];
        assert_eq!(h2_goaways(sent), [(0, 0)], "the rest, not another GOAWAY");
        assert!(mux.frontend.is_lingering(), "and a second to read it");
        let is_queued = mux.frontend.goaway_before_idle_close(&mux.context);
        assert!(!is_queued, "a final GOAWAY is the last one");
    }

    /// A session over TLS, its handshake done and, for HTTP/2, its preface read, and the
    /// two halves of its client: a socket, and the TLS on it.
    fn mux_over_tls(
        pool: &Rc<RefCell<Pool>>,
        is_h2: bool,
    ) -> (
        Mux<crate::over_mio::FrontRustls, test_support::TestListener>,
        std::net::TcpStream,
        rustls::ClientConnection,
    ) {
        let (socket, wire, client) = h2::tests::handshaken_front_rustls();
        if is_h2 {
            return (h2_mux_past_its_preface_over(pool, socket), wire, client);
        }
        let mut frontend =
            Connection::new_h1_server(Ulid::generate(), socket, STAGED_FRONT_TIMEOUT);
        let Connection::H1(h1) = &mut frontend else {
            unreachable!("new_h1_server builds an H1 connection")
        };
        h1.stream = Some(0);
        let mut mux = mux_over(pool, frontend);
        mux.context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("test context must create a stream");
        (mux, wire, client)
    }

    /// A TLS connection that broke carries nothing more (RFC 8446 §6.2): a record of the
    /// client does not open, and Sōzu tells it with an alert, or the client could not open
    /// one and sent such an alert itself. The session ends in the pass that reads it. It
    /// used to sleep until its timeout, and over HTTP/1.1 the alert of Sōzu never left.
    ///
    /// TO SEE THIS RED: drop the check on `SocketResult::Error` from
    /// `ConnectionH1::handle_read`, or from `ConnectionH2::handle_read`.
    #[test]
    fn a_session_whose_tls_connection_broke_ends_at_once() {
        use std::io::Write;

        use rustls::{AlertDescription, Error};

        /// No record begins like this.
        const NOISE: [u8; 64] = [b'G'; 64];

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        for is_h2 in [false, true] {
            for client_complains in [false, true] {
                let case = format!("HTTP/2: {is_h2}, the client complains: {client_complains}");
                let (mut mux, mut wire, mut client) = mux_over_tls(&pool, is_h2);

                if client_complains {
                    client.read_tls(&mut &NOISE[..]).expect("room for it");
                    client
                        .process_new_packets()
                        .expect_err("the client takes noise for a record");
                    client.write_tls(&mut wire).expect("the alert must leave");
                } else {
                    wire.write_all(&NOISE).expect("the noise must leave");
                }
                test_support::wait_for_input(mux.frontend.socket());
                assert_eq!(
                    pass(&mut mux, Token(0), Ready::READABLE | Ready::WRITABLE),
                    SessionResult::Close,
                    "{case}"
                );
                mux.close(
                    Rc::new(RefCell::new(RemoveOnlyProxy)),
                    &mut SessionMetrics::new(None),
                );

                if client_complains {
                    continue;
                }
                wire.set_nonblocking(false)
                    .and_then(|()| wire.set_read_timeout(Some(Duration::from_secs(5))))
                    .expect("the client waits for its alert, and not for ever");
                client.read_tls(&mut wire).expect("the client must read");
                assert_eq!(
                    client.process_new_packets().map(|_| ()),
                    Err(Error::AlertReceived(AlertDescription::DecodeError)),
                    "{case}"
                );
            }
        }
    }

    /// A client over TLS may end with a `close_notify` alone, and keep its TCP connection
    /// open until it has the one of Sōzu (RFC 5246 §7.2.1, RFC 8446 §6.1). The kernel
    /// reports no hang-up for that, so the read that finds the alert records it. The
    /// session used to stay until its timeout, and such a client with it.
    ///
    /// TO SEE THIS RED: drop `record_close_notify` from `H1Shell::readable`, or from
    /// `H2Shell::readable_inner`. Each fails the case of its own protocol.
    #[test]
    fn a_client_that_says_goodbye_over_tls_is_let_go_at_once() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        for is_h2 in [false, true] {
            let (mut mux, mut wire, mut client) = mux_over_tls(&pool, is_h2);
            client.send_close_notify();
            client.write_tls(&mut wire).expect("the alert must leave");
            test_support::wait_for_input(mux.frontend.socket());
            assert_eq!(
                pass(&mut mux, Token(0), Ready::READABLE | Ready::WRITABLE),
                SessionResult::Close,
                "HTTP/2: {is_h2}"
            );
            mux.close(
                Rc::new(RefCell::new(RemoveOnlyProxy)),
                &mut SessionMetrics::new(None),
            );

            wire.set_nonblocking(false)
                .and_then(|()| wire.set_read_timeout(Some(Duration::from_secs(5))))
                .expect("the client waits for its answer, and not for ever");
            client.read_tls(&mut wire).expect("the client must read");
            let state = client.process_new_packets().expect("a clean end");
            assert!(state.peer_has_closed(), "HTTP/2: {is_h2}");
        }
    }

    /// What a client sends right behind its settings waits until those of Sōzu are out.
    /// Its READABLE edge has to wait as well, because no other one comes: a pass that
    /// had nothing to read yet used to spend it, and the session slept until its
    /// timeout.
    ///
    /// TO SEE THIS RED: in the `H2State::ClientSettings` arm of
    /// `ConnectionH2::handle_read`, leave the interest in READABLE as it is.
    #[test]
    fn the_bytes_behind_the_settings_are_read_once_those_of_sozu_are_out() {
        use std::io::Write;

        const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
        const SETTINGS: [u8; 9] = [0, 0, 0, 4, 0, 0, 0, 0, 0];

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (stream, mut client) = connected_socket();
        let socket = MeteredSocket {
            stream,
            room: 10,
            sent: 0,
            tls: false,
            held: 0,
            close_notify: 0,
        };
        let h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Server,
            &mut PoolBufferSource::new(Rc::downgrade(&pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            STAGED_BACK_TIMEOUT,
            None,
            STAGED_FRONT_TIMEOUT,
            Some((h2::H2StreamId::Zero, h2::CLIENT_PREFACE_SIZE)),
            Ready::READABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");
        let mut mux = mux_over(&pool, Connection::H2(Box::new(h2)));
        let unread = |mux: &Mux<MeteredSocket, _>| {
            mux.frontend
                .socket()
                .peek(&mut [0; 100])
                .unwrap_or_default()
        };

        let wire = [PREFACE, &SETTINGS, &PING].concat();
        client.write_all(&wire).expect("the client must send");
        while unread(&mux) < wire.len() {
            std::thread::yield_now();
        }
        let edge = Ready::READABLE | Ready::WRITABLE;
        assert_eq!(pass(&mut mux, Token(0), edge), SessionResult::Continue);
        assert!(
            mux.frontend.has_pending_write() && unread(&mux) == PING.len(),
            "premise: the settings of Sōzu wait for the client"
        );

        mux.frontend.socket_handler_mut().room = usize::MAX;
        assert_eq!(
            pass(&mut mux, Token(0), Ready::WRITABLE),
            SessionResult::Continue
        );
        assert_eq!(unread(&mux), 0, "nothing else will announce the PING");
    }

    /// The page of a client that is late, or wrong, leaves whole however slow that
    /// client is to take it. It may end its stream in the meantime, or go on with
    /// something that no request can hold: either used to close the session in the
    /// middle of the page.
    ///
    /// TO SEE THIS RED: drop `is_told` from `Mux::frontend_exchange_in_flight`, or the
    /// arm on `answered` from the errors of `ConnectionH1::handle_read`.
    #[test]
    fn a_page_leaves_whole_whatever_its_client_does_meanwhile() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let page = |is_late: bool, meanwhile: &str| {
            let case = format!("late: {is_late}, then {meanwhile}");
            let (stream, mut client) = connected_socket();
            let socket = MeteredSocket {
                stream,
                room: 10,
                sent: 0,
                tls: false,
                held: 0,
                close_notify: 0,
            };
            let mut frontend =
                Connection::new_h1_server(Ulid::generate(), socket, STAGED_FRONT_TIMEOUT);
            let Connection::H1(h1) = &mut frontend else {
                unreachable!("new_h1_server builds an H1 connection")
            };
            h1.stream = Some(0);
            let mut mux = mux_over(&pool, frontend);
            mux.context
                .create_stream(Ulid::generate(), 1 << 16)
                .expect("test context must create a stream");
            let send =
                |mux: &mut Mux<MeteredSocket, _>, client: &mut std::net::TcpStream, bytes| {
                    client.write_all(bytes).expect("the client must send");
                    test_support::wait_for_input(mux.frontend.socket());
                    pass(mux, Token(0), Ready::READABLE | Ready::WRITABLE)
                };

            // Its page, of which it takes ten bytes.
            if is_late {
                let result = send(&mut mux, &mut client, b"GET / HTT");
                assert_eq!(result, SessionResult::Continue, "{case}");
                front_timeout_elapsed(&mut mux);
                assert!(survives_its_front_timeout(&mut mux), "{case}");
            } else {
                let result = send(&mut mux, &mut client, b"\0 / HTTP/1.1\r\n\r\n");
                assert_eq!(result, SessionResult::Continue, "{case}");
            }
            assert_eq!(mux.frontend.socket_handler_mut().sent, 10, "{case}");

            let mut end = Ready::EMPTY;
            match meanwhile {
                "it ends its stream" => {
                    client
                        .shutdown(std::net::Shutdown::Write)
                        .expect("the client must be able to half-close");
                    test_support::wait_for_input(mux.frontend.socket());
                    end = Ready::READABLE | Ready::HUP;
                    let result = pass(&mut mux, Token(0), end);
                    assert_eq!(result, SessionResult::Continue, "{case}");
                }
                "it goes on" => {
                    let result = send(&mut mux, &mut client, b"\0\r\n\r\n");
                    assert_eq!(result, SessionResult::Continue, "{case}");
                }
                _ => {}
            }
            mux.frontend.socket_handler_mut().room = usize::MAX;
            pass(&mut mux, Token(0), Ready::WRITABLE | end);
            mux.frontend.socket_handler_mut().sent
        };
        for is_late in [false, true] {
            let whole = page(is_late, "nothing");
            assert!(whole > 10, "premise: the client took a part of its page");
            for meanwhile in ["it ends its stream", "it goes on"] {
                assert_eq!(
                    page(is_late, meanwhile),
                    whole,
                    "late: {is_late}, {meanwhile}"
                );
            }
        }
    }

    /// The wheel may deliver a deadline early. The deadline stands, and so
    /// must what the client had taken when it was armed: counted again, the
    /// bytes it took since would no longer show.
    ///
    /// TO SEE THIS RED: in `Mux::reschedule`, compare the deadline with
    /// `self.timeouts.frontend.deadline()` instead of the mark's own.
    #[test]
    fn an_early_delivery_keeps_what_the_client_had_taken() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = h1_mux_holding_a_page(&pool, false, false);
        mux.reschedule();
        let armed = mux.timeouts.frontend_mark;
        assert_eq!(armed.1, Some(0), "premise: the client has taken nothing");

        mux.frontend.socket_handler_mut().sent += 1;
        let result = mux.timeout(Token(0), &mut SessionMetrics::new(None));

        assert_eq!(result, StateResult::Continue);
        assert_eq!(
            mux.frontend.poll_timeout(),
            armed.0,
            "premise: the delivery was early, the deadline stands"
        );
        assert_eq!(mux.timeouts.frontend_mark, armed);
    }

    /// `Worker::shut_down_sessions` offers a draining session its output every
    /// 100 ms. A pass the client takes nothing from leaves the deadline where
    /// it was, or `front_timeout` would never elapse and the worker never
    /// stop. One it takes a byte from pushes it, as an event does.
    ///
    /// TO SEE THIS RED: drop the restored deadline at the end of
    /// `Mux::drive_frontend_shutdown_io`.
    #[test]
    fn a_drain_pass_pushes_the_deadline_only_for_a_client_that_takes_something() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = h1_mux_holding_a_page(&pool, true, false);
        // The records TLS holds are what makes a drain pass write.
        mux.frontend.socket_handler_mut().held = 1;
        let deadline = Instant::now() + STAGED_FRONT_TIMEOUT / 2;
        let Connection::H1(h1) = &mut mux.frontend else {
            unreachable!("the helper builds an H1 frontend")
        };
        h1.timeout_deadline = Some(deadline);

        for pass in 0..3 {
            assert!(!mux.shutting_down(), "the page is still owed");
            assert_eq!(
                mux.frontend.poll_timeout(),
                Some(deadline),
                "drain pass {pass} moved the deadline of a client that takes nothing"
            );
        }

        mux.frontend.socket_handler_mut().room = 1;
        assert!(!mux.shutting_down(), "the page is still owed");
        assert!(
            mux.frontend
                .poll_timeout()
                .is_some_and(|moved| moved > deadline),
            "a client that takes some of its page gets another `front_timeout`"
        );
    }

    /// Have `peer` send `bytes` to the connection of `mux` behind `token`,
    /// and let the event loop see them.
    fn deliver(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        token: Token,
        peer: &mut std::net::TcpStream,
        bytes: &[u8],
    ) {
        use std::io::Write;

        peer.write_all(bytes).expect("the peer must write");
        let socket = match mux.router.backends.get(&token) {
            Some(backend) => backend.socket(),
            None => mux.frontend.socket(),
        };
        while socket.peek(&mut [0; 1]).is_err() {
            std::thread::yield_now();
        }
        mux.update_readiness(token, Ready::READABLE);
    }

    /// Run one pass of the event loop over `mux`, which must keep its session.
    /// Returns the instants around it.
    fn serve(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
    ) -> std::ops::RangeInclusive<Instant> {
        let before = Instant::now();
        let result = mux.ready(
            Rc::new(RefCell::new(NoDialSession)),
            Rc::new(RefCell::new(RemoveOnlyProxy)),
            &mut SessionMetrics::new(None),
        );
        assert!(matches!(result, SessionResult::Continue), "{result:?}");
        before..=Instant::now()
    }

    /// What a client sends behind a whole request starts its next one. It
    /// says neither that the client reads its response nor that the backend
    /// works on it, so it moves the deadline of neither: a byte was enough to
    /// clear the first, for good, and one now and then to postpone the second.
    ///
    /// A drain pass reads it all the same (`Mux::drive_frontend_shutdown_io`
    /// says why), and so does the event loop when the READABLE interest
    /// outlived the request: it came with the previous one, or whole before
    /// the `100 Continue` it asked for.
    ///
    /// TO SEE THIS RED: make `ConnectionH1::reads_ahead` answer `false`
    /// (`crates/proto/src/protocol/mux/h1.rs`), or read an H1 frontend in
    /// `Mux::drive_frontend_shutdown_io` only when its interest asks for it.
    #[test]
    fn bytes_behind_a_whole_request_move_no_deadline() {
        let refused = kawa::ParsingPhase::Error {
            marker: kawa::ParsingPhaseMarker::StatusLine,
            kind: kawa::ParsingErrorKind::Processing { message: "refused" },
        };
        for (draining, request) in [
            (false, kawa::ParsingPhase::Terminated),
            (true, kawa::ParsingPhase::Terminated),
            (true, refused),
        ] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let front_deadline = Instant::now() + Duration::from_secs(45);
            let back_deadline = Instant::now() + Duration::from_secs(20);
            let (mut mux, backend_token, mut client, _backend_peer) =
                mux_with_response_in_progress(&pool, true, front_deadline, back_deadline);
            mux.context.streams[0].front.parsing_phase = request;

            for sent in 1..=3 {
                deliver(&mut mux, Token(0), &mut client, b"G");
                if draining {
                    assert!(!mux.shutting_down(), "the response is still owed");
                } else {
                    mux.frontend
                        .readiness_mut()
                        .interest
                        .insert(Ready::READABLE);
                }
                serve(&mut mux);

                assert_eq!(
                    mux.context.streams[0].front.storage.unparsed_data().len(),
                    sent,
                    "every byte must be read, draining: {draining}"
                );
                assert_eq!(
                    mux.frontend.poll_timeout(),
                    Some(front_deadline),
                    "byte {sent} moved the deadline of the client, draining: {draining}"
                );
                assert_eq!(
                    mux.router
                        .backends
                        .get(&backend_token)
                        .and_then(|backend| backend.poll_timeout()),
                    Some(back_deadline),
                    "byte {sent} moved the deadline of the backend, draining: {draining}"
                );
            }
        }
    }

    /// A drain ends an exchange as any other close does. When the backend
    /// answered an upload before its end, the client is still sending: a
    /// connection closed at once answers those bytes with a reset, which
    /// destroys what the client has not read of its response.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_write`
    /// (`crates/proto/src/protocol/mux/h1.rs`), take the `closing-context` exit
    /// whenever the stream is closing. The pass that writes the response
    /// closes the session.
    #[test]
    fn a_drain_lingers_behind_an_early_response() {
        use std::io::Read;

        const ANSWER: &[u8] = b"HTTP/1.1 413 Content Too Large\r\nContent-Length: 2\r\n\r\nno";
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let Connection::H1(h1) = &mut mux.frontend else {
            unreachable!("the helper builds an H1 frontend")
        };
        h1.stream = Some(0);
        let upload = b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1000\r\n\r\n";
        let slots = read_h2_requests(&mut mux, &mut client, upload, 1);
        let backend = Token(1);
        let mut back_peer = link_to_new_h1_backend(&mut mux, slots[0], backend);
        mux.update_readiness(Token(0), Ready::WRITABLE);
        serve(&mut mux);

        assert!(!mux.shutting_down(), "the response is still owed");
        assert!(
            mux.context.streams[0].context.closing,
            "premise: the drain marks the stream"
        );
        deliver(&mut mux, backend, &mut back_peer, ANSWER);
        serve(&mut mux);
        assert!(
            matches!(&mux.frontend, Connection::H1(h1) if h1.is_lingering()),
            "the client has not sent its whole request: {:?}",
            mux.frontend
        );

        // The client sends more of its body, then reads its response.
        deliver(&mut mux, Token(0), &mut client, b"0123456789");
        serve(&mut mux);
        assert!(!mux.shutting_down(), "the client may still be sending");
        let mut received = Vec::new();
        client
            .set_nonblocking(false)
            .and_then(|()| client.set_read_timeout(Some(Duration::from_secs(5))))
            .and_then(|()| client.read_to_end(&mut received))
            .expect("the client must read its response to the end, not a reset");
        let received = String::from_utf8_lossy(&received);
        assert!(
            received.starts_with("HTTP/1.1 413 ")
                && received.contains("\r\nConnection: close\r\n")
                && received.ends_with("\r\n\r\nno"),
            "the client must have its response whole: {received:?}"
        );
    }

    /// A client that sends its requests one behind the other has the response
    /// to the first one whole, even when the connection closes behind it, here
    /// for a drain. What the client sent after the request that it answers is
    /// dropped, and it must be read for that: unread, it makes the kernel reset
    /// the connection, and the end of a large response is lost with it (RFC 9112
    /// §9.6). Once it is read, the drain waits for nothing more.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_write`
    /// (`crates/proto/src/protocol/mux/h1.rs`), let `pipelining` be `false`: the
    /// pass that writes the response closes the session. Or leave each session
    /// that lingers to its deadline in `Mux::shutting_down_inner`: the drain
    /// waits for `request_timeout`.
    #[test]
    fn a_close_lingers_when_another_request_waits_behind_the_answered_one() {
        use std::io::Read;

        const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
        const ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        // The next request is read with the first one, or still in the socket.
        for (first, second) in [(REQUEST.repeat(2), &b""[..]), (REQUEST.to_vec(), REQUEST)] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, mut client) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
            let Connection::H1(h1) = &mut mux.frontend else {
                unreachable!("the helper builds an H1 frontend")
            };
            h1.stream = Some(0);
            let slots = read_h2_requests(&mut mux, &mut client, &first, 1);
            let backend = Token(1);
            let mut back_peer = link_to_new_h1_backend(&mut mux, slots[0], backend);
            mux.update_readiness(Token(0), Ready::WRITABLE);
            serve(&mut mux);
            assert!(!mux.shutting_down(), "the response is still owed");
            if !second.is_empty() {
                deliver(&mut mux, Token(0), &mut client, second);
            }

            deliver(&mut mux, backend, &mut back_peer, ANSWER);
            serve(&mut mux);
            assert!(
                matches!(&mux.frontend, Connection::H1(h1) if h1.is_lingering()),
                "the client may still be sending: {:?}",
                mux.frontend
            );
            assert!(mux.shutting_down(), "nobody will serve another request");
            drop(mux);
            let mut received = Vec::new();
            client
                .set_nonblocking(false)
                .and_then(|()| client.set_read_timeout(Some(Duration::from_secs(5))))
                .and_then(|()| client.read_to_end(&mut received))
                .expect("the client must read its response to the end, not a reset");
            let received = String::from_utf8_lossy(&received);
            assert!(
                received.starts_with("HTTP/1.1 200 ") && received.ends_with("\r\n\r\nok"),
                "the client must have its response whole: {received:?}"
            );
        }
    }

    /// A response that its backend cuts ends the connection of an HTTP/1.1
    /// client, which may have sent its next request, and may have yet to receive
    /// the end of the whole response before this one. Sōzu reads what the client
    /// sent before it closes, as it does behind a whole response. It does not
    /// wait for that to log the request.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_write`
    /// (`crates/proto/src/protocol/mux/h1.rs`), take out one of the two calls of
    /// `linger_behind` that come before `H1::Complete`: the session closes. Leave
    /// the log of the first one to `Mux::close`: it comes with the linger.
    #[test]
    fn a_close_lingers_when_another_request_waits_behind_a_cut_response() {
        // The interim head is still queued when its backend leaves.
        for (response, first_room, message) in [
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\ncut",
                usize::MAX,
                "session close",
            ),
            ("HTTP/1.1 103 Early Hints\r\n\r\n", 0, "H1::Interim"),
        ] {
            let output = crate::capture_test_logs(move || {
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
                let (mut mux, _) = memory_exchange(&pool, false, false);
                mux.frontend.socket_handler_mut().arrived = b"GET /next HTTP/1.1\r\n".to_vec();
                let backend = memory_backend(&mut mux).socket_handler_mut();
                backend.arrived = response.into();
                backend.ended = true;
                mux.update_readiness(MEMORY_BACKEND, Ready::HUP);
                memory_pass(&mut mux, first_room);
                memory_pass(&mut mux, usize::MAX);

                let client = mux.frontend.socket_handler_mut();
                assert!(client.sent.starts_with(b"HTTP/1.1"), "premise: it began");
                assert!(client.arrived.is_empty(), "what the client sent is read");
                assert!(mux.frontend.is_lingering(), "{:?}", mux.frontend);
                assert!(
                    mux.context.streams[0].metrics.start.is_none(),
                    "the request is logged when its exchange ends"
                );
                let proxy = Rc::new(RefCell::new(RemoveOnlyProxy));
                mux.close(proxy, &mut SessionMetrics::new(None));
            });
            assert_eq!(output.matches(message).count(), 1, "one log: {output}");
        }
    }

    /// The head of a request can fill its buffer to the last byte. A drain that reads its
    /// client finds no room then, and drops the event: nothing is unparsed and nothing is
    /// readable, yet the next request may wait in the socket, where the close behind a page
    /// would turn it into a reset.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::linger_behind`
    /// (`crates/proto/src/protocol/mux/h1.rs`), leave `parked_on_buffer_pressure` out of
    /// `pipelining`: the session closes, with the next request unread.
    #[test]
    fn a_close_lingers_behind_a_head_that_filled_its_buffer() {
        const SIZE: usize = 16384;
        const NEXT: &[u8] = b"GET /next HTTP/1.1\r\n";

        let mut head = b"GET / HTTP/1.1\r\nHost: example.com\r\nX-Filler: \r\n\r\n".to_vec();
        let filler = vec![b'x'; SIZE - head.len()];
        head.splice(head.len() - 4..head.len() - 4, filler);
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, SIZE)));
        let mut mux = memory_client(&pool, false, &[&head, NEXT].concat());
        // The backend takes the beginning of the request.
        let socket = crate::transport::MemoryTransport {
            room: 200,
            ..Default::default()
        };
        let address = "192.0.2.1:80".parse().expect("a valid address");
        let backend = memory_h1_backend(&mut mux, address, socket);
        memory_send(&mut mux, backend, MEMORY_BACKEND);
        assert!(!mux.shutting_down(), "premise: a request is in flight");
        let client = mux.frontend.socket_handler_mut();
        assert_eq!(client.arrived, NEXT, "premise: there is no room for it");

        memory_backend(&mut mux).socket_handler_mut().ended = true;
        mux.update_readiness(MEMORY_BACKEND, Ready::READABLE | Ready::HUP);
        let result = mux.ready(
            Rc::new(RefCell::new(NoDialSession)),
            Rc::new(RefCell::new(RemoveOnlyProxy)),
            &mut SessionMetrics::new(None),
        );
        assert_eq!(result, SessionResult::Continue, "{:?}", mux.frontend);
        assert!(mux.frontend.is_lingering(), "{:?}", mux.frontend);
        let client = mux.frontend.socket_handler_mut();
        assert!(
            client.sent.starts_with(b"HTTP/1.1 502 "),
            "the client is told"
        );
        assert!(client.arrived.is_empty(), "what it sent is read");
    }

    /// A session that lingers behind a response has logged its request. What the
    /// client sends meanwhile is dropped, and is no request to log.
    ///
    /// Each pass started the service time of the open streams, and gave this one
    /// a request to log: the close logged the same response a second time, and
    /// counted its status twice.
    ///
    /// TO SEE THIS RED: in `Mux::ready_inner`, start the service time of each
    /// open stream, whether its metrics have a start or not.
    #[test]
    fn a_request_is_logged_once_when_its_session_lingers() {
        let output = crate::capture_test_logs(|| {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, slot) = memory_exchange(&pool, false, false);
            mux.context.streams[slot].context.keep_alive_frontend = false;
            let backend = memory_backend(&mut mux).socket_handler_mut();
            backend.arrived = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
            for next in ["GET /next HTTP/1.1\r\n", "Host: example.com\r\n"] {
                mux.frontend.socket_handler_mut().arrived = next.into();
                memory_pass(&mut mux, usize::MAX);
                assert!(mux.frontend.is_lingering(), "{:?}", mux.frontend);
            }
            let proxy = Rc::new(RefCell::new(RemoveOnlyProxy));
            mux.close(proxy, &mut SessionMetrics::new(None));
        });
        assert_eq!(output.matches("H1::Complete").count(), 1, "{output}");
        assert!(!output.contains("session close"), "{output}");
    }

    /// The first request of a connection may be refused without an answer. The
    /// client has nothing to receive then, whatever it sent behind that request,
    /// and Sōzu keeps nothing for it.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::linger_behind`
    /// (`crates/proto/src/protocol/mux/h1.rs`), let `answered` be `true`.
    #[test]
    fn a_refusal_without_an_answer_closes_at_once() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, slot) = memory_exchange(&pool, false, false);
        let stream = &mut mux.context.streams[slot];
        let readiness = mux.frontend.readiness_mut();
        readiness.event.insert(Ready::READABLE);
        let listener = mux.context.listener.clone();
        let _ = answers::silent_close_answer(stream, readiness, listener, None);
        let endpoint = EndpointClient(&mut mux.router);
        let result = mux.frontend.writable(&mut mux.context, endpoint);
        assert!(matches!(result, MuxResult::CloseSession), "{result:?}");
    }

    /// The reset of a client can come between the last write to it and the shutdown that
    /// begins a linger, which then fails. The session closes at once. What a stream still
    /// held behind the window of that client kept the close waiting: the pass ran to
    /// `MAX_LOOP_ITERATIONS`, and wrote nothing.
    ///
    /// TO SEE THIS RED: remove the `Ready::ERROR` that `H2Shell::linger_instead_of_closing`
    /// (`crates/proto/src/protocol/mux/h2.rs`) raises.
    #[test]
    fn a_client_that_resets_behind_the_last_goaway_is_not_waited_for() {
        const BODY: usize = 100_000;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, slot) = memory_exchange(&pool, true, false);
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {BODY}\r\n\r\n");
        let backend = memory_backend(&mut mux).socket_handler_mut();
        backend.arrived = [head.into_bytes(), vec![b'x'; BODY]].concat();
        memory_pass(&mut mux, usize::MAX);
        let held = &mux.context.streams[slot].back;
        assert!(!held.blocks.is_empty(), "premise: the window is full");

        // DATA belongs to a stream (RFC 9113, section 6.1): the connection ends.
        let client = mux.frontend.socket_handler_mut();
        client.arrived = vec![0; 9];
        client.left = true;
        mux.update_readiness(Token(0), Ready::READABLE | Ready::WRITABLE);
        LOOP_LIMIT_HITS.with(|hits| hits.set(0));
        let result = mux.ready(
            Rc::new(RefCell::new(NoDialSession)),
            Rc::new(RefCell::new(RemoveOnlyProxy)),
            &mut SessionMetrics::new(None),
        );
        assert_eq!(LOOP_LIMIT_HITS.with(|hits| hits.get()), 0);
        assert_eq!(result, SessionResult::Close);
        let sent = &mux.frontend.socket_handler_mut().sent;
        let goaway = [0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1];
        assert!(sent.ends_with(&goaway), "the client is told first");
    }

    /// A client breaks a rule in the middle of a response that its socket has no room for,
    /// sends more, and ends its stream. The drive of a soft stop reads nothing behind the
    /// GOAWAY, and must not forget that something is unread: once the rest of the response
    /// had left, the session closed on the half-close with those bytes unread, and the reset
    /// took the response and the GOAWAY away.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::poll_read_target`
    /// (`crates/proto/src/protocol/mux/h2.rs`), let a frontend in `H2State::GoAway` drop its
    /// READABLE event as the others do.
    #[test]
    fn a_soft_stop_reads_what_a_half_closed_client_sent_behind_its_mistake() {
        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody";
        // An empty WINDOW_UPDATE of the connection (RFC 9113, section 6.9), then a PING.
        const MISTAKE: [u8; 13] = [0, 0, 4, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        const PING: [u8; 17] = [0, 0, 8, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        const GOAWAY: [u8; 17] = [0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1];

        for stops in [false, true] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _) = memory_exchange(&pool, true, false);
            memory_backend(&mut mux).socket_handler_mut().arrived = RESPONSE.to_vec();
            // The write stops inside of the first frame.
            memory_pass(&mut mux, 5);

            let client = mux.frontend.socket_handler_mut();
            client.arrived = [&MISTAKE[..], &PING[..]].concat();
            client.ended = true;
            let ready = |mux: &mut MemoryMux| {
                mux.ready(
                    Rc::new(RefCell::new(NoDialSession)),
                    Rc::new(RefCell::new(RemoveOnlyProxy)),
                    &mut SessionMetrics::new(None),
                )
            };
            mux.update_readiness(Token(0), Ready::READABLE | Ready::HUP);
            assert_eq!(ready(&mut mux), SessionResult::Continue);
            if stops {
                assert!(!mux.shutting_down(), "premise: the GOAWAY has no room yet");
                let readiness = mux.frontend.readiness();
                assert!(readiness.event.is_readable(), "something is unread");
                assert!(!readiness.interest.is_readable(), "nothing reads it yet");
            }
            let client = mux.frontend.socket_handler_mut();
            assert_eq!(client.arrived, PING, "premise: it is not read yet");

            client.room = usize::MAX;
            let event = Ready::READABLE | Ready::WRITABLE | Ready::HUP;
            mux.update_readiness(Token(0), event);
            assert_eq!(ready(&mut mux), SessionResult::Close);
            let client = mux.frontend.socket_handler_mut();
            let told = client.sent.windows(17).any(|frame| frame == GOAWAY);
            assert!(told, "the client is told why");
            let unread = &client.arrived;
            assert!(unread.is_empty(), "stops: {stops}, unread: {unread:?}");
        }
    }

    /// The end of a response can still be in the socket of an HTTP/1.1 client when the
    /// worker stops, and what the client sent behind its request arrive in that same turn,
    /// before any event says so. The session closes at once, and reads those bytes first: a
    /// close that leaves them unread resets the connection, and the client loses that end.
    /// They start no request, whole or not. A client that got no response has nothing to
    /// lose, and is not read.
    ///
    /// TO SEE THIS RED: remove the call of `H1Shell::discard_unread_input` in
    /// `Mux::shutting_down`: the bytes stay. Read them with `Connection::readable`
    /// there: the ones past the buffer stay, and the whole request is counted.
    #[test]
    fn a_soft_stop_reads_what_no_event_has_announced_yet() {
        const NEXT: &[u8] = b"GET /next HTTP/1.1\r\nHost: example.com\r\n\r\n";

        for (served, sent, ended) in [
            (true, NEXT.to_vec(), true),
            (true, NEXT[..20].to_vec(), false),
            // More than a buffer, and more than one read of a drain.
            (true, NEXT.repeat(1000), true),
            (true, Vec::new(), false),
            (false, NEXT.to_vec(), true),
        ] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let mut mux = if served {
                let (mut mux, _) = memory_exchange(&pool, false, false);
                memory_backend(&mut mux).socket_handler_mut().arrived =
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
                memory_pass(&mut mux, usize::MAX);
                mux
            } else {
                memory_client(&pool, false, b"")
            };
            assert_eq!(mux.context.streams[0].state, StreamState::Idle, "premise");
            let event = mux.frontend.readiness().event;
            assert!(!event.is_readable(), "premise: nothing is announced");

            let client = mux.frontend.socket_handler_mut();
            assert_eq!(client.sent.ends_with(b"\r\n\r\nok"), served, "premise");
            client.arrived = sent.clone();
            client.ended = ended;
            assert!(
                mux.shutting_down(),
                "an idle session does not hold the worker"
            );

            let unread = mux.frontend.socket_handler_mut().arrived.len();
            let expected = if served { 0 } else { sent.len() };
            assert_eq!(
                unread,
                expected,
                "of {} bytes, served: {served}",
                sent.len()
            );
            let Connection::H1(h1) = &mux.frontend else {
                unreachable!("the helper builds an H1 frontend")
            };
            assert_eq!(h1.requests, usize::from(served), "no other request starts");
            assert_eq!(mux.context.streams[0].state, StreamState::Idle);
            assert!(mux.context.pending_links.is_empty(), "nor is one linked");
        }
    }

    /// A soft stop keeps a request that waits for its connection to a backend, even past
    /// the time that it leaves the idle clients. What bounds it is the deadline of the
    /// client, as before the stop: the request is answered 503 then, and the session ends.
    /// The page of an operator does not have to say that the connection closes. The worker
    /// adds it, or its client would send a request to a connection that ends.
    ///
    /// TO SEE THIS RED: in `Mux::shutting_down_inner`, let a request in `StreamState::Link`
    /// hold an HTTP/2 session only. Or, in
    /// `set_default_answer_with` (`crates/proto/src/protocol/mux/answers.rs`), do not call
    /// `merge_connection_options_into_close`.
    #[test]
    fn a_soft_stop_ends_a_request_without_a_backend_at_the_deadline_of_its_client() {
        use crate::{SoftStopDrain, protocol::http::answers::HttpAnswers};

        const PAGE: &str = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\nbusy";

        let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let mut mux = memory_client(&pool, false, &memory_request(false, 1));
        assert_eq!(mux.context.streams[0].state, StreamState::Link, "premise");
        let page = std::collections::BTreeMap::from([("503".to_owned(), PAGE.to_owned())]);
        let page = HttpAnswers::new(&page).expect("the page must build");
        mux.context.streams[0].answers = Rc::new(RefCell::new(page));

        // `Mux::ready_inner` arms it for the first connection that it tries. The next
        // ones do not move it.
        let stop = clock::now();
        mux.frontend
            .set_timeout_duration(STAGED_FRONT_TIMEOUT, stop);
        for after in [0, 5, 60] {
            let exchange = mux.announce_last_exchange();
            assert_eq!(exchange, Http1Exchange::UnderWay);
            let grace = Some(Duration::from_secs(5));
            let now = stop + Duration::from_secs(after);
            let verdict = SoftStopDrain::for_http1(exchange, grace, stop, now, &mut None, || false);
            let is_kept = !verdict.closes() || !mux.shutting_down();
            assert!(is_kept, "{after} seconds: {verdict:?}");
        }
        let deadline = mux.frontend.poll_timeout();
        let deadline = deadline.expect("the client has a deadline");
        assert_eq!(
            deadline,
            stop + STAGED_FRONT_TIMEOUT,
            "the stop moves nothing"
        );

        clock.advance(deadline.duration_since(stop));
        mux.timeout(Token(0), &mut SessionMetrics::new(None));
        let sent = mux.frontend.socket_handler_mut().sent.clone();
        let sent = String::from_utf8(sent).expect("a page is text");
        assert!(sent.starts_with("HTTP/1.1 503 "), "{sent}");
        assert!(sent.contains("\r\nConnection: close\r\n"), "{sent}");
        assert!(sent.ends_with("\r\n\r\nbusy"), "{sent}");
        assert!(mux.shutting_down(), "nothing holds the worker any more");
    }

    /// The same for a session that writes the end of its response in the call that closes
    /// it, whether it lingers behind that response or not. It lingers when an event
    /// announced the next request, and read then no more than its buffer takes.
    ///
    /// TO SEE THIS RED: call `H1Shell::discard_unread_input` for an idle session alone,
    /// where `Mux::shutting_down_inner` answers `can_stop`: the bytes stay in both cases.
    #[test]
    fn a_soft_stop_reads_its_client_behind_the_response_it_ends() {
        let next = b"GET /next HTTP/1.1\r\nHost: example.com\r\n\r\n".repeat(1000);
        let unread = [false, true].map(|announced| {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _) = memory_exchange(&pool, false, false);
            memory_backend(&mut mux).socket_handler_mut().arrived =
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
            memory_pass(&mut mux, 10);
            assert!(!mux.shutting_down(), "premise: the client has no room");

            let client = mux.frontend.socket_handler_mut();
            client.room = usize::MAX;
            client.arrived = next.clone();
            let read = if announced {
                Ready::READABLE
            } else {
                Ready::EMPTY
            };
            mux.update_readiness(Token(0), read | Ready::WRITABLE);
            assert!(mux.shutting_down(), "nobody will serve another request");

            assert_eq!(mux.frontend.is_lingering(), announced, "premise");
            let client = mux.frontend.socket_handler_mut();
            assert!(client.sent.ends_with(b"\r\n\r\nok"), "premise");
            client.arrived.len()
        });
        assert_eq!(unread, [0, 0]);
    }

    /// The same over TLS, on real sockets. The bytes are dropped below TLS, where the
    /// kernel counts them, and the client has the response, the `close_notify` and the end
    /// of the stream, not a reset.
    ///
    /// TO SEE THIS RED: remove the call of `H1Shell::discard_unread_input` in
    /// `Mux::shutting_down`: the client reads `ConnectionReset`.
    #[test]
    fn a_soft_stop_resets_no_client_over_tls() {
        use std::io::{Read, Write};

        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut wire, mut client) = mux_over_tls(&pool, false);
        let Connection::H1(h1) = &mut mux.frontend else {
            unreachable!("the helper builds an H1 frontend")
        };
        h1.requests = 1;
        let (size, _) = mux.frontend.socket_handler_mut().socket_write(RESPONSE);
        assert_eq!(size, RESPONSE.len(), "premise: the response has left");

        client
            .writer()
            .write_all(b"GET /next HTTP/1.1\r\n")
            .expect("room for it");
        client.write_tls(&mut wire).expect("the client must send");
        test_support::wait_for_input(mux.frontend.socket());
        assert!(mux.shutting_down(), "an idle session closes at once");
        let proxy = Rc::new(RefCell::new(RemoveOnlyProxy));
        mux.close(proxy, &mut SessionMetrics::new(None));
        drop(mux);

        wire.set_nonblocking(false)
            .and_then(|()| wire.set_read_timeout(Some(Duration::from_secs(5))))
            .expect("the client waits for the end, and not for ever");
        let mut records = Vec::new();
        wire.read_to_end(&mut records)
            .expect("the client must read to the end, not a reset");
        let mut records = records.as_slice();
        while !records.is_empty() {
            client.read_tls(&mut records).expect("memory can be read");
            client.process_new_packets().expect("whole records");
        }
        let mut received = Vec::new();
        client
            .reader()
            .read_to_end(&mut received)
            .expect("the stream ends with a close_notify");
        assert_eq!(received, RESPONSE);
    }

    /// `request_timeout` of the frontends of the next three tests.
    const STAGED_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

    /// Make `mux` a frontend that has served a request, and waits
    /// [`STAGED_FRONT_TIMEOUT`] for the next one.
    fn mark_served_once(mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>) {
        let Connection::H1(h1) = &mut mux.frontend else {
            unreachable!("the helper builds an H1 frontend")
        };
        h1.requests = 1;
        h1.request_timeout = STAGED_REQUEST_TIMEOUT;
        h1.timeout_duration = STAGED_FRONT_TIMEOUT;
    }

    /// The head of the first request of a connection keeps the deadline that
    /// connection was built with. Each of its bytes used to move it, so a
    /// client sending one now and then kept its connection, its buffers and
    /// its slot under `max_connections` for as long as it liked.
    ///
    /// TO SEE THIS RED: make `ConnectionH1::awaits_head`
    /// (`crates/proto/src/protocol/mux/h1.rs`) answer false.
    #[test]
    fn the_bytes_of_a_first_request_head_do_not_move_its_deadline() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, mut client) = h1_mux_with_idle_stream(&pool, STAGED_REQUEST_TIMEOUT);
        let deadline = Instant::now() + Duration::from_secs(7);
        arm_frontend_at(&mut mux, Some(deadline));

        for piece in ["G", "ET / HTTP/1.1\r\n", "Host: example.com\r\n", "\r"] {
            deliver(&mut mux, Token(0), &mut client, piece.as_bytes());
            serve(&mut mux);

            assert_eq!(mux.context.streams[0].state, StreamState::Idle);
            assert_eq!(
                mux.frontend.poll_timeout(),
                Some(deadline),
                "{piece:?} moved the deadline of its head"
            );
        }
    }

    /// Between two requests a connection has `front_timeout`, which a read
    /// that brings nothing, such as that of half a TLS record, does not move.
    /// The first byte of the next request gives its head `request_timeout`,
    /// and the others move nothing.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_read`
    /// (`crates/proto/src/protocol/mux/h1.rs`), drop `size > 0` beside
    /// `between_requests`, or one of the two conditions of `between_requests`
    /// that read `front`.
    #[test]
    fn a_later_request_head_has_request_timeout_from_its_first_byte() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, mut client) = h1_mux_with_idle_stream(&pool, STAGED_FRONT_TIMEOUT);
        mark_served_once(&mut mux);
        let idle = Instant::now() + Duration::from_secs(45);
        arm_frontend_at(&mut mux, Some(idle));

        mux.update_readiness(Token(0), Ready::READABLE);
        serve(&mut mux);
        assert_eq!(
            mux.frontend.poll_timeout(),
            Some(idle),
            "a read without a byte moved the deadline of an idle connection"
        );

        deliver(&mut mux, Token(0), &mut client, b"G");
        let pass = serve(&mut mux);
        let deadline = mux
            .frontend
            .poll_timeout()
            .expect("the head must have a deadline");
        assert!(
            pass.contains(&(deadline - STAGED_REQUEST_TIMEOUT)),
            "the head must get `request_timeout` from its first byte"
        );

        for piece in ["E", "T / HTTP/1.1\r\n", "Host: example.com\r\n", "\r"] {
            deliver(&mut mux, Token(0), &mut client, piece.as_bytes());
            serve(&mut mux);

            assert_eq!(mux.context.streams[0].state, StreamState::Idle);
            assert_eq!(
                mux.frontend.poll_timeout(),
                Some(deadline),
                "{piece:?} moved the deadline of its head"
            );
        }
    }

    /// Once a response has left, its connection waits `front_timeout` for the
    /// next request, and `request_timeout` for the rest of one that started
    /// behind the request just answered. The bytes of the latter can still be
    /// in the buffer, and start nothing.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::poll_write_target`
    /// (`crates/proto/src/protocol/mux/h1.rs`), arm the timeout for an `Idle`
    /// stream too, or, in `ConnectionH1::handle_write`, change one of the
    /// conditions that lead to `ConnectionH1::arm_head_timeout`.
    #[test]
    fn a_response_that_ends_gives_the_next_request_its_deadline() {
        const ANSWERED: &[u8] = b"GET /first HTTP/1.1\r\nHost: example.com\r\n\r\n";

        for (behind, timeout) in [
            ("", STAGED_FRONT_TIMEOUT),
            ("G", STAGED_REQUEST_TIMEOUT),
            ("GET / HTTP/1.1\r\n", STAGED_REQUEST_TIMEOUT),
        ] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let soon = Instant::now() + Duration::from_secs(5);
            let (mut mux, backend_token, _client, mut backend) =
                mux_with_response_in_progress(&pool, false, soon, soon);
            mark_served_once(&mut mux);
            let stream = &mut mux.context.streams[0];
            stream.context.keep_alive_frontend = true;
            stream.front.parsing_phase = kawa::ParsingPhase::Terminated;
            let received = [ANSWERED, behind.as_bytes()].concat();
            let storage = &mut stream.front.storage;
            storage.space()[..received.len()].copy_from_slice(&received);
            storage.fill(received.len());
            storage.head = ANSWERED.len();

            deliver(
                &mut mux,
                backend_token,
                &mut backend,
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
            );
            let pass = serve(&mut mux);

            assert_eq!(
                mux.context.streams[0].state,
                StreamState::Idle,
                "premise: the response has left, and the connection is kept"
            );
            let deadline = mux
                .frontend
                .poll_timeout()
                .expect("the connection must have a deadline");
            assert!(
                pass.contains(&(deadline - timeout)),
                "with {behind:?} behind the request answered, the deadline must be {timeout:?} away"
            );
        }
    }

    /// The deadline of a silent stream covers the dials and the backend, and no
    /// setting, zero included, makes it shorter than `back_timeout`. A timer set
    /// to zero goes off at once, so it adds nothing.
    ///
    /// TO SEE THIS RED: in `default_idle_deadline`, drop the `min`, or one of the
    /// terms of the sum.
    #[test]
    fn the_default_idle_deadline_covers_the_dials_and_the_backend() {
        let seconds = |seconds: u32| Duration::from_secs(seconds.into());
        // `back_timeout`, `connect_timeout`, the attempts, `front_timeout`, and
        // the deadline in milliseconds.
        for (back, connect, attempts, front, deadline) in [
            (30, 3, 5, 60, 46_500),
            (30, 3, 1, 60, 34_100),
            (180, 3, 5, 60, 196_500),
            (30, 3, 255, 60, 91_000),
            (30, 3, 5, 10, 41_000),
            (5, 3, 5, 60, 21_500),
            (0, 3, 5, 60, 16_500),
            (30, 0, 5, 60, 31_500),
            (30, 3, 5, 0, 31_000),
            (0, 0, 1, 0, 1_000),
        ] {
            let given =
                default_idle_deadline(seconds(back), seconds(connect), attempts, seconds(front));
            let case = format!("{back}, {connect}, {attempts}, {front}");
            assert_eq!(given, Duration::from_millis(deadline), "{case}");
        }
        let longest = Duration::MAX;
        let given = default_idle_deadline(longest, longest, u32::MAX, longest);
        assert_eq!(given, longest, "it saturates");
    }

    /// `front_timeout` of the staged listener: shorter than its
    /// `back_timeout`, so a request whose backend is slow to answer meets the
    /// frontend timeout first.
    const STAGED_FRONT_TIMEOUT: Duration = Duration::from_secs(60);
    /// `back_timeout` of the staged listener. The per-stream idle timeout
    /// inherits it (`get_h2_stream_idle_timeout`), so the reaper at the top of
    /// the frontend-timeout branch leaves a stream idle for `front_timeout`
    /// alone.
    const STAGED_BACK_TIMEOUT: Duration = Duration::from_secs(120);

    /// One client HEADERS frame carrying a complete `GET path`
    /// (END_STREAM | END_HEADERS) on wire stream `stream_id`.
    fn h2_get_frame(
        encoder: &mut crate::protocol::mux::hpack::Encoder,
        stream_id: u32,
        path: &[u8],
    ) -> Vec<u8> {
        let block = encoder.encode([
            (&b":method"[..], &b"GET"[..]),
            (&b":scheme"[..], &b"https"[..]),
            (&b":authority"[..], &b"example.com"[..]),
            (&b":path"[..], path),
        ]);
        let mut frame = (block.len() as u32).to_be_bytes()[1..].to_vec();
        frame.push(1);
        frame.push(parser::FLAG_END_STREAM | parser::FLAG_END_HEADERS);
        frame.extend_from_slice(&stream_id.to_be_bytes());
        frame.extend_from_slice(&block);
        frame
    }

    /// An H2 frontend past its preface on a live loopback socket, with no
    /// stream yet, and the client end of that socket.
    fn h2_mux_past_preface(
        pool: &Rc<RefCell<Pool>>,
    ) -> (
        Mux<mio::net::TcpStream, test_support::TestListener>,
        std::net::TcpStream,
    ) {
        let (mut mux, front_peer) = h2_mux_to_greet(pool, 9);
        let Connection::H2(h2) = &mut mux.frontend else {
            unreachable!("the frontend speaks HTTP/2")
        };
        h2.core.state = H2State::Header;
        (mux, front_peer)
    }

    /// An H2 frontend on a live loopback socket whose client has sent nothing
    /// yet, not even its preface, and the client end of that socket. Its first
    /// read asks for `expected` octets.
    fn h2_mux_to_greet(
        pool: &Rc<RefCell<Pool>>,
        expected: usize,
    ) -> (
        Mux<mio::net::TcpStream, test_support::TestListener>,
        std::net::TcpStream,
    ) {
        let (socket, front_peer) = connected_socket();
        let h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Server,
            &mut PoolBufferSource::new(Rc::downgrade(pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            STAGED_BACK_TIMEOUT,
            None,
            STAGED_FRONT_TIMEOUT,
            Some((h2::H2StreamId::Zero, expected)),
            Ready::READABLE | Ready::WRITABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");
        let mux = Mux {
            configured_frontend_timeout: STAGED_FRONT_TIMEOUT,
            frontend_token: Token(0),
            frontend: Connection::H2(Box::new(h2)),
            router: Router::new(STAGED_BACK_TIMEOUT, Duration::from_secs(3)),
            context: test_context(pool),
            session_ulid: Ulid::generate(),
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(STAGED_FRONT_TIMEOUT)),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        };
        (mux, front_peer)
    }

    /// Have the client send `frames`, and read the frontend the way
    /// `Mux::ready_inner` does until `expected` streams wait in
    /// `pending_links`. Answers the slots, in arrival order, and empties the
    /// queue: the caller links them itself, in place of the routing pass.
    fn read_h2_requests<Front: transport::Transport>(
        mux: &mut Mux<Front, test_support::TestListener>,
        front_peer: &mut impl std::io::Write,
        frames: &[u8],
        expected: usize,
    ) -> Vec<GlobalStreamId> {
        front_peer
            .write_all(frames)
            .expect("the client must be able to send its requests");
        for _ in 0..2000 {
            if mux.context.pending_links.len() >= expected {
                break;
            }
            mux.context.now = Instant::now();
            mux.frontend.readiness_mut().event.insert(Ready::READABLE);
            let result = mux
                .frontend
                .readable(&mut mux.context, EndpointClient(&mut mux.router));
            assert!(
                matches!(result, MuxResult::Continue),
                "premise: reading a request keeps the session, got {result:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let slots: Vec<GlobalStreamId> = mux.context.pending_links.drain(..).collect();
        assert_eq!(
            slots.len(),
            expected,
            "premise: every request sent was read and waits for a backend"
        );
        for &slot in &slots {
            assert_eq!(
                mux.context.streams[slot].state,
                StreamState::Link,
                "premise: a request read whole waits in Link"
            );
        }
        slots
    }

    /// Link `slot` to a new connected H1 backend under `token`, through
    /// `Connection::start_stream` and `Context::link_stream` as
    /// `Mux::attach_dialed` does, and answer the backend server's end of the
    /// socket. The backend's WRITABLE event is raised, as the kernel raises it
    /// for an established dial, so the next `Mux::ready` pass writes the
    /// request.
    fn link_to_new_h1_backend(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        slot: GlobalStreamId,
        token: Token,
    ) -> std::net::TcpStream {
        let (mut connection, back_peer) = test_backend_connection(mux, STAGED_BACK_TIMEOUT);
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        mark_connected(h1);
        assert!(
            connection.start_stream(slot, &mut mux.context),
            "premise: a fresh H1 backend takes the stream"
        );
        attach_backend(mux, slot, token, connection);
        back_peer
    }

    /// Give `connection`, which took the stream of `slot`, its place in the session.
    fn attach_backend<Front: transport::Transport, Back: transport::Transport>(
        mux: &mut super::Mux<Front, test_support::TestListener, Back>,
        slot: GlobalStreamId,
        token: Token,
        mut connection: Connection<Back>,
    ) {
        mux.context.link_stream(slot, token);
        // The two gauges `Mux::attach_dialed` pairs with the closes below.
        gauge_add!(names::backend::CONNECTIONS, 1);
        gauge_add!(names::backend::POOL_SIZE, 1);
        connection.readiness_mut().event.insert(Ready::WRITABLE);
        mux.router.backends.insert(token, connection);
    }

    /// Link `slot` to a new connected H2 backend under `token`, past its
    /// preface, through `Connection::start_stream` and
    /// `Context::link_stream`, and answer the backend server's end of the
    /// socket. The stream takes wire id 1 on the backend connection.
    fn link_to_new_h2_backend(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        pool: &Rc<RefCell<Pool>>,
        slot: GlobalStreamId,
        token: Token,
    ) -> std::net::TcpStream {
        let (backend_socket, back_peer) = connected_socket();
        let backend_address = "127.0.0.1:2".parse().expect("backend address must parse");
        let socket = SessionTcpStream::new(backend_socket, mux.session_ulid, Some(backend_address));
        let mut connection = connected_h2_backend(mux, pool, backend_address, socket);
        assert!(
            connection.start_stream(slot, &mut mux.context),
            "premise: a fresh H2 backend takes the stream"
        );
        attach_backend(mux, slot, token, connection);
        back_peer
    }

    /// A connection to an H2 backend, past its preface.
    fn connected_h2_backend<Front: transport::Transport, Back: transport::Transport>(
        mux: &mut super::Mux<Front, test_support::TestListener, Back>,
        pool: &Rc<RefCell<Pool>>,
        backend_address: SocketAddr,
        socket: Back,
    ) -> Connection<Back> {
        let backend = Rc::new(RefCell::new(Backend::new(
            "test-backend",
            backend_address,
            None,
            None,
            None,
        )));
        let backend = mux.backend_registry.id_for(&backend);
        let mut h2 = h2::H2Shell::new(
            Ulid::generate(),
            socket,
            Position::Client("test-cluster".into(), backend, BackendStatus::Connected),
            &mut PoolBufferSource::new(Rc::downgrade(pool)),
            H2FloodConfig::default(),
            H2ConnectionConfig::default(),
            STAGED_BACK_TIMEOUT,
            None,
            STAGED_BACK_TIMEOUT,
            Some((h2::H2StreamId::Zero, 9)),
            Ready::READABLE | Ready::WRITABLE | Ready::HUP | Ready::ERROR,
            Instant::now(),
        )
        .expect("a pool with free buffers must yield an H2 connection");
        h2.core.state = H2State::Header;
        Connection::H2(Box::new(h2))
    }

    /// The H1 backend connections of `mux` that still name a stream slot.
    fn h1_backends_naming_a_slot(
        mux: &Mux<mio::net::TcpStream, test_support::TestListener>,
    ) -> Vec<(Token, GlobalStreamId)> {
        mux.router
            .backends
            .iter()
            .filter_map(|(token, backend)| match backend {
                Connection::H1(h1) => h1.stream.map(|gid| (*token, gid)),
                Connection::H2(_) => None,
            })
            .collect()
    }

    /// One `Mux::ready` pass that neither dials nor routes.
    fn ready_pass(mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>) {
        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        let result = mux.ready(session, proxy, &mut metrics);
        assert!(
            matches!(result, SessionResult::Continue),
            "premise: the pass keeps the session, got {result:?}"
        );
    }

    /// Read from `peer` without blocking, appending to `received`.
    fn drain_into(peer: &mut std::net::TcpStream, received: &mut Vec<u8>) {
        use std::io::Read;

        let mut buf = [0u8; 4096];
        loop {
            match peer.read(&mut buf) {
                Ok(0) => break,
                Ok(size) => received.extend_from_slice(&buf[..size]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("reading the peer failed: {e}"),
            }
        }
    }

    /// Run `Mux::ready` passes, with every event on the frontend, until `peer`, the
    /// client or a backend server, has read what `done` waits for, or for a second.
    /// Answers what it read.
    fn serve_until(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        peer: &mut std::net::TcpStream,
        done: impl Fn(&[u8]) -> bool,
    ) -> Vec<u8> {
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !done(&received) && Instant::now() < deadline {
            let readiness = mux.frontend.readiness_mut();
            readiness.event.insert(Ready::READABLE | Ready::WRITABLE);
            ready_pass(mux);
            std::thread::sleep(Duration::from_millis(1));
            drain_into(peer, &mut received);
        }
        received
    }

    /// Run `Mux::ready` passes until the backend server behind `back_peer`
    /// has read a request head naming `path`.
    fn backend_reads_request(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        back_peer: &mut std::net::TcpStream,
        path: &str,
    ) {
        let mut received = Vec::new();
        for _ in 0..2000 {
            ready_pass(mux);
            drain_into(back_peer, &mut received);
            if received.ends_with(b"\r\n\r\n") {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let head = String::from_utf8_lossy(&received);
        assert!(
            head.starts_with(&format!("GET {path} HTTP/1.1\r\n")) && head.ends_with("\r\n\r\n"),
            "premise: the backend received the request for {path}, got {head:?}"
        );
    }

    /// The H2 frames in `wire`, as `(type, flags, stream id, payload)`.
    /// Stops at the first incomplete frame.
    fn h2_frames(wire: &[u8]) -> Vec<(u8, u8, u32, &[u8])> {
        let mut frames = Vec::new();
        let mut rest = wire;
        while rest.len() >= 9 {
            let len = u32::from_be_bytes([0, rest[0], rest[1], rest[2]]) as usize;
            if rest.len() < 9 + len {
                break;
            }
            let stream_id = u32::from_be_bytes([rest[5], rest[6], rest[7], rest[8]]) & 0x7fff_ffff;
            frames.push((rest[3], rest[4], stream_id, &rest[9..9 + len]));
            rest = &rest[9 + len..];
        }
        frames
    }

    /// Whether `wire` holds a frame that ends wire stream `stream_id`.
    fn h2_stream_ended(wire: &[u8], stream_id: u32) -> bool {
        h2_frames(wire).iter().any(|&(kind, flags, id, _)| {
            id == stream_id && (kind == 3 || (kind <= 1 && flags & parser::FLAG_END_STREAM != 0))
        })
    }

    /// The DATA payload `wire` carries on wire stream `stream_id`.
    fn h2_stream_data(wire: &[u8], stream_id: u32) -> Vec<u8> {
        h2_frames(wire)
            .iter()
            .filter(|&&(kind, _, id, _)| kind == 0 && id == stream_id)
            .flat_map(|&(_, _, _, payload)| payload.iter().copied())
            .collect()
    }

    /// Stage the timeline of a listener whose `back_timeout` is longer than
    /// its `front_timeout`, 61 s after the requests were read: the frontend
    /// deadline has just passed, each stream has been idle for 61 s of a
    /// 120 s idle timeout, and each backend, written to 61 s ago, has 59 s
    /// left. Then fire the frontend timeout and let the session answer.
    ///
    /// Answers what the client received.
    fn fire_frontend_timeout_before_the_backends(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        front_peer: &mut std::net::TcpStream,
        wire_ids: &[u32],
    ) -> Vec<u8> {
        let elapsed = STAGED_FRONT_TIMEOUT + Duration::from_secs(1);
        let now = Instant::now();
        {
            let Connection::H2(h2) = &mut mux.frontend else {
                unreachable!("the fixture builds an H2 frontend")
            };
            for &wire_id in wire_ids {
                assert!(
                    h2.core.__test_set_stream_activity(wire_id, now - elapsed),
                    "premise: wire stream {wire_id} is open"
                );
            }
            h2.core.timeout_deadline = Some(now - Duration::from_secs(1));
        }
        for backend in mux.router.backends.values_mut() {
            let deadline = Some(now + STAGED_BACK_TIMEOUT - elapsed);
            match backend {
                Connection::H1(h1) => h1.timeout_deadline = deadline,
                Connection::H2(h2) => h2.core.timeout_deadline = deadline,
            }
        }
        mux.reschedule();

        let mut metrics = SessionMetrics::new(None);
        let result = mux.timeout(Token(0), &mut metrics);
        assert_eq!(
            result,
            StateResult::Continue,
            "premise: an H2 session survives the timeout that answers its streams"
        );
        let mut received = Vec::new();
        for _ in 0..2000 {
            drain_into(front_peer, &mut received);
            if wire_ids.iter().all(|&id| h2_stream_ended(&received, id)) {
                break;
            }
            ready_pass(mux);
            std::thread::sleep(Duration::from_millis(1));
        }
        for &wire_id in wire_ids {
            assert!(
                h2_stream_ended(&received, wire_id),
                "premise: the client was answered on wire stream {wire_id}"
            );
        }
        received
    }

    /// A frontend timeout that answers a request still waiting on its backend
    /// (504, `client_timeout_during_response`) ends that request on the
    /// backend too: the H1 connection that carried it holds no stream and
    /// leaves the session, as it does when the BACKEND timeout answers.
    ///
    /// Left attached, the connection kept the slot's index after the slot was
    /// recycled, and whatever it read or however it closed later landed on the
    /// request that reused the slot.
    ///
    /// TO SEE THIS RED: in the `StreamState::Linked` arm of the
    /// frontend-timeout branch of `Mux::timeout_inner`, drop the
    /// `end_stream` call that precedes `set_default_answer`.
    #[test]
    fn a_frontend_timeout_answering_504_detaches_the_backend_it_was_waiting_on() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/slow");
        let slots = read_h2_requests(&mut mux, &mut front_peer, &request, 1);
        let slot = slots[0];
        let mut back_peer = link_to_new_h1_backend(&mut mux, slot, Token(1));
        backend_reads_request(&mut mux, &mut back_peer, "/slow");
        assert!(
            !mux.context.streams[slot].back.consumed,
            "premise: the backend has not answered"
        );

        fire_frontend_timeout_before_the_backends(&mut mux, &mut front_peer, &[1]);

        assert_eq!(
            mux.context.streams[slot].context.access_log_message,
            Some("client_timeout_during_response"),
            "premise: the frontend timeout answered the stream"
        );
        assert_eq!(mux.context.streams[slot].context.status, Some(504));
        assert_eq!(
            mux.context.streams[slot].state,
            StreamState::Recycle,
            "premise: the answered stream released its slot"
        );
        let stale = h1_backends_naming_a_slot(&mux);
        assert!(
            stale.is_empty(),
            "a backend connection still names a slot whose request was answered: {stale:?}"
        );
        ready_pass(&mut mux);
        assert!(
            mux.router.backends.is_empty(),
            "the backend that never answered is closed, not kept attached"
        );
    }

    /// The other arm of the frontend timeout that ends a linked stream: a
    /// response in progress whose bytes wait for the client is cut
    /// (`forcefully_terminate_answer`), and the backend still sending it is
    /// detached the same way.
    ///
    /// TO SEE THIS RED: in the "partial response in progress" arm of the
    /// frontend-timeout branch of `Mux::timeout_inner`, drop the
    /// `end_stream` call that precedes `forcefully_terminate_answer`.
    #[test]
    fn a_frontend_timeout_cutting_a_response_detaches_the_backend_still_sending_it() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/download");
        let slots = read_h2_requests(&mut mux, &mut front_peer, &request, 1);
        let slot = slots[0];
        let mut back_peer = link_to_new_h1_backend(&mut mux, slot, Token(1));
        backend_reads_request(&mut mux, &mut back_peer, "/download");
        // A response that started, with bytes the client has not taken.
        mux.context.streams[slot].back.consumed = true;
        mux.context.streams[slot]
            .back
            .out
            .push_back(kawa::OutBlock::Store(kawa::Store::Static(b"pending")));

        fire_frontend_timeout_before_the_backends(&mut mux, &mut front_peer, &[1]);

        assert_eq!(
            mux.context.streams[slot].context.access_log_message,
            Some("client_timeout_during_response"),
            "premise: the frontend timeout cut the stream"
        );
        assert!(
            mux.context.streams[slot].back.is_error(),
            "premise: this is the arm that cuts a response, not the one that answers 504"
        );
        let stale = h1_backends_naming_a_slot(&mux);
        assert!(
            stale.is_empty(),
            "a backend connection still names a slot whose response was cut: {stale:?}"
        );
        ready_pass(&mut mux);
        assert!(
            mux.router.backends.is_empty(),
            "the backend whose response was cut is closed, not kept attached"
        );
    }

    /// The H2 half of `the_access_log_names_the_timer_that_ended_an_h1_request`:
    /// the backend's timer answers one stream 504 and resets another whose
    /// response had started, and both lines name it.
    ///
    /// TO SEE THIS RED: as there. The two lines read `H2::Complete`.
    #[test]
    fn the_access_log_names_the_timer_that_ended_an_h2_request() {
        for (started, expected) in [
            (false, " 504 | backend_timeout"),
            (true, " - | backend_response_timeout"),
        ] {
            let output = crate::capture_test_logs(move || {
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
                let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
                let mut encoder = crate::protocol::mux::hpack::Encoder::new();
                let request = h2_get_frame(&mut encoder, 1, b"/slow");
                let slot = read_h2_requests(&mut mux, &mut front_peer, &request, 1)[0];
                let mut back_peer = link_to_new_h1_backend(&mut mux, slot, Token(1));
                backend_reads_request(&mut mux, &mut back_peer, "/slow");
                mux.context.streams[slot].back.consumed = started;
                let Some(Connection::H1(h1)) = mux.router.backends.get_mut(&Token(1)) else {
                    unreachable!("the backend just linked is an H1 one")
                };
                h1.timeout_deadline = Some(Instant::now() - Duration::from_secs(1));
                mux.reschedule();

                let _ = mux.timeout(Token(1), &mut SessionMetrics::new(None));
                let mut received = Vec::new();
                for _ in 0..2000 {
                    drain_into(&mut front_peer, &mut received);
                    if h2_stream_ended(&received, 1) {
                        break;
                    }
                    ready_pass(&mut mux);
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(
                    h2_stream_ended(&received, 1),
                    "premise: the client is told that its request ended"
                );
            });
            assert!(output.contains(expected), "{expected}: {output}");
            assert!(!output.contains("H2::Complete"), "{output}");
        }
    }

    /// The response a backend sends after the frontend timeout answered its
    /// request never reaches the request that reused the slot: the client
    /// reads, on the new stream, the answer of the backend the new request
    /// went to, and nothing else.
    ///
    /// TO SEE THIS RED: in the `StreamState::Linked` arm of the
    /// frontend-timeout branch of `Mux::timeout_inner`, drop the
    /// `end_stream` call that precedes `set_default_answer`. The client then
    /// reads `stale!`, the first request's late answer, on wire stream 3.
    #[test]
    fn a_late_backend_answer_never_reaches_the_request_that_reused_the_slot() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/slow");
        let slots = read_h2_requests(&mut mux, &mut front_peer, &request, 1);
        let slot = slots[0];
        let mut slow_peer = link_to_new_h1_backend(&mut mux, slot, Token(1));
        backend_reads_request(&mut mux, &mut slow_peer, "/slow");
        fire_frontend_timeout_before_the_backends(&mut mux, &mut front_peer, &[1]);
        assert_eq!(
            mux.context.streams[slot].state,
            StreamState::Recycle,
            "premise: the answered stream released its slot"
        );

        // The client's next request, on the same connection.
        let request = h2_get_frame(&mut encoder, 3, b"/fresh");
        let slots = read_h2_requests(&mut mux, &mut front_peer, &request, 1);
        assert_eq!(slots, [slot], "premise: the new request reuses the slot");
        let mut fresh_peer = link_to_new_h1_backend(&mut mux, slot, Token(2));
        backend_reads_request(&mut mux, &mut fresh_peer, "/fresh");

        // The first backend answers at last, 59 s before its own timeout.
        // A write to a connection the fix already closed may fail: that is
        // the backend server learning its answer is no longer wanted.
        let _ = slow_peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nstale!");
        let mut received = Vec::new();
        for _ in 0..2000 {
            let Some(backend) = mux.router.backends.get_mut(&Token(1)) else {
                break;
            };
            backend.readiness_mut().event.insert(Ready::READABLE);
            ready_pass(&mut mux);
            drain_into(&mut front_peer, &mut received);
            if h2_frames(&received).iter().any(|&(_, _, id, _)| id == 3) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            String::from_utf8_lossy(&h2_stream_data(&received, 3)),
            "",
            "the client read another request's answer on its new stream"
        );
        assert!(
            mux.context.streams[slot].back.storage.is_empty()
                && mux.context.streams[slot].back.blocks.is_empty(),
            "the new request's response buffer holds nothing before its backend answers"
        );

        // Pair: the new request is still served, by its own backend.
        fresh_peer
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nfresh!")
            .expect("the new request's backend answers");
        for _ in 0..2000 {
            if let Some(backend) = mux.router.backends.get_mut(&Token(2)) {
                backend.readiness_mut().event.insert(Ready::READABLE);
            }
            ready_pass(&mut mux);
            drain_into(&mut front_peer, &mut received);
            if h2_stream_ended(&received, 3) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            String::from_utf8_lossy(&h2_stream_data(&received, 3)),
            "fresh!",
            "the client reads its new request's own answer"
        );
    }

    /// The H2-backend twin of
    /// `a_late_backend_answer_never_reaches_the_request_that_reused_the_slot`:
    /// an H2 backend connection outlives the request, so what the frontend
    /// timeout must drop is its wire mapping. The backend's late HEADERS and
    /// DATA on that wire stream never reach the request that reused the
    /// slot.
    ///
    /// TO SEE THIS RED: in the `StreamState::Linked` arm of the
    /// frontend-timeout branch of `Mux::timeout_inner`, drop the
    /// `end_stream` call that precedes `set_default_answer`. The client then
    /// reads `stale!` on wire stream 3.
    #[test]
    fn a_late_h2_backend_answer_never_reaches_the_request_that_reused_the_slot() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/slow");
        let slots = read_h2_requests(&mut mux, &mut front_peer, &request, 1);
        let slot = slots[0];
        let mut slow_peer = link_to_new_h2_backend(&mut mux, &pool, slot, Token(1));
        let mut sent = Vec::new();
        for _ in 0..2000 {
            ready_pass(&mut mux);
            drain_into(&mut slow_peer, &mut sent);
            if h2_frames(&sent)
                .iter()
                .any(|&(kind, _, id, _)| kind == 1 && id == 1)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            h2_frames(&sent)
                .iter()
                .any(|&(kind, _, id, _)| kind == 1 && id == 1),
            "premise: the H2 backend received the request on its wire stream 1"
        );
        fire_frontend_timeout_before_the_backends(&mut mux, &mut front_peer, &[1]);
        assert_eq!(
            mux.context.streams[slot].state,
            StreamState::Recycle,
            "premise: the answered stream released its slot"
        );

        // The client's next request, on the same connection.
        let request = h2_get_frame(&mut encoder, 3, b"/fresh");
        let slots = read_h2_requests(&mut mux, &mut front_peer, &request, 1);
        assert_eq!(slots, [slot], "premise: the new request reuses the slot");
        let mut fresh_peer = link_to_new_h1_backend(&mut mux, slot, Token(2));
        backend_reads_request(&mut mux, &mut fresh_peer, "/fresh");

        // The H2 backend answers its wire stream 1 at last: HEADERS with
        // `:status 200` (HPACK static index 8), then DATA with END_STREAM.
        let mut late = vec![0, 0, 1, 1, parser::FLAG_END_HEADERS, 0, 0, 0, 1, 0x88];
        late.extend_from_slice(&[0, 0, 6, 0, parser::FLAG_END_STREAM, 0, 0, 0, 1]);
        late.extend_from_slice(b"stale!");
        slow_peer
            .write_all(&late)
            .expect("the H2 backend connection outlives the request");
        let mut received = Vec::new();
        for _ in 0..200 {
            if let Some(backend) = mux.router.backends.get_mut(&Token(1)) {
                backend.readiness_mut().event.insert(Ready::READABLE);
            }
            ready_pass(&mut mux);
            drain_into(&mut front_peer, &mut received);
            if h2_stream_ended(&received, 3) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            String::from_utf8_lossy(&h2_stream_data(&received, 3)),
            "",
            "the client read another request's answer on its new stream"
        );

        // Pair: the new request is still served, by its own backend.
        fresh_peer
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nfresh!")
            .expect("the new request's backend answers");
        for _ in 0..2000 {
            if let Some(backend) = mux.router.backends.get_mut(&Token(2)) {
                backend.readiness_mut().event.insert(Ready::READABLE);
            }
            ready_pass(&mut mux);
            drain_into(&mut front_peer, &mut received);
            if h2_stream_ended(&received, 3) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            String::from_utf8_lossy(&h2_stream_data(&received, 3)),
            "fresh!",
            "the client reads its new request's own answer"
        );
    }

    /// A backend that leaves names the last stream that it looked at (RFC 9113
    /// §6.8). A request behind it that was sent already cannot be sent again,
    /// and its client is told so: RST_STREAM(REFUSED_STREAM) over HTTP/2, which
    /// lets the client try again (§8.7), or a 503 over HTTP/1.1.
    ///
    /// Sōzu used to close the connection of the HTTP/1.1 client without a word.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::handle_goaway_frame`
    /// (`crates/proto/src/protocol/mux/h2.rs`), let `forcefully_terminate_answer`
    /// end each request that was sent, whatever its client speaks. The HTTP/1.1
    /// client reads nothing.
    #[test]
    fn a_sent_request_that_a_goaway_refuses_is_refused_to_its_client() {
        const BACKEND: Token = Token(1);

        for http2 in [true, false] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
            let (mut mux, mut client) = match http2 {
                true => h2_mux_past_preface(&pool),
                false => h1_mux_with_idle_stream(&pool, Duration::from_secs(60)),
            };
            let request = match &mut mux.frontend {
                Connection::H1(h1) => {
                    h1.stream = Some(0);
                    b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n".to_vec()
                }
                Connection::H2(_) => {
                    h2_get_frame(&mut crate::protocol::mux::hpack::Encoder::new(), 1, b"/")
                }
            };
            let slots = read_h2_requests(&mut mux, &mut client, &request, 1);
            let mut back_peer = link_to_new_h2_backend(&mut mux, &pool, slots[0], BACKEND);
            mux.update_readiness(Token(0), Ready::WRITABLE);
            serve(&mut mux);
            assert!(
                mux.context.streams[slots[0]].front.consumed,
                "premise: the request was sent"
            );

            // GOAWAY(NO_ERROR), whose last stream is 0.
            let mut goaway = vec![0, 0, 8, 7];
            goaway.resize(17, 0);
            deliver(&mut mux, BACKEND, &mut back_peer, &goaway);
            let (result, _) = counted_ready_pass(&mut mux);
            let mut received = Vec::new();
            drain_into(&mut client, &mut received);
            if http2 {
                let refused = H2Error::RefusedStream as u32;
                assert_eq!(h2_reset_codes(&received, 1), [refused], "{received:?}");
                assert_eq!(result, SessionResult::Continue, "nothing else ends");
            } else {
                let received = String::from_utf8_lossy(&received);
                assert!(received.starts_with("HTTP/1.1 503 "), "{received:?}");
            }
        }
    }

    /// A backend whose request the frontend timeout answered must not outlive
    /// the slot it was linked to. Three requests time out together, and the
    /// session drops the slots it has no more use for:
    /// `Context::release_idle_slots` when that pass ends, for the slots no
    /// connection names any more, and `Context::shrink_trailing_recycle` when
    /// the next request reuses the first slot, whoever still names the
    /// others. A backend still naming a dropped slot then indexes past the
    /// end of `Context::streams` on its next read, which panics the worker.
    ///
    /// TO SEE THIS RED: in the `StreamState::Linked` arm of the
    /// frontend-timeout branch of `Mux::timeout_inner`, drop the
    /// `end_stream` call that precedes `set_default_answer`. The pass that
    /// reads the late answer panics, "index out of bounds: the len is 1 but
    /// the index is 2".
    #[test]
    fn a_late_backend_answer_never_indexes_a_slot_the_session_dropped() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut requests = Vec::new();
        for (wire_id, path) in [(1, &b"/a"[..]), (3, &b"/b"[..]), (5, &b"/c"[..])] {
            requests.extend(h2_get_frame(&mut encoder, wire_id, path));
        }
        let slots = read_h2_requests(&mut mux, &mut front_peer, &requests, 3);
        assert_eq!(slots, [0, 1, 2], "premise: three requests, three slots");
        let mut back_peers = Vec::new();
        for (index, path) in ["/a", "/b", "/c"].into_iter().enumerate() {
            let mut back_peer = link_to_new_h1_backend(&mut mux, slots[index], Token(index + 1));
            backend_reads_request(&mut mux, &mut back_peer, path);
            back_peers.push(back_peer);
        }
        fire_frontend_timeout_before_the_backends(&mut mux, &mut front_peer, &[1, 3, 5]);
        assert!(
            mux.context
                .streams
                .iter()
                .all(|stream| stream.state == StreamState::Recycle),
            "premise: the three answered streams released their slots"
        );

        let request = h2_get_frame(&mut encoder, 7, b"/fresh");
        let slots = read_h2_requests(&mut mux, &mut front_peer, &request, 1);
        assert_eq!(slots, [0], "premise: the new request reuses the first slot");
        assert!(
            mux.context.streams.len() < 3,
            "premise: the slot of the third request was dropped"
        );
        let mut fresh_peer = link_to_new_h1_backend(&mut mux, 0, Token(4));
        backend_reads_request(&mut mux, &mut fresh_peer, "/fresh");

        // The backend of the third request answers at last.
        let _ = back_peers[2].write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nstale!");
        for _ in 0..50 {
            let Some(backend) = mux.router.backends.get_mut(&Token(3)) else {
                break;
            };
            backend.readiness_mut().event.insert(Ready::READABLE);
            ready_pass(&mut mux);
            std::thread::sleep(Duration::from_millis(1));
        }
        for token in [Token(1), Token(2), Token(3)] {
            assert!(
                !mux.router.backends.contains_key(&token),
                "backend {token:?}, whose request was answered, is still attached"
            );
        }
        assert_eq!(
            mux.context.streams[0].state,
            StreamState::Linked(Token(4)),
            "the new request is still linked to its own backend"
        );
    }

    /// One client RST_STREAM(CANCEL) frame on wire stream `stream_id`.
    fn h2_cancel_frame(stream_id: u32) -> Vec<u8> {
        let mut frame = vec![0, 0, 4, 3, 0];
        frame.extend_from_slice(&stream_id.to_be_bytes());
        frame.extend_from_slice(&8u32.to_be_bytes());
        frame
    }

    /// Open `count` requests on the wire streams `1, 3, ..` of a frontend
    /// past its preface, and answer the wire ids. The slots `0..count` then
    /// wait in `Link`, two pool buffers each.
    fn open_h2_requests(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        front_peer: &mut std::net::TcpStream,
        encoder: &mut crate::protocol::mux::hpack::Encoder,
        count: u32,
    ) -> Vec<u32> {
        let wire_ids: Vec<u32> = (0..count).map(|index| 2 * index + 1).collect();
        let mut requests = Vec::new();
        for &wire_id in &wire_ids {
            requests.extend(h2_get_frame(encoder, wire_id, b"/held"));
        }
        let slots = read_h2_requests(mux, front_peer, &requests, wire_ids.len());
        assert_eq!(
            slots,
            (0..wire_ids.len()).collect::<Vec<_>>(),
            "premise: one slot per request, in arrival order"
        );
        wire_ids
    }

    /// Have the client cancel `wire_ids`, and run `Mux::ready` passes until
    /// `open` streams are left.
    fn client_cancels(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        front_peer: &mut std::net::TcpStream,
        wire_ids: &[u32],
        open: usize,
    ) {
        use std::io::Write;

        let frames: Vec<u8> = wire_ids
            .iter()
            .flat_map(|&wire_id| h2_cancel_frame(wire_id))
            .collect();
        front_peer
            .write_all(&frames)
            .expect("the client must be able to cancel its streams");
        for _ in 0..2000 {
            if mux.context.active_len() == open {
                break;
            }
            mux.frontend.readiness_mut().event.insert(Ready::READABLE);
            ready_pass(mux);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            mux.context.active_len(),
            open,
            "premise: every cancelled stream released its slot"
        );
    }

    /// A client that cancels the streams it opened gets nothing more from
    /// them, and the session must hold nothing more for them either: the
    /// slots beyond the ones a next request reuses go, and their buffers
    /// return to the pool, when the pass that read the resets ends.
    ///
    /// They used to stay until the connection opened another stream or
    /// closed. Five connections that had each opened a hundred streams and
    /// reset them held the whole default pool with no stream open, and the
    /// worker, out of buffers, accepted no client for as long as they stayed
    /// connected.
    ///
    /// TO SEE THIS RED: in `Mux::ready`, drop the `Mux::release_idle_slots`
    /// call. The session keeps its eight slots and their sixteen buffers.
    #[test]
    fn a_session_hands_back_the_slots_of_the_streams_its_client_cancelled() {
        const REQUESTS: u32 = 8;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let kept = mux.context.h2_stream_shrink_ratio;
        assert!(
            kept >= 2 && kept < REQUESTS as usize,
            "premise: the session keeps fewer slots than the requests it is sent, got {kept}"
        );
        let connection_buffers = pool.borrow().inner.used();
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let wire_ids = open_h2_requests(&mut mux, &mut front_peer, &mut encoder, REQUESTS);
        assert_eq!(
            pool.borrow().inner.used(),
            connection_buffers + 2 * REQUESTS as usize,
            "premise: every open stream holds two pool buffers"
        );

        client_cancels(&mut mux, &mut front_peer, &wire_ids, 0);

        assert_eq!(
            mux.context.streams.len(),
            kept,
            "with no stream open, the session keeps the slots its next requests reuse and no other"
        );
        assert_eq!(
            pool.borrow().inner.used(),
            connection_buffers + 2 * kept,
            "the buffers of the slots the session dropped are back in the pool"
        );
        // Pair: the connection still serves, out of a slot it kept.
        let next = h2_get_frame(&mut encoder, 2 * REQUESTS + 1, b"/next");
        let slots = read_h2_requests(&mut mux, &mut front_peer, &next, 1);
        assert_eq!(slots, [0], "the next request reuses the first slot");
        assert_eq!(
            mux.context.streams.len(),
            kept,
            "reusing a slot it kept, the session builds none"
        );
    }

    /// The other side of
    /// `a_session_hands_back_the_slots_of_the_streams_its_client_cancelled`:
    /// what the release must leave alone. A `GlobalStreamId` is an index into
    /// `Context::streams`, so only the recycled slots above the last open
    /// stream go: that stream keeps its index, and the recycled slots below
    /// it stay, whatever the session would otherwise keep. Once that stream
    /// ends too, the session shrinks to what its one open stream justifies.
    ///
    /// TO SEE THIS RED: in `Context::release_idle_slots`, pop while
    /// `self.streams.len() > keep` whatever the state of the last slot. The
    /// first pass drops the open stream in the sixth slot, and the
    /// `debug_assert_eq!` on `active_len` fires.
    #[test]
    fn releasing_idle_slots_never_moves_or_drops_an_open_stream() {
        const REQUESTS: u32 = 8;
        /// The slot of the open stream the recycled run stops at.
        const HIGHEST_OPEN: usize = 5;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let ratio = mux.context.h2_stream_shrink_ratio;
        assert!(
            2 * ratio <= HIGHEST_OPEN,
            "premise: two open streams justify fewer slots than the highest one needs, got {ratio}"
        );
        let connection_buffers = pool.borrow().inner.used();
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let wire_ids = open_h2_requests(&mut mux, &mut front_peer, &mut encoder, REQUESTS);

        // Every stream is cancelled but the first and the sixth.
        let cancelled: Vec<u32> = wire_ids
            .iter()
            .enumerate()
            .filter(|(slot, _)| ![0, HIGHEST_OPEN].contains(slot))
            .map(|(_, &wire_id)| wire_id)
            .collect();
        client_cancels(&mut mux, &mut front_peer, &cancelled, 2);
        assert_eq!(
            mux.context.streams.len(),
            HIGHEST_OPEN + 1,
            "the slots above the last open stream go, and no slot below it"
        );
        for open in [0, HIGHEST_OPEN] {
            assert_eq!(
                mux.context.streams[open].state,
                StreamState::Link,
                "the open stream in slot {open} was left alone"
            );
        }
        assert_eq!(
            pool.borrow().inner.used(),
            connection_buffers + 2 * (HIGHEST_OPEN + 1),
            "a slot that stays keeps its buffers"
        );

        // The sixth stream goes: the recycled run now reaches the first.
        client_cancels(&mut mux, &mut front_peer, &[wire_ids[HIGHEST_OPEN]], 1);
        assert_eq!(
            mux.context.streams.len(),
            ratio,
            "one open stream justifies `h2_stream_shrink_ratio` slots"
        );
        assert_eq!(
            mux.context.streams[0].state,
            StreamState::Link,
            "the first stream is still open, in the slot it always had"
        );
        assert_eq!(
            pool.borrow().inner.used(),
            connection_buffers + 2 * ratio,
            "the buffers of the dropped slots are back in the pool"
        );
    }

    /// A slot a connection still names is never released, recycled or not.
    /// An H2 frontend that lingers after a GOAWAY carrying an error code
    /// recycles its open streams and leaves their wire ids in its stream
    /// table until it closes
    /// (`Mux::release_streams_and_backends_for_error_linger`), and the
    /// lingering passes go on reading what the client sends. A slot dropped
    /// under such an entry leaves an index past the end of
    /// `Context::streams` for the next walk of the table.
    ///
    /// TO SEE THIS RED: in `Mux::release_idle_slots`, pass `0` to
    /// `Context::release_idle_slots` in place of the slots the connections
    /// name. The pass that starts the linger drops the last two slots, and
    /// the `debug_assert!` that follows the call fires, "a slot still named
    /// by a connection was released: 2 slots left, 4 named".
    #[test]
    fn a_recycled_slot_a_stream_table_still_names_is_never_released() {
        use std::io::Write;

        const REQUESTS: u32 = 4;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        assert!(
            mux.context.h2_stream_shrink_ratio < REQUESTS as usize,
            "premise: the session would keep fewer slots than it has"
        );
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        open_h2_requests(&mut mux, &mut front_peer, &mut encoder, REQUESTS);

        // The connection ends on an error with its four streams open.
        {
            let Connection::H2(h2) = &mut mux.frontend else {
                unreachable!("the fixture builds an H2 frontend")
            };
            let queued = h2.core.goaway(H2Error::EnhanceYourCalm);
            assert!(
                matches!(queued, MuxResult::Continue),
                "premise: the GOAWAY is queued"
            );
        }
        mux.frontend.readiness_mut().event.insert(Ready::WRITABLE);
        ready_pass(&mut mux);
        assert!(
            mux.frontend.is_lingering(),
            "premise: the pass that flushes the final GOAWAY starts the linger"
        );
        assert!(
            mux.context
                .streams
                .iter()
                .all(|stream| stream.state == StreamState::Recycle),
            "premise: the linger recycled the streams it will not answer"
        );
        assert_eq!(
            mux.context.streams.len(),
            REQUESTS as usize,
            "the slots the stream table still names stay"
        );

        // The client keeps sending, and the linger keeps reading.
        front_peer
            .write_all(&h2_get_frame(&mut encoder, 2 * REQUESTS + 1, b"/late"))
            .expect("the client must be able to send during the linger");
        for _ in 0..20 {
            mux.frontend.readiness_mut().event.insert(Ready::READABLE);
            ready_pass(&mut mux);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            mux.context.streams.len(),
            REQUESTS as usize,
            "the lingering passes release no slot either"
        );
    }

    /// `Mux::timeout` recycles streams without a `Mux::ready` pass behind it:
    /// it answers the requests the frontend timeout found waiting and writes
    /// those answers itself. The slots they leave are released before it
    /// returns, not at the next event on a connection that may send none.
    ///
    /// TO SEE THIS RED: in `Mux::timeout`, drop the `Mux::release_idle_slots`
    /// call. The session leaves the timeout with its six slots.
    #[test]
    fn a_timeout_hands_back_the_slots_of_the_streams_it_answered() {
        const REQUESTS: u32 = 6;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let kept = mux.context.h2_stream_shrink_ratio;
        let connection_buffers = pool.borrow().inner.used();
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let wire_ids = open_h2_requests(&mut mux, &mut front_peer, &mut encoder, REQUESTS);

        // The frontend deadline has just passed, with every request still
        // waiting for a backend: each is answered 503.
        {
            let Connection::H2(h2) = &mut mux.frontend else {
                unreachable!("the fixture builds an H2 frontend")
            };
            h2.core.timeout_deadline = Some(Instant::now() - Duration::from_secs(1));
        }
        mux.reschedule();
        let mut metrics = SessionMetrics::new(None);
        let result = mux.timeout(Token(0), &mut metrics);
        assert_eq!(
            result,
            StateResult::Continue,
            "premise: an H2 session survives the timeout that answers its streams"
        );
        let mut received = Vec::new();
        drain_into(&mut front_peer, &mut received);
        for &wire_id in &wire_ids {
            assert!(
                h2_stream_ended(&received, wire_id),
                "premise: the timeout wrote the answer of wire stream {wire_id} itself"
            );
        }

        assert_eq!(
            mux.context.streams.len(),
            kept,
            "the timeout returned with the slots of the streams it answered still held"
        );
        assert_eq!(
            pool.borrow().inner.used(),
            connection_buffers + 2 * kept,
            "the buffers of the slots the timeout released are back in the pool"
        );
    }

    /// Stage the timeline of a default listener, whose `back_timeout` is
    /// shorter than its `front_timeout`: the deadline of the backend under
    /// `token` has just passed and the frontend's is still ahead. Then fire
    /// that backend's timeout and let the session answer.
    ///
    /// Answers what the client received.
    fn fire_backend_timeout_before_the_frontend(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        front_peer: &mut std::net::TcpStream,
        token: Token,
        wire_ids: &[u32],
    ) -> Vec<u8> {
        let now = Instant::now();
        {
            let Connection::H2(h2) = &mut mux.frontend else {
                unreachable!("the fixture builds an H2 frontend")
            };
            h2.core.timeout_deadline = Some(now + Duration::from_secs(30));
        }
        let elapsed = Some(now - Duration::from_secs(1));
        match mux
            .router
            .backends
            .get_mut(&token)
            .expect("premise: the backend is attached to the session")
        {
            Connection::H1(h1) => h1.timeout_deadline = elapsed,
            Connection::H2(h2) => h2.core.timeout_deadline = elapsed,
        }
        mux.reschedule();

        let mut metrics = SessionMetrics::new(None);
        let result = mux.timeout(token, &mut metrics);
        assert_eq!(
            result,
            StateResult::Continue,
            "premise: an H2 session survives the timeout that answers its streams"
        );
        let mut received = Vec::new();
        for _ in 0..2000 {
            drain_into(front_peer, &mut received);
            if wire_ids.iter().all(|&id| h2_stream_ended(&received, id)) {
                break;
            }
            ready_pass(mux);
            std::thread::sleep(Duration::from_millis(1));
        }
        for &wire_id in wire_ids {
            assert!(
                h2_stream_ended(&received, wire_id),
                "premise: the client was answered on wire stream {wire_id}"
            );
        }
        received
    }

    /// The backend connections of `mux` pooled for the session's next
    /// request.
    fn pooled_backends(mux: &Mux<mio::net::TcpStream, test_support::TestListener>) -> Vec<Token> {
        mux.router
            .backends
            .iter()
            .filter(|(_, backend)| {
                matches!(
                    backend.position(),
                    Position::Client(_, _, BackendStatus::KeepAlive)
                )
            })
            .map(|(token, _)| *token)
            .collect()
    }

    /// A backend timeout that answers a request still waiting on its backend
    /// (504, `backend_timeout`) closes the H1 connection that carried it. The
    /// backend still owes that request an answer: pooled, the connection
    /// would carry the session's next request, which would read the late
    /// answer as its own.
    ///
    /// TO SEE THIS RED: in the backend-token branch of
    /// `Mux::timeout_inner`, move the `end_stream` call from ahead of the
    /// arms of the loop to below them, after `set_default_answer`.
    /// `ConnectionH1::end_stream` (`crates/proto/src/protocol/mux/h1.rs`) then reads
    /// the 504 as the backend's own terminated response and pools the
    /// connection.
    #[test]
    fn a_backend_timeout_answering_504_closes_the_backend_that_still_owes_an_answer() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/slow");
        let slots = read_h2_requests(&mut mux, &mut front_peer, &request, 1);
        let slot = slots[0];
        let mut back_peer = link_to_new_h1_backend(&mut mux, slot, Token(1));
        backend_reads_request(&mut mux, &mut back_peer, "/slow");
        assert!(
            !mux.context.streams[slot].back.consumed,
            "premise: the backend has not answered"
        );

        fire_backend_timeout_before_the_frontend(&mut mux, &mut front_peer, Token(1), &[1]);

        assert_eq!(
            mux.context.streams[slot].context.access_log_message,
            Some("backend_timeout"),
            "premise: the backend timeout answered the stream"
        );
        assert_eq!(mux.context.streams[slot].context.status, Some(504));
        let pooled = pooled_backends(&mux);
        assert!(
            pooled.is_empty(),
            "a backend connection that still owes an answer was pooled for the next request: \
             {pooled:?}"
        );
        ready_pass(&mut mux);
        assert!(
            mux.router.backends.is_empty(),
            "the backend that never answered is closed, not kept for the next request"
        );
    }

    /// A client still sends a request whose response it has whole when the timer
    /// of that backend fires. Nothing is left to say about that request, and the
    /// rest of the HTTP/2 connection is not this backend's: the session goes on.
    ///
    /// It closed: it stopped reading its client, and cut the other streams.
    ///
    /// TO SEE THIS RED: in the backend branch of `Mux::timeout_inner`, drop the
    /// return that follows the loop over the streams.
    #[test]
    fn a_backend_timeout_behind_a_whole_response_leaves_the_other_streams_alone() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut requests = h2_get_frame(&mut encoder, 1, b"/early");
        requests[4] &= !parser::FLAG_END_STREAM;
        requests.extend(h2_get_frame(&mut encoder, 3, b"/slow"));
        let slots = read_h2_requests(&mut mux, &mut front_peer, &requests, 2);
        let (early, slow) = (slots[0], slots[1]);
        let _early_peer = link_to_new_h2_backend(&mut mux, &pool, early, Token(1));
        let _slow_peer = link_to_new_h1_backend(&mut mux, slow, Token(2));
        let stream = &mut mux.context.streams[early];
        assert!(
            !stream.front_received_end_of_stream,
            "premise: the client is still sending"
        );
        stream.back.consumed = true;
        stream.back.parsing_phase = kawa::ParsingPhase::Terminated;

        let backend = mux.router.backends.get_mut(&Token(1));
        let Some(Connection::H2(h2)) = backend else {
            unreachable!("the fixture links an H2 backend")
        };
        h2.core.timeout_deadline = Some(Instant::now() - Duration::from_secs(1));
        mux.reschedule();
        let result = mux.timeout(Token(1), &mut SessionMetrics::new(None));

        assert_eq!(result, StateResult::Continue);
        assert!(
            mux.frontend.readiness().interest.is_readable(),
            "the session still reads its client"
        );
        assert_eq!(
            mux.context.streams[slow].state,
            StreamState::Linked(Token(2)),
            "the other request still waits for its own backend"
        );
    }

    /// Pair of
    /// `a_backend_timeout_answering_504_closes_the_backend_that_still_owes_an_answer`:
    /// a backend whose response was read whole owes nothing, and its timeout
    /// still pools the connection for the session's next request.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::end_exchange`
    /// (`crates/proto/src/protocol/mux/h1.rs`), call `drop_backend` in place of
    /// the `BackendStatus::KeepAlive` assignment.
    #[test]
    fn a_backend_timeout_after_a_whole_response_keeps_the_backend_pooled() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/whole");
        let slots = read_h2_requests(&mut mux, &mut front_peer, &request, 1);
        let slot = slots[0];
        let mut back_peer = link_to_new_h1_backend(&mut mux, slot, Token(1));
        backend_reads_request(&mut mux, &mut back_peer, "/whole");
        // A response read whole, the state
        // `a_completed_backend_response_timeout_unlinks_through_end_stream_alone`
        // stages: the stream is still linked when the backend's timer fires.
        mux.context.streams[slot].back.consumed = true;
        mux.context.streams[slot].back.parsing_phase = kawa::ParsingPhase::Terminated;
        assert!(
            mux.context.streams[slot].context.keep_alive_backend,
            "premise: the backend connection may be kept alive"
        );
        assert_eq!(
            mux.context.streams[slot].state,
            StreamState::Linked(Token(1)),
            "premise: the stream is still linked to its backend"
        );

        let now = Instant::now();
        match mux
            .router
            .backends
            .get_mut(&Token(1))
            .expect("premise: the backend is attached to the session")
        {
            Connection::H1(h1) => h1.timeout_deadline = Some(now - Duration::from_secs(1)),
            Connection::H2(_) => unreachable!("the fixture links an H1 backend"),
        }
        mux.reschedule();
        let mut metrics = SessionMetrics::new(None);
        let _ = mux.timeout(Token(1), &mut metrics);

        assert_eq!(
            mux.context.streams[slot].context.access_log_message, None,
            "premise: a response read whole is not a timeout outcome"
        );
        assert_eq!(
            pooled_backends(&mux),
            [Token(1)],
            "a backend that answered whole stays available to the next request"
        );
    }

    /// The other half of the loose-end proof. In the "response terminated and
    /// fully proxied" arm of the backend-timeout branch there is no
    /// `unlink_stream` call of its own: the only thing that evicts the stream
    /// from `context.backend_streams` on this arm is the
    /// `backend.end_stream(...)` ahead of the arms of the loop. As above, this test
    /// sets `h1.stream = Some(0)` so `ConnectionH1::end_stream` takes its
    /// matched path; the mismatch arm is unreached, and guarded by
    /// `debug_assert_h1_owns_stream` rather than by a test. That arm also
    /// leaves `should_close` true and `should_write` false, which is exactly
    /// the `delay_close_for_frontend_flush("timeout")` path the issue named as
    /// the one that can return `Continue` with only the frontend re-armed.
    ///
    /// To SEE THIS RED: delete `backend.end_stream(stream_id, &mut
    /// self.context);` from that loop, ahead of its arms.
    #[test]
    fn a_completed_backend_response_timeout_unlinks_through_end_stream_alone() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let mut metrics = SessionMetrics::new(None);
        let backend_token = Token(1);

        let (mut connection, _backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        h1.stream = Some(0);
        // A backend whose response was fully proxied is connected; see
        // `a_backend_timeout_leaves_no_linked_stream_behind_on_the_close_path`.
        mark_connected(h1);
        park_backend_deadline(&mut connection, Instant::now() - Duration::from_secs(1));
        mux.router.backends.insert(backend_token, connection);
        mux.reschedule();

        mux.context.link_stream(0, backend_token);
        // Terminated AND fully proxied: the arm that does nothing but fall
        // through to `end_stream`.
        mux.context.streams[0].back.consumed = true;
        mux.context.streams[0].back.parsing_phase = kawa::ParsingPhase::Terminated;
        assert!(
            mux.context.streams[0].back.is_terminated()
                && mux.context.streams[0].back.is_completed(),
            "precondition: this test needs the terminated-and-completed arm"
        );

        let _ = mux.timeout(backend_token, &mut metrics);

        assert!(
            mux.context
                .backend_streams
                .get(&backend_token)
                .is_none_or(|ids| ids.is_empty()),
            "end_stream is the sole eviction point on this arm; without it the \
             backend reaches the shared tail still holding a linked stream and \
             with no timer of its own"
        );
        assert_eq!(
            mux.context.streams[0].context.access_log_message, None,
            "precondition: a fully proxied response is not a timeout outcome, \
             so this arm leaves should_write false and reaches \
             delay_close_for_frontend_flush"
        );
    }

    /// The timer of an H2 backend connection that carries no stream is the
    /// connection's own inactivity bound, not the session's. A request whose
    /// response was read whole leaves its H2 backend `Connected`, empty and
    /// pooled; when that backend's deadline elapses while another request of
    /// the session is still being served by a different backend, only the
    /// idle connection may go. The session, and the stream on the other
    /// backend, must survive.
    ///
    /// The second request is served by an H1 backend that has not answered
    /// yet and whose own deadline is still ahead, and the frontend has
    /// nothing queued, so `delay_close_for_frontend_flush` cannot be what
    /// keeps the session alive.
    #[test]
    fn an_idle_h2_backend_timeout_leaves_the_streams_of_other_backends_alone() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut requests = h2_get_frame(&mut encoder, 1, b"/fast");
        requests.extend(h2_get_frame(&mut encoder, 3, b"/slow"));
        let slots = read_h2_requests(&mut mux, &mut front_peer, &requests, 2);
        let (fast, slow) = (slots[0], slots[1]);
        let h2_token = Token(1);
        let h1_token = Token(2);
        let mut h2_peer = link_to_new_h2_backend(&mut mux, &pool, fast, h2_token);
        let mut h1_peer = link_to_new_h1_backend(&mut mux, slow, h1_token);
        backend_reads_request(&mut mux, &mut h1_peer, "/slow");

        // The H2 backend receives its request on wire stream 1.
        let mut sent = Vec::new();
        for _ in 0..2000 {
            ready_pass(&mut mux);
            drain_into(&mut h2_peer, &mut sent);
            if h2_frames(&sent)
                .iter()
                .any(|&(kind, _, id, _)| kind == 1 && id == 1)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            h2_frames(&sent)
                .iter()
                .any(|&(kind, _, id, _)| kind == 1 && id == 1),
            "premise: the H2 backend received the request on its wire stream 1"
        );

        // The H2 backend answers whole: HEADERS with `:status 200` (HPACK
        // static index 8), then DATA with END_STREAM. The client reads it on
        // its wire stream 1.
        let mut answer = vec![0, 0, 1, 1, parser::FLAG_END_HEADERS, 0, 0, 0, 1, 0x88];
        answer.extend_from_slice(&[0, 0, 4, 0, parser::FLAG_END_STREAM, 0, 0, 0, 1]);
        answer.extend_from_slice(b"fast");
        h2_peer
            .write_all(&answer)
            .expect("the H2 backend connection is open");
        let mut received = Vec::new();
        for _ in 0..2000 {
            if let Some(backend) = mux.router.backends.get_mut(&h2_token) {
                backend.readiness_mut().event.insert(Ready::READABLE);
            }
            ready_pass(&mut mux);
            drain_into(&mut front_peer, &mut received);
            if h2_stream_ended(&received, 1) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            String::from_utf8_lossy(&h2_stream_data(&received, 1)),
            "fast",
            "premise: the client read the whole answer of its first request"
        );
        // Let the frontend flush whatever the answer left queued.
        for _ in 0..20 {
            ready_pass(&mut mux);
            drain_into(&mut front_peer, &mut received);
        }
        assert!(
            mux.context
                .backend_streams
                .get(&h2_token)
                .is_none_or(|ids| ids.is_empty()),
            "premise: the H2 backend carries no stream any more"
        );
        assert!(
            matches!(
                mux.router.backends.get(&h2_token).map(|b| b.position()),
                Some(Position::Client(_, _, BackendStatus::Connected))
            ),
            "premise: the H2 backend is still attached and connected, idle"
        );
        assert_eq!(
            mux.context.streams[slow].state,
            StreamState::Linked(h1_token),
            "premise: the second request is still waiting on its own backend"
        );
        assert!(
            !mux.frontend.has_pending_write(),
            "premise: the frontend has nothing queued, so nothing delays a close"
        );

        // `back_timeout` passes without a byte on the idle H2 backend: the
        // deadline its last activity left elapses, and every other deadline
        // is still ahead. An idle backend that holds no deadline at all has
        // no timer to fire, which keeps the session just as well.
        let Some(idle_deadline) = mux
            .router
            .backends
            .get(&h2_token)
            .and_then(|backend| backend.poll_timeout())
        else {
            return;
        };
        let now = Instant::now();
        assert!(
            idle_deadline > now,
            "premise: the idle backend's deadline has not elapsed yet"
        );
        let ahead = Some(now + Duration::from_secs(30));
        let Connection::H2(front) = &mut mux.frontend else {
            unreachable!("the fixture builds an H2 frontend")
        };
        front.core.timeout_deadline = ahead;
        match mux
            .router
            .backends
            .get_mut(&h1_token)
            .expect("premise: the H1 backend is attached to the session")
        {
            Connection::H1(h1) => h1.timeout_deadline = ahead,
            Connection::H2(_) => unreachable!("the fixture links an H1 backend"),
        }
        match mux
            .router
            .backends
            .get_mut(&h2_token)
            .expect("premise: the H2 backend is attached to the session")
        {
            Connection::H2(h2) => h2.core.timeout_deadline = Some(now - Duration::from_secs(1)),
            Connection::H1(_) => unreachable!("the fixture links an H2 backend"),
        }
        mux.reschedule();

        let mut metrics = SessionMetrics::new(None);
        let result = mux.timeout(h2_token, &mut metrics);

        assert_eq!(
            result,
            StateResult::Continue,
            "the timeout of an idle H2 backend closed the whole session"
        );
        assert_eq!(
            mux.context.streams[slow].state,
            StreamState::Linked(h1_token),
            "the request still being served by another backend was cut"
        );
        assert_eq!(
            mux.router
                .backends
                .get(&h2_token)
                .and_then(|b| b.poll_timeout()),
            None,
            "the idle connection's elapsed deadline stays cleared, or the wheel re-delivers it"
        );

        // The idle connection is reused: the request linked to it must arm
        // its deadline again, or nothing on the backend side bounds it.
        let again = read_h2_requests(
            &mut mux,
            &mut front_peer,
            &h2_get_frame(&mut encoder, 5, b"/again"),
            1,
        )[0];
        let reused = mux
            .router
            .backends
            .get_mut(&h2_token)
            .expect("premise: the idle H2 backend is still attached");
        assert!(
            reused.start_stream(again, &mut mux.context),
            "premise: the idle H2 backend takes the next stream"
        );
        reused.readiness_mut().event.insert(Ready::WRITABLE);
        mux.context.link_stream(again, h2_token);
        let before_reuse = Instant::now();
        sent.clear();
        for _ in 0..2000 {
            ready_pass(&mut mux);
            drain_into(&mut h2_peer, &mut sent);
            if h2_frames(&sent)
                .iter()
                .any(|&(kind, _, id, _)| kind == 1 && id == 3)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            h2_frames(&sent)
                .iter()
                .any(|&(kind, _, id, _)| kind == 1 && id == 3),
            "premise: the reused H2 backend received the next request on its wire stream 3"
        );
        assert!(
            mux.router
                .backends
                .get(&h2_token)
                .and_then(|b| b.poll_timeout())
                .is_some_and(|deadline| deadline >= before_reuse + STAGED_BACK_TIMEOUT),
            "the request written on the reused connection left it with no backend deadline"
        );
    }

    /// The same defect as above in its smallest form, and neutral about how a
    /// fix removes it: the deadline of an H2 backend connection that carries
    /// no stream is not a reason to close the session while another backend
    /// is still serving one of its streams. A fix may clear that deadline
    /// when the connection's last stream ends, drop it when it fires, or
    /// disconnect that one connection; each leaves the session and the live
    /// stream alone, which is all this test requires.
    ///
    /// The H2 backend's only stream is ended through `end_stream`, as the
    /// backend-side end of a finished request does; the backend stays
    /// `Connected` and pooled with an empty stream table. The second stream
    /// waits on an H1 backend whose own deadline is still ahead, and nothing
    /// is queued on the frontend, so the close-delay for a pending flush
    /// cannot be what decides the outcome.
    #[test]
    fn an_idle_h2_backend_deadline_does_not_close_a_session_with_a_live_stream() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, 16384)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut requests = h2_get_frame(&mut encoder, 1, b"/done");
        requests.extend(h2_get_frame(&mut encoder, 3, b"/live"));
        let slots = read_h2_requests(&mut mux, &mut front_peer, &requests, 2);
        let (done, live) = (slots[0], slots[1]);
        let h2_token = Token(1);
        let h1_token = Token(2);
        let _h2_peer = link_to_new_h2_backend(&mut mux, &pool, done, h2_token);
        let _h1_peer = link_to_new_h1_backend(&mut mux, live, h1_token);

        // The connection is armed when it connects and when its stream moves
        // bytes (`Mux::attach_dialed`, `ConnectionH2::arm_timeout`); ending
        // the stream does not take that deadline back.
        let now = Instant::now();
        let h2_backend = mux
            .router
            .backends
            .get_mut(&h2_token)
            .expect("premise: the H2 backend is attached to the session");
        h2_backend.arm_timeout(now);
        h2_backend.end_stream(done, &mut mux.context);
        assert!(
            mux.context
                .backend_streams
                .get(&h2_token)
                .is_none_or(|ids| ids.is_empty()),
            "premise: the H2 backend carries no stream any more"
        );
        assert!(
            matches!(
                mux.router.backends.get(&h2_token).map(|b| b.position()),
                Some(Position::Client(_, _, BackendStatus::Connected))
            ),
            "premise: the H2 backend is still attached and connected, idle"
        );
        assert_eq!(
            mux.context.streams[live].state,
            StreamState::Linked(h1_token),
            "premise: the second request waits on its own backend"
        );
        assert!(
            !mux.frontend
                .has_pending_write_including_streams(&mux.context),
            "premise: the frontend has nothing queued, so nothing delays a close"
        );

        // An idle backend that holds no deadline has no timer to fire, which
        // keeps the session just as well.
        if mux
            .router
            .backends
            .get(&h2_token)
            .and_then(|backend| backend.poll_timeout())
            .is_none()
        {
            return;
        }

        // `back_timeout` passes without a byte on the idle H2 backend: its
        // deadline has elapsed and every other deadline is still ahead.
        let ahead = Some(now + Duration::from_secs(30));
        let Connection::H2(front) = &mut mux.frontend else {
            unreachable!("the fixture builds an H2 frontend")
        };
        front.core.timeout_deadline = ahead;
        match mux
            .router
            .backends
            .get_mut(&h1_token)
            .expect("premise: the H1 backend is attached to the session")
        {
            Connection::H1(h1) => h1.timeout_deadline = ahead,
            Connection::H2(_) => unreachable!("the fixture links an H1 backend"),
        }
        match mux
            .router
            .backends
            .get_mut(&h2_token)
            .expect("premise: the H2 backend is attached to the session")
        {
            Connection::H2(h2) => h2.core.timeout_deadline = Some(now - Duration::from_secs(1)),
            Connection::H1(_) => unreachable!("the fixture links an H2 backend"),
        }
        mux.reschedule();

        let mut metrics = SessionMetrics::new(None);
        let result = mux.timeout(h2_token, &mut metrics);

        assert_eq!(
            result,
            StateResult::Continue,
            "the deadline of an idle H2 backend closed the whole session"
        );
        assert_eq!(
            mux.context.streams[live].state,
            StreamState::Linked(h1_token),
            "the request still being served by another backend was cut"
        );
    }

    /// Q7 of sozu-proxy/sozu#1340: a stream runs on the listener
    /// configuration that was in force when its request arrived, and the next
    /// request on the same connection picks up a reload that landed in
    /// between. The staleness window is therefore exactly one request, and
    /// this test is where that window is pinned — see `LIFECYCLE.md` §2.5.
    ///
    /// Both halves matter and they fail for opposite reasons:
    ///
    /// - freezing the listener at [`Context::new`] would satisfy the first
    ///   half and break the second — the reload would never reach the
    ///   connection at all, which is the construction-time snapshot the
    ///   maintainer rejected because hot reconfiguration is the point of this
    ///   proxy;
    /// - borrowing the listener live on the datapath satisfies the second and
    ///   breaks the first — a request already in flight would answer under a
    ///   cookie name, an `X-Real-IP` policy or an error page installed after
    ///   it started.
    ///
    /// To SEE THIS RED: give `Context` back an `elide_x_real_ip: bool` field
    /// set in [`Context::new`] from `listener.borrow().get_elide_x_real_ip()`,
    /// and make [`Context::create_stream`] pass `self.elide_x_real_ip` to
    /// `HttpContext::new` instead of `listener.get_elide_x_real_ip()`. The
    /// second stream then still carries the pre-reload value.
    #[test]
    fn a_listener_reload_between_two_streams_moves_only_the_second() {
        setup_test_logger!();
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 10, 16_384)));
        let mut context = test_context(&pool);

        let before = context.listener.borrow().get_answers().clone();
        let first = context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the first stream must check out its buffers");

        // The operator reloads the listener while the first request is still
        // in flight. `reload` publishes a new answer registry under a new
        // `Rc`, exactly as `HttpListener::update_config` does.
        let after = context.listener.borrow_mut().reload("RELOADEDID", true);
        assert!(
            !Rc::ptr_eq(&before, &after),
            "precondition: the reload must PUBLISH a registry, not rewrite the \
             captured one — otherwise this test cannot tell a snapshot from a \
             shared handle"
        );

        let second = context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the second stream must check out its buffers");
        assert_ne!(
            first, second,
            "precondition: the second request must land in its own slot, not \
             recycle the first one's"
        );

        // The next request picks the reload up.
        assert_eq!(
            context.streams[second].context.sticky_name, "RELOADEDID",
            "a request arriving after the reload must use the new sticky name"
        );
        assert!(
            context.streams[second].context.elide_x_real_ip,
            "a request arriving after the reload must use the new X-Real-IP \
             policy: a listener frozen at Context::new never sees a reload on \
             a connection that is already open"
        );
        assert!(
            Rc::ptr_eq(&context.streams[second].answers, &after),
            "a request arriving after the reload must render from the newly \
             published answer registry"
        );

        // The request already in flight does not.
        assert_eq!(
            context.streams[first].context.sticky_name, TEST_STICKY_NAME,
            "a request in flight keeps the sticky name it started under"
        );
        assert!(
            !context.streams[first].context.elide_x_real_ip,
            "a request in flight keeps the X-Real-IP policy it started under"
        );
        assert!(
            Rc::ptr_eq(&context.streams[first].answers, &before),
            "a request in flight keeps the answer registry it captured: a live \
             listener borrow on the write, reset or access-log path would hand \
             it a page installed after it started"
        );
    }

    // ── peer-address snapshot in the MUX log envelope ────────────────────
    //
    // `log_context!` / `log_context_lite!` render `peer=` from
    // `Connection::peer_address` (`crates/proto/src/protocol/mux/connection.rs`), the
    // snapshot the connection took at construction — not a live
    // `getpeername(2)`. Both tests below make the two answers differ on
    // purpose: the socket is genuinely connected to a loopback listener, so a
    // live lookup succeeds and would print `127.0.0.1:<port>`; only a macro
    // reading the snapshot can print `10.0.0.42:12345`.
    //
    // That gap is the PROXY-protocol symptom in miniature — the frontend's real
    // peer is the load balancer while the snapshot holds the advertised client
    // — and the same read is what keeps the slot populated after the peer's
    // RST, when `getpeername(2)` answers ENOTCONN and a live lookup collapses
    // to `None` on exactly the error lines an operator is reading. Until this
    // change the `MUX` envelope printed one peer while the `MUX-H1`, `MUX-H2`,
    // `SOCKET` and `HTTPS` lines of the same ULID printed another.
    //
    // Mirrors `h2::tests::log_context_renders_the_cached_peer_not_a_live_lookup`
    // and `h1::tests::log_context_renders_the_proxy_advertised_peer_not_the_load_balancer`,
    // which pin the same slot one layer down in the per-protocol envelopes.
    //
    // A counting test would not discriminate here, unlike
    // `h1::tests::log_context_reads_the_peer_address_once_per_connection`:
    // before this change the macros never reached `SocketHandler::peer_addr` at
    // all — they went through `Connection::socket()` to mio's inherent method —
    // so a trait-call counter reads zero on both sides. The assertions are
    // therefore on the rendered VALUE.

    /// A live, established loopback connection plus the address
    /// `getpeername(2)` reports for it. The listener is returned so the
    /// connection stays up for the whole test: these tests assert the snapshot
    /// wins even while the live lookup is perfectly healthy, so a half-dead
    /// socket would weaken them rather than strengthen them.
    ///
    /// Connects with a blocking `std` socket and converts afterwards rather
    /// than reusing `connected_socket`, because `mio::net::TcpStream::connect`
    /// returns before the handshake completes and the live lookup below is a
    /// load-bearing premise, not a convenience.
    fn connected_loopback_stream() -> (std::net::TcpListener, TcpStream, SocketAddr) {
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
        (listener, TcpStream::from_std(stream), live_peer)
    }

    /// Address the frontend handler snapshots. Deliberately non-loopback so it
    /// cannot collide with whatever ephemeral port the live lookup reports.
    const SNAPSHOT_PEER: &str = "10.0.0.42:12345";

    /// An H1 frontend `Mux` whose connection snapshotted [`SNAPSHOT_PEER`]
    /// while its socket is really connected to `live_peer`.
    /// `Connection::new_h1_server` takes that snapshot itself, from the
    /// handler's `SocketHandler::peer_addr`, so nothing here writes the field
    /// behind the production path's back.
    ///
    /// An H1 frontend only because it is the cheaper of the two to build: the
    /// accessor under test resolves both `Connection` arms to the same
    /// `peer_address` field through `forward!`, and the two macros are defined
    /// once for every frontend.
    fn mux_with_snapshotted_peer(
        pool: &Rc<RefCell<Pool>>,
        stream: TcpStream,
    ) -> Mux<SessionTcpStream, test_support::TestListener> {
        let session_ulid = Ulid::generate();
        let socket = SessionTcpStream::new(
            stream,
            session_ulid,
            Some(
                SNAPSHOT_PEER
                    .parse()
                    .expect("the snapshotted peer literal must parse"),
            ),
        );
        Mux {
            configured_frontend_timeout: Duration::from_secs(60),
            frontend_token: Token(0),
            frontend: Connection::new_h1_server(session_ulid, socket, Duration::from_secs(60)),
            router: Router::new(Duration::from_secs(30), Duration::from_secs(30)),
            context: test_context(pool),
            session_ulid,
            timeouts: MuxTimeouts::new(TimeoutContainer::new_empty(Duration::from_secs(60))),
            backend_registry: BackendRegistry::default(),
            backends: Rc::default(),
        }
    }

    /// To SEE THIS RED: in `log_context!` (mod.rs), put
    /// `peer = $self.frontend.socket().peer_addr().ok(),` back in place of
    /// `peer = $self.frontend.peer_address(),`. `Connection::socket()` hands
    /// back a `&mio::net::TcpStream`, so the slot resolves to mio's *inherent*
    /// `peer_addr` — a live `getpeername(2)` — and the rendered line carries
    /// the loopback address the socket is really connected to.
    #[test]
    fn log_context_renders_the_snapshotted_peer_not_a_live_lookup() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (_listener, stream, live_peer) = connected_loopback_stream();
        let mux = mux_with_snapshotted_peer(&pool, stream);

        // Premise of the test: the live lookup is healthy and disagrees with the
        // snapshot. Without it the assertions below could pass for the wrong
        // reason (both answers happening to be the same address).
        assert_eq!(
            mux.frontend.socket().peer_addr().ok(),
            Some(live_peer),
            "the test socket must be genuinely connected, so a live lookup succeeds"
        );
        assert_ne!(
            SNAPSHOT_PEER,
            live_peer.to_string(),
            "the snapshotted and live addresses must differ for this test to discriminate"
        );

        let rendered = log_context!(mux);

        assert!(
            rendered.contains(&format!("peer=Some({SNAPSHOT_PEER})")),
            "the MUX peer= slot must render the snapshotted address; rendered: {rendered}"
        );
        assert!(
            !rendered.contains(&live_peer.to_string()),
            "the MUX peer= slot must not fall back to a live getpeername(2); rendered: {rendered}"
        );
    }

    /// The lighter envelope reads the same slot. Separate from its full
    /// sibling because the two macros carry their own copy of the `peer` line:
    /// fixing one and not the other would render two different peers for one
    /// session depending only on which borrow the callsite happened to hold.
    ///
    /// To SEE THIS RED: in `log_context_lite!` (mod.rs), put
    /// `peer = $self.frontend.socket().peer_addr().ok(),` back in place of
    /// `peer = $self.frontend.peer_address(),`.
    #[test]
    fn log_context_lite_renders_the_snapshotted_peer_not_a_live_lookup() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (_listener, stream, live_peer) = connected_loopback_stream();
        let mux = mux_with_snapshotted_peer(&pool, stream);

        assert_eq!(
            mux.frontend.socket().peer_addr().ok(),
            Some(live_peer),
            "the test socket must be genuinely connected, so a live lookup succeeds"
        );

        let rendered = log_context_lite!(mux);

        assert!(
            rendered.contains(&format!("peer=Some({SNAPSHOT_PEER})")),
            "the lite MUX peer= slot must render the snapshotted address; rendered: {rendered}"
        );
        assert!(
            !rendered.contains(&live_peer.to_string()),
            "the lite MUX peer= slot must not fall back to a live getpeername(2); \
             rendered: {rendered}"
        );
    }

    /// `Mux::close` issues no `EPOLL_CTL_DEL` for its backend sockets: each
    /// stays in the epoll set until the `Mux` drops, and its last close is what
    /// removes it. The second assertion is the half that makes skipping the
    /// deregister safe — the socket is not duplicated anywhere, so dropping the
    /// `Mux` really does take it out of the epoll set.
    ///
    /// To SEE THIS RED: make `Mux::close`'s backend loop issue an
    /// `EPOLL_CTL_DEL` after `let socket = client.socket_mut();`. `L7Proxy`
    /// no longer carries `deregister_socket` (sozu#1615), so restore it for
    /// the experiment — its `HttpProxy` body was
    /// `self.registry.deregister(tcp_stream)` — and call
    /// `let _ = proxy_borrow.deregister_socket(socket);` there. The first
    /// assertion then fails.
    #[cfg(target_os = "linux")]
    #[test]
    fn close_leaves_backend_sockets_to_their_last_close() {
        use std::os::fd::AsRawFd;

        use super::test_support::epoll_watches;
        use crate::{Interest, backends::Backend, http::HttpProxy, socket::SessionTcpStream};

        let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
        let (mut mux, _front_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(30));
        let parts =
            crate::testing::prebuild_server(4, 16_384, false).expect("test server must build");
        let registry = parts
            .registry
            .try_clone()
            .expect("the test registry must clone");
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> = Rc::new(RefCell::new(
            HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends),
        ));

        let (socket, _back_peer) = connected_socket();
        let backend = Rc::new(RefCell::new(Backend::new(
            "test-backend",
            "127.0.0.1:2".parse().expect("backend address must parse"),
            None,
            None,
            None,
        )));
        let backend_id = mux.backend_registry.id_for(&backend);
        let session_ulid = mux.session_ulid;
        let mut connection = Connection::new_h1_client(
            session_ulid,
            SessionTcpStream::new(socket, session_ulid, None),
            "test-cluster".into(),
            backend_id,
            Duration::from_secs(30),
        );
        let back_fd = connection.socket().as_raw_fd();
        crate::socket::register(
            &registry,
            connection.socket_mut(),
            Token(7),
            Interest::READABLE | Interest::WRITABLE,
        )
        .expect("the backend socket must register");
        mux.router.backends.insert(Token(7), connection);
        assert!(
            epoll_watches(&registry, back_fd),
            "precondition: the backend socket is in the epoll set"
        );

        mux.close(proxy, &mut SessionMetrics::new(None));
        assert!(
            epoll_watches(&registry, back_fd),
            "Mux::close must not deregister a backend socket it is about to \
             close: the close removes it, the EPOLL_CTL_DEL is a wasted syscall"
        );

        drop(mux);
        assert!(
            !epoll_watches(&registry, back_fd),
            "dropping the Mux closes the backend socket's only descriptor, \
             which must take it out of the epoll set"
        );
        drop(parts.event_loop);
    }

    /// A session that closes while a stream is linked to a backend whose dial
    /// has not completed releases nothing from that backend's
    /// `active_requests`.
    ///
    /// The shared counter is raised for a `Connecting` dial only at the
    /// connect edge, so no charge was ever taken for the stream. A release of
    /// `backend_streams[token].len()` for it would eat into another session's
    /// in-flight request on the same backend (one charge, taken by that
    /// session): `Mux::close_backend_connections` skips the release for a
    /// `Connecting` connection, as the dead-backend sweep of
    /// `Mux::ready_inner` does.
    ///
    /// TO SEE THIS RED: in `Mux::close_backend_connections`, push the
    /// `StreamsEnded(count)` delta whatever the connection's status.
    #[test]
    fn close_does_not_release_a_charge_for_a_stream_linked_to_a_connecting_backend() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _front_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(30));
        let backend_token = Token(1);

        let (socket, _back_peer) = connected_socket();
        let backend_address = "127.0.0.1:2".parse().expect("backend address must parse");
        let backend = Rc::new(RefCell::new(Backend::new(
            "test-backend",
            backend_address,
            None,
            None,
            None,
        )));
        // One request of ANOTHER session is in flight on this backend: the
        // counter is shared by every session of the worker.
        backend.borrow_mut().active_requests = 1;
        let backend_id = mux.backend_registry.id_for(&backend);
        let mut connection = Connection::new_h1_client(
            mux.session_ulid,
            SessionTcpStream::new(socket, mux.session_ulid, Some(backend_address)),
            "test-cluster".into(),
            backend_id,
            Duration::from_secs(30),
        );
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        h1.stream = Some(0);
        assert!(
            matches!(
                h1.position,
                Position::Client(_, _, BackendStatus::Connecting(_))
            ),
            "premise: the dial has not completed"
        );
        mux.router.backends.insert(backend_token, connection);
        // What `Router::commit_dialed` does for a fresh dial: the stream is
        // linked while the connection is `Connecting`, and no charge is taken
        // until the connect edge.
        mux.context.link_stream(0, backend_token);
        assert!(
            mux.context.backend_deltas.is_empty(),
            "premise: nothing charged the backend for this stream, got {:?}",
            mux.context.backend_deltas
        );

        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        mux.close(proxy, &mut SessionMetrics::new(None));

        assert_eq!(
            backend.borrow().active_requests,
            1,
            "closing a session must not release a charge it never took: the other \
             session's in-flight request on this backend is still counted"
        );
    }

    // ── a read that meets the EOF records HUP ──────────────────────────

    /// An H1 backend read that meets the EOF records HUP; the same read on
    /// the frontend leaves HUP to the event loop.
    ///
    /// Both peers write bytes and their FIN before the read. Since
    /// sozu-proxy/sozu#1606 a read stops on a short read, as HAProxy does
    /// (`src/raw_sock.c`, `fd_cant_recv` when `ret < try`): the first
    /// `readable` delivers the bytes and stops before the EOF, and the EOF is
    /// read by the next `readable`, which the poller's `EPOLLRDHUP` edge (or a
    /// HUP already in the same event) triggers. That second read is the one
    /// that meets the EOF and must record HUP.
    ///
    /// TO SEE THIS RED: delete the HUP insertion from `ConnectionH1::handle_read`
    /// (`h1.rs`). The backend assertion fails with `a backend read that met the
    /// EOF must record HUP`.
    #[test]
    fn an_h1_backend_eof_read_records_hup_and_a_frontend_one_does_not() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let (mut backend, mut backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        let Connection::H1(h1) = &mut backend else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        h1.stream = Some(0);
        mux.context.link_stream(0, Token(1));

        backend_peer
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
            .expect("the backend peer must write its response");
        backend_peer
            .shutdown(std::net::Shutdown::Write)
            .expect("the backend peer must send its FIN");
        std::thread::sleep(Duration::from_millis(20));
        backend.readiness_mut().event = Ready::READABLE;
        let _ = backend.readable(&mut mux.context, EndpointServer(&mut mux.frontend));
        assert!(
            mux.context.streams[0].back.is_terminated(),
            "the bytes read before the EOF must be parsed"
        );
        assert!(
            !backend.readiness().event.is_hup(),
            "the short read stops before the EOF, so it has not met it (#1606)"
        );
        let _ = backend.readable(&mut mux.context, EndpointServer(&mut mux.frontend));
        assert!(
            backend.readiness().event.is_hup(),
            "a backend read that met the EOF must record HUP"
        );

        // The same stream carries the frontend's request.
        mux.context.streams[0].state = StreamState::Idle;
        frontend_peer
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("the client must write its request");
        frontend_peer
            .shutdown(std::net::Shutdown::Write)
            .expect("the client must send its FIN");
        std::thread::sleep(Duration::from_millis(20));
        mux.frontend.readiness_mut().event = Ready::READABLE;
        // The first read takes the request and stops short (#1606); the
        // second meets the EOF.
        let _ = mux
            .frontend
            .readable(&mut mux.context, EndpointClient(&mut mux.router));
        let _ = mux
            .frontend
            .readable(&mut mux.context, EndpointClient(&mut mux.router));
        assert!(
            !mux.frontend.readiness().event.is_readable(),
            "precondition: the frontend read reached the EOF"
        );
        assert!(
            !mux.frontend.readiness().event.is_hup(),
            "a frontend read must leave HUP to the event loop"
        );
    }

    /// A `ProxySession` for a `Mux::ready` pass that links no stream: only
    /// `Mux::dial_backend` reads the session, and nothing in these tests
    /// dials.
    struct NoDialSession;

    impl ProxySession for NoDialSession {
        fn protocol(&self) -> Protocol {
            unreachable!("a Mux pass that dials nothing never asks the session")
        }
        fn ready(&mut self, _session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
            unreachable!("a Mux pass that dials nothing never asks the session")
        }
        fn update_readiness(&mut self, _token: Token, _events: Ready) {
            unreachable!("a Mux pass that dials nothing never asks the session")
        }
        fn close(&mut self) {
            unreachable!("a Mux pass that dials nothing never asks the session")
        }
        fn timeout(&mut self, _t: Token) -> SessionIsToBeClosed {
            unreachable!("a Mux pass that dials nothing never asks the session")
        }
        fn last_event(&self) -> Instant {
            unreachable!("a Mux pass that dials nothing never asks the session")
        }
        fn print_session(&self) {
            unreachable!("a Mux pass that dials nothing never asks the session")
        }
        fn frontend_token(&self) -> Token {
            unreachable!("a Mux pass that dials nothing never asks the session")
        }
        fn shutting_down(&mut self) -> SessionIsToBeClosed {
            unreachable!("a Mux pass that dials nothing never asks the session")
        }
    }

    /// An `L7Proxy` for a session that only ever removes backend sessions:
    /// the dead-backend sweep of `Mux::ready_inner` and `Mux::close` call
    /// `remove_session` once per backend and nothing else.
    struct RemoveOnlyProxy;

    impl<S> L7Proxy<S> for RemoveOnlyProxy {
        fn kind(&self) -> sozu_command::proto::command::ListenerType {
            unreachable!("closing a backend only removes its session")
        }
        fn dial(
            &self,
            _session: Ulid,
            _address: SocketAddr,
            _unix_path: Option<&str>,
        ) -> Result<S, std::io::Error> {
            unreachable!("closing a backend only removes its session")
        }
        fn register_socket(
            &self,
            _socket: &mut S,
            _token: Token,
            _interest: Interest,
        ) -> Result<(), std::io::Error> {
            unreachable!("closing a backend only removes its session")
        }
        fn add_session(&self, _session: Rc<RefCell<dyn ProxySession>>) -> Token {
            unreachable!("closing a backend only removes its session")
        }
        fn remove_session(&self, _token: Token) -> bool {
            true
        }
        fn clusters(
            &self,
        ) -> &HashMap<sozu_command::state::ClusterId, sozu_command::proto::command::Cluster>
        {
            unreachable!("closing a backend only removes its session")
        }
        fn sessions(&self) -> Rc<RefCell<crate::server::SessionManager>> {
            unreachable!("closing a backend only removes its session")
        }
    }

    /// An `L7Proxy` for a pass that must have released every stream before
    /// the `pending_links` pass of `Mux::ready_inner` runs: removing a
    /// backend session is allowed, and reaching the routing view or
    /// registering a backend names the regression.
    struct NoRoutingProxy;

    impl L7Proxy<SessionTcpStream> for NoRoutingProxy {
        fn kind(&self) -> sozu_command::proto::command::ListenerType {
            unreachable!("pending_links routed a stream of an error-GOAWAY linger")
        }
        fn dial(
            &self,
            _session: Ulid,
            _address: SocketAddr,
            _unix_path: Option<&str>,
        ) -> Result<SessionTcpStream, std::io::Error> {
            unreachable!("pending_links routed a stream of an error-GOAWAY linger")
        }
        fn register_socket(
            &self,
            _socket: &mut SessionTcpStream,
            _token: Token,
            _interest: Interest,
        ) -> Result<(), std::io::Error> {
            unreachable!("pending_links routed a stream of an error-GOAWAY linger")
        }
        fn add_session(&self, _session: Rc<RefCell<dyn ProxySession>>) -> Token {
            unreachable!("pending_links routed a stream of an error-GOAWAY linger")
        }
        fn remove_session(&self, _token: Token) -> bool {
            true
        }
        fn clusters(
            &self,
        ) -> &HashMap<sozu_command::state::ClusterId, sozu_command::proto::command::Cluster>
        {
            unreachable!("pending_links routed a stream of an error-GOAWAY linger")
        }
        fn sessions(&self) -> Rc<RefCell<crate::server::SessionManager>> {
            unreachable!("pending_links routed a stream of an error-GOAWAY linger")
        }
    }

    /// Read what the peer has been sent until it sees the FIN, or until the
    /// bytes read end with a non-empty `until`, and report whether the FIN was
    /// seen. Bounded: a peer that sees neither within the deadline reports
    /// what it has.
    fn drain_peer(peer: &mut std::net::TcpStream, until: &[u8]) -> (Vec<u8>, bool) {
        use std::io::Read;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match peer.read(&mut chunk) {
                Ok(0) => return (bytes, true),
                Ok(n) => {
                    bytes.extend_from_slice(&chunk[..n]);
                    if !until.is_empty() && bytes.ends_with(until) {
                        return (bytes, false);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return (bytes, false);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("the test peer failed to read: {e}"),
            }
        }
    }

    /// #1610: a session whose backend connections die one pass after another
    /// sizes its dead-backend list once, then reuses it.
    ///
    /// Each pass closes one idle keep-alive backend whose event carries HUP,
    /// the shape a backend that closes after every response leaves on a
    /// keep-alive frontend. Past the first such pass, a pass allocates
    /// nothing at all, so the list must not either.
    ///
    /// TO SEE THIS RED: in `Mux::ready_inner`, collect the dead tokens in a
    /// local `Vec::new()` again instead of `self.router.dead_backends`. Every
    /// pass that closes a backend then allocates the list.
    #[test]
    fn successive_dead_backends_reuse_one_dead_backend_list() {
        use crate::test_allocations::allocations;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        mux.frontend.readiness_mut().event = Ready::EMPTY;
        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);

        let mut close_one = |mux: &mut Mux<_, _>, token: Token| {
            let (mut connection, backend_peer) =
                test_backend_connection(mux, Duration::from_secs(30));
            let Connection::H1(h1) = &mut connection else {
                unreachable!("new_h1_client builds an H1 connection")
            };
            if let Position::Client(_, _, status) = &mut h1.position {
                *status = BackendStatus::KeepAlive;
            }
            h1.readiness.interest = Ready::READABLE | Ready::HUP | Ready::ERROR;
            h1.readiness.event = Ready::HUP;
            mux.router.backends.insert(token, connection);
            drop(backend_peer);

            let before = allocations();
            let _ = mux.ready(session.clone(), proxy.clone(), &mut metrics);
            let allocated = allocations() - before;
            assert!(
                !mux.router.backends.contains_key(&token),
                "premise: the HUP must close the backend in this pass"
            );
            allocated
        };

        // Warm-up: the session's first dead backend sizes the list, and the
        // thread's first pass initialises state that outlives the session.
        close_one(&mut mux, Token(1));
        for token in [Token(2), Token(3)] {
            assert_eq!(
                close_one(&mut mux, token),
                0,
                "a later pass that closes a backend must not allocate"
            );
        }
    }

    /// RFC 9112 §9.2: an idle keep-alive backend connection that receives
    /// bytes is closed in the pass that learns of them, and one that received
    /// nothing stays in the pool.
    ///
    /// HTTP/1.1 matches a response to its request by position alone. A pooled
    /// connection reads nothing, so bytes its backend sends while it is idle
    /// wait in the kernel, and the next request attached to the connection
    /// would read them as its answer: the client gets a response to a request
    /// it never made, and every later response on that connection answers the
    /// request before its own. The only trace of those bytes is the READABLE
    /// edge `Mux::update_readiness` records, and the dead-backend sweep of
    /// `Mux::ready_inner` is where it is examined.
    ///
    /// The second row is the `408` a server writes on a connection it times
    /// out, seen before the FIN behind it: closed as well, since the
    /// connection is of no further use, though it is no protocol error
    /// (`a_pooled_connection_reports_what_its_backend_sent_while_idle` in
    /// `crates/proto/src/protocol/mux/h1.rs` holds that it is not counted). The third
    /// row is the pair: a recorded READABLE with nothing behind it (what a
    /// read that filled its buffer with the end of a response leaves) must
    /// not cost the connection. The fourth is a pooled connection nobody
    /// wrote to.
    ///
    /// TO SEE THIS RED: in `Mux::ready_inner`, drop
    /// `|| unsolicited != UnsolicitedInput::Nothing` from `dead`. The first
    /// row's backend then survives the pass with `POISON` unread: `an idle
    /// backend that sent bytes must be closed in the pass that sees them`.
    #[test]
    fn an_idle_backend_that_sends_bytes_is_closed_before_a_request_can_read_them() {
        use std::io::{Read, Write};

        const STRAY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nPOISON";
        const NOTICE: &[u8] = b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n";

        // (what the backend writes while idle, READABLE is recorded, closed?)
        for (writes, readable_recorded, expect_closed) in [
            (Some(STRAY), true, true),
            (Some(NOTICE), true, true),
            (None, true, false),
            (None, false, false),
        ] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, _frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
            mux.frontend.readiness_mut().event = Ready::EMPTY;
            let backend_token = Token(1);
            let (mut connection, mut backend_peer) =
                test_backend_connection(&mut mux, Duration::from_secs(30));
            let Connection::H1(h1) = &mut connection else {
                unreachable!("new_h1_client builds an H1 connection")
            };
            // As `ConnectionH1::end_stream` parks it: no stream, no interest.
            if let Position::Client(_, _, status) = &mut h1.position {
                *status = BackendStatus::KeepAlive;
            }
            h1.readiness.interest = Ready::EMPTY;
            h1.readiness.event = Ready::EMPTY;
            if let Some(bytes) = writes {
                backend_peer
                    .write_all(bytes)
                    .expect("the backend peer must write its stray bytes");
                test_support::wait_for_input(connection.socket());
            }
            if readable_recorded {
                // What `Mux::update_readiness` records for the socket's edge.
                connection.readiness_mut().event.insert(Ready::READABLE);
            }
            mux.router.backends.insert(backend_token, connection);

            let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
            let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
                Rc::new(RefCell::new(RemoveOnlyProxy));
            let mut metrics = SessionMetrics::new(None);
            let _ = mux.ready(session, proxy, &mut metrics);

            let row = format!(
                "writes={:?} readable_recorded={readable_recorded}",
                writes.map(String::from_utf8_lossy)
            );
            assert_eq!(
                !mux.router.backends.contains_key(&backend_token),
                expect_closed,
                "{row}: an idle backend that sent bytes must be closed in the pass that \
                 sees them, and any other must stay pooled"
            );
            if expect_closed {
                // Closing a socket that still holds unread bytes resets it,
                // so the peer reads an EOF or a reset, never more data.
                backend_peer
                    .set_nonblocking(false)
                    .expect("the backend peer must switch to blocking reads");
                backend_peer
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("the backend peer must take a read timeout");
                let mut byte = [0u8; 1];
                match backend_peer.read(&mut byte) {
                    Ok(0) => {}
                    Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
                    other => panic!("{row}: the backend peer must see the close, got {other:?}"),
                }
            } else {
                let backend = mux
                    .router
                    .backends
                    .get(&backend_token)
                    .expect("the pooled connection was just seen in the map");
                assert!(
                    matches!(
                        backend.position(),
                        Position::Client(_, _, BackendStatus::KeepAlive)
                    ),
                    "{row}: the connection must still be pooled, got {:?}",
                    backend.position()
                );
                assert!(
                    !backend.readiness().event.is_readable(),
                    "{row}: a pooled connection must carry no READABLE edge once examined"
                );
                assert!(
                    !backend.has_unexamined_input(),
                    "{row}: nothing is left to examine"
                );
            }
        }
    }

    /// Issues #1603 and #1606: a backend whose last bytes and FIN reached the
    /// kernel before `epoll_wait` returned is closed in that same pass, after
    /// its bytes were parsed and forwarded.
    ///
    /// The event carries READABLE and HUP together, as
    /// `Ready::from(&mio::event::Event)` builds it for an `EPOLLIN|EPOLLRDHUP`
    /// edge (`data_and_fin_in_one_edge_keep_readable_until_the_eof_is_read`
    /// shows a real socket reporting both in one edge). The first read stops
    /// short before the EOF (#1606, as HAProxy does in `src/raw_sock.c`), and
    /// the dead-backend check of `Mux::ready_inner`, which reads the HUP the
    /// edge already carried, closes the backend on the pass's next inner
    /// iteration. The bytes read before the EOF are forwarded first. (When the
    /// stream still needs the EOF, as a close-delimited body does,
    /// `update_readiness_after_read` keeps READABLE so it is read first:
    /// `data_and_fin_in_one_edge_keep_readable_until_the_eof_is_read`.)
    ///
    /// TO SEE THIS RED: drop `readiness.event.is_hup() ||` from `dead` in
    /// `Mux::ready_inner`. The backend then survives the pass: `the backend
    /// that read its EOF must be closed in the same pass`.
    #[test]
    fn a_backend_eof_read_with_its_last_bytes_closes_the_backend_in_the_same_pass() {
        use std::io::Write;

        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let backend_token = Token(1);
        let (mut connection, mut backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        h1.stream = Some(0);
        if let Position::Client(_, _, status) = &mut h1.position {
            *status = BackendStatus::Connected;
        }
        // The request is already written; the backend waits to read. Data and
        // FIN share one edge.
        h1.readiness.interest = Ready::READABLE | Ready::HUP | Ready::ERROR;
        h1.readiness.event = Ready::READABLE | Ready::HUP;
        mux.router.backends.insert(backend_token, connection);
        mux.context.link_stream(0, backend_token);
        mux.frontend.readiness_mut().event = Ready::EMPTY;

        backend_peer
            .write_all(RESPONSE)
            .expect("the backend peer must write its response");
        backend_peer
            .shutdown(std::net::Shutdown::Write)
            .expect("the backend peer must send its FIN");
        // Loopback delivers both before `write`/`shutdown` return; the margin
        // only guards a scheduler that defers the softirq.
        std::thread::sleep(Duration::from_millis(20));

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        let _ = mux.ready(session, proxy, &mut metrics);

        assert!(
            !mux.router.backends.contains_key(&backend_token),
            "the backend that read its EOF must be closed in the same pass"
        );
        let (forwarded, _) = drain_peer(&mut frontend_peer, b"hello");
        assert!(
            forwarded.ends_with(b"hello"),
            "the bytes read together with the EOF must still reach the client, \
             got {:?}",
            String::from_utf8_lossy(&forwarded)
        );
    }

    /// Issues #1603 and #1606: the FIN lands AFTER the `epoll_wait` that
    /// woke the pass, so the event carries READABLE without HUP. The pass
    /// reads the response in one short read and stops before the EOF (#1606):
    /// it does not issue the `recv` that would find the FIN, exactly as
    /// HAProxy stops on a short read and lets the poller report the EOF
    /// (`src/raw_sock.c`, `fd_cant_recv` when `ret < try`). The backend is
    /// therefore closed one `epoll_wait` round later, on the `EPOLLRDHUP` edge
    /// the FIN queued — and not later: that edge is already pending when the
    /// pass ends, so a zero-timeout poll returns it.
    ///
    /// That round is the price of not issuing a `recv` after every short
    /// read, which answers EAGAIN whenever no FIN follows (the common case).
    /// Real loopback socket, registered edge-triggered with mio.
    #[test]
    fn a_fin_after_epoll_wait_closes_the_backend_on_the_next_round_at_the_latest() {
        use std::io::Write;

        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let backend_token = Token(1);
        let (mut connection, mut backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        let mut poll = mio::Poll::new().expect("a poll instance must open");
        let mut events = mio::Events::with_capacity(8);
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        crate::socket::register(
            poll.registry(),
            &mut h1.socket.stream.0,
            backend_token,
            crate::Interest::READABLE,
        )
        .expect("the backend socket must register");
        h1.stream = Some(0);
        if let Position::Client(_, _, status) = &mut h1.position {
            *status = BackendStatus::Connected;
        }
        h1.readiness.interest = Ready::READABLE | Ready::HUP | Ready::ERROR;

        // The response arrives; `epoll_wait` reports it, without a FIN.
        backend_peer
            .write_all(RESPONSE)
            .expect("the backend peer must write its response");
        poll.poll(&mut events, Some(Duration::from_secs(5)))
            .expect("poll must succeed");
        let event = events
            .iter()
            .find(|event| Token(event.token().0) == backend_token)
            .expect("the response must raise an edge");
        assert!(
            event.is_readable() && !event.is_read_closed(),
            "premise: no FIN yet in the edge that wakes the pass"
        );
        h1.readiness.event = Ready::from(event);
        mux.router.backends.insert(backend_token, connection);
        mux.context.link_stream(0, backend_token);
        // A request received whole, from a client that asked to close: the
        // response closes the frontend without a lingering drain. The close
        // ends the backend's stream (it returns to `BackendStatus::KeepAlive`,
        // with no synthetic HUP), so it is the FIN's own edge, below, that
        // closes the backend.
        mux.context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;
        mux.context.streams[0].context.keep_alive_frontend = false;
        mux.frontend.readiness_mut().event = Ready::EMPTY;

        // The FIN lands after `epoll_wait` returned, before the pass reads.
        backend_peer
            .shutdown(std::net::Shutdown::Write)
            .expect("the backend peer must send its FIN");
        std::thread::sleep(Duration::from_millis(20));

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        let _ = mux.ready(session.clone(), proxy.clone(), &mut metrics);
        let (forwarded, _) = drain_peer(&mut frontend_peer, b"hello");
        assert!(
            forwarded.ends_with(b"hello"),
            "the response must reach the client in the first pass, got {:?}",
            String::from_utf8_lossy(&forwarded)
        );
        assert!(
            mux.router.backends.contains_key(&backend_token),
            "the short read stopped before the EOF: the close waits one round (#1606)"
        );

        // One round: the RDHUP edge is already queued, a zero-timeout poll
        // returns it.
        poll.poll(&mut events, Some(Duration::ZERO))
            .expect("poll must succeed");
        let event = events
            .iter()
            .find(|event| Token(event.token().0) == backend_token)
            .expect("the FIN's edge must already be pending when the pass ends");
        assert!(event.is_read_closed(), "the pending edge is the FIN");
        mux.update_readiness(backend_token, Ready::from(event));
        let _ = mux.ready(session, proxy, &mut metrics);
        assert!(
            !mux.router.backends.contains_key(&backend_token),
            "the backend must be closed on that round, not later"
        );
    }

    // ── the ledger of an H1 stream that ends on a path that is not the keep-alive one ──

    /// Register `connection` under `token` as the H1 backend that carries
    /// stream 0, charged exactly as a dial or a pooled reuse charges it:
    /// `Connection::start_stream` on a `Connected` connection records
    /// `StreamsStarted(1)`, and the ledger is applied. Returns the backend's
    /// handle, which is where `active_requests` can be read.
    fn register_charged_backend_stream(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        token: Token,
        mut connection: Connection<SessionTcpStream>,
    ) -> Rc<RefCell<Backend>> {
        let backend = {
            let Position::Client(_, backend_id, status) = connection.position_mut() else {
                unreachable!("new_h1_client builds a client connection")
            };
            *status = BackendStatus::Connected;
            Rc::clone(
                mux.backend_registry
                    .handle(backend_id)
                    .expect("the backend must be in the registry that minted its id"),
            )
        };
        assert!(
            connection.start_stream(0, &mut mux.context),
            "a Connected H1 client must start the stream"
        );
        mux.router.backends.insert(token, connection);
        mux.context.link_stream(0, token);
        mux.apply_backend_deltas();
        assert_eq!(
            backend.borrow().active_requests,
            1,
            "premise: the stream is charged to its backend"
        );
        backend
    }

    /// Hand `bytes` to the H1 backend registered under `token` the way
    /// `epoll_wait` would: written by the peer, awaited until the kernel
    /// shows them, then announced as a READABLE edge.
    fn deliver_to_backend(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        token: Token,
        backend_peer: &mut std::net::TcpStream,
        bytes: &[u8],
    ) {
        use std::io::Write;

        backend_peer
            .write_all(bytes)
            .expect("the backend peer must write");
        let Some(Connection::H1(h1)) = mux.router.backends.get_mut(&token) else {
            unreachable!("the backend is registered as an H1 client")
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while h1.socket.stream.peek(&mut [0u8; 1]).is_err() {
            assert!(
                Instant::now() < deadline,
                "the backend's bytes must reach its socket"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        h1.readiness.event = Ready::READABLE;
    }

    /// Invariant 14 (`crates/proto/src/protocol/mux/LIFECYCLE.md`): a complete
    /// response on an H1 frontend that closes after it — the client sent
    /// `Connection: close` — leaves the backend's `active_requests` where it
    /// found it once the session is closed. The keep-alive arm of
    /// `ConnectionH1::handle_write` ends the backend stream through
    /// `Endpoint::end_stream`, which records `StreamsEnded(1)`; the close arm
    /// does not, after `remove_backend_stream` took the stream out of the
    /// reverse index that `Mux::close_backend_connections` and the dead-backend
    /// sweep of `Mux::ready_inner` count their `StreamsEnded` from.
    #[test]
    fn a_complete_response_on_a_closing_h1_frontend_releases_the_backend_stream_charge() {
        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let backend_token = Token(1);
        let (connection, mut backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        let backend = register_charged_backend_stream(&mut mux, backend_token, connection);
        // A request received whole, from a client that asked to close.
        mux.context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;
        mux.context.streams[0].context.keep_alive_frontend = false;
        mux.frontend.readiness_mut().event = Ready::EMPTY;
        deliver_to_backend(&mut mux, backend_token, &mut backend_peer, RESPONSE);

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        let result = mux.ready(session, proxy.clone(), &mut metrics);
        let (forwarded, _) = drain_peer(&mut frontend_peer, b"hello");
        assert!(
            forwarded.ends_with(b"hello"),
            "premise: the response must reach the client, got {:?}",
            String::from_utf8_lossy(&forwarded)
        );
        assert_eq!(
            result,
            SessionResult::Close,
            "premise: the response ends a frontend whose client asked to close"
        );

        mux.close(proxy, &mut metrics);
        assert_eq!(
            backend.borrow().active_requests,
            0,
            "the request's StreamsStarted charge must be paid back by a StreamsEnded \
             once the session is closed"
        );
    }

    /// A backend that refuses work takes the connection, sends its answer and
    /// closes, all before the worker looks: the first event of the dial carries
    /// the three. It was connected, and it answered: the client gets the answer,
    /// and the counters of the backend say so. It used to count as a failed dial,
    /// and the backend was avoided as one that does not listen. A backend that
    /// closes without a byte still fails its dial, and so does one that resets.
    ///
    /// TO SEE THIS RED: have `answered_and_closed_while_connecting` answer `false`,
    /// and the first case is a failed dial; or not look at the bytes, and the
    /// second is a success; or at the error, and the third is.
    #[test]
    fn a_backend_that_answers_and_closes_in_its_first_event_was_connected() {
        use std::io::Write;

        use crate::transport::Transport;

        const ANSWER: &[u8] = b"HTTP/1.1 503 Busy\r\nContent-Length: 4\r\n\r\nbusy";
        const BACKEND: Token = Token(1);

        for (answer, error, connected) in [
            (ANSWER, Ready::EMPTY, true),
            (b"".as_slice(), Ready::EMPTY, false),
            (ANSWER, Ready::ERROR, false),
        ] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, mut client) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
            let (mut connection, mut peer) =
                test_backend_connection(&mut mux, Duration::from_secs(30));
            let Position::Client(_, backend_id, _) = connection.position() else {
                unreachable!("new_h1_client builds a client connection")
            };
            let backend = mux.backend_registry.handle(backend_id).cloned();
            let backend = backend.expect("test_backend_connection mints its id");
            assert_eq!(backend.borrow_mut().inc_connections(), Some(1));
            assert!(connection.start_stream(0, &mut mux.context));
            peer.write_all(answer).expect("the backend answers");
            drop(peer);
            let deadline = Instant::now() + Duration::from_secs(5);
            while connection.socket_handler_mut().peek(&mut [0; 1]).is_err() {
                assert!(
                    Instant::now() < deadline,
                    "the end of the backend must come"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            connection.readiness_mut().event =
                Ready::READABLE | Ready::WRITABLE | Ready::HUP | error;
            mux.router.backends.insert(BACKEND, connection);
            mux.context.link_stream(0, BACKEND);
            mux.context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;
            // This test has no router to give the request of a failed dial to.
            mux.context.streams[0].front.consumed = !connected;
            mux.context.streams[0].metrics.mark_request_start();
            mux.frontend.readiness_mut().event = Ready::EMPTY;

            let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
                Rc::new(RefCell::new(RemoveOnlyProxy));
            mux.ready(
                Rc::new(RefCell::new(NoDialSession)),
                proxy.clone(),
                &mut SessionMetrics::new(None),
            );
            let case = format!("{answer:?} {error:?}");
            assert_eq!(backend.borrow().failures == 0, connected, "{case}");
            if connected {
                let (received, _) = drain_peer(&mut client, b"busy");
                assert!(received.ends_with(b"busy"), "{case}: {received:?}");
            }
            mux.close(proxy, &mut SessionMetrics::new(None));
            assert_eq!(
                (
                    backend.borrow().active_connections,
                    backend.borrow().active_requests
                ),
                (0, 0),
                "{case}"
            );
        }
    }

    /// A request whose head does not fit in the buffer is answered as soon as
    /// the buffer is full, on a new connection as on one that has served a
    /// request. Its end could never be read, so it waited for its timeout and
    /// a 408. One that fits to the last byte is a request like another.
    ///
    /// TO SEE THIS RED: drop the call of `refuse_head_over_buffer` in
    /// `ConnectionH1::handle_read` (`crates/proto/src/protocol/mux/h1.rs`): no
    /// answer comes. Or compare the space left with 1 instead of 0 in
    /// `refuse_head_over_buffer`: the head that fits is refused.
    #[test]
    fn a_request_head_larger_than_the_buffer_is_answered_413_at_once() {
        const BUFFER: usize = 2048;
        const START: &str = "GET / HTTP/1.1\r\nHost: example.com\r\nX-Fill: ";

        for (served, size) in [
            (false, BUFFER),
            (true, BUFFER),
            (false, BUFFER + 1),
            (true, BUFFER + 1),
            (false, 4 * BUFFER),
        ] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, BUFFER)));
            let (mut mux, mut client) = h1_mux_with_idle_stream(&pool, STAGED_FRONT_TIMEOUT);
            if served {
                mark_served_once(&mut mux);
            }
            let fill = "f".repeat(size - START.len() - 4);
            let head = format!("{START}{fill}\r\n\r\n");
            if size == BUFFER {
                // Its last byte comes alone: until then one byte of room is
                // left, which is enough.
                let (start, end) = head.split_at(size - 1);
                deliver(&mut mux, Token(0), &mut client, start.as_bytes());
                for _ in 0..200 {
                    serve(&mut mux);
                    if mux.context.streams[0].front.storage.data().len() == start.len() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                // The helper reads an HTTP/1.1 connection as well.
                read_h2_requests(&mut mux, &mut client, end.as_bytes(), 1);
                assert!(!mux.context.streams[0].front.is_error(), "{served}");
                continue;
            }

            deliver(&mut mux, Token(0), &mut client, head.as_bytes());
            let mut received = Vec::new();
            for _ in 0..200 {
                let result = mux.ready(
                    Rc::new(RefCell::new(NoDialSession)),
                    Rc::new(RefCell::new(RemoveOnlyProxy)),
                    &mut SessionMetrics::new(None),
                );
                drain_into(&mut client, &mut received);
                if result != SessionResult::Continue || !received.is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let answer = String::from_utf8_lossy(&received);
            assert!(
                answer.starts_with("HTTP/1.1 413 "),
                "{served} {size}: {answer:?}"
            );
            assert!(
                answer.contains(
                    "Request needed more than 2048 bytes to fit. Parser stopped at phase: Headers."
                ),
                "{served} {size}: {answer:?}"
            );
            assert!(
                mux.context.pending_links.is_empty() && mux.router.backends.is_empty(),
                "{served} {size}: the request went no further"
            );
        }
    }

    /// A request that is not HTTP/1.0 or HTTP/1.1, whose target has no form of RFC
    /// 9112 §3.2, or whose length has two values (§6.3) is answered 400, and no
    /// backend is called for it.
    ///
    /// TO SEE THIS RED: in `process_headers`
    /// (`crates/kawa/src/protocol/h1/parser/mod.rs`), keep the first of two
    /// lengths that disagree, or take a target without a form for a path; or in
    /// `crates/kawa/src/protocol/h1/parser/primitives.rs`, take a `2` for a minor
    /// version (`http_version`), or a request line without a version for one of
    /// HTTP/1.0 (`parse_request_line`).
    #[test]
    fn a_request_that_does_not_parse_is_answered_400_and_calls_no_backend() {
        let lengths = |second: &str| {
            format!(
                "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 3\r\nContent-Length: {second}\r\n\r\nabcd"
            )
        };
        let session = || {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(2, 4, 16384)));
            h1_mux_with_idle_stream(&pool, STAGED_FRONT_TIMEOUT)
        };
        for request in [
            // The whole request of an HTTP/0.9 client.
            "GET /\r\n",
            "GET /\n",
            "GET /index.html\r\n\r\n",
            "GET / HTTP/0.9\r\nHost: a\r\n\r\n",
            "GET / HTTP/1.2\r\nHost: a\r\n\r\n",
            "GET / HTTP/2.0\r\nHost: a\r\n\r\n",
            "GET index.html HTTP/1.1\r\nHost: a\r\n\r\n",
            "GET * HTTP/1.1\r\nHost: a\r\n\r\n",
            &lengths("4"),
            &lengths("03, 4"),
        ] {
            let (mut mux, mut client) = session();
            deliver(&mut mux, Token(0), &mut client, request.as_bytes());
            let mut received = Vec::new();
            for _ in 0..200 {
                let result = mux.ready(
                    Rc::new(RefCell::new(NoDialSession)),
                    Rc::new(RefCell::new(RemoveOnlyProxy)),
                    &mut SessionMetrics::new(None),
                );
                drain_into(&mut client, &mut received);
                if result != SessionResult::Continue || !received.is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let answer = String::from_utf8_lossy(&received);
            assert!(
                answer.starts_with("HTTP/1.1 400 "),
                "{request:?}: {answer:?}"
            );
            assert_ne!(mux.context.streams[0].state, StreamState::Link);
            assert!(
                mux.context.pending_links.is_empty() && mux.router.backends.is_empty(),
                "{request:?}: the request went no further"
            );
        }
        // Without its fault, such a request waits for a backend.
        for request in ["GET / HTTP/1.1\r\nHost: a\r\n\r\n", &lengths("3")] {
            let (mut mux, mut client) = session();
            read_h2_requests(&mut mux, &mut client, request.as_bytes(), 1);
        }
    }

    /// A response whose head does not fit in the buffer ends its request as
    /// soon as the buffer is full, with a 507, which follows the interim
    /// response that the client may have. The connection of the backend, which
    /// holds the rest of that head, is closed, and the request is taken off
    /// its count.
    ///
    /// TO SEE THIS RED: drop the call of `refuse_head_over_buffer` in
    /// `ConnectionH1::handle_read` (`crates/proto/src/protocol/mux/h1.rs`), and
    /// neither ends; or the arm of `end_stream_decision`
    /// (`crates/proto/src/protocol/mux/shared.rs`) that answers 507.
    #[test]
    fn a_response_head_larger_than_the_buffer_ends_its_request_at_once() {
        const BUFFER: usize = 2048;
        const BACKEND: Token = Token(1);
        const EARLY_HINTS: &str = "HTTP/1.1 103 Early Hints\r\n\r\n";
        const START: &str = "HTTP/1.1 200 OK\r\nX-Fill: ";

        for interim in ["", EARLY_HINTS] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, BUFFER)));
            let (mut mux, mut client) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
            let (connection, mut backend_peer) =
                test_backend_connection(&mut mux, Duration::from_secs(30));
            let backend = register_charged_backend_stream(&mut mux, BACKEND, connection);
            // A request received whole and written to the backend.
            mux.context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;
            mux.context.streams[0].front.consumed = true;
            mux.context.streams[0].metrics.mark_request_start();
            mux.frontend.readiness_mut().event = Ready::EMPTY;

            let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
            let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
                Rc::new(RefCell::new(RemoveOnlyProxy));
            let mut metrics = SessionMetrics::new(None);
            let mut received = Vec::new();
            if !interim.is_empty() {
                deliver_to_backend(&mut mux, BACKEND, &mut backend_peer, interim.as_bytes());
                for _ in 0..200 {
                    mux.frontend.readiness_mut().event.insert(Ready::WRITABLE);
                    ready_pass(&mut mux);
                    drain_into(&mut client, &mut received);
                    if received.ends_with(b"\r\n\r\n") {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(received.starts_with(b"HTTP/1.1 103 "), "premise");
            }
            let behind = received.len();
            // The buffer does not keep `HTTP/1.1 `, so it takes a little more.
            let head = format!("{START}{}", "f".repeat(BUFFER));
            deliver_to_backend(&mut mux, BACKEND, &mut backend_peer, head.as_bytes());
            let mut closed = false;
            for _ in 0..200 {
                mux.frontend.readiness_mut().event.insert(Ready::WRITABLE);
                closed =
                    mux.ready(session.clone(), proxy.clone(), &mut metrics) == SessionResult::Close;
                drain_into(&mut client, &mut received);
                if closed {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(closed, "the built-in page closes the client connection");

            let answer = String::from_utf8_lossy(&received[behind..]);
            assert!(
                answer.starts_with("HTTP/1.1 507 "),
                "{interim:?}: {answer:?}"
            );
            assert!(
                answer.contains(
                    "Response needed more than 2048 bytes to fit. Parser stopped at phase: Headers."
                ),
                "{interim:?}: {answer:?}"
            );
            assert!(
                match mux.router.backends.get(&BACKEND) {
                    None => true,
                    Some(Connection::H1(h1)) => matches!(
                        h1.position,
                        Position::Client(_, _, BackendStatus::Disconnecting)
                    ),
                    Some(Connection::H2(_)) => false,
                },
                "a connection that holds the rest of a head takes no other request"
            );
            mux.close(proxy, &mut metrics);
            assert_eq!(backend.borrow().active_requests, 0);
        }
    }

    /// The start of the next head can fill the buffer while a request is served,
    /// when the READABLE interest outlived that request: it came whole before the
    /// `100 Continue` it asked for. Nothing more is read then, and the head is
    /// refused once the response before it has left.
    ///
    /// TO SEE THIS RED: drop the call of `refuse_head_over_buffer` in
    /// `ConnectionH1::handle_write` (`crates/proto/src/protocol/mux/h1.rs`): no
    /// answer comes.
    #[test]
    fn a_head_that_filled_the_buffer_behind_a_request_is_answered_413() {
        const BUFFER: usize = 2048;
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, BUFFER)));
        let (mut mux, mut client) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let Connection::H1(h1) = &mut mux.frontend else {
            unreachable!("the helper builds an H1 frontend")
        };
        h1.stream = Some(0);
        let first = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n";
        let slot = read_h2_requests(&mut mux, &mut client, first, 1)[0];
        let mut back_peer = link_to_new_h1_backend(&mut mux, slot, BACKEND);
        backend_reads_request(&mut mux, &mut back_peer, "/");

        let head = format!("GET / HTTP/1.1\r\nX: {}", "f".repeat(2 * BUFFER));
        deliver(&mut mux, Token(0), &mut client, head.as_bytes());
        for _ in 0..200 {
            mux.frontend
                .readiness_mut()
                .interest
                .insert(Ready::READABLE);
            mux.update_readiness(Token(0), Ready::READABLE);
            serve(&mut mux);
            if mux.context.streams[slot].front.storage.data().len() == BUFFER {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            mux.context.streams[slot].front.storage.data().len(),
            BUFFER,
            "premise: the next head fills the buffer"
        );

        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        deliver(&mut mux, BACKEND, &mut back_peer, response);
        let mut received = Vec::new();
        for _ in 0..200 {
            serve(&mut mux);
            drain_into(&mut client, &mut received);
            if received.len() > response.len() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let received = String::from_utf8_lossy(&received);
        assert!(received.contains("\r\n\r\nokHTTP/1.1 413 "), "{received:?}");
    }

    /// A backend may ask for the body of a request that it has not taken whole,
    /// with a `100 Continue`, and answer it at once. The read that the 100 allowed
    /// has found a buffer full of that request and of the next one, and waits for
    /// room. No write to a backend makes any: the answer does, by ending the
    /// request. The rest of the next one is in the socket, and no event announces
    /// it.
    ///
    /// TO SEE THIS RED: drop the `signal_pending_read` of the keep-alive arm of
    /// `ConnectionH1::handle_write` (`crates/proto/src/protocol/mux/h1.rs`): the
    /// next request is not read before its timeout.
    #[test]
    fn a_request_behind_one_answered_before_its_backend_took_it_is_read() {
        const BUFFER: usize = 2048;
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, BUFFER)));
        let (mut mux, mut client) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let Connection::H1(h1) = &mut mux.frontend else {
            unreachable!("the helper builds an H1 frontend")
        };
        h1.stream = Some(0);
        // The second one fits in no buffer: it is answered without a backend, once
        // enough of it is read.
        let requests = format!(
            "POST / HTTP/1.1\r\nHost: a\r\nExpect: 100-continue\r\nContent-Length: 1000\r\n\r\n{}\
             GET /second HTTP/1.1\r\nHost: a\r\nX: {}\r\n\r\n",
            "b".repeat(1000),
            "f".repeat(2 * BUFFER),
        );
        let slot = read_h2_requests(&mut mux, &mut client, requests.as_bytes(), 1)[0];
        let mut back_peer = link_to_new_h1_backend(&mut mux, slot, BACKEND);
        // The socket of the backend has no room, and never tells of any.
        let backend = mux.router.backends.get_mut(&BACKEND).expect("linked above");
        backend.readiness_mut().event.remove(Ready::WRITABLE);

        // The kernel told of all these bytes at once. It tells of the room to answer.
        mux.update_readiness(Token(0), Ready::READABLE | Ready::WRITABLE);
        let mut received = Vec::new();
        let interim = b"HTTP/1.1 100 Continue\r\n\r\n";
        deliver(&mut mux, BACKEND, &mut back_peer, interim);
        for _ in 0..200 {
            serve(&mut mux);
            drain_into(&mut client, &mut received);
            if received.ends_with(b"\r\n\r\n") {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(received.starts_with(b"HTTP/1.1 100 "), "premise");
        assert!(
            matches!(&mux.frontend, Connection::H1(h1) if h1.parked_on_buffer_pressure),
            "premise: the client waits for room in the buffer of its request"
        );

        let answer = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\n\r\nno";
        deliver(&mut mux, BACKEND, &mut back_peer, answer);
        for _ in 0..200 {
            serve(&mut mux);
            drain_into(&mut client, &mut received);
            if received.windows(4).any(|it| it == b" 413") {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let received = String::from_utf8_lossy(&received);
        assert!(received.contains("\r\n\r\nnoHTTP/1.1 413 "), "{received:?}");
    }

    /// A request that does not parse counts in `http.frontend_parse_errors` when it
    /// waited in the buffer behind another one, as it does when it comes alone. It
    /// was answered 400 without being counted.
    ///
    /// TO SEE THIS RED: drop the increment in `ConnectionH1::handle_write`
    /// (`crates/proto/src/protocol/mux/h1.rs`).
    #[test]
    fn a_pipelined_request_that_does_not_parse_is_counted() {
        const BACKEND: Token = Token(1);
        let refused = || h2::tests::proxy_counter(names::http::FRONTEND_PARSE_ERRORS);
        let before = refused();

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 2048)));
        let (mut mux, mut client) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let Connection::H1(h1) = &mut mux.frontend else {
            unreachable!("the helper builds an H1 frontend")
        };
        h1.stream = Some(0);
        let requests = b"GET / HTTP/1.1\r\nHost: a\r\n\r\nNOT A REQUEST\r\n\r\n";
        let slot = read_h2_requests(&mut mux, &mut client, requests, 1)[0];
        let mut back_peer = link_to_new_h1_backend(&mut mux, slot, BACKEND);
        backend_reads_request(&mut mux, &mut back_peer, "/");
        assert_eq!(
            refused(),
            before,
            "premise: the first request is a good one"
        );

        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        deliver(&mut mux, BACKEND, &mut back_peer, response);
        let mut received = Vec::new();
        for _ in 0..200 {
            serve(&mut mux);
            drain_into(&mut client, &mut received);
            if received.len() > response.len() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let received = String::from_utf8_lossy(&received);
        assert!(received.contains("\r\n\r\nokHTTP/1.1 400 "), "{received:?}");
        assert_eq!(refused(), before + 1);
    }

    /// An HTTP/2 client gets the 507 of a response head that does not fit in the
    /// buffer of its HTTP/1.1 backend, on that stream alone.
    ///
    /// TO SEE THIS RED: drop the call of `refuse_head_over_buffer` in
    /// `ConnectionH1::handle_read` (`crates/proto/src/protocol/mux/h1.rs`): the
    /// stream does not end.
    #[test]
    fn an_h2_client_gets_the_507_of_a_response_head_larger_than_the_buffer() {
        const BUFFER: usize = 16384;
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 16, BUFFER)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/large");
        let slot = read_h2_requests(&mut mux, &mut client, &request, 1)[0];
        let mut back_peer = link_to_new_h1_backend(&mut mux, slot, BACKEND);
        backend_reads_request(&mut mux, &mut back_peer, "/large");

        let head = format!("HTTP/1.1 200 OK\r\nX: {}", "f".repeat(BUFFER));
        deliver(&mut mux, BACKEND, &mut back_peer, head.as_bytes());
        let mut received = Vec::new();
        for _ in 0..2000 {
            mux.update_readiness(BACKEND, Ready::READABLE);
            // The session goes on: a pass that closes it fails here.
            ready_pass(&mut mux);
            drain_into(&mut client, &mut received);
            if h2_stream_ended(&received, 1) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let page = h2_stream_data(&received, 1);
        let page = String::from_utf8_lossy(&page);
        assert!(
            page.contains("Response needed more than 16384 bytes to fit."),
            "{page:?}"
        );
        assert!(
            mux.router.backends.is_empty(),
            "a connection that holds the rest of a head takes no other request"
        );
    }

    /// Invariant 14, on the path of a backend response that does not parse:
    /// `ConnectionH1::handle_read` ends the stream of the backend connection
    /// through the inherent `ConnectionH1::end_stream`, not through
    /// `Connection::end_stream`, which is the only one that records
    /// `StreamsEnded(1)`. The inherent method takes the stream out of the
    /// reverse index, so the dead-backend sweep and the session close count
    /// zero streams on it.
    #[test]
    fn a_backend_response_that_does_not_parse_releases_the_backend_stream_charge() {
        const MALFORMED: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\n";

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let backend_token = Token(1);
        let (connection, mut backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        let backend = register_charged_backend_stream(&mut mux, backend_token, connection);
        // A request received whole and written to the backend: the error is
        // answered 502 (`end_stream_decision`), not retried on another dial.
        mux.context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;
        mux.context.streams[0].front.consumed = true;
        mux.frontend.readiness_mut().event = Ready::EMPTY;
        deliver_to_backend(&mut mux, backend_token, &mut backend_peer, MALFORMED);

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        // The sweep that retires the backend runs on an inner iteration of
        // the pass, or on the next pass.
        for _ in 0..3 {
            if mux.ready(session.clone(), proxy.clone(), &mut metrics) == SessionResult::Close
                || !mux.router.backends.contains_key(&backend_token)
            {
                break;
            }
        }
        // Premise: the parse error ran, so the client was answered 502.
        let mut answer = [0u8; 12];
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut received = 0;
        while received < answer.len() && Instant::now() < deadline {
            match std::io::Read::read(&mut frontend_peer, &mut answer[received..]) {
                Ok(0) => break,
                Ok(n) => received += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("the client socket must be readable: {e}"),
            }
        }
        assert_eq!(
            &answer[..received],
            b"HTTP/1.1 502",
            "premise: a backend response that does not parse is answered 502"
        );

        mux.close(proxy, &mut metrics);
        assert_eq!(
            backend.borrow().active_requests,
            0,
            "the request's StreamsStarted charge must be paid back by a StreamsEnded \
             once the backend is gone and the session is closed"
        );
    }

    /// The release the two tests above demand is exactly one: `active_requests`
    /// saturates at zero, so a stream paid back twice reads as zero there. A
    /// second stream, another session's, is charged to the same backend here,
    /// and it is the one that would be paid for.
    ///
    /// The backend answered `Connection: close`, so the frontend closes after
    /// the response and the backend connection is disconnected at the same
    /// time, which is the shape where both the stream end and the connection
    /// close are counted.
    #[test]
    fn a_closing_h1_frontend_and_its_closing_backend_pay_the_stream_charge_once() {
        const RESPONSE: &[u8] =
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 5\r\n\r\nhello";

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let backend_token = Token(1);
        let (connection, mut backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        let backend = register_charged_backend_stream(&mut mux, backend_token, connection);
        backend.borrow_mut().active_requests += 1;
        mux.context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;
        mux.frontend.readiness_mut().event = Ready::EMPTY;
        deliver_to_backend(&mut mux, backend_token, &mut backend_peer, RESPONSE);

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        let result = mux.ready(session, proxy.clone(), &mut metrics);
        let (forwarded, _) = drain_peer(&mut frontend_peer, b"hello");
        assert!(
            forwarded.ends_with(b"hello"),
            "premise: the response must reach the client, got {:?}",
            String::from_utf8_lossy(&forwarded)
        );
        assert_eq!(
            result,
            SessionResult::Close,
            "premise: the backend's Connection: close ends the frontend"
        );

        mux.close(proxy, &mut metrics);
        assert_eq!(
            backend.borrow().active_requests,
            1,
            "the stream is paid back once: the other session's charge stays"
        );
    }

    /// Same strict balance as above for a backend response that does not
    /// parse: `ConnectionH1::handle_read` releases the stream, and neither the
    /// dead-backend sweep nor the session close may release it again.
    #[test]
    fn a_backend_response_that_does_not_parse_pays_the_stream_charge_once() {
        const MALFORMED: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\n";

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        let backend_token = Token(1);
        let (connection, mut backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        let backend = register_charged_backend_stream(&mut mux, backend_token, connection);
        backend.borrow_mut().active_requests += 1;
        mux.context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;
        mux.context.streams[0].front.consumed = true;
        mux.frontend.readiness_mut().event = Ready::EMPTY;
        deliver_to_backend(&mut mux, backend_token, &mut backend_peer, MALFORMED);

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        for _ in 0..3 {
            if mux.ready(session.clone(), proxy.clone(), &mut metrics) == SessionResult::Close
                || !mux.router.backends.contains_key(&backend_token)
            {
                break;
            }
        }
        // The sweep retired the backend or the pass closed the session: the
        // stream's release has been recorded, the other session's charge is
        // untouched.
        mux.apply_backend_deltas();
        assert_eq!(
            backend.borrow().active_requests,
            1,
            "the stream is paid back once: the other session's charge stays"
        );

        mux.close(proxy, &mut metrics);
        assert_eq!(
            backend.borrow().active_requests,
            1,
            "the session close must not pay the stream back a second time"
        );
    }

    // ── a backend that closed with its response still buffered ─────────

    /// Drive one H1 exchange whose backend wrote its whole response and
    /// closed before a slow client read it, and return the number of body
    /// bytes the client received, the body length, the `SessionResult` of
    /// the first `Mux::ready` pass, and how many times the exchange reached
    /// the loop limit (`LOOP_LIMIT_HITS`).
    ///
    /// The backend's last bytes and its FIN wait in the kernel while the
    /// stream's response buffer is full and the client's socket would block:
    /// the dead-backend check keeps the backend for its buffered bytes, and
    /// nothing in the pass can progress until the client reads. With
    /// `client_half_closed`, the client also shut its write side after its
    /// request, as `test_plain_client_half_close_after_request_receives_large_response`
    /// does.
    fn slow_client_after_backend_close(
        client_half_closed: bool,
    ) -> (usize, usize, SessionResult, u32) {
        use std::io::{Read, Write};

        const BODY: usize = 160 * 1024;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {BODY}\r\n\r\n");
        let length = head.len() + BODY;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        // A slow client: small buffers on both ends of the frontend, so its
        // socket would block long before the response is out.
        socket2::SockRef::from(&frontend_peer)
            .set_recv_buffer_size(16 * 1024)
            .expect("the client receive buffer must be settable");
        socket2::SockRef::from(mux.frontend.socket())
            .set_send_buffer_size(4096)
            .expect("the frontend send buffer must be settable");

        let backend_token = Token(1);
        let (mut connection, mut backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        // Room in the kernel for the whole response, so the backend can
        // write all of it and close before sozu reads it.
        socket2::SockRef::from(connection.socket())
            .set_recv_buffer_size(1 << 20)
            .expect("the backend receive buffer must be settable");
        socket2::SockRef::from(&backend_peer)
            .set_send_buffer_size(1 << 20)
            .expect("the backend peer send buffer must be settable");
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        h1.stream = Some(0);
        if let Position::Client(_, _, status) = &mut h1.position {
            *status = BackendStatus::Connected;
        }
        h1.readiness.interest = Ready::READABLE | Ready::HUP | Ready::ERROR;
        h1.readiness.event = Ready::READABLE | Ready::HUP;
        mux.router.backends.insert(backend_token, connection);
        mux.context.link_stream(0, backend_token);
        // The request was received whole and forwarded.
        mux.context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;
        mux.frontend.readiness_mut().event = if client_half_closed {
            Ready::HUP
        } else {
            Ready::EMPTY
        };

        let mut response = head.into_bytes();
        response.resize(length, b'b');
        let mut written = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while written < response.len() {
            match backend_peer.write(&response[written..]) {
                Ok(size) => written += size,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "premise: the kernel must hold the whole response, wrote {written}"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("the backend peer failed to write: {e}"),
            }
        }
        backend_peer
            .shutdown(std::net::Shutdown::Write)
            .expect("the backend peer must send its FIN");
        std::thread::sleep(Duration::from_millis(20));

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);

        LOOP_LIMIT_HITS.with(|hits| hits.set(0));
        let first = mux.ready(session.clone(), proxy.clone(), &mut metrics);
        let mut result = first;
        let mut received = Vec::new();
        let mut chunk = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(10);
        // sozu adds its own response headers: the body is what follows the
        // head the client received.
        let body_received = |received: &[u8]| {
            received
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map_or(0, |end| received.len() - end - 4)
        };
        loop {
            // The client reads what it can, then the poller reports the
            // frontend writable again, as epoll does once the client drains.
            loop {
                match frontend_peer.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(size) => received.extend_from_slice(&chunk[..size]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => panic!("the client failed to read: {e}"),
                }
            }
            if body_received(&received) >= BODY
                || result == SessionResult::Close
                || Instant::now() >= deadline
            {
                break;
            }
            mux.update_readiness(Token(0), Ready::WRITABLE);
            result = mux.ready(session.clone(), proxy.clone(), &mut metrics);
        }
        if body_received(&received) < BODY {
            // Whatever the last pass queued in the kernel reaches the client.
            let (rest, _) = drain_peer(&mut frontend_peer, &[]);
            received.extend_from_slice(&rest);
        }
        let hits = LOOP_LIMIT_HITS.with(|hits| hits.get());
        assert!(
            mux.context.client_bytes_out >= received.len(),
            "every byte the client received was counted as written to it: {} < {}",
            mux.context.client_bytes_out,
            received.len()
        );
        (body_received(&received), BODY, first, hits)
    }

    /// A slow client downloading a response whose backend has already
    /// written all of it and closed must receive the whole response.
    ///
    /// The kept backend's HUP stays in its `filter_interest()`, which is
    /// never empty while HUP is in its interest: the inner loop of
    /// `Mux::ready_inner` used to count that HUP as work, spin to
    /// `MAX_LOOP_ITERATIONS` with nothing to progress, and close the session
    /// with the end of the body still in the stream's buffer.
    ///
    /// TO SEE THIS RED: make `Connection::has_loop_work` return
    /// `!readiness.filter_interest().is_empty()` again. The first pass then
    /// runs to `MAX_LOOP_ITERATIONS`. With `Mux::wait_for_client_at_loop_limit`
    /// also back to checking `frontend.has_pending_write()` alone, that pass
    /// returns `SessionResult::Close` and the client is short of bytes.
    #[test]
    fn a_slow_client_receives_the_whole_response_of_a_backend_that_closed() {
        let (received, expected, first, hits) = slow_client_after_backend_close(false);
        assert_eq!(
            hits, 0,
            "every pass must stop once nothing can progress, not at the loop limit"
        );
        assert_ne!(
            first,
            SessionResult::Close,
            "the first pass must wait for the client, not close"
        );
        assert_eq!(received, expected, "the client must receive the whole body");
    }

    /// How many bytes of a response an HTTP/2 client that reads slowly gets, and
    /// whether the response ended. Its HTTP/1.1 backend has sent all of it, and
    /// closed behind it if `closed`. If `drained`, the session is asked to stop
    /// before each pass, as at every turn of a worker that stops: that writes to
    /// the client too.
    fn slow_h2_client_of_an_h1_backend(closed: bool, drained: bool) -> (usize, bool) {
        /// SETTINGS_INITIAL_WINDOW_SIZE = 1 MiB, then a WINDOW_UPDATE of 1 MiB for
        /// the connection: only the socket holds this client back.
        const WIDE_WINDOWS: [u8; 28] = [
            0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 0, 16, 0, 0, // SETTINGS
            0, 0, 4, 8, 0, 0, 0, 0, 0, 0, 16, 0, 0, // WINDOW_UPDATE
        ];
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        socket2::SockRef::from(&client)
            .set_recv_buffer_size(16 * 1024)
            .expect("the client receive buffer must be settable");
        socket2::SockRef::from(mux.frontend.socket())
            .set_send_buffer_size(4096)
            .expect("the frontend send buffer must be settable");
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/large");
        let frames = [&WIDE_WINDOWS[..], &request[..]].concat();
        let slots = read_h2_requests(&mut mux, &mut client, &frames, 1);

        // Room in the kernel for the whole response, so the backend can write
        // all of it and close before sozu reads it.
        let mut backend = link_to_new_h1_backend(&mut mux, slots[0], BACKEND);
        let connection = mux.router.backends.get(&BACKEND).expect("linked above");
        socket2::SockRef::from(connection.socket())
            .set_recv_buffer_size(1 << 20)
            .expect("the backend receive buffer must be settable");
        socket2::SockRef::from(&backend)
            .set_send_buffer_size(1 << 20)
            .expect("the backend peer send buffer must be settable");
        backend_reads_request(&mut mux, &mut backend, "/large");
        let mut response =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {SLOW_BODY}\r\n\r\n").into_bytes();
        response.resize(response.len() + SLOW_BODY, b'r');
        deliver_to_backend(&mut mux, BACKEND, &mut backend, &response);
        if closed {
            backend
                .shutdown(std::net::Shutdown::Write)
                .expect("the backend peer must send its FIN");
            std::thread::sleep(Duration::from_millis(20));
            let connection = mux.router.backends.get_mut(&BACKEND).expect("linked above");
            connection.readiness_mut().event.insert(Ready::HUP);
        }
        ready_pass(&mut mux);
        assert!(
            matches!(mux.router.backends.get(&BACKEND), Some(Connection::H1(h1))
                if h1.parked_on_buffer_pressure),
            "premise: the backend waits for room in the buffer of the response"
        );

        let mut received = Vec::new();
        let mut last_read = Instant::now();
        while !h2_stream_ended(&received, 1) && last_read.elapsed() < Duration::from_secs(1) {
            let before = received.len();
            drain_into(&mut client, &mut received);
            std::thread::sleep(Duration::from_millis(1));
            if drained {
                assert!(
                    !mux.shutting_down(),
                    "a response in flight keeps the session"
                );
            }
            // The kernel announces the room that the client just made, whoever
            // has filled it since.
            mux.frontend.readiness_mut().event.insert(Ready::WRITABLE);
            ready_pass(&mut mux);
            drain_into(&mut client, &mut received);
            if received.len() > before {
                last_read = Instant::now();
            }
        }
        (
            h2_stream_data(&received, 1).len(),
            h2_stream_ended(&received, 1),
        )
    }

    /// The body that [`slow_h2_client_of_an_h1_backend`] waits for: ten times what
    /// the buffer of a response holds.
    const SLOW_BODY: usize = 160 * 1024;

    /// A drain writes to the client between two passes, and leaves room to a
    /// backend that waits for it. The backend must read on. The client got what
    /// the buffer held then, and nothing more, or the end of the stream if the
    /// backend had closed.
    ///
    /// TO SEE THIS RED: remove the `resume_backends` at the start of
    /// `Mux::ready_inner`.
    #[test]
    fn a_backend_reads_on_behind_what_a_drain_wrote() {
        for closed in [false, true] {
            for drained in [false, true] {
                assert_eq!(
                    slow_h2_client_of_an_h1_backend(closed, drained),
                    (SLOW_BODY, true),
                    "closed={closed} drained={drained}"
                );
            }
        }
    }

    /// An HTTP/2 backend that has sent a response in fourteen DATA frames to a
    /// client whose window is closed: the first ones fill the buffer of the
    /// response, and the next one waits in the socket. If `closed`, a GOAWAY and
    /// the end of the connection come behind them.
    fn h2_backend_parked_behind_a_closed_window(
        pool: &Rc<RefCell<Pool>>,
        closed: bool,
    ) -> (
        Mux<mio::net::TcpStream, test_support::TestListener>,
        std::net::TcpStream,
        std::net::TcpStream,
    ) {
        use std::io::Write;

        /// SETTINGS_INITIAL_WINDOW_SIZE = 0.
        const NO_WINDOW: [u8; 15] = [0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0];
        /// GOAWAY, NO_ERROR, last stream 1.
        const GOODBYE: [u8; 17] = [0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];

        let (mut mux, mut client) = h2_mux_past_preface(pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/large");
        let frames = [&NO_WINDOW[..], &request[..]].concat();
        let slots = read_h2_requests(&mut mux, &mut client, &frames, 1);
        let mut backend = link_to_new_h2_backend(&mut mux, pool, slots[0], PARKED_BACKEND);
        let asked = serve_until(&mut mux, &mut backend, |wire| {
            h2_frames(wire).iter().any(|&(kind, ..)| kind == 1)
        });
        assert!(
            h2_frames(&asked).iter().any(|&(kind, ..)| kind == 1),
            "premise: the backend has the request"
        );

        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let block = encoder.encode([(&b":status"[..], &b"200"[..])]);
        let mut response = (block.len() as u32).to_be_bytes()[1..].to_vec();
        response.extend([1, parser::FLAG_END_HEADERS, 0, 0, 0, 1]);
        response.extend_from_slice(&block);
        for frame in 1..=PARKED_FRAMES {
            let flags = if frame == PARKED_FRAMES {
                parser::FLAG_END_STREAM
            } else {
                0
            };
            response.extend_from_slice(&(PARKED_FRAME as u32).to_be_bytes()[1..]);
            response.extend([0, flags, 0, 0, 0, 1]);
            response.resize(response.len() + PARKED_FRAME, b'r');
        }
        let mut event = Ready::READABLE;
        if closed {
            response.extend_from_slice(&GOODBYE);
            event.insert(Ready::HUP);
        }
        backend
            .write_all(&response)
            .expect("the backend must be able to answer");
        if closed {
            backend
                .shutdown(std::net::Shutdown::Write)
                .expect("the backend peer must send its FIN");
        }
        std::thread::sleep(Duration::from_millis(20));
        let connection = mux.router.backends.get_mut(&PARKED_BACKEND);
        let connection = connection.expect("linked above");
        connection.readiness_mut().event.insert(event);
        ready_pass(&mut mux);
        (mux, client, backend)
    }

    const PARKED_BACKEND: Token = Token(1);
    const PARKED_FRAME: usize = 4096;
    const PARKED_FRAMES: usize = 14;

    /// An HTTP/2 backend that closed is kept for the frames that wait for room in
    /// the buffer of a response, as an HTTP/1.1 one is. The client got the head of
    /// the response, then a reset, and none of its body.
    ///
    /// TO SEE THIS RED: answer `false` for an HTTP/2 connection in
    /// `Connection::has_buffer_pressure`.
    #[test]
    fn an_h2_backend_that_closed_is_kept_for_the_frames_that_wait_for_room() {
        use std::io::Write;

        const BODY: usize = PARKED_FRAMES * PARKED_FRAME;

        for closed in [false, true] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(8, 16, 16384)));
            let (mut mux, mut client, _backend) =
                h2_backend_parked_behind_a_closed_window(&pool, closed);
            assert!(
                mux.router.backends.contains_key(&PARKED_BACKEND),
                "closed={closed}: the backend still owes most of its response"
            );

            let mut window = vec![0, 0, 4, 8, 0, 0, 0, 0, 1];
            window.extend((BODY as u32).to_be_bytes());
            client
                .write_all(&window)
                .expect("the client must be able to open its window");
            let received = serve_until(&mut mux, &mut client, |wire| h2_stream_ended(wire, 1));
            assert_eq!(
                h2_stream_data(&received, 1).len(),
                BODY,
                "closed={closed}: the client must get the whole response"
            );
            assert!(
                h2_reset_codes(&received, 1).is_empty(),
                "closed={closed}: nothing is wrong with it"
            );
            assert_eq!(
                mux.router.backends.contains_key(&PARKED_BACKEND),
                !closed,
                "closed={closed}: a backend that closed leaves once it is read"
            );
        }
    }

    /// Only what a connection can still read keeps it: one that sozu drops itself
    /// is closed at once, whatever its peer had sent.
    ///
    /// TO SEE THIS RED: drop the check of the READABLE event for an HTTP/2
    /// connection in `Connection::has_buffer_pressure`.
    #[test]
    fn an_h2_backend_that_sozu_drops_does_not_wait_for_room() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(8, 16, 16384)));
        let (mut mux, _client, _backend) = h2_backend_parked_behind_a_closed_window(&pool, false);
        let connection = mux.router.backends.get_mut(&PARKED_BACKEND);
        connection.expect("still open").force_disconnect();

        ready_pass(&mut mux);

        assert!(
            mux.router.backends.is_empty(),
            "nothing is left to wait for on a connection that sozu dropped"
        );
    }

    /// The loop budget yields only on real progress: at least one stream byte
    /// per budgeted iteration. A spin that trickled a few bytes, which an
    /// unconditional "any byte moved" rule would let yield forever, is left
    /// to the spin path (sozu-proxy/sozu#1906 hardening).
    #[test]
    fn only_a_byte_per_budgeted_iteration_counts_as_progress_at_the_loop_budget() {
        let budget = MAX_LOOP_ITERATIONS as usize;
        assert!(!progressed_through_loop_budget(100, 100), "nothing moved");
        assert!(
            !progressed_through_loop_budget(100, 101),
            "one byte is a trickle"
        );
        assert!(!progressed_through_loop_budget(0, budget - 1));
        assert!(progressed_through_loop_budget(0, budget));
        assert!(progressed_through_loop_budget(0, 512 * budget));
        // `Context::stream_bytes_out` wraps.
        assert!(progressed_through_loop_budget(usize::MAX - 10, budget));
        assert!(!progressed_through_loop_budget(usize::MAX, 3));
    }

    /// A transfer that forwards bytes on every iteration of the inner loop of
    /// `Mux::ready_inner` is not closed at `MAX_LOOP_ITERATIONS`: the pass
    /// yields to the event loop with its readiness intact, and the next pass,
    /// run with no new event, carries on (sozu-proxy/sozu#1906).
    ///
    /// Both peers keep up: the kernel already holds the backend's whole
    /// response, and the client reads everything it is sent. Each iteration
    /// reads one 512-byte buffer from the backend and writes it to the
    /// client, so the response needs more iterations than the budget before
    /// any socket answers `WouldBlock`. In production the same pass needs
    /// both peers to keep up for about 160 MiB with 16 KiB buffers: a fast
    /// backend and a fast client were cut at a random offset, with a clean
    /// close and, on 2.2.1, no log at the default level.
    ///
    /// The passes after the first are driven exactly as
    /// `Worker::resume_yielded_sessions` drives them: `ready` again, with no
    /// `update_readiness` call. Re-arming the readiness by hand would hide a
    /// pass that yields with an event consumed, which edge-triggered epoll
    /// would never deliver again.
    ///
    /// TO SEE THIS RED: make the yield arm of the loop budget in
    /// `Mux::ready_inner` `return SessionResult::Close` instead. The first
    /// pass then closes the session with the body unsent.
    #[test]
    fn a_transfer_progressing_at_the_loop_limit_yields_and_resumes_without_a_new_event() {
        use std::io::{Read, Write};

        const BUFFER: usize = 512;
        const BODY: usize = (MAX_LOOP_ITERATIONS as usize + 1000) * BUFFER;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {BODY}\r\n\r\n");
        let length = head.len() + BODY;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, BUFFER)));
        let (mut mux, mut frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        // Room for the whole response between sozu and the client.
        socket2::SockRef::from(&frontend_peer)
            .set_recv_buffer_size(4 << 20)
            .expect("the client receive buffer must be settable");
        socket2::SockRef::from(mux.frontend.socket())
            .set_send_buffer_size(4 << 20)
            .expect("the frontend send buffer must be settable");

        let backend_token = Token(1);
        let (mut connection, mut backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        socket2::SockRef::from(connection.socket())
            .set_recv_buffer_size(4 << 20)
            .expect("the backend receive buffer must be settable");
        socket2::SockRef::from(&backend_peer)
            .set_send_buffer_size(4 << 20)
            .expect("the backend peer send buffer must be settable");
        let Connection::H1(h1) = &mut connection else {
            unreachable!("new_h1_client builds an H1 connection")
        };
        h1.stream = Some(0);
        if let Position::Client(_, _, status) = &mut h1.position {
            *status = BackendStatus::Connected;
        }
        h1.readiness.interest = Ready::READABLE | Ready::HUP | Ready::ERROR;
        h1.readiness.event = Ready::READABLE;
        mux.router.backends.insert(backend_token, connection);
        mux.context.link_stream(0, backend_token);
        mux.context.streams[0].front.parsing_phase = kawa::ParsingPhase::Terminated;

        // The backend writes its whole response and keeps its connection
        // open, as a keep-alive backend does.
        let mut response = head.into_bytes();
        response.resize(length, b'b');
        let mut written = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while written < response.len() {
            match backend_peer.write(&response[written..]) {
                Ok(size) => written += size,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "premise: the kernel must hold the whole response, wrote {written}"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("the backend peer failed to write: {e}"),
            }
        }
        std::thread::sleep(Duration::from_millis(20));

        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(NoDialSession));
        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);

        LOOP_LIMIT_HITS.with(|hits| hits.set(0));
        let first = mux.ready(session.clone(), proxy.clone(), &mut metrics);
        assert_ne!(
            first,
            SessionResult::Close,
            "the transfer must not be closed while it progresses"
        );
        assert!(
            mux.take_loop_budget_yield(),
            "the first pass must yield at the budget: it forwarded {} of {length} bytes",
            mux.context.stream_bytes_out
        );
        assert!(
            mux.context.stream_bytes_out < length,
            "premise: the budget must stop the first pass before the end of the response"
        );

        let mut result = first;
        let mut passes = 1;
        let mut received = Vec::new();
        let mut chunk = vec![0u8; 1 << 16];
        let body_received = |received: &[u8]| {
            received
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map_or(0, |end| received.len() - end - 4)
        };
        let mut yielded = true;
        loop {
            loop {
                match frontend_peer.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(size) => received.extend_from_slice(&chunk[..size]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => panic!("the client failed to read: {e}"),
                }
            }
            if body_received(&received) >= BODY || result == SessionResult::Close || !yielded {
                break;
            }
            assert!(passes < 10, "the transfer must end in a few passes");
            // What `Worker::resume_yielded_sessions` does: no new event.
            result = mux.ready(session.clone(), proxy.clone(), &mut metrics);
            yielded = mux.take_loop_budget_yield();
            passes += 1;
        }
        assert!(passes >= 2, "the body must have needed a resumed pass");
        assert_eq!(
            LOOP_LIMIT_HITS.with(|hits| hits.get()),
            0,
            "a progressing pass must yield, never take the infinite-loop path"
        );
        assert_ne!(
            result,
            SessionResult::Close,
            "no pass may close the transfer"
        );
        assert_eq!(
            body_received(&received),
            BODY,
            "the resumed passes must deliver the whole body with no new event"
        );
        assert!(
            mux.context.stream_bytes_out >= received.len(),
            "every byte the client received was counted as forwarded: {} < {}",
            mux.context.stream_bytes_out,
            received.len()
        );
    }

    /// The client opens stream 1 with an upload whose body does not come, and
    /// receives the whole response of a backend that does not wait for it.
    /// `backend_closes` tells whether that backend closes its connection
    /// behind the response, which leaves the stream `Unlinked`, or keeps it.
    /// Answers the HPACK encoder of the client and the backend's end of its
    /// connection.
    fn answered_upload(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        client: &mut std::net::TcpStream,
        backend_closes: bool,
    ) -> (crate::protocol::mux::hpack::Encoder, std::net::TcpStream) {
        const BACKEND: Token = Token(1);
        const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        const LAST_RESPONSE: &[u8] =
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

        // A request whose body is still to come: END_HEADERS alone.
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut upload = h2_get_frame(&mut encoder, 1, b"/upload");
        upload[4] = parser::FLAG_END_HEADERS;
        let slots = read_h2_requests(mux, client, &upload, 1);
        let mut backend = link_to_new_h1_backend(mux, slots[0], BACKEND);
        backend_reads_request(mux, &mut backend, "/upload");
        let response = if backend_closes {
            LAST_RESPONSE
        } else {
            RESPONSE
        };
        deliver_to_backend(mux, BACKEND, &mut backend, response);
        if backend_closes {
            backend
                .shutdown(std::net::Shutdown::Both)
                .expect("the backend must be able to close");
        }
        let mut received = Vec::new();
        for _ in 0..2000 {
            if let Some(connection) = mux.router.backends.get_mut(&BACKEND)
                && backend_closes
            {
                connection
                    .readiness_mut()
                    .event
                    .insert(Ready::READABLE | Ready::HUP);
            }
            mux.frontend.readiness_mut().event.insert(Ready::WRITABLE);
            ready_pass(mux);
            drain_into(client, &mut received);
            if h2_stream_ended(&received, 1)
                && mux.router.backends.contains_key(&BACKEND) != backend_closes
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            h2_stream_data(&received, 1),
            b"ok",
            "premise: the client has its whole response"
        );
        let state = mux.context.streams[slots[0]].state;
        let expected = if backend_closes {
            StreamState::Unlinked
        } else {
            StreamState::Linked(BACKEND)
        };
        assert_eq!(state, expected, "premise: the request is still open");
        (encoder, backend)
    }

    /// The error codes of the RST_STREAM frames `wire` carries on `stream_id`.
    fn h2_reset_codes(wire: &[u8], stream_id: u32) -> Vec<u32> {
        h2_frames(wire)
            .iter()
            .filter(|&&(kind, _, id, _)| kind == 3 && id == stream_id)
            .map(|&(_, _, _, code)| u32::from_be_bytes(code.try_into().expect("a code")))
            .collect()
    }

    /// A drain does not wait for the rest of an upload that is answered. It
    /// tells the client so with RST_STREAM(NO_ERROR), as RFC 9113 §8.1 has it
    /// behind a complete response, then ends the connection as any other
    /// drain. What the client had sent before it read that is ignored.
    ///
    /// Sōzu used to retire the stream without a word. The next DATA of the
    /// client was refused with RST_STREAM(STREAM_CLOSED), which a client
    /// reports as an error, for a request it has the response to; or the
    /// session closed at once, under the upload, when nothing else held it.
    ///
    /// TO SEE THIS RED: in `Mux::shutting_down_inner`, set
    /// `front_received_end_of_stream` on such a stream in place of the call of
    /// `Connection::refuse_the_rest_of_answered_requests`, or drop the
    /// `has_pending_control_write` clause.
    #[test]
    fn a_drain_refuses_the_rest_of_an_answered_upload_without_error() {
        use std::io::Write;

        const OTHER: Token = Token(2);
        const NO_BODY: &[u8] = b"HTTP/1.1 204 No Content\r\n\r\n";

        for (backend_closes, other_in_flight) in
            [(false, true), (true, true), (false, false), (true, false)]
        {
            let case = format!("backend_closes={backend_closes} other={other_in_flight}");
            let pool = Rc::new(RefCell::new(Pool::with_capacity(6, 12, 16384)));
            let (mut mux, mut client) = h2_mux_past_preface(&pool);
            let (mut encoder, _backend) = answered_upload(&mut mux, &mut client, backend_closes);
            let mut other = other_in_flight.then(|| {
                let request = h2_get_frame(&mut encoder, 3, b"/other");
                let slots = read_h2_requests(&mut mux, &mut client, &request, 1);
                let mut other = link_to_new_h1_backend(&mut mux, slots[0], OTHER);
                backend_reads_request(&mut mux, &mut other, "/other");
                other
            });

            assert!(
                !mux.shutting_down(),
                "{case}: the client was told nothing yet"
            );
            let last_stream = if other_in_flight { 3u32 } else { 1 };
            // The final GOAWAY names the last stream: the drain is over.
            let ended = |received: &[u8]| {
                h2_frames(received).iter().any(|&(kind, _, _, payload)| {
                    kind == 7 && payload.starts_with(&last_stream.to_be_bytes())
                })
            };
            let mut received = Vec::new();
            let mut stopped = false;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !stopped && !ended(&received) {
                assert!(
                    Instant::now() < deadline,
                    "{case}: the drain must end, got {:?}",
                    h2_frames(&received)
                );
                // The client goes on with its upload.
                let _ = client.write(&[0, 0, 1, 0, 0, 0, 0, 0, 1, b'u']);
                std::thread::sleep(Duration::from_millis(1));
                mux.frontend.readiness_mut().event.insert(Ready::READABLE);
                let (result, _) = counted_ready_pass(&mut mux);
                stopped = result == SessionResult::Close || mux.shutting_down();
                drain_into(&mut client, &mut received);
                if !h2_reset_codes(&received, 1).is_empty()
                    && let Some(mut other) = other.take()
                {
                    deliver_to_backend(&mut mux, OTHER, &mut other, NO_BODY);
                }
            }
            assert_eq!(
                h2_reset_codes(&received, 1),
                [H2Error::NoError as u32],
                "{case}: the client keeps the rest of its request, without error: {:?}",
                h2_frames(&received)
            );
            assert_eq!(
                h2_stream_ended(&received, 3),
                other_in_flight,
                "{case}: the other request has its response: {:?}",
                h2_frames(&received)
            );
            assert!(
                ended(&received),
                "{case}: the drain ends with the final GOAWAY: {:?}",
                h2_frames(&received)
            );
        }
    }

    /// The reaper of idle streams resets an answered request that its client
    /// never ends with NO_ERROR (RFC 9113 §8.1): the client has its whole
    /// response. CANCEL would report an error for it.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::cancel_timed_out_streams`, let
    /// `answered` be `false`.
    #[test]
    fn an_idle_answered_request_is_reset_without_error() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        let (_encoder, _backend) = answered_upload(&mut mux, &mut client, true);

        mux.context.now = Instant::now() + 2 * STAGED_FRONT_TIMEOUT;
        let Connection::H2(h2) = &mut mux.frontend else {
            unreachable!("the frontend speaks HTTP/2")
        };
        h2.cancel_timed_out_streams(&mut mux.context, &mut EndpointClient(&mut mux.router));
        assert!(
            h2.core.has_pending_control_write(),
            "premise: the stream was idle for too long"
        );
        ready_pass(&mut mux);

        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while h2_reset_codes(&received, 1).is_empty() {
            assert!(
                Instant::now() < deadline,
                "the client must receive the reset of stream 1"
            );
            drain_into(&mut client, &mut received);
        }
        assert_eq!(h2_reset_codes(&received, 1), [H2Error::NoError as u32]);
    }

    /// The last answer that a half-closed client waits for can come from a
    /// timeout, outside of `Mux::ready`. The session has nothing more to do then,
    /// and no event of a socket will say so: the timeout asks for the pass that
    /// closes. The session used to keep its place until its frontend timeout.
    /// The backend speaks HTTP/2 here: the connection of an HTTP/1.1 one ends
    /// with the request, which asks for a pass as well.
    ///
    /// TO SEE THIS RED: in `Mux::needs_ready_pass`, drop the clause on
    /// `frontend_exchange_in_flight`.
    #[test]
    fn a_timeout_that_answers_a_half_closed_client_asks_for_the_pass_that_closes() {
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/mute");
        let slots = read_h2_requests(&mut mux, &mut client, &request, 1);
        let _backend = link_to_new_h2_backend(&mut mux, &pool, slots[0], BACKEND);
        half_close(&mut mux, &client);
        assert_eq!(
            counted_ready_pass(&mut mux),
            (SessionResult::Continue, 0),
            "premise: the backend may still answer"
        );
        assert!(!mux.needs_ready_pass(), "the backend will wake the session");

        let Some(Connection::H2(h2)) = mux.router.backends.get_mut(&BACKEND) else {
            unreachable!("the backend speaks HTTP/2")
        };
        h2.core.timeout_deadline = Some(Instant::now() - Duration::from_millis(1));
        mux.reschedule();
        let result = mux.timeout(BACKEND, &mut SessionMetrics::new(None));
        assert_eq!(result, StateResult::Continue, "a 504 answers the request");
        assert!(mux.needs_ready_pass(), "nothing else will wake the session");
        assert_eq!(counted_ready_pass(&mut mux), (SessionResult::Close, 0));

        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !h2_stream_ended(&received, 1) {
            assert!(
                Instant::now() < deadline,
                "the client must have its answer, got {:?}",
                h2_frames(&received)
            );
            drain_into(&mut client, &mut received);
        }
    }

    /// epoll says READABLE with every edge of a socket whose peer ended its
    /// stream, such as the room that a slow client makes when it reads. Nothing
    /// is left to read behind that end, and nothing will open a window: the
    /// session closes once the client took the last of what it can be sent, here
    /// the answer to a PING. It used to stay until its frontend timeout.
    ///
    /// TO SEE THIS RED: in `Connection::has_unread_input` or in
    /// `ConnectionH2::holds_stream_output`, go by the READABLE event alone in
    /// place of `input_ended`.
    #[test]
    fn an_edge_behind_the_end_of_a_client_brings_no_input() {
        use std::io::Write;

        /// SETTINGS_INITIAL_WINDOW_SIZE = 0.
        const NO_WINDOW: [u8; 15] = [0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0];

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_over_a_metered_socket(&pool, false);
        let pass = |mux: &mut Mux<MeteredSocket, test_support::TestListener>, event| {
            mux.update_readiness(Token(0), event);
            mux.ready(
                Rc::new(RefCell::new(NoDialSession)),
                Rc::new(RefCell::new(RemoveOnlyProxy)),
                &mut SessionMetrics::new(None),
            )
        };
        let wait = |premise: &str, reached: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !reached() {
                assert!(Instant::now() < deadline, "premise: {premise}");
                std::thread::yield_now();
            }
        };

        // A page of Sōzu waits behind the closed window of the client.
        let request = h2_get_frame(&mut crate::protocol::mux::hpack::Encoder::new(), 1, b"/");
        client
            .write_all(&[&NO_WINDOW[..], &request[..]].concat())
            .expect("the client must send");
        wait("sozu reads the request", &mut || {
            mux.frontend.readiness_mut().event.insert(Ready::READABLE);
            let router = EndpointClient(&mut mux.router);
            mux.frontend.readable(&mut mux.context, router);
            !mux.context.pending_links.is_empty()
        });
        let slot = mux.context.pending_links.pop_front().expect("just seen");
        let stream = &mut mux.context.streams[slot];
        let answers = stream.answers.clone();
        set_default_answer(stream, mux.frontend.readiness_mut(), 503, &answers.borrow());
        mux.frontend.socket_handler_mut().room = usize::MAX;
        assert_eq!(pass(&mut mux, Ready::WRITABLE), SessionResult::Continue);

        // The client stops reading, then ends its stream behind a PING.
        mux.frontend.socket_handler_mut().room = 0;
        client.write_all(&PING).expect("the client must send");
        wait("sozu reads the PING", &mut || {
            assert_eq!(pass(&mut mux, Ready::READABLE), SessionResult::Continue);
            mux.frontend.has_pending_write()
        });
        client
            .shutdown(std::net::Shutdown::Write)
            .expect("the client must be able to half-close");
        wait("the end of the client is there", &mut || {
            matches!(mux.frontend.socket().peek(&mut [0; 1]), Ok(0))
        });
        assert_eq!(
            pass(&mut mux, Ready::READABLE | Ready::HUP),
            SessionResult::Continue,
            "the answer to the PING waits for the client"
        );

        // A backend or a timer asks for a pass too: the close waits for the
        // last write alone from there on, and sozu reads the client no more.
        assert_eq!(pass(&mut mux, Ready::EMPTY), SessionResult::Continue);

        let before = mux.frontend.socket_handler_mut().sent;
        mux.frontend.socket_handler_mut().room = usize::MAX;
        let edge = Ready::READABLE | Ready::WRITABLE | Ready::HUP;
        assert_eq!(pass(&mut mux, edge), SessionResult::Close);
        assert_eq!(
            mux.frontend.socket_handler_mut().sent - before,
            PING.len(),
            "the client has the answer to its PING"
        );
    }

    /// A PING, whose acknowledgement tells that sozu has read this far.
    const PING: [u8; 17] = [0, 0, 8, 6, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];

    /// Whether `wire` acknowledges a PING.
    fn h2_ping_acknowledged(wire: &[u8]) -> bool {
        h2_frames(wire)
            .iter()
            .any(|&(kind, flags, ..)| kind == 6 && flags & parser::FLAG_ACK != 0)
    }

    /// The client goes on with an upload on stream 1: two DATA frames, which do
    /// not fit in its buffer together, and `behind` them what else it sends.
    /// Passes run until the frontend has stopped reading, or has read all.
    fn go_on_with_an_upload(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        client: &mut std::net::TcpStream,
        behind: &[u8],
    ) {
        use std::io::Write;

        const SIZE: usize = 10_000;
        let mut frame = (SIZE as u32).to_be_bytes()[1..].to_vec();
        frame.extend([0, 0, 0, 0, 0, 1]);
        frame.resize(9 + SIZE, b'u');
        let mut sent = [&frame[..], &frame[..]].concat();
        sent.extend_from_slice(behind);
        client.write_all(&sent).expect("the client must send");

        // Long enough for the kernel to hand it all over.
        for _ in 0..50 {
            mux.frontend.readiness_mut().event.insert(Ready::READABLE);
            ready_pass(mux);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// An upload on stream 1 whose backend reads nothing more: the socket
    /// between them is full, and so is the buffer of the stream. The PING behind
    /// the upload waits. Answers the backend's end.
    fn stalled_upload(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        client: &mut std::net::TcpStream,
        token: Token,
        link: impl FnOnce(
            &mut Mux<mio::net::TcpStream, test_support::TestListener>,
            GlobalStreamId,
        ) -> std::net::TcpStream,
    ) -> std::net::TcpStream {
        use std::io::Write;

        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        // A request whose body is still to come: END_HEADERS alone.
        let mut upload = h2_get_frame(&mut encoder, 1, b"/upload");
        upload[4] = parser::FLAG_END_HEADERS;
        let slots = read_h2_requests(mux, client, &upload, 1);
        let backend = link(mux, slots[0]);
        let socket = match mux.router.backends.get_mut(&token) {
            Some(Connection::H1(h1)) => &mut h1.socket.stream,
            Some(Connection::H2(h2)) => &mut h2.socket.stream,
            None => unreachable!("the backend is linked"),
        };
        while socket.write(&[b'x'; 1 << 16]).is_ok() {}
        go_on_with_an_upload(mux, client, &PING);
        assert!(
            !mux.frontend.readiness().interest.is_readable() && !mux.needs_ready_pass(),
            "premise: the connection waits for the backend to take the upload"
        );
        backend
    }

    /// One buffer holds what an HTTP/2 client uploads until a backend takes it.
    /// When it is full, sozu stops reading the connection, all of it, and waits
    /// for the backend. It must not once that backend has answered and closed:
    /// nobody will take those bytes, and every other stream of the connection
    /// waits behind them.
    ///
    /// TO SEE THIS RED: in `Mux::abandoned_request`, answer `false` for
    /// `StreamState::Unlinked`.
    #[test]
    fn a_frame_behind_an_answered_upload_is_read() {
        const BACKEND: Token = Token(1);
        const REFUSAL: &[u8] =
            b"HTTP/1.1 413 Content Too Large\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno";

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        let mut backend = stalled_upload(&mut mux, &mut client, BACKEND, |mux, slot| {
            let mut backend = link_to_new_h1_backend(mux, slot, BACKEND);
            backend_reads_request(mux, &mut backend, "/upload");
            backend
        });
        deliver_to_backend(&mut mux, BACKEND, &mut backend, REFUSAL);
        backend
            .shutdown(std::net::Shutdown::Write)
            .expect("the backend must be able to close");

        let mut received = Vec::new();
        for _ in 0..200 {
            if let Some(connection) = mux.router.backends.get_mut(&BACKEND) {
                connection.readiness_mut().event = Ready::READABLE | Ready::HUP;
            }
            ready_pass(&mut mux);
            drain_into(&mut client, &mut received);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            h2_stream_data(&received, 1),
            b"no",
            "premise: the client has its answer"
        );
        assert!(
            h2_ping_acknowledged(&received),
            "the PING must have its answer, got {:?}",
            h2_frames(&received)
        );
    }

    /// The same when a timeout answers the request, outside `Mux::ready`. The
    /// frames behind the upload have been in the socket for long: no event will
    /// announce them, so the timeout asks for a pass. Nothing else asks for one
    /// when the backend speaks HTTP/2, whose connection stays open.
    ///
    /// TO SEE THIS RED: drop the `abandoned_request` clause of
    /// `Mux::needs_ready_pass`.
    #[test]
    fn a_frame_behind_an_upload_that_timed_out_is_read() {
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        let _backend = stalled_upload(&mut mux, &mut client, BACKEND, |mux, slot| {
            link_to_new_h2_backend(mux, &pool, slot, BACKEND)
        });

        let Some(Connection::H2(h2)) = mux.router.backends.get_mut(&BACKEND) else {
            unreachable!("the backend speaks HTTP/2")
        };
        h2.core.timeout_deadline = Some(Instant::now() - Duration::from_secs(1));
        mux.reschedule();
        let result = mux.timeout(BACKEND, &mut SessionMetrics::new(None));
        assert_eq!(result, StateResult::Continue, "the session stays open");
        assert!(
            mux.needs_ready_pass(),
            "no event will come for what the socket holds"
        );
        ready_pass(&mut mux);

        let mut received = Vec::new();
        drain_into(&mut client, &mut received);
        assert!(
            h2_stream_ended(&received, 1) && h2_ping_acknowledged(&received),
            "the upload and the PING must have their answer, got {:?}",
            h2_frames(&received)
        );
    }

    /// A backend answers without waiting for the upload, with more than one
    /// buffer holds, then closes. The answer waits for a WINDOW_UPDATE, which
    /// the client sent behind the upload. Sozu writes nothing more to a backend
    /// that has closed, so the upload must not hold that frame back until a
    /// timeout cuts the answer.
    ///
    /// TO SEE THIS RED: in `Mux::abandoned_request`, answer `false` for
    /// `StreamState::Linked`.
    #[test]
    fn a_window_update_behind_an_upload_is_read_when_its_backend_has_closed() {
        /// SETTINGS_INITIAL_WINDOW_SIZE = 0.
        const NO_WINDOW: [u8; 15] = [0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0];
        const SIZE: usize = 30_000;
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut upload = h2_get_frame(&mut encoder, 1, b"/upload");
        upload[4] = parser::FLAG_END_HEADERS;
        let frames = [&NO_WINDOW[..], &upload[..]].concat();
        let slots = read_h2_requests(&mut mux, &mut client, &frames, 1);
        let mut backend = link_to_new_h1_backend(&mut mux, slots[0], BACKEND);
        backend_reads_request(&mut mux, &mut backend, "/upload");
        let mut response =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\nConnection: close\r\n\r\n")
                .into_bytes();
        response.resize(response.len() + SIZE, b'r');
        deliver_to_backend(&mut mux, BACKEND, &mut backend, &response);
        backend
            .shutdown(std::net::Shutdown::Both)
            .expect("the backend must be able to close");
        let connection = mux.router.backends.get_mut(&BACKEND).expect("linked above");
        connection.readiness_mut().event = Ready::READABLE | Ready::HUP;

        let mut more_window = vec![0, 0, 4, 8, 0, 0, 0, 0, 1];
        more_window.extend((SIZE as u32).to_be_bytes());
        go_on_with_an_upload(&mut mux, &mut client, &more_window);

        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !h2_stream_ended(&received, 1) && Instant::now() < deadline {
            ready_pass(&mut mux);
            drain_into(&mut client, &mut received);
        }
        assert_eq!(
            h2_stream_data(&received, 1).len(),
            SIZE,
            "the client must have the whole answer"
        );
    }

    /// A backend that takes nothing of an upload sends SETTINGS, answers and hangs
    /// up, all in one read. The frames that go in front of the acknowledgement
    /// make room in the request, and nothing is written to that backend any more:
    /// the client is read on all the same. Its connection was deaf instead, until
    /// its timeouts closed it, and an answer that waited for a WINDOW_UPDATE was
    /// lost.
    ///
    /// TO SEE THIS RED: remove the `try_resume_reading` behind the backend read
    /// in `Mux::ready_inner`.
    #[test]
    fn settings_of_a_backend_that_hung_up_do_not_stop_the_client() {
        const NO_WINDOW: &[u8] = &[0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0];
        const PIECE: usize = 10_000;

        let mut wrong = Vec::new();
        for (settings, window) in [(false, true), (false, false), (true, true), (true, false)] {
            let case = format!("settings={settings}, window={window}");
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let mut encoder = crate::protocol::mux::hpack::Encoder::new();
            let mut upload = h2_get_frame(&mut encoder, 1, b"/upload");
            upload[4] = parser::FLAG_END_HEADERS;
            let before: &[u8] = if window { &[] } else { NO_WINDOW };
            let mut mux = memory_client(&pool, true, &[before, &upload].concat());
            memory_dial(&mut mux, &pool, true, MEMORY_BACKEND);

            // The backend has no room for the first piece, nor the request for the next.
            memory_backend(&mut mux).socket_handler_mut().room = 0;
            let client = mux.frontend.socket_handler_mut();
            for _ in 0..4 {
                client.arrived.extend([0, 0x27, 0x10, 0, 0, 0, 0, 0, 1]);
                client.arrived.extend([b'u'; PIECE]);
            }
            // WINDOW_UPDATE, 1000 octets for the answer, then PING.
            client
                .arrived
                .extend([0, 0, 4, 8, 0, 0, 0, 0, 1, 0, 0, 3, 0xe8]);
            client
                .arrived
                .extend([0, 0, 8, 6, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
            memory_pass(&mut mux, usize::MAX);
            let left = mux.frontend.socket_handler_mut().arrived.len();
            assert!(left > PIECE, "premise: the upload waits for room, {case}");
            let parked = !mux.context.streams[0].front.out.is_empty();
            assert!(parked, "premise: frames wait for the backend, {case}");

            let mut encoder = crate::protocol::mux::hpack::Encoder::new();
            let block = encoder.encode([(&b":status"[..], &b"413"[..])]);
            let backend = memory_backend(&mut mux).socket_handler_mut();
            if settings {
                backend.arrived.extend([0, 0, 0, 4, 0, 0, 0, 0, 0]);
            }
            backend.arrived.extend([0, 0, block.len() as u8]);
            backend
                .arrived
                .extend([1, parser::FLAG_END_HEADERS, 0, 0, 0, 1]);
            backend.arrived.extend_from_slice(&block);
            backend
                .arrived
                .extend([0, 0, 2, 0, parser::FLAG_END_STREAM, 0, 0, 0, 1, b'n', b'o']);
            backend.ended = true;
            // One event, as epoll gives it: the client has sent everything already.
            mux.update_readiness(MEMORY_BACKEND, Ready::READABLE | Ready::HUP);
            let result = mux.ready(
                Rc::new(RefCell::new(NoDialSession)),
                Rc::new(RefCell::new(RemoveOnlyProxy)),
                &mut SessionMetrics::new(None),
            );
            assert_eq!(result, SessionResult::Continue, "{case}");

            let client = mux.frontend.socket_handler_mut();
            let unread = client.arrived.len();
            let answer = h2_stream_data(&client.sent, 1);
            let ended = h2_stream_ended(&client.sent, 1);
            let pong = h2_ping_acknowledged(&client.sent);
            if (unread, &answer[..], ended, pong) != (0, b"no", true, true) {
                wrong.push(format!(
                    "{case}: {unread} octets unread, answer={answer:?}, ended={ended}, pong={pong}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A drain that lands in the middle of a HEADERS frame waits for its rest,
    /// as for a CONTINUATION (sozu-proxy/sozu#1647): the request it opens is
    /// served, and the final GOAWAY names it. When the rest does not come in
    /// time, the GOAWAY of the forced close leaves that request out, so that
    /// the client may send it again (RFC 9113 §6.8).
    ///
    /// Sōzu used to close at once. The client got the advisory GOAWAY alone,
    /// and the reset that its next bytes met could cost it the end of the
    /// response before.
    ///
    /// TO SEE THIS RED: drop the `H2State::Frame` arm of
    /// `ConnectionH2::stream_of_the_arriving_header_block`.
    #[test]
    fn a_drain_waits_for_the_rest_of_a_headers_frame() {
        use std::io::Write;

        const BACKEND: Token = Token(1);
        const NO_BODY: &[u8] = b"HTTP/1.1 204 No Content\r\n\r\n";
        const ADVISORY: u32 = 0x7FFF_FFFF;

        for completes in [true, false] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, mut client) = h2_mux_past_preface(&pool);
            let mut encoder = crate::protocol::mux::hpack::Encoder::new();
            let request = h2_get_frame(&mut encoder, 1, b"/late");
            // The frame header, and three octets of the field block.
            let (first, rest) = request.split_at(9 + 3);
            client.write_all(first).expect("the client must send");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !matches!(&mux.frontend, Connection::H2(h2)
                if matches!(h2.core.state, H2State::Frame(_)))
            {
                assert!(
                    Instant::now() < deadline,
                    "premise: sozu must read the frame header"
                );
                mux.frontend.readiness_mut().event.insert(Ready::READABLE);
                ready_pass(&mut mux);
            }

            assert!(
                !mux.shutting_down(),
                "the request that is arriving holds the session"
            );
            let last_stream = if completes {
                let slots = read_h2_requests(&mut mux, &mut client, rest, 1);
                let mut backend = link_to_new_h1_backend(&mut mux, slots[0], BACKEND);
                backend_reads_request(&mut mux, &mut backend, "/late");
                deliver_to_backend(&mut mux, BACKEND, &mut backend, NO_BODY);
                1
            } else {
                mux.frontend.goaway_before_forced_close(&mux.context);
                0
            };

            let goaways = |received: &[u8]| -> Vec<u32> {
                h2_frames(received)
                    .iter()
                    .filter(|&&(kind, ..)| kind == 7)
                    .map(|&(_, _, _, payload)| {
                        u32::from_be_bytes(payload[..4].try_into().expect("a stream id"))
                    })
                    .collect()
            };
            let mut received = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while goaways(&received).len() < 2 {
                assert!(
                    Instant::now() < deadline,
                    "completes={completes}: the final GOAWAY must come, got {:?}",
                    h2_frames(&received)
                );
                mux.frontend.readiness_mut().arm_writable();
                counted_ready_pass(&mut mux);
                drain_into(&mut client, &mut received);
            }
            assert_eq!(goaways(&received), [ADVISORY, last_stream]);
            assert_eq!(
                h2_stream_ended(&received, 1),
                completes,
                "a request that arrived whole is served"
            );
        }
    }

    /// Run the session of a worker that stops, its passes and its looks at the
    /// drain, until `done` or until it closes. Answers whether it closed.
    fn drain_until(
        mux: &mut Mux<mio::net::TcpStream, test_support::TestListener>,
        client: &mut std::net::TcpStream,
        received: &mut Vec<u8>,
        done: impl Fn(&[u8]) -> bool,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(received) {
            assert!(
                Instant::now() < deadline,
                "the drain must go on, the client has {:?}",
                h2_frames(received)
            );
            let readiness = mux.frontend.readiness_mut();
            readiness.event.insert(Ready::READABLE | Ready::WRITABLE);
            let (result, _) = counted_ready_pass(mux);
            let closed = result == SessionResult::Close || mux.shutting_down();
            std::thread::sleep(Duration::from_millis(1));
            drain_into(client, received);
            if closed {
                return true;
            }
        }
        false
    }

    /// The last stream and the error code of each GOAWAY that `wire` carries.
    fn h2_goaways(wire: &[u8]) -> Vec<(u32, u32)> {
        let number = |bytes: &[u8]| u32::from_be_bytes(bytes.try_into().expect("four octets"));
        h2_frames(wire)
            .iter()
            .filter(|&&(kind, ..)| kind == 7)
            .map(|&(_, _, _, payload)| (number(&payload[..4]), number(&payload[4..8])))
            .collect()
    }

    /// The GOAWAYs of a drain: the advisory one, then the one that names the
    /// last stream that sozu looked at (RFC 9113 §6.8).
    fn drained_after(last_stream: u32) -> [(u32, u32); 2] {
        let no_error = H2Error::NoError as u32;
        [(0x7FFF_FFFF, no_error), (last_stream, no_error)]
    }

    /// Whether `wire` ends as a drain does, behind stream 1.
    fn is_drained(wire: &[u8]) -> bool {
        h2_goaways(wire).len() == 2
    }

    /// Sōzu answers the request of `slot` itself, as it does when no backend
    /// can take it.
    fn answer_with_a_page<Front: transport::Transport>(
        mux: &mut Mux<Front, test_support::TestListener>,
        slot: GlobalStreamId,
    ) {
        let stream = &mut mux.context.streams[slot];
        let answers = stream.answers.clone();
        set_default_answer(stream, mux.frontend.readiness_mut(), 503, &answers.borrow());
        assert_eq!(
            stream.state,
            StreamState::Unlinked,
            "premise: no backend has anything to do with it"
        );
    }

    /// The SETTINGS of a server come before anything else that it sends (RFC
    /// 9113 §3.4), and Sōzu sends its own once it has those of the client. A
    /// drain that comes before says goodbye to a client that was not greeted:
    /// it sends the SETTINGS too, then the final GOAWAY at once, since it read
    /// no request.
    ///
    /// The client used to get the advisory GOAWAY as the first frame of the
    /// connection, which is a connection error to it.
    ///
    /// TO SEE THIS RED: drop the arm on `awaits_client_settings` of
    /// `ConnectionH2::graceful_goaway`.
    #[test]
    fn a_drain_greets_an_h2_client_before_it_says_goodbye() {
        use std::io::Write;

        // The preface, then the header of a SETTINGS frame without its payload.
        let preface = [
            &b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"[..],
            &[0, 0, 6, 4, 0, 0, 0, 0, 0],
        ]
        .concat();
        for said in [&[][..], &preface[..]] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, mut client) = h2_mux_to_greet(&pool, h2::CLIENT_PREFACE_SIZE);
            client.write_all(said).expect("the client must send");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !said.is_empty()
                && matches!(&mux.frontend, Connection::H2(h2)
                    if matches!(h2.core.state, H2State::ClientPreface))
            {
                assert!(
                    Instant::now() < deadline,
                    "premise: sozu must read the preface"
                );
                mux.frontend.readiness_mut().event.insert(Ready::READABLE);
                ready_pass(&mut mux);
            }

            let mut received = Vec::new();
            assert!(!mux.shutting_down(), "the client was told nothing yet");
            drain_until(&mut mux, &mut client, &mut received, |wire| {
                !h2_goaways(wire).is_empty()
            });
            let kinds: Vec<(u8, u8)> = h2_frames(&received)
                .iter()
                .map(|&(kind, flags, ..)| (kind, flags))
                .collect();
            assert_eq!(kinds, [(4, 0), (7, 0)], "SETTINGS, then GOAWAY");
            assert_eq!(h2_goaways(&received), [(0, H2Error::NoError as u32)]);
        }
    }

    /// A page that Sōzu answers with has the same rights as the response of a
    /// backend: a drain waits until the client took it all, here until it opens
    /// its window. The session used to close under the page.
    ///
    /// TO SEE THIS RED: in `Stream::is_quiesced`, let a response that is
    /// terminated be done, whatever is left of it to send.
    #[test]
    fn a_drain_waits_for_the_window_that_a_page_of_sozu_needs() {
        use std::io::Write;

        /// SETTINGS_INITIAL_WINDOW_SIZE = 0.
        const NO_WINDOW: [u8; 15] = [0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0];
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/lost");
        let frames = [&NO_WINDOW[..], &request[..]].concat();
        let slots = read_h2_requests(&mut mux, &mut client, &frames, 1);
        // The backend takes the request and leaves: Sōzu answers with a 502.
        let mut backend = link_to_new_h1_backend(&mut mux, slots[0], BACKEND);
        backend_reads_request(&mut mux, &mut backend, "/lost");
        drop(backend);
        std::thread::sleep(Duration::from_millis(1));
        let connection = mux.router.backends.get_mut(&BACKEND).expect("linked above");
        connection.readiness_mut().event = Ready::READABLE | Ready::HUP;

        let mut received = Vec::new();
        let has_head = |wire: &[u8]| h2_frames(wire).iter().any(|frame| frame.0 == 1);
        assert!(!mux.shutting_down(), "the request holds the session");
        let closed = drain_until(&mut mux, &mut client, &mut received, has_head);
        assert!(!closed, "the client has the head of the page only");
        let stream = &mux.context.streams[slots[0]];
        assert!(
            stream.state == StreamState::Unlinked
                && stream.back.is_terminated()
                && stream.front.storage.is_empty()
                && !h2_stream_ended(&received, 1),
            "premise: nothing but the closed window keeps the page from its client"
        );
        for _ in 0..5 {
            assert!(!mux.shutting_down(), "the page still holds the session");
        }

        client
            .write_all(&[0, 0, 4, 8, 0, 0, 0, 0, 1, 0, 0, 0x7F, 0xFF])
            .expect("the client must open its window");
        drain_until(&mut mux, &mut client, &mut received, is_drained);
        assert!(
            h2_stream_ended(&received, 1) && !h2_stream_data(&received, 1).is_empty(),
            "the client has the whole page: {:?}",
            h2_frames(&received)
        );
        assert_eq!(h2_goaways(&received), drained_after(1));
    }

    /// A drain does not wait for the rest of a request that Sōzu answered
    /// itself, any more than for that of an upload its backend answered
    /// ([`a_drain_refuses_the_rest_of_an_answered_upload_without_error`]). The
    /// stream used to hold the session until its idle timeout, or until the
    /// deadline of the drain.
    ///
    /// TO SEE THIS RED: in
    /// `ConnectionH2::refuse_the_rest_of_answered_requests`, ask for the
    /// request to be given to a backend whatever the state of the stream.
    #[test]
    fn a_drain_refuses_the_rest_of_a_request_that_sozu_answered() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        // A request whose body is still to come: END_HEADERS alone.
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut upload = h2_get_frame(&mut encoder, 1, b"/nowhere");
        upload[4] = parser::FLAG_END_HEADERS;
        let slots = read_h2_requests(&mut mux, &mut client, &upload, 1);
        answer_with_a_page(&mut mux, slots[0]);

        let mut received = Vec::new();
        assert!(!mux.shutting_down(), "the page holds the session");
        drain_until(&mut mux, &mut client, &mut received, is_drained);
        assert!(
            h2_stream_ended(&received, 1) && !h2_stream_data(&received, 1).is_empty(),
            "the client has the whole page: {:?}",
            h2_frames(&received)
        );
        assert_eq!(h2_reset_codes(&received, 1), [H2Error::NoError as u32]);
        assert_eq!(h2_goaways(&received), drained_after(1));
    }

    /// `h2_graceful_shutdown_deadline_seconds` is the time that a drain leaves to
    /// the streams still open: five seconds when it is not set, and all the time
    /// that they need when it is 0. Here the client goes on with an upload, one
    /// octet at a time.
    ///
    /// TO SEE THIS RED: in the `get_h2_graceful_shutdown_deadline` of
    /// `HttpListener` or of `HttpsListener`, drop the arm of `Some(0)`.
    #[test]
    fn a_drain_without_a_deadline_waits_for_its_streams() {
        use sozu_command::{config::ListenerBuilder, proto::command::SocketAddress};

        const TICK: Duration = Duration::from_millis(1);
        const OCTET: [u8; 10] = [0, 0, 1, 0, 0, 0, 0, 0, 1, b'x'];
        let http = |seconds| {
            let mut config = ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, 1043))
                .to_http(None)
                .expect("default HTTP listener config");
            config.h2_graceful_shutdown_deadline_seconds = seconds;
            crate::http::HttpListener::new(config, Token(0))
                .expect("build listener")
                .get_h2_graceful_shutdown_deadline()
        };
        let https = |seconds| {
            let mut config = ListenerBuilder::new_https(SocketAddress::new_v4(127, 0, 0, 1, 1044))
                .to_tls(None)
                .expect("default HTTPS listener config");
            config.h2_graceful_shutdown_deadline_seconds = seconds;
            crate::https::HttpsListener::try_new(config, Token(0))
                .expect("build listener")
                .get_h2_graceful_shutdown_deadline()
        };
        for (option, limit) in [(None, Some(5)), (Some(7), Some(7)), (Some(0), None)] {
            for deadline in [http(option), https(option)] {
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
                let (mut mux, mut client) = h2_mux_past_preface(&pool);
                let Connection::H2(h2) = &mut mux.frontend else {
                    unreachable!("the frontend speaks HTTP/2")
                };
                h2.core.drain = h2_drain::H2DrainState::new(deadline);
                let mut encoder = crate::protocol::mux::hpack::Encoder::new();
                let mut upload = h2_get_frame(&mut encoder, 1, b"/upload");
                // Without END_STREAM: its body is to come.
                upload[4] = parser::FLAG_END_HEADERS;
                let slots = read_h2_requests(&mut mux, &mut client, &upload, 1);
                let _backend = link_to_new_h1_backend(&mut mux, slots[0], Token(1));

                let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
                assert!(!mux.shutting_down(), "the upload holds the session");
                if let Some(seconds) = limit {
                    clock.advance(Duration::from_secs(seconds) - TICK);
                    assert!(!mux.shutting_down(), "{option:?}: too early");
                    clock.advance(TICK);
                    assert!(mux.shutting_down(), "{option:?}: too late");
                    continue;
                }
                // Ten minutes, more than any other timeout of the session.
                for _ in 0..30 {
                    clock.advance(Duration::from_secs(20));
                    deliver(&mut mux, Token(0), &mut client, &OCTET);
                    assert!(!mux.shutting_down(), "{option:?}: nothing hurries");
                }
            }
        }
    }

    /// A session that ends before its requests is counted, once whatever their
    /// number. One whose requests were all served is not.
    ///
    /// TO SEE THIS RED: drop the `incr!` of `names::h2::CLOSE_WITH_ACTIVE_STREAMS`
    /// from `Mux::log_and_recycle_open_streams`.
    #[test]
    fn a_session_that_ends_with_open_streams_is_counted() {
        let closed_with_streams = || h2::tests::proxy_counter("h2.close_with_active_streams");
        for (requests, served, counted) in [(0, 0, 0), (1, 0, 1), (2, 0, 1), (2, 1, 1), (2, 2, 0)] {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
            let (mut mux, mut client) = h2_mux_past_preface(&pool);
            let mut encoder = crate::protocol::mux::hpack::Encoder::new();
            let frames: Vec<u8> = (0..requests)
                .flat_map(|at| h2_get_frame(&mut encoder, 2 * at + 1, b"/"))
                .collect();
            let slots = read_h2_requests(&mut mux, &mut client, &frames, requests as usize);
            for &slot in &slots[..served] {
                answer_with_a_page(&mut mux, slot);
            }
            mux.update_readiness(Token(0), Ready::WRITABLE);
            serve(&mut mux);

            let before = closed_with_streams();
            mux.close(
                Rc::new(RefCell::new(RemoveOnlyProxy)),
                &mut SessionMetrics::new(None),
            );
            assert_eq!(
                closed_with_streams() - before,
                counted,
                "{served} of {requests} requests served"
            );
        }
    }

    /// The frames of a client that Sōzu drops as they come.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Dropped {
        /// One more request than the client may have open.
        RefusedRequest,
        /// DATA behind the end of a request (RFC 9113 §5.1).
        DataOfAnEndedRequest,
        /// DATA of an upload whose backend dies, in the middle of its answer, before the
        /// end of that frame.
        DataOfAResetUpload,
    }

    const DROPPED: [Dropped; 3] = [
        Dropped::RefusedRequest,
        Dropped::DataOfAnEndedRequest,
        Dropped::DataOfAResetUpload,
    ];

    /// The backend of the request that waits while a frame is dropped.
    const SLOW_BACKEND: Token = Token(2);

    fn slow_backend_answers(mux: &mut MemoryMux) {
        let backend = mux.router.backends.get_mut(&SLOW_BACKEND);
        let backend = backend.expect("the request waits for its backend");
        backend.socket_handler_mut().arrived =
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nslow".to_vec();
    }

    /// A client that waits for the answer to its request on stream 3, which
    /// [`SLOW_BACKEND`] has, and that sent on stream 5 the header and ten octets of a
    /// frame that is dropped. The ninety octets to come are answered with the session.
    fn client_inside_a_dropped_frame(
        pool: &Rc<RefCell<Pool>>,
        dropped: Dropped,
    ) -> (MemoryMux, Vec<u8>) {
        const OTHER_BACKEND: Token = Token(3);

        let mut mux = answered_memory_client(pool, true);
        mux.frontend.socket_handler_mut().arrived = memory_request(true, 3);
        memory_io(&mut mux);
        memory_dial(&mut mux, pool, false, SLOW_BACKEND);

        let mut frame = vec![0, 0, 100];
        if dropped == Dropped::RefusedRequest {
            let Connection::H2(h2) = &mut mux.frontend else {
                unreachable!("the client speaks HTTP/2")
            };
            h2.core.local_settings.settings_max_concurrent_streams = 1;
            let flags = parser::FLAG_END_HEADERS | parser::FLAG_END_STREAM;
            frame.extend([1, flags, 0, 0, 0, 5]);
            // `:method: GET`, from the static table.
            frame.resize(9 + 100, 0x82);
        } else {
            let mut request = memory_request(true, 5);
            if dropped == Dropped::DataOfAResetUpload {
                request[4] &= !parser::FLAG_END_STREAM;
            }
            mux.frontend.socket_handler_mut().arrived = request;
            memory_io(&mut mux);
            memory_dial(&mut mux, pool, false, OTHER_BACKEND);
            frame.extend([0, 0, 0, 0, 0, 5]);
            frame.resize(9 + 100, b'd');
        }
        let rest = frame.split_off(9 + 10);
        mux.frontend.socket_handler_mut().arrived = frame;
        memory_pass(&mut mux, usize::MAX);
        if dropped == Dropped::DataOfAResetUpload {
            let backend = mux.router.backends.get_mut(&OTHER_BACKEND);
            let backend = backend.expect("the upload has its backend");
            let socket = backend.socket_handler_mut();
            socket.arrived = b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\ncut".to_vec();
            socket.ended = true;
            mux.update_readiness(OTHER_BACKEND, Ready::HUP);
            memory_pass(&mut mux, usize::MAX);
        }
        assert!(
            mux.frontend.is_discarding(),
            "premise: the frame is dropped, {dropped:?}"
        );
        (mux, rest)
    }

    /// A frame that is dropped takes as long to come as its client wants, and the
    /// other requests of that client are answered meanwhile, whether or not its socket
    /// takes the whole answer at once. They used to wait for the end of the frame: a
    /// client that sent a part of one and waited for its answers got none of them.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::dispatch_writable_state`
    /// (`crates/proto/src/protocol/mux/h2.rs`), end the pass in `H2State::Discard`.
    #[test]
    fn an_answer_does_not_wait_for_the_end_of_a_dropped_frame() {
        for dropped in DROPPED {
            for room in [usize::MAX, 5] {
                let case = format!("{dropped:?}, room for {room} octets");
                let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
                let (mut mux, rest) = client_inside_a_dropped_frame(&pool, dropped);
                slow_backend_answers(&mut mux);
                memory_pass(&mut mux, room);
                memory_pass(&mut mux, usize::MAX);
                assert!(mux.frontend.is_discarding(), "the rest is to come, {case}");
                let sent = &mux.frontend.socket_handler_mut().sent;
                assert_eq!(h2_stream_data(sent, 3), b"slow", "{case}");
                assert!(h2_stream_ended(sent, 3), "{case}");

                // The frame ends where its header said, and the next one is read.
                mux.frontend.socket_handler_mut().arrived =
                    [rest, memory_request(true, 7)].concat();
                memory_io(&mut mux);
                assert!(!mux.frontend.is_discarding(), "{case}");
                assert_eq!(mux.context.pending_links.len(), 1, "{case}");
            }
        }
    }

    /// A client that says nothing more in the middle of a frame that is dropped has its
    /// answer, then the GOAWAY(NO_ERROR) of its idle timeout, like any other client. That
    /// answer waited for the end of the frame, and two timeouts later the session closed
    /// without a word, as that of a client that does not read.
    ///
    /// TO SEE THIS RED: as for `an_answer_does_not_wait_for_the_end_of_a_dropped_frame`.
    #[test]
    fn a_client_silent_inside_a_dropped_frame_is_told_goodbye() {
        for dropped in DROPPED {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
            let (mut mux, _) = client_inside_a_dropped_frame(&pool, dropped);
            slow_backend_answers(&mut mux);
            memory_pass(&mut mux, usize::MAX);
            assert_eq!(
                fire_front_timer(&mut mux),
                (true, vec![(5, 0)]),
                "it has a second to read it, {dropped:?}"
            );
            assert!(mux.frontend.is_lingering(), "{dropped:?}");
            let sent = &mux.frontend.socket_handler_mut().sent;
            assert_eq!(h2_stream_data(sent, 3), b"slow", "{dropped:?}");
        }
    }

    /// The same for a backend: what it sends of a request that its client cancelled is
    /// dropped, and the next request goes to it meanwhile.
    ///
    /// TO SEE THIS RED: as for `an_answer_does_not_wait_for_the_end_of_a_dropped_frame`.
    #[test]
    fn a_request_does_not_wait_for_a_frame_that_its_backend_sends_for_nobody() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
        let (mut mux, _) = memory_exchange(&pool, true, true);
        mux.frontend.socket_handler_mut().arrived = h2_cancel_frame(1);
        memory_pass(&mut mux, usize::MAX);
        assert_eq!(
            resets_of_the_backend(&mut mux),
            [H2Error::Cancel as u32],
            "premise: the backend is told"
        );
        // DATA that crossed the reset: a hundred octets, of which ten arrive.
        let mut late = vec![0, 0, 100, 0, 0, 0, 0, 0, 1];
        late.resize(9 + 10, b'd');
        memory_backend(&mut mux).socket_handler_mut().arrived = late;
        memory_pass(&mut mux, usize::MAX);
        assert!(
            memory_backend(&mut mux).is_discarding(),
            "premise: the frame is dropped"
        );

        mux.frontend.socket_handler_mut().arrived = memory_request(true, 3);
        memory_io(&mut mux);
        let kept = mux.router.backends.remove(&MEMORY_BACKEND);
        let kept = kept.expect("premise: the backend keeps its connection");
        memory_send(&mut mux, kept, MEMORY_BACKEND);
        let backend = memory_backend(&mut mux);
        assert!(backend.is_discarding(), "the rest is still to come");
        let requests: Vec<u32> = h2_frames(&backend.socket_handler_mut().sent)
            .iter()
            .filter(|&&(kind, ..)| kind == 1)
            .map(|&(_, _, stream_id, _)| stream_id)
            .collect();
        assert_eq!(requests, [1, 3]);
    }

    /// The final GOAWAY of a drain is sent between two frames of the client. A
    /// frame that is dropped, here the DATA of a request that was already over,
    /// is waited for like any other. The session used to close in the middle of
    /// it: without that GOAWAY, and with a reset once the rest arrived.
    ///
    /// TO SEE THIS RED: in `Mux::shutting_down_inner`, drop
    /// `!self.frontend.is_discarding()`.
    #[test]
    fn a_drain_waits_for_the_rest_of_a_frame_that_is_dropped() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let request = h2_get_frame(&mut encoder, 1, b"/over");
        read_h2_requests(&mut mux, &mut client, &request, 1);
        // DATA behind the end of the request (RFC 9113 §5.1): a hundred octets,
        // of which ten arrive.
        let mut late = vec![0, 0, 100, 0, 0, 0, 0, 0, 1];
        late.resize(9 + 10, b'd');
        client.write_all(&late).expect("the client must send");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !mux.frontend.is_discarding() {
            assert!(
                Instant::now() < deadline,
                "premise: sozu must read the header of the frame"
            );
            mux.frontend.readiness_mut().event.insert(Ready::READABLE);
            ready_pass(&mut mux);
        }

        let mut received = Vec::new();
        for _ in 0..5 {
            assert!(
                !mux.shutting_down(),
                "the client is in the middle of a frame"
            );
        }
        client.write_all(&[b'd'; 90]).expect("the client must send");
        drain_until(&mut mux, &mut client, &mut received, is_drained);
        assert_eq!(h2_reset_codes(&received, 1), [H2Error::StreamClosed as u32]);
        assert_eq!(h2_goaways(&received), drained_after(1));
    }

    /// The answers of a client leave while a frame is dropped, and the last GOAWAY of a
    /// drain, behind which nothing more is read, does not: it leaves with the last octet
    /// of that frame, though no socket says that it can be written.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::finalize_write`
    /// (`crates/proto/src/protocol/mux/h2.rs`), drop `!self.is_discarding()`. Or delete
    /// the `if` block of `ConnectionH2::write_behind_discard`.
    #[test]
    fn the_last_goaway_of_a_drain_comes_behind_a_dropped_frame() {
        for dropped in DROPPED {
            let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
            let (mut mux, rest) = client_inside_a_dropped_frame(&pool, dropped);
            assert!(!mux.shutting_down(), "an answer is due, {dropped:?}");
            slow_backend_answers(&mut mux);
            memory_pass(&mut mux, usize::MAX);
            assert!(!mux.shutting_down(), "the rest is to come, {dropped:?}");
            let sent = &mux.frontend.socket_handler_mut().sent;
            assert_eq!(h2_stream_data(sent, 3), b"slow", "{dropped:?}");
            assert_eq!(h2_goaways(sent), drained_after(5)[..1], "{dropped:?}");

            mux.frontend.socket_handler_mut().arrived = rest;
            mux.update_readiness(Token(0), Ready::READABLE);
            quiet_pass(&mut mux);
            let sent = &mux.frontend.socket_handler_mut().sent;
            assert_eq!(h2_goaways(sent), drained_after(5), "{dropped:?}");
        }
    }

    /// The rest of that frame never comes once the client has ended its side, and the
    /// drain does not wait for it either: the session ends behind the last answer and the
    /// last GOAWAY, whichever of the end and the answer comes first, and even if the
    /// client makes room for them later.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::is_discarding`
    /// (`crates/proto/src/protocol/mux/h2.rs`), drop `!self.input_ended`: the session
    /// waits for its deadline. Or drop the call of `ConnectionH2::write_behind_discard`
    /// in `ConnectionH2::end_input`: the client that ends behind its answer has no last
    /// GOAWAY.
    #[test]
    fn a_drain_does_not_wait_for_a_dropped_frame_that_its_client_cut() {
        for dropped in DROPPED {
            for ends_first in [true, false] {
                for room in [usize::MAX, 5, 0] {
                    let case = format!("{dropped:?}, {ends_first}, room for {room} octets");
                    let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 64, 16384)));
                    let (mut mux, _) = client_inside_a_dropped_frame(&pool, dropped);
                    assert!(!mux.shutting_down(), "an answer is due, {case}");
                    if ends_first {
                        mux.frontend.socket_handler_mut().ended = true;
                        memory_pass(&mut mux, usize::MAX);
                        assert!(!mux.shutting_down(), "an answer is due, {case}");
                        slow_backend_answers(&mut mux);
                    } else {
                        slow_backend_answers(&mut mux);
                        memory_pass(&mut mux, room);
                        assert!(!mux.shutting_down(), "the rest is to come, {case}");
                        mux.frontend.socket_handler_mut().ended = true;
                    }
                    if room != usize::MAX {
                        memory_pass(&mut mux, room);
                        assert!(!mux.shutting_down(), "it has not read it all, {case}");
                    }
                    mux.frontend.socket_handler_mut().room = usize::MAX;
                    assert_eq!(memory_turn(&mut mux), SessionResult::Close, "{case}");
                    let sent = &mux.frontend.socket_handler_mut().sent;
                    assert_eq!(h2_stream_data(sent, 3), b"slow", "{case}");
                    assert_eq!(h2_goaways(sent), drained_after(5), "{case}");
                }
            }
        }
    }

    /// A client can end its connection in the middle of a frame that is dropped.
    /// The rest of that frame never comes, and the session ends once the other
    /// requests are answered. It used to keep the answers until a timeout closed it,
    /// and so did that of a client that had left: nothing was written to it, so
    /// nothing told that it was gone.
    ///
    /// TO SEE THIS RED: as for `an_answer_does_not_wait_for_the_end_of_a_dropped_frame`.
    #[test]
    fn a_client_that_ends_inside_a_dropped_frame_has_its_other_answers() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut requests = h2_get_frame(&mut encoder, 1, b"/over");
        requests.extend(h2_get_frame(&mut encoder, 3, b"/page"));
        let slots = read_h2_requests(&mut mux, &mut client, &requests, 2);
        // DATA behind the end of a request (RFC 9113 §5.1): a hundred octets, of
        // which ten arrive.
        let mut late = vec![0, 0, 100, 0, 0, 0, 0, 0, 1];
        late.resize(9 + 10, b'd');
        client.write_all(&late).expect("the client must send");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !mux.frontend.is_discarding() {
            assert!(
                Instant::now() < deadline,
                "premise: sozu must read the header of the frame"
            );
            mux.frontend.readiness_mut().event.insert(Ready::READABLE);
            ready_pass(&mut mux);
        }

        // The answer is there before the end of the client.
        answer_with_a_page(&mut mux, slots[1]);
        ready_pass(&mut mux);
        half_close(&mut mux, &client);
        let (result, limit_hits) = counted_ready_pass(&mut mux);
        assert_eq!((result, limit_hits), (SessionResult::Close, 0));

        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !h2_stream_ended(&received, 3) {
            assert!(
                Instant::now() < deadline,
                "the client must have its answer, got {:?}",
                h2_frames(&received)
            );
            drain_into(&mut client, &mut received);
        }
        assert!(!h2_stream_data(&received, 3).is_empty(), "the whole page");
    }

    /// The client can also end its connection first, in the middle of a frame that
    /// Sōzu still wants, and the request can be reset behind that end: here its
    /// backend dies in the middle of its answer. The rest of the frame is then
    /// dropped, and no read is left to find that it never comes.
    ///
    /// TO SEE THIS RED: as for `an_answer_does_not_wait_for_the_end_of_a_dropped_frame`.
    #[test]
    fn a_frame_that_is_dropped_behind_the_end_of_its_client_is_over() {
        const BACKEND: Token = Token(1);

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, mut client) = h2_mux_past_preface(&pool);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut requests = h2_get_frame(&mut encoder, 1, b"/upload");
        requests[4] &= !parser::FLAG_END_STREAM;
        requests.extend(h2_get_frame(&mut encoder, 3, b"/page"));
        let slots = read_h2_requests(&mut mux, &mut client, &requests, 2);
        let mut backend = link_to_new_h1_backend(&mut mux, slots[0], BACKEND);
        backend_reads_request(&mut mux, &mut backend, "/upload");

        // A hundred octets of DATA, of which ten arrive before the end of the client.
        let mut upload = vec![0, 0, 100, 0, 0, 0, 0, 0, 1];
        upload.resize(9 + 10, b'd');
        deliver(&mut mux, Token(0), &mut client, &upload);
        ready_pass(&mut mux);
        half_close(&mut mux, &client);
        let result = counted_ready_pass(&mut mux);
        assert_eq!(result, (SessionResult::Continue, 0), "an answer is due");
        assert!(
            !mux.frontend.has_unread_input() && !mux.frontend.is_discarding(),
            "premise: the end is read, and the frame is not dropped yet"
        );

        let cut = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nbody";
        deliver_to_backend(&mut mux, BACKEND, &mut backend, cut);
        backend
            .shutdown(std::net::Shutdown::Both)
            .expect("the backend must close");
        mux.update_readiness(BACKEND, Ready::READABLE | Ready::HUP);
        mux.update_readiness(Token(0), Ready::WRITABLE);
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while h2_reset_codes(&received, 1).is_empty() {
            assert!(
                Instant::now() < deadline,
                "premise: the upload must be reset"
            );
            assert_eq!(counted_ready_pass(&mut mux), (SessionResult::Continue, 0));
            drain_into(&mut client, &mut received);
        }

        answer_with_a_page(&mut mux, slots[1]);
        mux.update_readiness(Token(0), Ready::WRITABLE);
        assert_eq!(
            counted_ready_pass(&mut mux),
            (SessionResult::Close, 0),
            "the page is sent, and nothing else is due"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !h2_stream_ended(&received, 3) {
            assert!(
                Instant::now() < deadline,
                "the client must have its answer, got {:?}",
                h2_frames(&received)
            );
            drain_into(&mut client, &mut received);
        }
        assert!(!h2_stream_data(&received, 3).is_empty(), "the whole page");
    }

    /// The same end over TLS, where one read answers the last octets of the
    /// client together with its `close_notify`. Those octets were taken for a
    /// frame under way, whose rest was waited for.
    ///
    /// TO SEE THIS RED: as for `an_answer_does_not_wait_for_the_end_of_a_dropped_frame`.
    #[test]
    fn a_dropped_frame_ends_with_the_last_octets_of_a_tls_client() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (socket, mut wire, mut client) = h2::tests::handshaken_front_rustls();
        let mut mux = h2_mux_past_its_preface_over(&pool, socket);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut requests = h2_get_frame(&mut encoder, 1, b"/over");
        requests.extend(h2_get_frame(&mut encoder, 3, b"/page"));
        client.writer().write_all(&requests).expect("room for it");
        client.write_tls(&mut wire).expect("the client must send");
        test_support::wait_for_input(mux.frontend.socket());
        let slots = read_h2_requests(&mut mux, &mut std::io::sink(), &[], 2);

        // Ten of the hundred octets of DATA behind the end of a request, and the
        // end of the client, in one segment.
        let mut late = vec![0, 0, 100, 0, 0, 0, 0, 0, 1];
        late.resize(9 + 10, b'd');
        client.writer().write_all(&late).expect("room for it");
        client.send_close_notify();
        let mut segment = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut segment).expect("a vector takes it");
        }
        wire.write_all(&segment).expect("the client must send");
        test_support::wait_for_input(mux.frontend.socket());
        let events = Ready::READABLE | Ready::WRITABLE;
        // As `HttpsSession::update_readiness` does.
        let socket = mux.frontend.socket_handler_mut();
        socket.readiness_delivered(events);
        let result = pass(&mut mux, Token(0), events);
        assert_eq!(result, SessionResult::Continue, "one answer is due");

        answer_with_a_page(&mut mux, slots[1]);
        let result = pass(&mut mux, Token(0), Ready::WRITABLE);
        assert_eq!(result, SessionResult::Close, "nothing is due any more");

        wire.set_nonblocking(false)
            .and_then(|()| wire.set_read_timeout(Some(Duration::from_secs(5))))
            .expect("the client waits for its answer, and not for ever");
        let mut received = Vec::new();
        while !h2_stream_ended(&received, 3) {
            client
                .read_tls(&mut wire)
                .expect("the client must have its answer");
            client.process_new_packets().expect("whole records");
            let mut chunk = [0u8; 4096];
            while let Ok(size @ 1..) = std::io::Read::read(&mut client.reader(), &mut chunk) {
                received.extend_from_slice(&chunk[..size]);
            }
        }
        assert!(!h2_stream_data(&received, 3).is_empty(), "the whole page");
    }

    /// The same end over TLS behind the last answer of a worker that stops. The read of
    /// those last octets is the only one that tells of it, and the last GOAWAY waited for
    /// nothing else.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::handle_read`
    /// (`crates/proto/src/protocol/mux/h2.rs`), call `ConnectionH2::end_input` for a read
    /// without an octet alone.
    #[test]
    fn a_drain_ends_with_the_last_octets_of_a_tls_client() {
        use std::io::Write;

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (socket, mut wire, mut client) = h2::tests::handshaken_front_rustls();
        let mut mux = h2_mux_past_its_preface_over(&pool, socket);
        let mut say =
            |mux: &mut Mux<crate::over_mio::FrontRustls, _>, octets: &[u8], over: bool| {
                client.writer().write_all(octets).expect("room for it");
                if over {
                    client.send_close_notify();
                }
                // One segment, whatever the number of records.
                let mut segment = Vec::new();
                while client.wants_write() {
                    client.write_tls(&mut segment).expect("a vector takes it");
                }
                wire.write_all(&segment).expect("the client must send");
                test_support::wait_for_input(mux.frontend.socket());
                let socket = mux.frontend.socket_handler_mut();
                socket.readiness_delivered(Ready::READABLE);
            };
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut requests = h2_get_frame(&mut encoder, 1, b"/over");
        requests.extend(h2_get_frame(&mut encoder, 3, b"/page"));
        say(&mut mux, &requests, false);
        let slots = read_h2_requests(&mut mux, &mut std::io::sink(), &[], 2);

        // Ten of the hundred octets of DATA behind the end of a request.
        let mut late = vec![0, 0, 100, 0, 0, 0, 0, 0, 1];
        late.resize(9 + 10, b'd');
        say(&mut mux, &late, false);
        let events = Ready::READABLE | Ready::WRITABLE;
        assert_eq!(pass(&mut mux, Token(0), events), SessionResult::Continue);
        assert!(mux.frontend.is_discarding(), "premise: it is dropped");
        assert!(!mux.shutting_down(), "one answer is due");
        answer_with_a_page(&mut mux, slots[1]);
        let result = pass(&mut mux, Token(0), Ready::WRITABLE);
        assert_eq!(result, SessionResult::Continue, "the rest is to come");
        assert!(!mux.shutting_down(), "the rest is to come");

        say(&mut mux, &[b'd'; 10], true);
        let result = pass(&mut mux, Token(0), Ready::READABLE);
        assert_eq!(result, SessionResult::Close, "nothing is due any more");

        wire.set_nonblocking(false)
            .and_then(|()| wire.set_read_timeout(Some(Duration::from_secs(5))))
            .expect("the client waits for what was said, and not for ever");
        let mut received = Vec::new();
        while !is_drained(&received) {
            let size = client.read_tls(&mut wire).expect("the end must come");
            assert_ne!(
                size,
                0,
                "the last GOAWAY, behind {:?}",
                h2_goaways(&received)
            );
            client.process_new_packets().expect("whole records");
            let mut chunk = [0u8; 4096];
            while let Ok(size @ 1..) = std::io::Read::read(&mut client.reader(), &mut chunk) {
                received.extend_from_slice(&chunk[..size]);
            }
        }
        assert!(h2_stream_ended(&received, 3), "the whole page");
        assert_eq!(h2_goaways(&received), drained_after(3));
    }

    /// The rest of an upload that is already answered is read and dropped: it
    /// moves nothing out. A client that sends it in small frames, thousands of
    /// which wait in its socket, gives a pass more to read than the loop budget
    /// allows. That is the client's work, not a spin: the pass yields, and the
    /// connection stays open for its other streams.
    ///
    /// A frame takes two iterations, its header then its payload, so 6,000
    /// frames are more than one pass may read. One byte each, they fit the
    /// buffer of their stream.
    ///
    /// TO SEE THIS RED: make `Context::stream_bytes_moved` answer
    /// `self.stream_bytes_out`. The pass that reads the frames closes the
    /// session and counts `http.infinite_loop.error`.
    #[test]
    fn an_answered_upload_in_small_frames_yields_at_the_loop_limit() {
        use std::io::Write;

        const FRAMES: usize = 6_000;
        const BUFFER: usize = 16_384;
        const {
            assert!(2 * FRAMES > MAX_LOOP_ITERATIONS as usize);
            assert!(FRAMES < BUFFER);
        }

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, BUFFER)));
        let (mut mux, mut front_peer) = h2_mux_past_preface(&pool);
        // Room for the whole upload between the client and sozu.
        socket2::SockRef::from(mux.frontend.socket())
            .set_recv_buffer_size(4 << 20)
            .expect("the frontend receive buffer must be settable");
        socket2::SockRef::from(&front_peer)
            .set_send_buffer_size(4 << 20)
            .expect("the client send buffer must be settable");

        let (mut encoder, _backend) = answered_upload(&mut mux, &mut front_peer, true);
        let bytes_out = mux.context.stream_bytes_out;

        // The client had sent all of its body before it read the response.
        let frame = [0, 0, 1, 0, 0, 0, 0, 0, 1, b'u'];
        let mut body: &[u8] = &frame.repeat(FRAMES);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !body.is_empty() {
            match front_peer.write(body) {
                Ok(size) => body = &body[size..],
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "premise: the kernel must hold the whole upload, {} bytes are left",
                        body.len()
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("the client failed to write: {e}"),
            }
        }
        std::thread::sleep(Duration::from_millis(20));

        LOOP_LIMIT_HITS.with(|hits| hits.set(0));
        mux.frontend.readiness_mut().event.insert(Ready::READABLE);
        ready_pass(&mut mux);
        assert!(
            mux.take_loop_budget_yield(),
            "the frames must be more than one pass reads, or this test proves nothing"
        );
        // What `Worker::resume_yielded_sessions` does: no new event.
        ready_pass(&mut mux);
        assert!(
            !mux.take_loop_budget_yield(),
            "the second pass must read the rest of the frames"
        );
        assert_eq!(
            LOOP_LIMIT_HITS.with(|hits| hits.get()),
            0,
            "a pass that reads what the client sent is not an infinite loop"
        );
        assert_eq!(
            mux.context.stream_bytes_out, bytes_out,
            "premise: the body of an answered request goes nowhere"
        );

        // The connection still serves its client.
        let next = h2_get_frame(&mut encoder, 3, b"/next");
        read_h2_requests(&mut mux, &mut front_peer, &next, 1);
    }

    /// The same exchange from a client that shut its write side after its
    /// request.
    #[test]
    fn a_half_closed_slow_client_receives_the_whole_response_of_a_backend_that_closed() {
        let (received, expected, first, hits) = slow_client_after_backend_close(true);
        assert_eq!(
            hits, 0,
            "every pass must stop once nothing can progress, not at the loop limit"
        );
        assert_ne!(
            first,
            SessionResult::Close,
            "the first pass must wait for the client, not close"
        );
        assert_eq!(received, expected, "the client must receive the whole body");
    }

    /// At the loop limit, a response still queued in an H1 frontend's stream
    /// buffer is not dropped: the session waits for the client's next
    /// writable event instead of closing. A plain-TCP H1 frontend's
    /// connection-level `has_pending_write()` is false whatever its stream
    /// holds, which is what the limit used to check (sozu-proxy/sozu#1819).
    ///
    /// TO SEE THIS RED: make `Mux::wait_for_client_at_loop_limit` compute
    /// `output_queued` from `self.frontend.has_pending_write()` alone.
    #[test]
    fn the_loop_limit_waits_for_the_client_while_a_stream_holds_its_response() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        mux.context.streams[0].state = StreamState::Linked(Token(1));
        mux.context.streams[0]
            .back
            .push_out(kawa::Store::Static(b"the end of the body"));
        mux.frontend.readiness_mut().event = Ready::WRITABLE;
        assert!(
            !mux.frontend.has_pending_write(),
            "premise: the connection itself has nothing pending"
        );

        assert!(
            mux.wait_for_client_at_loop_limit(),
            "a queued response must make the session wait, not close"
        );
        let readiness = mux.frontend.readiness();
        assert!(
            readiness.interest.is_writable() && !readiness.event.is_writable(),
            "the session waits for the next writable event, got {readiness:?}"
        );
    }

    /// Waiting at the loop limit is bounded: reaching it again with no byte
    /// written to the client since closes the session, while a client that
    /// drained some of the response in between is waited for again.
    ///
    /// TO SEE THIS RED: drop `progressed &&` from `output_queued` in
    /// `Mux::wait_for_client_at_loop_limit`. The second hit then waits again.
    #[test]
    fn a_second_loop_limit_without_progress_closes_the_session() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        mux.context.streams[0].state = StreamState::Linked(Token(1));
        mux.context.streams[0]
            .back
            .push_out(kawa::Store::Static(b"the end of the body"));

        assert!(
            mux.wait_for_client_at_loop_limit(),
            "the first hit with output queued waits for the client"
        );
        mux.context.client_bytes_out += 100;
        assert!(
            mux.wait_for_client_at_loop_limit(),
            "the client drained bytes since: the session waits again"
        );
        assert!(
            !mux.wait_for_client_at_loop_limit(),
            "no byte reached the client since the last hit: the session must close"
        );
    }

    /// Progress at the loop limit is read from the session's own count of
    /// bytes written to the client, not from the per-stream metrics, which
    /// `SessionMetrics::reset` zeroes when a stream ends and its slot is
    /// reused.
    ///
    /// TO SEE THIS RED: compute `bytes_out` in
    /// `Mux::wait_for_client_at_loop_limit` as the sum of every stream's
    /// `metrics.bout` again. A slot reused between two hits then reads as
    /// progress when nothing was written, and as no progress when the new
    /// stream wrote exactly what the old one had.
    #[test]
    fn a_stream_slot_reused_between_two_loop_limits_does_not_fake_progress() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        mux.context.streams[0].state = StreamState::Linked(Token(1));
        mux.context.streams[0]
            .back
            .push_out(kawa::Store::Static(b"the end of the body"));
        mux.context.streams[0].metrics.bout = 100;
        mux.context.client_bytes_out = 100;
        assert!(
            mux.wait_for_client_at_loop_limit(),
            "the first hit with output queued waits for the client"
        );

        // The stream ends and its slot is reused before anything is written.
        mux.context.streams[0].metrics.reset();
        assert!(
            !mux.wait_for_client_at_loop_limit(),
            "a reset metric is not progress: the session must close"
        );

        // A fresh session state: the new stream writes as much as the old one
        // had, which is progress.
        let (mut mux, _frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        mux.context.streams[0].state = StreamState::Linked(Token(1));
        mux.context.streams[0]
            .back
            .push_out(kawa::Store::Static(b"the end of the body"));
        mux.context.streams[0].metrics.bout = 100;
        mux.context.client_bytes_out = 100;
        assert!(mux.wait_for_client_at_loop_limit(), "the first hit waits");
        mux.context.streams[0].metrics.reset();
        mux.context.streams[0].metrics.bout = 100;
        mux.context.client_bytes_out += 100;
        assert!(
            mux.wait_for_client_at_loop_limit(),
            "the reused slot wrote 100 bytes since: the session waits again"
        );
    }

    /// At the loop limit, a session with nothing queued for the client is
    /// closed: the limit stays a safety bound. Bytes left in a stream slot
    /// that is no longer open are not owed to the client.
    #[test]
    fn the_loop_limit_closes_a_session_with_nothing_queued() {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        mux.context.streams[0].state = StreamState::Recycle;
        mux.context.streams[0]
            .back
            .push_out(kawa::Store::Static(b"a recycled slot's leftover"));
        assert!(
            !mux.wait_for_client_at_loop_limit(),
            "nothing queued: the session must close"
        );
    }

    // ── no write-side shutdown once the peer has closed ────────────────

    /// Close a mux holding one backend whose readiness is `event` and whose
    /// status is `status`, and return the `shutdown(SHUT_WR)` calls the close
    /// issued together with what the backend peer then observed.
    fn backend_shutdowns_of_a_close(
        event: Ready,
        status: BackendStatus,
        peer_sends_fin: bool,
    ) -> (usize, bool) {
        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let (mut mux, _frontend_peer) = h1_mux_with_idle_stream(&pool, Duration::from_secs(60));
        mux.context.streams[0].metrics.reset();
        let (mut connection, mut backend_peer) =
            test_backend_connection(&mut mux, Duration::from_secs(30));
        if peer_sends_fin {
            backend_peer
                .shutdown(std::net::Shutdown::Write)
                .expect("the backend peer must send its FIN");
        }
        *connection.position_mut() = match connection.position() {
            Position::Client(cluster_id, backend, _) => {
                Position::Client(cluster_id.clone(), backend.clone(), status)
            }
            Position::Server => unreachable!("new_h1_client builds a client"),
        };
        connection.readiness_mut().event = event;
        mux.router.backends.insert(Token(1), connection);

        let proxy: Rc<RefCell<dyn L7Proxy<SessionTcpStream>>> =
            Rc::new(RefCell::new(RemoveOnlyProxy));
        let mut metrics = SessionMetrics::new(None);
        let before = shutdown_writes();
        mux.close(proxy, &mut metrics);
        let shutdowns = shutdown_writes() - before;
        // The descriptor closes when the mux drops, as it does with its
        // session in production.
        drop(mux);
        let (_, saw_fin) = drain_peer(&mut backend_peer, &[]);
        (shutdowns, saw_fin)
    }

    /// Issue #1603: `Mux::close` skips `shutdown(SHUT_WR)` on a backend that
    /// has already closed, and the backend still gets its FIN from the close.
    ///
    /// The peer in the first case half-closed and is still reading: that is
    /// the peer the skipped shutdown could have mattered to, and the FIN it
    /// observes comes from `close(2)` alone.
    ///
    /// TO SEE THIS RED: make `shutdown_write` ignore `peer_closed`. The first
    /// assertion then fails with `left: 1`, `right: 0`.
    #[test]
    fn mux_close_skips_the_backend_shutdown_once_the_backend_closed() {
        let (shutdowns, saw_fin) =
            backend_shutdowns_of_a_close(Ready::HUP, BackendStatus::Connected, true);
        assert_eq!(
            shutdowns, 0,
            "a backend whose FIN was seen must not be shut down before its close"
        );
        assert!(
            saw_fin,
            "the close alone must still deliver the FIN to a half-closed peer"
        );
    }

    /// The other half of #1603: a backend that has NOT closed keeps its
    /// `shutdown(SHUT_WR)` and observes the FIN — including one sozu itself
    /// is dropping, whose readiness `force_disconnect` overwrote with HUP.
    #[test]
    fn mux_close_keeps_the_backend_shutdown_while_the_backend_is_there() {
        for (event, status, why) in [
            (
                Ready::READABLE | Ready::WRITABLE,
                BackendStatus::Connected,
                "a live backend",
            ),
            (
                Ready::HUP,
                BackendStatus::Disconnecting,
                "a backend force_disconnect marked with HUP",
            ),
        ] {
            let (shutdowns, saw_fin) = backend_shutdowns_of_a_close(event, status, false);
            assert_eq!(shutdowns, 1, "{why} must keep its shutdown(SHUT_WR)");
            assert!(saw_fin, "{why} must observe the FIN");
        }
    }
}
