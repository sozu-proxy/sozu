//! Owned accumulator for an in-progress HEADERS+CONTINUATION field block
//! (RFC 9113 §4.3, §6.2, §6.10).
//!
//! HPACK needs a block whole, and its frames arrive over as many reads as the
//! peer pleases, with the connection's own frames written in between. The
//! accumulator owns the fragments it was given (`Vec<u8>`) rather than a
//! window into the buffer they were read in, so that no other use of that
//! buffer can reach them.
//!
//! A HEADERS frame without END_HEADERS seeds it
//! ([`HeaderBlockAccumulator::begin`]), every CONTINUATION frame adds its
//! payload ([`HeaderBlockAccumulator::append`]), and
//! [`HeaderBlockAccumulator::finish`] hands the block over, to decode it or to
//! drop it. A caller that gives a block up must finish it too: left in
//! progress, it would be taken for the start of the next one, which may belong
//! to another stream. The `debug_assert!`s of the three methods only see the
//! calls that are made, not one that is missing.

/// Owned accumulator for a HEADERS+CONTINUATION field block reassembly in
/// progress. `in_progress` is tracked independently of `bytes.is_empty()` so
/// a legitimately empty first fragment (e.g. a HEADERS frame carrying only
/// PRIORITY, no field-block bytes yet, with more CONTINUATION frames still
/// to come) cannot be mistaken for "no reassembly running".
#[derive(Default)]
pub struct HeaderBlockAccumulator {
    bytes: Vec<u8>,
    in_progress: bool,
}

impl HeaderBlockAccumulator {
    pub fn new() -> Self {
        Self {
            bytes: Vec::new(),
            in_progress: false,
        }
    }

    /// Whether a HEADERS+CONTINUATION block is currently being reassembled —
    /// i.e. whether [`Self::data`] describes the accumulated history of that
    /// block rather than being stale/idle.
    pub fn is_in_progress(&self) -> bool {
        self.in_progress
    }

    /// Start reassembling a new block, seeding it with the initiating
    /// HEADERS frame's own field-block fragment.
    pub fn begin(&mut self, fragment: &[u8]) {
        debug_assert!(
            !self.in_progress,
            "begin() called while a reassembly is already active"
        );
        self.bytes.clear();
        self.bytes.extend_from_slice(fragment);
        self.in_progress = true;
        self.debug_assert_invariants();
    }

    /// Append one CONTINUATION frame's payload to the block in progress.
    pub fn append(&mut self, fragment: &[u8]) {
        debug_assert!(
            self.in_progress,
            "append() called with no reassembly in progress"
        );
        self.bytes.extend_from_slice(fragment);
        self.debug_assert_invariants();
    }

    /// The bytes accumulated so far. Meaningful only while
    /// [`Self::is_in_progress`] is true.
    pub fn data(&self) -> &[u8] {
        &self.bytes
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Retire the reassembly in progress — completed (about to be decoded)
    /// or abandoned (about to be discarded, as when a PRIORITY
    /// self-dependency resets the stream) — returning
    /// ownership of the accumulated bytes and resetting to idle. The single
    /// exit point from "in progress", matched by the single entry point
    /// [`Self::begin`].
    pub fn finish(&mut self) -> Vec<u8> {
        debug_assert!(
            self.in_progress,
            "finish() called with no reassembly in progress"
        );
        self.in_progress = false;
        std::mem::take(&mut self.bytes)
    }

    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        // An idle accumulator holds no leftover bytes: `finish()` always
        // takes them, and `begin()` always clears before seeding.
        debug_assert!(
            self.in_progress || self.is_empty(),
            "an idle accumulator must hold no bytes"
        );
    }

    #[inline]
    fn debug_assert_invariants(&self) {
        #[cfg(debug_assertions)]
        self.check_invariants();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_by_default() {
        let acc = HeaderBlockAccumulator::new();
        assert!(!acc.is_in_progress());
        assert!(acc.is_empty());
        assert_eq!(acc.len(), 0);
        assert_eq!(acc.data(), &[] as &[u8]);
    }

    #[test]
    fn begin_seeds_and_marks_in_progress() {
        let mut acc = HeaderBlockAccumulator::new();
        acc.begin(b"hello");
        assert!(acc.is_in_progress());
        assert_eq!(acc.data(), b"hello");
        assert_eq!(acc.len(), 5);
        assert!(!acc.is_empty());
    }

    #[test]
    fn append_extends_in_order() {
        let mut acc = HeaderBlockAccumulator::new();
        acc.begin(b"hello");
        acc.append(b", ");
        acc.append(b"world");
        assert_eq!(acc.data(), b"hello, world");
    }

    #[test]
    fn finish_returns_bytes_and_resets_to_idle() {
        let mut acc = HeaderBlockAccumulator::new();
        acc.begin(b"abc");
        acc.append(b"def");
        let out = acc.finish();
        assert_eq!(out, b"abcdef");
        assert!(!acc.is_in_progress());
        assert!(acc.is_empty());
    }

    #[test]
    fn begin_after_finish_starts_a_fresh_block() {
        let mut acc = HeaderBlockAccumulator::new();
        acc.begin(b"first-block");
        let first = acc.finish();
        assert_eq!(first, b"first-block");

        acc.begin(b"second-block");
        assert_eq!(acc.data(), b"second-block");
        let second = acc.finish();
        assert_eq!(second, b"second-block");
    }

    #[test]
    fn begin_with_an_empty_fragment_still_marks_in_progress() {
        // RFC 9113 permits a HEADERS frame whose field-block fragment is
        // empty (e.g. only PRIORITY, more CONTINUATION still to come). The
        // discriminator must be `in_progress`, not `is_empty()`.
        let mut acc = HeaderBlockAccumulator::new();
        acc.begin(b"");
        assert!(acc.is_in_progress());
        assert!(acc.is_empty());
        acc.append(b"later-bytes");
        assert_eq!(acc.data(), b"later-bytes");
    }

    // The guard is a `debug_assert!`, compiled out of release builds.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "already active")]
    fn begin_while_in_progress_panics_in_debug() {
        let mut acc = HeaderBlockAccumulator::new();
        acc.begin(b"one");
        acc.begin(b"two");
    }

    // The guard is a `debug_assert!`, compiled out of release builds.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "no reassembly in progress")]
    fn append_while_idle_panics_in_debug() {
        let mut acc = HeaderBlockAccumulator::new();
        acc.append(b"stray");
    }

    // The guard is a `debug_assert!`, compiled out of release builds.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "no reassembly in progress")]
    fn finish_while_idle_panics_in_debug() {
        let mut acc = HeaderBlockAccumulator::new();
        acc.finish();
    }
}
