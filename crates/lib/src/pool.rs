/// experimental module to measure buffer pool usage
///
/// this allows us to track how many buffers are used through the
/// buffers.count metric.
///
/// Right now, we wrap the `pool` crate, but we might write a different
/// buffer pool in the future, so this module will still be useful to
/// test the differences
use std::{
    cmp,
    io::{self, Read, Write},
    ops, ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::metrics::names;

static BUFFER_COUNT: AtomicUsize = AtomicUsize::new(0);

pub struct Pool {
    pub inner: poule::Pool<BufferMetadata>,
    pub buffer_size: usize,
    /// How many buffers to lend before asking the system again for the memory
    /// that it refused. See [`Self::ceiling`].
    loans_before_growth: usize,
}

impl Pool {
    pub fn with_capacity(minimum: usize, maximum: usize, buffer_size: usize) -> Pool {
        debug_assert!(
            minimum <= maximum,
            "pool minimum ({minimum}) must not exceed maximum ({maximum})"
        );
        let mut inner = poule::Pool::with_extra(maximum, buffer_size);
        inner.grow_to(minimum);
        let pool = Pool {
            inner,
            buffer_size,
            loans_before_growth: 0,
        };
        // Post-condition: a fresh pool hands out nothing and respects its
        // capacity ceiling. `grow_to(minimum)` may pre-allocate, but never
        // beyond `maximum`, and nothing is checked out yet.
        debug_assert_eq!(pool.inner.used(), 0, "a fresh pool has nothing checked out");
        debug_assert!(
            pool.inner.capacity() <= maximum,
            "grown capacity must never exceed the configured maximum"
        );
        #[cfg(debug_assertions)]
        pool.check_invariants();
        pool
    }

    /// Buffers that can still be checked out before [`Self::checkout`]
    /// refuses: the pool's `ceiling` less what is checked out
    /// now. Capacity the pool has not grown to yet counts as available, since
    /// `checkout` grows the pool on demand up to that ceiling.
    pub fn available(&self) -> usize {
        let used = self.inner.used();
        let ceiling = self.ceiling();
        debug_assert!(
            used <= ceiling,
            "{used} buffers checked out of a pool capped at {ceiling}"
        );
        ceiling - used
    }

    /// How many buffers can be checked out at once: `max_buffers`, or the
    /// buffers there are once the system has refused the memory for more.
    ///
    /// The pool asks again after as many loans as it has buffers, rather than
    /// for each connection of a flood. With all its buffers back, its ceiling
    /// is `max_buffers` again: a pool of one buffer, too few for a session,
    /// would otherwise keep the accept gate closed forever.
    pub(crate) fn ceiling(&self) -> usize {
        if self.loans_before_growth > 0 && self.inner.used() > 0 {
            self.inner.capacity()
        } else {
            self.inner.maximum_capacity()
        }
    }

    /// Puts the pool in the state where the system refused it memory.
    #[cfg(test)]
    pub(crate) fn refuse_growth(&mut self) {
        self.loans_before_growth = self.inner.capacity();
    }

    pub fn checkout(&mut self) -> Option<Checkout> {
        // Pre-condition: the accounting invariant holds on entry.
        #[cfg(debug_assertions)]
        self.check_invariants();
        // Snapshot used-count before any growth or checkout so the
        // post-conditions can assert the exact delta.
        let used_before = self.inner.used();

        let (current, ceiling) = (self.inner.capacity(), self.ceiling());
        if used_before < current {
            self.loans_before_growth = self.loans_before_growth.saturating_sub(1);
        } else if current < ceiling {
            // Twice zero is zero: a pool that preallocates nothing
            // (`min_buffers = 0`) starts with one buffer.
            let grown = cmp::min(cmp::max(current * 2, 1), ceiling);
            debug!("growing pool capacity from {} to {}", current, grown);
            if let Err(reason) = self.inner.try_grow_to(grown) {
                error!(
                    "no memory to grow the buffer pool from {} to {} buffers of {} bytes: {}",
                    current, grown, self.buffer_size, reason
                );
                self.loans_before_growth = cmp::max(current, 1);
            }
        }
        let capacity = self.buffer_size;
        let buffer_size = self.buffer_size;
        let result = self
            .inner
            .checkout(|| {
                trace!("initializing a buffer with capacity {}", capacity);
                BufferMetadata::new()
            })
            .map(|c| {
                let old_buffer_count = BUFFER_COUNT.fetch_add(1, Ordering::SeqCst);
                gauge!(names::buffer::IN_USE, old_buffer_count + 1);
                Checkout { inner: c }
            });

        match &result {
            Some(checkout) => {
                // A successful checkout consumes exactly one slot: the pool's
                // used-count rose by one and never exceeded the live capacity.
                debug_assert_eq!(
                    self.inner.used(),
                    used_before + 1,
                    "a successful checkout must increment used-count by exactly 1"
                );
                debug_assert!(
                    self.inner.used() <= self.inner.capacity(),
                    "used-count must never exceed the pool capacity"
                );
                // The handed-out buffer must carry at least the configured size
                // (poule rounds the per-entry extra up to `align_of::<Entry>`, so
                // capacity equals buffer_size only when it is already aligned —
                // the default 16393 rounds to 16400) and start empty
                // (position == end == 0 from `BufferMetadata::new`).
                debug_assert!(
                    checkout.capacity() >= buffer_size,
                    "a checked-out buffer must hold at least the configured buffer size"
                );
                debug_assert_eq!(
                    checkout.available_data(),
                    0,
                    "a freshly checked-out buffer must hold no data"
                );
            }
            None => {
                // Exhaustion is graceful (never a panic): the used-count must
                // be unchanged on the failure path. The pool was at its hard
                // ceiling, so capacity equals maximum_capacity, or the system
                // refused the memory to grow it.
                debug_assert_eq!(
                    self.inner.used(),
                    used_before,
                    "a failed checkout must not change the used-count"
                );
                debug_assert!(
                    self.inner.capacity() == self.inner.maximum_capacity()
                        || self.loans_before_growth > 0,
                    "checkout only fails once the pool is grown to its maximum, \
                     or when the system refuses the memory to grow it"
                );
            }
        }

        // Post-condition: the accounting invariant still holds on exit.
        #[cfg(debug_assertions)]
        self.check_invariants();
        result
    }

    /// Full accounting-invariant sweep for the buffer pool, used as a
    /// `debug_assert!`-guarded pre/post-condition on every public mutating
    /// method. Encodes the `available + checked_out == capacity` contract in
    /// terms of `poule`'s accounting: the number of checked-out buffers
    /// (`used`) plus the number still available equals the live capacity, and
    /// capacity stays bounded by the configured hard maximum. Compiled out
    /// entirely in release.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        let used = self.inner.used();
        let capacity = self.inner.capacity();
        let maximum = self.inner.maximum_capacity();

        // `available + checked_out == capacity`: every slot in the live
        // capacity is either checked out or available, never both, never lost.
        debug_assert!(
            used <= capacity,
            "checked-out buffers ({used}) must never exceed live capacity ({capacity})"
        );
        let available = capacity - used;
        debug_assert_eq!(
            available + used,
            capacity,
            "available ({available}) + checked_out ({used}) must equal capacity ({capacity})"
        );

        // Capacity grows lazily but is hard-bounded by the configured maximum.
        debug_assert!(
            capacity <= maximum,
            "live capacity ({capacity}) must never exceed maximum_capacity ({maximum})"
        );
    }
}

impl ops::Deref for Pool {
    type Target = poule::Pool<BufferMetadata>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl ops::DerefMut for Pool {
    fn deref_mut(&mut self) -> &mut poule::Pool<BufferMetadata> {
        &mut self.inner
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct BufferMetadata {
    position: usize,
    end: usize,
}

impl Default for BufferMetadata {
    fn default() -> Self {
        Self::new()
    }
}

impl BufferMetadata {
    pub fn new() -> BufferMetadata {
        BufferMetadata {
            position: 0,
            end: 0,
        }
    }
}

pub struct Checkout {
    pub inner: poule::Checkout<BufferMetadata>,
}

/*
impl ops::Deref for Checkout {
    type Target = poule::Checkout<BufferMetadata>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl ops::DerefMut for Checkout {
    fn deref_mut(&mut self) -> &mut poule::Checkout<BufferMetadata> {
        &mut self.inner
    }
}
*/

impl Drop for Checkout {
    fn drop(&mut self) {
        // The next session to check this buffer out must not find the bytes
        // of this one in it. `position` and `end` only bound what *this*
        // wrapper wrote: kawa writes anywhere in the buffer through the
        // `kawa::AsBuffer` impl for `Checkout`
        // (`crates/lib/src/protocol/kawa_h1/mod.rs`), with positions of its own
        // that this wrapper never sees, so the whole buffer is
        // cleared rather than a high-water mark. It runs before the `inner`
        // field drops, which is what hands the entry back to the pool. The
        // memory stays reachable from the pool afterwards, so the store
        // cannot be elided as dead.
        self.inner.extra_mut().fill(0);

        let old_buffer_count = BUFFER_COUNT.fetch_sub(1, Ordering::SeqCst);
        // Gauge-underflow guard: every live `Checkout` was paired with a
        // `fetch_add(1)` at checkout time, so the global in-use counter must
        // be strictly positive when one is dropped. A zero here means a
        // double-checkin or an unbalanced add/sub — a real accounting bug, not
        // a rounding issue. `fetch_sub` wraps in release; the assert makes the
        // violation loud in debug/test/fuzz.
        debug_assert!(
            old_buffer_count >= 1,
            "buffer in-use gauge underflow on checkin: count was {old_buffer_count} before decrement"
        );
        gauge!(names::buffer::IN_USE, old_buffer_count - 1);
    }
}

impl Checkout {
    pub fn available_data(&self) -> usize {
        self.inner.end - self.inner.position
    }

    pub fn available_space(&self) -> usize {
        self.capacity() - self.inner.end
    }

    pub fn capacity(&self) -> usize {
        self.inner.extra().len()
    }

    pub fn empty(&self) -> bool {
        self.inner.position == self.inner.end
    }

    /// Internal buffer-window invariant: `position <= end <= capacity`. The
    /// occupied window `[position, end)` is the live data; everything outside
    /// it is free space. Used as a `debug_assert!`-guarded pre/post-condition
    /// on the slice-mutating methods. Compiled out in release.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        let position = self.inner.position;
        let end = self.inner.end;
        let capacity = self.capacity();
        debug_assert!(
            position <= end,
            "buffer position ({position}) must not pass end ({end})"
        );
        debug_assert!(
            end <= capacity,
            "buffer end ({end}) must not exceed capacity ({capacity})"
        );
        // consumed-prefix + available_data + available_space == capacity:
        // the three regions partition the buffer with no overlap or loss.
        debug_assert_eq!(
            position + self.available_data() + self.available_space(),
            capacity,
            "consumed prefix + available data + free space must tile the whole buffer"
        );
    }

    pub fn consume(&mut self, count: usize) -> usize {
        #[cfg(debug_assertions)]
        self.check_invariants();
        let available_before = self.available_data();
        let cnt = cmp::min(count, available_before);
        // `consume` can never advance past the available data — `cnt` is
        // clamped above, so this read can never underflow `available_data`.
        debug_assert!(
            cnt <= available_before,
            "consume count ({cnt}) must not exceed available data ({available_before})"
        );
        self.inner.position += cnt;
        if self.inner.position > self.capacity() / 2 {
            //trace!("consume shift: pos {}, end {}", self.position, self.end);
            self.shift();
        }
        // Post-condition: exactly `cnt` bytes left the readable window (a
        // shift relocates but does not change `available_data`).
        debug_assert_eq!(
            self.available_data(),
            available_before - cnt,
            "consume must shrink available data by exactly the consumed count"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
        cnt
    }

    pub fn fill(&mut self, count: usize) -> usize {
        #[cfg(debug_assertions)]
        self.check_invariants();
        let data_before = self.available_data();
        let space_before = self.available_space();
        let cnt = cmp::min(count, space_before);
        // `fill` can never claim more than the free space — `cnt` is clamped,
        // so advancing `end` by `cnt` can never overrun the buffer.
        debug_assert!(
            cnt <= space_before,
            "fill count ({cnt}) must not exceed available space ({space_before})"
        );
        self.inner.end += cnt;
        if self.available_space() < self.available_data() + cnt {
            //trace!("fill shift: pos {}, end {}", self.position, self.end);
            self.shift();
        }
        // Post-condition: exactly `cnt` bytes entered the readable window (a
        // shift relocates but does not change `available_data`).
        debug_assert_eq!(
            self.available_data(),
            data_before + cnt,
            "fill must grow available data by exactly the filled count"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
        cnt
    }

    pub fn reset(&mut self) {
        self.inner.position = 0;
        self.inner.end = 0;
        // Post-condition: a reset buffer is empty and offers its full
        // capacity as free space.
        debug_assert_eq!(self.available_data(), 0, "reset must empty the buffer");
        debug_assert_eq!(
            self.available_space(),
            self.capacity(),
            "reset must restore the full capacity as free space"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    pub fn sync(&mut self, end: usize, position: usize) {
        // Pre-condition: the caller must supply a coherent window —
        // `position <= end <= capacity`. `sync` restores a previously valid
        // window (e.g. after a `Vec`-backed parse), so a violation here is a
        // caller logic bug, not network input.
        debug_assert!(
            position <= end,
            "sync position ({position}) must not pass end ({end})"
        );
        debug_assert!(
            end <= self.capacity(),
            "sync end ({end}) must not exceed capacity ({})",
            self.capacity()
        );
        self.inner.position = position;
        self.inner.end = end;
        // Post-condition: the readable window matches the requested span.
        debug_assert_eq!(
            self.available_data(),
            end - position,
            "sync must expose exactly end - position readable bytes"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    pub fn data(&self) -> &[u8] {
        &self.inner.extra()[self.inner.position..self.inner.end]
    }

    pub fn space(&mut self) -> &mut [u8] {
        let range = self.inner.end..self.capacity();
        &mut self.inner.extra_mut()[range]
    }

    pub fn shift(&mut self) {
        #[cfg(debug_assertions)]
        self.check_invariants();
        let pos = self.inner.position;
        let end = self.inner.end;
        let data_before = self.available_data();
        if pos > 0 {
            // SAFETY: src and dst point into the same checkout buffer
            // (`self.inner.extra`); the slice indexing above bounds-checks
            // both ranges (`pos..end` and `..length`) against the live
            // buffer length. `ptr::copy` is overlap-safe.
            unsafe {
                let length = end - pos;
                ptr::copy(
                    self.inner.extra()[pos..end].as_ptr(),
                    self.inner.extra_mut()[..length].as_mut_ptr(),
                    length,
                );
                self.inner.position = 0;
                self.inner.end = length;
            }
        }
        // Post-condition: shift relocates the readable window to the front but
        // never changes how many bytes are readable.
        debug_assert_eq!(
            self.available_data(),
            data_before,
            "shift must preserve the amount of readable data"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Removes `length` bytes, `start` bytes into the readable data, and
    /// closes the gap. Returns the amount of readable data left, or `None`,
    /// with the buffer untouched, unless the removed range ends strictly
    /// before the end of the readable data.
    pub fn delete_slice(&mut self, start: usize, length: usize) -> Option<usize> {
        #[cfg(debug_assertions)]
        self.check_invariants();
        let data_before = self.available_data();
        let in_range = start
            .checked_add(length)
            .is_some_and(|deleted_end| deleted_end < data_before);
        if !in_range {
            // Out-of-range deletes are a graceful no-op: nothing changed.
            debug_assert_eq!(
                self.available_data(),
                data_before,
                "rejected delete_slice must not mutate the buffer"
            );
            return None;
        }

        let begin = self.inner.position + start;
        let end = self.inner.end;
        // Pre-condition: the deleted range and the tail behind it both lie in
        // the readable window (guaranteed by the early-return above).
        debug_assert!(
            begin + length < end,
            "delete_slice range must end before the readable data does"
        );
        // `copy_within` checks both ranges against the buffer and allows them
        // to overlap.
        self.inner
            .extra_mut()
            .copy_within(begin + length..end, begin);
        self.inner.end = end - length;
        // Post-condition: removing `length` bytes from the middle shrinks the
        // readable window by exactly `length`.
        debug_assert_eq!(
            self.available_data(),
            data_before - length,
            "delete_slice must shrink available data by exactly the deleted length"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
        Some(self.available_data())
    }

    /// Replaces the `length` bytes found `start` bytes into the readable data
    /// with `data`, moving what follows them down or up. Returns the new
    /// amount of readable data, or `None`, with the buffer untouched, when
    /// the replaced range is not entirely readable data or when a longer
    /// `data` would push the end of the readable data past the capacity.
    pub fn replace_slice(&mut self, data: &[u8], start: usize, length: usize) -> Option<usize> {
        #[cfg(debug_assertions)]
        self.check_invariants();
        let data_before = self.available_data();
        let data_len = data.len();
        let in_range = start
            .checked_add(length)
            .is_some_and(|replaced_end| replaced_end <= data_before);
        // A longer replacement moves the tail up by `data_len - length`. The
        // tail must still end inside the buffer: checking where `data` ends
        // is not enough, the tail ends later.
        let fits = data_len <= length || data_len - length <= self.available_space();
        if !in_range || !fits {
            // Rejected replace is a graceful no-op.
            debug_assert_eq!(
                self.available_data(),
                data_before,
                "rejected replace_slice must not mutate the buffer"
            );
            return None;
        }

        // `start` counts from the first readable byte, never from the start
        // of the buffer.
        let begin = self.inner.position + start;
        let end = self.inner.end;
        let slice_end = begin + data_len;
        let next_end = end - length + data_len;
        // Pre-conditions: the replaced window lies within the readable data,
        // and the replacement with the tail behind it fits the buffer (both
        // guaranteed by the early-return above).
        debug_assert!(
            begin + length <= end,
            "replace_slice window [{start}, {}) must lie within available data ({data_before})",
            start + length
        );
        debug_assert!(
            slice_end <= next_end && next_end <= self.capacity(),
            "replace_slice must keep the replacement and its tail inside the buffer"
        );
        // The tail goes first, to where the replacement will end, then the
        // replacement is written before it. `copy_within` checks both ranges
        // against the buffer and allows them to overlap.
        let memory = self.inner.extra_mut();
        memory.copy_within(begin + length..end, slice_end);
        memory[begin..slice_end].copy_from_slice(data);
        self.inner.end = next_end;
        // Post-condition: the readable window grew/shrank by exactly the net
        // difference between the inserted data and the replaced span.
        debug_assert_eq!(
            self.available_data() + length,
            data_before + data_len,
            "replace_slice must change available data by exactly data_len - length"
        );
        #[cfg(debug_assertions)]
        self.check_invariants();
        Some(self.available_data())
    }

    /// Inserts `data`, `start` bytes into the readable data, moving what
    /// follows up. Returns the new amount of readable data, or `None`, with
    /// the buffer untouched, when `start` is past the readable data or `data`
    /// does not fit the free space.
    pub fn insert_slice(&mut self, data: &[u8], start: usize) -> Option<usize> {
        let data_before = self.available_data();
        let inserted = self.replace_slice(data, start, 0);
        // Post-condition: an insert either grows the readable window by
        // exactly `data.len()`, or is refused and leaves it as it was.
        debug_assert_eq!(
            self.available_data(),
            data_before + inserted.map_or(0, |_| data.len()),
            "insert_slice must grow available data by the inserted length, or not at all"
        );
        debug_assert!(
            inserted.is_none() || start <= data_before,
            "insert_slice start ({start}) must lie within available data ({data_before})"
        );
        inserted
    }
}

impl Write for Checkout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.space().write(buf) {
            Ok(size) => {
                self.fill(size);
                Ok(size)
            }
            err => err,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for Checkout {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.data().read(buf)?;
        // `consume` also makes room: an empty buffer can always be filled.
        Ok(self.consume(len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Helper: create a Pool and return it directly.
    fn create_test_pool(buffer_size: usize, max_count: usize) -> Pool {
        Pool::with_capacity(max_count, max_count, buffer_size)
    }

    /// Helper: checkout a buffer and write initial content into it.
    fn checkout_with_data(pool: &mut Pool, data: &[u8]) -> Checkout {
        let mut buf = pool.checkout().expect("checkout should succeed");
        let n = buf.write(data).expect("write should succeed");
        assert_eq!(n, data.len(), "all bytes should be written");
        buf
    }

    // -----------------------------------------------------------------------
    // Pool checkout / checkin lifecycle
    // -----------------------------------------------------------------------

    #[test]
    fn test_pool_checkout_returns_buffer() {
        let mut pool = create_test_pool(1024, 2);
        let buf = pool.checkout();
        assert!(
            buf.is_some(),
            "first checkout from a fresh pool must succeed"
        );
        let buf = buf.unwrap();
        assert_eq!(buf.capacity(), 1024);
        assert_eq!(buf.available_data(), 0);
        assert_eq!(buf.available_space(), 1024);
    }

    #[test]
    fn test_pool_checkin_on_drop() {
        let mut pool = create_test_pool(128, 1);
        {
            let _buf = pool.checkout().expect("checkout should succeed");
            assert_eq!(pool.inner.used(), 1);
        }
        assert_eq!(pool.inner.used(), 0);
        let buf2 = pool.checkout();
        assert!(buf2.is_some(), "checkout after checkin should succeed");
    }

    #[test]
    fn test_pool_auto_grow() {
        let mut pool = Pool::with_capacity(1, 4, 256);
        let _b1 = pool.checkout().expect("first checkout");
        let _b2 = pool.checkout().expect("second checkout triggers growth");
        let _b3 = pool.checkout().expect("third checkout");
    }

    /// `min_buffers = 0` preallocates nothing. The pool used to double that
    /// zero, and never lent a buffer.
    #[test]
    fn a_pool_that_preallocates_nothing_lends_up_to_its_maximum() {
        let mut pool = Pool::with_capacity(0, 3, 256);
        assert_eq!(pool.available(), 3);
        let lent: Vec<Checkout> = std::iter::from_fn(|| pool.checkout()).collect();
        assert_eq!(lent.len(), 3);
        assert_eq!(pool.available(), 0);
    }

    /// Checks a buffer out of a one-buffer pool, so that the same memory comes
    /// back every time, and hands back the buffer with the address of its
    /// memory.
    fn checkout_only_buffer(pool: &mut Pool) -> (Checkout, *const u8) {
        let buf = pool.checkout().expect("the only buffer must be free");
        let address = buf.inner.extra().as_ptr();
        (buf, address)
    }

    #[test]
    fn a_returned_buffer_keeps_none_of_the_bytes_written_through_it() {
        let mut pool = create_test_pool(1024, 1);
        let (mut buf, address) = checkout_only_buffer(&mut pool);
        let capacity = buf.capacity();

        // Bytes that are still readable when the buffer is returned, bytes
        // already consumed, and bytes left behind by a shift.
        let secret = vec![b's'; capacity];
        assert_eq!(buf.write(&secret).unwrap(), capacity);
        buf.consume(capacity / 2 + 1);
        assert_eq!(buf.write(b"tail").unwrap(), 4);
        assert!(
            buf.inner.extra().iter().all(|byte| *byte != 0),
            "every byte of the buffer must have been written before it is returned"
        );
        drop(buf);

        let (buf, again) = checkout_only_buffer(&mut pool);
        assert_eq!(
            again, address,
            "a one-buffer pool hands back the same memory"
        );
        assert!(
            buf.inner.extra().iter().all(|byte| *byte == 0),
            "a buffer must come back from the pool cleared"
        );
    }

    #[test]
    fn a_returned_buffer_keeps_none_of_the_bytes_kawa_wrote_into_it() {
        let mut pool = create_test_pool(1024, 1);
        let (buf, address) = checkout_only_buffer(&mut pool);

        // kawa reaches the memory through `AsBuffer`, with positions of its
        // own: the wrapper's window stays empty while kawa fills the buffer
        // to its last byte.
        let mut storage = kawa::Buffer::new(buf);
        let capacity = storage.capacity();
        storage.space().fill(b'k');
        assert_eq!(storage.fill(capacity), capacity);
        assert_eq!(storage.available_data(), capacity);
        assert_eq!(
            storage.buffer.available_data(),
            0,
            "the wrapper does not see what kawa writes"
        );
        drop(storage);

        let (buf, again) = checkout_only_buffer(&mut pool);
        assert_eq!(
            again, address,
            "a one-buffer pool hands back the same memory"
        );
        assert!(
            buf.inner.extra().iter().all(|byte| *byte == 0),
            "a buffer kawa wrote into must come back from the pool cleared"
        );
    }

    // -----------------------------------------------------------------------
    // Write / Read trait impls
    // -----------------------------------------------------------------------

    #[test]
    fn test_checkout_write_and_read_data() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = pool.checkout().unwrap();

        let payload = b"hello world";
        let written = buf.write(payload).unwrap();
        assert_eq!(written, payload.len());
        assert_eq!(buf.available_data(), payload.len());
        assert_eq!(buf.data(), payload);
    }

    #[test]
    fn test_checkout_read_trait() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello");

        let mut out = [0u8; 5];
        let n = buf.read(&mut out).unwrap();
        assert_eq!(n, 5);
        assert_eq!(&out, b"hello");
    }

    /// `Read` used to leave the free space where it was, behind the bytes that
    /// it gave: a buffer that had been full was empty, and had no room.
    #[test]
    fn a_buffer_that_was_full_has_room_once_it_is_read() {
        let mut pool = create_test_pool(64, 1);
        let mut buf = checkout_with_data(&mut pool, &[b'x'; 64]);
        assert_eq!(buf.available_space(), 0);

        let mut out = [0u8; 64];
        assert_eq!(buf.read(&mut out).unwrap(), 64);
        assert_eq!(out, [b'x'; 64]);
        assert!(buf.empty());
        assert_eq!(buf.write(b"more").unwrap(), 4);
        assert_eq!(buf.data(), b"more");
    }

    #[test]
    fn test_consume_and_fill() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"abcdefghij");

        let consumed = buf.consume(3);
        assert_eq!(consumed, 3);
        assert_eq!(buf.data(), b"defghij");
        assert_eq!(buf.available_data(), 7);

        let filled = buf.fill(0);
        assert_eq!(filled, 0);
    }

    #[test]
    fn test_empty() {
        let mut pool = create_test_pool(64, 2);
        let buf = pool.checkout().unwrap();
        assert!(buf.empty(), "freshly checked-out buffer should be empty");
    }

    #[test]
    fn test_reset() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"data");
        assert!(!buf.empty());

        buf.reset();
        assert!(buf.empty());
        assert_eq!(buf.available_data(), 0);
    }

    #[test]
    fn test_sync() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello world");
        buf.sync(5, 2);
        assert_eq!(buf.available_data(), 3);
    }

    // -----------------------------------------------------------------------
    // shift() -- unsafe ptr::copy
    // -----------------------------------------------------------------------

    #[test]
    fn test_shift_moves_data_to_start() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello world");

        buf.inner.position = 5;
        assert_eq!(buf.data(), b" world");

        buf.shift();
        assert_eq!(buf.inner.position, 0);
        assert_eq!(buf.inner.end, 6);
        assert_eq!(buf.data(), b" world");
    }

    #[test]
    fn test_shift_noop_when_position_zero() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello");

        assert_eq!(buf.inner.position, 0);
        buf.shift();
        assert_eq!(buf.data(), b"hello");
        assert_eq!(buf.inner.position, 0);
        assert_eq!(buf.inner.end, 5);
    }

    #[test]
    fn test_consume_triggers_auto_shift() {
        let mut pool = create_test_pool(256, 2);
        let mut buf = pool.checkout().unwrap();
        let capacity = buf.capacity();

        let fill_count = capacity / 2 + 2;
        let data: Vec<u8> = (0..fill_count as u8).collect();
        let written = buf.write(&data).unwrap();
        assert_eq!(written, fill_count);

        let consume_count = capacity / 2 + 1;
        buf.consume(consume_count);

        assert_eq!(buf.inner.position, 0);
        let remaining = fill_count - consume_count;
        assert_eq!(buf.available_data(), remaining);
    }

    // -----------------------------------------------------------------------
    // delete_slice()
    // -----------------------------------------------------------------------

    #[test]
    fn test_delete_slice_middle() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello world!");

        let result = buf.delete_slice(3, 5);
        assert!(result.is_some());
        assert_eq!(buf.data(), b"helrld!");
    }

    #[test]
    fn test_delete_slice_from_start() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello world!");

        let result = buf.delete_slice(0, 3);
        assert!(result.is_some());
        assert_eq!(buf.data(), b"lo world!");
    }

    #[test]
    fn test_delete_slice_near_end() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello world!");

        let result = buf.delete_slice(7, 4);
        assert!(result.is_some());
        assert_eq!(buf.data(), b"hello w!");
    }

    #[test]
    fn test_delete_slice_out_of_bounds_returns_none() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello");

        let result = buf.delete_slice(0, 5);
        assert!(result.is_none());

        let result = buf.delete_slice(3, 5);
        assert!(result.is_none());
    }

    #[test]
    fn test_delete_slice_single_byte() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"abcd");

        let result = buf.delete_slice(1, 1);
        assert!(result.is_some());
        assert_eq!(buf.data(), b"acd");
    }

    // -----------------------------------------------------------------------
    // replace_slice()
    // -----------------------------------------------------------------------

    #[test]
    fn test_replace_slice_same_size() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello world");

        let result = buf.replace_slice(b"earth", 6, 5);
        assert!(result.is_some());
        assert_eq!(buf.data(), b"hello earth");
    }

    #[test]
    fn test_replace_slice_shrink() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello world");

        let result = buf.replace_slice(b"hi", 6, 5);
        assert!(result.is_some());
        assert_eq!(buf.data(), b"hello hi");
    }

    #[test]
    fn test_replace_slice_grow() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello world");

        let result = buf.replace_slice(b"universe", 6, 5);
        assert!(result.is_some());
        assert_eq!(buf.data(), b"hello universe");
    }

    #[test]
    fn test_replace_slice_at_start() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello world");

        let result = buf.replace_slice(b"hey", 0, 5);
        assert!(result.is_some());
        assert_eq!(buf.data(), b"hey world");
    }

    #[test]
    fn test_replace_slice_out_of_bounds_returns_none() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello");

        let result = buf.replace_slice(b"x", 4, 5);
        assert!(result.is_none());
    }

    #[test]
    fn test_replace_slice_exceeds_data_bounds_returns_none() {
        let mut pool = create_test_pool(256, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello");

        let result = buf.replace_slice(b"xyz", 3, 5);
        assert!(result.is_none());
    }

    #[test]
    fn test_replace_slice_replacement_exceeds_capacity_returns_none() {
        let mut pool = create_test_pool(256, 2);
        let mut buf = pool.checkout().unwrap();
        let capacity = buf.capacity();

        let data = vec![b'x'; capacity];
        let written = buf.write(&data).unwrap();
        assert_eq!(written, capacity);

        buf.inner.position = capacity - 2;
        assert_eq!(buf.available_data(), 2);

        // position + start + data_len = (capacity-2) + 0 + 5 = capacity+3 > capacity
        let result = buf.replace_slice(b"abcde", 0, 1);
        assert!(result.is_none());
    }

    // -----------------------------------------------------------------------
    // insert_slice()
    // -----------------------------------------------------------------------

    #[test]
    fn test_insert_slice_at_start() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"world");

        let result = buf.insert_slice(b"hello ", 0);
        assert!(result.is_some());
        assert_eq!(buf.data(), b"hello world");
    }

    #[test]
    fn test_insert_slice_in_middle() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"helo");

        let result = buf.insert_slice(b"l", 2);
        assert!(result.is_some());
        assert_eq!(buf.data(), b"hello");
    }

    #[test]
    fn test_insert_slice_at_end() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello");

        let result = buf.insert_slice(b" world", 5);
        assert!(result.is_some());
        assert_eq!(buf.data(), b"hello world");
    }

    #[test]
    fn test_insert_slice_exceeds_capacity_returns_none() {
        let mut pool = create_test_pool(256, 2);
        let mut buf = pool.checkout().unwrap();
        let capacity = buf.capacity();

        let data = vec![b'x'; capacity];
        let written = buf.write(&data).unwrap();
        assert_eq!(written, capacity);
        assert_eq!(buf.available_space(), 0);

        let result = buf.insert_slice(b"y", 0);
        assert!(result.is_none());
    }

    #[test]
    fn test_insert_slice_beyond_data_returns_none() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello");

        let result = buf.insert_slice(b"x", 6);
        assert!(result.is_none());
    }

    // -----------------------------------------------------------------------
    // Slice editors: where the tail ends, and where `start` counts from
    // -----------------------------------------------------------------------

    /// A replacement longer than what it replaces moves the tail up. The tail
    /// must still fit: `Checkout::replace_slice` used to check only where the
    /// replacement itself ended, and copied the tail past the buffer, onto
    /// whatever the pool keeps behind it.
    ///
    /// TO SEE THIS RED: in `Checkout::replace_slice`, set `fits` to `true`.
    /// The first assertion then trips the `debug_assert!` on where the tail
    /// ends, and in a release build the bounds check of `copy_within`; before
    /// the editors were rewritten without `unsafe` it was a write into the
    /// header of the neighbouring pool entry.
    #[test]
    fn test_replace_slice_whose_tail_does_not_fit_returns_none() {
        let mut pool = create_test_pool(64, 3);
        let before = checkout_with_data(&mut pool, &[b'b'; 64]);
        let mut buf = checkout_with_data(&mut pool, &[b'x'; 64]);
        let after = checkout_with_data(&mut pool, &[b'a'; 64]);
        assert_eq!(buf.available_space(), 0);

        // Sixty-four readable bytes in sixty-four bytes: nothing can be added.
        assert!(buf.replace_slice(&[b'A'; 64], 0, 0).is_none());
        assert!(buf.replace_slice(b"AB", 63, 1).is_none());
        assert!(buf.insert_slice(b"A", 0).is_none());
        assert!(buf.insert_slice(b"A", 64).is_none());
        assert_eq!(buf.capacity(), 64);
        assert_eq!(buf.data(), &[b'x'; 64][..]);

        // The buffers checked out around it kept their content and offsets.
        for (neighbour, byte) in [(&before, b'b'), (&after, b'a')] {
            assert_eq!(neighbour.capacity(), 64);
            assert_eq!(neighbour.inner.position, 0);
            assert_eq!(neighbour.inner.end, 64);
            assert_eq!(neighbour.data(), &[byte; 64][..]);
        }
    }

    #[test]
    fn test_replace_slice_accepts_a_tail_that_ends_at_the_capacity() {
        let mut pool = create_test_pool(16, 2);

        // Ten readable bytes: six more fit, to the last byte of the buffer.
        let mut buf = checkout_with_data(&mut pool, b"abcdefghij");
        assert_eq!(buf.replace_slice(b"1234567", 2, 1), Some(16));
        assert_eq!(buf.data(), b"ab1234567defghij");
        assert_eq!(buf.available_space(), 0);

        // Seven more do not, and the refusal leaves the buffer as it was.
        let mut buf = checkout_with_data(&mut pool, b"abcdefghij");
        assert_eq!(buf.replace_slice(b"12345678", 2, 1), None);
        assert_eq!(buf.insert_slice(b"1234567", 10), None);
        assert_eq!(buf.data(), b"abcdefghij");
    }

    /// `start` counts from the first readable byte. `Checkout::replace_slice`
    /// and `Checkout::insert_slice` used to take the tail from `start` counted
    /// from the start of the buffer, so they were only right on a buffer
    /// whose data began at offset zero.
    ///
    /// TO SEE THIS RED: in `Checkout::replace_slice`, compute `begin` as
    /// `start` alone.
    #[test]
    fn test_slice_editors_count_from_the_first_readable_byte() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"__abcdefgh");
        assert_eq!(buf.consume(2), 2);
        assert_eq!(buf.inner.position, 2, "the data must not start the buffer");
        assert_eq!(buf.data(), b"abcdefgh");

        // Shorter replacement.
        assert_eq!(buf.replace_slice(b"XY", 2, 3), Some(7));
        assert_eq!(buf.data(), b"abXYfgh");
        // Longer replacement.
        assert_eq!(buf.replace_slice(b"12345", 1, 1), Some(11));
        assert_eq!(buf.data(), b"a12345XYfgh");
        // Same length, up to the last readable byte.
        assert_eq!(buf.replace_slice(b"zz", 9, 2), Some(11));
        assert_eq!(buf.data(), b"a12345XYfzz");
        // Insertion inside, then at the very end.
        assert_eq!(buf.insert_slice(b"--", 1), Some(13));
        assert_eq!(buf.data(), b"a--12345XYfzz");
        assert_eq!(buf.insert_slice(b"!", 13), Some(14));
        assert_eq!(buf.data(), b"a--12345XYfzz!");
        // Deletion.
        assert_eq!(buf.delete_slice(1, 2), Some(12));
        assert_eq!(buf.data(), b"a12345XYfzz!");

        assert_eq!(
            buf.inner.position, 2,
            "no editor moves the start of the data"
        );
    }

    /// A range whose end does not fit a `usize` is refused like any other
    /// range outside the readable data, without an arithmetic overflow.
    #[test]
    fn test_slice_editors_refuse_a_range_that_overflows() {
        let mut pool = create_test_pool(64, 2);
        let mut buf = checkout_with_data(&mut pool, b"abcdefgh");

        assert_eq!(buf.delete_slice(usize::MAX, 2), None);
        assert_eq!(buf.delete_slice(2, usize::MAX), None);
        assert_eq!(buf.replace_slice(b"x", usize::MAX, 2), None);
        assert_eq!(buf.replace_slice(b"x", 2, usize::MAX), None);
        assert_eq!(buf.insert_slice(b"x", usize::MAX), None);

        assert_eq!(buf.data(), b"abcdefgh");
    }

    /// The three editors against `Vec::splice` on a copy of the readable
    /// data, over seeded sequences that also write, consume and shift, so
    /// that the data sits at every offset and the buffer is often full. Two
    /// more buffers of the same pool stay checked out and must never change.
    #[test]
    fn test_slice_editors_match_a_vec_model() {
        const MARK: &[u8; 12] = b"0123456789AB";
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };

        // Per editor (delete, replace, insert): calls accepted, calls refused.
        let mut outcomes = [[0usize; 2]; 3];
        for buffer_size in [1usize, 16, 33] {
            let mut pool = create_test_pool(buffer_size, 3);
            // The pool rounds a buffer size up: the capacity is the buffer's.
            let capacity = pool.checkout().expect("checkout should succeed").capacity();
            assert!(capacity >= buffer_size);
            let before = checkout_with_data(&mut pool, &vec![b'b'; capacity]);
            let mut buf = pool.checkout().expect("checkout should succeed");
            let after = checkout_with_data(&mut pool, &vec![b'a'; capacity]);
            let mut model: Vec<u8> = Vec::new();
            for step in 0..4_000 {
                let operation = next(6);
                match operation {
                    0 => {
                        let bytes = &MARK[..next(MARK.len() + 1)];
                        let written = buf.write(bytes).expect("write should succeed");
                        model.extend_from_slice(&bytes[..written]);
                    }
                    1 => {
                        let consumed = buf.consume(next(8));
                        model.drain(..consumed);
                    }
                    2 => buf.shift(),
                    3 => {
                        let (start, length) = (next(capacity + 3), next(6));
                        let expected = (start + length < model.len()).then(|| {
                            model.drain(start..start + length);
                            model.len()
                        });
                        assert_eq!(buf.delete_slice(start, length), expected, "step {step}");
                        outcomes[0][usize::from(expected.is_none())] += 1;
                    }
                    _ => {
                        let replace = operation == 4;
                        let start = next(capacity + 3);
                        let length = if replace { next(6) } else { 0 };
                        let data = &MARK[..next(MARK.len() + 1)];
                        let fits =
                            data.len() <= length || data.len() - length <= buf.available_space();
                        let expected = (start + length <= model.len() && fits).then(|| {
                            model.splice(start..start + length, data.iter().copied());
                            model.len()
                        });
                        let got = if replace {
                            buf.replace_slice(data, start, length)
                        } else {
                            buf.insert_slice(data, start)
                        };
                        assert_eq!(got, expected, "step {step}, replace: {replace}");
                        outcomes[if replace { 1 } else { 2 }][usize::from(expected.is_none())] += 1;
                    }
                }
                assert_eq!(buf.data(), &model[..], "step {step}, operation {operation}");
                assert_eq!(buf.capacity(), capacity, "step {step}");
                for (neighbour, byte) in [(&before, b'b'), (&after, b'a')] {
                    assert_eq!(neighbour.inner.position, 0, "step {step}");
                    assert_eq!(neighbour.inner.end, capacity, "step {step}");
                    assert_eq!(neighbour.data(), &vec![byte; capacity][..], "step {step}");
                }
            }
        }
        // The sequences must reach both answers of every editor, or the
        // comparison above proves nothing about one of them.
        for (editor, [accepted, refused]) in outcomes.into_iter().enumerate() {
            assert!(
                accepted >= 100 && refused >= 100,
                "editor {editor}: {accepted} calls accepted, {refused} refused"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Combined operations -- exercise multiple paths together
    // -----------------------------------------------------------------------

    #[test]
    fn test_write_consume_shift_write_again() {
        let mut pool = create_test_pool(32, 2);
        let mut buf = checkout_with_data(&mut pool, b"first");

        buf.consume(5);
        assert_eq!(buf.available_data(), 0);

        let n = buf.write(b"second").unwrap();
        assert_eq!(n, 6);
        assert_eq!(buf.data(), b"second");
    }

    #[test]
    fn test_delete_then_insert() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"hello cruel world");

        buf.delete_slice(6, 6);
        assert_eq!(buf.data(), b"hello world");

        buf.insert_slice(b"beautiful ", 6);
        assert_eq!(buf.data(), b"hello beautiful world");
    }

    #[test]
    fn test_multiple_replace_operations() {
        let mut pool = create_test_pool(1024, 2);
        let mut buf = checkout_with_data(&mut pool, b"aXbXc");

        buf.replace_slice(b"12", 1, 1);
        assert_eq!(buf.data(), b"a12bXc");

        buf.replace_slice(b"34", 4, 1);
        assert_eq!(buf.data(), b"a12b34c");
    }
}
