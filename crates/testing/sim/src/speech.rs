//! What the peers of a simulated proxy say to each other.

use moonpool_walk::Rng;

/// What a peer sends: some bytes that the harness chose, then a pattern that names the
/// peer and tells an offset from another. A byte that is lost, repeated, moved or sent
/// to somebody else is then a wrong byte.
#[derive(Clone, Debug)]
pub struct Speech {
    pub first: Vec<u8>,
    /// Whose pattern it is.
    pub who: usize,
}

impl Speech {
    /// The `size` bytes behind the first `from` ones.
    pub fn bytes(&self, from: usize, size: usize) -> Vec<u8> {
        let pattern = |offset: usize| {
            let position = (self.who as u64) << 32 | offset as u64;
            Rng::new(position).next_u64() as u8
        };
        let byte = |offset: usize| match offset.checked_sub(self.first.len()) {
            None => self.first[offset],
            Some(offset) => pattern(offset),
        };
        (from..from + size).map(byte).collect()
    }

    /// `listener` heard `from` bytes of this, then `bytes`.
    ///
    /// # Panics
    ///
    /// When they are not the ones that come there.
    pub fn check(&self, listener: usize, from: usize, bytes: &[u8]) {
        let expected = self.bytes(from, bytes.len());
        if let Some(wrong) = (0..bytes.len()).find(|index| bytes[*index] != expected[*index]) {
            panic!(
                "peer {listener} received {} bytes behind {from}, and they are wrong from the \
                 {wrong}th one on: {:02x?} instead of {:02x?}",
                bytes.len(),
                &bytes[wrong..],
                &expected[wrong..]
            );
        }
    }
}
