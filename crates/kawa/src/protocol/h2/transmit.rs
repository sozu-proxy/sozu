//! Sending a message's queued blocks to a stream socket without copying them,
//! and reading which HTTP/2 frames that queue still holds.
//!
//! The bytes to send already live in [`Kawa::storage`], and [`Kawa::out`]
//! describes them block by block, so filling a buffer of the caller would add
//! a copy. This module lends them instead, in two calls around the write:
//!
//! 1. [`gather`] pushes one `IoSlice` per queued block, pointing straight into
//!    the storage; [`gather_after`] does the same behind a prefix;
//! 2. the caller hands them to a vectored write;
//! 3. [`confirm`] drops them, then consumes the bytes the write accepted.
//!
//! The second call cannot be saved. A byte stream accepts partial writes, so
//! [`Kawa::consume`] needs a number only the write can give. Both calls work on
//! any message, HTTP/1 included.
//!
//! The rest reads the frames of a message converted to HTTP/2.
//! [`frame_tail`] measures what a partial write still owes,
//! [`holds_header_frame`] and [`queued_data_payload`] tell what dropping the
//! queue would lose. All three need the queue to start on a frame boundary:
//! after a write cut inside a frame, the caller keeps the rest of that frame
//! apart.
//!
//! The socket, the readiness of the caller and the choice of the message to
//! send next are not here. A caller serving several streams must rotate them
//! itself: when a write stalls, the streams behind get nothing.

use std::io::IoSlice;

use crate::{AsBuffer, Kawa, OutBlock};

/// Gather the stream's queued output blocks into `io_slices` as vectored
/// descriptors borrowed directly out of `kawa.storage`, and return the total
/// number of bytes they describe.
///
/// Gathering stops at the first [`OutBlock::Delimiter`]: it marks a boundary
/// the stream must not write past in one go.
///
/// `io_slices` is cleared first and is the caller's reusable scratch. Kept
/// from one write to the next, it stops allocating once its capacity has grown
/// to the largest gather it has seen.
///
/// # Safety
///
/// The descriptors this pushes into `io_slices` are labelled `'static` and are
/// not. Each one points straight into `kawa.storage`, which [`Kawa::consume`]
/// may relocate with a `ptr::copy` and which the `Kawa` frees when it is
/// dropped. The lifetime is a deliberate lie, told so that ONE scratch vector
/// can be reused across streams and across write passes: a
/// `Vec<IoSlice<'a>>` would bind to the first stream's borrow and could not
/// then be handed the next stream's, which is an allocation per stream this
/// path does not make.
///
/// The caller must guarantee, for every call:
///
/// 1. `kawa` is neither dropped nor mutated while any descriptor this call
///    pushed is still readable, and
/// 2. `io_slices` is emptied before that first mutation. [`confirm`] is the
///    intended way and is what this module is shaped around: it clears the
///    vector BEFORE the [`Kawa::consume`] that may relocate the storage.
///
/// Reading a descriptor once either is violated is a use-after-free. Nothing
/// in the type system enforces the pairing, and a `'static` in a safe
/// signature actively denies that there is one — which is why this function
/// carries the obligation in `unsafe` rather than in prose alone.
pub unsafe fn gather<T: AsBuffer>(kawa: &Kawa<T>, io_slices: &mut Vec<IoSlice<'static>>) -> usize {
    io_slices.clear();
    // At most one descriptor per queued block. Reserving them up front sizes
    // a fresh connection's vector in one allocation instead of doubling it
    // from four through every power of two up to the block count
    // (sozu-proxy/sozu#1610); a vector that already holds the capacity is left
    // alone.
    io_slices.reserve(kawa.out.len());
    // SAFETY: forwarded verbatim; this function's own contract.
    unsafe { push_out_blocks(kawa, io_slices) }
}

/// [`gather`] behind a prefix: `prefix`, what the connection itself has to
/// send first, is one more descriptor, then come the blocks of `kawa` exactly
/// as [`gather`] pushes them.
///
/// Answers `(prefix_len, bytes_offered)`, the second counting the prefix too.
/// The caller splits what the write took at `prefix_len`: what comes before is
/// the prefix's, the rest is what [`confirm`] takes.
///
/// # Safety
///
/// [`gather`]'s contract, extended to `prefix`: neither `prefix`'s owner nor
/// `kawa` may be mutated or dropped until `io_slices` is emptied, which
/// [`confirm`] does first.
pub unsafe fn gather_after<T: AsBuffer>(
    prefix: &[u8],
    kawa: &Kawa<T>,
    io_slices: &mut Vec<IoSlice<'static>>,
) -> (usize, usize) {
    io_slices.clear();
    // One descriptor per queued block, plus one for the prefix only when
    // there is one: a warm vector sized for `gather` must not grow here.
    io_slices.reserve(kawa.out.len() + usize::from(!prefix.is_empty()));
    if !prefix.is_empty() {
        // SAFETY: see this function's contract.
        let prefix: &'static [u8] =
            unsafe { std::slice::from_raw_parts(prefix.as_ptr(), prefix.len()) };
        io_slices.push(IoSlice::new(prefix));
    }
    // SAFETY: see this function's contract.
    let stream = unsafe { push_out_blocks(kawa, io_slices) };
    (prefix.len(), prefix.len() + stream)
}

/// Push `kawa.out`'s blocks, up to the first delimiter, behind whatever
/// `io_slices` already holds, and answer the bytes they describe.
///
/// # Safety
///
/// [`gather`]'s contract.
unsafe fn push_out_blocks<T: AsBuffer>(
    kawa: &Kawa<T>,
    io_slices: &mut Vec<IoSlice<'static>>,
) -> usize {
    let already = io_slices.len();
    let buffer = kawa.storage.buffer();
    let mut bytes_offered = 0usize;
    for block in kawa.out.iter() {
        match block {
            OutBlock::Delimiter => break,
            OutBlock::Store(store) => {
                let data = store.data(buffer);
                // SAFETY: the IoSlice references point into kawa's storage
                // buffer. The caller only reads them before `confirm`, which
                // clears them ahead of the `kawa.consume()` that may relocate
                // the buffer via `ptr::copy` (shift). No dangling 'static refs
                // exist during consume().
                let data: &'static [u8] =
                    unsafe { std::slice::from_raw_parts(data.as_ptr(), data.len()) };
                bytes_offered += data.len();
                io_slices.push(IoSlice::new(data));
            }
        }
    }
    debug_assert_eq!(
        io_slices[already..].iter().map(|s| s.len()).sum::<usize>(),
        bytes_offered,
        "the reported offer must equal the bytes the descriptors describe"
    );
    // Pair (negative space): a non-zero offer implies at least one
    // descriptor — a caller handed a positive count with nothing to write
    // would advance the stream by bytes that were never sent. The converse
    // is deliberately NOT asserted: a zero-length `Store` yields a descriptor
    // that offers no bytes, which is harmless.
    debug_assert!(
        bytes_offered == 0 || io_slices.len() > already,
        "a non-zero offer must be backed by at least one descriptor"
    );
    bytes_offered
}

/// How many bytes past `written` the frame that `written` cut still needs,
/// read from `slices`, the HTTP/2 frames exactly as gathered.
///
/// `0` when the write stopped on a frame boundary that is not inside a header
/// block. Otherwise the answer runs to the end of the cut frame, and on
/// through the CONTINUATION frames up to END_HEADERS when that frame opened
/// or continued an unfinished header block: RFC 9113 §6.10 forbids any other
/// frame in between, so the peer must see the whole block before anything
/// the connection queues next.
///
/// `slices` must start on a frame boundary outside a header block, and hold
/// whole frames only. A frame running past the gathered bytes breaks that, and
/// answers what is left, after a debug assertion.
///
/// Linear in the number of slices: the walk reads each frame header through a
/// forward-only cursor, so a queue of many small frames (an H1 chunked body
/// with tiny chunks) is not rescanned from its first slice for every frame.
/// Callers skip it entirely when the write took everything it was offered.
pub fn frame_tail(slices: &[IoSlice], written: usize) -> usize {
    frame_tail_walk(slices, written).0
}

/// A forward-only position in a list of slices. `steps` counts how many
/// slices it has moved past, which is what bounds [`frame_tail`]'s cost.
struct SliceCursor<'a, 'b> {
    slices: &'a [IoSlice<'b>],
    index: usize,
    offset: usize,
    steps: usize,
}

impl SliceCursor<'_, '_> {
    /// Move forward by `count` bytes; `false` when the slices run out first.
    fn skip(&mut self, mut count: usize) -> bool {
        while count > 0 {
            let Some(slice) = self.slices.get(self.index) else {
                return false;
            };
            let left = slice.len() - self.offset;
            if count < left {
                self.offset += count;
                return true;
            }
            count -= left;
            self.index += 1;
            self.offset = 0;
            self.steps += 1;
        }
        true
    }

    /// The byte under the cursor, then move past it.
    fn next_byte(&mut self) -> Option<u8> {
        loop {
            let slice = self.slices.get(self.index)?;
            if self.offset < slice.len() {
                let byte = slice[self.offset];
                self.skip(1);
                return Some(byte);
            }
            self.index += 1;
            self.offset = 0;
            self.steps += 1;
        }
    }
}

/// [`frame_tail`], also answering how many slices the walk stepped past.
fn frame_tail_walk(slices: &[IoSlice], written: usize) -> (usize, usize) {
    const HEADERS: u8 = 0x1;
    const PUSH_PROMISE: u8 = 0x5;
    const CONTINUATION: u8 = 0x9;
    const END_HEADERS: u8 = 0x4;
    const FRAME_HEADER: usize = 9;

    let total: usize = slices.iter().map(|slice| slice.len()).sum();
    let mut cursor = SliceCursor {
        slices,
        index: 0,
        offset: 0,
        steps: 0,
    };
    let mut boundary = 0usize;
    let mut in_block = false;
    loop {
        if boundary >= written && !in_block {
            return (boundary - written, cursor.steps);
        }
        if boundary + FRAME_HEADER > total {
            debug_assert!(false, "a frame runs past the gathered bytes");
            return (total.saturating_sub(written), cursor.steps);
        }
        // The cursor sits on `boundary`: read the length, type and flags,
        // then skip the stream id and the payload to the next boundary.
        let mut head = [0u8; 5];
        for byte in &mut head {
            *byte = cursor.next_byte().unwrap_or(0);
        }
        let payload_len =
            (usize::from(head[0]) << 16) | (usize::from(head[1]) << 8) | usize::from(head[2]);
        in_block =
            matches!(head[3], HEADERS | PUSH_PROMISE | CONTINUATION) && head[4] & END_HEADERS == 0;
        boundary += FRAME_HEADER + payload_len;
        if boundary > total || !cursor.skip(FRAME_HEADER - head.len() + payload_len) {
            debug_assert!(false, "a frame runs past the gathered bytes");
            return (total.saturating_sub(written), cursor.steps);
        }
    }
}

/// Whether `kawa.out` still holds a HEADERS, PUSH_PROMISE or CONTINUATION
/// frame: a field block the connection's HPACK encoder already produced and
/// the wire has not started (sozu-proxy/sozu#1627). Dropping the queue then
/// leaves the encoder's table ahead of the peer's.
///
/// `kawa.out` starts on a frame boundary, so the walk reads each frame header
/// and skips its payload. Frames that do not tile the queue answer `true`: a
/// reset of the encoder's table is always safe once nothing encoded before it
/// is sent after it, while a missed field block silently desynchronises the
/// peer's table.
pub fn holds_header_frame<T: AsBuffer>(kawa: &Kawa<T>) -> bool {
    const HEADERS: u8 = 0x1;
    const PUSH_PROMISE: u8 = 0x5;
    const CONTINUATION: u8 = 0x9;

    let mut found = false;
    let tiled = walk_whole_frames(kawa, |frame_type, _| {
        found = matches!(frame_type, HEADERS | PUSH_PROMISE | CONTINUATION);
        !found
    });
    // A frame cut short (a partial header, or a payload the queue does not
    // hold) is not a whole frame: answer the safe side.
    found || !tiled
}

/// The DATA payload octets `kawa.out` still holds whole: the send credit of
/// frames the wire has not started, to give back when the queue is dropped
/// (sozu-proxy/sozu#1641). The rest of a frame a partial write cut is not in
/// `kawa.out` any more, so it is not counted.
///
/// Same walk as [`holds_header_frame`]. Its safe side is the
/// opposite one: a DATA frame the queue does not hold whole, which fails a
/// debug assertion, is not counted, because giving back credit for octets that could still reach the peer
/// would let the connection overrun the peer's window, while giving back too
/// little only leaves the window short.
pub fn queued_data_payload<T: AsBuffer>(kawa: &Kawa<T>) -> usize {
    const DATA: u8 = 0x0;

    let mut payload = 0usize;
    let tiled = walk_whole_frames(kawa, |frame_type, payload_len| {
        if frame_type == DATA {
            payload += payload_len;
        }
        true
    });
    debug_assert!(tiled, "an H2 stream queues whole frames only");
    debug_assert!(
        payload <= kawa.out.iter().map(|block| block_len(kawa, block)).sum(),
        "the counted DATA payload is part of the queued octets"
    );
    payload
}

/// The octets one queued block describes.
fn block_len<T: AsBuffer>(kawa: &Kawa<T>, block: &OutBlock) -> usize {
    match block {
        OutBlock::Delimiter => 0,
        OutBlock::Store(store) => store.data(kawa.storage.buffer()).len(),
    }
}

/// Hand `visit` the type and payload length of every whole frame `kawa.out`
/// holds, in order, up to the first delimiter, until `visit` answers
/// `false`. Answers `false` when the queue ends inside a frame, `true`
/// otherwise, including when `visit` stopped the walk.
fn walk_whole_frames<T: AsBuffer>(
    kawa: &Kawa<T>,
    mut visit: impl FnMut(u8, usize) -> bool,
) -> bool {
    const FRAME_HEADER: usize = 9;

    let buffer = kawa.storage.buffer();
    let mut head = [0u8; FRAME_HEADER];
    let mut filled = 0usize;
    let mut payload_left = 0usize;
    for block in kawa.out.iter() {
        let OutBlock::Store(store) = block else {
            break;
        };
        let mut data = store.data(buffer);
        while !data.is_empty() {
            if payload_left > 0 {
                let skipped = payload_left.min(data.len());
                payload_left -= skipped;
                data = &data[skipped..];
                if payload_left == 0 && !visit(head[3], frame_payload_len(&head)) {
                    return true;
                }
                continue;
            }
            let copied = (FRAME_HEADER - filled).min(data.len());
            head[filled..filled + copied].copy_from_slice(&data[..copied]);
            filled += copied;
            data = &data[copied..];
            if filled == FRAME_HEADER {
                filled = 0;
                payload_left = frame_payload_len(&head);
                if payload_left == 0 && !visit(head[3], 0) {
                    return true;
                }
            }
        }
    }
    debug_assert!(
        filled < FRAME_HEADER,
        "a whole frame header is consumed as soon as it is read"
    );
    filled == 0 && payload_left == 0
}

/// The 24-bit payload length a frame header announces.
fn frame_payload_len(head: &[u8; 9]) -> usize {
    (usize::from(head[0]) << 16) | (usize::from(head[1]) << 8) | usize::from(head[2])
}

/// Apply the byte count the write accepted, and discharge [`gather`]'s safety
/// obligation in the same step.
///
/// `size` is what the socket reported, which may be less than the gather
/// offered (a partial write), zero (`WouldBlock`), or the whole offer. All
/// three are ordinary, and this function only advances the message. After a
/// [`gather_after`], it does not count the prefix.
///
/// The clear happens BEFORE the consume, and that ordering is the whole
/// safety argument — see [`gather`].
///
/// # Why this half is NOT `unsafe`, although its sibling is
///
/// [`gather`] is `unsafe` because it PRODUCES the mislabelled descriptors;
/// this one only destroys them, and destroying them is well defined even when
/// they already dangle. `Vec::clear` drops `IoSlice` values, and dropping an
/// `IoSlice` reads no byte of what it points at — it is a `libc::iovec`, a
/// pointer and a length, with no `Drop` that dereferences. Everything after
/// the clear is [`Kawa::consume`], a safe function: handing it
/// a `size` larger than the write really accepted advances the message past
/// bytes that never reached the peer, which is a truncation BUG and not
/// undefined behaviour.
///
/// So this function leaves its caller no obligation to uphold, and `unsafe`
/// on it would be decoration. Worse than decoration: it would stop `unsafe`
/// meaning "a lifetime is being asserted here" at the one call site in this
/// module where that is exactly what it means.
pub fn confirm<T: AsBuffer>(
    kawa: &mut Kawa<T>,
    io_slices: &mut Vec<IoSlice<'static>>,
    size: usize,
) {
    // Discharge the obligation `gather` took on, before the consume that may
    // relocate the buffer underneath those references.
    io_slices.clear();
    debug_assert!(
        io_slices.is_empty(),
        "IoSlice refs must be cleared before consume"
    );
    kawa.consume(size);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{repr, Buffer, Kind, SliceBuffer, Store};

    /// Build a kawa whose `out` queue holds `blocks`, each a slice of the
    /// backing storage, so `gather` has something to describe.
    fn kawa_with_out<'a>(
        buf: &'a mut [u8],
        payload: &[u8],
        splits: &[usize],
    ) -> Kawa<SliceBuffer<'a>> {
        let mut kawa = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(buf)));
        kawa.storage.space()[..payload.len()].copy_from_slice(payload);
        kawa.storage.fill(payload.len());
        // `Kawa::consume` falls back to `storage.head` for `leftmost_ref()`
        // once `out` drains, and subtracts `storage.start` from it.
        // `Kawa::prepare` advances `head` past everything it emitted, and so
        // does this fixture, or the last consume would underflow.
        kawa.storage.head = payload.len();
        let mut start = 0usize;
        for &end in splits {
            kawa.out
                .push_back(OutBlock::Store(Store::Slice(repr::Slice {
                    start: start as u32,
                    len: (end - start) as u32,
                })));
            start = end;
        }
        if start < payload.len() {
            kawa.out
                .push_back(OutBlock::Store(Store::Slice(repr::Slice {
                    start: start as u32,
                    len: (payload.len() - start) as u32,
                })));
        }
        kawa
    }

    fn gathered_bytes(io_slices: &[IoSlice<'static>]) -> Vec<u8> {
        io_slices.iter().flat_map(|s| s.to_vec()).collect()
    }

    #[test]
    fn gather_describes_every_queued_block_in_order() {
        let mut buf = vec![0u8; 256];
        let payload = b"abcdefghijklmnop";
        let mut kawa = kawa_with_out(&mut buf, payload, &[4, 9]);
        let mut slices: Vec<IoSlice<'static>> = Vec::new();

        // SAFETY: `kawa` outlives `slices` and is untouched until the
        // `confirm` below clears them.
        let offered = unsafe { gather(&kawa, &mut slices) };

        assert_eq!(offered, payload.len());
        assert_eq!(slices.len(), 3, "three blocks, three descriptors");
        assert_eq!(gathered_bytes(&slices), payload.to_vec());
        confirm(&mut kawa, &mut slices, offered);
    }

    /// `gather_after` puts the connection's queued output first, as one more
    /// descriptor, and none at all when the queue is empty.
    #[test]
    fn gather_after_offers_the_prefix_first_and_only_when_there_is_one() {
        let mut buf = vec![0u8; 256];
        let payload = b"abcdefghijklmnop";
        let mut kawa = kawa_with_out(&mut buf, payload, &[4, 9]);
        let mut slices: Vec<IoSlice<'static>> = Vec::new();
        let prefix = b"queued";

        // SAFETY: `prefix` and `kawa` outlive `slices` and are untouched
        // until the `slices.clear()` below.
        let (prefix_len, offered) = unsafe { gather_after(prefix, &kawa, &mut slices) };
        assert_eq!(
            (prefix_len, offered),
            (prefix.len(), prefix.len() + payload.len())
        );
        assert_eq!(slices.len(), 4, "the prefix, then the three blocks");
        let mut expected = prefix.to_vec();
        expected.extend_from_slice(payload);
        assert_eq!(gathered_bytes(&slices), expected);
        slices.clear();

        // SAFETY: as above.
        let (prefix_len, offered) = unsafe { gather_after(b"", &kawa, &mut slices) };
        assert_eq!((prefix_len, offered), (0, payload.len()));
        assert_eq!(slices.len(), 3, "no descriptor for an empty prefix");
        confirm(&mut kawa, &mut slices, offered);
    }

    #[test]
    fn gather_on_an_empty_queue_offers_nothing() {
        let mut buf = vec![0u8; 64];
        let mut kawa = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut buf)));
        let mut slices: Vec<IoSlice<'static>> = Vec::new();

        // SAFETY: as above — no mutation of `kawa` before `confirm`.
        assert_eq!(unsafe { gather(&kawa, &mut slices) }, 0);
        assert!(slices.is_empty());
        confirm(&mut kawa, &mut slices, 0);
    }

    #[test]
    fn gather_stops_at_a_delimiter() {
        let mut buf = vec![0u8; 256];
        let payload = b"abcdefgh";
        let mut kawa = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut buf)));
        kawa.storage.space()[..payload.len()].copy_from_slice(payload);
        kawa.storage.fill(payload.len());
        kawa.out
            .push_back(OutBlock::Store(Store::Slice(repr::Slice {
                start: 0,
                len: 4,
            })));
        kawa.out.push_back(OutBlock::Delimiter);
        kawa.out
            .push_back(OutBlock::Store(Store::Slice(repr::Slice {
                start: 4,
                len: 4,
            })));
        let mut slices: Vec<IoSlice<'static>> = Vec::new();

        // SAFETY: as above — no mutation of `kawa` before `confirm`.
        let offered = unsafe { gather(&kawa, &mut slices) };

        assert_eq!(offered, 4, "the delimiter bounds the offer");
        assert_eq!(gathered_bytes(&slices), b"abcd".to_vec());
        confirm(&mut kawa, &mut slices, 0);
    }

    /// `confirm` leaves the descriptor vector empty, so the next round's
    /// [`gather`] cannot append to stale references.
    ///
    /// This test does NOT pin the clear-before-consume ORDERING: it observes
    /// `io_slices` only after `confirm` has returned, and both orderings leave
    /// the vector empty there. The ordering's guard is the `debug_assert!`
    /// inside [`confirm`], a POSITIONAL check that compiles out in release: it
    /// fires if the clear is moved past it, and says nothing if clear and
    /// assert are moved together. TO SEE IT RED: in [`confirm`], move
    /// `io_slices.clear();` below `kawa.consume(size);` and leave the assert
    /// where it is.
    ///
    /// TO SEE *THIS* TEST RED: delete the `io_slices.clear();` line from
    /// [`confirm`] entirely, and its `debug_assert!`.
    #[test]
    fn confirm_leaves_no_descriptor_for_the_next_round() {
        let mut buf = vec![0u8; 256];
        let payload = b"abcdefgh";
        let mut kawa = kawa_with_out(&mut buf, payload, &[4]);
        let mut slices: Vec<IoSlice<'static>> = Vec::new();

        // SAFETY: as above — no mutation of `kawa` before `confirm`.
        unsafe { gather(&kawa, &mut slices) };
        assert!(!slices.is_empty(), "premise: the gather produced something");

        confirm(&mut kawa, &mut slices, 4);

        assert!(
            slices.is_empty(),
            "confirm must leave no descriptor for the next round"
        );
    }

    // ── Property coverage: multi-round drives across delimiters and stalls ─
    //
    // The deterministic cases above are all SINGLE-ROUND. This drives the
    // gather/confirm pair round after round over an arbitrary block split,
    // arbitrary interleaved `Delimiter`s, and an arbitrary cycle of accepted
    // sizes **including zero**, which is a `WouldBlock`.
    //
    // `drive` is the loop of a caller that writes until the socket stalls, as
    // Sōzu's `ConnectionH2::poll_write_target` does
    // (`crates/proto/src/protocol/mux/h2.rs`): it stops on a zero accept against
    // a non-zero offer. Stopping on `offered == 0` instead would skip a
    // leading `Delimiter` rather than consuming it.
    //
    // The oracle is BYTES AT A FIXED ORDER, and says nothing about the turns of
    // several streams: this module sees one at a time.
    mod partial_write_property {
        use super::*;
        use quickcheck::{quickcheck, Arbitrary, Gen, TestResult};

        /// Hard bound on drive rounds. Every round either moves bytes or pops
        /// a `Delimiter`, so termination is provable; the bound is asserted
        /// as a postcondition rather than assumed from green runs.
        const MAX_ROUNDS: usize = 512;

        #[derive(Clone, Debug)]
        struct WritePlan {
            payload: Vec<u8>,
            /// Byte offsets at which the payload is cut into blocks.
            block_splits: Vec<usize>,
            /// Block indices after which a `Delimiter` is inserted.
            delimiter_after: Vec<usize>,
            /// Bytes accepted per round, cycled. May contain 0.
            chunk_sizes: Vec<usize>,
        }

        impl Arbitrary for WritePlan {
            fn arbitrary(g: &mut Gen) -> Self {
                let len = 1 + usize::arbitrary(g) % 64;
                let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
                let block_count = 1 + usize::arbitrary(g) % 4;
                let mut block_splits: Vec<usize> = (0..block_count.saturating_sub(1))
                    .map(|_| 1 + usize::arbitrary(g) % len)
                    .collect();
                block_splits.sort_unstable();
                block_splits.dedup();
                block_splits.retain(|&s| s < len);
                let delimiter_after: Vec<usize> = (0..usize::arbitrary(g) % 3)
                    .map(|_| usize::arbitrary(g) % (block_splits.len() + 1))
                    .collect();
                // Deliberately includes 0: a zero accept is WouldBlock, and it
                // is the only input that reaches the stalled pass.
                let chunk_sizes: Vec<usize> = (0..1 + usize::arbitrary(g) % 4)
                    .map(|_| usize::arbitrary(g) % (len + 1))
                    .collect();
                WritePlan {
                    payload,
                    block_splits,
                    delimiter_after,
                    chunk_sizes,
                }
            }
        }

        fn kawa_for<'a>(buf: &'a mut [u8], plan: &WritePlan) -> Kawa<SliceBuffer<'a>> {
            let payload = &plan.payload;
            let mut kawa = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(buf)));
            kawa.storage.space()[..payload.len()].copy_from_slice(payload);
            kawa.storage.fill(payload.len());
            kawa.storage.head = payload.len();
            let mut bounds: Vec<usize> = plan.block_splits.clone();
            bounds.push(payload.len());
            let mut start = 0usize;
            for (index, &end) in bounds.iter().enumerate() {
                if end > start {
                    kawa.out
                        .push_back(OutBlock::Store(Store::Slice(repr::Slice {
                            start: start as u32,
                            len: (end - start) as u32,
                        })));
                    start = end;
                }
                if plan.delimiter_after.contains(&index) {
                    kawa.out.push_back(OutBlock::Delimiter);
                }
            }
            kawa
        }

        /// Returns the bytes handed to the shell, and whether the queue
        /// drained (false means the write stalled).
        fn drive(plan: &WritePlan) -> (Vec<u8>, bool) {
            let mut buf = vec![0u8; plan.payload.len() * 4 + 64];
            let mut kawa = kawa_for(&mut buf, plan);
            let mut slices: Vec<IoSlice<'static>> = Vec::new();
            let mut written: Vec<u8> = Vec::new();
            let mut tick = 0usize;
            let mut rounds = 0usize;
            while !kawa.out.is_empty() {
                rounds += 1;
                assert!(
                    rounds <= MAX_ROUNDS,
                    "drive must terminate within its bound"
                );
                // SAFETY: one round reads `slices` and then clears them
                // through `confirm`; `kawa` is mutated nowhere in between.
                let offered = unsafe { gather(&kawa, &mut slices) };
                let accept = plan.chunk_sizes[tick % plan.chunk_sizes.len()].min(offered);
                tick += 1;
                let mut taken = 0usize;
                for slice in slices.iter() {
                    if taken >= accept {
                        break;
                    }
                    let take = (accept - taken).min(slice.len());
                    written.extend_from_slice(&slice[..take]);
                    taken += take;
                }
                confirm(&mut kawa, &mut slices, accept);
                // A stall: nothing was accepted while bytes were pending. A
                // zero OFFER is not a stall — that is a leading `Delimiter`,
                // which `consume(0)` pops.
                if accept == 0 && offered > 0 {
                    return (written, false);
                }
            }
            (written, true)
        }

        // Whatever the block split, the delimiter placement and the accept
        // pattern, the bytes handed to the shell are a prefix of the payload —
        // never reordered, duplicated or skipped — and they are the WHOLE
        // payload exactly when the queue drained.
        //
        // TO SEE THIS RED: in `gather`, change `for block in kawa.out.iter()`
        // to `for block in kawa.out.iter().skip(1)`. The tests of `gather`
        // above fail with it: its value is the input space it covers, not
        // exclusive detection.
        quickcheck! {
            fn qc_partial_writes_preserve_the_byte_stream(plan: WritePlan) -> TestResult {
                if plan.payload.is_empty() || plan.chunk_sizes.is_empty() {
                    return TestResult::discard();
                }
                let (written, drained) = drive(&plan);
                if written.len() > plan.payload.len()
                    || written != plan.payload[..written.len()]
                {
                    return TestResult::error(
                        "the bytes handed to the shell are not a prefix of the payload",
                    );
                }
                if drained && written != plan.payload {
                    return TestResult::error(
                        "the queue drained but the payload was not fully written",
                    );
                }
                TestResult::passed()
            }
        }
    }

    /// `frame_tail` over the frames Sōzu's `H2Output`
    /// (`crates/proto/src/protocol/mux/h2_output.rs`) relies on to finish a cut
    /// one.
    mod frame_tail_cases {
        use std::io::IoSlice;

        use super::super::{frame_tail, frame_tail_walk};

        fn frame(kind: u8, flags: u8, payload: &[u8]) -> Vec<u8> {
            let len = payload.len();
            let mut frame = vec![(len >> 16) as u8, (len >> 8) as u8, len as u8, kind, flags];
            frame.extend_from_slice(&1u32.to_be_bytes());
            frame.extend_from_slice(payload);
            frame
        }

        fn tail(blocks: &[&[u8]], written: usize) -> usize {
            let slices: Vec<IoSlice> = blocks.iter().map(|block| IoSlice::new(block)).collect();
            frame_tail(&slices, written)
        }

        #[test]
        fn a_write_on_a_frame_boundary_leaves_no_tail() {
            let data = frame(0, 0, b"abcd");
            let rst = frame(3, 0, &8u32.to_be_bytes());
            assert_eq!(tail(&[&data, &rst], 0), 0);
            assert_eq!(tail(&[&data, &rst], data.len()), 0);
            assert_eq!(tail(&[&data, &rst], data.len() + rst.len()), 0);
        }

        #[test]
        fn a_write_inside_a_frame_owes_the_rest_of_that_frame_only() {
            let data = frame(0, 0, b"abcdef");
            let rst = frame(3, 0, &8u32.to_be_bytes());
            assert_eq!(tail(&[&data, &rst], 4), data.len() - 4, "inside the header");
            assert_eq!(
                tail(&[&data, &rst], 11),
                data.len() - 11,
                "inside the payload"
            );
            assert_eq!(
                tail(&[&data, &rst], data.len() + 1),
                rst.len() - 1,
                "inside the RST"
            );
        }

        #[test]
        fn a_frame_header_split_across_blocks_is_read_whole() {
            let data = frame(0, 0, b"abcdef");
            let (head, rest) = data.split_at(4);
            assert_eq!(tail(&[head, rest], 2), data.len() - 2);
            assert_eq!(tail(&[head, rest], 12), data.len() - 12);
        }

        #[test]
        fn an_empty_end_stream_data_frame_is_a_whole_frame() {
            let end = frame(0, 0x1, b"");
            assert_eq!(tail(&[&end], 5), 4);
            assert_eq!(tail(&[&end], 9), 0);
        }

        /// A peer may take frames longer than 64 KiB: each of the three octets
        /// of the length counts.
        #[test]
        fn a_long_frame_is_measured_whole() {
            let data = frame(0, 0, &[b'x'; 0x01_02_03]);
            let rst = frame(3, 0, &8u32.to_be_bytes());
            assert_eq!(tail(&[&data, &rst], 10), data.len() - 10);
        }

        /// RFC 9113 §6.10: nothing may come between a HEADERS without
        /// END_HEADERS and its last CONTINUATION, so a cut anywhere in the
        /// block, a frame boundary inside it included, owes the whole rest.
        #[test]
        fn a_cut_header_block_is_owed_up_to_end_headers() {
            let headers = frame(1, 0, b"hpack-1");
            let continuation = frame(9, 0, b"hpack-2");
            let last = frame(9, 0x4, b"hpack-3");
            let data = frame(0, 0x1, b"body");
            let blocks: [&[u8]; 4] = [&headers, &continuation, &last, &data];
            let block_len = headers.len() + continuation.len() + last.len();
            assert_eq!(tail(&blocks, 3), block_len - 3, "inside the HEADERS");
            assert_eq!(
                tail(&blocks, headers.len()),
                block_len - headers.len(),
                "on the HEADERS/CONTINUATION boundary"
            );
            assert_eq!(tail(&blocks, block_len), 0, "after END_HEADERS");
            assert_eq!(tail(&blocks, block_len + 2), data.len() - 2);
        }

        /// The walk steps past each slice at most once however many frames
        /// the queue holds: 2700 one-byte DATA frames, each a header slice and
        /// a payload slice, the shape an H1 chunked body with tiny chunks
        /// produces. The rescan-from-the-first-slice walk this replaced
        /// visited on the order of 5 × frames × slices.
        ///
        /// TO SEE THIS RED: in `frame_tail_walk`, restart the cursor from the
        /// first slice for every frame (`cursor.index = 0; cursor.offset = 0;
        /// cursor.skip(boundary);` before reading the frame header). The test
        /// then fails with `the walk stepped past 7292700 slices for 5400
        /// slices`. Verified 2026-09-27.
        #[test]
        fn the_walk_is_linear_in_the_slices() {
            const FRAMES: usize = 2700;
            let frames: Vec<Vec<u8>> = (0..FRAMES).map(|_| frame(0, 0, b"x")).collect();
            let mut blocks: Vec<&[u8]> = Vec::with_capacity(FRAMES * 2);
            for frame in &frames {
                let (head, payload) = frame.split_at(9);
                blocks.push(head);
                blocks.push(payload);
            }
            let slices: Vec<IoSlice> = blocks.iter().map(|block| IoSlice::new(block)).collect();
            let total = FRAMES * 10;

            let (tail, steps) = frame_tail_walk(&slices, total - 5);
            assert_eq!(tail, 5, "the last frame is cut 5 bytes before its end");
            assert!(
                steps <= slices.len(),
                "the walk stepped past {steps} slices for {} slices",
                slices.len()
            );
        }

        /// A store may hold nothing. The walk goes past its slice as past any
        /// other, once, wherever it stands.
        #[test]
        fn an_empty_slice_is_passed() {
            let data = frame(0, 0, b"abcdef");
            let rst = frame(3, 0, &8u32.to_be_bytes());
            let (head, rest) = data.split_at(4);
            let (header, payload) = rest.split_at(5);
            let blocks: [&[u8]; 8] = [b"", head, b"", header, b"", payload, b"", &rst];
            let total = data.len() + rst.len();
            for written in 0..=total {
                let expected = tail(&[&data, &rst], written);
                assert_eq!(tail(&blocks, written), expected, "{written} octets left");
            }
            let slices: Vec<IoSlice> = blocks.iter().map(|block| IoSlice::new(block)).collect();
            assert_eq!(frame_tail_walk(&slices, total - 1), (1, blocks.len()));
        }

        /// Frames may stand in one slice, as those of a connection that are written
        /// together do. What a cut owes is the same as with a slice for each.
        #[test]
        fn frames_may_share_a_slice() {
            let frames = [
                frame(4, 0x1, b""),
                frame(1, 0, b"hpack-1"),
                frame(9, 0x4, b"hpack-2"),
                frame(0, 0x1, b"body"),
            ];
            let apart: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
            let together = frames.concat();
            for written in 0..=together.len() {
                let expected = tail(&apart, written);
                assert_eq!(tail(&[&together], written), expected, "{written} octets");
            }
        }

        #[test]
        fn an_end_headers_headers_frame_closes_its_block() {
            let headers = frame(1, 0x4 | 0x1, b"hpack");
            let rst = frame(3, 0, &8u32.to_be_bytes());
            assert_eq!(tail(&[&headers, &rst], headers.len()), 0);
        }
    }

    /// A peer may take frames longer than 64 KiB: each of the three octets of the
    /// length counts.
    #[test]
    fn queued_data_payload_measures_a_long_frame() {
        let mut frame = vec![1, 2, 3, 0, 0, 0, 0, 0, 1];
        frame.resize(frame.len() + 0x01_02_03, b'x');
        let mut buf = vec![0u8; frame.len()];
        let kawa = kawa_with_out(&mut buf, &frame, &[]);
        assert_eq!(queued_data_payload(&kawa), 0x01_02_03);
    }

    /// A HEADERS frame may hold no octet of its field block, all of it being in
    /// the CONTINUATION frames behind.
    #[test]
    fn holds_header_frame_finds_an_empty_one() {
        let mut buf = vec![0u8; 64];
        let kawa = kawa_with_out(&mut buf, &[0, 0, 0, 1, 1, 0, 0, 0, 1], &[]);
        assert!(holds_header_frame(&kawa));
    }

    /// It is found in front of other frames too: the walk stops there.
    #[test]
    fn holds_header_frame_finds_an_empty_one_in_front_of_data() {
        let headers = [0, 0, 0, 1, 4, 0, 0, 0, 1];
        let data = [0, 0, 1, 0, 0, 0, 0, 0, 1, b'a'];
        let mut buf = vec![0u8; 64];
        let kawa = kawa_with_out(&mut buf, &[&headers[..], &data].concat(), &[]);
        assert!(holds_header_frame(&kawa));
    }

    /// An empty frame does not end the walk: what is queued behind it counts too.
    #[test]
    fn the_walk_goes_on_behind_an_empty_frame() {
        let empty = [0, 0, 0, 0, 0, 0, 0, 0, 1];
        let data = [0, 0, 3, 0, 0, 0, 0, 0, 1, b'a', b'b', b'c'];
        let trailers = [0, 0, 1, 1, 5, 0, 0, 0, 1, 0x88];
        let mut buf = vec![0u8; 64];
        let kawa = kawa_with_out(&mut buf, &[&empty[..], &data, &trailers].concat(), &[]);
        assert_eq!(queued_data_payload(&kawa), 3);
        assert!(holds_header_frame(&kawa));
    }

    /// `holds_header_frame` finds a field block behind DATA frames, split
    /// across stores anywhere, and answers `false` for DATA and RST_STREAM
    /// alone (sozu-proxy/sozu#1627).
    #[test]
    fn holds_header_frame_finds_a_block_behind_other_frames() {
        let data = [0, 0, 3, 0, 0, 0, 0, 0, 1, b'a', b'b', b'c'];
        let rst = [0, 0, 4, 3, 0, 0, 0, 0, 1, 0, 0, 0, 8];
        let trailers = [0, 0, 1, 1, 5, 0, 0, 0, 1, 0x88];
        let mut frames = Vec::new();
        frames.extend_from_slice(&data);
        frames.extend_from_slice(&rst);
        let no_block = frames.len();
        frames.extend_from_slice(&trailers);
        for cut in 1..frames.len() {
            let mut buf = vec![0u8; 64];
            let kawa = kawa_with_out(&mut buf, &frames, &[cut]);
            let before = crate::test_allocations::allocations();
            assert!(holds_header_frame(&kawa), "cut at {cut}");
            assert_eq!(
                crate::test_allocations::allocations() - before,
                0,
                "the walk allocates nothing"
            );
        }
        for cut in 1..no_block {
            let mut buf = vec![0u8; 64];
            let kawa = kawa_with_out(&mut buf, &frames[..no_block], &[cut]);
            assert!(!holds_header_frame(&kawa), "cut at {cut}");
        }
        let mut buf = vec![0u8; 64];
        let kawa = kawa_with_out(&mut buf, &data[..5], &[]);
        assert!(
            holds_header_frame(&kawa),
            "a cut frame answers the safe side"
        );
    }

    /// `queued_data_payload` sums the payload of every DATA frame the queue
    /// holds, however the blocks split the frames, counts no other frame
    /// type and no frame header, and allocates nothing
    /// (sozu-proxy/sozu#1641).
    #[test]
    fn queued_data_payload_counts_only_data_payload_octets() {
        let data = [0, 0, 3, 0, 0, 0, 0, 0, 1, b'a', b'b', b'c'];
        let rst = [0, 0, 4, 3, 0, 0, 0, 0, 1, 0, 0, 0, 8];
        let trailers = [0, 0, 1, 1, 5, 0, 0, 0, 1, 0x88];
        let more = [0, 0, 5, 0, 0, 0, 0, 0, 1, b'd', b'e', b'f', b'g', b'h'];
        let end = [0, 0, 0, 0, 1, 0, 0, 0, 1];
        let mut frames = Vec::new();
        for frame in [&data[..], &rst, &trailers, &more, &end] {
            frames.extend_from_slice(frame);
        }
        for cut in 1..frames.len() {
            let mut buf = vec![0u8; 64];
            let kawa = kawa_with_out(&mut buf, &frames, &[cut]);
            let before = crate::test_allocations::allocations();
            assert_eq!(queued_data_payload(&kawa), 3 + 5, "cut at {cut}");
            assert_eq!(
                crate::test_allocations::allocations() - before,
                0,
                "the walk allocates nothing"
            );
        }
        let mut buf = vec![0u8; 64];
        let kawa = kawa_with_out(&mut buf, &rst, &[]);
        assert_eq!(queued_data_payload(&kawa), 0, "no DATA, no credit");
    }
}
