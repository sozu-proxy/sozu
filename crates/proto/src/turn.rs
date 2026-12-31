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
    collections::HashSet,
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

/// How long a worker waits for events: until `next_deadline`, and `at_most` that
/// long. `None` waits for an event, however long it takes.
///
/// A deadline that passed since the timers were looked at ends the wait at once. The
/// turn that follows runs them and reads the next deadline, which is ahead
/// (`Worker::turn`), so the worker does not spin.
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

        // It never sleeps on work left.
        assert_eq!(
            wait(now, deadline(300), second, true, true),
            Some(Duration::ZERO)
        );
    }
}
