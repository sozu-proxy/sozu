//! The sessions of a worker, by the token of their sockets.

use std::{cell::RefCell, ops::Deref, rc::Rc};

use slab::{Slab, VacantEntry};

use crate::{ProxySession, Token};

/// A session as the slab holds it, once for each of its tokens.
type SharedSession = Rc<RefCell<dyn ProxySession>>;

/// The sessions of a worker, by the token of their sockets in the epoll set.
///
/// It is a [`Slab`] that also knows which of its keys were given since
/// `epoll_wait` last returned. The slab hands the most recently freed key to
/// the next insertion. So while the worker walks the result of one
/// `epoll_wait`, a socket can close and another one open under its token, with
/// an event of the first, typically a HUP, still to come. A socket registered
/// after `epoll_wait` returned has no event in its result:
/// [`Self::was_polled`] tells the two apart by that.
///
/// The [`Slab`] is lent for reading only. Whatever puts a session under a key
/// goes through the methods below, which take note of it.
pub struct SessionSlab {
    sessions: Slab<SharedSession>,
    /// How many times `epoll_wait` has returned.
    turn: u64,
    /// By key, the turn in which it was last given. The slab reuses its keys,
    /// so this grows no longer than the most sessions it ever held.
    given_in: Vec<u64>,
}

impl SessionSlab {
    /// Take note that `epoll_wait` returned. To call before anything can open
    /// a socket: a token given from now on is not one of its result.
    pub fn begin_turn(&mut self) {
        self.turn += 1;
    }

    /// Whether the socket that `token` names was in the epoll set when
    /// `epoll_wait` returned, so whether an event of its result can be for it.
    pub fn was_polled(&self, token: Token) -> bool {
        self.sessions.contains(token.0)
            && self
                .given_in
                .get(token.0)
                .is_none_or(|given_in| *given_in < self.turn)
    }

    /// Insert `session` under the next vacant key.
    pub fn insert(&mut self, session: SharedSession) -> usize {
        let entry = self.vacant_entry();
        let key = entry.key();
        entry.insert(session);
        key
    }

    /// The next vacant key, for a session that must know it to be built.
    pub fn vacant_entry(&mut self) -> VacantEntry<'_, SharedSession> {
        self.take_note_of(self.sessions.vacant_key());
        self.sessions.vacant_entry()
    }

    /// Put `session` in the place of the one under `key`. Returns whether
    /// there was one: a vacant key stays vacant.
    pub fn replace(&mut self, key: usize, session: SharedSession) -> bool {
        let Some(replaced) = self.sessions.get_mut(key) else {
            return false;
        };
        *replaced = session;
        self.take_note_of(key);
        true
    }

    /// Free `key`.
    ///
    /// # Panics
    ///
    /// When there is no session under `key`.
    pub fn remove(&mut self, key: usize) -> SharedSession {
        self.sessions.remove(key)
    }

    /// Free `key` if there is a session under it.
    pub fn try_remove(&mut self, key: usize) -> Option<SharedSession> {
        self.sessions.try_remove(key)
    }

    /// Make room for `additional` more sessions, and no more.
    pub fn reserve_exact(&mut self, additional: usize) {
        self.sessions.reserve_exact(additional);
        let room = self.sessions.capacity();
        self.given_in
            .reserve_exact(room.saturating_sub(self.given_in.len()));
    }

    /// Take note that `key` is given in this turn.
    fn take_note_of(&mut self, key: usize) {
        if self.given_in.len() <= key {
            self.given_in.resize(key + 1, 0);
        }
        debug_assert!(
            self.given_in[key] <= self.turn,
            "a key cannot have been given in a turn that has not begun"
        );
        self.given_in[key] = self.turn;
        debug_assert!(
            !self.was_polled(Token(key)),
            "the socket about to take this token cannot be in the result being walked"
        );
    }
}

/// The sessions already in the slab count as given before the first turn.
impl From<Slab<SharedSession>> for SessionSlab {
    fn from(sessions: Slab<SharedSession>) -> Self {
        let given_in = Vec::with_capacity(sessions.capacity());
        SessionSlab {
            sessions,
            turn: 0,
            given_in,
        }
    }
}

impl Deref for SessionSlab {
    type Target = Slab<SharedSession>;

    fn deref(&self) -> &Self::Target {
        &self.sessions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Protocol, server::ListenSession};

    fn session() -> SharedSession {
        Rc::new(RefCell::new(ListenSession {
            protocol: Protocol::HTTP,
        }))
    }

    /// The life of one token: a first socket, closed while a result is walked,
    /// then a second one, opened before the end of that walk.
    ///
    /// To SEE THIS RED: make `SessionSlab::was_polled` answer
    /// `self.sessions.contains(token.0)`.
    #[test]
    fn a_token_given_while_a_result_is_walked_is_not_one_of_that_result() {
        let mut sessions = SessionSlab::from(Slab::new());
        let token = Token(sessions.insert(session()));
        sessions.begin_turn();
        assert!(
            sessions.was_polled(token),
            "a socket opened before the wait can be in its result"
        );

        sessions.remove(token.0);
        assert!(
            !sessions.was_polled(token),
            "a closed socket has no use for its events"
        );
        let reused = Token(sessions.insert(session()));
        assert_eq!(
            reused, token,
            "precondition: the slab hands the key freed last"
        );
        assert!(
            !sessions.was_polled(token),
            "a socket opened after the wait returned is not in its result"
        );

        sessions.begin_turn();
        assert!(
            sessions.was_polled(token),
            "the next wait returns the events of the second socket"
        );
    }

    /// `insert` is covered above; these are the two other ways to put a
    /// session under a key.
    #[test]
    fn every_way_to_give_a_token_is_noted() {
        let mut sessions = SessionSlab::from(Slab::new());
        let first = Token(sessions.insert(session()));
        sessions.begin_turn();

        let entry = sessions.vacant_entry();
        let second = Token(entry.key());
        entry.insert(session());
        assert!(!sessions.was_polled(second), "given by `vacant_entry`");

        assert!(sessions.was_polled(first), "precondition: given before");
        assert!(sessions.replace(first.0, session()));
        assert!(!sessions.was_polled(first), "given by `replace`");

        let vacant = sessions.vacant_key();
        assert!(!sessions.replace(vacant, session()));
        assert!(
            !sessions.contains(vacant),
            "replacing nothing must not take a key"
        );

        sessions.begin_turn();
        assert!(sessions.was_polled(first) && sessions.was_polled(second));
    }

    /// What `SessionManager::new` is given: a slab that may hold sessions.
    #[test]
    fn the_sessions_of_a_slab_were_given_before_the_first_turn() {
        let mut slab: Slab<SharedSession> = Slab::with_capacity(8);
        let token = Token(slab.insert(session()));
        let mut sessions = SessionSlab::from(slab);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions.capacity(), 8);

        sessions.begin_turn();
        assert!(sessions.was_polled(token));
        assert!(!sessions.was_polled(Token(token.0 + 1)));
    }
}
