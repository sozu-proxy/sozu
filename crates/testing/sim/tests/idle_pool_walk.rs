//! A random walk ([`moonpool_walk`]) over [`IdlePool`], the backend connections of
//! a worker that no session holds (sozu-proxy/sozu#124), against a model of it:
//! the list of these connections, in the order they came back.
//!
//! # What must hold
//!
//! 1. A connection is in the pool or outside of it, never in both, and comes out
//!    as it went in.
//! 2. A request gets the connection to its own backend that came back last. A
//!    backend that was removed and added again under its name is another one.
//! 3. The connection that is closed to make room is the one that came back
//!    first, in the whole pool or for its backend.
//! 4. A connection leaves once its time is over, [`PRECISION`] later at most, and not
//!    before. The pool looks at all of them once in that time at most, and never asks to
//!    be woken up later than it has to.
//! 5. After every move, the counts of the pool are exact, and an empty pool holds
//!    nothing of a backend.
//!
//! # How it is driven
//!
//! As a worker does it. A session dials a backend, gives the connection back when
//! its exchange is over, or closes it. A request takes one of the pool, a backend
//! closes one, and one is closed for the cap of its backend or for the room it
//! takes. Backends are removed with all of theirs. A token is that of the slab of
//! the worker: the smallest free one. Two listeners keep a connection for two
//! different times, so the first one back is not always the first one to expire.
//!
//! A connection that another session could not use is not drawn: giving one to the
//! pool is a bug, which a debug build says at once. The unit tests of
//! `crates/proto/src/protocol/mux/idle_pool.rs` hold what a release build does.

use std::{
    cell::RefCell,
    convert::Infallible,
    net::SocketAddr,
    rc::Rc,
    time::{Duration, Instant},
};

use moonpool_walk::{Cx, Model, Phase, Walk, sometimes};
use sozu_proto::{
    Token,
    backends::Backend,
    protocol::mux::idle_pool::{BackendKey, IdlePool, PRECISION, Reusable},
};
use sozu_sim::Campaign;

/// `SOZU_IDLE_POOL_SIM_SEED`, `SOZU_IDLE_POOL_SIM_SEEDS` and
/// `SOZU_IDLE_POOL_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "IDLE_POOL",
    seeds: 256,
    steps: 600,
};

const LAST_OF_MANY: &str = "a request takes the last of several connections";
const NONE_LEFT: &str = "a backend has none left, and another one has";
const FROM_BETWEEN: &str = "a connection leaves from between two others";
const FIRST_OF_ANOTHER: &str = "the first of a backend is not the first of all";
const NOT_IN_ORDER: &str = "a connection expires before one that was there first";
const TOGETHER: &str = "several connections expire at once";
const FOR_NOTHING: &str = "the pool wakes up for a connection that left";
const SAME_NAME: &str = "a backend comes back under its name, without a connection";
const SAME_TOKEN: &str = "a token comes back with another connection";
const ANSWERED: &str = "a connection comes out after it was served at rest";
const LATE: &str = "a connection waits for the next look at all of them";

/// How many connections the worker can have, in the pool and outside of it.
const LARGEST: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// Dial a backend. A session has the connection.
    Dial,
    /// A session gives its connection back.
    Return,
    /// A request takes a connection to its backend.
    Request,
    /// A session closes its connection.
    Close,
    /// A backend closes a connection, at rest or not.
    HangUp,
    /// Serve a connection where it is, as for a PING of HTTP/2.
    Serve,
    /// Close the first connection of a backend, which is at its cap.
    MakeRoomAtBackend,
    /// Close the first connection of all.
    MakeRoom,
    /// Remove a backend, and add it again under its name.
    Replace,
    /// Close all that is at rest, as a worker that stops.
    Empty,
    /// Work without a look at the time.
    Work,
    /// Close what has expired by now.
    Expire,
    /// Sleep until the pool asks to be woken up, and close what has expired.
    Sleep,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    /// How many backends, and how long each listener keeps a connection.
    Worker {
        backends: usize,
        timeouts: [Duration; 2],
    },
    Backend(usize),
    /// This connection left the pool, or none did.
    Left(Option<usize>),
    /// A session returns this connection, which would expire then.
    Back {
        token: usize,
        expires: Duration,
    },
    Closed(usize),
    Expired(Vec<usize>),
    Now(Duration),
}

/// What the pool holds. Its number is that of no other connection of the seed.
#[derive(Debug)]
struct Connection {
    number: usize,
    /// How many times it was served at rest.
    served: usize,
    /// As the worker has it: the key of the pool is the address of this backend.
    backend: Rc<RefCell<Backend>>,
}

impl Reusable for Connection {
    fn is_reusable(&self) -> bool {
        true
    }
}

/// A connection that a session has.
#[derive(Debug)]
struct Held {
    token: usize,
    connection: Connection,
}

/// A connection at rest, as the model knows it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct AtRest {
    token: usize,
    number: usize,
    served: usize,
    backend: BackendKey,
    /// Since the start of the seed.
    expires: Duration,
}

struct Worker {
    pool: IdlePool<Connection>,
    start: Instant,
    now: Duration,
    timeouts: [Duration; 2],
    backends: Vec<Rc<RefCell<Backend>>>,
    /// The connections of the sessions.
    held: Vec<Held>,
    /// The model: the connections at rest, in the order they came back.
    at_rest: Vec<AtRest>,
    /// When the pool may look at all of them again.
    next_look: Option<Duration>,
    /// The number of the last connection of each token.
    numbers: [usize; LARGEST],
    dialed: usize,
}

fn new_backend(name: usize) -> Rc<RefCell<Backend>> {
    let address = SocketAddr::from(([10, 0, 0, 1], 80));
    let backend = Backend::new(&format!("backend-{name}"), address, None, None, None);
    Rc::new(RefCell::new(backend))
}

impl Worker {
    fn any_backend(&self, cx: &mut Cx<'_, Self>) -> (usize, BackendKey) {
        let name = cx.rng().index(self.backends.len()).expect("not empty");
        cx.record(Event::Backend(name));
        (name, BackendKey::of(&self.backends[name]))
    }

    fn dial(&mut self, name: usize) {
        let is_taken = |token: &usize| {
            let mut held = self.held.iter().map(|held| held.token);
            let mut at_rest = self.at_rest.iter().map(|at_rest| at_rest.token);
            held.any(|other| other == *token) || at_rest.any(|other| other == *token)
        };
        let Some(token) = (0..LARGEST).find(|token| !is_taken(token)) else {
            return;
        };
        self.dialed += 1;
        sometimes!(self.numbers[token] > 0, SAME_TOKEN);
        self.numbers[token] = self.dialed;
        let connection = Connection {
            number: self.dialed,
            served: 0,
            backend: Rc::clone(&self.backends[name]),
        };
        self.held.push(Held { token, connection });
    }

    fn give_back(&mut self, cx: &mut Cx<'_, Self>) {
        let Some(index) = cx.rng().index(self.held.len()) else {
            return;
        };
        let Held { token, connection } = self.held.swap_remove(index);
        let timeout = *cx.rng().pick(&self.timeouts).expect("not empty");
        let at_rest = AtRest {
            token,
            number: connection.number,
            served: connection.served,
            backend: BackendKey::of(&connection.backend),
            expires: self.now + timeout,
        };
        cx.record(Event::Back {
            token,
            expires: at_rest.expires,
        });
        let expires = self.start + at_rest.expires;
        let kept = self
            .pool
            .check_in(at_rest.backend, Token(token), expires, connection);
        assert!(kept.is_ok(), "connection {token} is refused");
        self.at_rest.push(at_rest);
    }

    /// The pool gave `taken`, where the model has the connection of `index`.
    fn left(
        &mut self,
        index: Option<usize>,
        taken: Option<(Token, Connection)>,
        cx: &mut Cx<'_, Self>,
    ) -> Option<Held> {
        cx.record(Event::Left(taken.as_ref().map(|(token, _)| token.0)));
        if let Some(index) = index {
            let is_same = |other: &AtRest| other.backend == self.at_rest[index].backend;
            let (before, after) = (&self.at_rest[..index], &self.at_rest[index + 1..]);
            let is_between = before.iter().any(is_same) && after.iter().any(is_same);
            sometimes!(is_between, FROM_BETWEEN);
        }
        let expected = index.map(|index| self.at_rest.remove(index));
        let found = taken.as_ref().map(|(token, connection)| AtRest {
            token: token.0,
            number: connection.number,
            served: connection.served,
            backend: BackendKey::of(&connection.backend),
            // The pool gives no deadline back.
            expires: expected.map_or(Duration::MAX, |expected| expected.expires),
        });
        assert_eq!(found, expected, "the connection that leaves the pool");
        sometimes!(
            expected.is_some_and(|expected| expected.served > 0),
            ANSWERED
        );
        taken.map(|(token, connection)| Held {
            token: token.0,
            connection,
        })
    }

    /// Where the model has the first connection to `backend`.
    fn first_of(&self, backend: BackendKey) -> Option<usize> {
        let mut at_rest = self.at_rest.iter();
        at_rest.position(|at_rest| at_rest.backend == backend)
    }

    fn request(&mut self, cx: &mut Cx<'_, Self>) {
        let (_, backend) = self.any_backend(cx);
        let mut at_rest = self.at_rest.iter();
        let last = at_rest.rposition(|at_rest| at_rest.backend == backend);
        let is_last_of_many = last.is_some() && last != self.first_of(backend);
        sometimes!(is_last_of_many, LAST_OF_MANY);
        sometimes!(last.is_none() && !self.at_rest.is_empty(), NONE_LEFT);
        let taken = self.pool.check_out(backend);
        let held = self.left(last, taken, cx);
        self.held.extend(held);
    }

    /// Any token, of a connection that is at rest most of the time.
    fn any_token(&self, cx: &mut Cx<'_, Self>) -> (usize, Option<usize>) {
        let token = match cx.rng().pick(&self.at_rest) {
            Some(at_rest) if cx.rng().chance(3, 4) => at_rest.token,
            _ => cx.rng().index(LARGEST).expect("not empty"),
        };
        let mut at_rest = self.at_rest.iter();
        (token, at_rest.position(|at_rest| at_rest.token == token))
    }

    fn hang_up(&mut self, cx: &mut Cx<'_, Self>) {
        let (token, index) = self.any_token(cx);
        let taken = self.pool.take(Token(token));
        let taken = taken.map(|connection| (Token(token), connection));
        drop(self.left(index, taken, cx));
        self.held.retain(|held| held.token != token);
        cx.record(Event::Closed(token));
    }

    fn serve(&mut self, cx: &mut Cx<'_, Self>) {
        let (token, index) = self.any_token(cx);
        let connection = self.pool.get_mut(Token(token));
        let expected = index.map(|index| self.at_rest[index].number);
        let found = connection.as_ref().map(|connection| connection.number);
        assert_eq!(found, expected, "the connection of token {token}");
        if let (Some(connection), Some(index)) = (connection, index) {
            connection.served += 1;
            self.at_rest[index].served += 1;
        }
    }

    fn make_room(&mut self, backend: BackendKey, cx: &mut Cx<'_, Self>) -> bool {
        let first = self.first_of(backend);
        sometimes!(first.is_some_and(|first| first > 0), FIRST_OF_ANOTHER);
        let taken = self.pool.evict_oldest_of(backend);
        self.left(first, taken, cx).is_some()
    }

    fn replace(&mut self, cx: &mut Cx<'_, Self>) {
        let (name, backend) = self.any_backend(cx);
        let had_some = self.make_room(backend, cx);
        while self.make_room(backend, cx) {}
        self.backends[name] = new_backend(name);
        let is_found = self.pool.check_out(BackendKey::of(&self.backends[name]));
        assert!(
            is_found.is_none(),
            "a new backend has the connection of an old one"
        );
        sometimes!(had_some, SAME_NAME);
        // The sessions keep the connections that they have, to the old backend.
        // They close them: `Worker` gives none of a removed backend to the pool.
        self.held
            .retain(|held| BackendKey::of(&held.connection.backend) != backend);
    }

    fn expire(&mut self, cx: &mut Cx<'_, Self>) {
        let now = self.now;
        // One that left since may be the reason.
        let looks = (self.pool.next_deadline()).is_some_and(|at| at <= self.start + now);
        let is_over = |at_rest: &AtRest| looks && at_rest.expires <= now;
        let expected: Vec<usize> = self
            .at_rest
            .iter()
            .filter(|at_rest| is_over(at_rest))
            .map(|at_rest| at_rest.number)
            .collect();
        let mut expired = Vec::new();
        self.pool.expire(self.start + now, &mut expired);
        let found: Vec<usize> = expired.iter().map(|(_, other)| other.number).collect();
        assert_eq!(found, expected, "the connections that expire at {now:?}");
        let tokens = expired.iter().map(|(token, _)| token.0).collect();
        cx.record(Event::Expired(tokens));

        sometimes!(expected.len() > 1, TOGETHER);
        let first_over = self.at_rest.iter().position(is_over);
        sometimes!(first_over.is_some_and(|first| first > 0), NOT_IN_ORDER);
        self.at_rest.retain(|at_rest| !is_over(at_rest));
        if looks {
            let before = self.next_look.replace(now + PRECISION);
            assert!(before.is_none_or(|next| next <= now), "two looks in a row");
            assert_eq!(self.pool.next_deadline(), self.first_deadline());
        }
        let is_late = |at_rest: &AtRest| at_rest.expires <= now;
        sometimes!(self.at_rest.iter().any(is_late), LATE);
        let is_forgotten = |at_rest: &AtRest| at_rest.expires + PRECISION <= now;
        let forgotten = self.at_rest.iter().find(|at_rest| is_forgotten(at_rest));
        assert!(forgotten.is_none(), "{forgotten:?} stays at rest");
    }

    /// When a connection has to leave next: once its time is over, and not before the next
    /// look at all of them.
    fn first_deadline(&self) -> Option<Instant> {
        let deadlines = self.at_rest.iter().map(|at_rest| at_rest.expires);
        let first = deadlines.min()?;
        let first = self.next_look.map_or(first, |look| first.max(look));
        Some(self.start + first)
    }

    fn pass(&mut self, time: Duration, cx: &mut Cx<'_, Self>) {
        self.now += time;
        cx.record(Event::Now(self.now));
    }

    fn sleep(&mut self, cx: &mut Cx<'_, Self>) {
        let Some(deadline) = self.pool.next_deadline() else {
            return;
        };
        let is_early = self.first_deadline().is_some_and(|first| deadline < first);
        let time = deadline.saturating_duration_since(self.start + self.now);
        sometimes!(is_early && !time.is_zero(), FOR_NOTHING);
        self.pass(time, cx);
        self.expire(cx);
    }
}

impl Model for Worker {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        let backends = 1 + rng.index(6).expect("not empty");
        let mut timeout = || Duration::from_millis(1 + rng.below(1_000));
        let timeouts = [timeout(), timeout()];
        cx.record(Event::Worker { backends, timeouts });
        Worker {
            pool: IdlePool::new(),
            start: Instant::now(),
            now: Duration::ZERO,
            timeouts,
            backends: (0..backends).map(new_backend).collect(),
            held: Vec::new(),
            at_rest: Vec::new(),
            next_look: None,
            numbers: [0; LARGEST],
            dialed: 0,
        }
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Dial,
            Action::Return,
            Action::Request,
            Action::Close,
            Action::HangUp,
            Action::Serve,
            Action::MakeRoomAtBackend,
            Action::MakeRoom,
            Action::Replace,
            Action::Empty,
            Action::Work,
            Action::Expire,
            Action::Sleep,
        ]
    }

    fn weight(action: Action, phase: Phase) -> u32 {
        match (action, phase) {
            (Action::Sleep, _) => 3,
            // Nothing new in the tail: all that is at rest must expire.
            (_, Phase::Quiet | Phase::Settle) => 0,
            (Action::Return, _) => 40,
            (Action::Dial | Action::Request, _) => 25,
            (Action::Work, _) => 10,
            (Action::HangUp | Action::Serve | Action::Expire, _) => 5,
            (Action::Close | Action::MakeRoomAtBackend | Action::MakeRoom, _) => 3,
            (Action::Replace, _) => 2,
            (Action::Empty, _) => 1,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        match action {
            Action::Dial => {
                let (name, _) = self.any_backend(cx);
                self.dial(name);
            }
            Action::Return => self.give_back(cx),
            Action::Request => self.request(cx),
            Action::Close => {
                if let Some(index) = cx.rng().index(self.held.len()) {
                    let closed = self.held.swap_remove(index);
                    cx.record(Event::Closed(closed.token));
                }
            }
            Action::HangUp => self.hang_up(cx),
            Action::Serve => self.serve(cx),
            Action::MakeRoomAtBackend => {
                let (_, backend) = self.any_backend(cx);
                self.make_room(backend, cx);
            }
            Action::MakeRoom => {
                let first = (!self.at_rest.is_empty()).then_some(0);
                let taken = self.pool.evict_oldest();
                self.left(first, taken, cx);
            }
            Action::Replace => self.replace(cx),
            Action::Empty => {
                while !self.at_rest.is_empty() {
                    let taken = self.pool.evict_oldest();
                    self.left(Some(0), taken, cx);
                }
                assert!(self.pool.evict_oldest().is_none(), "one more is at rest");
            }
            Action::Work => {
                let time = Duration::from_millis(cx.rng().below(200));
                self.pass(time, cx);
            }
            Action::Expire => self.expire(cx),
            Action::Sleep => self.sleep(cx),
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    fn check(&mut self) {
        assert_eq!(self.pool.len(), self.at_rest.len(), "connections at rest");
        assert_eq!(self.pool.is_empty(), self.at_rest.is_empty());
        let listed = self.pool.iter().map(|(token, _)| token);
        let expected = self.at_rest.iter().map(|at_rest| Token(at_rest.token));
        assert!(listed.eq(expected), "they are listed as they came back");
        for (name, backend) in self.backends.iter().enumerate() {
            let key = BackendKey::of(backend);
            let is_there = |at_rest: &&AtRest| at_rest.backend == key;
            let expected = self.at_rest.iter().filter(is_there).count();
            assert_eq!(self.pool.len_of(key), expected, "at rest for {name}");
            let oldest = self.pool.oldest_of(key).map(|connection| connection.number);
            let first = self.at_rest.iter().find(is_there);
            assert_eq!(oldest, first.map(|at_rest| at_rest.number), "for {name}");
            let is_held = |held: &&Held| BackendKey::of(&held.connection.backend) == key;
            let held = self.held.iter().filter(is_held).count();
            assert_eq!(
                Rc::strong_count(backend),
                1 + expected + held,
                "a connection to {name} is lost, or lives twice"
            );
        }
        match (self.pool.next_deadline(), self.first_deadline()) {
            (None, None) => {}
            (Some(deadline), Some(first)) => {
                assert!(deadline <= first, "the pool would wake up too late");
            }
            (deadline, first) => panic!("woken up at {deadline:?}, and {first:?} is due"),
        }
    }

    fn converged(&self) -> Result<(), String> {
        if self.at_rest.is_empty() {
            return Ok(());
        }
        Err(format!("{} connections never expire", self.at_rest.len()))
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            LAST_OF_MANY,
            NONE_LEFT,
            FROM_BETWEEN,
            FIRST_OF_ANOTHER,
            NOT_IN_ORDER,
            TOGETHER,
            FOR_NOTHING,
            SAME_NAME,
            SAME_TOKEN,
            ANSWERED,
            LATE,
        ]
    }

    fn describe(&self) -> String {
        format!(
            "at {:?}, {} backends, next deadline {:?}\nat rest: {:#?}",
            self.now,
            self.backends.len(),
            self.pool
                .next_deadline()
                .map(|deadline| deadline.saturating_duration_since(self.start)),
            self.at_rest
        )
    }
}

fn walk() -> Walk<Worker> {
    // No message and nothing to crash: every step is one of the actions. A
    // settle round reaches a deadline, that of a connection or of one that left.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        .settle_rounds(u64::try_from(LARGEST + 1).expect("a small pool"))
}

#[test]
fn idle_pool_walk_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn idle_pool_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
