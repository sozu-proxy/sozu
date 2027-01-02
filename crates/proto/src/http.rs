use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, hash_map::Entry},
    io::ErrorKind,
    net::SocketAddr,
    os::fd::RawFd,
    rc::{Rc, Weak},
    str::from_utf8_unchecked,
    time::{Duration, Instant},
};

use rusty_ulid::Ulid;
use sozu_command::{
    listener_key::ListenerKey,
    logging::CachedTags,
    proto::command::{
        Cluster, ForwardedHeaders, HttpListenerConfig, ListenerType, RemoveListener,
        RequestHttpFrontend, UpdateHttpListenerConfig, WorkerRequest, WorkerResponse,
        request::RequestType,
    },
    ready::Ready,
    response::HttpFrontend,
    state::{
        ClusterId, validate_forwarded_headers, validate_h2_flood_knobs_http,
        validate_h2_stream_read_grace_patch, validate_proxy_protocol_trusted_sources,
        validate_proxy_protocol_trusted_sources_patch, validate_sozu_id_header,
    },
};

use crate::metrics::names;
use crate::{
    AcceptError, FrontendFromRequestError, FrontendSilence, Http1Exchange, Interest,
    L7ListenerHandler, L7Proxy, ListenerError, ListenerHandler, Protocol, ProxyConfiguration,
    ProxyError, ProxySession, SessionIsToBeClosed, SessionMetrics, SessionResult,
    StateMachineBuilder, StateResult, Token,
    backends::BackendMap,
    clock,
    listen_socket::ListenSockets,
    pool::Pool,
    protocol::{
        Pipe, SessionState,
        h2c::{H2cPrefaceSniff, PrefaceVerdict},
        http::{
            answers::HttpAnswers,
            parser::{Method, hostname_and_port},
        },
        mux::{self, MuxClear, idle_backends::IdleBackends},
        proxy_protocol::{expect::ExpectProxyProtocol, source::ProxySourceGate},
    },
    router::{HstsOrigin, RequestHeaders, RouteResult, Router, RouterError},
    runtime::WorkerNetwork,
    server::{ListenToken, SessionManager},
    timer::TimeoutContainer,
    transport::{HttpStream, Named, Network},
};

#[derive(PartialEq, Eq)]
pub enum SessionStatus {
    Normal,
    DefaultAnswer,
}

StateMachineBuilder! {
    /// The various Stages of an HTTP connection:
    ///
    /// 1. optional (ExpectProxyProtocol)
    /// 2. optional (H2cPrefaceSniff), only with `h2c_prior_knowledge`
    /// 3. HTTP (via Mux in H1 mode, or H2 mode after an h2c preface)
    /// 4. WebSocket (passthrough), only from HTTP/1.1
    ///
    /// The connections of a session are of the same type `S`.
    enum HttpStateMachine<S: HttpStream> impl SessionState {
        Expect(ExpectProxyProtocol<S>),
        Sniff(H2cPrefaceSniff<S>),
        Mux(MuxClear<S>),
        WebSocket(Pipe<S::Named, HttpListener, S>),
    }
}

impl<S: HttpStream> HttpStateMachine<S> {
    fn front_socket(&mut self) -> &mut S {
        match self {
            HttpStateMachine::Expect(expect) => &mut expect.frontend,
            HttpStateMachine::Sniff(sniff) => &mut sniff.frontend,
            HttpStateMachine::Mux(mux) => mux.frontend.socket_handler_mut().as_mut(),
            HttpStateMachine::WebSocket(pipe) => pipe.front_socket_handler_mut().as_mut(),
            HttpStateMachine::FailedUpgrade(_) => unreachable!(),
        }
    }
}

/// Module-level prefix for log lines emitted from this file when no session
/// is in scope. Produces a bold bright-white `HTTP` label in colored mode.
/// Used by [`HttpProxy`] / [`HttpListener`] callbacks (notify, add_cluster,
/// add_*_frontend, accept, soft_stop, hard_stop, etc.) which own a token map
/// keyed by listener and have no `frontend_token` of their own.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = sozu_command::logging::ansi_palette();
        format!("{open}HTTP{reset}\t >>>", open = open, reset = reset)
    }};
}

/// Per-session prefix for log lines emitted with an [`HttpSession`] in
/// scope. Renders the canonical `\tHTTP\tSession(...)\t >>>` envelope from
/// the session's `frontend_token` (mirrors the bracket convention used by
/// `MUX-*`, `RUSTLS`, `PIPE`). Operators can grep-correlate against the
/// token id across log lines for the same H1 connection.
macro_rules! log_context {
    ($self:expr) => {{
        let (open, reset, grey, gray, white) = sozu_command::logging::ansi_palette();
        format!(
            "{open}HTTP{reset}\t{grey}Session{reset}({gray}frontend{reset}={white}{frontend}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            frontend = $self.frontend_token.0,
        )
    }};
}

/// HTTP Session to insert in the SessionManager
///
/// 1 session <=> 1 HTTP connection (client to sozu)
///
/// It runs on the network `N`: the sockets of the kernel in a worker.
pub struct HttpSession<N: Network<Stream: HttpStream>> {
    configured_backend_timeout: Duration,
    configured_connect_timeout: Duration,
    configured_frontend_timeout: Duration,
    frontend_token: Token,
    last_event: Instant,
    listener: Rc<RefCell<HttpListener>>,
    metrics: SessionMetrics,
    pool: Weak<RefCell<Pool>>,
    proxy: Rc<RefCell<HttpProxy<N>>>,
    state: HttpStateMachine<N::Stream>,
    has_been_closed: bool,
    /// The listener's `h2c_prior_knowledge`, read once at accept: whether
    /// the session sniffs for the HTTP/2 preface before building its mux.
    h2c_prior_knowledge: bool,
    /// Whether the client has sent anything yet. An HTTP client speaks first
    /// in every state (PROXY header, h2c preface, request), so the session is
    /// silent from accept until its frontend first turns readable.
    silence: FrontendSilence,
    /// The pass of a soft stop that left this connection one more turn, once
    /// its time to send its next request was over (`SoftStopDrain::for_http1`).
    last_turn: Option<Instant>,
}

impl<N: Network<Stream: HttpStream> + 'static> HttpSession<N> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        configured_backend_timeout: Duration,
        configured_connect_timeout: Duration,
        configured_frontend_timeout: Duration,
        configured_request_timeout: Duration,
        expect_proxy: bool,
        h2c_prior_knowledge: bool,
        listener: Rc<RefCell<HttpListener>>,
        pool: Weak<RefCell<Pool>>,
        proxy: Rc<RefCell<HttpProxy<N>>>,
        backends: Rc<RefCell<BackendMap>>,
        public_address: SocketAddr,
        sock: N::Stream,
        peer: SocketAddr,
        token: Token,
        wait_time: Duration,
    ) -> Result<Self, AcceptError> {
        let request_id = clock::ulid();
        let container_frontend_timeout = TimeoutContainer::new(configured_request_timeout, token);

        let state = if expect_proxy {
            trace!("{} starting in expect proxy state", log_module_context!());
            gauge_add!(names::protocol::PROXY_EXPECT, 1);

            HttpStateMachine::Expect(ExpectProxyProtocol::new(
                container_frontend_timeout,
                sock,
                token,
                request_id,
            ))
        } else if h2c_prior_knowledge {
            trace!(
                "{} starting in h2c preface sniff state",
                log_module_context!()
            );
            // Counted as HTTP from accept: the sniff and the mux it becomes
            // are one HTTP session, so `upgrade_sniff` moves no gauge.
            gauge_add!(names::protocol::HTTP, 1);
            HttpStateMachine::Sniff(H2cPrefaceSniff::new(
                container_frontend_timeout,
                sock,
                token,
                request_id,
                Some(peer),
                public_address,
                Ready::EMPTY,
            ))
        } else {
            // The address `accept(2)` returned. On an expect-proxy listener
            // the other branch ignores it: the session address comes from the
            // PROXY header at `upgrade_expect`.
            let session_address = Some(peer);
            let session_ulid = clock::ulid();
            let mux = mux::MuxSetup {
                frontend_token: token,
                context: mux::Context::new(
                    session_ulid,
                    pool.clone(),
                    listener.clone(),
                    session_address,
                    public_address,
                ),
                timeout: container_frontend_timeout,
                backends,
                configured_frontend_timeout,
                configured_backend_timeout,
                configured_connect_timeout,
            }
            .http1(sock.named(session_ulid, session_address), request_id)
            .ok_or(AcceptError::BufferCapacityReached)?;
            // Raised only once nothing can fail any more: a refused accept
            // builds no `HttpSession`, so no `close` would ever take the gauge
            // back down.
            gauge_add!(names::protocol::HTTP, 1);
            HttpStateMachine::Mux(mux)
        };

        // Invariant: `create_session` allocates `token` from the session slab
        // and registers the frontend socket under it before constructing us.
        // A session whose frontend token aliased the listen-socket token (0)
        // would route listener readiness into a session — a state-machine bug.
        // (`Token(0)` is reserved in real workers; the test harness in this
        // file builds listeners directly without going through `new`.)
        debug_assert_eq!(
            state.marker() as u8,
            if expect_proxy {
                StateMarker::Expect as u8
            } else if h2c_prior_knowledge {
                StateMarker::Sniff as u8
            } else {
                StateMarker::Mux as u8
            },
            "constructed state must match the expect_proxy / h2c_prior_knowledge branch"
        );
        // The freshly-built state can never be a FailedUpgrade: that marker
        // only appears after a real upgrade attempt drains the state via
        // `take()`. Catch a future refactor that constructs one by accident.
        debug_assert!(
            !state.failed(),
            "a newly created session must not start in FailedUpgrade"
        );

        let metrics = SessionMetrics::new(Some(wait_time));
        let session = HttpSession {
            configured_backend_timeout,
            configured_connect_timeout,
            configured_frontend_timeout,
            frontend_token: token,
            has_been_closed: false,
            h2c_prior_knowledge,
            silence: FrontendSilence::new(clock::now()),
            last_turn: None,
            last_event: clock::now(),
            listener,
            metrics,
            pool,
            proxy,
            state,
        };
        debug_assert_eq!(
            session.frontend_token, token,
            "frontend token must be the slab token used for registration"
        );
        #[cfg(debug_assertions)]
        session.check_invariants();
        Ok(session)
    }

    /// Full cross-field invariant sweep for the session state machine, used as
    /// a run-to-completion postcondition. Compiled out in release.
    ///
    /// Strong invariants asserted here:
    /// - the frontend token is always present (slab key is never sentinel);
    /// - once `close()` has run the state has been drained / cancelled, so the
    ///   session is terminal and must not be re-driven (callers gate on the
    ///   returned `SessionIsToBeClosed`);
    /// - the live state marker is one of the four legal stages — the
    ///   `FailedUpgrade` marker is only transient (between `take()` and the
    ///   `close()` that immediately follows a failed upgrade), so it is the
    ///   single tolerated exception on a still-open session.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        let marker = self.state.marker();
        debug_assert!(
            matches!(
                marker,
                StateMarker::Expect
                    | StateMarker::Sniff
                    | StateMarker::Mux
                    | StateMarker::WebSocket
            ),
            "session marker must be a legal stage (Expect/Sniff/Mux/WebSocket), got {marker:?}"
        );
        // The sniff stage exists only on an `h2c_prior_knowledge` session.
        debug_assert!(
            !matches!(marker, StateMarker::Sniff) || self.h2c_prior_knowledge,
            "a session without h2c_prior_knowledge must never sniff"
        );
        // A failed state is only ever observed transiently between a failed
        // upgrade and the close() that reaps it; if it survives to a postcondition
        // sweep on a not-yet-closed session, a close path was skipped.
        debug_assert!(
            !self.state.failed() || self.has_been_closed,
            "FailedUpgrade state must be reaped by close(), never left live"
        );
    }

    pub fn upgrade(&mut self) -> SessionIsToBeClosed {
        debug!("{} upgrade", log_context!(self));
        // Record the stage we are leaving so we can assert the transition is
        // legal (no stage-skipping) after the handoff resolves. `take()`
        // installs a `FailedUpgrade(marker)` placeholder carrying this same
        // marker, so the session is never left in a half-moved state if an
        // upgrade_* helper bails out.
        let from_marker = self.state.marker();
        let new_state = match self.state.take() {
            HttpStateMachine::Mux(mux) => self.upgrade_mux(mux),
            HttpStateMachine::Expect(expect) => self.upgrade_expect(expect),
            HttpStateMachine::Sniff(sniff) => self.upgrade_sniff(sniff),
            HttpStateMachine::WebSocket(ws) => self.upgrade_websocket(ws),
            HttpStateMachine::FailedUpgrade(_) => {
                // Reaching this arm means a prior upgrade already returned
                // `None` and the session should have been closed. Fall back
                // to closing cleanly instead of panicking the worker.
                error!(
                    "{} upgrade called on FailedUpgrade state; closing session",
                    log_context!(self)
                );
                None
            }
        };

        match new_state {
            Some(state) => {
                // Legal transitions only: Expect→Mux, Expect→Sniff, Sniff→Mux,
                // Mux→WebSocket, or the WebSocket self-loop (upgrade_websocket
                // is a no-op guard). Any other pair means a stage was skipped
                // or reversed.
                debug_assert!(
                    matches!(
                        (from_marker, state.marker()),
                        (StateMarker::Expect, StateMarker::Mux)
                            | (StateMarker::Expect, StateMarker::Sniff)
                            | (StateMarker::Sniff, StateMarker::Mux)
                            | (StateMarker::Mux, StateMarker::WebSocket)
                            | (StateMarker::WebSocket, StateMarker::WebSocket)
                    ),
                    "illegal protocol-upgrade transition {from_marker:?} -> {:?}",
                    state.marker()
                );
                debug_assert!(
                    !state.failed(),
                    "a successful upgrade must not install a FailedUpgrade state"
                );
                self.state = state;
                #[cfg(debug_assertions)]
                self.check_invariants();
                false
            }
            // The state stays FailedUpgrade, but the Session should be closed right after
            None => {
                // On failure `take()` left a FailedUpgrade placeholder behind;
                // the caller must close the session on the returned `true`, so we
                // do not run the still-open invariant sweep here.
                debug_assert!(
                    self.state.failed(),
                    "a failed upgrade must leave the session in FailedUpgrade"
                );
                true
            }
        }
    }

    fn upgrade_expect(
        &mut self,
        expect: ExpectProxyProtocol<N::Stream>,
    ) -> Option<HttpStateMachine<N::Stream>> {
        debug!("{} switching to HTTP", log_context!(self));
        match expect
            .addresses
            .as_ref()
            .map(|add| (add.destination(), add.source()))
        {
            Some((Some(public_address), Some(session_address))) if self.h2c_prior_knowledge => {
                // The PROXY header was read to its exact length, so the
                // client's first application byte is the next one in the
                // socket: the sniff sees exactly what it would without PROXY.
                let sniff = H2cPrefaceSniff::new(
                    expect.container_frontend_timeout,
                    expect.frontend,
                    self.frontend_token,
                    expect.request_id,
                    Some(session_address),
                    public_address,
                    expect.frontend_readiness.event,
                );
                debug_assert_eq!(
                    sniff.frontend_token, self.frontend_token,
                    "expect upgrade must preserve the frontend token"
                );
                debug_assert!(sniff.verdict.is_none(), "a fresh sniff has not decided yet");
                // Gauge pairing: leave PROXY_EXPECT, enter HTTP — the same
                // pair as the Expect→Mux handoff below.
                gauge_add!(names::protocol::PROXY_EXPECT, -1);
                gauge_add!(names::protocol::HTTP, 1);
                Some(HttpStateMachine::Sniff(sniff))
            }
            Some((Some(public_address), Some(session_address))) => {
                let setup = self.mux_setup(
                    Some(session_address),
                    public_address,
                    expect.container_frontend_timeout,
                );
                let front_stream = expect
                    .frontend
                    .named(setup.context.session_ulid, Some(session_address));
                let Some(mut mux) = setup.http1(front_stream, expect.request_id) else {
                    error!(
                        "{} expect upgrade failed: could not create stream",
                        log_context!(self)
                    );
                    return None;
                };
                mux.frontend.readiness_mut().event = expect.frontend_readiness.event;

                // The Expect→Mux handoff must carry the session's frontend
                // token across unchanged: the slab slot and epoll registration
                // are keyed by it, so a mismatch would misroute readiness.
                debug_assert_eq!(
                    mux.frontend_token, self.frontend_token,
                    "expect upgrade must preserve the frontend token"
                );
                // Fresh Mux: exactly one stream was just created above, and no
                // backend is connected yet (back token is set iff linked).
                debug_assert_eq!(
                    mux.context.streams.len(),
                    1,
                    "a freshly upgraded Mux owns exactly the request stream"
                );

                // Gauge pairing: this connection leaves PROXY_EXPECT and enters
                // HTTP. The two adjustments must stay together so the live-state
                // gauges sum to the session count (no double-count, no leak).
                gauge_add!(names::protocol::PROXY_EXPECT, -1);
                gauge_add!(names::protocol::HTTP, 1);
                Some(HttpStateMachine::Mux(mux))
            }
            _ => {
                debug!(
                    "{} expect upgrade failed: bad header {:?}",
                    log_context!(self),
                    expect.addresses
                );
                None
            }
        }
    }

    /// Build the mux the preface sniff decided on: an H2 server frontend
    /// for an h2c prior-knowledge connection, the usual H1 one otherwise.
    ///
    /// Mirrors the post-ALPN dispatch of `HttpsSession::upgrade_handshake`
    /// (`crates/proto/src/https.rs`): only the H1 branch creates its request stream
    /// up front, the H2 server creates one per HEADERS frame, and the H2
    /// knobs (flood thresholds, connection tuning, stream idle timeout,
    /// graceful shutdown deadline) come from the same listener accessors.
    /// No TLS metadata is stamped, so `tls_alpn` / `tls_server_name` stay
    /// `None` and the context's protocol stays `Protocol::HTTP` (scheme,
    /// `X-Forwarded-Proto` and `Forwarded: proto` all read `http`).
    fn upgrade_sniff(
        &mut self,
        sniff: H2cPrefaceSniff<N::Stream>,
    ) -> Option<HttpStateMachine<N::Stream>> {
        let verdict = sniff.verdict;
        debug!(
            "{} preface sniff decided {:?}, switching to the mux",
            log_context!(self),
            verdict
        );
        if !matches!(verdict, Some(PrefaceVerdict::H2 | PrefaceVerdict::Http1)) {
            error!(
                "{} upgrade_sniff: the sniff upgraded without a verdict ({:?}), closing",
                log_context!(self),
                verdict
            );
            return None;
        }

        // The entry armed at accept goes with it: the request timeout that
        // bounded the sniff keeps running for the first request.
        let setup = self.mux_setup(
            sniff.session_address,
            sniff.public_address,
            sniff.container_frontend_timeout,
        );
        let front_stream = sniff
            .frontend
            .named(setup.context.session_ulid, sniff.session_address);
        let mux = if verdict == Some(PrefaceVerdict::H2) {
            setup.http2(front_stream)
        } else {
            setup.http1(front_stream, sniff.request_id)
        };
        let Some(mut mux) = mux else {
            error!(
                "{} h2c sniff upgrade failed: no buffer left for {:?}",
                log_context!(self),
                verdict
            );
            return None;
        };
        // The sniff only peeked: the bytes it decided on are still queued and
        // raise no new edge, so the mux must start READABLE or it waits for a
        // segment that may never come. WRITABLE because the H2 server owes
        // its SETTINGS whatever the peer does next and the socket's first
        // WRITABLE edge was delivered to the sniff — the same reasoning as
        // `upgraded_frontend_events` (`crates/proto/src/https.rs`). Everything else
        // the sniff observed (HUP, WRITE_CLOSED) carries over unchanged.
        let events = &mut mux.frontend.readiness_mut().event;
        events.insert(sniff.frontend_readiness.event | Ready::READABLE | Ready::WRITABLE);
        debug_assert!(
            events.is_readable() && events.is_writable(),
            "the upgraded mux frontend must be armed READABLE and WRITABLE"
        );
        // Only the H1 branch owns a stream before the first request.
        debug_assert_eq!(
            mux.context.streams.len(),
            usize::from(verdict == Some(PrefaceVerdict::Http1)),
            "the H1 mux owns exactly its request stream, the H2 mux none yet"
        );

        Some(HttpStateMachine::Mux(mux))
    }

    /// What a mux starts with once the first state of this session is over.
    fn mux_setup(
        &self,
        session_address: Option<SocketAddr>,
        public_address: SocketAddr,
        timeout: TimeoutContainer,
    ) -> mux::MuxSetup<HttpListener> {
        mux::MuxSetup {
            frontend_token: self.frontend_token,
            context: mux::Context::new(
                clock::ulid(),
                self.pool.clone(),
                self.listener.clone(),
                session_address,
                public_address,
            ),
            timeout,
            backends: Rc::clone(&self.proxy.borrow().backends),
            configured_frontend_timeout: self.configured_frontend_timeout,
            configured_backend_timeout: self.configured_backend_timeout,
            configured_connect_timeout: self.configured_connect_timeout,
        }
    }

    fn upgrade_mux(&mut self, mux: MuxClear<N::Stream>) -> Option<HttpStateMachine<N::Stream>> {
        debug!("{} mux switching to ws", log_context!(self));
        let proxy: Rc<RefCell<dyn L7Proxy<Named<N>>>> = self.proxy.clone();
        let pipe = match Pipe::from_mux(mux, Protocol::HTTP, &proxy) {
            Ok(pipe) => pipe,
            Err(error) => {
                error!("{} {}", log_context!(self), error);
                return None;
            }
        };

        // http.active_requests was already decremented by generate_access_log()
        // in h1.rs when the 101 response was written (before MuxResult::Upgrade).
        //
        // Gauge pairing (Mux→WebSocket): leave HTTP, enter WS, and start
        // accounting one active websocket request. These three must move
        // together so the protocol gauges stay consistent with the session set.
        gauge_add!(names::protocol::HTTP, -1);
        gauge_add!(names::protocol::WS, 1);
        gauge_add!(names::websocket::ACTIVE_REQUESTS, 1);
        Some(HttpStateMachine::WebSocket(pipe))
    }

    fn upgrade_websocket(
        &self,
        ws: Pipe<Named<N>, HttpListener, N::Stream>,
    ) -> Option<HttpStateMachine<N::Stream>> {
        // what do we do here?
        error!(
            "{} upgrade called on WS, this should not happen",
            log_context!(self)
        );
        Some(HttpStateMachine::WebSocket(ws))
    }
}

impl<N: Network<Stream: HttpStream> + 'static> ProxySession for HttpSession<N> {
    fn close(&mut self) {
        if self.has_been_closed {
            return;
        }
        // Reaching here means we are about to do the one-and-only teardown.
        debug_assert!(
            !self.has_been_closed,
            "close past the guard must run on a not-yet-closed session"
        );

        trace!("{} closing HTTP session", log_context!(self));
        self.metrics.service_stop();

        // Restore gauges
        match self.state.marker() {
            StateMarker::Expect => gauge_add!(names::protocol::PROXY_EXPECT, -1),
            StateMarker::Sniff | StateMarker::Mux => gauge_add!(names::protocol::HTTP, -1),
            StateMarker::WebSocket => {
                gauge_add!(names::protocol::WS, -1);
                gauge_add!(names::websocket::ACTIVE_REQUESTS, -1);
            }
        }

        if self.state.failed() {
            match self.state.marker() {
                StateMarker::Expect => incr!(names::http::UPGRADE_EXPECT_FAILED),
                StateMarker::Sniff => incr!(names::http::UPGRADE_H2C_FAILED),
                StateMarker::Mux => incr!(names::http::UPGRADE_MUX_FAILED),
                StateMarker::WebSocket => incr!(names::http::UPGRADE_WS_FAILED),
            }
            // FailedUpgrade means the socket was consumed by a failed upgrade
            // attempt, so we can only close the state (no-op) and remove the
            // session — cancel_timeouts / front_socket are unreachable.
            self.state.close(self.proxy.clone(), &mut self.metrics);
            self.proxy.borrow().remove_session(self.frontend_token);
            self.has_been_closed = true;
            debug_assert!(
                self.has_been_closed,
                "failed-upgrade close path must mark the session closed"
            );
            return;
        }

        self.state.cancel_timeouts();
        // defer backend closing to the state
        self.state.close(self.proxy.clone(), &mut self.metrics);

        // Skipped once the client has closed its side: the close that follows
        // sends the same FIN or RST on its own (`mux::shutdown_write`).
        let peer_closed =
            matches!(&self.state, HttpStateMachine::Mux(mux) if mux.frontend_peer_closed());
        let front_socket = self.state.front_socket();
        // invariant: write-only shutdown — Shutdown::Both on a TLS frontend
        // discards the receive buffer and elicits TCP RST, truncating the
        // already-queued response. Canonical write-up: the `Shutdown::Write`
        // block of `HttpsSession::close` (`crates/proto/src/https.rs`). Backend sockets
        // follow the same discipline for symmetry.
        if let Err(e) = mux::shutdown_write(front_socket, peer_closed) {
            // error 107 NotConnected can happen when was never fully connected, or was already disconnected due to error
            if e.kind() != ErrorKind::NotConnected {
                error!(
                    "{} error shutting down front socket({:?}): {:?}",
                    log_context!(self),
                    front_socket,
                    e
                )
            }
        }

        // No `EPOLL_CTL_DEL` for the front socket: its only descriptor closes
        // when this session drops, which `shut_down_sessions_by_frontend_tokens`
        // (`crates/proto/src/server.rs`) does before the event loop's next `epoll_wait`,
        // and Linux removes a file from every epoll set on its last close.
        // That holds because nothing duplicates a session socket: no `dup` or
        // `try_clone`, no fork from a worker, and SCM_RIGHTS only carries
        // listeners. The explicit deregister was one syscall per connection
        // that bought nothing; see §11 of `doc/lifetime_of_a_session.md`.
        let proxy = self.proxy.borrow();
        proxy.remove_session(self.frontend_token);

        self.has_been_closed = true;
        debug_assert!(
            self.has_been_closed,
            "close must leave the session marked closed (idempotency latch)"
        );
    }

    fn timeout(&mut self, token: Token) -> SessionIsToBeClosed {
        match self.state.timeout(token, &mut self.metrics) {
            // The last write of a timer can be the one that gives a client the end
            // of its `101`.
            StateResult::Upgrade => self.upgrade(),
            state_result => state_result == StateResult::CloseSession,
        }
    }

    fn needs_ready_pass(&self) -> bool {
        match &self.state {
            HttpStateMachine::Mux(mux) => mux.needs_ready_pass(),
            // A timer of a tunnel closes the session, so this one began with the
            // timer: it has yet to look at what the mux left it.
            HttpStateMachine::WebSocket(_) => true,
            _ => false,
        }
    }

    fn yielded(&mut self) -> bool {
        match &mut self.state {
            HttpStateMachine::Mux(mux) => mux.yielded(),
            _ => false,
        }
    }

    fn protocol(&self) -> Protocol {
        Protocol::HTTP
    }

    fn update_readiness(&mut self, token: Token, events: Ready) {
        trace!(
            "{} token {:?} got event {}",
            log_context!(self),
            token,
            super::ready_to_string(events)
        );
        self.last_event = clock::now();
        self.metrics.wait_start();
        if token == self.frontend_token {
            self.silence.observe(events);
        }
        self.state.update_readiness(token, events);
    }

    fn ready(&mut self, session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
        self.metrics.service_start();

        let session_result =
            self.state
                .ready(session.clone(), self.proxy.clone(), &mut self.metrics);

        let to_be_closed = match session_result {
            SessionResult::Close => true,
            SessionResult::Continue => false,
            SessionResult::Upgrade => match self.upgrade() {
                false => self.ready(session),
                true => true,
            },
        };

        self.metrics.service_stop();
        // Run-to-completion postcondition: a session that is being kept alive
        // must still satisfy its cross-field invariants. When `to_be_closed`
        // is true the state may be a transient FailedUpgrade or already torn
        // down, so the sweep only applies to the still-open path.
        #[cfg(debug_assertions)]
        if !to_be_closed {
            self.check_invariants();
        }
        to_be_closed
    }

    fn shutting_down(&mut self) -> SessionIsToBeClosed {
        self.state.shutting_down()
    }

    /// A WebSocket pipe drains like a TCP session: it keeps forwarding until
    /// either peer closes it or the listener's `drain_timeout_seconds` has
    /// elapsed from the soft stop (`SoftStopDrain::for_pipe`,
    /// `crates/proto/src/lib.rs`). An HTTP/1.1 connection that had a request and
    /// has none now waits as long for the next one
    /// (`SoftStopDrain::for_http1`). One whose client has asked for nothing yet
    /// has the time of `Worker::first_request_by` (`crates/proto/src/server.rs`)
    /// instead, and comes here once it is over. Every other state answers as
    /// [`Self::shutting_down`] does: an HTTP/1.x response in flight and the
    /// streams of an HTTP/2 connection drain under their own rules.
    fn soft_stop_drain(&mut self, soft_stop_at: Instant, now: Instant) -> crate::SoftStopDrain {
        if matches!(self.state, HttpStateMachine::WebSocket(_)) {
            let drain_timeout = self.listener.borrow().drain_timeout();
            return crate::SoftStopDrain::for_pipe(
                crate::DrainedSession::WebSocket,
                drain_timeout,
                soft_stop_at,
                now,
            );
        }
        let grace = match self.awaits_first_request() {
            true => None,
            false => self.listener.borrow().idle_drain_timeout(),
        };
        let exchange = match &mut self.state {
            // Without a grace, nothing says that another request may come.
            HttpStateMachine::Mux(mux) if grace.is_some() => mux.announce_last_exchange(),
            _ => Http1Exchange::Other,
        };
        let state = &mut self.state;
        let verdict = crate::SoftStopDrain::for_http1(
            exchange,
            grace,
            soft_stop_at,
            now,
            &mut self.last_turn,
            || {
                let peeked = crate::transport::Transport::peek(state.front_socket(), &mut [0]);
                matches!(peeked, Ok(1..))
            },
        );
        if verdict.closes() && !self.shutting_down() {
            return crate::SoftStopDrain::Busy;
        }
        verdict
    }

    fn awaits_first_request(&self) -> bool {
        match &self.state {
            HttpStateMachine::Expect(_) | HttpStateMachine::Sniff(_) => true,
            HttpStateMachine::Mux(mux) => mux.awaits_first_request(),
            HttpStateMachine::WebSocket(_) | HttpStateMachine::FailedUpgrade(_) => false,
        }
    }

    fn targets(&self, target: &crate::SessionTarget) -> bool {
        self.state.targets(target)
    }

    fn last_event(&self) -> Instant {
        self.last_event
    }

    fn print_session(&self) {
        self.state.print_state("HTTP");
        error!("{} Metrics: {:?}", log_context!(self), self.metrics);
    }

    fn frontend_token(&self) -> Token {
        self.frontend_token
    }

    fn silent_since(&self) -> Option<Instant> {
        self.silence.since()
    }

    fn is_kept_idle(&self) -> bool {
        matches!(&self.state, HttpStateMachine::Mux(mux) if mux.is_kept_idle())
    }

    fn pool_buffers(&self) -> usize {
        self.state.pool_buffers()
    }

    fn buffers_to_serve(&self, http2_backends: bool) -> usize {
        self.state.buffers_to_serve(http2_backends)
    }
}

pub type Hostname = String;

/// Cleartext HTTP listener: HTTP/1.x, plus HTTP/2 by prior knowledge when
/// `h2c_prior_knowledge` is set.
///
/// # HTTP/2 over cleartext (h2c)
///
/// RFC 7540 §3.2 specified an `Upgrade: h2c` mechanism to negotiate HTTP/2
/// over a cleartext TCP connection, with a companion prior-knowledge
/// variant in §3.4 (RFC 9113 §3.3 keeps only the latter):
///
/// - No `Upgrade: h2c` handler, ever: Sōzu never responds `101 Switching
///   Protocols` with an HTTP/2 connection preface itself, and it does not
///   forward the upgrade either. `strip_h2c_upgrade`
///   (`crates/kawa/src/protocol/h1/connection.rs`) removes the `h2c` protocol from
///   `Upgrade`, every `HTTP2-Settings` field and the `Connection` options
///   that nominated them, so the backend answers in HTTP/1.1; other
///   `Upgrade` protocols, such as `websocket`, are forwarded, and a backend
///   101 must name only protocols the forwarded request offered. A backend 101
///   to an upgrade request offering only h2c (`requests_upgrade`, same
///   file), or one whose own `Upgrade` lists h2c
///   (`HttpContext::on_response_headers`,
///   `crates/proto/src/protocol/kawa_h1/editor.rs`), is refused with a
///   502, because it would hand the client
///   connection to that backend as a raw HTTP/2 tunnel past routing (h2c
///   smuggling). RFC 9113 deprecates the mechanism.
/// - Prior knowledge is opt-in per listener (`h2c_prior_knowledge`,
///   default `false`, sozu-proxy/sozu#1911). When set, the session starts in
///   `H2cPrefaceSniff` (`crates/proto/src/protocol/h2c.rs`), which peeks at the first
///   bytes without consuming them: the 24-byte
///   `PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n` preface makes the connection an
///   HTTP/2 frontend, exactly as ALPN `h2` does on `HttpsListener`, and
///   any diverging byte makes it HTTP/1.x. When unset — the default — no
///   sniff runs at all, and a client that opens with the preface is
///   interpreted as a malformed HTTP/1 request and rejected with 400.
///
/// Keeping the knob off by default keeps cleartext HTTP/2, and the
/// cleartext-preface smuggling primitives it can carry, away from listeners
/// that never asked for it; clients that want HTTP/2 there use the TLS ALPN
/// path (`HttpsListener`, selector `h2`).
pub struct HttpListener {
    address: SocketAddr,
    answers: Rc<RefCell<HttpAnswers>>,
    config: HttpListenerConfig,
    fronts: Router,
    /// The peers this listener accepts a PROXY protocol header from, parsed
    /// from `config.proxy_protocol_trusted_sources`. `accept()` closes a
    /// connection from any other peer before a session exists for it.
    proxy_sources: ProxySourceGate,
    tags: BTreeMap<String, CachedTags>,
    token: Token,
}

impl ListenerHandler for HttpListener {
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
        Protocol::HTTP
    }

    fn public_address(&self) -> SocketAddr {
        self.config
            .public_address
            .map(|addr| addr.into())
            .unwrap_or(self.address)
    }
}

impl L7ListenerHandler for HttpListener {
    fn get_sticky_name(&self) -> &str {
        &self.config.sticky_name
    }

    fn get_sozu_id_header(&self) -> &str {
        self.config
            .sozu_id_header
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("Sozu-Id")
    }

    fn get_connect_timeout(&self) -> u32 {
        self.config.connect_timeout
    }

    // redundant, already called once in extract_route
    fn frontend_from_request(
        &self,
        host: &str,
        uri: &str,
        method: &Method,
        headers: &dyn RequestHeaders,
    ) -> Result<RouteResult, FrontendFromRequestError> {
        let start = clock::now();
        let (remaining_input, (hostname, _)) = match hostname_and_port(host.as_bytes()) {
            Ok(tuple) => tuple,
            Err(parse_error) => {
                // parse_error contains a slice of given_host, which should NOT escape this scope
                return Err(FrontendFromRequestError::HostParse {
                    host: host.to_owned(),
                    error: parse_error.to_string(),
                });
            }
        };
        if remaining_input != &b""[..] {
            return Err(FrontendFromRequestError::InvalidCharsAfterHost(
                host.to_owned(),
            ));
        }

        /*if port == Some(&b"80"[..]) {
        // it is alright to call from_utf8_unchecked,
        // we already verified that there are only ascii
        // chars in there
          unsafe { from_utf8_unchecked(hostname) }
        } else {
          host
        }
        */
        // SAFETY: `hostname` was just produced by `hostname_and_port`
        // (`crates/proto/src/protocol/kawa_h1/parser.rs`), which only accepts
        // bytes matching `is_hostname_char` (alphanumeric, `-`, `.`, plus
        // `_` under the tolerant-http1-parser feature). All accepted
        // bytes are ASCII (≤ 0x7F), so the slice is valid single-byte UTF-8.
        let host = unsafe { from_utf8_unchecked(hostname) };

        let route = self
            .fronts
            .lookup_with_headers(host, uri, method, headers)
            .map_err(|e| match e {
                // Refused, not unmatched: `route_from_request` counts and
                // logs it (`crates/proto/src/protocol/mux/router.rs`).
                RouterError::PathDivergence { .. } => FrontendFromRequestError::PathDivergence(e),
                e => {
                    incr!(names::http::FAILED_BACKEND_MATCHING);
                    FrontendFromRequestError::NoClusterFound(e)
                }
            })?;

        let now = clock::now();

        if let Some(cluster) = route.cluster_id.as_deref() {
            time!(
                names::event_loop::FRONTEND_MATCHING_TIME,
                cluster,
                (now - start).as_millis()
            );
        }

        Ok(route)
    }

    fn get_answers(&self) -> &Rc<RefCell<HttpAnswers>> {
        &self.answers
    }

    fn get_h2_flood_config(&self) -> crate::protocol::mux::H2FloodConfig {
        // `H2FloodConfig`'s fields are private and `from_optional` applies the
        // `.max(1)` clamp `new` carries (sozu-proxy/sozu#1418). This used to be
        // a raw struct literal, which skipped that clamp on the only path that
        // carries operator-set thresholds: config load rejects an out-of-range
        // knob (`ConfigError::H2ThresholdBelowMinimum`), and the clamp is the
        // structural backstop for a raw protobuf `AddHttpListener` or a
        // state file saved before that gate existed.
        crate::protocol::mux::H2FloodConfig::from_optional(
            self.config.h2_max_rst_stream_per_window,
            self.config.h2_max_ping_per_window,
            self.config.h2_max_settings_per_window,
            self.config.h2_max_empty_data_per_window,
            self.config.h2_max_window_update_stream0_per_window,
            self.config.h2_max_continuation_frames,
            self.config.h2_max_glitch_count,
            self.config.h2_max_rst_stream_lifetime,
            self.config.h2_max_rst_stream_abusive_lifetime,
            self.config.h2_max_rst_stream_emitted_lifetime,
            self.config.h2_max_header_list_size,
            self.config.h2_max_header_table_size,
            self.config.h2_max_header_fields,
            self.config.h2_stream_refusal_percent,
        )
    }

    fn get_h2_connection_config(&self) -> crate::protocol::mux::H2ConnectionConfig {
        crate::protocol::mux::H2ConnectionConfig::from_optional(
            self.config.h2_initial_connection_window,
            self.config.h2_max_concurrent_streams,
            self.config.h2_stream_shrink_ratio,
        )
    }

    fn h2_stream_idle_timeout_is_default(&self) -> bool {
        self.config.h2_stream_idle_timeout_seconds.is_none()
    }

    fn get_h2_stream_read_grace(&self) -> std::time::Duration {
        crate::h2_stream_read_grace(
            self.config.h2_stream_read_grace_seconds,
            self.config.h2_stream_idle_timeout_seconds,
        )
    }

    fn get_h2_stream_idle_timeout(&self) -> std::time::Duration {
        // Inherit `back_timeout` when the knob is unset so listeners tuned for
        // long-running backends do not cancel streams at the 30 s security
        // floor. A silent stream then has the time of its dials on top
        // (`h2_stream_idle_timeout_is_default`). The `max(30, …)` keeps the
        // baseline slow-multiplex mitigation when `back_timeout` is shorter than
        // 30 s. Explicit values (including ones below 30 s) win — operators
        // under a slow-multiplex attack can lower the per-stream deadline to cap
        // buffer pinning.
        let seconds = self
            .config
            .h2_stream_idle_timeout_seconds
            .map(|s| u64::from(s.max(1)))
            .unwrap_or_else(|| u64::from(self.config.back_timeout).max(30));
        std::time::Duration::from_secs(seconds)
    }

    fn get_h2_graceful_shutdown_deadline(&self) -> Option<std::time::Duration> {
        match self.config.h2_graceful_shutdown_deadline_seconds {
            None => Some(std::time::Duration::from_secs(5)),
            Some(0) => None,
            Some(s) => Some(std::time::Duration::from_secs(u64::from(s))),
        }
    }

    fn get_elide_x_real_ip(&self) -> bool {
        self.config.elide_x_real_ip.unwrap_or(false)
    }

    fn get_send_x_real_ip(&self) -> bool {
        self.config.send_x_real_ip.unwrap_or(false)
    }

    fn get_forwarded_headers(&self) -> ForwardedHeaders {
        // An unknown wire value reads as the default, like prost's own
        // getter; `update_config` and the main-process state refuse one.
        self.config.forwarded_headers()
    }

    fn get_elide_client_forwarding_headers(&self) -> bool {
        self.config.elide_client_forwarding_headers.unwrap_or(false)
    }
}

/// The HTTP listeners of a worker, their clusters and what a session shares with the
/// others, on the network `N`: the sockets of the kernel for a worker.
pub struct HttpProxy<N: Network<Stream: HttpStream>> {
    backends: Rc<RefCell<BackendMap>>,
    clusters: HashMap<ClusterId, Cluster>,
    listeners: HashMap<Token, Rc<RefCell<HttpListener>>>,
    /// What the active listeners accept on. It is not in the listeners: a session keeps
    /// the one it came in on, and must not keep its socket open.
    sockets: ListenSockets<N::Listener>,
    pool: Rc<RefCell<Pool>>,
    registry: N,
    sessions: Rc<RefCell<SessionManager>>,
    /// The backend connections at rest of the worker, once it gave them
    /// ([`Self::share_backends`]).
    idle_backends: Option<Rc<RefCell<IdleBackends<Named<N>>>>>,
}

impl<N: Network<Stream: HttpStream>> HttpProxy<N> {
    pub fn new(
        registry: N,
        sessions: Rc<RefCell<SessionManager>>,
        pool: Rc<RefCell<Pool>>,
        backends: Rc<RefCell<BackendMap>>,
    ) -> HttpProxy<N> {
        HttpProxy {
            backends,
            clusters: HashMap::new(),
            listeners: HashMap::new(),
            sockets: ListenSockets::new("HTTP"),
            pool,
            registry,
            sessions,
            idle_backends: None,
        }
    }

    /// Share the backend connections at rest of the worker with the sessions of this proxy.
    pub fn share_backends(&mut self, idle_backends: Rc<RefCell<IdleBackends<Named<N>>>>) {
        self.idle_backends = Some(idle_backends);
    }

    pub fn add_listener(
        &mut self,
        config: HttpListenerConfig,
        token: Token,
    ) -> Result<Token, ProxyError> {
        if self.listeners.contains_key(&token) {
            return Err(ProxyError::ListenerAlreadyPresent);
        }
        let mut http_listener =
            HttpListener::new(config, token).map_err(ProxyError::AddListener)?;
        // Frontends name their listener by address alone, so a listener added
        // next to one already on its address (on another interface) takes
        // over the routes that one serves: every listener on an address holds
        // the same routes, whenever it was added (sozu-proxy/sozu#719).
        if let Some(sibling) = self
            .listeners_at(http_listener.address)
            .ok()
            .and_then(|l| l.into_iter().next())
        {
            let sibling = sibling.borrow();
            http_listener.fronts = sibling.fronts.clone();
            http_listener.tags = sibling.tags.clone();
        }
        // A cluster's answer overrides live in each listener's own registry,
        // which starts empty: give this one the overrides of every cluster
        // the proxy already holds, as if it had been there when they arrived.
        // A cluster that arrived while the proxy had no listener was compiled
        // nowhere, so its templates may not compile: this listener then serves
        // its own pages for it rather than being refused.
        for cluster in self.clusters.values() {
            if let Err((name, error)) = http_listener
                .answers
                .borrow_mut()
                .replace_cluster_answers(&cluster.cluster_id, &cluster.answers)
            {
                error!(
                    "{} cluster {} keeps the listener's answers on {}: {}",
                    log_module_context!(),
                    cluster.cluster_id,
                    http_listener.address,
                    ListenerError::TemplateParse(name, error)
                );
            }
        }
        match self.listeners.entry(token) {
            Entry::Vacant(entry) => {
                entry.insert(Rc::new(RefCell::new(http_listener)));
                Ok(token)
            }
            _ => Err(ProxyError::ListenerAlreadyPresent),
        }
    }

    /// Add one listener and restore routes retained in the worker state when
    /// no live sibling can provide them.
    ///
    /// A sibling already carries the address-wide routes and `add_listener`
    /// clones them. When the last listener on an address was removed, the
    /// control-plane state deliberately kept its frontends; replay them onto
    /// the new listener before the server commits its session slot. Any
    /// failure drops only that new listener.
    pub(crate) fn add_listener_with_retained_frontends(
        &mut self,
        config: HttpListenerConfig,
        token: Token,
        retained_frontends: Vec<RequestHttpFrontend>,
    ) -> Result<Token, ProxyError> {
        let address = config.address.into();
        let had_sibling = self.listeners_at(address).is_ok();
        self.add_listener(config, token)?;

        if !had_sibling {
            for frontend in retained_frontends {
                if let Err(error) = self.add_http_frontend(frontend) {
                    self.listeners.remove(&token);
                    return Err(error);
                }
            }
        }

        Ok(token)
    }

    pub fn get_listener(&self, token: &Token) -> Option<Rc<RefCell<HttpListener>>> {
        self.listeners.get(token).cloned()
    }

    /// What this proxy would do with a socket handed to
    /// [`activate_listener`](Self::activate_listener) for `addr`. See
    /// [`crate::InheritedSocketFate`].
    ///
    /// The event loop is single-threaded, so nothing can give the listener a socket
    /// or take it away between this answer and the `activate_listener` call that acts
    /// on it.
    pub fn inherited_socket_fate(&self, addr: &ListenerKey) -> crate::InheritedSocketFate {
        use crate::InheritedSocketFate;
        match self.listener_token(addr) {
            None => InheritedSocketFate::Unclaimed,
            Some(token) if self.sockets.is_serving(token) => InheritedSocketFate::Refused,
            Some(_) => InheritedSocketFate::Adopted,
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
            .values()
            .map(|listener| listener.borrow())
            .find(|listener| listener.is(address))
            .map(|listener| listener.token)
    }

    pub fn give_back_listeners(&mut self) -> Vec<(ListenerKey, N::Listener)> {
        self.sockets.give_back_all()
    }

    pub fn give_back_listener(
        &mut self,
        address: &ListenerKey,
    ) -> Result<(Token, N::Listener), ProxyError> {
        let token = self
            .listener_token(address)
            .ok_or(ProxyError::NoListenerFound(address.clone()))?;
        let socket = self
            .sockets
            .give_back(token)
            .ok_or(ProxyError::UnactivatedListener)?;
        Ok((token, socket))
    }

    /// Every listener on `address`, whatever its interface. Frontends and
    /// certificates name their listener by address alone, so they apply to
    /// all the listeners sharing that address on different interfaces.
    fn listeners_at(
        &self,
        address: SocketAddr,
    ) -> Result<Vec<Rc<RefCell<HttpListener>>>, ProxyError> {
        let mut listeners: Vec<_> = self
            .listeners
            .iter()
            .filter(|(_, listener)| listener.borrow().address == address)
            .map(|(token, listener)| (*token, listener.clone()))
            .collect();
        // Token order, so a failure is reported the same way on every run.
        listeners.sort_by_key(|(token, _)| *token);
        let listeners: Vec<_> = listeners
            .into_iter()
            .map(|(_, listener)| listener)
            .collect();
        if listeners.is_empty() {
            return Err(ProxyError::NoListenerFound(address.into()));
        }
        Ok(listeners)
    }

    /// Apply a partial-update patch to the identified HTTP listener.
    pub fn update_listener(&mut self, patch: UpdateHttpListenerConfig) -> Result<(), ProxyError> {
        let address: std::net::SocketAddr = patch.address.into();
        let listener = self
            .listeners
            .values()
            .find(|l| l.borrow().address == address)
            .ok_or(ProxyError::NoListenerFound(address.into()))?;
        listener
            .borrow_mut()
            .update_config(&patch)
            .map_err(|listener_error| ProxyError::ListenerActivation {
                address,
                listener_error,
            })
    }

    pub fn add_cluster(&mut self, mut cluster: Cluster) -> Result<(), ProxyError> {
        // Reconcile the legacy single-status `answer_503` field with the
        // new map. The new map wins on collision. The stored cluster keeps
        // the result, which is what `add_listener` replays onto a listener
        // added later.
        if let Some(answer_503) = cluster.answer_503.take() {
            cluster
                .answers
                .entry("503".to_owned())
                .or_insert(answer_503);
        }
        // An upsert replaces the cluster's overrides, as the main process
        // replaces the cluster: a status the new map no longer names, or an
        // empty map, must stop serving the old page.
        for listener in self.listeners.values() {
            listener
                .borrow()
                .answers
                .borrow_mut()
                .replace_cluster_answers(&cluster.cluster_id, &cluster.answers)
                .map_err(|(name, error)| {
                    ProxyError::AddCluster(ListenerError::TemplateParse(name, error))
                })?;
        }
        self.clusters
            .insert(cluster.cluster_id.as_str().into(), cluster);
        Ok(())
    }

    pub fn remove_cluster(&mut self, cluster_id: &str) -> Result<(), ProxyError> {
        self.clusters.remove(cluster_id);

        for listener in self.listeners.values() {
            listener
                .borrow()
                .answers
                .borrow_mut()
                .remove_cluster_answers(cluster_id);
        }
        Ok(())
    }

    pub fn add_http_frontend(&mut self, front: RequestHttpFrontend) -> Result<(), ProxyError> {
        // RFC 6797 §7.2: `Strict-Transport-Security` MUST NOT be sent over
        // plaintext HTTP. Reject any AddHttpFrontend that ships an enabled
        // HSTS policy before it ever touches the routing trie. This is
        // defense in depth on top of the TOML config-load reject in
        // `crates/command/src/config.rs`; sites that build a `RequestHttpFrontend`
        // outside the TOML path (`sozu frontend http add`, programmatic
        // IPC senders) are caught here.
        // Reject ANY hsts field on a plain-HTTP frontend, not just
        // `enabled = true`. There is no listener-default HSTS to inherit
        // on an HTTP listener (the field doesn't exist on
        // `HttpListenerConfig`), so the explicit-disable signal
        // (`enabled = false`) has nothing to suppress on this surface.
        // Carrying any `hsts` field here is a misconfiguration rather
        // than a deliberate choice.
        if front.hsts.is_some() {
            incr!(names::http::HSTS_SUPPRESSED_PLAINTEXT);
            return Err(ProxyError::HstsOnPlainHttp(front.address.into()));
        }

        let front = front.clone().to_frontend().map_err(|request_error| {
            ProxyError::WrongInputFrontend {
                front: Box::new(front),
                error: request_error.to_string(),
            }
        })?;

        for listener in self.listeners_at(front.address)? {
            let mut listener = listener.borrow_mut();
            let hostname = front.hostname.to_owned();
            let tags = front.tags.to_owned();

            listener
                .add_http_front(front.clone())
                .map_err(ProxyError::AddFrontend)?;
            listener.set_tags(hostname, tags);
        }
        Ok(())
    }

    /// Replace, on every listener of its address, the rule that `front` names.
    /// A refusal changes no listener: the replacement is prepared on all of
    /// them before it is committed on any, so two siblings never differ.
    /// Sessions stay open; their next request gets the new rule.
    pub fn replace_http_frontend(&mut self, front: RequestHttpFrontend) -> Result<(), ProxyError> {
        // For the same reasons as in `Self::add_http_frontend`.
        if front.hsts.is_some() {
            incr!(names::http::HSTS_SUPPRESSED_PLAINTEXT);
            return Err(ProxyError::HstsOnPlainHttp(front.address.into()));
        }

        let front = front.clone().to_frontend().map_err(|request_error| {
            ProxyError::WrongInputFrontend {
                front: Box::new(front),
                error: request_error.to_string(),
            }
        })?;

        let mut prepared = Vec::new();
        for listener in self.listeners_at(front.address)? {
            let replacement = listener
                .borrow_mut()
                .fronts
                .prepare_replacement(&front, HstsOrigin::Explicit)
                .map_err(ProxyError::ReplaceFrontend)?;
            prepared.push((listener, replacement));
        }
        for (listener, replacement) in prepared {
            let mut listener = listener.borrow_mut();
            listener.fronts.commit_replacement(replacement);
            listener.set_tags(front.hostname.to_owned(), front.tags.to_owned());
        }
        Ok(())
    }

    pub fn remove_http_frontend(&mut self, front: RequestHttpFrontend) -> Result<(), ProxyError> {
        let front = front.clone().to_frontend().map_err(|request_error| {
            ProxyError::WrongInputFrontend {
                front: Box::new(front),
                error: request_error.to_string(),
            }
        })?;

        // Every listener on the address drops the route, even when another
        // one fails: a sibling must never keep a route the others removed.
        // The first failure, in token order, is the one reported.
        let mut result = Ok(());
        for listener in self.listeners_at(front.address)? {
            let mut listener = listener.borrow_mut();
            let hostname = front.hostname.to_owned();

            let removed = listener
                .remove_http_front(front.clone())
                .map_err(ProxyError::RemoveFrontend);
            if result.is_ok() {
                result = removed;
            }

            if !listener.fronts.has_hostname(&hostname) {
                listener.set_tags(hostname, None);
            }
        }
        result
    }
}

/// What another worker is handed of the sockets.
impl<N: WorkerNetwork> HttpProxy<N> {
    pub(crate) fn listener_fds(&self) -> Vec<(ListenerKey, RawFd)> {
        self.sockets
            .serving()
            .map(|(key, socket)| (key.clone(), self.registry.listener_fd(socket)))
            .collect()
    }
}

/// What opens and closes the sockets that a listener accepts on.
impl<N: Network<Stream: HttpStream>> HttpProxy<N> {
    pub fn remove_listener(&mut self, remove: RemoveListener) -> Result<(), ProxyError> {
        let len = self.listeners.len();
        let remove_address = remove.listener_key();
        if let Some(token) = self.listener_token(&remove_address) {
            self.sockets.close(&self.registry, token);
        }
        self.listeners
            .retain(|_, l| !l.borrow().is(&remove_address));

        if self.listeners.len() == len {
            info!(
                "{} no HTTP listener to remove at {}",
                log_module_context!(),
                remove_address
            );
        }
        Ok(())
    }

    pub fn activate_listener(
        &mut self,
        addr: &ListenerKey,
        tcp_listener: Option<N::Listener>,
    ) -> Result<Token, ProxyError> {
        let token = self
            .listener_token(addr)
            .ok_or(ProxyError::NoListenerFound(addr.clone()))?;
        self.sockets
            .open(&self.registry, token, addr.clone(), tcp_listener)
            .map_err(|error| ProxyError::ListenerActivation {
                address: addr.address,
                listener_error: error.into_listener_error(addr.address),
            })?;
        Ok(token)
    }

    /// Close every listening socket. The listeners stay: the sessions still open keep
    /// them, and the orders that change them go on until the worker leaves.
    pub fn soft_stop(&mut self) -> Result<(), ProxyError> {
        self.close_sockets().map_err(|error| ProxyError::SoftStop {
            proxy_protocol: "HTTP".to_owned(),
            error,
        })
    }

    pub fn hard_stop(&mut self) -> Result<(), ProxyError> {
        self.listeners.clear();
        self.close_sockets().map_err(|error| ProxyError::HardStop {
            proxy_protocol: "HTTP".to_owned(),
            error,
        })
    }

    /// Close the socket of every listener.
    fn close_sockets(&mut self) -> Result<(), String> {
        let errors = self.sockets.close_all(&self.registry);
        match errors.is_empty() {
            true => Ok(()),
            false => Err(format!("Error deregistering listen sockets: {errors:?}")),
        }
    }
}

impl HttpListener {
    /// How long a soft stop lets the WebSocket sessions of this listener keep forwarding,
    /// from its `drain_timeout_seconds`: `None` when unset or `0`, the
    /// historical close on the first pass of the soft stop. Read on every
    /// pass of the drain (`HttpSession::soft_stop_drain`), so a patch also counts for the
    /// sessions that are draining already.
    pub fn drain_timeout(&self) -> Option<std::time::Duration> {
        crate::drain_timeout_from_seconds(self.config.drain_timeout_seconds)
    }

    /// How long a soft stop leaves the HTTP/1.1 connections of this listener
    /// open between two requests, for the same option: five seconds when unset,
    /// `None` when `0`. Read on every pass too.
    pub fn idle_drain_timeout(&self) -> Option<std::time::Duration> {
        crate::idle_drain_timeout_from_seconds(self.config.drain_timeout_seconds)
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

    pub fn new(config: HttpListenerConfig, token: Token) -> Result<HttpListener, ListenerError> {
        // Defense in depth, as `update_config`: the main-process state
        // refuses an unknown mode, a raw protobuf client may not.
        if let Some(v) = config.forwarded_headers {
            validate_forwarded_headers(v)?;
        }
        let answers = Self::build_answers(&config)?;
        let proxy_sources = ProxySourceGate::new(validate_proxy_protocol_trusted_sources(
            &config.proxy_protocol_trusted_sources,
            config.expect_proxy,
        )?);
        Ok(HttpListener {
            address: config.address.into(),
            answers: Rc::new(RefCell::new(answers)),
            config,
            fronts: Router::new(),
            proxy_sources,
            tags: BTreeMap::new(),
            token,
        })
    }

    /// Build the listener's HTTP answer templates from its config, reconciling
    /// the legacy `http_answers` per-status fields with the new `answers`
    /// template map (the new map wins on collision; legacy fields fill any
    /// status not yet migrated). Shared by [`Self::new`] and
    /// [`Self::validate_config`] so the master-side pre-commit check cannot
    /// drift from worker construction.
    fn build_answers(config: &HttpListenerConfig) -> Result<HttpAnswers, ListenerError> {
        let mut answers_map = config.answers.clone();
        if let Some(ref legacy) = config.http_answers {
            crate::protocol::http::answers::merge_legacy_into_map(&mut answers_map, legacy);
        }
        HttpAnswers::new(&answers_map)
            .map_err(|(name, error)| ListenerError::TemplateParse(name, error))
    }

    /// Validate that a worker can build this HTTP listener configuration (its
    /// answer templates) WITHOUT constructing the full listener or binding a
    /// socket. The main process calls this before committing an
    /// `AddHttpListener` to its `ConfigState` and fanning it out, so an invalid
    /// listener never reserves its address and blocks a corrected reload
    /// (sozu#1301).
    ///
    /// Buildability only. The H2 knob floors are deliberately NOT checked
    /// here (sozu#1418): a worker *can* build a listener whose threshold is
    /// out of range — `H2FloodConfig::from_optional` clamps it — so refusing
    /// it is a policy the command socket applies to what an operator is
    /// authoring, not a statement about what a worker can construct. That
    /// gate lives beside its audience, in
    /// `crates/bin/src/command/requests.rs::validate_h2_knob_floors`.
    pub fn validate_config(config: &HttpListenerConfig) -> Result<(), ListenerError> {
        Self::build_answers(config)?;
        validate_proxy_protocol_trusted_sources(
            &config.proxy_protocol_trusted_sources,
            config.expect_proxy,
        )?;
        Ok(())
    }

    /// Apply a partial-update patch to this listener's live configuration.
    ///
    /// Fields absent in the patch (i.e. `None`) are preserved unchanged.
    /// If `http_answers` is present only the listener-default templates are
    /// replaced; per-cluster overrides in `cluster_custom_answers` are kept.
    ///
    /// All-or-nothing (sozu-proxy/sozu#1703): the patch is validated, then
    /// applied to a copy of the configuration, and every fallible artifact
    /// (the rebuilt answer registry) is built from that copy. Only once all
    /// of it succeeded are the copy and the artifacts committed, so a refused
    /// patch leaves the listener exactly as it was. The copy is one
    /// `HttpListenerConfig` clone per patch, on the command path only.
    pub fn update_config(&mut self, patch: &UpdateHttpListenerConfig) -> Result<(), ListenerError> {
        // Defense-in-depth validation: main-process ConfigState::dispatch
        // validates before scatter, but a raw protobuf client or state replay
        // may reach the worker without that check. `StateError` lifts into
        // `ListenerError` via `From` so `?` suffices. The main process runs
        // the same checks (`ConfigState::update_http_listener` and, for the
        // templates, `validate_listener_request` in
        // `crates/bin/src/command/requests.rs`), so both refuse the same patches.
        validate_h2_flood_knobs_http(patch)?;
        validate_h2_stream_read_grace_patch(
            (
                patch.h2_stream_read_grace_seconds,
                patch.h2_stream_idle_timeout_seconds,
            ),
            (
                self.config.h2_stream_read_grace_seconds,
                self.config.h2_stream_idle_timeout_seconds,
            ),
        )?;
        if let Some(ref hdr) = patch.sozu_id_header {
            validate_sozu_id_header(hdr)?;
        }
        if let Some(v) = patch.forwarded_headers {
            validate_forwarded_headers(v)?;
        }
        HttpAnswers::validate_patch_templates(patch.http_answers.as_ref(), &patch.answers)
            .map_err(|(name, error)| ListenerError::TemplateParse(name, error))?;
        // The list this listener would enforce once patched, parsed; `None`
        // when the patch touches neither it nor `expect_proxy`.
        let new_proxy_sources = validate_proxy_protocol_trusted_sources_patch(
            patch.proxy_protocol_trusted_sources.as_ref(),
            patch.expect_proxy,
            &self.config.proxy_protocol_trusted_sources,
            self.config.expect_proxy,
        )?;

        let mut config = self.config.clone();

        if let Some(v) = patch.public_address {
            config.public_address = Some(v);
        }
        if let Some(v) = patch.expect_proxy {
            config.expect_proxy = v;
        }
        if let Some(ref v) = patch.proxy_protocol_trusted_sources {
            config.proxy_protocol_trusted_sources = v.sources.to_owned();
        }
        if let Some(ref v) = patch.sticky_name {
            config.sticky_name = v.to_owned();
        }
        if let Some(v) = patch.front_timeout {
            config.front_timeout = v;
        }
        if let Some(v) = patch.back_timeout {
            config.back_timeout = v;
        }
        if let Some(v) = patch.connect_timeout {
            config.connect_timeout = v;
        }
        if let Some(v) = patch.request_timeout {
            config.request_timeout = v;
        }
        if let Some(ref v) = patch.sozu_id_header {
            config.sozu_id_header = Some(v.to_owned());
        }
        if let Some(v) = patch.elide_x_real_ip {
            config.elide_x_real_ip = Some(v);
        }
        if let Some(v) = patch.send_x_real_ip {
            config.send_x_real_ip = Some(v);
        }
        if let Some(v) = patch.forwarded_headers {
            config.forwarded_headers = Some(v);
        }
        if let Some(v) = patch.elide_client_forwarding_headers {
            config.elide_client_forwarding_headers = Some(v);
        }
        // Read once per accepted connection by `HttpSession::new`, so the
        // patch reaches new connections only.
        if let Some(v) = patch.h2c_prior_knowledge {
            config.h2c_prior_knowledge = Some(v);
        }

        // H2 flood knobs
        if let Some(v) = patch.h2_max_rst_stream_per_window {
            config.h2_max_rst_stream_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_ping_per_window {
            config.h2_max_ping_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_settings_per_window {
            config.h2_max_settings_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_empty_data_per_window {
            config.h2_max_empty_data_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_continuation_frames {
            config.h2_max_continuation_frames = Some(v);
        }
        if let Some(v) = patch.h2_max_glitch_count {
            config.h2_max_glitch_count = Some(v);
        }
        if let Some(v) = patch.h2_initial_connection_window {
            config.h2_initial_connection_window = Some(v);
        }
        if let Some(v) = patch.h2_max_concurrent_streams {
            config.h2_max_concurrent_streams = Some(v);
        }
        if let Some(v) = patch.h2_stream_shrink_ratio {
            config.h2_stream_shrink_ratio = Some(v);
        }
        if let Some(v) = patch.h2_max_rst_stream_lifetime {
            config.h2_max_rst_stream_lifetime = Some(v);
        }
        if let Some(v) = patch.h2_max_rst_stream_abusive_lifetime {
            config.h2_max_rst_stream_abusive_lifetime = Some(v);
        }
        if let Some(v) = patch.h2_max_rst_stream_emitted_lifetime {
            config.h2_max_rst_stream_emitted_lifetime = Some(v);
        }
        if let Some(v) = patch.h2_max_header_list_size {
            config.h2_max_header_list_size = Some(v);
        }
        if let Some(v) = patch.h2_max_header_table_size {
            config.h2_max_header_table_size = Some(v);
        }
        if let Some(v) = patch.h2_max_header_fields {
            config.h2_max_header_fields = Some(v);
        }
        if let Some(v) = patch.h2_stream_refusal_percent {
            config.h2_stream_refusal_percent = Some(v);
        }
        if let Some(v) = patch.h2_stream_idle_timeout_seconds {
            config.h2_stream_idle_timeout_seconds = Some(v);
        }
        if let Some(v) = patch.h2_stream_read_grace_seconds {
            config.h2_stream_read_grace_seconds = Some(v);
        }
        if let Some(v) = patch.h2_graceful_shutdown_deadline_seconds {
            config.h2_graceful_shutdown_deadline_seconds = Some(v);
        }
        if let Some(v) = patch.drain_timeout_seconds {
            config.drain_timeout_seconds = Some(v);
        }
        if let Some(v) = patch.h2_max_window_update_stream0_per_window {
            config.h2_max_window_update_stream0_per_window = Some(v);
        }

        // HTTP answers: merge legacy `http_answers` and the new `answers`
        // map on top of the candidate config, then build the listener-level
        // template registry from it. It is fallible, so it is built here and
        // published below with the config, never before.
        let answers_changed = patch.http_answers.is_some() || !patch.answers.is_empty();
        let new_answers = if answers_changed {
            crate::sozu_command::state::merge_listener_answers(
                &mut config.http_answers,
                &mut config.answers,
                patch.http_answers.as_ref(),
                &patch.answers,
            );
            Some(Self::build_answers(&config)?)
        } else {
            None
        };

        // Commit: nothing below can fail.
        self.config = config;
        if let Some(sources) = new_proxy_sources {
            // Connections accepted from here on are judged against the new
            // list; the sessions already open are left alone.
            self.proxy_sources = ProxySourceGate::new(sources);
        }
        if let Some(mut new_answers) = new_answers {
            // Per-cluster overrides in `HttpAnswers::cluster_answers` are
            // preserved across the rebuild.
            //
            // The rebuilt registry is PUBLISHED under a new `Rc`, not written
            // through the old one. Every request already in flight captured
            // the old handle when it arrived (`mux::Context::create_stream`)
            // and renders its default answers from that, so a reload landing
            // mid-request cannot change the page that request is about to
            // emit; requests arriving after this point capture the new handle.
            // That is the one-request staleness window of
            // `crates/proto/src/protocol/mux/LIFECYCLE.md` §2.5.
            //
            // The per-cluster overrides are therefore COPIED, not
            // `mem::take`n: taking them would empty the registry those
            // in-flight requests still hold and strip their cluster templates
            // mid-response. The copy is a map clone over `Rc<Template>`, so
            // both registries share the compiled templates themselves.
            new_answers.cluster_answers = self.answers.borrow().cluster_answers.clone();
            self.answers = Rc::new(RefCell::new(new_answers));
        }

        Ok(())
    }

    pub fn add_http_front(&mut self, http_front: HttpFrontend) -> Result<(), ListenerError> {
        self.fronts
            .add_http_front(&http_front)
            .map_err(ListenerError::AddFrontend)
    }

    pub fn remove_http_front(&mut self, http_front: HttpFrontend) -> Result<(), ListenerError> {
        debug!(
            "{} removing http_front {:?}",
            log_module_context!(),
            http_front
        );
        self.fronts
            .remove_http_front(&http_front)
            .map_err(ListenerError::RemoveFrontend)
    }
}

impl<N: Network<Stream: HttpStream> + 'static> ProxyConfiguration for HttpProxy<N> {
    type Stream = N::Stream;

    fn notify(&mut self, request: WorkerRequest) -> WorkerResponse {
        let request_id = request.id.clone();

        let result = match request.content.request_type {
            Some(
                RequestType::AddCluster(cluster)
                | RequestType::AddClusterWithRequestLatency(cluster),
            ) => {
                debug!(
                    "{} {} add cluster {:?}",
                    log_module_context!(),
                    request.id,
                    cluster
                );
                self.add_cluster(cluster)
            }
            Some(RequestType::RemoveCluster(cluster_id)) => {
                debug!(
                    "{} {} remove cluster {:?}",
                    log_module_context!(),
                    request_id,
                    cluster_id
                );
                self.remove_cluster(&cluster_id)
            }
            Some(
                RequestType::AddHttpFrontend(front)
                | RequestType::AddHttpFrontendWithSilentClose(front)
                | RequestType::AddHttpFrontendWithAnswer(front)
                | RequestType::AddHttpFrontendWithPriority(front)
                | RequestType::AddHttpFrontendWithExtendedRedirect(front)
                | RequestType::AddHttpFrontendWithWeightedClusters(front)
                | RequestType::AddHttpFrontendWithHeaderPredicates(front),
            ) => {
                debug!(
                    "{} {} add front {:?}",
                    log_module_context!(),
                    request_id,
                    front
                );
                self.add_http_frontend(front)
            }
            Some(
                RequestType::RemoveHttpFrontend(front)
                | RequestType::RemoveHttpFrontendWithHeaderPredicates(front),
            ) => {
                debug!(
                    "{} {} remove front {:?}",
                    log_module_context!(),
                    request_id,
                    front
                );
                self.remove_http_frontend(front)
            }
            Some(
                RequestType::ReplaceHttpFrontend(replace)
                | RequestType::ReplaceHttpFrontendWithWeightedClusters(replace),
            ) => {
                debug!(
                    "{} {} replace front {:?}",
                    log_module_context!(),
                    request_id,
                    replace
                );
                self.replace_http_frontend(replace.frontend)
            }
            Some(RequestType::RemoveListener(remove)) => {
                debug!(
                    "{} removing HTTP listener at address {:?}",
                    log_module_context!(),
                    remove.address
                );
                self.remove_listener(remove)
            }
            Some(RequestType::SoftStop(_)) => {
                debug!(
                    "{} {} processing soft shutdown",
                    log_module_context!(),
                    request_id
                );
                match self.soft_stop() {
                    Ok(()) => {
                        info!(
                            "{} {} soft stop successful",
                            log_module_context!(),
                            request_id
                        );
                        return WorkerResponse::processing(request.id);
                    }
                    Err(e) => Err(e),
                }
            }
            Some(RequestType::HardStop(_)) => {
                debug!(
                    "{} {} processing hard shutdown",
                    log_module_context!(),
                    request_id
                );
                match self.hard_stop() {
                    Ok(()) => {
                        info!(
                            "{} {} hard stop successful",
                            log_module_context!(),
                            request_id
                        );
                        return WorkerResponse::processing(request.id);
                    }
                    Err(e) => Err(e),
                }
            }
            Some(RequestType::Status(_)) => {
                debug!("{} {} status", log_module_context!(), request_id);
                Ok(())
            }
            other_command => {
                debug!(
                    "{} {} unsupported message for HTTP proxy, ignoring: {:?}",
                    log_module_context!(),
                    request.id,
                    other_command
                );
                Err(ProxyError::UnsupportedMessage)
            }
        };

        match result {
            Ok(()) => {
                debug!("{} {} successful", log_module_context!(), request_id);
                WorkerResponse::ok(request_id)
            }
            Err(proxy_error) => {
                debug!(
                    "{} {} unsuccessful: {}",
                    log_module_context!(),
                    request_id,
                    proxy_error
                );
                WorkerResponse::error(request_id, proxy_error)
            }
        }
    }

    fn accept(&mut self, token: ListenToken) -> Result<(N::Stream, SocketAddr), AcceptError> {
        let token = Token(token.0);
        let Some(listener) = self.listeners.get(&token) else {
            return Err(AcceptError::NoListenSocket);
        };
        let listener = listener.borrow();
        self.sockets
            .accept(&self.registry, token, &listener.proxy_sources)
    }

    fn create_session(
        &mut self,
        mut frontend_sock: N::Stream,
        peer: SocketAddr,
        listener_token: ListenToken,
        wait_time: Duration,
        proxy: Rc<RefCell<Self>>,
    ) -> Result<(), AcceptError> {
        let listener = self
            .listeners
            .get(&Token(listener_token.0))
            .cloned()
            .ok_or(AcceptError::IoError)?;

        // No `set_nodelay` here: the socket has `TCP_NODELAY` from its
        // listener, or from `HttpProxy::accept` if it was queued before the
        // listener set it.
        let mut session_manager = self.sessions.borrow_mut();
        let slab_len_before = session_manager.slab.len();
        let session_entry = session_manager.slab.vacant_entry();
        let session_token = Token(session_entry.key());
        // The token handed to the new session, used for epoll registration and
        // every `remove_session(frontend_token)` call, MUST be the very slab
        // key this entry will occupy. A drift here would deregister/free the
        // wrong slot on close.
        debug_assert_eq!(
            session_token.0,
            session_entry.key(),
            "session token must equal the slab vacant-entry key"
        );
        let owned = listener.borrow();

        if let Err(register_error) = self.registry.register(
            &mut frontend_sock,
            session_token,
            Interest::READABLE | Interest::WRITABLE,
        ) {
            error!(
                "{} error registering listen socket({:?}): {:?}",
                log_module_context!(),
                frontend_sock,
                register_error
            );
            return Err(AcceptError::RegisterError);
        }

        let public_address: SocketAddr = match owned.config.public_address {
            Some(pub_addr) => pub_addr.into(),
            None => owned.config.address.into(),
        };

        let session = HttpSession::new(
            Duration::from_secs(owned.config.back_timeout as u64),
            Duration::from_secs(owned.config.connect_timeout as u64),
            Duration::from_secs(owned.config.front_timeout as u64),
            Duration::from_secs(owned.config.request_timeout as u64),
            owned.config.expect_proxy,
            owned.config.h2c_prior_knowledge.unwrap_or(false),
            listener.clone(),
            Rc::downgrade(&self.pool),
            proxy,
            // `create_session` runs under the proxy's `borrow_mut`, so the
            // session cannot read the map through `proxy`; hand it over here.
            Rc::clone(&self.backends),
            public_address,
            frontend_sock,
            peer,
            session_token,
            wait_time,
        )?;

        // The session's frontend token must be exactly the slab key we are
        // about to fill — the registration above and all later token lookups
        // depend on it.
        debug_assert_eq!(
            session.frontend_token, session_token,
            "session must own the frontend token it was created with"
        );

        let session = Rc::new(RefCell::new(session));
        session_entry.insert(session);
        // Inserting into the previously-vacant entry grows the live session
        // count by exactly one (gauge-like ±1 pairing against close()'s
        // try_remove). `len()` is the count of occupied slots.
        debug_assert_eq!(
            session_manager.slab.len(),
            slab_len_before + 1,
            "creating a session must occupy exactly one new slab slot"
        );

        Ok(())
    }
}

impl<N: Network<Stream: HttpStream> + 'static> L7Proxy<Named<N>> for HttpProxy<N> {
    fn kind(&self) -> ListenerType {
        ListenerType::Http
    }

    fn dial(
        &self,
        session: Ulid,
        address: SocketAddr,
        unix_path: Option<&str>,
    ) -> Result<Named<N>, std::io::Error> {
        let stream = self.registry.dial(address, unix_path)?;
        Ok(stream.named(session, Some(address)))
    }

    fn register_socket(
        &self,
        source: &mut Named<N>,
        token: Token,
        interest: Interest,
    ) -> Result<(), std::io::Error> {
        self.registry.register(source.as_mut(), token, interest)
    }

    fn add_session(&self, session: Rc<RefCell<dyn ProxySession>>) -> Token {
        let mut session_manager = self.sessions.borrow_mut();
        let len_before = session_manager.slab.len();
        let entry = session_manager.slab.vacant_entry();
        let token = Token(entry.key());
        let _entry = entry.insert(session);
        // The returned token is the slab key callers use to later remove this
        // session, and the insert occupied exactly one new slot.
        debug_assert_eq!(
            session_manager.slab.len(),
            len_before + 1,
            "add_session must occupy exactly one new slab slot"
        );
        debug_assert!(
            session_manager.slab.contains(token.0),
            "the returned token must index the freshly inserted session"
        );
        token
    }

    fn remove_session(&self, token: Token) -> bool {
        let mut sessions = self.sessions.borrow_mut();
        let was_present = sessions.slab.contains(token.0);
        let len_before = sessions.slab.len();
        // Drain the session's `(cluster, ip)` accounting before the slab
        // slot is freed — once the slot is reused for a new session the
        // token would otherwise alias an unrelated set of entries. No-op
        // when the session never tracked anything (feature disabled, or
        // no request reached `Router::plan_connect`).
        sessions.untrack_all_cluster_ip(token);
        let removed = sessions.slab.try_remove(token.0).is_some();
        // Removal must report exactly whether the slot was occupied, and the
        // live count drops by one iff something was actually removed (±1
        // pairing against add_session / create_session). The slot is gone.
        debug_assert_eq!(
            removed, was_present,
            "try_remove reports presence iff the slot was occupied"
        );
        debug_assert_eq!(
            sessions.slab.len(),
            len_before - removed as usize,
            "slab len drops by exactly one iff a session was removed"
        );
        debug_assert!(
            !sessions.slab.contains(token.0),
            "the slot must be free after remove_session"
        );
        removed
    }

    fn clusters(&self) -> &HashMap<ClusterId, Cluster> {
        &self.clusters
    }

    fn sessions(&self) -> Rc<RefCell<SessionManager>> {
        self.sessions.clone()
    }

    fn idle_backends(&self) -> Option<Rc<RefCell<IdleBackends<Named<N>>>>> {
        self.idle_backends.clone()
    }
}

#[cfg(test)]
mod tests {
    extern crate tiny_http;

    use std::{
        io::{Read, Write},
        net::TcpStream,
        str,
        sync::{Arc, Barrier},
        thread,
        time::Duration,
    };

    use sozu_command::proto::command::SocketAddress;

    use super::*;
    use crate::kernel::workers::start_http_worker;
    use crate::sozu_command::{
        channel::Channel,
        config::ListenerBuilder,
        proto::command::{
            CustomHttpAnswers, LoadBalancingParams, PathRule, RulePosition, SoftStop,
            WorkerRequest, request::RequestType,
        },
        response::{Backend, HttpFrontend},
    };
    use crate::{DrainedSession, SoftStopDrain};
    use crate::{
        protocol::proxy_protocol::header::{Command, HeaderV2, ProxyProtocolHeader},
        socket::MioStream,
        transport::{MemoryNetwork, MemoryTransport},
        turn::{self, AfterRun},
    };

    /// Regression for sozu-proxy/sozu#1418: `get_h2_flood_config` built
    /// `H2FloodConfig` with a raw struct literal, so `H2FloodConfig::new`'s
    /// `.max(1)` clamp never ran on the only path that carries
    /// operator-configured thresholds. A `HttpListenerConfig` reaching the
    /// worker with `h2_max_rst_stream_per_window = Some(0)` — from a raw
    /// protobuf `AddHttpListener`, or a state file saved before config load
    /// gained its gate — handed that zero straight to `H2FloodDetector::new`,
    /// whose `check_flood` compares `count > threshold`: the first counted
    /// RST_STREAM of every H2 connection tripped the detector and the listener
    /// answered `ENHANCE_YOUR_CALM` to every client. In a debug build the
    /// detector's own pre-condition `debug_assert!` fired instead, at
    /// connection setup.
    ///
    /// Config load now rejects the value outright
    /// (`ConfigError::H2ThresholdBelowMinimum`); this is the structural
    /// backstop for anything that never passed through it.
    #[test]
    fn get_h2_flood_config_clamps_a_zero_threshold_that_bypassed_config_load() {
        let mut config = ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, 8080))
            .to_http(None)
            .expect("could not create listener config");
        // Exactly what a raw protobuf `AddHttpListener` or a replayed state
        // file can still carry — `to_http` itself now refuses this value.
        config.h2_max_rst_stream_per_window = Some(0);
        config.h2_max_glitch_count = Some(0);

        let listener =
            HttpListener::new(config, Token(0)).expect("could not build the HTTP listener");
        let flood_config = listener.get_h2_flood_config();

        assert!(
            flood_config.max_rst_stream_per_window() >= 1,
            "max_rst_stream_per_window must be clamped to >= 1, got {}",
            flood_config.max_rst_stream_per_window()
        );
        assert!(
            flood_config.max_glitch_count() >= 1,
            "max_glitch_count must be clamped to >= 1, got {}",
            flood_config.max_glitch_count()
        );
    }

    /// Pin the listener-config → [`H2FloodConfig`] mapping, field by field
    /// (sozu-proxy/sozu#1418). `get_h2_flood_config` hands
    /// `H2FloodConfig::from_optional` thirteen positional arguments — ten
    /// `Option<u32>` and three `Option<u64>` — so a transposition inside
    /// either group compiles silently and quietly re-points a CVE mitigation
    /// at the wrong counter. `from_optional`'s own tests cover its internals;
    /// nothing covered the wiring into it until here. Every value is distinct,
    /// so any swap fails an assertion.
    #[test]
    fn get_h2_flood_config_maps_every_listener_knob_to_its_own_threshold() {
        let mut config = ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, 8080))
            .to_http(None)
            .expect("could not create listener config");
        config.h2_max_rst_stream_per_window = Some(101);
        config.h2_max_ping_per_window = Some(102);
        config.h2_max_settings_per_window = Some(103);
        config.h2_max_empty_data_per_window = Some(104);
        config.h2_max_window_update_stream0_per_window = Some(105);
        config.h2_max_continuation_frames = Some(106);
        config.h2_max_glitch_count = Some(107);
        config.h2_max_rst_stream_lifetime = Some(108);
        config.h2_max_rst_stream_abusive_lifetime = Some(109);
        config.h2_max_rst_stream_emitted_lifetime = Some(110);
        config.h2_max_header_list_size = Some(111);
        config.h2_max_header_table_size = Some(112);
        config.h2_max_header_fields = Some(113);
        config.h2_stream_refusal_percent = Some(114);

        let listener =
            HttpListener::new(config, Token(0)).expect("could not build the HTTP listener");
        let flood = listener.get_h2_flood_config();

        assert_eq!(flood.max_rst_stream_per_window(), 101);
        assert_eq!(flood.max_ping_per_window(), 102);
        assert_eq!(flood.max_settings_per_window(), 103);
        assert_eq!(flood.max_empty_data_per_window(), 104);
        assert_eq!(flood.max_window_update_stream0_per_window(), 105);
        assert_eq!(flood.max_continuation_frames(), 106);
        assert_eq!(flood.max_glitch_count(), 107);
        assert_eq!(flood.max_rst_stream_lifetime(), 108);
        assert_eq!(flood.max_rst_stream_abusive_lifetime(), 109);
        assert_eq!(flood.max_rst_stream_emitted_lifetime(), 110);
        assert_eq!(flood.max_header_list_size(), 111);
        assert_eq!(flood.max_header_table_size(), 112);
        assert_eq!(flood.max_header_fields(), 113);
        assert_eq!(flood.stream_refusal_percent(), 114);
    }

    #[test]
    fn round_trip() {
        setup_test_logger!();
        let front_port = crate::testing::provide_port();
        let backend_server = Arc::new(
            tiny_http::Server::http("127.0.0.1:0").expect("could not create tiny_http server"),
        );
        let backend_port = backend_server
            .server_addr()
            .to_ip()
            .expect("tiny_http server should bind to IP address")
            .port();

        let barrier = Arc::new(Barrier::new(2));

        let config = ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, front_port))
            .to_http(None)
            .expect("could not create listener config");

        let (mut command, channel) =
            Channel::generate(1000, 10000).expect("should create a channel");

        thread::scope(|s| {
            let backend_handle = backend_server.clone();
            let barrier_clone = barrier.to_owned();
            s.spawn(move || {
                setup_test_logger!();
                start_server(&backend_handle, barrier_clone);
            });
            barrier.wait();

            s.spawn(move || {
                setup_test_logger!();
                start_http_worker(config, channel, 10, 16384)
                    .expect("could not start the http server");
            });

            let front = RequestHttpFrontend {
                cluster_id: Some("cluster_1".to_owned()),
                address: SocketAddress::new_v4(127, 0, 0, 1, front_port),
                hostname: "localhost".to_owned(),
                path: PathRule::prefix("/".to_owned()),
                ..Default::default()
            };
            // A backend belongs to its cluster: add the cluster first.
            command
                .write_message(&WorkerRequest {
                    id: "ID_CLUSTER".to_owned(),
                    content: RequestType::AddCluster(Cluster {
                        cluster_id: "cluster_1".to_owned(),
                        ..Default::default()
                    })
                    .into(),
                })
                .expect("could not send AddCluster");
            command
                .write_message(&WorkerRequest {
                    id: "ID_ABCD".to_owned(),
                    content: RequestType::AddHttpFrontend(front).into(),
                })
                .expect("could not send AddHttpFrontend");
            let backend = Backend {
                cluster_id: "cluster_1".into(),
                backend_id: "cluster_1-0".to_owned(),
                address: SocketAddress::new_v4(127, 0, 0, 1, backend_port).into(),
                load_balancing_parameters: Some(LoadBalancingParams::default()),
                sticky_id: None,
                backup: None,
                unix_path: None,
                max_connections: None,
            };
            command
                .write_message(&WorkerRequest {
                    id: "ID_EFGH".to_owned(),
                    content: RequestType::AddBackend(backend.to_add_backend()).into(),
                })
                .expect("could not send AddBackend");

            println!("test received: {:?}", command.read_message());
            println!("test received: {:?}", command.read_message());
            println!("test received: {:?}", command.read_message());

            let mut client =
                TcpStream::connect(("127.0.0.1", front_port)).expect("could not connect to sozu");

            client
                .set_read_timeout(Some(Duration::new(1, 0)))
                .expect("could not set read timeout");
            let request = format!(
                "GET / HTTP/1.1\r\nHost: localhost:{front_port}\r\nConnection: Close\r\n\r\n"
            );
            let w = client.write(request.as_bytes());
            println!("http client write: {w:?}");

            barrier.wait();
            let mut buffer = [0; 4096];
            let mut index = 0;

            // tiny_http responds with exactly 191 bytes for a "hello world" body
            // (headers + body). This is deterministic for a given tiny_http version.
            let expected_len = 191;

            loop {
                assert!(index <= expected_len);
                if index == expected_len {
                    break;
                }

                let r = client.read(&mut buffer[index..]);
                println!("http client read: {r:?}");
                match r {
                    Err(e) => panic!("client request should not fail. Error: {e:?}"),
                    Ok(sz) => {
                        index += sz;
                    }
                }
            }
            println!(
                "Response: {}",
                str::from_utf8(&buffer[..index]).expect("could not make string from buffer")
            );

            // Gracefully stop the sozu worker so the scoped thread can join
            command
                .write_message(&WorkerRequest {
                    id: "ID_STOP".to_owned(),
                    content: RequestType::SoftStop(SoftStop {}).into(),
                })
                .expect("could not send SoftStop");
            // Unblock the backend server so its thread can exit
            backend_server.unblock();
        });
    }

    #[test]
    fn keep_alive() {
        setup_test_logger!();
        let front_port = crate::testing::provide_port();
        let backend_server = Arc::new(
            tiny_http::Server::http("127.0.0.1:0").expect("could not create tiny_http server"),
        );
        let backend_port = backend_server
            .server_addr()
            .to_ip()
            .expect("tiny_http server should bind to IP address")
            .port();

        let barrier = Arc::new(Barrier::new(2));

        let config = ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, front_port))
            .to_http(None)
            .expect("could not create listener config");

        let (mut command, channel) =
            Channel::generate(1000, 10000).expect("should create a channel");

        thread::scope(|s| {
            let backend_handle = backend_server.clone();
            let barrier_clone = barrier.to_owned();
            s.spawn(move || {
                setup_test_logger!();
                start_server(&backend_handle, barrier_clone);
            });
            barrier.wait();

            s.spawn(move || {
                setup_test_logger!();
                start_http_worker(config, channel, 10, 16384)
                    .expect("could not start the http server");
            });

            let front = RequestHttpFrontend {
                address: SocketAddress::new_v4(127, 0, 0, 1, front_port),
                hostname: "localhost".to_owned(),
                path: PathRule::prefix("/".to_owned()),
                cluster_id: Some("cluster_1".to_owned()),
                ..Default::default()
            };
            // A backend belongs to its cluster: add the cluster first.
            command
                .write_message(&WorkerRequest {
                    id: "ID_CLUSTER".to_owned(),
                    content: RequestType::AddCluster(Cluster {
                        cluster_id: "cluster_1".to_owned(),
                        ..Default::default()
                    })
                    .into(),
                })
                .expect("could not send AddCluster");
            command
                .write_message(&WorkerRequest {
                    id: "ID_ABCD".to_owned(),
                    content: RequestType::AddHttpFrontend(front).into(),
                })
                .expect("could not send AddHttpFrontend");
            let backend = Backend {
                address: SocketAddress::new_v4(127, 0, 0, 1, backend_port).into(),
                backend_id: "cluster_1-0".to_owned(),
                backup: None,
                cluster_id: "cluster_1".into(),
                load_balancing_parameters: Some(LoadBalancingParams::default()),
                sticky_id: None,
                unix_path: None,
                max_connections: None,
            };
            command
                .write_message(&WorkerRequest {
                    id: "ID_EFGH".to_owned(),
                    content: RequestType::AddBackend(backend.to_add_backend()).into(),
                })
                .expect("could not send AddBackend");

            println!("test received: {:?}", command.read_message());
            println!("test received: {:?}", command.read_message());
            println!("test received: {:?}", command.read_message());

            let mut client =
                TcpStream::connect(("127.0.0.1", front_port)).expect("could not connect to sozu");
            client
                .set_read_timeout(Some(Duration::new(5, 0)))
                .expect("could not set read timeout");

            // tiny_http responds with exactly 191 bytes for a "hello world" body
            // (headers + body). This is deterministic for a given tiny_http version.
            let expected_len = 191;

            let request = format!("GET / HTTP/1.1\r\nHost: localhost:{front_port}\r\n\r\n");
            let w = client
                .write(request.as_bytes())
                .expect("could not write first request");
            println!("http client write: {w:?}");
            barrier.wait();

            let mut buffer = [0; 4096];
            let mut index = 0;

            loop {
                assert!(index <= expected_len);
                if index == expected_len {
                    break;
                }

                let r = client.read(&mut buffer[index..]);
                println!("http client read: {r:?}");
                match r {
                    Err(e) => panic!("client request should not fail. Error: {e:?}"),
                    Ok(sz) => {
                        index += sz;
                    }
                }
            }

            println!(
                "Response: {}",
                str::from_utf8(&buffer[..index]).expect("could not make string from buffer")
            );

            println!("first request ended, will send second one");
            let request2 = format!("GET / HTTP/1.1\r\nHost: localhost:{front_port}\r\n\r\n");
            let w2 = client.write(request2.as_bytes());
            println!("http client write: {w2:?}");
            barrier.wait();

            let mut buffer2 = [0; 4096];
            let mut index = 0;

            loop {
                assert!(index <= expected_len);
                if index == expected_len {
                    break;
                }

                let r2 = client.read(&mut buffer2[index..]);
                println!("http client read: {r2:?}");
                match r2 {
                    Err(e) => panic!("client request should not fail. Error: {e:?}"),
                    Ok(sz) => {
                        index += sz;
                    }
                }
            }
            println!(
                "Response: {}",
                str::from_utf8(&buffer2[..index]).expect("could not make string from buffer")
            );

            // Gracefully stop the sozu worker so the scoped thread can join
            command
                .write_message(&WorkerRequest {
                    id: "ID_STOP".to_owned(),
                    content: RequestType::SoftStop(SoftStop {}).into(),
                })
                .expect("could not send SoftStop");
            // Unblock the backend server so its thread can exit
            backend_server.unblock();
        });
    }

    use self::tiny_http::Response;

    fn start_server(server: &tiny_http::Server, barrier: Arc<Barrier>) {
        let addr = server.server_addr();
        info!("starting web server on {:?}", addr);
        barrier.wait();

        for request in server.incoming_requests() {
            info!(
                "backend web server got request -> method: {:?}, url: {:?}, headers: {:?}",
                request.method(),
                request.url(),
                request.headers()
            );

            let response = Response::from_string("hello world");
            request
                .respond(response)
                .expect("could not respond to request");
            info!("backend web server sent response");
            barrier.wait();
            info!("server session stopped");
        }

        println!("server on {addr:?} closed");
    }

    #[test]
    fn frontend_from_request_test() {
        let cluster_id1 = ClusterId::from("cluster_1");
        let cluster_id2 = ClusterId::from("cluster_2");
        let cluster_id3 = ClusterId::from("cluster_3");
        let uri1 = "/".to_owned();
        let uri2 = "/yolo".to_owned();
        let uri3 = "/yolo/swag".to_owned();

        let mut fronts = Router::new();
        fronts
            .add_http_front(&HttpFrontend {
                address: "0.0.0.0:80".parse().unwrap(),
                hostname: "lolcatho.st".to_owned(),
                method: None,
                path: PathRule::prefix(uri1),
                position: RulePosition::Tree,
                cluster_id: Some(cluster_id1),
                tags: None,
                redirect: None,
                redirect_scheme: None,
                redirect_template: None,
                rewrite_host: None,
                rewrite_path: None,
                rewrite_port: None,
                required_auth: None,
                headers: Vec::new(),
                hsts: None,
                header_predicates: Vec::new(),
                answer_status: None,
                priority: None,
                weighted_clusters: Vec::new(),
            })
            .expect("Could not add http frontend");
        fronts
            .add_http_front(&HttpFrontend {
                address: "0.0.0.0:80".parse().unwrap(),
                hostname: "lolcatho.st".to_owned(),
                method: None,
                path: PathRule::prefix(uri2),
                position: RulePosition::Tree,
                cluster_id: Some(cluster_id2),
                tags: None,
                redirect: None,
                redirect_scheme: None,
                redirect_template: None,
                rewrite_host: None,
                rewrite_path: None,
                rewrite_port: None,
                required_auth: None,
                headers: Vec::new(),
                hsts: None,
                header_predicates: Vec::new(),
                answer_status: None,
                priority: None,
                weighted_clusters: Vec::new(),
            })
            .expect("Could not add http frontend");
        fronts
            .add_http_front(&HttpFrontend {
                address: "0.0.0.0:80".parse().unwrap(),
                hostname: "lolcatho.st".to_owned(),
                method: None,
                path: PathRule::prefix(uri3),
                position: RulePosition::Tree,
                cluster_id: Some(cluster_id3),
                tags: None,
                redirect: None,
                redirect_scheme: None,
                redirect_template: None,
                rewrite_host: None,
                rewrite_path: None,
                rewrite_port: None,
                required_auth: None,
                headers: Vec::new(),
                hsts: None,
                header_predicates: Vec::new(),
                answer_status: None,
                priority: None,
                weighted_clusters: Vec::new(),
            })
            .expect("Could not add http frontend");
        fronts
            .add_http_front(&HttpFrontend {
                address: "0.0.0.0:80".parse().unwrap(),
                hostname: "other.domain".to_owned(),
                method: None,
                path: PathRule::prefix("/test".to_owned()),
                position: RulePosition::Tree,
                cluster_id: Some("cluster_1".into()),
                tags: None,
                redirect: None,
                redirect_scheme: None,
                redirect_template: None,
                rewrite_host: None,
                rewrite_path: None,
                rewrite_port: None,
                required_auth: None,
                headers: Vec::new(),
                hsts: None,
                header_predicates: Vec::new(),
                answer_status: None,
                priority: None,
                weighted_clusters: Vec::new(),
            })
            .expect("Could not add http frontend");

        let address = SocketAddress::new_v4(127, 0, 0, 1, 1030);

        let default_config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("Could not create default HTTP listener config");

        let listener = HttpListener {
            proxy_sources: ProxySourceGate::default(),
            address: address.into(),
            fronts,
            answers: Rc::new(RefCell::new(HttpAnswers::new(&BTreeMap::new()).unwrap())),
            config: default_config,
            token: Token(0),
            tags: BTreeMap::new(),
        };

        let frontend1 = listener.frontend_from_request(
            "lolcatho.st",
            "/",
            &Method::Get,
            &crate::router::NoHeaders,
        );
        let frontend2 = listener.frontend_from_request(
            "lolcatho.st",
            "/test",
            &Method::Get,
            &crate::router::NoHeaders,
        );
        let frontend3 = listener.frontend_from_request(
            "lolcatho.st",
            "/yolo/test",
            &Method::Get,
            &crate::router::NoHeaders,
        );
        let frontend4 = listener.frontend_from_request(
            "lolcatho.st",
            "/yolo/swag",
            &Method::Get,
            &crate::router::NoHeaders,
        );
        let frontend5 =
            listener.frontend_from_request("domain", "/", &Method::Get, &crate::router::NoHeaders);
        assert_eq!(
            frontend1
                .expect("should find frontend")
                .cluster_id
                .as_deref(),
            Some("cluster_1")
        );
        assert_eq!(
            frontend2
                .expect("should find frontend")
                .cluster_id
                .as_deref(),
            Some("cluster_1")
        );
        assert_eq!(
            frontend3
                .expect("should find frontend")
                .cluster_id
                .as_deref(),
            Some("cluster_2")
        );
        assert_eq!(
            frontend4
                .expect("should find frontend")
                .cluster_id
                .as_deref(),
            Some("cluster_3")
        );
        assert!(frontend5.is_err());
    }

    /// sozu#322: the worker refuses a listener whose `forwarded_headers`
    /// wire value names no `ForwardedHeaders` variant — a raw protobuf
    /// `AddHttpListener` must not silently run the default — and honours a
    /// known one.
    #[test]
    fn a_listener_with_an_unknown_forwarded_headers_value_is_refused() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 1041);
        let build = |forwarded_headers: Option<i32>| {
            let mut cfg = ListenerBuilder::new_http(address)
                .to_http(None)
                .expect("default HTTP listener config");
            cfg.forwarded_headers = forwarded_headers;
            HttpListener::new(cfg, Token(0))
        };
        assert!(build(Some(42)).is_err(), "an unknown mode must be refused");
        let listener = build(Some(ForwardedHeaders::Rfc7239 as i32)).expect("a known mode");
        assert_eq!(listener.get_forwarded_headers(), ForwardedHeaders::Rfc7239);
    }

    /// A deadline that is set is not the default, even when it is as long.
    ///
    /// TO SEE THIS RED: answer `false` in `HttpListener::h2_stream_idle_timeout_is_default`.
    #[test]
    fn the_idle_timeout_is_the_default_until_it_is_set() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, crate::testing::provide_port());
        let config = ListenerBuilder::new_http(address).to_http(None);
        let mut config = config.expect("test listener config must build");
        for (set, default) in [(None, true), (Some(30), false), (Some(0), false)] {
            config.h2_stream_idle_timeout_seconds = set;
            let listener = HttpListener::new(config.clone(), Token(0));
            let listener = listener.expect("test listener must build");
            assert_eq!(listener.h2_stream_idle_timeout_is_default(), default);
        }
    }

    #[test]
    fn h2_stream_idle_timeout_inherits_back_timeout() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 1040);
        let build = |back_timeout: u32, explicit: Option<u32>| -> HttpListener {
            let mut cfg = ListenerBuilder::new_http(address)
                .to_http(None)
                .expect("default HTTP listener config");
            cfg.back_timeout = back_timeout;
            cfg.h2_stream_idle_timeout_seconds = explicit;
            HttpListener::new(cfg, Token(0)).expect("build listener")
        };

        // Knob unset: inherit back_timeout when it exceeds the 30s floor.
        assert_eq!(
            build(180, None).get_h2_stream_idle_timeout(),
            Duration::from_secs(180)
        );

        // Knob unset, back_timeout below floor: stay at 30s to preserve the
        // slow-multiplex Slowloris mitigation.
        assert_eq!(
            build(5, None).get_h2_stream_idle_timeout(),
            Duration::from_secs(30)
        );

        // Explicit values win in both directions — including below the floor,
        // so operators under attack can tighten the deadline.
        assert_eq!(
            build(180, Some(10)).get_h2_stream_idle_timeout(),
            Duration::from_secs(10)
        );
        assert_eq!(
            build(5, Some(600)).get_h2_stream_idle_timeout(),
            Duration::from_secs(600)
        );

        // `Some(0)` is clamped to 1s to keep the deadline non-degenerate.
        assert_eq!(
            build(180, Some(0)).get_h2_stream_idle_timeout(),
            Duration::from_secs(1)
        );
    }

    /// A listener answer reload PUBLISHES a new registry; it does not rewrite
    /// the one in-flight requests are holding.
    ///
    /// `mux::Context::create_stream` captures `HttpAnswers` by handle when a
    /// request arrives, and every `set_default_answer` site in the mux renders
    /// from that captured handle (`crates/proto/src/protocol/mux/LIFECYCLE.md` §2.5).
    /// The capture is only a snapshot if a reload installs a *new* registry —
    /// rewriting the old one through its `RefCell` would reach every request
    /// already in flight and hand it a page its client never asked for.
    ///
    /// The second assertion guards the trap in the obvious implementation of
    /// the first: migrating the per-cluster overrides with `mem::take` empties
    /// the registry the in-flight requests still hold, stripping their cluster
    /// templates mid-response. They must be copied.
    ///
    /// To SEE THIS RED: in `HttpListener::update_config`, put the two publish
    /// lines back to their pre-fix form —
    /// `let preserved = std::mem::take(&mut self.answers.borrow_mut().cluster_answers);`
    /// `new_answers.cluster_answers = preserved;`
    /// `*self.answers.borrow_mut() = new_answers;`
    #[test]
    fn a_listener_answers_reload_publishes_a_new_registry() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 1041);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("default HTTP listener config");
        let mut listener = HttpListener::new(config, Token(0)).expect("build listener");

        // A cluster override, as `HttpProxy::add_cluster` would install it.
        listener
            .answers
            .borrow_mut()
            .add_cluster_answers(
                "cluster_1",
                &BTreeMap::from([(
                    "503".to_owned(),
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_owned(),
                )]),
            )
            .expect("the cluster override must compile");

        // What a request arriving now would capture.
        let captured = listener.get_answers().clone();

        listener
            .update_config(&UpdateHttpListenerConfig {
                address,
                answers: BTreeMap::from([(
                    "404".to_owned(),
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_owned(),
                )]),
                ..Default::default()
            })
            .expect("the answers patch must apply");

        assert!(
            !Rc::ptr_eq(&captured, listener.get_answers()),
            "a reload must publish a NEW answer registry: rewriting the captured \
             one reaches every request already in flight"
        );
        assert!(
            captured.borrow().cluster_answers.contains_key("cluster_1"),
            "the registry captured before the reload must keep its cluster \
             overrides: a request in flight would otherwise lose its custom \
             pages mid-response"
        );
        assert!(
            listener
                .get_answers()
                .borrow()
                .cluster_answers
                .contains_key("cluster_1"),
            "the published registry must carry the cluster overrides forward"
        );
    }

    /// `elide_client_forwarding_headers` is off on a listener built without
    /// the key, and a worker patch turns it on and off again; a patch that
    /// does not name it leaves it as it is. `Context::create_stream`
    /// (`crates/proto/src/protocol/mux/mod.rs`) reads the getter for every stream.
    ///
    /// TO SEE THIS RED: drop the `patch.elide_client_forwarding_headers` arm
    /// from `HttpListener::update_config`.
    #[test]
    fn a_patch_toggles_elide_client_forwarding_headers() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 1043);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("default HTTP listener config");
        let mut listener = HttpListener::new(config, Token(0)).expect("build listener");
        assert!(!listener.get_elide_client_forwarding_headers());

        for (patch, expected) in [(Some(true), true), (None, true), (Some(false), false)] {
            listener
                .update_config(&UpdateHttpListenerConfig {
                    address,
                    elide_client_forwarding_headers: patch,
                    ..Default::default()
                })
                .expect("the patch must be accepted");
            assert_eq!(
                listener.get_elide_client_forwarding_headers(),
                expected,
                "{patch:?}"
            );
        }
    }

    /// A patch the worker refuses leaves the listener exactly as it was
    /// (sozu-proxy/sozu#1703): its configuration and its published answer
    /// registry. Each patch carries fields that validate, then an answer
    /// template that does not parse — the failure the old code only hit
    /// after writing every other field into `self.config`, so the listener
    /// kept a patch it had refused, and a config its templates no longer
    /// matched.
    ///
    /// To SEE THIS RED: in `HttpListener::update_config`, drop the
    /// `validate_patch_templates` call from the up-front checks and write the
    /// fields into `self.config` instead of the candidate copy.
    #[test]
    fn a_rejected_patch_leaves_the_listener_unchanged() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 1042);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("default HTTP listener config");
        let mut listener = HttpListener::new(config, Token(0)).expect("build listener");

        let valid_prefix = UpdateHttpListenerConfig {
            address,
            front_timeout: Some(99),
            sozu_id_header: Some("X-Edge-Id".to_owned()),
            forwarded_headers: Some(ForwardedHeaders::Rfc7239 as i32),
            h2_max_rst_stream_per_window: Some(7),
            ..Default::default()
        };
        let rejected = [
            UpdateHttpListenerConfig {
                answers: BTreeMap::from([(
                    "404".to_owned(),
                    "not a valid http response".to_owned(),
                )]),
                ..valid_prefix.clone()
            },
            UpdateHttpListenerConfig {
                http_answers: Some(CustomHttpAnswers {
                    answer_503: Some("not a valid http response".to_owned()),
                    ..Default::default()
                }),
                ..valid_prefix.clone()
            },
        ];
        for patch in rejected {
            let config_before = listener.config.clone();
            let answers_before = listener.get_answers().clone();
            let error = listener
                .update_config(&patch)
                .expect_err("an unparseable template must be refused");
            assert!(
                matches!(error, ListenerError::TemplateParse(..)),
                "expected TemplateParse, got {error:?}"
            );
            assert_eq!(
                listener.config, config_before,
                "a refused patch must leave the listener configuration unchanged"
            );
            assert!(
                Rc::ptr_eq(&answers_before, listener.get_answers()),
                "a refused patch must not publish a new answer registry"
            );
        }

        listener
            .update_config(&valid_prefix)
            .expect("the valid prefix alone must apply");
        assert_eq!(listener.config.front_timeout, 99);
        assert_eq!(listener.config.sozu_id_header.as_deref(), Some("X-Edge-Id"));
    }

    /// The kernel announces the room of a client once a third of its buffer is
    /// free, so its last bytes of a `101` can leave with a timer. The tunnel begins
    /// there, and relays at once what the backend already said: no event will
    /// announce it again.
    ///
    /// To SEE THIS RED: in `HttpSession::timeout`, close on `CloseSession` and
    /// ignore the rest, or take the tunnel out of `HttpSession::needs_ready_pass`.
    #[test]
    fn a_timer_that_ends_a_101_begins_the_tunnel() {
        let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
        let crate::testing::ServerParts {
            registry,
            sessions,
            pool,
            backends,
            ..
        } = crate::testing::prebuild_server(4, 16_384, false)
            .expect("test server parts must build");
        let address = SocketAddress::new_v4(127, 0, 0, 1, crate::testing::provide_port());
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test listener config must build");
        let listener = HttpListener::new(config, Token(10)).expect("test listener must build");
        let held_pool = Rc::downgrade(&pool);
        let proxy = HttpProxy::new(registry, sessions, pool, Rc::clone(&backends));
        let (front, mut client) = mux::test_support::connected_socket();
        let front_timeout = Duration::from_secs(60);
        let mut session = HttpSession::new(
            Duration::from_secs(30),
            Duration::from_secs(3),
            front_timeout,
            Duration::from_secs(10),
            false,
            false,
            Rc::new(RefCell::new(listener)),
            held_pool,
            Rc::new(RefCell::new(proxy)),
            backends,
            address.into(),
            front.into(),
            address.into(),
            Token(0),
            Duration::ZERO,
        )
        .expect("test session must build");
        let HttpStateMachine::Mux(mux) = &mut session.state else {
            unreachable!("a session on a plain listener begins with its mux")
        };
        let _backend = mux::test_support::hold_a_switch(mux);

        let session: turn::SharedSession = Rc::new(RefCell::new(session));
        clock.advance(front_timeout + Duration::from_secs(1));
        assert_eq!(turn::expire(&session, Token(0)), AfterRun::Run);
        assert_eq!(turn::run(&session), AfterRun::Wait);

        client
            .set_nonblocking(false)
            .and_then(|()| client.set_read_timeout(Some(Duration::from_secs(5))))
            .expect("the client must wait for its bytes, and not for ever");
        let mut received = vec![0; mux::test_support::SWITCH.len()];
        client
            .read_exact(&mut received)
            .expect("the client must get its 101 and what the backend said");
        assert_eq!(received, mux::test_support::SWITCH);
    }

    /// Whom the header of a [`SessionInMemory`] names.
    const CLIENT: ([u8; 4], u16) = ([198, 51, 100, 1], 40_000);

    /// A session on a network held in memory, whose client sent nothing yet.
    struct SessionInMemory {
        session: Rc<RefCell<HttpSession<MemoryNetwork>>>,
        sessions: Rc<RefCell<SessionManager>>,
        token: Token,
        /// The PROXY protocol header that its client has to send.
        header: Vec<u8>,
    }

    /// Its listener expects a PROXY protocol header, then looks for an HTTP/2 preface,
    /// and gives ten seconds to the first request.
    fn session_in_memory() -> SessionInMemory {
        let crate::testing::ServerParts {
            sessions,
            pool,
            backends,
            ..
        } = crate::testing::prebuild_server(16, 16_384, false)
            .expect("test server parts must build");
        let address = SocketAddress::new_v4(192, 0, 2, 1, 80);
        let backend_address = SocketAddr::from(([192, 0, 2, 2], 80));
        let backend = crate::backends::Backend::new("memory-0", backend_address, None, None, None);
        backends.borrow_mut().add_backend("memory", backend);
        let listener_token = sessions
            .borrow_mut()
            .insert_listener_slot(Protocol::HTTPListen);
        // The proxy keeps the pool, for as long as the session lives.
        let held_pool = Rc::downgrade(&pool);
        let mut proxy = HttpProxy::new(MemoryNetwork, sessions.clone(), pool, backends.clone());
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("test listener config must build");
        proxy
            .add_listener(config, listener_token)
            .expect("test listener must register");
        proxy
            .add_http_frontend(RequestHttpFrontend {
                cluster_id: Some("memory".to_owned()),
                address,
                hostname: "memory.test".to_owned(),
                path: PathRule::prefix("/"),
                ..Default::default()
            })
            .expect("test frontend must register");
        let listener = proxy
            .get_listener(&listener_token)
            .expect("the listener was just added");

        let balancer = SocketAddr::from(([203, 0, 113, 1], 443));
        let front_token = Token(sessions.borrow().slab.vacant_key());
        let session = HttpSession::new(
            Duration::from_secs(30),
            Duration::from_secs(3),
            Duration::from_secs(60),
            Duration::from_secs(10),
            true,
            true,
            listener,
            held_pool,
            Rc::new(RefCell::new(proxy)),
            backends,
            address.into(),
            MemoryTransport {
                room: 4_096,
                peer: Some(balancer),
                ..Default::default()
            },
            balancer,
            front_token,
            Duration::ZERO,
        )
        .expect("test session must build");
        let session = Rc::new(RefCell::new(session));
        sessions.borrow_mut().slab.insert(session.clone());
        let header = HeaderV2::new(Command::Proxy, CLIENT.into(), address.into());
        SessionInMemory {
            session,
            sessions,
            token: front_token,
            header: ProxyProtocolHeader::V2(header).into_bytes(),
        }
    }

    /// A session needs nothing from the kernel. On a network held in memory it reads
    /// the PROXY protocol header of its client, sees that no HTTP/2 preface follows,
    /// dials its backend, relays both ways, and gives the backend's token back when it
    /// closes.
    #[test]
    fn a_session_runs_on_a_network_held_in_memory() {
        let SessionInMemory {
            session,
            sessions,
            token: front_token,
            header: mut arrived,
        } = session_in_memory();
        arrived.extend_from_slice(b"GET / HTTP/1.1\r\nHost: memory.test\r\n\r\n");
        session.borrow_mut().state.front_socket().arrived = arrived;

        /// The session's connection to its backend, and the token it has.
        fn backend_of(session: &mut HttpSession<MemoryNetwork>) -> (Token, &mut MemoryTransport) {
            let HttpStateMachine::Mux(mux) = &mut session.state else {
                panic!("a session whose request is on its way has a mux");
            };
            let backend = mux.router.backends.iter_mut().next();
            let (token, connection) = backend.expect("the session dialed");
            (*token, connection.socket_handler_mut())
        }
        let stays_open = |token: Token, events: Ready| {
            let shared = session.clone();
            let mut session = session.borrow_mut();
            session.update_readiness(token, events);
            !session.ready(shared)
        };
        let both = Ready::READABLE | Ready::WRITABLE;
        assert!(stays_open(front_token, both));
        let (back_token, _) = backend_of(&mut session.borrow_mut());
        assert!(stays_open(back_token, Ready::WRITABLE));
        {
            let mut session = session.borrow_mut();
            let (_, backend) = backend_of(&mut session);
            let request = String::from_utf8_lossy(&backend.sent);
            assert!(request.starts_with("GET / HTTP/1.1\r\nHost: memory.test\r\n"));
            assert!(
                request.contains("X-Forwarded-For: 198.51.100.1\r\n"),
                "the client is the one of the PROXY protocol header: {request}"
            );
            backend.arrived = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong".to_vec();
        }
        assert!(stays_open(back_token, both));
        {
            let mut session = session.borrow_mut();
            let response = String::from_utf8_lossy(&session.state.front_socket().sent).into_owned();
            assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
            assert!(response.ends_with("\r\n\r\npong"), "{response}");
        }

        session.borrow_mut().close();
        assert!(
            !sessions.borrow().slab.contains(back_token.0),
            "a closed session gives the backend's token back"
        );
    }

    /// What a client gets of `answer`, which its backend sent at once with the end of
    /// its stream, and whether its session is over.
    fn received_of(answer: &[u8]) -> (String, bool) {
        let SessionInMemory {
            session,
            sessions: _sessions,
            token,
            header: mut arrived,
        } = session_in_memory();
        arrived.extend_from_slice(b"GET / HTTP/1.1\r\nHost: memory.test\r\n\r\n");
        session.borrow_mut().state.front_socket().arrived = arrived;
        let over = |token: Token, events: Ready| {
            let shared = session.clone();
            let mut session = session.borrow_mut();
            session.update_readiness(token, events);
            session.ready(shared)
        };
        let both = Ready::READABLE | Ready::WRITABLE;
        assert!(!over(token, both), "the request is on its way");
        let backend_token = {
            let mut session = session.borrow_mut();
            let HttpStateMachine::Mux(mux) = &mut session.state else {
                panic!("a session whose request is on its way has a mux");
            };
            let backend = mux.router.backends.iter_mut().next();
            let (token, connection) = backend.expect("the session dialed");
            let backend = connection.socket_handler_mut();
            backend.arrived = answer.to_vec();
            backend.ended = true;
            *token
        };
        let over = over(backend_token, both | Ready::HUP);
        let received = session.borrow_mut().state.front_socket().sent.clone();
        (String::from_utf8_lossy(&received).into_owned(), over)
    }

    /// A backend that sends an interim response, the beginning of the final one and
    /// the end of its stream at once has its client told as much as without the interim
    /// response: the final head, what came of its body, then a close that cuts it.
    ///
    /// What follows an interim head waits in the buffer until that head has left. The
    /// read that then parses it has nothing new to read but the end, and acting on it
    /// before the client is offered the final head loses that head.
    ///
    /// TO SEE THIS RED: in `ConnectionH1::handle_read`
    /// (`crates/proto/src/protocol/mux/h1.rs`), set `end_waits` to `false`. A client gets
    /// the interim heads alone, unless the backend said that it would close.
    #[test]
    fn a_response_cut_behind_an_interim_one_reaches_its_client() {
        const HINTS: &str = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\n";
        for (framing, body) in [
            ("Content-Length: 5\r\n", "abc"),
            ("Content-Length: 5\r\nConnection: close\r\n", "abc"),
            ("Transfer-Encoding: chunked\r\n", "3\r\nabc\r\n"),
            ("Transfer-Encoding: chunked\r\n", ""),
            ("Connection: close\r\n", "abc"),
        ] {
            let response = format!("HTTP/1.1 200 OK\r\n{framing}\r\n{body}");
            for interims in [0, 1, 2] {
                let hints = HINTS.repeat(interims);
                let (received, over) = received_of(format!("{hints}{response}").as_bytes());
                let case = format!("{framing:?}, {interims} interim responses: {received:?}");
                assert_eq!(
                    received.matches(" 103 Early Hints").count(),
                    interims,
                    "{case}"
                );
                assert!(received.contains("HTTP/1.1 200 OK\r\n"), "{case}");
                assert!(received.ends_with(&format!("\r\n\r\n{body}")), "{case}");
                assert!(over, "{case}: the end of the response is the close");
            }
        }
    }

    /// The state of a session whose client has sent a request.
    type MemoryMux = mux::Mux<MemoryTransport, HttpListener, MemoryTransport>;

    impl SessionInMemory {
        /// A session whose cluster speaks HTTP/2 when `http2` is set, and whose client
        /// sent `bytes`. They ask for something: a backend is dialed.
        fn of_a_client(http2: bool, bytes: &[u8]) -> Self {
            let mut memory = session_in_memory();
            memory.configure(http2);
            let arrived = [&memory.header, bytes].concat();
            memory.session.borrow_mut().state.front_socket().arrived = arrived;
            memory.header.clear();
            memory.run(memory.token, Ready::READABLE | Ready::WRITABLE);
            memory
        }

        /// Give its cluster to the proxy, or replace it.
        fn configure(&self, http2: bool) {
            let proxy = self.session.borrow().proxy.clone();
            let cluster = Cluster {
                cluster_id: "memory".to_owned(),
                http2: Some(http2),
                ..Default::default()
            };
            let configured = proxy.borrow_mut().add_cluster(cluster);
            configured.expect("the test cluster must register");
        }

        fn mux<T>(&self, look: impl FnOnce(&mut MemoryMux) -> T) -> T {
            match &mut self.session.borrow_mut().state {
                HttpStateMachine::Mux(mux) => look(mux),
                _ => panic!("a session whose request is on its way has a mux"),
            }
        }

        /// Let the session run with `events` on the connection `token`, and answer whether
        /// it goes on.
        fn run(&self, token: Token, events: Ready) -> bool {
            let shared = self.session.clone();
            let mut session = self.session.borrow_mut();
            session.update_readiness(token, events);
            !session.ready(shared)
        }

        /// The client says `bytes`. What the session tells it from there on is
        /// [`Self::told`].
        fn client_says(&self, bytes: &[u8]) -> bool {
            self.session.borrow_mut().state.front_socket().arrived = bytes.to_vec();
            self.run(self.token, Ready::READABLE | Ready::WRITABLE)
        }

        /// What a soft stop makes of the session `after` it was ordered, at `stop`. A
        /// pass asks a session once for each of its tokens, and must hear the same.
        fn stopped(&self, stop: Instant, after: Duration) -> SoftStopDrain {
            let ask = || {
                let mut session = self.session.borrow_mut();
                session.soft_stop_drain(stop, stop + after)
            };
            let verdict = ask();
            assert_eq!(ask(), verdict, "asked again {after:?} after the stop");
            verdict
        }

        /// Give its listener this `drain_timeout_seconds`.
        fn drains_for(&self, seconds: Option<u32>) {
            let listener = self.session.borrow().listener.clone();
            listener.borrow_mut().config.drain_timeout_seconds = seconds;
        }

        /// `bytes` of the client reach the socket, and no event says so yet.
        fn client_sent(&self, bytes: &[u8]) {
            self.session.borrow_mut().state.front_socket().arrived = bytes.to_vec();
        }

        /// A session whose client was served one request, and has the next one to send.
        /// The second value is its connection to the backend.
        fn idle() -> (Self, Token) {
            let memory = Self::of_a_client(false, ASK);
            let backend = memory.dialed()[0];
            assert!(memory.backend_says(backend, PONG));
            let told = memory.told();
            assert!(told.ends_with(b"pong") && !announces_close(&told));
            memory.asked(backend);
            (memory, backend)
        }

        /// What the client was told since the last time that it was looked at.
        fn told(&self) -> Vec<u8> {
            std::mem::take(&mut self.session.borrow_mut().state.front_socket().sent)
        }

        /// The connections to the backends, in the order in which they were dialed.
        fn dialed(&self) -> Vec<Token> {
            self.mux(|mux| mux.router.backends.keys().copied().collect())
        }

        fn backend<T>(&self, token: Token, look: impl FnOnce(&mut MemoryTransport) -> T) -> T {
            self.mux(|mux| {
                let connection = mux.router.backends.get_mut(&token);
                look(
                    connection
                        .expect("the session keeps it")
                        .socket_handler_mut(),
                )
            })
        }

        /// The backend at the end of `token` says `bytes`, and reads what comes. What it
        /// reads is [`Self::asked`].
        fn backend_says(&self, token: Token, bytes: &[u8]) -> bool {
            self.backend(token, |backend| backend.arrived.extend_from_slice(bytes));
            self.run(token, Ready::READABLE | Ready::WRITABLE)
        }

        /// What the backend at the end of `token` was sent since the last time that it was
        /// looked at.
        fn asked(&self, token: Token) -> Vec<u8> {
            self.run(token, Ready::WRITABLE);
            self.backend(token, |backend| std::mem::take(&mut backend.sent))
        }

        /// The connections and the requests that the accounts of the backend hold.
        fn accounts(&self) -> (usize, usize) {
            self.look_at_backend(|backend| (backend.active_connections, backend.active_requests))
        }

        /// What the backend has of the requests: those that wait for a connection to it, those
        /// whose answer is due, and those that it was sent.
        fn counts(&self) -> [usize; 3] {
            self.look_at_backend(|backend| {
                let latency = &backend.request_latency;
                [latency.held(), latency.due(), backend.active_requests]
            })
        }

        fn look_at_backend<T>(&self, look: impl FnOnce(&crate::backends::Backend) -> T) -> T {
            let proxy = self.session.borrow().proxy.clone();
            let backends = proxy.borrow().backends.clone();
            let backend = backends.borrow().backends["memory"].backends[0].clone();
            let backend = backend.borrow();
            look(&backend)
        }

        /// Let the time pass until a timer of the session closes it, and answer whether it
        /// goes on after all of them.
        fn times_out(&self, clock: &clock::GivenClock) -> bool {
            let shared: turn::SharedSession = self.session.clone();
            for _ in 0..600 {
                clock.advance(Duration::from_secs(1));
                let due = self.mux(|mux| {
                    let due =
                        |deadline: Option<Instant>| deadline.is_some_and(|at| at < clock::now());
                    let backends = mux.router.backends.iter();
                    let mut tokens: Vec<Token> = backends
                        .filter(|(_, backend)| due(backend.poll_timeout()))
                        .map(|(token, _)| *token)
                        .collect();
                    tokens.extend(due(mux.frontend.poll_timeout()).then_some(self.token));
                    tokens
                });
                for token in due {
                    let mut after = turn::expire(&shared, token);
                    if after == AfterRun::Run {
                        after = turn::run(&shared);
                    }
                    if after == AfterRun::Close {
                        return false;
                    }
                }
            }
            true
        }
    }

    const ASK: &[u8] = b"GET / HTTP/1.1\r\nHost: memory.test\r\n\r\n";
    const PONG: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong";
    /// What a soft stop gives a client between two requests whose listener does not say.
    const GRACE: Duration = Duration::from_secs(5);
    const EXPIRED: SoftStopDrain = SoftStopDrain::Expired(DrainedSession::Http1);

    fn announces_close(response: &[u8]) -> bool {
        String::from_utf8_lossy(response).contains("\r\nConnection: close\r\n")
    }

    /// An HTTP/1.1 client between two requests keeps its connection for
    /// `drain_timeout_seconds` when the worker stops, five seconds when its listener
    /// does not say, and not at all when it says 0. One that was sending the head of its
    /// second request has the same time.
    ///
    /// TO SEE THIS RED: have `idle_drain_timeout_from_seconds` (`crates/proto/src/lib.rs`)
    /// read an absent value as 0, or a 0 as absent. Or have `Mux::awaits_first_request`
    /// (`crates/proto/src/protocol/mux/mod.rs`) say so of a client that had one request.
    #[test]
    fn a_soft_stop_leaves_a_client_between_two_requests_its_drain_timeout() {
        for begun in [&b""[..], &ASK[..20]] {
            for (seconds, grace) in [(None, 5), (Some(0), 0), (Some(2), 2), (Some(60), 60)] {
                let case = format!("{} bytes, {seconds:?}", begun.len());
                let (memory, _) = SessionInMemory::idle();
                assert!(begun.is_empty() || memory.client_says(begun));
                memory.drains_for(seconds);
                let stop = Instant::now();
                let grace = Duration::from_secs(grace);
                if grace.is_zero() {
                    let verdict = memory.stopped(stop, grace);
                    assert_eq!(verdict, SoftStopDrain::Close, "{case}");
                    continue;
                }
                for remaining in [grace, Duration::from_millis(1)] {
                    let kind = DrainedSession::Http1;
                    let expected = SoftStopDrain::Draining { kind, remaining };
                    let verdict = memory.stopped(stop, grace - remaining);
                    assert_eq!(verdict, expected, "{case}");
                }
                assert_eq!(memory.stopped(stop, grace), EXPIRED, "{case}");
            }
        }
    }

    /// A client that has asked for nothing yet has no part in that, whatever its listener
    /// says: `Worker::first_request_by` (`crates/proto/src/server.rs`) gives it its time, and
    /// asks the session once it is over. It closes then.
    ///
    /// TO SEE THIS RED: in `HttpSession::soft_stop_drain`, do not ask
    /// `HttpSession::awaits_first_request`.
    #[test]
    fn a_client_that_has_asked_for_nothing_has_no_drain_timeout() {
        for sent in [None, Some(&b""[..]), Some(&ASK[..20])] {
            for seconds in [None, Some(0), Some(60)] {
                let memory = session_in_memory();
                if let Some(begun) = sent {
                    assert!(memory.client_says(&[&memory.header, begun].concat()));
                }
                memory.drains_for(seconds);
                assert!(memory.session.borrow().awaits_first_request());
                let verdict = memory.stopped(Instant::now(), Duration::ZERO);
                assert_eq!(verdict, SoftStopDrain::Close, "{sent:?}, {seconds:?}");
            }
        }
    }

    /// The first request of a client, under way when the worker stops or sent in the two
    /// seconds that it has for it then, ends its connection, and its answer says so. The
    /// client is never between two requests, whatever `drain_timeout_seconds` says.
    ///
    /// TO SEE THIS RED: in `Mux::announce_last_exchange`
    /// (`crates/proto/src/protocol/mux/mod.rs`), leave `HttpContext::closing` of a stream
    /// that waits for its response alone.
    #[test]
    fn a_first_request_under_way_when_the_worker_stops_ends_its_connection() {
        for seconds in [None, Some(0), Some(60)] {
            let memory = SessionInMemory::of_a_client(false, ASK);
            memory.drains_for(seconds);
            assert!(!memory.session.borrow().awaits_first_request());
            let verdict = memory.stopped(Instant::now(), Duration::ZERO);
            assert_eq!(verdict, SoftStopDrain::Busy, "{seconds:?}");
            let backend = memory.dialed()[0];
            let goes_on = memory.backend_says(backend, PONG);
            let told = memory.told();
            assert!(told.ends_with(b"pong") && announces_close(&told));
            assert!(!goes_on, "{seconds:?}: the connection closes behind it");
        }
    }

    /// The first request of a client can come in the two seconds that a stopping worker
    /// gives it, and have the page of an operator for an answer in the same turn: nothing
    /// told the session that it stops by then, and the page does not say that the connection
    /// closes. The client is between two requests from there on, and its next answer says so.
    ///
    /// TO SEE THIS RED: have `Mux::awaits_first_request`
    /// (`crates/proto/src/protocol/mux/mod.rs`) say so of a client that had one request.
    #[test]
    fn a_first_request_answered_in_its_own_turn_leaves_its_client_one_more() {
        const PAGE: &str = "HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\n\r\npage";
        let request = b"GET / HTTP/1.1\r\nHost: nowhere.test\r\n\r\n";

        let memory = session_in_memory();
        let page = BTreeMap::from([("404".to_owned(), PAGE.to_owned())]);
        let page = HttpAnswers::new(&page).expect("the page must build");
        let listener = memory.session.borrow().listener.clone();
        *listener.borrow().answers.borrow_mut() = page;

        assert!(memory.client_says(&[&memory.header, &request[..]].concat()));
        let told = memory.told();
        assert!(told.ends_with(b"page") && !announces_close(&told));
        let verdict = memory.stopped(Instant::now(), Duration::ZERO);
        assert!(
            matches!(verdict, SoftStopDrain::Draining { .. }),
            "{verdict:?}"
        );
        assert!(!memory.client_says(request), "the connection ends");
        let told = memory.told();
        assert!(told.ends_with(b"page") && announces_close(&told));
    }

    /// A request that comes while the worker stops is served, and its answer says that it
    /// is the last one: the client does not send another on a connection that ends.
    ///
    /// TO SEE THIS RED: in `Mux::announce_last_exchange`
    /// (`crates/proto/src/protocol/mux/mod.rs`), leave `HttpContext::closing` of an idle
    /// stream alone.
    #[test]
    fn a_request_of_a_stopping_worker_is_served_and_ends_its_connection() {
        let (memory, backend) = SessionInMemory::idle();
        let stop = Instant::now();
        let verdict = memory.stopped(stop, Duration::ZERO);
        assert!(matches!(verdict, SoftStopDrain::Draining { .. }));

        assert!(memory.client_says(ASK));
        assert!(!memory.asked(backend).is_empty(), "the backend has it");
        let verdict = memory.stopped(stop, Duration::from_secs(1));
        assert_eq!(verdict, SoftStopDrain::Busy, "a request is under way");
        let goes_on = memory.backend_says(backend, PONG);
        let told = memory.told();
        assert!(told.ends_with(b"pong") && announces_close(&told));
        assert!(!goes_on, "the connection closes behind it");
    }

    /// A request that a client sends in the time that a soft stop leaves it counts on its
    /// backend as any other one, while its connection opens (`RequestLatency::held`) and while
    /// its answer is due (`RequestLatency::due`). Neither the passes of the stop nor its
    /// deadline change that. Once it ends, in any way, its backend has nothing left of it: the
    /// requests that the worker still serves are shared by these counts (sozu-proxy/sozu#676).
    ///
    /// TO SEE THIS RED: drop the call of `Context::record_streams_unanswered` in
    /// `Mux::close_backend_connections` (`crates/proto/src/protocol/mux/mod.rs`), or that in
    /// the arm of `Mux::ready_inner` for a dial that failed.
    #[test]
    fn a_request_sent_during_a_soft_stop_counts_on_its_backend_until_it_ends() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum End {
            /// The backend answers, and the connection closes behind the answer.
            Answered,
            /// Nobody says anything more, until a timer of the session ends it.
            TimesOut,
            ClientLeaves,
            /// The worker closes the session, as it does when its own time is over.
            SessionCloses,
        }

        for opens in [true, false] {
            for end in [
                End::Answered,
                End::TimesOut,
                End::ClientLeaves,
                End::SessionCloses,
            ] {
                let case = format!("{end:?}, its connection opens: {opens}");
                let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
                let (memory, rested) = SessionInMemory::idle();
                // The backend of the first request left: the next one dials.
                memory.backend(rested, |backend| backend.ended = true);
                assert!(memory.run(rested, Ready::READABLE | Ready::HUP), "{case}");
                assert_eq!(memory.dialed(), [], "{case}: premise");

                let stop = clock::now();
                let verdict = memory.stopped(stop, Duration::ZERO);
                assert!(
                    matches!(verdict, SoftStopDrain::Draining { .. }),
                    "{case}: {verdict:?}"
                );
                assert_eq!(memory.counts(), [0, 0, 0], "{case}: it asks for nothing");
                clock.advance(Duration::from_secs(1));
                assert!(memory.client_says(ASK), "{case}");
                let backend = memory.dialed()[0];
                let counts = match opens {
                    true => {
                        assert!(!memory.asked(backend).is_empty(), "{case}: it has it");
                        [0, 1, 1]
                    }
                    false => [1, 0, 0],
                };
                assert_eq!(memory.counts(), counts, "{case}");
                for after in [Duration::from_secs(1), GRACE] {
                    let verdict = memory.stopped(stop, after);
                    assert_eq!(verdict, SoftStopDrain::Busy, "{case}, {after:?}");
                    assert_eq!(memory.counts(), counts, "{case}, {after:?}");
                }

                let goes_on = match end {
                    End::Answered => {
                        memory.asked(backend);
                        memory.backend_says(backend, PONG)
                    }
                    End::TimesOut => memory.times_out(&clock),
                    End::ClientLeaves => {
                        memory.session.borrow_mut().state.front_socket().ended = true;
                        // One that only ends its side can still wait for the answer.
                        let events = Ready::READABLE | Ready::HUP | Ready::ERROR;
                        memory.run(memory.token, events)
                    }
                    End::SessionCloses => false,
                };
                assert!(!goes_on, "{case}: the connection ends with its request");
                memory.session.borrow_mut().close();
                assert_eq!(memory.counts(), [0, 0, 0], "{case}");
            }
        }
    }

    /// A WebSocket that an idle client asks for while the worker stops does not begin: the
    /// worker would cut it. The backend gets a request without `Upgrade`, and its answer,
    /// often an error, says that the connection closes. The client connects again.
    ///
    /// TO SEE THIS RED: in `Mux::announce_last_exchange`
    /// (`crates/proto/src/protocol/mux/mod.rs`), leave `HttpContext::closing` of an idle
    /// stream alone: the backend is asked for the WebSocket.
    #[test]
    fn a_stopping_worker_begins_no_websocket() {
        let (memory, backend) = SessionInMemory::idle();
        let verdict = memory.stopped(Instant::now(), Duration::ZERO);
        assert!(matches!(verdict, SoftStopDrain::Draining { .. }));

        let ask = b"GET /chat HTTP/1.1\r\nHost: memory.test\r\nConnection: Upgrade\r\n\
            Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        assert!(memory.client_says(ask));
        let asked = String::from_utf8(memory.asked(backend)).expect("a request is text");
        assert!(asked.starts_with("GET /chat HTTP/1.1\r\n"), "{asked}");
        assert!(!asked.to_lowercase().contains("upgrade"), "{asked}");

        let refusal = b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\n\r\n";
        assert!(
            !memory.backend_says(backend, refusal),
            "the connection ends"
        );
        let told = memory.told();
        assert!(told.starts_with(b"HTTP/1.1 426 ") && announces_close(&told));
    }

    /// A response whose head left before the stop did not say that it is the last one. Its
    /// connection outlives it, and the next answer says so.
    ///
    /// TO SEE THIS RED: in `Mux::announce_last_exchange`, set `HttpContext::closing`
    /// whatever was read of the response: the connection closes behind a response that did
    /// not announce it. Or, in `ConnectionH1::handle_write`
    /// (`crates/proto/src/protocol/mux/h1.rs`), do not carry `closes_after_next` over to the
    /// next request: the one that waits behind the response is told nothing.
    #[test]
    fn a_response_begun_before_the_stop_leaves_its_client_one_more_request() {
        for waits_behind in [false, true] {
            let memory = SessionInMemory::of_a_client(false, ASK);
            let backend = memory.dialed()[0];
            memory.asked(backend);
            let (begun, rest) = PONG.split_at(PONG.len() - 2);
            assert!(memory.backend_says(backend, begun));
            let verdict = memory.stopped(Instant::now(), Duration::ZERO);
            assert_eq!(verdict, SoftStopDrain::Busy);
            if waits_behind {
                assert!(memory.client_says(ASK));
            }
            assert!(memory.backend_says(backend, rest), "{waits_behind}");
            let told = memory.told();
            assert!(told.ends_with(b"pong") && !announces_close(&told));

            if !waits_behind {
                assert!(memory.client_says(ASK));
            }
            assert!(!memory.asked(backend).is_empty(), "the backend has it");
            let goes_on = memory.backend_says(backend, PONG);
            assert!(announces_close(&memory.told()), "{waits_behind}");
            assert!(!goes_on, "{waits_behind}");
        }
    }

    /// Such a response ends its connection when it lasts for longer than the time that the
    /// stop gives: the deadline bounds the stop. A request that waits behind it reaches no
    /// backend and gets no answer, and the response could not say so.
    /// [`a_response_begun_before_the_stop_leaves_its_client_one_more_request`] is the other
    /// side of the deadline.
    ///
    /// TO SEE THIS RED: in `SoftStopDrain::for_http1` (`crates/proto/src/lib.rs`), answer
    /// `SoftStopDrain::Busy` for `Http1Exchange::UnderWay` at any time.
    #[test]
    fn a_response_that_outlives_the_deadline_of_the_stop_ends_its_connection() {
        let memory = SessionInMemory::of_a_client(false, ASK);
        let backend = memory.dialed()[0];
        memory.asked(backend);
        let (begun, rest) = PONG.split_at(PONG.len() - 2);
        assert!(memory.backend_says(backend, begun));
        let stop = Instant::now();
        let in_time = memory.stopped(stop, Duration::ZERO);
        assert_eq!(in_time, SoftStopDrain::Busy);
        assert!(memory.client_says(ASK));
        let too_late = memory.stopped(stop, GRACE);
        assert_eq!(too_late, SoftStopDrain::Busy, "the response ends first");

        memory.backend_says(backend, rest);
        let told = memory.told();
        assert!(told.ends_with(b"pong") && !announces_close(&told));
        assert!(memory.asked(backend).is_empty(), "no backend has the next");
        assert_eq!(memory.stopped(stop, GRACE), SoftStopDrain::Close);
    }

    /// A client that sends several requests at once gets the answer of the first one, which
    /// announces the close. The others reach no backend, and are read: a close that leaves
    /// bytes unread resets the connection.
    ///
    /// TO SEE THIS RED: as for
    /// [`a_request_of_a_stopping_worker_is_served_and_ends_its_connection`].
    #[test]
    fn a_stopping_worker_answers_the_first_of_the_requests_sent_at_once() {
        let (memory, backend) = SessionInMemory::idle();
        memory.stopped(Instant::now(), Duration::ZERO);
        assert!(memory.client_says(&ASK.repeat(3)));
        let asked = String::from_utf8(memory.asked(backend)).expect("a request is text");
        assert_eq!(asked.matches("GET /").count(), 1, "{asked}");
        memory.backend_says(backend, PONG);
        let told = String::from_utf8(memory.told()).expect("a response is text");
        assert_eq!(told.matches("HTTP/1.1 200").count(), 1, "{told}");
        assert!(announces_close(told.as_bytes()), "{told}");
        let mut session = memory.session.borrow_mut();
        assert!(session.state.front_socket().arrived.is_empty());
    }

    /// A request that waits in the socket when the time is over, whole or from the middle of
    /// its head on, is served: the session has one more turn of the event loop. It has one
    /// alone. What is there may not end the head, and the event that announces it may be
    /// lost.
    ///
    /// TO SEE THIS RED: in `SoftStopDrain::for_http1` (`crates/proto/src/lib.rs`), never
    /// grant that turn; or grant it whenever `has_input` says so; or grant it to the first
    /// token of a pass alone.
    #[test]
    fn a_soft_stop_leaves_one_turn_to_what_waits_in_the_socket() {
        let later = GRACE + Duration::from_millis(1);
        for (read, sent, runs, end) in [
            (&b""[..], ASK, true, SoftStopDrain::Busy),
            (&ASK[..20], &ASK[20..], true, SoftStopDrain::Busy),
            (b"", &ASK[..20], true, EXPIRED),
            (b"", ASK, false, EXPIRED),
        ] {
            let (memory, backend) = SessionInMemory::idle();
            assert!(read.is_empty() || memory.client_says(read));
            let stop = Instant::now();
            memory.stopped(stop, Duration::ZERO);
            memory.client_sent(sent);
            assert_eq!(memory.stopped(stop, GRACE), SoftStopDrain::Busy);
            if runs {
                assert!(memory.run(memory.token, Ready::READABLE | Ready::WRITABLE));
            }
            let case = format!("{} bytes behind {}, runs: {runs}", sent.len(), read.len());
            assert_eq!(memory.stopped(stop, later), end, "{case}");
            if end == SoftStopDrain::Busy {
                assert!(!memory.asked(backend).is_empty(), "the backend has it");
                assert!(!memory.backend_says(backend, PONG), "it was the last one");
                assert!(announces_close(&memory.told()));
            }
        }
    }

    /// The bytes of a head that a client sends slowly give it that turn once, however many
    /// of them follow.
    ///
    /// TO SEE THIS RED: in `SoftStopDrain::for_http1` (`crates/proto/src/lib.rs`), grant
    /// that turn whenever `has_input` says so.
    #[test]
    fn a_soft_stop_does_not_wait_for_the_rest_of_a_slow_head() {
        let (memory, _) = SessionInMemory::idle();
        assert!(memory.client_says(&ASK[..20]));
        memory.client_sent(&ASK[20..22]);
        let stop = Instant::now();
        assert_eq!(memory.stopped(stop, GRACE), SoftStopDrain::Busy);
        assert!(memory.run(memory.token, Ready::READABLE));
        memory.client_sent(&ASK[22..24]);
        let later = GRACE + Duration::from_millis(1);
        assert_eq!(memory.stopped(stop, later), EXPIRED);
    }

    /// A kept connection may close under a request that it took and never answered. The
    /// request is sent again then, with the bytes that the first connection was sent, and
    /// without a second look at its route. Two things make that impossible, and its client
    /// gets a 502: its cluster speaks HTTP/2 meanwhile, or its route is gone.
    ///
    /// TO SEE THIS RED: in `Router::plan_connect`
    /// (`crates/proto/src/protocol/mux/router.rs`), drop the refusal of a request whose
    /// cluster switched to HTTP/2, or route a request that lost its cluster; or answer
    /// `ReplayRefused` with a 503 in `Mux::ready_inner`.
    #[test]
    fn a_request_that_cannot_be_sent_again_is_answered_502() {
        const FIRST: &[u8] = b"GET /1 HTTP/1.1\r\nHost: memory.test\r\n\r\n";
        const SECOND: &[u8] = b"GET /2 HTTP/1.1\r\nHost: memory.test\r\n\r\n";
        const PONG: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong";

        for change in ["none", "HTTP/2", "no route"] {
            let memory = SessionInMemory::of_a_client(false, FIRST);
            let [kept] = memory.dialed()[..] else {
                panic!("premise: the first request dials one backend")
            };
            assert!(memory.asked(kept).starts_with(b"GET /1 "));
            assert!(memory.backend_says(kept, PONG));
            assert!(memory.told().ends_with(b"pong"));
            assert!(memory.client_says(SECOND));
            let sent = memory.asked(kept);
            assert!(sent.starts_with(b"GET /2 "), "premise: it took the request");

            match change {
                "HTTP/2" => memory.configure(true),
                "no route" => memory.mux(|mux| mux.context.streams[0].context.cluster_id = None),
                _ => {}
            }
            memory.backend(kept, |backend| backend.ended = true);
            memory.run(kept, Ready::READABLE | Ready::HUP);

            let (told, dialed) = (memory.told(), memory.dialed());
            if change == "none" {
                assert_eq!(told, b"", "premise: the request is sent again");
                let [fresh] = dialed[..] else {
                    panic!("premise: on one other connection, not {dialed:?}")
                };
                assert!(!memory.backend(fresh, |backend| backend.ended), "premise");
                assert_eq!(memory.asked(fresh), sent);
            } else {
                let told = String::from_utf8_lossy(&told);
                assert!(told.starts_with("HTTP/1.1 502 "), "{change}: {told}");
                assert_eq!(dialed, [], "{change}: no backend is asked");
            }
        }
    }

    /// An HTTP/2 frame: its type, its flags, its stream and what it holds.
    type Frame<'a> = (u8, u8, u32, &'a [u8]);

    /// What an HTTP/2 client says first, and what a backend answers it: SETTINGS that
    /// change nothing, the backend's with an acknowledgement.
    const CLIENT_OPENS: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0";
    const BACKEND_OPENS: &[u8] = b"\0\0\0\x04\0\0\0\0\0\0\0\0\x04\x01\0\0\0\0";
    /// GET, http, / and the authority: a field block that needs no dynamic table.
    const GET: &[u8] = b"\x82\x86\x84\x01\x0bmemory.test";
    /// `:status: 200`, in the static table.
    const OK: &[u8] = b"\x88";

    fn wire((kind, flags, stream, payload): Frame) -> Vec<u8> {
        let size = (payload.len() as u32).to_be_bytes();
        [&size[1..], &[kind, flags], &stream.to_be_bytes(), payload].concat()
    }

    /// A HEADERS frame that holds a whole message.
    fn whole(stream: u32, fields: &[u8]) -> Vec<u8> {
        wire((1, 5, stream, fields))
    }

    /// The frames of `bytes`, behind the preface of a client if it is there.
    fn frames(mut bytes: &[u8]) -> Vec<Frame<'_>> {
        let mut frames = Vec::new();
        bytes = bytes.strip_prefix(&CLIENT_OPENS[..24]).unwrap_or(bytes);
        while let Some((head, rest)) = bytes.split_first_chunk::<9>() {
            let [a, b, c, kind, flags, stream @ ..] = *head;
            let (payload, rest) = rest.split_at(u32::from_be_bytes([0, a, b, c]) as usize);
            frames.push((kind, flags, u32::from_be_bytes(stream), payload));
            bytes = rest;
        }
        assert_eq!(bytes, b"", "every frame is whole");
        frames
    }

    /// The streams of the HEADERS frames of `bytes`, and the first field of each: the
    /// method of a request, the status of a response.
    fn heads(bytes: &[u8]) -> Vec<(u32, u8)> {
        let frames = frames(bytes).into_iter().filter(|frame| frame.0 == 1);
        frames
            .map(|(_, _, stream, block)| (stream, block[0]))
            .collect()
    }

    /// A connection to a backend that drains takes no other request. Nothing is left to do
    /// on it behind the last one that it has, whatever ends that one, and it closes: a
    /// backend that said goodbye may wait for it.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::remove_dead_stream`
    /// (`crates/proto/src/protocol/mux/h2.rs`), do not arm the write pass that closes it.
    #[test]
    fn a_drained_connection_to_a_backend_closes_behind_its_last_request() {
        // GOAWAY(NO_ERROR): the only request is the last one that the backend looks at.
        let goodbye = wire((7, 0, 0, &[0, 0, 0, 1, 0, 0, 0, 0]));
        // RST_STREAM(INTERNAL_ERROR).
        let reset = wire((3, 0, 1, &[0, 0, 0, 2]));

        let answer = whole(1, OK);
        for (http2, end) in [(true, &answer), (false, &answer), (true, &reset)] {
            let asks = match http2 {
                true => [CLIENT_OPENS, &whole(1, GET)].concat(),
                false => b"GET / HTTP/1.1\r\nHost: memory.test\r\n\r\n".to_vec(),
            };
            let memory = SessionInMemory::of_a_client(true, &asks);
            let [left] = memory.dialed()[..] else {
                panic!("premise: the request dials one backend")
            };
            assert!(memory.backend_says(left, BACKEND_OPENS));
            assert_eq!(heads(&memory.asked(left)), [(1, GET[0])]);
            memory.told();

            assert!(memory.backend_says(left, &goodbye));
            assert_eq!(memory.dialed(), [left], "it still owes an answer");
            assert_eq!(memory.accounts(), (1, 1));
            assert!(memory.backend_says(left, end), "the session goes on");
            assert_ne!(memory.told(), b"", "premise: the client has its answer");
            assert_eq!(memory.dialed(), [], "HTTP/2 client: {http2}, {end:?}");
            assert_eq!(memory.accounts(), (0, 0));
        }
    }

    /// A backend that leaves names the last request that it looked at (RFC 9113 §6.8). The
    /// one behind it, of which nothing was written yet, goes to another connection, and
    /// its client only sees the response.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::handle_goaway_frame`
    /// (`crates/proto/src/protocol/mux/h2.rs`), drop the call of `relink_stream`: the
    /// client gets a 503. Or drop `!backend.is_draining()` from `Router::plan_connect`
    /// (`crates/proto/src/protocol/mux/router.rs`): it gets one too, from the connection
    /// that refused its request.
    #[test]
    fn a_request_refused_before_it_was_encoded_is_sent_on_another_connection() {
        const HTTP1: &[u8] = b"GET / HTTP/1.1\r\nHost: memory.test\r\n\r\n";

        for http2 in [true, false] {
            let (first, second) = match http2 {
                true => ([CLIENT_OPENS, &whole(1, GET)].concat(), whole(3, GET)),
                false => (HTTP1.to_vec(), HTTP1.to_vec()),
            };
            let memory = SessionInMemory::of_a_client(true, &first);
            let [left] = memory.dialed()[..] else {
                panic!("premise: the first request dials one backend")
            };
            assert!(memory.backend_says(left, BACKEND_OPENS));
            assert_eq!(heads(&memory.asked(left)), [(1, GET[0])]);
            assert!(memory.backend_says(left, &whole(1, OK)));
            memory.told();

            // The answer to a PING finds no room, and the next request waits behind it.
            memory.backend(left, |backend| backend.room = 0);
            assert!(memory.backend_says(left, &wire((6, 0, 0, &[0; 8]))));
            assert!(memory.client_says(&second));
            memory.mux(|mux| {
                let mut streams = mux.context.streams.iter();
                let waits = streams.find(|stream| stream.state == mux::StreamState::Linked(left));
                let front = &waits.expect("premise: the same connection has it").front;
                assert!(front.out.is_empty() && !front.consumed, "premise");
            });

            // GOAWAY(NO_ERROR): the first request is the last one that it looked at.
            memory.backend_says(left, &wire((7, 0, 0, &[0, 0, 0, 1, 0, 0, 0, 0])));
            let dialed = memory.dialed();
            let Some(fresh) = dialed.into_iter().find(|token| *token != left) else {
                panic!(
                    "no other connection: {:?}",
                    String::from_utf8_lossy(&memory.told())
                )
            };
            assert!(memory.backend_says(fresh, BACKEND_OPENS));
            assert_eq!(heads(&memory.asked(fresh)), [(1, GET[0])]);
            assert!(memory.backend_says(fresh, &whole(1, OK)));
            let told = memory.told();
            if http2 {
                assert_eq!(heads(&told), [(3, OK[0])]);
            } else {
                assert!(told.starts_with(b"HTTP/1.1 200 "));
                assert_eq!(
                    String::from_utf8_lossy(&told).matches("HTTP/1.1 ").count(),
                    1
                );
            }
        }
    }

    /// A client sends the body of a request for ten seconds. Its backend cannot answer before it
    /// has the last of it, so it is not silent until then, and its answer is timed from there:
    /// other clients would otherwise avoid a backend because one client is slow
    /// (sozu-proxy/sozu#676).
    ///
    /// TO SEE THIS RED: drop a call of `BackendId::end_request_into`, in
    /// `ConnectionH1::handle_write` (`crates/proto/src/protocol/mux/h1.rs`) or in
    /// `ConnectionH2::poll_write_target` (`crates/proto/src/protocol/mux/h2.rs`). Or let
    /// `Stream::awaits_answer_from` (`crates/proto/src/protocol/mux/stream.rs`) take each request
    /// for a whole one.
    #[test]
    fn an_upload_is_timed_from_when_the_last_of_it_left() {
        use crate::request_latency::SHORTEST;

        const BEGUN: &[u8] = b"POST / HTTP/1.1\r\nHost: memory.test\r\nContent-Length: 4\r\n\r\nab";
        // The socket of the backend takes the last of the request at once, or so many bytes of it
        // first: over HTTP/2, less than a frame, or one frame and the beginning of the next.
        for (http2, room) in [
            (false, None),
            (false, Some(1)),
            (true, None),
            (true, Some(1)),
            (true, Some(15)),
        ] {
            let case = format!("HTTP/2: {http2}, room: {room:?}");
            let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
            let memory = SessionInMemory::of_a_client(http2, BEGUN);
            let backend = memory.dialed()[0];
            if http2 {
                assert!(memory.backend_says(backend, BACKEND_OPENS), "{case}");
            }
            assert!(!memory.asked(backend).is_empty(), "{case}: it has the head");
            assert_eq!(memory.counts(), [0, 1, 1], "{case}");

            clock.advance(Duration::from_secs(10));
            let silent_for = || {
                memory.look_at_backend(|backend| {
                    // Another request goes there, which tells for how long it is silent.
                    let mut latency = backend.request_latency.clone();
                    latency.asked(clock::now());
                    latency.expected(SHORTEST, clock::now())
                })
            };
            assert_eq!(silent_for(), SHORTEST, "{case}: it waits for the client");
            if let Some(room) = room {
                memory.backend(backend, |backend| backend.room = room);
            }
            assert!(memory.client_says(b"cd"), "{case}");
            memory.run(backend, Ready::WRITABLE);
            if room.is_some() {
                clock.advance(Duration::from_secs(1));
                assert_eq!(silent_for(), SHORTEST, "{case}: it has not all of it");
                memory.backend(backend, |backend| backend.room = 4_096);
            }
            assert!(!memory.asked(backend).is_empty(), "{case}");

            clock.advance(Duration::from_millis(40));
            assert_eq!(silent_for(), 40.0 * SHORTEST, "{case}: it has all of it");
            let answer = match http2 {
                true => whole(1, OK),
                false => PONG.to_vec(),
            };
            memory.backend_says(backend, &answer);
            let took = memory.look_at_backend(|backend| backend.average_latency());
            assert_eq!(took, Some(40.0 * SHORTEST), "{case}");
            assert_eq!(memory.counts()[1], 0, "{case}");
        }
    }

    /// An HTTP/2 connection numbers its requests, and never uses a number again (RFC 9113
    /// §5.1.1). One that has none left says goodbye to its backend, keeps the requests
    /// that it has until they are answered, then closes. The next request goes to a new
    /// connection.
    ///
    /// TO SEE THIS RED: in `ConnectionH2::start_stream`
    /// (`crates/proto/src/protocol/mux/h2.rs`), only answer `false` when no number is left:
    /// every request that follows gets a 503. Or set the status `Disconnecting` as well: two
    /// requests stay in the accounts of the backend.
    #[test]
    fn a_connection_without_a_number_left_drains_and_gets_no_request() {
        const LAST: u32 = (1 << 31) - 1;

        let first = [CLIENT_OPENS, &whole(1, GET)].concat();
        let memory = SessionInMemory::of_a_client(true, &first);
        let [spent] = memory.dialed()[..] else {
            panic!("premise: the first request dials one backend")
        };
        assert!(memory.backend_says(spent, BACKEND_OPENS));
        assert_eq!(heads(&memory.asked(spent)), [(1, GET[0])]);
        memory.mux(|mux| match mux.router.backends.get_mut(&spent) {
            Some(mux::Connection::H2(h2)) => h2.core.__test_set_last_stream_id(LAST - 1),
            _ => panic!("premise: the cluster speaks HTTP/2"),
        });
        assert!(memory.client_says(&whole(3, GET)));
        assert_eq!(heads(&memory.asked(spent)), [(LAST, GET[0])]);
        memory.told();

        // The first request that finds no number is answered 503.
        assert!(memory.client_says(&whole(5, GET)));
        assert_eq!(heads(&memory.told()).len(), 1);
        let said = memory.asked(spent);
        let kinds: Vec<u8> = frames(&said).iter().map(|frame| frame.0).collect();
        assert_eq!(kinds, [7], "it says goodbye: GOAWAY");

        assert!(memory.client_says(&whole(7, GET)));
        let dialed = memory.dialed();
        assert_eq!(dialed.len(), 2, "the next request goes to another one");
        let fresh = dialed[1];
        assert!(memory.backend_says(fresh, BACKEND_OPENS));
        assert_eq!(heads(&memory.asked(fresh)), [(1, GET[0])]);
        assert_eq!(heads(&memory.asked(spent)), []);

        let answers = [whole(1, OK), whole(LAST, OK)].concat();
        assert!(memory.backend_says(spent, &answers));
        assert_eq!(heads(&memory.told()), [(1, OK[0]), (3, OK[0])]);
        assert_eq!(memory.dialed(), [fresh], "it closes behind its last answer");
        assert!(memory.backend_says(fresh, &whole(1, OK)));
        assert_eq!(heads(&memory.told()), [(7, OK[0])]);

        assert_eq!(memory.accounts(), (1, 0), "no request is left in flight");
    }

    /// How the request of an HTTP/2 client ends.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum End {
        /// With this status.
        Answered(String),
        /// With this code, in a RST_STREAM.
        Reset(u32),
    }

    /// The code CANCEL (RFC 9113 §7).
    const CANCELLED: End = End::Reset(8);

    /// An HTTP/2 client that waits for its responses, and the clock of its worker. Time
    /// passes by the ticks of the timer wheel. The backends speak HTTP/1.1.
    struct WaitingClient {
        clock: clock::GivenClock,
        memory: SessionInMemory,
        since: Instant,
        /// Whether it sends a PING every second, which moves no stream and has the session
        /// look at them. Without it, only the timers do.
        pings: bool,
        told: Vec<u8>,
    }

    impl WaitingClient {
        /// `change` is applied to the default configuration of the listener. The client
        /// announces the `settings`, and has sent no request yet.
        fn new(change: impl FnOnce(&mut HttpListenerConfig), settings: &[u8]) -> Self {
            let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
            let memory = session_in_memory();
            {
                let mut session = memory.session.borrow_mut();
                let listener = session.listener.clone();
                let config = &mut listener.borrow_mut().config;
                change(config);
                // As the proxy does when it accepts a client.
                let seconds = |timeout: u32| Duration::from_secs(timeout.into());
                session.configured_backend_timeout = seconds(config.back_timeout);
                session.configured_connect_timeout = seconds(config.connect_timeout);
                session.configured_frontend_timeout = seconds(config.front_timeout);
                session.state.front_socket().room = usize::MAX;
            }
            let client = WaitingClient {
                since: clock::now(),
                clock,
                memory,
                pings: true,
                told: Vec::new(),
            };
            client.serve("memory", None);
            let preface = [&CLIENT_OPENS[..24], &wire((4, 0, 0, settings))].concat();
            let header = &client.memory.header;
            assert!(client.memory.client_says(&[header, &preface[..]].concat()));
            // It acknowledges the SETTINGS of the session.
            assert!(client.memory.client_says(&wire((4, 1, 0, &[]))));
            client
        }

        /// Have five backends for `cluster`, one per dial of a request, which may dial
        /// `attempts` times. `None` leaves that to the worker, and it says five.
        fn serve(&self, cluster: &str, attempts: Option<u32>) {
            let session = self.memory.session.borrow();
            let mut proxy = session.proxy.borrow_mut();
            for id in 0..5 {
                let address = SocketAddr::from(([192, 0, 2, 10 + id], 80));
                let id = format!("{cluster}-{id}");
                let backend = crate::backends::Backend::new(&id, address, None, None, None);
                proxy.backends.borrow_mut().add_backend(cluster, backend);
            }
            let cluster = Cluster {
                cluster_id: cluster.to_owned(),
                max_connection_attempts: attempts,
                ..Default::default()
            };
            proxy.add_cluster(cluster).expect("a valid cluster");
        }

        /// The connection that was dialed last.
        fn dialed(&self) -> Token {
            let dialed = self.memory.dialed();
            *dialed.last().expect("a backend was dialed")
        }

        /// The connection to a backend that was dialed last is established, and the backend
        /// says `bytes`.
        fn connected(&self, bytes: &[u8]) -> Token {
            let backend = self.dialed();
            assert!(self.memory.backend_says(backend, b""));
            let asked = self.memory.asked(backend);
            assert!(asked.starts_with(b"GET / ") || asked.starts_with(b"PRI * "));
            assert!(self.memory.backend_says(backend, bytes));
            backend
        }

        /// Let a tick pass. A timer goes off as in a worker, a tick late.
        fn tick(&mut self) {
            self.clock.advance(Duration::from_millis(100));
            let waited = self.waited();
            if self.pings && waited.subsec_millis() == 0 {
                assert!(self.memory.client_says(&wire((6, 0, 0, &[0; 8]))));
            }
            let front = self.memory.token;
            let due: Vec<Token> = self.memory.mux(|mux| {
                let due = |deadline: Option<Instant>| deadline.is_some_and(|at| at < clock::now());
                let backends = mux.router.backends.iter();
                backends
                    .filter(|(_, backend)| due(backend.poll_timeout()))
                    .map(|(token, _)| *token)
                    .chain(due(mux.frontend.poll_timeout()).then_some(front))
                    .collect()
            });
            let shared: turn::SharedSession = self.memory.session.clone();
            for token in due {
                if turn::expire(&shared, token) == AfterRun::Run {
                    assert_eq!(turn::run(&shared), AfterRun::Wait);
                }
            }
            self.told.extend(self.memory.told());
        }

        fn waited(&self) -> Duration {
            clock::now() - self.since
        }

        fn wait(&mut self, time: Duration) {
            let until = self.waited() + time;
            while self.waited() < until {
                self.tick();
            }
        }

        /// How the request on `stream` ended, if it did.
        fn end_of(&self, stream: u32) -> Option<End> {
            let mut decoder = crate::protocol::mux::hpack::Decoder::new();
            for (kind, _, id, payload) in frames(&self.told) {
                let mut status = String::new();
                if kind == 1 {
                    let read = decoder.decode_with_cb(payload, |name, value| {
                        if *name == b":status"[..] {
                            status = String::from_utf8_lossy(&value).into_owned();
                        }
                    });
                    read.expect("a valid field block");
                }
                match kind {
                    1 if id == stream => return Some(End::Answered(status)),
                    3 if id == stream => {
                        let code = payload.try_into().expect("four octets");
                        return Some(End::Reset(u32::from_be_bytes(code)));
                    }
                    _ => {}
                }
            }
            None
        }

        /// Wait for the end of the request on `stream`: how it ended, and the second in which
        /// it did.
        fn ends(&mut self, stream: u32) -> (End, u64) {
            loop {
                if let Some(end) = self.end_of(stream) {
                    return (end, self.waited().as_secs());
                }
                assert!(self.waited() < Duration::from_secs(200), "it never ends");
                self.tick();
            }
        }
    }

    /// A backend has all of `back_timeout` to answer, whatever its connection took: the
    /// client of one that never does gets a 504, and not the reset of a stream that nobody
    /// moves. Unless the operator sets it, that deadline covers the dials too.
    ///
    /// It was `back_timeout`, and ran from the request, when the backend had yet to be
    /// dialed. The first PING behind it had the stream reset. Without one, the timer of the
    /// connection did, when `front_timeout` is as long as `back_timeout`.
    ///
    /// TO SEE THIS RED: in `MuxSetup::http2` (`crates/proto/src/protocol/mux/mod.rs`), do not
    /// set `ConnectionH2::idle_covers_dials`.
    #[test]
    fn a_slow_dial_leaves_its_time_to_the_backend() {
        // Whether the backend speaks HTTP/2, the dials that fail, the time of the last one,
        // `back_timeout`, `front_timeout`, and whether the client sends PINGs.
        for (http2, failed, dial, back, front, pings, second) in [
            (false, 0, 2_900, 30, 60, true, 33),
            (true, 0, 2_900, 30, 60, true, 33),
            (false, 4, 2_900, 30, 60, true, 45),
            (false, 0, 2_900, 30, 60, false, 33),
            (false, 0, 0, 60, 60, false, 60),
        ] {
            let mut client = WaitingClient::new(
                |config| {
                    config.back_timeout = back;
                    config.front_timeout = front;
                },
                &[],
            );
            client.pings = pings;
            client.memory.configure(http2);
            assert!(client.memory.client_says(&whole(1, GET)));
            // `connect_timeout`, and the tick.
            client.wait(failed * Duration::from_millis(3_100));
            let attempts = client.memory.mux(|mux| mux.context.streams[0].attempts);
            assert_eq!(u32::from(attempts), failed + 1, "premise");
            client.wait(Duration::from_millis(dial));
            let backend = client.connected(if http2 { BACKEND_OPENS } else { b"" });
            let speaks = client.memory.mux(|mux| {
                matches!(
                    mux.router.backends.get(&backend),
                    Some(mux::Connection::H2(_))
                )
            });
            assert_eq!(speaks, http2, "premise");
            let case = format!(
                "HTTP/2 {http2}, {failed} dials failed, then {dial} ms; {back} s, {front} s"
            );
            let answered = End::Answered("504".to_owned());
            assert_eq!(client.ends(1), (answered, second), "{case}");
        }
    }

    /// An operator who sets `h2_stream_idle_timeout_seconds` has that deadline, even when it
    /// is as long as the default one: the dials take from it.
    ///
    /// TO SEE THIS RED: in `MuxSetup::http2` (`crates/proto/src/protocol/mux/mod.rs`), set
    /// `ConnectionH2::idle_covers_dials` without asking the listener.
    #[test]
    fn an_idle_timeout_that_is_set_does_not_cover_the_dials() {
        for idle in [2, 30] {
            let set = |config: &mut HttpListenerConfig| {
                config.h2_stream_idle_timeout_seconds = Some(idle);
            };
            let mut client = WaitingClient::new(set, &[]);
            assert!(client.memory.client_says(&whole(1, GET)));
            client.wait(Duration::from_millis(1_900));
            client.connected(b"");
            // At the first PING behind the deadline.
            assert_eq!(client.ends(1), (CANCELLED, u64::from(idle) + 1));
        }
    }

    /// An unset read of late streams lasts a second, also for a state saved before the option
    /// existed, and one that is too long is lowered to the deadline it comes after.
    ///
    /// To SEE THIS RED: change the default, or leave the maximum out of
    /// `crate::h2_stream_read_grace`.
    #[test]
    fn h2_stream_read_grace_is_a_second_and_never_over_its_deadline() {
        for (grace, idle, seconds) in [
            (None, None, 1),
            (None, Some(0), 1),
            (Some(0), None, 0),
            (Some(30), None, 30),
            (Some(31), None, 30),
            (Some(8), Some(5), 5),
        ] {
            let applied = crate::h2_stream_read_grace(grace, idle);
            assert_eq!(applied, Duration::from_secs(seconds), "{grace:?} {idle:?}");
        }
    }

    /// A listener that is given an `h2_stream_idle_timeout_seconds` applies it to its next
    /// connections. One that was open keeps the deadline that it began with, dials included.
    ///
    /// TO SEE THIS RED: ask the listener in `Mux::ready_inner`
    /// (`crates/proto/src/protocol/mux/mod.rs`), in place of `ConnectionH2::idle_covers_dials`.
    #[test]
    fn an_idle_timeout_set_at_runtime_is_for_the_next_connections() {
        let mut client = WaitingClient::new(|_| {}, &[]);
        let listener = client.memory.session.borrow().listener.clone();
        let patch = UpdateHttpListenerConfig {
            address: listener.borrow().config.address,
            h2_stream_idle_timeout_seconds: Some(2),
            ..Default::default()
        };
        let updated = listener.borrow_mut().update_config(&patch);
        updated.expect("a valid patch");
        assert!(client.memory.client_says(&whole(1, GET)));
        client.wait(Duration::from_millis(2_900));
        client.connected(b"");
        assert_eq!(client.ends(1), (End::Answered("504".to_owned()), 33));
    }

    /// A client that keeps its window shut holds a response for `back_timeout`, as it did
    /// before the other deadline covered the dials.
    ///
    /// TO SEE THIS RED: in `H2StreamTable::collect_timed_out`
    /// (`crates/proto/src/protocol/mux/h2_stream_table.rs`), compare the stalls with the
    /// deadline of the silent streams.
    #[test]
    fn a_shut_window_does_not_get_the_time_of_the_dials() {
        // SETTINGS_INITIAL_WINDOW_SIZE: 0.
        let mut client = WaitingClient::new(|_| {}, &[0, 4, 0, 0, 0, 0]);
        assert!(client.memory.client_says(&whole(1, GET)));
        client.connected(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong");
        while !frames(&client.told).iter().any(|frame| frame.0 == 3) {
            assert!(client.waited() < Duration::from_secs(200), "it never ends");
            client.tick();
        }
        assert_eq!(client.waited().as_secs(), 31, "the first PING behind it");
    }

    /// What a client that wants to hold its streams gets of the default deadline: the dials
    /// that its cluster allows, none of which happened here, on top of `back_timeout` and a
    /// second. The dials are worth `front_timeout` at most. Nothing that the backend sends
    /// makes it longer, as long as the client gets none of it. A client that sends no other
    /// request is answered at `front_timeout`, if that comes before.
    ///
    /// TO SEE THIS RED: in `default_idle_deadline` (`crates/proto/src/protocol/mux/mod.rs`),
    /// drop the `min` with `front_timeout`; or in `Mux::ready_inner`, ask for the attempts
    /// of the worker and not for those of the cluster.
    #[test]
    fn the_time_of_the_dials_is_bounded() {
        for (back, attempts, second) in [
            (30, None, 47),
            (30, Some(1), 35),
            (30, Some(255), 92),
            // 30 seconds at least, as before.
            (5, None, 31),
        ] {
            let set = |config: &mut HttpListenerConfig| config.back_timeout = back;
            let mut client = WaitingClient::new(set, &[]);
            client.serve("memory", attempts);
            assert!(client.memory.client_says(&whole(1, GET)));
            let backend = client.connected(b"HTTP/1.1 200 OK\r\nX-Long: ");
            // The head never ends, and each octet starts the timer of the backend again. So
            // does each new request with `front_timeout`, which would end this one.
            let end = loop {
                if let Some(end) = client.end_of(1) {
                    break end;
                }
                client.wait(Duration::from_secs(1));
                if client.waited().as_secs() == 50 {
                    assert!(client.memory.client_says(&whole(3, GET)));
                }
                if client.memory.dialed().contains(&backend) {
                    client.memory.backend_says(backend, b"a");
                }
                assert!(client.waited() < Duration::from_secs(200), "it never ends");
            };
            let ended = (end, client.waited().as_secs());
            assert_eq!(ended, (CANCELLED, second), "{back} s, {attempts:?} dials");
        }
    }

    /// A client that takes nothing of a response that is whole holds it for the same time.
    ///
    /// TO SEE THIS RED: in `H2StreamTable::collect_timed_out`
    /// (`crates/proto/src/protocol/mux/h2_stream_table.rs`), leave out the silent streams.
    #[test]
    fn a_response_that_is_never_read_is_dropped_at_the_idle_deadline() {
        let mut client = WaitingClient::new(|_| {}, &[]);
        client.memory.session.borrow_mut().state.front_socket().room = 0;
        assert!(client.memory.client_says(&whole(1, GET)));
        client.connected(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong");
        let holds = |client: &WaitingClient| {
            let open = |stream: &mux::Stream| stream.state.is_open();
            client
                .memory
                .mux(|mux| mux.context.streams.iter().any(open))
        };
        assert!(holds(&client), "premise");
        while holds(&client) {
            assert!(client.waited() < Duration::from_secs(200), "it never ends");
            client.tick();
        }
        assert_eq!(client.waited().as_secs(), 47);
    }

    /// Each stream has the dials of its own cluster: one that may dial at length does not
    /// keep the streams of the others, on the same connection.
    ///
    /// TO SEE THIS RED: in `H2StreamTable::set_idle_grace`
    /// (`crates/proto/src/protocol/mux/h2_stream_table.rs`), give the time to every stream.
    #[test]
    fn the_dials_of_a_cluster_do_not_keep_the_streams_of_another() {
        let mut client = WaitingClient::new(|_| {}, &[]);
        client.serve("memory", Some(1));
        client.serve("patient", Some(255));
        let session = client.memory.session.clone();
        let added = session
            .borrow()
            .proxy
            .borrow_mut()
            .add_http_frontend(RequestHttpFrontend {
                cluster_id: Some("patient".to_owned()),
                address: SocketAddress::new_v4(192, 0, 2, 1, 80),
                hostname: "patient.tst".to_owned(),
                path: PathRule::prefix("/"),
                ..Default::default()
            });
        added.expect("test frontend must register");
        assert!(client.memory.client_says(&whole(1, GET)));
        let one = client.connected(b"HTTP/1.1 200 OK\r\nX-Long: ");
        let patient = b"\x82\x86\x84\x01\x0bpatient.tst";
        assert!(client.memory.client_says(&whole(3, patient)));
        let other = client.connected(b"HTTP/1.1 200 OK\r\nX-Long: ");
        assert_ne!(one, other, "premise");
        let mut ends = [None, None];
        while ends.contains(&None) {
            assert!(client.waited() < Duration::from_secs(200), "it never ends");
            client.wait(Duration::from_secs(1));
            if client.waited().as_secs() == 50 {
                // It has `front_timeout` start again.
                assert!(client.memory.client_says(&whole(5, GET)));
            }
            for backend in [one, other] {
                if client.memory.dialed().contains(&backend) {
                    client.memory.backend_says(backend, b"a");
                }
            }
            for (stream, end) in [1, 3].into_iter().zip(&mut ends) {
                if end.is_none() && client.end_of(stream) == Some(CANCELLED) {
                    *end = Some(client.waited().as_secs());
                }
            }
        }
        assert_eq!(ends, [Some(35), Some(92)]);
    }

    /// The time given to the first request runs since its client connected, whatever a
    /// PROXY protocol header and the look for an HTTP/2 preface took of it.
    ///
    /// To SEE THIS RED: in `MuxSetup::build` (`crates/proto/src/protocol/mux/mod.rs`),
    /// leave the connection the deadline that it was built with.
    #[test]
    fn what_comes_before_a_request_takes_from_its_time() {
        let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
        let connected = clock::now();
        let SessionInMemory {
            session,
            sessions: _sessions,
            token,
            header,
        } = session_in_memory();
        let shared: turn::SharedSession = session.clone();
        for arrived in [header, b"GET / HTTP/1.1\r\n".to_vec()] {
            clock.advance(Duration::from_secs(4));
            session.borrow_mut().state.front_socket().arrived = arrived;
            let events = Ready::READABLE | Ready::WRITABLE;
            session.borrow_mut().update_readiness(token, events);
            assert_eq!(turn::run(&shared), AfterRun::Wait);
        }
        {
            let session = session.borrow();
            let HttpStateMachine::Mux(mux) = &session.state else {
                panic!("a client that speaks HTTP/1.1 has a mux");
            };
            let deadline = mux.timeouts.frontend.deadline();
            assert_eq!(deadline, Some(connected + Duration::from_secs(10)));
        }

        clock.advance(Duration::from_secs(2));
        assert_eq!(turn::expire(&shared, token), AfterRun::Wait);
        let mut session = session.borrow_mut();
        let answer = String::from_utf8_lossy(&session.state.front_socket().sent).into_owned();
        assert!(answer.starts_with("HTTP/1.1 408 "), "{answer:?}");
    }

    /// A closed session issues no `EPOLL_CTL_DEL` for its front socket: the
    /// socket stays in the epoll set until the session drops, and its last
    /// close is what removes it. The second assertion is the half that makes
    /// skipping the deregister safe — nothing else holds the descriptor, so
    /// dropping the session really does take it out of the epoll set before
    /// its slab token can be handed to a new connection.
    ///
    /// To SEE THIS RED: in `HttpSession::close`, put back
    /// `let _ = proxy.registry.deregister(&mut mio::unix::SourceFd(&front_socket.as_raw_fd()));`
    /// before `proxy.remove_session`. The first assertion then fails.
    #[cfg(target_os = "linux")]
    #[test]
    fn closed_sessions_leave_their_sockets_to_close() {
        use std::os::fd::AsRawFd;

        use crate::protocol::mux::test_support::epoll_watches;

        let address = SocketAddress::new_v4(127, 0, 0, 1, crate::testing::provide_port());
        let parts = crate::testing::prebuild_server(4, 16_384, false)
            .expect("test server parts must build");
        let registry = parts
            .registry
            .try_clone()
            .expect("the test registry must clone");
        let sessions = parts.sessions.clone();
        let listener_token = {
            let mut sessions = sessions.borrow_mut();
            let entry = sessions.slab.vacant_entry();
            let key = entry.key();
            entry.insert(Rc::new(RefCell::new(crate::server::ListenSession {
                protocol: Protocol::HTTPListen,
            })));
            Token(key)
        };
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        proxy
            .add_listener(
                ListenerBuilder::new_http(address)
                    .to_http(None)
                    .expect("test listener config must build"),
                listener_token,
            )
            .expect("test listener must register");
        let proxy = Rc::new(RefCell::new(proxy));

        let peer_listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind the test peer listener");
        let _client = TcpStream::connect(
            peer_listener
                .local_addr()
                .expect("the test peer listener has an address"),
        )
        .expect("connect the test client");
        let (accepted, peer) = peer_listener.accept().expect("accept the test client");
        accepted
            .set_nonblocking(true)
            .expect("the front socket must go non-blocking");
        let front = MioStream::from_std(accepted);
        let front_fd = front.as_raw_fd();

        let session_token = sessions.borrow().slab.vacant_key();
        proxy
            .borrow_mut()
            .create_session(
                front,
                peer,
                ListenToken(listener_token.0),
                Duration::ZERO,
                proxy.clone(),
            )
            .expect("the session must be created");
        assert!(
            sessions.borrow().slab.contains(session_token),
            "the session takes the slot that was vacant"
        );
        assert!(
            epoll_watches(&registry, front_fd),
            "precondition: the front socket is in the epoll set"
        );

        // What `Worker::shut_down_sessions_by_frontend_tokens` does.
        let session = sessions.borrow_mut().slab.remove(session_token);
        session.borrow_mut().close();
        assert!(
            epoll_watches(&registry, front_fd),
            "HttpSession::close must not deregister a front socket it is about \
             to close: the close removes it, the EPOLL_CTL_DEL is a wasted syscall"
        );

        drop(session);
        assert!(
            !epoll_watches(&registry, front_fd),
            "dropping the session closes the front socket's only descriptor, \
             which must take it out of the epoll set"
        );
        drop(parts.event_loop);
    }

    /// A connection accepted once the listener is live carries `TCP_NODELAY`
    /// without a per-connection `setsockopt(2)`, and is handed over with the
    /// peer address `accept(2)` returned (sozu-proxy/sozu#1586).
    ///
    /// The kernel copies `TCP_NODELAY` from a listening socket to each socket
    /// it accepts, at the moment the handshake completes. The listener sets it
    /// once, when it is activated. The first accept drain still sets it per connection
    /// for whatever was already in the backlog, so this test drains that pass
    /// first, until `WouldBlock`, and only then opens the connection whose flag
    /// it reads: that one can only have it from the listener.
    ///
    /// To SEE THIS RED: in `ListenSockets::open` (`crates/proto/src/listen_socket.rs`),
    /// delete the call to `Network::set_listener_nodelay`. The listener then
    /// has no flag to pass on and the accepted socket reads `false`.
    #[test]
    fn a_steady_state_accepted_socket_inherits_nodelay_and_its_peer_address() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, crate::testing::provide_port());
        let parts = crate::testing::prebuild_server(4, 16_384, false)
            .expect("test server parts must build");
        let listener_token = {
            let mut sessions = parts.sessions.borrow_mut();
            let entry = sessions.slab.vacant_entry();
            let key = entry.key();
            entry.insert(Rc::new(RefCell::new(crate::server::ListenSession {
                protocol: Protocol::HTTPListen,
            })));
            Token(key)
        };
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        proxy
            .add_listener(
                ListenerBuilder::new_http(address)
                    .to_http(None)
                    .expect("test listener config must build"),
                listener_token,
            )
            .expect("test listener must register");
        proxy
            .activate_listener(&address.into(), None)
            .expect("test listener must activate");

        // The first drain after the activation, with an empty backlog.
        assert!(
            matches!(
                proxy.accept(ListenToken(listener_token.0)),
                Err(AcceptError::WouldBlock)
            ),
            "precondition: nothing is queued on a freshly bound listener"
        );

        let client =
            TcpStream::connect(SocketAddr::from(address)).expect("connect the test client");
        let (accepted, peer) = proxy
            .accept(ListenToken(listener_token.0))
            .expect("the completed connection must be accepted");

        assert_eq!(
            socket2::SockRef::from(&accepted).tcp_nodelay().ok(),
            Some(true),
            "a socket accepted in steady state must inherit TCP_NODELAY from its listener"
        );
        assert_eq!(
            peer,
            client.local_addr().expect("the test client has an address"),
            "the peer address handed over must be the client's"
        );
        drop(parts.event_loop);
    }

    /// An `expect_proxy` listener that names its PROXY protocol sources
    /// closes a connection from any other peer when it accepts it, counts
    /// it, and goes on to the next one: only the listed peer's connection
    /// reaches the caller, which would otherwise read a PROXY protocol
    /// header from whoever connected and report the client address it
    /// claims.
    ///
    /// To SEE THIS RED: drop the `proxy_sources.admits(&peer)` branch of
    /// `ListenSockets::accept` (`crates/proto/src/listen_socket.rs`). The first call then hands over the unlisted
    /// connection queued first.
    #[test]
    fn a_connection_from_outside_the_trusted_sources_is_closed_at_accept() {
        use crate::protocol::proxy_protocol::source::testing::{
            LISTED_PEER, assert_only_listed_peers_are_accepted,
        };

        let address = SocketAddress::new_v4(127, 0, 0, 1, crate::testing::provide_port());
        let parts = crate::testing::prebuild_server(4, 16_384, false)
            .expect("test server parts must build");
        let listener_token = {
            let mut sessions = parts.sessions.borrow_mut();
            let entry = sessions.slab.vacant_entry();
            let key = entry.key();
            entry.insert(Rc::new(RefCell::new(crate::server::ListenSession {
                protocol: Protocol::HTTPListen,
            })));
            Token(key)
        };
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        proxy
            .add_listener(
                ListenerBuilder::new_http(address)
                    .with_expect_proxy(true)
                    .with_proxy_protocol_trusted_sources(Some(vec![LISTED_PEER.to_owned()]))
                    .to_http(None)
                    .expect("test listener config must build"),
                listener_token,
            )
            .expect("test listener must register");
        proxy
            .activate_listener(&address.into(), None)
            .expect("test listener must activate");

        assert_only_listed_peers_are_accepted(address.into(), || {
            proxy.accept(ListenToken(listener_token.0))
        });
        drop(parts.event_loop);
    }

    /// A patch of `proxy_protocol_trusted_sources` replaces what `accept`
    /// enforces, an empty list lets any peer in again, and a patch the
    /// listener refuses leaves both the configuration and the filter as
    /// they were.
    ///
    /// To SEE THIS RED: drop the `self.proxy_sources = ...` commit of
    /// `HttpListener::update_config`. The configuration then names the new
    /// list while `accept` still enforces the old one.
    #[test]
    fn a_trusted_sources_patch_replaces_what_accept_enforces() {
        use sozu_command::proto::command::ProxyProtocolTrustedSources;

        let address = SocketAddress::new_v4(127, 0, 0, 1, crate::testing::provide_port());
        let mut listener = HttpListener::new(
            ListenerBuilder::new_http(address)
                .with_expect_proxy(true)
                .to_http(None)
                .expect("test listener config must build"),
            Token(0),
        )
        .expect("test listener must build");
        let listed: SocketAddr = "192.0.2.7:4000".parse().unwrap();
        let unlisted: SocketAddr = "192.0.2.8:4000".parse().unwrap();
        let patch = |sources: &[&str]| UpdateHttpListenerConfig {
            address,
            proxy_protocol_trusted_sources: Some(ProxyProtocolTrustedSources {
                sources: sources.iter().map(|&source| source.to_owned()).collect(),
            }),
            ..Default::default()
        };
        assert!(
            listener.proxy_sources.admits(&listed) && listener.proxy_sources.admits(&unlisted),
            "a listener without a list admits every peer"
        );

        listener
            .update_config(&patch(&["192.0.2.7"]))
            .expect("a valid list is accepted");
        assert_eq!(
            listener.config.proxy_protocol_trusted_sources,
            ["192.0.2.7"]
        );
        assert!(listener.proxy_sources.admits(&listed));
        assert!(!listener.proxy_sources.admits(&unlisted));

        // Refused: an entry that does not parse, then `expect_proxy` turned
        // off under the list. Neither changes anything.
        listener
            .update_config(&patch(&["192.0.2.8", "10.1.2.3/8"]))
            .expect_err("a list with a bad entry is refused");
        listener
            .update_config(&UpdateHttpListenerConfig {
                address,
                expect_proxy: Some(false),
                ..Default::default()
            })
            .expect_err("expect_proxy cannot be turned off under a list");
        assert_eq!(
            listener.config.proxy_protocol_trusted_sources,
            ["192.0.2.7"]
        );
        assert!(listener.config.expect_proxy);
        assert!(listener.proxy_sources.admits(&listed));
        assert!(!listener.proxy_sources.admits(&unlisted));

        listener
            .update_config(&patch(&[]))
            .expect("an empty list is accepted");
        assert!(listener.config.proxy_protocol_trusted_sources.is_empty());
        assert!(
            listener.proxy_sources.admits(&listed) && listener.proxy_sources.admits(&unlisted),
            "an empty list admits every peer again"
        );
    }

    /// The current process-local value of the gauge `name`, treating an
    /// absent key as 0. `METRICS` is a `thread_local!` and libtest gives each
    /// test its own thread, so this reads only what the test itself emitted.
    fn local_gauge(name: &str) -> i64 {
        use sozu_command::proto::command::filtered_metrics::Inner;
        crate::metrics::METRICS.with(|metrics| {
            metrics
                .borrow_mut()
                .dump_local_proxy_metrics()
                .get(name)
                .and_then(|fm| fm.inner.as_ref())
                .and_then(|inner| match inner {
                    Inner::Gauge(v) => Some(*v as i64),
                    _ => None,
                })
                .unwrap_or(0)
        })
    }

    /// An accept refused because the buffer pool cannot back the first stream
    /// builds no `HttpSession`, so nothing ever runs the `close` that would
    /// take `protocol.http` back down. `HttpSession::new` raised the gauge
    /// before the fallible `create_stream`, so every such refusal leaks one
    /// unit of it permanently, and it happens exactly under buffer pressure,
    /// when an operator reads the gauge.
    ///
    /// The pool holds a single buffer and a stream needs two (a request and a
    /// response buffer), so `create_stream` fails with certainty and the
    /// accept is refused with `BufferCapacityReached`.
    ///
    /// To SEE THIS RED: in `HttpSession::new`, plain branch, move
    /// `gauge_add!(names::protocol::HTTP, 1)` back above the
    /// `context.create_stream(..).ok_or(AcceptError::BufferCapacityReached)?`.
    /// The last assertion then fails with "an accept refused for lack of
    /// buffers builds no session, so it must not leave `protocol.http`
    /// raised".
    #[test]
    fn an_accept_refused_for_buffers_leaves_the_http_gauge_untouched() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, crate::testing::provide_port());
        let parts = crate::testing::prebuild_server(1, 16_384, false)
            .expect("test server parts must build");
        let sessions = parts.sessions.clone();
        let listener_token = {
            let mut sessions = sessions.borrow_mut();
            let entry = sessions.slab.vacant_entry();
            let key = entry.key();
            entry.insert(Rc::new(RefCell::new(crate::server::ListenSession {
                protocol: Protocol::HTTPListen,
            })));
            Token(key)
        };
        let mut proxy = HttpProxy::new(parts.registry, parts.sessions, parts.pool, parts.backends);
        proxy
            .add_listener(
                ListenerBuilder::new_http(address)
                    .to_http(None)
                    .expect("test listener config must build"),
                listener_token,
            )
            .expect("test listener must register");
        let proxy = Rc::new(RefCell::new(proxy));

        let peer_listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind the test peer listener");
        let _client = TcpStream::connect(
            peer_listener
                .local_addr()
                .expect("the test peer listener has an address"),
        )
        .expect("connect the test client");
        let (accepted, peer) = peer_listener.accept().expect("accept the test client");
        accepted
            .set_nonblocking(true)
            .expect("the front socket must go non-blocking");

        assert_eq!(
            local_gauge(names::protocol::HTTP),
            0,
            "precondition: no HTTP session has been counted on this thread"
        );
        let slab_len_before = sessions.borrow().slab.len();

        let created = proxy.borrow_mut().create_session(
            MioStream::from_std(accepted),
            peer,
            ListenToken(listener_token.0),
            Duration::ZERO,
            proxy.clone(),
        );

        assert_eq!(
            created,
            Err(AcceptError::BufferCapacityReached),
            "precondition: the single-buffer pool must refuse the accept for lack of buffers"
        );
        assert_eq!(
            sessions.borrow().slab.len(),
            slab_len_before,
            "precondition: a refused accept must leave no session in the slab"
        );
        assert_eq!(
            local_gauge(names::protocol::HTTP),
            0,
            "an accept refused for lack of buffers builds no session, so it must not \
             leave `protocol.http` raised"
        );
        drop(parts.event_loop);
    }
}

#[cfg(test)]
mod listener_sibling_tests {
    use sozu_command::{
        config::ListenerBuilder,
        proto::command::{
            HstsConfig, PathRule, ReplaceHttpFrontend, RequestHttpFrontend, RulePosition,
            SocketAddress,
        },
    };

    use super::*;
    use crate::over_mio::HttpProxy;
    use crate::testing::{ServerParts, prebuild_server, provide_port};

    fn proxy() -> HttpProxy {
        let ServerParts {
            registry,
            sessions,
            pool,
            backends,
            ..
        } = prebuild_server(16, 16384, false).expect("could not prebuild a test server");
        HttpProxy::new(registry, sessions, pool, backends)
    }

    fn add(proxy: &mut HttpProxy, address: SocketAddress, interface: Option<&str>, token: usize) {
        let config = ListenerBuilder::new_http(address)
            .with_interface(interface)
            .to_http(None)
            .expect("could not build the listener config");
        proxy
            .add_listener(config, Token(token))
            .expect("could not add the listener");
    }

    fn front(address: SocketAddress) -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: Some("cluster-a".to_owned()),
            address,
            hostname: "example.com".to_owned(),
            path: PathRule::prefix("/".to_owned()),
            ..Default::default()
        }
    }

    fn routes(proxy: &HttpProxy, token: usize) -> bool {
        proxy.listeners[&Token(token)]
            .borrow()
            .fronts
            .lookup("example.com", "/", &Method::Get)
            .is_ok()
    }

    /// A listener added on an address that already serves frontends — `sozu
    /// listener http add --interface`, or a reload adding one — takes them
    /// over from the listener already there: frontends name their listener by
    /// address, so it must route what its sibling routes from its first
    /// connection (sozu-proxy/sozu#719).
    #[test]
    fn a_listener_added_next_to_a_sibling_takes_over_its_frontends() {
        let mut proxy = proxy();
        let address = SocketAddress::new_v4(0, 0, 0, 0, provide_port());
        add(&mut proxy, address, None, 0);
        proxy
            .add_http_frontend(front(address))
            .expect("add the frontend");
        add(&mut proxy, address, Some("lo"), 1);

        assert!(routes(&proxy, 0));
        assert!(
            routes(&proxy, 1),
            "the listener added after the frontend must route it too"
        );

        proxy
            .remove_http_frontend(front(address))
            .expect("remove the frontend");
        assert!(!routes(&proxy, 0));
        assert!(!routes(&proxy, 1));
    }

    #[test]
    fn retained_frontends_are_not_replayed_when_a_sibling_already_has_them() {
        let mut proxy = proxy();
        let address = SocketAddress::new_v4(0, 0, 0, 0, provide_port());
        add(&mut proxy, address, None, 0);
        proxy
            .add_http_frontend(front(address))
            .expect("add the frontend");
        let sibling = ListenerBuilder::new_http(address)
            .with_interface(Some("lo"))
            .to_http(None)
            .expect("build sibling listener config");

        proxy
            .add_listener_with_retained_frontends(sibling, Token(1), vec![front(address)])
            .expect("the sibling must clone routes without replaying duplicates");

        assert!(routes(&proxy, 0));
        assert!(routes(&proxy, 1));
    }

    #[test]
    fn failed_retained_frontend_replay_discards_only_the_new_listener() {
        let mut proxy = proxy();
        let kept_address = SocketAddress::new_v4(0, 0, 0, 0, provide_port());
        let rejected_address = SocketAddress::new_v4(0, 0, 0, 0, provide_port());
        add(&mut proxy, kept_address, None, 0);
        let rejected = ListenerBuilder::new_http(rejected_address)
            .to_http(None)
            .expect("build rejected listener config");
        let invalid_plaintext_hsts = RequestHttpFrontend {
            hsts: Some(HstsConfig {
                enabled: Some(true),
                ..Default::default()
            }),
            ..front(rejected_address)
        };

        assert!(
            proxy
                .add_listener_with_retained_frontends(
                    rejected,
                    Token(1),
                    vec![invalid_plaintext_hsts],
                )
                .is_err()
        );
        assert!(proxy.listeners.contains_key(&Token(0)));
        assert!(!proxy.listeners.contains_key(&Token(1)));
    }

    /// Removing a frontend reaches every listener on the address even when one
    /// of them fails, and reports that failure: a sibling must never keep a
    /// route the others dropped.
    #[test]
    fn removing_a_frontend_reaches_every_listener_and_reports_a_failure() {
        let mut proxy = proxy();
        let address = SocketAddress::new_v4(0, 0, 0, 0, provide_port());
        add(&mut proxy, address, None, 0);
        add(&mut proxy, address, Some("lo"), 1);
        // Only the second listener holds the route, so removing it from the
        // first one fails (a `Pre` rule that is not there is an error).
        let pre = RequestHttpFrontend {
            position: RulePosition::Pre.into(),
            ..front(address)
        };
        let frontend = pre
            .clone()
            .to_frontend()
            .expect("the test frontend must convert");
        proxy.listeners[&Token(1)]
            .borrow_mut()
            .add_http_front(frontend)
            .expect("add the route to one listener");

        assert!(
            proxy.remove_http_frontend(pre).is_err(),
            "the listener that lacked the route must report it"
        );
        assert!(
            !routes(&proxy, 1),
            "the failure on one listener must not spare its sibling's route"
        );
    }

    /// What `token` serves for `example.com/`: the cluster, and the tags of its
    /// table, which a request without a route gets.
    fn served(proxy: &HttpProxy, token: usize) -> (Option<String>, Option<String>) {
        let listener = proxy.listeners[&Token(token)].borrow();
        let route = listener.fronts.lookup("example.com", "/", &Method::Get);
        let cluster = route.ok().and_then(|route| route.cluster_id);
        let tags = listener.get_tags("example.com");
        (
            cluster.map(|cluster| cluster.to_string()),
            tags.map(|tags| tags.concatenated.to_owned()),
        )
    }

    /// The answer to the replacement of the frontend that has the key of `front`.
    fn replace(proxy: &mut HttpProxy, front: RequestHttpFrontend) -> WorkerResponse {
        let order = RequestType::ReplaceHttpFrontend(ReplaceHttpFrontend {
            frontend: front,
            current_cluster_id: None,
        });
        proxy.notify(WorkerRequest {
            id: "replace".to_owned(),
            content: order.into(),
        })
    }

    /// A replacement reaches every listener of its address, route and tags. One
    /// that is refused changes none, whether the frontend is wrong by itself or only
    /// the last listener lacks the rule (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `HttpProxy::replace_http_frontend`, commit each
    /// replacement in the loop that prepares it, or set the tags there. Or
    /// refuse `hsts` after the commit.
    #[test]
    fn a_replacement_reaches_every_listener_or_none() {
        let tagged = |cluster: &str, address| RequestHttpFrontend {
            cluster_id: Some(cluster.to_owned()),
            tags: BTreeMap::from([("owner".to_owned(), cluster.to_owned())]),
            ..front(address)
        };
        let serves = |cluster: &str| (Some(cluster.to_owned()), Some(format!("owner={cluster}")));
        let mut proxy = proxy();
        let address = SocketAddress::new_v4(0, 0, 0, 0, provide_port());
        let response = replace(&mut proxy, tagged("new", address));
        assert!(response.is_failure(), "no listener: {response:?}");
        add(&mut proxy, address, None, 0);
        add(&mut proxy, address, Some("lo"), 1);
        proxy
            .add_http_frontend(tagged("held", address))
            .expect("add the frontend");

        for wrong in [
            RequestHttpFrontend {
                rewrite_path: Some("/$PATH[9]".to_owned()),
                ..tagged("new", address)
            },
            RequestHttpFrontend {
                hsts: Some(HstsConfig {
                    enabled: Some(true),
                    ..Default::default()
                }),
                ..tagged("new", address)
            },
        ] {
            let response = replace(&mut proxy, wrong);
            assert!(response.is_failure(), "{response:?}");
            for token in [0, 1] {
                assert_eq!(served(&proxy, token), serves("held"), "{response:?}");
            }
        }

        let response = replace(&mut proxy, tagged("new", address));
        assert!(!response.is_failure(), "{response:?}");
        for token in [0, 1] {
            assert_eq!(served(&proxy, token), serves("new"));
        }

        let new = tagged("new", address).to_frontend().expect("a frontend");
        proxy.listeners[&Token(1)]
            .borrow_mut()
            .fronts
            .remove_http_front(&new)
            .expect("the last listener has it");
        let response = replace(&mut proxy, tagged("newer", address));
        assert!(response.is_failure(), "{response:?}");
        assert_eq!(served(&proxy, 0), serves("new"));
        assert_eq!(served(&proxy, 1), (None, serves("new").1));
    }

    /// One template per status, each compiling on its own.
    fn answers(statuses: &[&str]) -> BTreeMap<String, String> {
        statuses
            .iter()
            .map(|status| {
                (
                    (*status).to_owned(),
                    format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\n\r\n"),
                )
            })
            .collect()
    }

    fn upsert(proxy: &mut HttpProxy, cluster_id: &str, statuses: &[&str]) {
        proxy
            .add_cluster(Cluster {
                cluster_id: cluster_id.to_owned(),
                answers: answers(statuses),
                ..Default::default()
            })
            .expect("the cluster must be accepted");
    }

    /// The statuses the listener holds a per-cluster override for, sorted.
    fn override_statuses(proxy: &HttpProxy, token: usize, cluster_id: &str) -> Vec<String> {
        proxy.listeners[&Token(token)]
            .borrow()
            .answers
            .borrow()
            .cluster_answers
            .get(cluster_id)
            .map(|overrides| overrides.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// A listener added after a cluster serves that cluster's answer
    /// overrides, like the listener that was there when the cluster arrived.
    /// A new listener starts with an empty per-cluster registry and
    /// `add_listener` copies only the routes and tags of a sibling, so a
    /// per-cluster page silently falls back to the listener default on it
    /// until the cluster is added again or the worker restarts.
    ///
    /// To SEE THIS RED: in `HttpProxy::add_listener`, delete the
    /// `for cluster in self.clusters.values()` loop that calls
    /// `replace_cluster_answers` on the new listener's registry. The last
    /// assertion then fails with "the listener added after the cluster must
    /// hold its answer overrides too" (`left: []`, `right: ["503"]`).
    #[test]
    fn a_listener_added_after_a_cluster_receives_its_answer_overrides() {
        let mut proxy = proxy();
        add(
            &mut proxy,
            SocketAddress::new_v4(0, 0, 0, 0, provide_port()),
            None,
            0,
        );
        upsert(&mut proxy, "cluster-a", &["503"]);
        add(
            &mut proxy,
            SocketAddress::new_v4(0, 0, 0, 0, provide_port()),
            None,
            1,
        );

        assert_eq!(
            override_statuses(&proxy, 0, "cluster-a"),
            ["503"],
            "precondition: the listener present when the cluster arrived holds its override"
        );
        assert_eq!(
            override_statuses(&proxy, 1, "cluster-a"),
            ["503"],
            "the listener added after the cluster must hold its answer overrides too"
        );
    }

    /// An `AddCluster` upsert replaces the cluster's answer overrides, as the
    /// main process replaces the cluster. `add_cluster` skips the listener
    /// registries when the new map is empty and otherwise extends the existing
    /// entry, so an override the operator dropped or shrank away keeps being
    /// served until `RemoveCluster`, while a worker rebuilt from the main
    /// state serves the default.
    ///
    /// To SEE THIS RED: in `HttpProxy::add_cluster`, call
    /// `add_cluster_answers` instead of `replace_cluster_answers` on each
    /// listener's registry. The assertion then fails with "an upsert must
    /// replace the overrides, not merge into them", naming `dropped` (still
    /// serving "503") and `shrunk` (still serving "404" and "503").
    #[test]
    fn an_add_cluster_upsert_replaces_the_cluster_answer_overrides() {
        let mut proxy = proxy();
        add(
            &mut proxy,
            SocketAddress::new_v4(0, 0, 0, 0, provide_port()),
            None,
            0,
        );
        upsert(&mut proxy, "dropped", &["503"]);
        upsert(&mut proxy, "shrunk", &["404", "503"]);
        assert_eq!(override_statuses(&proxy, 0, "dropped"), ["503"]);
        assert_eq!(override_statuses(&proxy, 0, "shrunk"), ["404", "503"]);

        upsert(&mut proxy, "dropped", &[]);
        upsert(&mut proxy, "shrunk", &["503"]);

        assert!(
            proxy.clusters["dropped"].answers.is_empty()
                && proxy.clusters["shrunk"].answers.len() == 1,
            "precondition: the proxy itself recorded the replacement"
        );
        let mut stale = Vec::new();
        let dropped = override_statuses(&proxy, 0, "dropped");
        if !dropped.is_empty() {
            stale.push(format!("`dropped` still serves {dropped:?}, expected none"));
        }
        let shrunk = override_statuses(&proxy, 0, "shrunk");
        if shrunk != ["503"] {
            stale.push(format!(
                "`shrunk` still serves {shrunk:?}, expected [\"503\"]"
            ));
        }
        assert!(
            stale.is_empty(),
            "an upsert must replace the overrides, not merge into them: {stale:?}"
        );
    }

    /// The legacy `answer_503` field is folded into the cluster's overrides
    /// and taken out of the field, so a listener added later can only get it
    /// from what the proxy stored beside the cluster.
    #[test]
    fn a_listener_added_after_a_cluster_receives_its_legacy_answer_503() {
        let mut proxy = proxy();
        add(
            &mut proxy,
            SocketAddress::new_v4(0, 0, 0, 0, provide_port()),
            None,
            0,
        );
        proxy
            .add_cluster(Cluster {
                cluster_id: "legacy".to_owned(),
                answer_503: Some(answers(&["503"])["503"].clone()),
                ..Default::default()
            })
            .expect("the cluster must be accepted");
        add(
            &mut proxy,
            SocketAddress::new_v4(0, 0, 0, 0, provide_port()),
            None,
            1,
        );

        assert_eq!(
            override_statuses(&proxy, 0, "legacy"),
            ["503"],
            "precondition: the listener present when the cluster arrived holds the legacy 503"
        );
        assert_eq!(
            override_statuses(&proxy, 1, "legacy"),
            ["503"],
            "the listener added after the cluster must hold the legacy 503 too"
        );
    }

    /// An upsert whose templates do not compile is refused before any
    /// registry changes: the overrides already serving, and the cluster the
    /// proxy recorded, stay as they were.
    #[test]
    fn a_refused_upsert_keeps_the_cluster_answer_overrides() {
        let mut proxy = proxy();
        add(
            &mut proxy,
            SocketAddress::new_v4(0, 0, 0, 0, provide_port()),
            None,
            0,
        );
        upsert(&mut proxy, "kept", &["404", "503"]);

        let refused = proxy.add_cluster(Cluster {
            cluster_id: "kept".to_owned(),
            answers: BTreeMap::from([("503".to_owned(), "not a valid http response".to_owned())]),
            ..Default::default()
        });

        assert!(
            matches!(
                refused,
                Err(ProxyError::AddCluster(ListenerError::TemplateParse(..)))
            ),
            "an unparseable template must be refused, got {refused:?}"
        );
        assert_eq!(
            override_statuses(&proxy, 0, "kept"),
            ["404", "503"],
            "a refused upsert must leave the serving overrides untouched"
        );
        assert_eq!(
            proxy.clusters["kept"].answers.len(),
            2,
            "a refused upsert must leave the recorded cluster untouched"
        );
    }

    /// A proxy with no listener compiles no template when a cluster arrives,
    /// so it can hold a cluster whose templates do not compile (one persisted
    /// by an older Sōzu, or sent straight to a worker). A listener added later
    /// must still be added: it serves its own page for that cluster, as every
    /// listener did before the overrides were replayed, and the other
    /// clusters' overrides still reach it.
    #[test]
    fn a_cluster_whose_answers_do_not_compile_does_not_refuse_a_later_listener() {
        let mut proxy = proxy();
        proxy
            .add_cluster(Cluster {
                cluster_id: "unparseable".to_owned(),
                answers: BTreeMap::from([(
                    "503".to_owned(),
                    "not a valid http response".to_owned(),
                )]),
                ..Default::default()
            })
            .expect("with no listener, no template is compiled and the cluster is kept");
        upsert(&mut proxy, "valid", &["503"]);

        let added = proxy.add_listener(
            ListenerBuilder::new_http(SocketAddress::new_v4(0, 0, 0, 0, provide_port()))
                .to_http(None)
                .expect("could not build the listener config"),
            Token(0),
        );

        assert!(
            matches!(added, Ok(Token(0))),
            "a cluster's unparseable template must not refuse the listener, got {added:?}"
        );
        assert!(
            override_statuses(&proxy, 0, "unparseable").is_empty(),
            "the unparseable cluster must fall back to the listener's own page"
        );
        assert_eq!(
            override_statuses(&proxy, 0, "valid"),
            ["503"],
            "the other clusters' overrides must still reach the new listener"
        );
    }

    /// What an operator sees when a `RemoveListener` is answered. The branch
    /// meant to say "no HTTP listener to remove" tests
    /// `!self.listeners.len() < len`, which parses as `(!after) < before`, the
    /// bitwise complement of a small `usize` against a small `usize`, so it is
    /// false for every reachable map size. An order naming an address the proxy
    /// does not hold therefore answers `Ok` and logs nothing, exactly like a
    /// removal that worked, and nobody learns that nothing was removed (the
    /// TCP and UDP proxies answer an error for the same order). The order
    /// must either be refused or leave the "no HTTP listener to remove" line;
    /// the matched removal beside it is the control that the line is not simply
    /// always written and that a removal that worked still answers `Ok`.
    ///
    /// To SEE THIS RED: in `HttpProxy::remove_listener`, replace the test
    /// `if self.listeners.len() == len` with `if !self.listeners.len() < len`.
    /// The final assertion then fails with "removing an address the proxy never
    /// held answered Ok and logged nothing".
    #[test]
    fn removing_a_listener_the_proxy_does_not_hold_is_not_answered_ok_in_silence() {
        use std::sync::{Arc, Mutex};

        const NOTHING_REMOVED: &str = "no HTTP listener to remove";
        // The arm of `notify` that receives the order logs this at `debug`: it
        // proves the capture works, so an absent "nothing removed" line means
        // the branch stayed silent and not that the capture returned nothing.
        const ORDER_RECEIVED: &str = "removing HTTP listener at address";

        /// Builds a proxy holding one listener, sends it a `RemoveListener`
        /// through `notify` for the held address when `named_held`, or for an
        /// address it never held otherwise, and returns the answer with the
        /// log lines the order produced.
        fn remove_through_notify(named_held: bool) -> (WorkerResponse, String) {
            let held = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
            let unheld = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
            let answer = Arc::new(Mutex::new(None));
            let sink = answer.clone();
            let output = crate::capture_test_logs_at_level("debug", move || {
                let mut proxy = proxy();
                add(&mut proxy, held, None, 10);
                let response = proxy.notify(WorkerRequest {
                    id: "remove-listener-signal-test".to_owned(),
                    content: RequestType::RemoveListener(RemoveListener {
                        interface: None,
                        address: if named_held { held } else { unheld },
                        proxy: ListenerType::Http.into(),
                    })
                    .into(),
                });
                *sink.lock().expect("the answer slot must not be poisoned") = Some(response);
            });
            let response = answer
                .lock()
                .expect("the answer slot must not be poisoned")
                .take()
                .expect("the notify call must have produced an answer");
            (response, output)
        }

        let ok = sozu_command::proto::command::ResponseStatus::Ok as i32;

        let (matched, matched_log) = remove_through_notify(true);
        assert_eq!(
            matched.status, ok,
            "control: removing a held listener must succeed: {}",
            matched.message
        );
        assert!(
            matched_log.contains(ORDER_RECEIVED),
            "control: the log capture must see the order arrive: {matched_log:?}"
        );
        assert!(
            !matched_log.contains(NOTHING_REMOVED),
            "control: removing a held listener must not log that nothing was removed: {matched_log}"
        );

        let (unmatched, unmatched_log) = remove_through_notify(false);
        assert!(
            unmatched_log.contains(ORDER_RECEIVED),
            "control: the log capture must see the order arrive: {unmatched_log:?}"
        );
        assert!(
            unmatched.status != ok || unmatched_log.contains(NOTHING_REMOVED),
            "removing an address the proxy never held answered Ok and logged nothing: \
             status={}, message={:?}, log={unmatched_log:?}",
            unmatched.status,
            unmatched.message
        );
    }
}

#[cfg(test)]
mod absolute_form_twin_tests {
    use sozu_command::{
        config::ListenerBuilder,
        proto::command::{
            PathRule, RedirectPolicy, RequestHttpFrontend, RulePosition, SocketAddress,
            request::RequestType,
        },
        state::ConfigState,
    };

    use super::*;
    use crate::over_mio::HttpProxy;
    use crate::testing::{ServerParts, prebuild_server, provide_port};

    fn proxy_on(address: SocketAddress) -> HttpProxy {
        let ServerParts {
            registry,
            sessions,
            pool,
            backends,
            ..
        } = prebuild_server(16, 16384, false).expect("could not prebuild a test server");
        let mut proxy = HttpProxy::new(registry, sessions, pool, backends);
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("could not build the listener config");
        proxy
            .add_listener(config, Token(0))
            .expect("could not add the listener");
        proxy
    }

    /// A worker rebuilt from `state` the way a worker (re)starts: every
    /// frontend request of `ConfigState::produce_initial_state`, in its
    /// order. Returns the hostnames in the order they were added.
    fn replay(state: &ConfigState, address: SocketAddress) -> (HttpProxy, Vec<String>) {
        let mut proxy = proxy_on(address);
        let mut order = Vec::new();
        for request in state.produce_initial_state().requests {
            if let Some(
                RequestType::AddHttpFrontend(front)
                | RequestType::AddHttpFrontendWithSilentClose(front)
                | RequestType::AddHttpFrontendWithAnswer(front)
                | RequestType::AddHttpFrontendWithPriority(front)
                | RequestType::AddHttpFrontendWithExtendedRedirect(front)
                | RequestType::AddHttpFrontendWithWeightedClusters(front)
                | RequestType::AddHttpFrontendWithHeaderPredicates(front),
            ) = request.content.request_type
            {
                order.push(front.hostname.clone());
                proxy
                    .add_http_frontend(front)
                    .expect("a replayed frontend must install");
            }
        }
        (proxy, order)
    }

    fn served_by(proxy: &HttpProxy, host: &str) -> Option<String> {
        proxy.listeners[&Token(0)]
            .borrow()
            .frontend_from_request(host, "/", &Method::Get, &crate::router::NoHeaders)
            .ok()
            .and_then(|route| route.cluster_id)
            .map(|cluster| cluster.to_string())
    }

    /// A configuration declaring a host in both spellings, `x.example.net`
    /// and `x.example.net.`, still loads: the state keeps two entries under
    /// two keys, a live worker and a worker replayed from the state (which
    /// adds the dotted spelling first in the trie, and the `PRE` or `POST`
    /// twins in the order they were added) both serve the two spellings with
    /// the relative frontend, and removing either frontend from the state
    /// and the worker leaves the other serving both spellings, live and
    /// replayed. Every position, both declaration orders, both removals.
    #[test]
    fn a_host_declared_in_both_spellings_is_two_state_entries_and_either_serves_both() {
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            for absolute_first in [false, true] {
                for remove_absolute in [true, false] {
                    let case = format!(
                        "{position:?}, absolute first: {absolute_first}, remove absolute: {remove_absolute}"
                    );
                    let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
                    let front = |hostname: &str, cluster: &str| RequestHttpFrontend {
                        cluster_id: Some(cluster.to_owned()),
                        address,
                        hostname: hostname.to_owned(),
                        path: PathRule::prefix("/".to_owned()),
                        position: position.into(),
                        ..Default::default()
                    };
                    let relative = front("x.example.net", "REL");
                    let absolute = front("x.example.net.", "ABS");
                    let order = if absolute_first {
                        [&absolute, &relative]
                    } else {
                        [&relative, &absolute]
                    };

                    let mut state = ConfigState::new();
                    let mut live = proxy_on(address);
                    for front in order {
                        state
                            .dispatch(&RequestType::AddHttpFrontend(front.clone()).into())
                            .unwrap_or_else(|error| panic!("{case}: state add: {error}"));
                        live.add_http_frontend(front.clone())
                            .unwrap_or_else(|error| panic!("{case}: worker add: {error}"));
                    }
                    assert_eq!(state.http_fronts.len(), 2, "{case}");
                    assert_ne!(relative.to_string(), absolute.to_string(), "{case}");
                    for kept in [&relative, &absolute] {
                        assert!(
                            state.http_fronts.contains_key(&kept.to_string()),
                            "{case}: {} must stay a state entry",
                            kept.hostname
                        );
                    }
                    let (replayed, replay_order) = replay(&state, address);
                    // A replay adds the `PRE` and `POST` rules in the order
                    // they were added, and the trie rules hostname by
                    // hostname, the two spellings being two hostnames to the
                    // state (`front_order_group`, `crates/command/src/state.rs`),
                    // ranked by key: `x.example.net.;` sorts before
                    // `x.example.net;`.
                    let expected_order = if position == RulePosition::Tree || absolute_first {
                        ["x.example.net.", "x.example.net"]
                    } else {
                        ["x.example.net", "x.example.net."]
                    };
                    assert_eq!(replay_order, expected_order, "{case}: the replay order");
                    for proxy in [&live, &replayed] {
                        for host in ["x.example.net", "x.example.net."] {
                            assert_eq!(
                                served_by(proxy, host).as_deref(),
                                Some("REL"),
                                "{case}: {host}"
                            );
                        }
                    }

                    let (removed, kept, kept_cluster) = if remove_absolute {
                        (&absolute, &relative, "REL")
                    } else {
                        (&relative, &absolute, "ABS")
                    };
                    state
                        .dispatch(&RequestType::RemoveHttpFrontend(removed.clone()).into())
                        .unwrap_or_else(|error| panic!("{case}: state remove: {error}"));
                    live.remove_http_frontend(removed.clone())
                        .unwrap_or_else(|error| panic!("{case}: worker remove: {error}"));
                    assert_eq!(state.http_fronts.len(), 1, "{case}");
                    assert!(
                        state.http_fronts.contains_key(&kept.to_string()),
                        "{case}: the kept frontend must stay a state entry"
                    );
                    let (replayed, _) = replay(&state, address);
                    for proxy in [&live, &replayed] {
                        for host in ["x.example.net", "x.example.net."] {
                            assert_eq!(
                                served_by(proxy, host).as_deref(),
                                Some(kept_cluster),
                                "{case}: {host} after removing {}",
                                removed.hostname
                            );
                        }
                    }
                }
            }
        }
    }

    /// The cluster, the `required_auth` flag and the redirect policy of the
    /// route a request for `host` gets, `None` when no frontend matches.
    fn answer(proxy: &HttpProxy, host: &str) -> Option<(Option<String>, bool, RedirectPolicy)> {
        proxy.listeners[&Token(0)]
            .borrow()
            .frontend_from_request(host, "/", &Method::Get, &crate::router::NoHeaders)
            .ok()
            .map(|route| {
                (
                    route.cluster_id.map(|cluster| cluster.to_string()),
                    route.required_auth,
                    route.redirect,
                )
            })
    }

    /// A host declared in both spellings where one twin is protected and the
    /// other open: the twin declared without the dot answers both spellings,
    /// in every position, whatever order the two were declared or replayed
    /// in, so a protected relative twin protects `x.example.net.` too, and a
    /// protected absolute twin protects neither spelling (`doc/configure.md`,
    /// "Hostname case"). The protection is a Basic auth (`required_auth`), a
    /// deny (`redirect = "unauthorized"`) or a frontend without a cluster.
    /// The trie tries the relative form first (`select_tree_rule`,
    /// `crates/proto/src/router/mod.rs`) and a `PRE` or `POST` rule declared with the
    /// dot yields to its relative twin (`DomainRule::yields_to_relative_twin`),
    /// so a live worker and a worker replayed from the state, whose order
    /// differs, give every request the same answer.
    ///
    /// To SEE THIS RED: let a trie leaf choose among its rules whatever their
    /// form (drop the form filter of `select_tree_rule_of_form` and the pair
    /// assertion of `select_tree_rule`), and the twin added last answers in
    /// the tree: an open dotted twin declared after a protected relative one
    /// answers both spellings on the live worker, while a replay, which adds
    /// it first, leaves them to the relative one. Or drop the
    /// `yields_to_relative_twin` skip of `select_listed_rule`, and the `PRE`
    /// or `POST` twin added first answers.
    #[test]
    fn the_relative_twin_answers_both_spellings_whichever_twin_is_protected() {
        #[derive(Debug, Clone, Copy)]
        enum Protection {
            RequiredAuth,
            Unauthorized,
            NoCluster,
        }
        for protection in [
            Protection::RequiredAuth,
            Protection::Unauthorized,
            Protection::NoCluster,
        ] {
            for protected_relative in [true, false] {
                for position in [RulePosition::Pre, RulePosition::Tree, RulePosition::Post] {
                    for absolute_first in [false, true] {
                        let case = format!(
                            "{protection:?}, protected relative: {protected_relative}, \
                             {position:?}, absolute first: {absolute_first}"
                        );
                        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
                        // A twin's frontend and the answer it gives.
                        let twin = |hostname: &str, cluster: &str, protected: bool| {
                            let open = RequestHttpFrontend {
                                cluster_id: Some(cluster.to_owned()),
                                address,
                                hostname: hostname.to_owned(),
                                path: PathRule::prefix("/".to_owned()),
                                position: position.into(),
                                ..Default::default()
                            };
                            if !protected {
                                return (
                                    open,
                                    (Some(cluster.to_owned()), false, RedirectPolicy::Forward),
                                );
                            }
                            match protection {
                                Protection::RequiredAuth => (
                                    RequestHttpFrontend {
                                        required_auth: Some(true),
                                        ..open
                                    },
                                    (Some(cluster.to_owned()), true, RedirectPolicy::Forward),
                                ),
                                Protection::Unauthorized => (
                                    RequestHttpFrontend {
                                        redirect: Some(RedirectPolicy::Unauthorized as i32),
                                        ..open
                                    },
                                    (
                                        Some(cluster.to_owned()),
                                        false,
                                        RedirectPolicy::Unauthorized,
                                    ),
                                ),
                                Protection::NoCluster => (
                                    RequestHttpFrontend {
                                        cluster_id: None,
                                        ..open
                                    },
                                    (None, false, RedirectPolicy::Unauthorized),
                                ),
                            }
                        };
                        let (relative, relative_answer) =
                            twin("x.example.net", "REL", protected_relative);
                        let (absolute, _) = twin("x.example.net.", "ABS", !protected_relative);
                        let order = if absolute_first {
                            [&absolute, &relative]
                        } else {
                            [&relative, &absolute]
                        };

                        let mut state = ConfigState::new();
                        let mut live = proxy_on(address);
                        for front in order {
                            state
                                .dispatch(&RequestType::AddHttpFrontend(front.clone()).into())
                                .unwrap_or_else(|error| panic!("{case}: state add: {error}"));
                            live.add_http_frontend(front.clone())
                                .unwrap_or_else(|error| panic!("{case}: worker add: {error}"));
                        }
                        let (replayed, replay_order) = replay(&state, address);
                        let expected_order = if position == RulePosition::Tree || absolute_first {
                            ["x.example.net.", "x.example.net"]
                        } else {
                            ["x.example.net", "x.example.net."]
                        };
                        assert_eq!(replay_order, expected_order, "{case}: the replay order");
                        for host in ["x.example.net", "x.example.net."] {
                            let live_answer = answer(&live, host);
                            assert_eq!(
                                live_answer.as_ref(),
                                Some(&relative_answer),
                                "{case}: {host} on the live worker"
                            );
                            assert_eq!(
                                answer(&replayed, host),
                                live_answer,
                                "{case}: {host} on the replayed worker"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Overlapping rules with priorities, sent to a live worker with the verb
    /// an order carries them with, answer every request as they do on a worker
    /// that was started from the state: whatever order they were added in,
    /// before and after one of them is removed and added again. Two rules of one
    /// priority are told apart by their order, so the state must keep it.
    ///
    /// To SEE THIS RED: drop `AddHttpFrontendWithPriority` from
    /// `HttpProxy::notify`, and the live worker refuses the order. Or compare
    /// with `>` in `insert_by_priority` (`crates/proto/src/router/mod.rs`), which
    /// puts a rule ahead of those of its priority: the younger regex answers `/ab`.
    #[test]
    fn a_worker_started_from_the_state_keeps_the_priorities() {
        fn orders<'f>(fronts: &[&'f RequestHttpFrontend]) -> Vec<Vec<&'f RequestHttpFrontend>> {
            let [first, others @ ..] = fronts else {
                return vec![Vec::new()];
            };
            let mut all = Vec::new();
            for order in orders(others) {
                for at in 0..=order.len() {
                    let mut order = order.clone();
                    order.insert(at, first);
                    all.push(order);
                }
            }
            all
        }

        let ok = sozu_command::proto::command::ResponseStatus::Ok as i32;
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        for position in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
            let front = |hostname: &str, cluster: &str, path, method: Option<&str>, priority| {
                RequestHttpFrontend {
                    cluster_id: Some(cluster.to_owned()),
                    address,
                    hostname: hostname.to_owned(),
                    path,
                    method: method.map(str::to_owned),
                    position: position.into(),
                    priority,
                    ..Default::default()
                }
            };
            let root = || PathRule::prefix("/".to_owned());
            let regex = |value: &str| PathRule::regex(value.to_owned());
            let base = front("x.example.net", "BASE", root(), None, None);
            let dotted = front("x.example.net.", "DOTTED", root(), None, Some(3));
            let start = front(
                "x.example.net",
                "START",
                regex("/a.*"),
                Some("GET"),
                Some(5),
            );
            let end = front("x.example.net", "END", regex("/.*b"), Some("GET"), Some(5));
            for order in orders(&[&base, &dotted, &start, &end]) {
                let mut state = ConfigState::new();
                let mut live = proxy_on(address);
                let mut send = |order: RequestType| {
                    let order = order.into_canonical();
                    state
                        .dispatch(&order.clone().into())
                        .unwrap_or_else(|error| panic!("{order:?}: the state: {error}"));
                    let response = live.notify(WorkerRequest {
                        id: "priority".to_owned(),
                        content: order.clone().into(),
                    });
                    assert_eq!(response.status, ok, "{order:?}: {}", response.message);
                };
                for &front in &order {
                    send(RequestType::AddHttpFrontend(front.clone()));
                }
                let first = if order.iter().position(|front| **front == start)
                    < order.iter().position(|front| **front == end)
                {
                    [&start, &end]
                } else {
                    [&end, &start]
                };
                send(RequestType::RemoveHttpFrontend(first[0].clone()));
                send(RequestType::AddHttpFrontend(first[0].clone()));
                let (replayed, _) = replay(&state, address);

                for (path, method, expected) in [
                    // The one that did not leave is now the older one.
                    ("/ab", &Method::Get, first[1].cluster_id.as_deref()),
                    ("/a", &Method::Get, Some("START")),
                    ("/b", &Method::Get, Some("END")),
                    ("/", &Method::Get, Some("DOTTED")),
                    ("/ab", &Method::Post, Some("DOTTED")),
                ] {
                    for host in ["x.example.net", "x.example.net."] {
                        for (whose, proxy) in [("live", &live), ("started", &replayed)] {
                            let route = proxy.listeners[&Token(0)].borrow().frontend_from_request(
                                host,
                                path,
                                method,
                                &crate::router::NoHeaders,
                            );
                            assert_eq!(
                                route.ok().and_then(|route| route.cluster_id).as_deref(),
                                expected,
                                "{position:?}, {whose} worker: {method:?} {host}{path}, added in the order {:?}",
                                order.iter().map(|f| &f.cluster_id).collect::<Vec<_>>(),
                            );
                        }
                    }
                }
            }
        }
    }
}
