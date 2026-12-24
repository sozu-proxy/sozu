//! The event loop of a worker, over the network of [`crate::net`].
//!
//! `Server::run` (`crates/lib/src/server.rs`) does more: it takes orders, accepts
//! connections and probes backends. What decides there whether a session sleeps with
//! work to do is in [`sozu_lib::turn`], and this loop takes the same steps in the same
//! order.

use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

use moonpool_walk::{Rng, sometimes};
use slab::Slab;
use sozu_command_lib::ready::Ready;
use sozu_lib::{
    Token,
    clock::{self, GivenClock},
    metrics::METRICS,
    server::{SessionManager, TIMER},
    timer::{self, Timer},
    turn::{self, AfterRun, SessionQueue, SharedSession},
};

use crate::net::SimNetwork;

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
    clock: GivenClock,
}

impl EventLoop {
    /// A worker that starts now, with the sessions and the metrics of none before it.
    pub fn new(network: &SimNetwork) -> Rc<Self> {
        let start = Instant::now();
        let clock = GivenClock::new(start, SystemTime::UNIX_EPOCH);
        TIMER.set(timer::Builder::default().build_at(start));
        METRICS.with_borrow_mut(|metrics| metrics.clear_local());
        Rc::new(EventLoop {
            sessions: SessionManager::new(Slab::with_capacity(100), 100, 0, 0, 0, 32, 64),
            start,
            network: network.clone(),
            yielded: RefCell::default(),
            poll_at: Cell::default(),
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
        self.sessions.borrow_mut().incr();
        self.look_at_timers();
    }

    /// One turn: the events that wait, then the sessions that stopped with work left,
    /// then the deadlines that elapsed. `serve` is given each session, for
    /// [`Self::call`]. The answer says whether there was more than deadlines.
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
        was_busy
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
        };
        self.settle(session, after)
    }

    /// `Server::settle`.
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

    /// Let time pass before the next turn: most often until the worker wakes up by
    /// itself, sometimes less, or more because it was busy.
    pub fn sleep(&self, rng: &mut Rng) {
        let work_left = !self.yielded.borrow().is_empty();
        let at_most = Duration::from_secs(60);
        let wait = turn::wait(
            clock::now(),
            self.poll_at.get(),
            Some(at_most),
            false,
            work_left,
        );
        let wait = wait.unwrap_or(at_most);
        let some = Duration::from_millis(rng.below(3_000));
        self.clock.advance(match rng.below(4) {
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
