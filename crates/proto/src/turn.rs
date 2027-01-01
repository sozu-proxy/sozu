//! What a worker does with its sessions between two waits for events.
//!
//! `Server::run` (`crates/proto/src/server.rs`) waits on its sockets, gives each
//! event to the session it belongs to, runs again the sessions that have work
//! left, and fires the deadlines that elapsed. The steps that decide whether a
//! session sleeps with work to do, runs for nothing or outlives its end are here,
//! apart from the sockets and the command channel of the worker: a simulated
//! worker takes the same ones.

use std::{
    cell::RefCell,
    collections::{HashSet, VecDeque},
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use crate::{ProxySession, Token, server::SessionManager};

/// A session as the worker holds it. The slab has one handle under each token
/// of the session: the one of its frontend, and one for each of its backends.
pub type SharedSession = Rc<RefCell<dyn ProxySession>>;

/// What a session wants of the worker once it ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum AfterRun {
    /// Nothing, until its next event or its next deadline.
    Wait,
    /// To run at once: its deadline left work that only `ready` can do.
    Run,
    /// To run again after the next poll: it stopped with work left that no event
    /// will announce ([`ProxySession::yielded`]).
    Resume,
    /// To be closed.
    Close,
}

/// What a worker wants of its event loop once it served what happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum AfterTurn {
    /// To wait for the next event.
    Wait,
    /// To leave: a stop is over, or the main process can no longer reach this worker.
    Stop,
}

/// Run a session on the readiness it has.
pub fn run(session: &SharedSession) -> AfterRun {
    if session.borrow_mut().ready(session.clone()) {
        return AfterRun::Close;
    }
    match session.borrow_mut().yielded() {
        true => AfterRun::Resume,
        false => AfterRun::Wait,
    }
}

/// Tell a session that the deadline it set under `token` elapsed.
pub fn expire(session: &SharedSession, token: Token) -> AfterRun {
    if session.borrow_mut().timeout(token) {
        return AfterRun::Close;
    }
    // No socket event will come to trigger what the timeout left to `ready`: a
    // backend whose connect timed out must be counted as failed and its requests
    // sent to another backend (sozu-proxy/sozu#1800), and a tunnel that begins there
    // relays what both peers already said.
    match session.borrow().needs_ready_pass() {
        true => AfterRun::Run,
        false => AfterRun::Wait,
    }
}

/// How many events a worker takes from its runtime at once. When it is given that
/// many, there may be more that it was not told of. A runtime that has more keeps them
/// for the next waits, and those that came first go first.
pub const EVENTS_PER_TURN: usize = 1024;

/// How long a worker goes on hearing its sockets past a deadline, when it never comes to
/// the end of them, before it judges anyway. It is there well before that unless its turns
/// are long, and whoever makes them so must not keep a silent peer for ever.
const HEARS_AT_MOST: Duration = Duration::from_secs(1);

/// How much of [`HEARS_AT_MOST`] one turn takes, with what precedes it since the turn
/// before. A worker that is held up while it hears
/// its sockets still has what they sent to read, and the time of that turn is no sign
/// that they never stop.
///
/// So a deadline is judged less than a second and a half after the turn it elapsed in has
/// served its events, plus what two of the turns that follow last beyond this.
const TURN_COUNTS_AT_MOST: Duration = Duration::from_millis(500);

/// Up to when a worker has heard its peers: what they sent by then was given to
/// their sessions.
///
/// It is not the present when the worker is held up, because it has no CPU or a turn
/// is long: what a peer sent before its deadline then waits in the socket, and the
/// worker must read it before it judges that peer. So a deadline is compared with this
/// date, and not with the clock.
///
/// The events of a socket are one event at most in a wait, and those that came first go
/// first. A worker that is not given them all has therefore heard every peer as of a wait
/// once it was given as many events, from that wait on, as it had sockets then. A socket
/// that says more meanwhile goes behind the others, and does not bring that end closer;
/// one that says nothing does not put it off, since each of these waits is full. (Where
/// the kernel reports reading and writing apart, as kqueue does, a socket can have two
/// events in a wait, and that end can come too early.)
#[derive(Debug, Default)]
pub struct Heard {
    /// When the worker last asked for events, until it gets them.
    asked_at: Option<Instant>,
    until: Option<Instant>,
    /// The waits since the worker last had all the events, that it was not given as many
    /// events since as it had sockets. The oldest one first.
    unheard: VecDeque<FullWait>,
    /// The events of these waits, and the time that their turns count for.
    given: usize,
    spent: Duration,
    /// When the last turn had served its events.
    served_at: Option<Instant>,
}

/// A wait that gave as many events as one can, so that others may be left.
#[derive(Debug)]
struct FullWait {
    asked_at: Instant,
    /// The values of [`Heard::given`] and [`Heard::spent`] that end it. One is enough.
    given: usize,
    spent: Duration,
}

impl Heard {
    /// All that was sent by this date was heard.
    pub(crate) fn as_of(date: Instant) -> Self {
        Heard {
            until: Some(date),
            ..Heard::default()
        }
    }

    /// The worker is about to wait for events.
    pub fn ask(&mut self, now: Instant) {
        self.asked_at = Some(now);
    }

    /// The last answer of [`Heard::serve`].
    pub(crate) fn until(&self) -> Option<Instant> {
        self.until
    }

    /// Whether it was not told of all the events when it last was served.
    pub(crate) fn is_behind(&self) -> bool {
        !self.unheard.is_empty()
    }

    /// The date up to which it has heard its peers, once a turn that began at `began`,
    /// with that many `sockets`, has served its `events` at `now`. `None` until it has
    /// heard them all once. `usize::MAX` sockets are heard once they give fewer events,
    /// or have taken their time.
    pub fn serve(
        &mut self,
        began: Instant,
        now: Instant,
        events: usize,
        sockets: usize,
    ) -> Option<Instant> {
        // A turn that waited for nothing asks when it begins.
        let asked_at = self.asked_at.take().unwrap_or(began);
        if events < EVENTS_PER_TURN {
            *self = Heard {
                served_at: Some(now),
                ..Heard::as_of(asked_at)
            };
            return self.until;
        }
        self.unheard.push_back(FullWait {
            asked_at,
            given: self.given.saturating_add(sockets),
            spent: self.spent + HEARS_AT_MOST,
        });
        // All the time since the turn before counts: a worker that judges first would have
        // judged then. If this one slept, it had heard all there was when it asked.
        let since = self.served_at.replace(now).unwrap_or(asked_at);
        self.given += events;
        self.spent += now
            .saturating_duration_since(since)
            .min(TURN_COUNTS_AT_MOST);
        let is_over = |wait: &FullWait| wait.given <= self.given || wait.spent <= self.spent;
        if let Some(last) = self.unheard.iter().rposition(is_over) {
            self.until = self
                .unheard
                .drain(..=last)
                .next_back()
                .map(|wait| wait.asked_at);
        }
        self.until
    }
}

/// How long a worker waits for events: until `next_deadline`, and `at_most` that
/// long. `None` waits for an event, however long it takes.
///
/// A deadline that passed since the timers were looked at ends the wait at once: the
/// worker hears its peers first ([`Heard`]), then judges it. The turn that follows reads
/// the next deadline, so the worker does not spin.
///
/// A worker that is `closing` sessions asks them again at every tick, because
/// nothing else wakes it when their work in flight ends. One that has `work_left`
/// polls without waiting: no event will announce that work, and the sockets still
/// get their turn before it.
pub fn wait(
    now: Instant,
    next_deadline: Option<Instant>,
    at_most: Option<Duration>,
    closing: bool,
    work_left: bool,
) -> Option<Duration> {
    if work_left {
        return Some(Duration::ZERO);
    }
    let deadline = next_deadline.map(|deadline| deadline.saturating_duration_since(now));
    let tick = closing.then_some(CLOSING_TICK);
    [deadline, at_most, tick].into_iter().flatten().min()
}

/// How often a worker asks the sessions it was ordered to close whether they are
/// done.
const CLOSING_TICK: Duration = Duration::from_millis(100);

/// Sessions that the worker comes back to on a later turn.
///
/// A session can close before that, and its slab key go to another one. The queue
/// holds each by its frontend token and a `Weak`, and gives back only those that
/// the slab still holds under that token.
#[derive(Default)]
pub struct SessionQueue(Vec<(Token, Weak<RefCell<dyn ProxySession>>)>);

impl SessionQueue {
    /// Queue `session`, once.
    pub fn push(&mut self, session: &SharedSession) {
        let token = session.borrow().frontend_token();
        let queued = self.0.iter().any(|(held, weak)| {
            *held == token && weak.upgrade().is_some_and(|q| Rc::ptr_eq(&q, session))
        });
        if !queued {
            self.0.push((token, Rc::downgrade(session)));
        }
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The frontend token that each session had when it was queued.
    pub fn tokens(&self) -> impl Iterator<Item = Token> + '_ {
        self.0.iter().map(|(token, _)| *token)
    }

    /// The sessions that did not close since they were queued, in order, with
    /// their frontend tokens. Each is looked up when the iterator reaches it: what
    /// happened to the ones before may have closed it.
    pub fn still_open(
        self,
        sessions: &RefCell<SessionManager>,
    ) -> impl Iterator<Item = (Token, SharedSession)> + '_ {
        self.0
            .into_iter()
            .filter_map(|(token, weak)| Some((token, open(sessions, token, &weak)?)))
    }

    /// Ask about each session that did not close since it was queued, in order,
    /// and keep it if the answer is `true`.
    pub fn retain_open(
        &mut self,
        sessions: &RefCell<SessionManager>,
        mut keep: impl FnMut(Token, &SharedSession) -> bool,
    ) {
        self.0.retain(|(token, weak)| {
            open(sessions, *token, weak).is_some_and(|session| keep(*token, &session))
        });
    }
}

/// The session queued under `token`, unless it closed since: its key is then free,
/// or belongs to another one.
fn open(
    sessions: &RefCell<SessionManager>,
    token: Token,
    queued: &Weak<RefCell<dyn ProxySession>>,
) -> Option<SharedSession> {
    let queued = queued.upgrade()?;
    let still_there = sessions
        .borrow()
        .slab
        .get(token.0)
        .is_some_and(|current| Rc::ptr_eq(current, &queued));
    still_there.then_some(queued)
}

/// Close the sessions whose frontends have these `tokens`, and count the entries
/// that the slab still had for them afterwards. There should be none.
pub fn close(sessions: &RefCell<SessionManager>, tokens: &HashSet<Token>) -> usize {
    if tokens.is_empty() {
        return 0;
    }

    // Close the sessions associated with the tokens, in the order of their slots. A set
    // has another order in each process, and it would decide which client is told first,
    // and which slots the next sessions get.
    let mut in_order: Vec<Token> = tokens.iter().copied().collect();
    in_order.sort_unstable();
    for token in in_order {
        if sessions.borrow().slab.contains(token.0) {
            let slab_before = sessions.borrow().slab.len();
            let session = { sessions.borrow_mut().slab.remove(token.0) };
            session.borrow_mut().close();
            sessions.borrow_mut().decr();
            // The removed token is truly gone afterwards. The slab may shrink
            // by MORE than one: `close()` also frees the session's backend
            // slab slot(s) (the multi-token pattern), so assert it shrank by
            // at least the frontend slot we just removed, not exactly one.
            debug_assert!(
                !sessions.borrow().slab.contains(token.0),
                "removed token must be absent from the slab"
            );
            debug_assert!(
                sessions.borrow().slab.len() < slab_before,
                "removing a present session must free at least its own slab slot"
            );
        }
    }

    // find the entries of closed sessions in the session manager (they should not be there)
    let mut dangling_entries = Vec::new();
    for (entry_key, session) in sessions.borrow().slab.iter() {
        if tokens.contains(&session.borrow().frontend_token()) {
            dangling_entries.push(entry_key);
        }
    }

    // remove these from the session manager
    let mut dangling_entries_count = 0;
    for entry_key in dangling_entries {
        let mut sessions = sessions.borrow_mut();
        if sessions.slab.contains(entry_key) {
            sessions.slab.remove(entry_key);
            dangling_entries_count += 1;
        }
    }
    // Postcondition: no surviving slab entry still references any of the
    // closed frontend tokens — both the direct remove and the dangling
    // sweep together leave the slab clean of these sessions.
    debug_assert!(
        !sessions
            .borrow()
            .slab
            .iter()
            .any(|(_, session)| tokens.contains(&session.borrow().frontend_token())),
        "no slab entry may reference a closed frontend token after teardown"
    );
    dangling_entries_count
}

#[cfg(test)]
mod tests {
    use super::*;

    /// To SEE THIS RED: take the `max` of the three in `wait`, or leave one out.
    #[test]
    fn a_worker_waits_for_what_comes_first() {
        let now = Instant::now();
        let ms = Duration::from_millis;
        let deadline = |millis| Some(now + ms(millis));
        let second = Some(ms(1000));

        assert_eq!(wait(now, None, None, false, false), None);
        assert_eq!(wait(now, None, second, false, false), second);
        assert_eq!(wait(now, deadline(300), None, false, false), Some(ms(300)));
        assert_eq!(
            wait(now, deadline(300), second, false, false),
            Some(ms(300))
        );
        assert_eq!(wait(now, deadline(3000), second, false, false), second);

        // A deadline that is due does not wait for the next event.
        let later = now + ms(300);
        assert_eq!(
            wait(later, deadline(300), second, false, false),
            Some(Duration::ZERO)
        );
        assert_eq!(
            wait(later, deadline(299), None, false, false),
            Some(Duration::ZERO)
        );

        // It asks the sessions that it closes again at every tick.
        assert_eq!(wait(now, None, None, true, false), Some(CLOSING_TICK));
        assert_eq!(
            wait(now, deadline(300), second, true, false),
            Some(CLOSING_TICK)
        );
        assert_eq!(wait(now, deadline(30), second, true, false), Some(ms(30)));

        // Nor does it sleep on a deadline that elapsed.
        let elapsed = now.checked_sub(ms(300));
        assert_eq!(
            wait(now, elapsed, second, false, false),
            Some(Duration::ZERO)
        );

        // It never sleeps on work left.
        assert_eq!(
            wait(now, deadline(300), second, true, true),
            Some(Duration::ZERO)
        );
    }

    /// A worker has heard what was sent before it asked for events, once it was given
    /// all of them, or one for each of its sockets.
    ///
    /// To SEE THIS RED: answer the date of the turn in `serve`, or leave the count of the
    /// events or that of the sockets out of it, or look at the oldest wait only.
    #[test]
    fn a_worker_has_heard_what_came_before_it_asked_for_events() {
        const ALL: usize = EVENTS_PER_TURN;
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let mut heard = Heard::default();
        // The worker asks at one date and gets the events at another.
        let mut turn = |asked, given, events, sockets| {
            heard.ask(at(asked));
            heard.serve(at(given), at(given), events, sockets)
        };

        assert_eq!(turn(0, 0, ALL, ALL + 1), None, "a socket may be left");
        assert_eq!(turn(10, 50, 1, ALL + 1), Some(at(10)));
        assert_eq!(turn(60, 5_000, 1, 9), Some(at(60)), "it had no CPU");
        assert_eq!(turn(5_000, 5_000, ALL, ALL), Some(at(5_000)), "one each");

        // There are more every time. Sockets that come later are behind the others, and
        // those that leave are not waited for.
        for (now, sockets, until) in [
            (6_000, 3 * ALL, 5_000),
            (6_010, 3 * ALL, 5_000),
            (6_020, 9 * ALL, 6_000),
            (6_030, 9 * ALL, 6_010),
            (6_040, 9 * ALL, 6_010),
            (6_050, 2 * ALL, 6_010),
            (6_060, 9 * ALL, 6_050),
        ] {
            assert_eq!(turn(now, now, ALL, sockets), Some(at(until)), "{now}");
        }
        assert_eq!(
            turn(12_000, 12_000, 3, 9 * ALL),
            Some(at(12_000)),
            "the end"
        );

        let no_wait = heard.serve(at(19_000), at(20_000), 0, 9);
        assert_eq!(no_wait, Some(at(19_000)));
    }

    /// A worker that never comes to the end of its sockets judges a deadline after one
    /// second of turns all the same. One that is held up on the way goes on: what came
    /// before is still to read.
    ///
    /// To SEE THIS RED: leave the time out of `Heard::serve`, or count its turns whole, or
    /// not what is between two.
    #[test]
    fn sockets_without_an_end_are_heard_for_a_second_and_past_one_hold_up() {
        for (turns, heard_at_turn) in [
            (&[250; 8][..], 4),
            (&[400; 8], 3),
            // Five seconds, then an hour.
            (&[5_000, 100, 100, 100, 100, 100, 100], 6),
            (&[100, 5_000, 200, 200, 200], 4),
            (&[5_000, 3_600_000], 2),
        ] {
            // A turn is long before it has served its events, or after.
            for after in [0, 1] {
                let start = Instant::now();
                let mut heard = Heard::default();
                heard.ask(start);
                let mut now = start;
                for (turn, &lasts) in (1..).zip(turns) {
                    let began = now;
                    now += Duration::from_millis(lasts);
                    let served = if after == 0 { now } else { began };
                    let until = heard.serve(began, served, EVENTS_PER_TURN, usize::MAX);
                    let first = until.is_some_and(|until| until >= start);
                    let expected = turn >= heard_at_turn + after;
                    assert_eq!(first, expected, "{turn} of {turns:?}, {after}");
                    heard.ask(now);
                }
            }
        }
    }

    /// A worker that never comes to the end of its sockets judges a deadline a second and a
    /// half later at most than one that judges first, plus what the two longest turns last
    /// beyond half a second, wherever they spend their time.
    ///
    /// To SEE THIS RED: count for a wait what follows it only, in `Heard::serve`, or what
    /// follows the first full one. Or let a turn count for less.
    #[test]
    fn a_deadline_is_put_off_for_a_second_and_a_half_and_two_long_turns() {
        // What the turns last until they have served their events, and after that, by turns.
        let turns: [&[(u64, u64)]; 7] = [
            &[(50, 400)],
            &[(450, 0)],
            &[(0, 499)],
            &[(0, 1_200)],
            &[(600, 600)],
            &[(0, 1_800), (90, 0)],
            &[(0, 2_000), (0, 240), (200, 40)],
        ];
        // The deadline elapses while one of them serves its events. The others are too many
        // from the start, or after that.
        for (turns, elapses_in) in turns.iter().flat_map(|turns| [(turns, 5), (turns, 6)]) {
            for first_full in [1, elapses_in + 1] {
                let mut heard = Heard::default();
                let mut now = Instant::now();
                let mut elapsed = None;
                let mut served_at = Vec::new();
                for (turn, (before, after)) in (1..100).zip(turns.iter().cycle()) {
                    heard.ask(now);
                    let began = now;
                    now += Duration::from_millis(*before);
                    let is_full = turn >= first_full;
                    let events = if is_full { EVENTS_PER_TURN } else { 1 };
                    let until = heard.serve(began, now, events, usize::MAX);
                    if turn >= elapses_in {
                        elapsed.get_or_insert(now);
                        served_at.push(now);
                    }
                    if elapsed.is_some() && until >= elapsed {
                        break;
                    }
                    now += Duration::from_millis(*after);
                }
                let mut beyond: Vec<_> = served_at
                    .windows(2)
                    .map(|turn| (turn[1] - turn[0]).saturating_sub(TURN_COUNTS_AT_MOST))
                    .collect();
                beyond.sort();
                let longest: Duration = beyond.iter().rev().take(2).sum();
                let late = now - served_at[0];
                assert!(
                    late < Duration::from_millis(1_500) + longest,
                    "{late:?} late with {turns:?}, in {elapses_in}, full from {first_full}"
                );
            }
        }
    }
}
