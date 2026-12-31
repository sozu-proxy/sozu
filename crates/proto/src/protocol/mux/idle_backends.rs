//! The backend connections of a worker that no session holds: the shell around
//! [`IdlePool`], which says which one serves or closes.
//!
//! [`IdleBackends`] does what a decision of the pool implies: it closes the sockets, and
//! keeps the slab, the counts of each [`Backend`] and the gauges in step. It is the
//! session of all these connections: the slab has it under the token of each one, so
//! their events come to it. One worker has one of it, and `Worker`
//! (`crates/proto/src/server.rs`) owns it.
//!
//! A connection at rest has a slab entry and a descriptor. It has neither a buffer nor a
//! timer: the worker calls [`IdleBackends::tend`] at each turn, and takes a turn each
//! second at least.
//!
//! Borrows go one way: a session, then the `BackendMap`, then [`IdleBackends`], then the
//! [`SessionManager`] or a [`Backend`]. So nothing here calls a session or looks at the
//! `BackendMap`, and nobody gives a connection back while it holds the `SessionManager`.

use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

use sozu_command::{logging::ansi_palette, ready::Ready, state::ClusterId};

use super::{
    BackendId, Position,
    connection::{Connection, uncount_backend_connection},
    h1::UnsolicitedInput,
    idle_pool::{BackendKey, IdlePool, Reusable},
    shutdown_write,
};
use crate::{
    Protocol, ProxySession, SessionIsToBeClosed, SessionTarget, Token,
    backends::{Backend, BackendStatus},
    server::SessionManager,
    transport::Transport,
    turn::SharedSession,
};

/// Module-level prefix of the log lines about a connection that has no session.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}MUX-IDLE{reset}\t >>>", open = open, reset = reset)
    }};
}

/// Why a connection at rest closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eviction {
    /// No request needed it for as long as it may stay at rest.
    Expired,
    /// Its backend has more connections than it may have.
    OverCap,
    /// The worker needs the room.
    Pressure,
    /// Its backend was removed.
    Removed,
    /// An order closes the connections to its backend.
    Ordered,
    /// The backend closed it.
    HungUp,
    /// No other session may have it.
    Unusable,
    /// The worker stops.
    Stopping,
}

/// A connection that no session holds, and its backend.
pub struct IdleConnection<S: Transport> {
    connection: Connection<S>,
    /// It keeps the backend alive, and with it the address that names it in the pool
    /// ([`BackendKey`]).
    backend: Rc<RefCell<Backend>>,
}

impl<S: Transport> IdleConnection<S> {
    fn backend_id(&self) -> Option<(&ClusterId, &BackendId)> {
        match self.connection.position() {
            Position::Client(cluster_id, backend, _) => Some((cluster_id, backend)),
            Position::Server => None,
        }
    }

    /// Whether a new connection to the backend would lead where this one does.
    fn leads_to_its_backend(&self) -> bool {
        let generation = self.backend.borrow().dial_generation;
        self.backend_id()
            .is_some_and(|(_, dialed)| dialed.dial_generation == generation)
    }
}

impl<S: Transport> Reusable for IdleConnection<S> {
    fn is_reusable(&self) -> bool {
        self.connection.is_at_rest()
            && self.leads_to_its_backend()
            && self.backend.borrow().status == BackendStatus::Normal
    }
}

/// The backend connections at rest of a worker: see the [module](self).
pub struct IdleBackends<S: Transport> {
    pool: IdlePool<IdleConnection<S>>,
    sessions: Rc<RefCell<SessionManager>>,
    /// The connections that got an event which nobody has looked at yet: those that
    /// [`ProxySession::ready`] looks at.
    announced: Vec<Token>,
    /// Filled and emptied by [`Self::tend`], which allocates nothing for it.
    expired: Vec<(Token, IdleConnection<S>)>,
    /// The last turn of the worker that this one saw.
    now: Instant,
}

impl<S: Transport + 'static> IdleBackends<S> {
    /// The connections at rest of the worker that has `sessions`: none yet.
    pub fn new(sessions: Rc<RefCell<SessionManager>>, now: Instant) -> Self {
        IdleBackends {
            pool: IdlePool::new(),
            sessions,
            announced: Vec::new(),
            expired: Vec::new(),
            now,
        }
    }

    pub fn len(&self) -> usize {
        self.pool.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pool.is_empty()
    }

    /// Keep `connection` to `backend`, registered as `token`, until a request needs it or
    /// until `expires`. The session that held it is done with it, and has nothing left to
    /// close or to count for it. `limit` is how many connections the backend may have
    /// ([`Backend::connection_limit`]): over it, the ones that came back first close.
    ///
    /// The caller checks that another session may have the connection. One that nobody may
    /// have stops a debug build. A release build closes it.
    pub fn check_in(
        this: &Rc<RefCell<Self>>,
        backend: &Rc<RefCell<Backend>>,
        limit: Option<usize>,
        token: Token,
        expires: Instant,
        mut connection: Connection<S>,
    ) {
        connection.clear_timeout();
        connection.release_buffer();
        let mut its = this.borrow_mut();
        debug_assert!(
            its.sessions.try_borrow_mut().is_ok(),
            "{token:?} comes to rest while somebody looks at the sessions"
        );
        let backend_key = BackendKey::of(backend);
        let idle = IdleConnection {
            connection,
            backend: Rc::clone(backend),
        };
        match its.pool.check_in(backend_key, token, expires, idle) {
            Ok(()) => {
                backend.borrow_mut().rest_connection();
                let pool: SharedSession = this.clone();
                let is_there = its.sessions.borrow_mut().rest_backend_slot(token, pool);
                debug_assert!(is_there, "{token:?} comes to rest without a slab entry");
                its.settle(backend, limit);
            }
            Err(refused) => {
                its.sessions.borrow_mut().slab.try_remove(token.0);
                its.close_connection(token, refused, Eviction::Unusable);
            }
        }
        #[cfg(debug_assertions)]
        its.check_invariants();
    }

    /// Take the connection to `backend` that came back last, for a request of `session`,
    /// which holds it from now on. `None` when none is at rest.
    pub fn check_out(
        &mut self,
        backend: &Rc<RefCell<Backend>>,
        session: &SharedSession,
    ) -> Option<(Token, Connection<S>)> {
        while let Some((token, idle)) = self.pool.check_out(BackendKey::of(backend)) {
            let is_reusable = idle.is_reusable();
            debug_assert!(is_reusable, "{token:?} was no use, and nobody closed it");
            if !is_reusable {
                self.close_idle(token, idle, Eviction::Unusable);
                continue;
            }
            backend.borrow_mut().resume_connection();
            let session = Rc::clone(session);
            let is_there = (self.sessions.borrow_mut()).resume_backend_slot(token, session);
            debug_assert!(is_there, "{token:?} was at rest without a slab entry");
            #[cfg(debug_assertions)]
            self.check_invariants();
            return Some((token, idle.connection));
        }
        None
    }

    /// Close the connections that have no reason to stay at rest at `now`: those whose
    /// time is over, then the ones that came back first, as many as the worker needs the
    /// descriptors of for everything else, the `waiting` connections that have no session
    /// yet included ([`SessionManager::idle_slots_in_excess`]).
    pub fn tend(&mut self, now: Instant, waiting: usize) {
        self.now = now;
        let mut expired = std::mem::take(&mut self.expired);
        self.pool.expire(now, &mut expired);
        for (token, idle) in expired.drain(..) {
            self.close_idle(token, idle, Eviction::Expired);
        }
        self.expired = expired;

        let excess = self.sessions.borrow().idle_slots_in_excess(waiting);
        for _ in 0..excess {
            let Some((token, idle)) = self.pool.evict_oldest() else {
                break;
            };
            self.close_idle(token, idle, Eviction::Pressure);
        }
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Close the connection that came back first, because somebody needs its descriptor and
    /// the process has none left. `false` when none is at rest.
    ///
    /// It runs in the middle of a dial or of an accept ([`Network::make_room_with`]), whose
    /// caller may hold neither this pool, nor the sessions, nor a backend. One that does
    /// stops a debug build. In a release build the dial fails, as without the pool.
    ///
    /// [`Network::make_room_with`]: crate::transport::Network::make_room_with
    pub fn make_room(this: &RefCell<Self>) -> bool {
        let Ok(mut its) = this.try_borrow_mut() else {
            debug_assert!(false, "somebody opens a connection and holds the pool");
            return false;
        };
        let is_held = its.sessions.try_borrow_mut().is_err()
            || (its.pool.oldest()).is_some_and(|idle| idle.backend.try_borrow_mut().is_err());
        debug_assert!(
            !is_held,
            "somebody opens a connection and holds the sessions or a backend"
        );
        if is_held {
            return false;
        }
        let Some((token, idle)) = its.pool.evict_oldest() else {
            return false;
        };
        its.close_idle(token, idle, Eviction::Pressure);
        #[cfg(debug_assertions)]
        its.check_invariants();
        true
    }

    /// Close the connections at rest that `backend` may not keep: all of them once it was
    /// removed or is dialed another way, and the ones that came back first while it has
    /// more than `limit` connections in all ([`Backend::connection_limit`]). To be called
    /// once an order changed it.
    pub fn settle(&mut self, backend: &Rc<RefCell<Backend>>, limit: Option<usize>) {
        let key = BackendKey::of(backend);
        while let Some(oldest) = self.pool.oldest_of(key) {
            let (is_removed, open) = {
                let backend = backend.borrow();
                let is_removed = backend.status != BackendStatus::Normal;
                (is_removed, backend.active_connections)
            };
            let reason = if is_removed {
                Eviction::Removed
            } else if !oldest.leads_to_its_backend() {
                Eviction::Unusable
            } else if limit.is_some_and(|limit| open > limit) {
                Eviction::OverCap
            } else {
                break;
            };
            let Some((token, idle)) = self.pool.evict_oldest_of(key) else {
                debug_assert!(false, "the oldest one was there a moment ago");
                break;
            };
            self.close_idle(token, idle, reason);
        }
        debug_assert!(
            backend.borrow().status == BackendStatus::Normal || self.pool.len_of(key) == 0,
            "a removed backend keeps no connection at rest"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Close the connections that `target` selects: a `CloseSessions` order is about every
    /// connection to a backend, also those that no session holds.
    pub fn close_targets(&mut self, target: &SessionTarget) {
        let is_selected = |idle: &IdleConnection<S>| {
            idle.backend_id().is_some_and(|(cluster_id, backend)| {
                target.matches(cluster_id, Some(&backend.backend_id), Some(backend.address))
            })
        };
        let selected = self.pool.iter().filter(|(_, idle)| is_selected(idle));
        let selected: Vec<Token> = selected.map(|(token, _)| token).collect();
        for token in selected {
            if let Some(idle) = self.pool.take(token) {
                self.close_idle(token, idle, Eviction::Ordered);
            }
        }
        debug_assert!(
            !self.pool.iter().any(|(_, idle)| is_selected(idle)),
            "a connection that an order closes stays at rest"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Close every connection: the worker stops.
    pub fn close_all(&mut self) {
        while let Some((token, idle)) = self.pool.evict_oldest() {
            self.close_idle(token, idle, Eviction::Stopping);
        }
        debug_assert!(self.is_empty(), "nothing outlives the worker");
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Look at the connection registered as `token`, which got an event: close it, unless
    /// it can still serve.
    ///
    /// Nobody asked the backend for anything. Over HTTP/1.1, all that it can say is that it
    /// closes ([`Connection::unsolicited_input`]). Nothing reads the frames of an HTTP/2
    /// backend here, so one that speaks closes too.
    fn look_at(&mut self, token: Token) {
        // An event of a connection that left since is for nobody here.
        let Some(idle) = self.pool.get_mut(token) else {
            return;
        };
        let found = idle.connection.unsolicited_input();
        if idle.is_reusable() {
            return;
        }
        let event = idle.connection.readiness().event;
        let has_hung_up = found == UnsolicitedInput::Closed || event.is_hup() || event.is_error();
        let reason = match has_hung_up {
            true => Eviction::HungUp,
            false => Eviction::Unusable,
        };
        if let Some(idle) = self.pool.take(token) {
            self.close_idle(token, idle, reason);
        }
    }

    /// Close `idle`, which was at rest as `token` and left the pool. No connection at rest
    /// closes otherwise.
    fn close_idle(&mut self, token: Token, idle: IdleConnection<S>, reason: Eviction) {
        let was_there = self.sessions.borrow_mut().remove_idle_slot(token);
        debug_assert!(was_there, "{token:?} was at rest without a slab entry");
        idle.backend.borrow_mut().resume_connection();
        self.close_connection(token, idle, reason);
    }

    /// Close the socket of `idle`, which has no slab entry any more, and take it back from
    /// the counts of its backend and from the gauges.
    ///
    /// The backend goes with its last connection when it was removed, and its `Drop` tells
    /// it (`RemovedBackendHasNoConnections`).
    fn close_connection(&mut self, token: Token, idle: IdleConnection<S>, reason: Eviction) {
        debug_assert!(
            !self.sessions.borrow().slab.contains(token.0),
            "{token:?} closes, and its slab entry stays"
        );
        let socket = idle.connection.socket_handler();
        if let Err(error) = shutdown_write(socket, idle.connection.peer_closed())
            && error.kind() != std::io::ErrorKind::NotConnected
        {
            error!(
                "{} error shutting down the idle connection {:?}: {:?}",
                log_module_context!(),
                token,
                error
            );
        }
        idle.backend.borrow_mut().dec_connections();
        let Some((cluster_id, backend)) = idle.backend_id() else {
            debug_assert!(false, "{token:?} leads to no backend");
            return;
        };
        uncount_backend_connection(cluster_id, backend);
        debug!(
            "{} {:?} closes: idle connection to {} at {} for {}, {:?}",
            log_module_context!(),
            token,
            backend.backend_id,
            backend.address,
            cluster_id,
            reason
        );
    }

    /// Everything that holds between two calls. It only reads.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        let sessions = self.sessions.borrow();
        debug_assert_eq!(
            sessions.idle_slots(),
            self.pool.len(),
            "a connection at rest has one slab entry"
        );
        debug_assert!(self.expired.is_empty(), "what has expired is closed");
        for (token, idle) in self.pool.iter() {
            debug_assert!(sessions.slab.contains(token.0), "{token:?} has no entry");
            let backend = idle.backend.borrow();
            debug_assert_eq!(
                self.pool.len_of(BackendKey::of(&idle.backend)),
                backend.idle_connections,
                "{} does not count its connections at rest",
                backend.backend_id
            );
            debug_assert!(
                idle.connection.poll_timeout().is_none(),
                "a connection at rest has no timer of its own"
            );
        }
    }
}

/// No client has this token: the pool is no session of a client, and none of its
/// connections speaks for the others. The slab never gives this key.
const NO_FRONTEND: Token = Token(usize::MAX);

impl<S: Transport + 'static> ProxySession for IdleBackends<S> {
    fn protocol(&self) -> Protocol {
        Protocol::IdleBackends
    }

    /// Look at the connections that got an event. The pool itself never closes: its slab
    /// entries go one by one.
    fn ready(&mut self, _session: SharedSession) -> SessionIsToBeClosed {
        while let Some(token) = self.announced.pop() {
            self.look_at(token);
        }
        #[cfg(debug_assertions)]
        self.check_invariants();
        false
    }

    fn update_readiness(&mut self, token: Token, events: Ready) {
        let Some(idle) = self.pool.get_mut(token) else {
            debug_assert!(false, "{token:?} is in the slab for nothing");
            return;
        };
        idle.connection.readiness_mut().event |= events;
        self.announced.push(token);
    }

    fn close(&mut self) {
        self.close_all();
    }

    fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
        debug_assert!(false, "a connection at rest has no timer");
        false
    }

    /// The pool is never the silent session that a zombie check looks for.
    fn last_event(&self) -> Instant {
        self.now
    }

    fn print_session(&self) {
        debug!(
            "{} {} idle connections, the next one to close in {:?}",
            log_module_context!(),
            self.pool.len(),
            (self.pool.next_deadline())
                .map_or(Duration::ZERO, |at| at.saturating_duration_since(self.now))
        );
    }

    fn frontend_token(&self) -> Token {
        NO_FRONTEND
    }

    /// Never: a soft stop ends without waiting for a connection at rest, and closes them
    /// all then (`Worker::shut_down_sessions`, `crates/proto/src/server.rs`).
    fn shutting_down(&mut self) -> SessionIsToBeClosed {
        false
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use rusty_ulid::Ulid;
    use slab::Slab;
    use sozu_command::{
        config::MetricDetailLevel,
        proto::command::{
            FilteredMetrics, QueryMetricsOptions, filtered_metrics::Inner,
            response_content::ContentType,
        },
    };

    use super::*;
    use crate::{
        metrics::{METRICS, capture_cluster_metrics, names},
        protocol::mux::BackendRegistry,
        server::ListenSession,
        transport::MemoryTransport,
    };

    const CLUSTER: &str = "idle-cluster";
    /// How long a connection stays at rest here.
    const REST: Duration = Duration::from_secs(30);

    /// Open a connection of `session` to `backend`, which answered a request and waits for
    /// the next one: what it takes is taken as `Mux::attach_dialed` does.
    pub(crate) fn kept_alive<S: Transport>(
        sessions: &Rc<RefCell<SessionManager>>,
        session: &SharedSession,
        backend: &Rc<RefCell<Backend>>,
        cluster_id: &str,
        socket: S,
    ) -> (Token, Connection<S>) {
        let token = Token(sessions.borrow_mut().slab.insert(Rc::clone(session)));
        backend
            .borrow_mut()
            .inc_connections()
            .expect("the backend takes a connection");
        let mut dialed = BackendRegistry::default().id_for(backend);
        dialed.set_metric_incarnation(capture_cluster_metrics(cluster_id));
        gauge_add!(names::backend::CONNECTIONS, 1);
        gauge_add!(names::backend::POOL_SIZE, 1);
        gauge_add!(
            names::backend::CONNECTIONS_PER_BACKEND,
            1,
            Some(cluster_id),
            Some(&dialed.backend_id),
            dialed.metric_incarnation()
        );
        let cluster_id = Arc::from(cluster_id);
        let mut connection =
            Connection::new_h1_client(Ulid::generate(), socket, cluster_id, dialed, REST);
        if let Position::Client(_, _, status) = connection.position_mut() {
            *status = crate::protocol::mux::BackendStatus::KeepAlive;
        }
        assert!(
            connection.is_at_rest(),
            "premise: another session may have it"
        );
        (token, connection)
    }

    /// Every gauge of the worker that is not zero, those of its clusters and of their
    /// backends included.
    pub(crate) fn gauges() -> BTreeMap<String, u64> {
        let answer =
            METRICS.with(|metrics| metrics.borrow_mut().query(&QueryMetricsOptions::default()));
        let answer = answer.expect("a worker answers with its metrics");
        let Some(ContentType::WorkerMetrics(worker)) = answer.content_type else {
            panic!("a worker answers with its metrics");
        };
        let mut gauges = BTreeMap::new();
        let mut keep = |whose: &str, metrics: &BTreeMap<String, FilteredMetrics>| {
            for (name, metric) in metrics {
                if let Some(Inner::Gauge(value @ 1..)) = metric.inner {
                    gauges.insert(format!("{whose}{name}"), value);
                }
            }
        };
        keep("", &worker.proxy);
        for (cluster_id, cluster) in &worker.clusters {
            keep(&format!("{cluster_id} "), &cluster.cluster);
            for backend in &cluster.backends {
                let whose = format!("{cluster_id} {} ", backend.backend_id);
                keep(&whose, &backend.metrics);
            }
        }
        gauges
    }

    /// A worker that serves nobody: its connections at rest, and a session to open
    /// connections for.
    struct Worker {
        sessions: Rc<RefCell<SessionManager>>,
        idle: Rc<RefCell<IdleBackends<MemoryTransport>>>,
        session: SharedSession,
        start: Instant,
        /// Before anything was opened.
        gauges: BTreeMap<String, u64>,
    }

    fn a_session() -> SharedSession {
        Rc::new(RefCell::new(ListenSession {
            protocol: Protocol::HTTP,
        }))
    }

    fn backend(name: &str) -> Rc<RefCell<Backend>> {
        let address = "127.0.0.1:8080".parse().expect("an address");
        let backend = Backend::new(name, address, None, None, None);
        Rc::new(RefCell::new(backend))
    }

    impl Worker {
        fn new(max_connections: usize) -> Worker {
            METRICS.with(|metrics| {
                let mut metrics = metrics.borrow_mut();
                metrics.set_up_detail(MetricDetailLevel::Backend);
                metrics.add_cluster(CLUSTER);
            });
            let sessions = SessionManager::new(Slab::new(), max_connections, 0, 0, 0, 32, 128);
            let start = Instant::now();
            let idle = IdleBackends::new(Rc::clone(&sessions), start);
            Worker {
                sessions,
                idle: Rc::new(RefCell::new(idle)),
                session: a_session(),
                start,
                gauges: gauges(),
            }
        }

        /// Have a connection to `backend` come to rest `at` seconds after the start.
        fn rest_at(
            &self,
            at: u64,
            backend: &Rc<RefCell<Backend>>,
            limit: Option<usize>,
            socket: MemoryTransport,
        ) -> Token {
            let (token, connection) =
                kept_alive(&self.sessions, &self.session, backend, CLUSTER, socket);
            let expires = self.start + Duration::from_secs(at) + REST;
            IdleBackends::check_in(&self.idle, backend, limit, token, expires, connection);
            token
        }

        fn rest(&self, backend: &Rc<RefCell<Backend>>) -> Token {
            self.rest_at(0, backend, None, MemoryTransport::default())
        }

        fn tend(&self, at: Duration, waiting: usize) {
            self.idle.borrow_mut().tend(self.start + at, waiting);
        }

        /// The connections at rest, the one that came back first in front.
        fn at_rest(&self) -> Vec<Token> {
            let idle = self.idle.borrow();
            idle.pool.iter().map(|(token, _)| token).collect()
        }

        /// Give `events` of the connection `token` to the pool, as a turn does.
        fn hear(&self, token: Token, events: Ready) {
            let owner = Rc::clone(&self.sessions.borrow().slab[token.0]);
            owner.borrow_mut().update_readiness(token, events);
            assert!(!owner.borrow_mut().ready(Rc::clone(&owner)), "it stays");
        }

        /// Everything that was opened is closed, and nothing remembers it.
        #[track_caller]
        fn assert_nothing_is_left(&self, backend: &Rc<RefCell<Backend>>) {
            assert_eq!(self.at_rest(), []);
            assert_eq!(self.sessions.borrow().slab.len(), 0, "the slab entries");
            assert_eq!(self.sessions.borrow().idle_slots(), 0);
            let backend = backend.borrow();
            let counted = (backend.active_connections, backend.idle_connections);
            assert_eq!(counted, (0, 0), "the connections of the backend");
            assert_eq!(gauges(), self.gauges, "every gauge is where it was");
        }
    }

    /// A connection goes from a session to rest and to another session. Its slab entry
    /// follows, so its events do. At rest it is open, and no load of its backend.
    ///
    /// To SEE THIS RED: in `SessionManager::resume_backend_slot`
    /// (`crates/proto/src/admission/sessions.rs`), leave the owner of the slot as it was.
    #[test]
    fn a_connection_goes_from_a_session_to_another() {
        let worker = Worker::new(10);
        let backend = backend("a");
        let owner = |token: Token| Rc::clone(&worker.sessions.borrow().slab[token.0]);
        let counts = || {
            let backend = backend.borrow();
            (backend.active_connections, backend.connections_in_use())
        };

        let token = worker.rest(&backend);
        assert_eq!(owner(token).borrow().protocol(), Protocol::IdleBackends);
        assert_eq!(worker.sessions.borrow().idle_slots(), 1);
        assert_eq!(counts(), (1, 0));
        let open = gauges();
        let counted: Vec<&str> = open.keys().map(String::as_str).collect();
        assert_eq!(
            counted,
            [
                "backend.connections",
                "backend.pool.size",
                "idle-cluster a connections_per_backend",
            ],
            "premise: an open connection is counted, for its backend too"
        );

        let another = a_session();
        let taken = worker.idle.borrow_mut().check_out(&backend, &another);
        let (taken, connection) = taken.expect("one is at rest");
        assert_eq!(taken, token);
        assert!(Rc::ptr_eq(&owner(token), &another));
        assert_eq!(worker.sessions.borrow().idle_slots(), 0);
        assert_eq!(counts(), (1, 1));
        assert_eq!(gauges(), open, "it did not close");
        assert!(connection.is_at_rest(), "it can serve");
        let none = worker.idle.borrow_mut().check_out(&backend, &another);
        assert!(none.is_none(), "no second one is at rest");
    }

    /// Whatever closes a connection at rest, everything it took is given back: its slab
    /// entry, its place among the connections of its backend, and every gauge, those of
    /// the cluster and of the backend included.
    ///
    /// To SEE THIS RED: drop the call of `uncount_backend_connection` from
    /// `IdleBackends::close_connection`, or that of `Backend::dec_connections`.
    #[test]
    fn every_close_at_rest_gives_back_what_the_connection_took() {
        type Close = fn(&Worker, &Rc<RefCell<Backend>>, Token);
        let closes: [(&str, Close); 8] = [
            ("its time is over", |worker, _, _| worker.tend(REST, 0)),
            ("clients need the room", |worker, _, _| {
                worker.tend(Duration::ZERO, 1_000);
            }),
            ("its backend is removed", |worker, backend, _| {
                backend.borrow_mut().set_closing();
                worker.idle.borrow_mut().settle(backend, None);
            }),
            ("its backend is dialed another way", |worker, backend, _| {
                backend.borrow_mut().dial_generation += 1;
                worker.idle.borrow_mut().settle(backend, None);
            }),
            ("its backend may have none", |worker, backend, _| {
                worker.idle.borrow_mut().settle(backend, Some(0));
            }),
            ("an order", |worker, backend, _| {
                let target = SessionTarget {
                    cluster_id: CLUSTER.to_owned(),
                    backend_id: Some("a".to_owned()),
                    address: Some(backend.borrow().address),
                };
                worker.idle.borrow_mut().close_targets(&target);
            }),
            ("its backend hangs up", |worker, _, token| {
                worker.hear(token, Ready::HUP);
            }),
            ("the worker stops", |worker, _, _| {
                worker.idle.borrow_mut().close_all();
            }),
        ];
        for (why, close) in closes {
            let worker = Worker::new(10);
            let backend = backend("a");
            let token = worker.rest(&backend);
            assert_ne!(gauges(), worker.gauges, "premise: it is counted, {why}");
            println!("it closes: {why}");
            close(&worker, &backend, token);
            worker.assert_nothing_is_left(&backend);
        }
    }

    /// The connections that came back first close first, and no more than what the clients
    /// lack: those keep the slab entries that they have, and those who wait find theirs.
    ///
    /// To SEE THIS RED: have `IdleBackends::tend` take the last one instead of
    /// `IdlePool::evict_oldest`, or leave `waiting` out of
    /// `SessionManager::idle_slots_in_excess`.
    #[test]
    fn the_oldest_connections_make_room_for_the_clients() {
        let worker = Worker::new(7);
        let (one, two) = (backend("a"), backend("b"));
        let most = 2 * 7;
        let clients: Vec<usize> = (0..6)
            .map(|_| worker.sessions.borrow_mut().slab.insert(a_session()))
            .collect();
        // A listener has a descriptor too, and it is no session.
        let listener = Protocol::HTTPListen;
        let listener = worker.sessions.borrow_mut().insert_listener_slot(listener);
        let rested: Vec<Token> = (0..most - clients.len() - 1)
            .map(|number| worker.rest(if number % 2 == 0 { &one } else { &two }))
            .collect();

        worker.tend(Duration::ZERO, 0);
        assert_eq!(worker.at_rest(), rested, "they all fit");
        assert!(
            !worker.sessions.borrow().at_capacity(),
            "none of them keeps a client away"
        );

        worker.tend(Duration::ZERO, 2);
        assert_eq!(worker.at_rest(), rested[2..], "two clients wait");
        worker.tend(Duration::ZERO, 2);
        assert_eq!(worker.at_rest(), rested[2..], "there is room for them");

        worker.tend(Duration::ZERO, 1_000);
        assert_eq!(worker.at_rest(), [], "the clients come first");
        let sessions = worker.sessions.borrow();
        assert_eq!(sessions.slab.len(), clients.len() + 1);
        let mut others = clients.iter().chain([&listener.0]);
        assert!(
            others.all(|other| sessions.slab.contains(*other)),
            "nothing else closes for that"
        );
    }

    /// Somebody lacks a descriptor: the connection that came back first closes, and it
    /// alone. When none is at rest, nothing can be given back.
    #[test]
    fn the_oldest_connection_gives_its_descriptor() {
        let worker = Worker::new(10);
        let (one, two) = (backend("a"), backend("b"));
        let rested = [worker.rest(&one), worker.rest(&two), worker.rest(&one)];

        assert!(IdleBackends::make_room(&worker.idle));
        assert_eq!(worker.at_rest(), rested[1..], "the first one closed");
        assert_eq!(one.borrow().active_connections, 1);
        assert!(IdleBackends::make_room(&worker.idle));
        assert!(IdleBackends::make_room(&worker.idle));
        worker.assert_nothing_is_left(&one);
        worker.assert_nothing_is_left(&two);
        assert!(!IdleBackends::make_room(&worker.idle), "none is at rest");
    }

    /// Whoever opens a connection may not hold what a close needs. A debug build says so,
    /// and a release build closes nothing.
    ///
    /// To SEE THIS RED in a release build: borrow the backend in `IdleBackends::make_room`
    /// without a look at who has it.
    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "holds the sessions or a backend")
    )]
    fn a_backend_that_is_held_keeps_its_connection() {
        let (worker, backend) = (Worker::new(10), backend("a"));
        let token = worker.rest(&backend);
        let held = backend.borrow_mut();
        assert!(!IdleBackends::make_room(&worker.idle));
        drop(held);
        assert_eq!(worker.at_rest(), [token]);
    }

    /// Each one closes when its own time is over.
    #[test]
    fn a_connection_closes_once_its_time_is_over() {
        let worker = Worker::new(10);
        let backend = backend("a");
        let first = worker.rest_at(0, &backend, None, MemoryTransport::default());
        let second = worker.rest_at(1, &backend, None, MemoryTransport::default());
        assert_eq!(worker.at_rest(), [first, second]);
        worker.tend(REST - Duration::from_millis(1), 0);
        assert_eq!(worker.at_rest(), [first, second]);
        worker.tend(REST, 0);
        assert_eq!(worker.at_rest(), [second]);
        worker.tend(REST + Duration::from_secs(1), 0);
        worker.assert_nothing_is_left(&backend);
    }

    /// The connections of a session count against the limit of the backend, and those at
    /// rest are the ones that close. Another backend keeps its own.
    #[test]
    fn a_backend_keeps_no_more_connections_than_it_may_have() {
        let worker = Worker::new(10);
        let (limited, other) = (backend("a"), backend("b"));
        let untouched = worker.rest(&other);
        let used = kept_alive(
            &worker.sessions,
            &worker.session,
            &limited,
            CLUSTER,
            MemoryTransport::default(),
        );
        let limit = Some(3);
        let rest = || worker.rest_at(0, &limited, limit, MemoryTransport::default());
        let first = rest();
        let second = rest();
        assert_eq!(worker.at_rest(), [untouched, first, second]);
        let third = rest();
        assert_eq!(worker.at_rest(), [untouched, second, third]);

        // The operator lowers it, under what sessions use.
        worker.idle.borrow_mut().settle(&limited, Some(1));
        assert_eq!(worker.at_rest(), [untouched]);
        assert_eq!(limited.borrow().active_connections, 1, "the one in use");
        worker.idle.borrow_mut().settle(&limited, Some(0));
        assert_eq!(limited.borrow().active_connections, 1, "the one in use");
        drop(used);
    }

    /// An order that closes the connections to a backend finds those at rest, and those
    /// alone that it names.
    #[test]
    fn an_order_closes_the_connections_that_it_names() {
        let target = |cluster_id: &str, backend_id: Option<&str>| SessionTarget {
            cluster_id: cluster_id.to_owned(),
            backend_id: backend_id.map(str::to_owned),
            address: None,
        };
        let worker = Worker::new(10);
        let (one, two) = (backend("a"), backend("b"));
        let (first, second) = (worker.rest(&one), worker.rest(&two));
        let order = |target| worker.idle.borrow_mut().close_targets(&target);

        order(target("another-cluster", None));
        order(target(CLUSTER, Some("c")));
        assert_eq!(worker.at_rest(), [first, second]);
        order(target(CLUSTER, Some("a")));
        assert_eq!(worker.at_rest(), [second]);
        order(target(CLUSTER, None));
        worker.assert_nothing_is_left(&two);
    }

    /// What a backend says to nobody closes its connection. An event that announces
    /// nothing does not: an event of the last request may come late.
    ///
    /// To SEE THIS RED: have `IdleBackends::look_at` return before
    /// `Connection::unsolicited_input`.
    #[test]
    fn a_backend_that_speaks_to_nobody_loses_its_connection() {
        let ended = MemoryTransport {
            ended: true,
            ..Default::default()
        };
        let speaks = MemoryTransport {
            arrived: b"HTTP/1.1 200 OK\r\n\r\n".to_vec(),
            ..Default::default()
        };
        let cases = [
            ("nothing arrived", MemoryTransport::default(), true),
            ("it ended its stream", ended, false),
            ("it sent a response", speaks, false),
        ];
        for (what, socket, stays) in cases {
            let worker = Worker::new(10);
            let backend = backend("a");
            let token = worker.rest_at(0, &backend, None, socket);
            worker.hear(token, Ready::READABLE);
            assert_eq!(!worker.idle.borrow().is_empty(), stays, "{what}");
            if stays {
                let taken = worker.idle.borrow_mut().check_out(&backend, &a_session());
                assert!(taken.is_some(), "{what}: it still serves");
            } else {
                worker.assert_nothing_is_left(&backend);
            }
        }
    }

    /// An HTTP/2 connection at rest holds no buffer of the worker. One that hears from
    /// its backend closes.
    #[test]
    fn an_http2_connection_rests_without_a_buffer() {
        let (connection, buffers) = crate::protocol::mux::h2::tests::idle_connection();
        let held = buffers.borrow().inner.used();
        assert!(held > 0, "premise: it held one for its session");
        let sessions = SessionManager::new(Slab::new(), 10, 0, 0, 0, 32, 128);
        let start = Instant::now();
        let idle = Rc::new(RefCell::new(IdleBackends::new(Rc::clone(&sessions), start)));
        let backend = backend("a");
        let token = Token(sessions.borrow_mut().slab.insert(a_session()));
        backend.borrow_mut().inc_connections();
        gauge_add!(names::backend::CONNECTIONS, 1);
        gauge_add!(names::backend::POOL_SIZE, 1);

        IdleBackends::check_in(&idle, &backend, None, token, start + REST, connection);
        assert_eq!(idle.borrow().len(), 1);
        assert_eq!(buffers.borrow().inner.used(), held - 1);

        idle.borrow_mut().update_readiness(token, Ready::READABLE);
        let owner: SharedSession = idle.clone();
        assert!(!idle.borrow_mut().ready(owner));
        assert!(idle.borrow().is_empty());
        assert_eq!(sessions.borrow().slab.len(), 0);
        assert_eq!(backend.borrow().active_connections, 0);
    }

    /// Have a connection come to rest that no other session may have: its backend was
    /// removed while the last session had it.
    fn rest_one_that_nobody_may_have(worker: &Worker, backend: &Rc<RefCell<Backend>>) {
        let socket = MemoryTransport::default();
        let (token, connection) =
            kept_alive(&worker.sessions, &worker.session, backend, CLUSTER, socket);
        backend.borrow_mut().set_closing();
        let expires = worker.start + REST;
        IdleBackends::check_in(&worker.idle, backend, None, token, expires, connection);
    }

    /// A debug build says which rule its caller broke.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "no other session may use it")]
    fn a_connection_that_nobody_may_have_is_a_bug() {
        rest_one_that_nobody_may_have(&Worker::new(10), &backend("a"));
    }

    /// A release build closes it.
    #[test]
    #[cfg(not(debug_assertions))]
    fn a_connection_that_nobody_may_have_closes() {
        let (worker, backend) = (Worker::new(10), backend("a"));
        rest_one_that_nobody_may_have(&worker, &backend);
        worker.assert_nothing_is_left(&backend);
    }
}
