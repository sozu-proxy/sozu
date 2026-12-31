//! The event loop of a worker, over the network of [`sozu_runtime_moonpool::net`].
//!
//! `Worker::turn` (`crates/proto/src/server.rs`) does more: it takes orders, accepts
//! connections and probes backends. What decides there whether a session sleeps with
//! work to do is in [`sozu_proto::turn`], and this loop takes the same steps in the same
//! order.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashSet},
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

use moonpool_walk::{Rng, sometimes};
use slab::Slab;
use sozu_command_lib::{
    proto::command::{
        FilteredMetrics, QueryMetricsOptions, filtered_metrics::Inner,
        response_content::ContentType,
    },
    ready::Ready,
};
use sozu_proto::{
    Protocol, Token,
    clock::{self, GivenClock},
    metrics::METRICS,
    server::{SessionManager, TIMER},
    timer::{self, Timer},
    turn::{self, AfterRun, SessionQueue, SharedSession},
};

use sozu_runtime_moonpool::net::SimNetwork;

/// For the `sometimes_sites` of a harness.
pub const DROPPED: &str = "an event is dropped because its socket closed in the same turn";

/// Why the worker calls a session.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cause {
    /// Something happened on one of its connections.
    Event(Token, Ready),
    /// A deadline that it set elapsed.
    Timer(Token),
    /// It stopped with work left in the turn before.
    Resume,
    /// The worker is told to close it.
    Kill,
    /// The worker was told to stop once its sessions are done, and had been running for
    /// that long.
    Stop(Duration),
}

/// The counters and the gauges of the proxy that have one of these names, once they are
/// set.
///
/// A harness that reads all of them after every call spends most of its time on the
/// histograms.
pub fn metrics(names: &[&str]) -> BTreeMap<String, i64> {
    let options = QueryMetricsOptions {
        metric_names: names.iter().map(ToString::to_string).collect(),
        no_clusters: true,
        ..Default::default()
    };
    let content = METRICS.with_borrow_mut(|metrics| metrics.query(&options));
    let content = content.expect("a local metric").content_type;
    let Some(ContentType::WorkerMetrics(worker)) = content else {
        panic!("a worker answers with its metrics");
    };
    let value = |(name, metric): (String, FilteredMetrics)| match metric.inner {
        Some(Inner::Count(count)) => (name, count),
        Some(Inner::Gauge(value)) => (name, value as i64),
        other => panic!("{name} is {other:?}"),
    };
    worker.proxy.into_iter().map(value).collect()
}

/// The metrics of this name, or all of them: those of the proxy, of its clusters and of
/// their backends. A value that names a cluster or a backend is kept there only.
pub fn all_metrics(name: Option<&str>) -> Vec<(String, Inner)> {
    let options = QueryMetricsOptions {
        metric_names: name.map(str::to_owned).into_iter().collect(),
        ..Default::default()
    };
    let content = METRICS.with_borrow_mut(|metrics| metrics.query(&options));
    let content = content.expect("a local metric").content_type;
    let Some(ContentType::WorkerMetrics(worker)) = content else {
        panic!("a worker answers with its metrics");
    };
    let of_clusters = worker.clusters.into_values().flat_map(|cluster| {
        let backends = cluster.backends.into_iter();
        let of_backends = backends.flat_map(|backend| backend.metrics);
        cluster.cluster.into_iter().chain(of_backends)
    });
    let all = worker.proxy.into_iter().chain(of_clusters);
    all.filter_map(|(name, metric)| Some((name, metric.inner?)))
        .collect()
}

/// A counter or a gauge, over the proxy, its clusters and their backends.
pub fn sum_of(name: &str) -> i64 {
    let values = all_metrics(Some(name)).into_iter();
    let value = |(of, value): (String, Inner)| match value {
        _ if of != name => 0,
        Inner::Count(count) => count,
        Inner::Gauge(value) => value as i64,
        other => panic!("{name} is {other:?}"),
    };
    values.map(value).sum()
}

/// What a counter says of a cluster.
pub fn count_of(cluster: &str, counter: &str) -> i64 {
    let options = QueryMetricsOptions {
        cluster_ids: vec![cluster.to_owned()],
        metric_names: vec![counter.to_owned()],
        ..Default::default()
    };
    let content = METRICS.with_borrow_mut(|metrics| metrics.query(&options));
    let content = content.expect("a local metric").content_type;
    let Some(ContentType::WorkerMetrics(mut worker)) = content else {
        panic!("a worker answers with its metrics");
    };
    let metric = worker
        .clusters
        .get_mut(cluster)
        .and_then(|of_cluster| of_cluster.cluster.remove(counter))
        .and_then(|metric| metric.inner);
    match metric {
        None => 0,
        Some(Inner::Count(count)) => count,
        other => panic!("{counter} is {other:?}"),
    }
}

/// The worker of this thread: its sessions, its clock and its timers.
///
/// A harness drops it after everything that reads the clock.
pub struct EventLoop {
    pub sessions: Rc<RefCell<SessionManager>>,
    start: Instant,
    network: SimNetwork,
    yielded: RefCell<SessionQueue>,
    /// The next deadline, as of the end of the last turn.
    poll_at: Cell<Option<Instant>>,
    /// When the worker was told to stop, until its last session closed.
    stops_since: Cell<Option<Duration>>,
    clock: GivenClock,
}

impl EventLoop {
    /// A worker that starts now, with the sessions and the metrics of none before it.
    pub fn new(network: &SimNetwork) -> Rc<Self> {
        let sessions = SessionManager::new(Slab::with_capacity(100), 100, 0, 0, 0, 32, 64);
        EventLoop::with_sessions(network, sessions)
    }

    /// [`Self::new`], under the limits that `sessions` holds.
    pub fn with_sessions(network: &SimNetwork, sessions: Rc<RefCell<SessionManager>>) -> Rc<Self> {
        let start = Instant::now();
        let clock = GivenClock::new(start, SystemTime::UNIX_EPOCH);
        TIMER.set(timer::Builder::default().build_at(start));
        METRICS.with_borrow_mut(|metrics| metrics.clear_local());
        Rc::new(EventLoop {
            sessions,
            start,
            network: network.clone(),
            yielded: RefCell::default(),
            poll_at: Cell::default(),
            stops_since: Cell::default(),
            clock,
        })
    }

    /// How long the worker has been running.
    pub fn now(&self) -> Duration {
        clock::now() - self.start
    }

    /// The session that holds `token`.
    pub fn session(&self, token: Token) -> Option<SharedSession> {
        self.sessions.borrow().slab.get(token.0).cloned()
    }

    /// Count a session that was just accepted.
    pub fn opened(&self) {
        assert_eq!(
            self.stops_since(),
            None,
            "a worker that stops accepts nobody"
        );
        self.sessions.borrow_mut().incr();
        self.look_at_timers();
    }

    /// Tell the worker to stop once its sessions are done. The one that replaces it begins
    /// when the last of them closed.
    pub fn stop(&self) {
        if self.stops_since().is_none() && !self.client_sessions().is_empty() {
            self.stops_since.set(Some(self.now()));
        }
    }

    /// When the worker that is stopping was told to.
    pub fn stops_since(&self) -> Option<Duration> {
        self.stops_since.get()
    }

    /// The tokens of the sessions that a client opened: one for each connection.
    fn client_sessions(&self) -> Vec<Token> {
        let is_client = |session: &SharedSession| {
            let protocol = session.borrow().protocol();
            matches!(protocol, Protocol::HTTP | Protocol::HTTPS | Protocol::TCP)
        };
        let sessions = self.sessions.borrow();
        let clients = sessions.slab.iter().filter(|(_, held)| is_client(held));
        clients.map(|(key, _)| Token(key)).collect()
    }

    /// One turn: the events that wait, then the sessions that stopped with work left,
    /// then the deadlines that elapsed, then what a worker that stops asks its sessions.
    /// `serve` is given each session, for [`Self::call`]. The answer says whether the next
    /// turn may have more to do.
    pub fn turn(&self, mut serve: impl FnMut(Cause, &SharedSession)) -> bool {
        let events = self.network.epoll_wait();
        self.sessions.borrow_mut().slab.begin_turn();
        let yielded = self.yielded.take();
        let was_busy = !events.is_empty() || !yielded.is_empty();

        for (token, _) in &events {
            let session = self.session(*token);
            assert!(session.is_some(), "{token:?} is watched for no session");
        }
        for (token, ready) in events {
            // A socket that closes gives its token back, and the next one may take it.
            let is_dropped = !self.sessions.borrow().slab.was_polled(token);
            sometimes!(is_dropped, DROPPED);
            if !is_dropped {
                let session = self.session(token);
                let session = session.expect("the slab holds the sessions that it polled");
                serve(Cause::Event(token, ready), &session);
            }
        }

        for (_, session) in yielded.still_open(&self.sessions) {
            serve(Cause::Resume, &session);
        }

        if self.poll_at.get().is_some_and(|date| date <= clock::now()) {
            while let Some(token) = TIMER.with_borrow_mut(Timer::poll) {
                let session = self.session(token);
                let session = session.unwrap_or_else(|| panic!("a timer of {token:?} outlived it"));
                serve(Cause::Timer(token), &session);
            }
        }
        self.look_at_timers();
        if let Some(since) = self.stops_since() {
            self.ask_to_end(since, serve);
        }
        was_busy || !self.network.is_quiet()
    }

    /// `Worker::shut_down_sessions`, which asks a session once for each of its tokens.
    fn ask_to_end(&self, since: Duration, mut serve: impl FnMut(Cause, &SharedSession)) {
        for token in self.client_sessions() {
            // The answer for another token may have closed it.
            if let Some(session) = self.session(token) {
                serve(Cause::Stop(since), &session);
            }
        }
        if self.client_sessions().is_empty() {
            self.stops_since.set(None);
        }
    }

    fn look_at_timers(&self) {
        self.poll_at.set(TIMER.with_borrow(Timer::next_poll_date));
    }

    /// Call a session, and do what it wants then. The answer says whether it closed.
    pub fn call(&self, cause: Cause, session: &SharedSession) -> bool {
        let after = match cause {
            Cause::Event(token, ready) => {
                session.borrow_mut().update_readiness(token, ready);
                turn::run(session)
            }
            Cause::Timer(token) => turn::expire(session, token),
            Cause::Resume => turn::run(session),
            Cause::Kill => AfterRun::Close,
            Cause::Stop(since) => {
                let since = self.start + since;
                let verdict = session.borrow_mut().soft_stop_drain(since, clock::now());
                match verdict.closes() {
                    true => AfterRun::Close,
                    false => AfterRun::Wait,
                }
            }
        };
        self.settle(session, after)
    }

    /// `Worker::settle`.
    fn settle(&self, session: &SharedSession, after: AfterRun) -> bool {
        match after {
            AfterRun::Wait => false,
            AfterRun::Run => self.settle(session, turn::run(session)),
            AfterRun::Resume => {
                self.yielded.borrow_mut().push(session);
                false
            }
            AfterRun::Close => {
                let token = session.borrow().frontend_token();
                let left = turn::close(&self.sessions, &HashSet::from([token]));
                assert_eq!(left, 0, "tokens that the session of {token:?} did not free");
                true
            }
        }
    }

    /// How long the worker would wait for an event now, `at_most` that long.
    pub fn wait(&self, at_most: Duration) -> Duration {
        let work_left = !self.yielded.borrow().is_empty();
        turn::wait(
            clock::now(),
            self.poll_at.get(),
            Some(at_most),
            self.stops_since().is_some(),
            work_left,
        )
        .unwrap_or(at_most)
    }

    /// Let `time` pass.
    pub fn advance(&self, time: Duration) {
        self.clock.advance(time);
    }

    /// Let time pass before the next turn: most often until the worker wakes up by
    /// itself, sometimes less, or more because it was busy.
    pub fn sleep(&self, rng: &mut Rng) {
        let wait = self.wait(Duration::from_secs(60));
        let some = Duration::from_millis(rng.below(3_000));
        self.advance(match rng.below(4) {
            0 => some,
            1 => wait + some,
            _ => wait,
        });
    }

    /// Every session closed. None may have left a timer.
    pub fn check_timers(&self) {
        let far = clock::now() + Duration::from_secs(3_600);
        let left = TIMER.with_borrow_mut(|timer| timer.poll_at(far));
        assert_eq!(left, None, "a timer outlived every session");
    }
}
