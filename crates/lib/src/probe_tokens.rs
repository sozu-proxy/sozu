//! The tokens that the health checkers watch their sockets under.
//!
//! The event loop knows whose socket an event is for by its token. Each checker has a
//! range of tokens of its own, and lends one to each probe for as long as it is in
//! flight.

use std::collections::HashSet;

use crate::Token;

/// The tokens of a checker, and which of them its probes in flight hold.
#[derive(Debug)]
pub(crate) struct ProbeTokens {
    /// The first token of the range.
    base: usize,
    /// How many tokens the range holds.
    capacity: usize,
    /// How far the search for a free token went since the start. It goes round the
    /// range, and on from the last token lent.
    searched: usize,
    lent: HashSet<Token>,
}

impl ProbeTokens {
    /// The `capacity` tokens from `base` on, all of them free.
    pub(crate) fn new(base: usize, capacity: usize) -> Self {
        debug_assert!(
            base.checked_add(capacity).is_some(),
            "the range ends before the last token"
        );
        ProbeTokens {
            base,
            capacity,
            searched: 0,
            lent: HashSet::new(),
        }
    }

    /// Lend the first free token after the last one lent, or `None` when the probes in
    /// flight hold them all. A token that was given back is lent again as late as
    /// possible.
    pub(crate) fn lend(&mut self) -> Option<Token> {
        if self.lent.len() >= self.capacity {
            return None;
        }
        for _ in 0..self.capacity {
            let token = Token(self.base + self.searched % self.capacity);
            self.searched = self.searched.wrapping_add(1);
            if self.lent.insert(token) {
                debug_assert!(self.lent.len() <= self.capacity);
                return Some(token);
            }
        }
        debug_assert!(false, "a range that is not all lent has a free token");
        None
    }

    /// Take back the token of a probe that is not in flight, or not any more.
    pub(crate) fn give_back(&mut self, token: Token) {
        let was_lent = self.lent.remove(&token);
        debug_assert!(was_lent, "{token:?} was not lent");
    }

    /// The probes in flight hold the tokens that were lent, each its own.
    #[cfg(debug_assertions)]
    pub(crate) fn check_held(&self, held: impl Iterator<Item = Token>) {
        let mut probes = 0;
        for token in held {
            debug_assert!(self.lent.contains(&token), "{token:?} was not lent");
            probes += 1;
        }
        debug_assert_eq!(probes, self.lent.len(), "one token for each probe");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The next token of `tokens`, counted from the first of its range.
    fn lend(tokens: &mut ProbeTokens) -> Option<usize> {
        tokens.lend().map(|token| token.0 - tokens.base)
    }

    /// Each probe gets a token of its own while there is one. Then no probe gets any,
    /// until one is given back.
    #[test]
    fn a_token_is_lent_to_one_probe_at_a_time() {
        let mut tokens = ProbeTokens::new(100, 4);
        let lent: Vec<_> = (0..4).map(|_| lend(&mut tokens)).collect();
        assert_eq!(lent, [Some(0), Some(1), Some(2), Some(3)]);
        assert_eq!(lend(&mut tokens), None);
        assert_eq!(lend(&mut tokens), None);
        #[cfg(debug_assertions)]
        tokens.check_held((100..104).map(Token));

        for free in [2, 0, 3] {
            tokens.give_back(Token(100 + free));
            assert_eq!(lend(&mut tokens), Some(free), "the only free one");
            assert_eq!(lend(&mut tokens), None);
        }
    }

    /// An event can still come for a probe that just ended, so its token is not lent
    /// again before all the others were.
    #[test]
    fn a_token_that_comes_back_is_lent_again_last() {
        let mut tokens = ProbeTokens::new(100, 4);
        for turn in 0..10 {
            assert_eq!(lend(&mut tokens), Some(turn % 4));
            tokens.give_back(Token(100 + turn % 4));
        }
        // Those that are still held are passed over.
        assert_eq!(lend(&mut tokens), Some(2));
        assert_eq!(lend(&mut tokens), Some(3));
        tokens.give_back(Token(103));
        assert_eq!(lend(&mut tokens), Some(0));
        assert_eq!(lend(&mut tokens), Some(1));
        assert_eq!(lend(&mut tokens), Some(3));
        assert_eq!(lend(&mut tokens), None);
    }

    /// The search does not stop when its count wraps around.
    #[test]
    fn the_search_goes_round_for_ever() {
        let mut tokens = ProbeTokens::new(100, 4);
        tokens.searched = usize::MAX;
        assert_eq!(lend(&mut tokens), Some(3));
        assert_eq!(lend(&mut tokens), Some(0));
    }
}
