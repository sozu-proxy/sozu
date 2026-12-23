//! Growable ring buffer (`Buffer`).
//!
//! Same `position` / `end` / `capacity` discipline as `fixed.rs` but
//! grows the backing `Vec<u8>` on demand up to a configured cap. `shift` and
//! `read` use overlapping-safe `std::ptr::copy` (NOT `copy_nonoverlapping`)
//! between ranges that slice indexing has checked. `delete_slice`,
//! `replace_slice` and `insert_slice` hold no `unsafe`: they move bytes with
//! `copy_within`, and their `start` counts from the first pending byte.
//!
//! The buffer carries command-channel frames, some of which hold protected
//! values, so it keeps one invariant: every byte of `memory` outside the
//! pending window `position..end` is zero. Consuming, reading, resetting,
//! shifting, deleting or replacing erases the bytes that stop being pending,
//! and growing or shrinking copies the pending window into a fresh zeroed
//! allocation and erases the old one before releasing it, instead of letting
//! `Vec::resize` / `Vec::shrink_to_fit` free it unwiped. `Drop` erases what is
//! still pending, and `Debug` prints offsets only.

use std::{
    cmp, fmt,
    io::{self, Read, Write},
    mem, ptr,
};

use pool::Reset;
use zeroize::Zeroize;

#[derive(PartialEq, Eq, Clone)]
pub struct Buffer {
    memory: Vec<u8>,
    capacity: usize,
    position: usize,
    end: usize,
}

impl fmt::Debug for Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Buffer")
            .field("capacity", &self.capacity)
            .field("position", &self.position)
            .field("end", &self.end)
            .finish_non_exhaustive()
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.memory.zeroize();
    }
}

impl Buffer {
    pub fn with_capacity(capacity: usize) -> Buffer {
        Buffer {
            memory: vec![0; capacity],
            capacity,
            position: 0,
            end: 0,
        }
    }

    pub fn from_slice(sl: &[u8]) -> Buffer {
        Buffer {
            memory: Vec::from(sl),
            capacity: sl.len(),
            position: 0,
            end: sl.len(),
        }
    }

    pub fn grow(&mut self, new_size: usize) -> bool {
        if self.capacity >= new_size {
            return false;
        }

        self.reallocate(new_size);
        self.capacity = new_size;
        true
    }

    /// Shrink the buffer to target_size, preserving any pending data.
    /// If pending data exceeds target_size, the buffer is not shrunk.
    pub fn shrink(&mut self, target_size: usize) -> bool {
        if target_size >= self.capacity {
            return false;
        }
        self.shift();
        if self.end > target_size {
            return false;
        }
        self.reallocate(target_size);
        self.capacity = target_size;
        true
    }

    /// Move the pending window `position..end` to a fresh zeroed allocation of
    /// `size` bytes, at the same offsets, and erase the old allocation before
    /// it is released.
    ///
    /// `Vec::resize` and `Vec::shrink_to_fit` may free the old block with the
    /// pending bytes still in it, and nothing can erase a block that is gone.
    fn reallocate(&mut self, size: usize) {
        debug_assert!(
            self.end <= size,
            "the pending window must fit the new allocation"
        );
        debug_assert!(
            self.position <= self.end,
            "the pending window must not be inverted"
        );
        let mut destination = vec![0; size];
        destination[self.position..self.end].copy_from_slice(&self.memory[self.position..self.end]);
        let mut previous = mem::replace(&mut self.memory, destination);
        previous.zeroize();
    }

    /// Erase `memory[from..to]`, which has just stopped being pending.
    fn erase(&mut self, from: usize, to: usize) {
        debug_assert!(from <= to, "the erased range must not be inverted");
        debug_assert!(
            to <= self.memory.len(),
            "the erased range must be in bounds"
        );
        self.memory[from..to].zeroize();
    }

    pub fn available_data(&self) -> usize {
        self.end - self.position
    }

    pub fn available_space(&self) -> usize {
        self.capacity - self.end
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn empty(&self) -> bool {
        self.position == self.end
    }

    pub fn consume(&mut self, count: usize) -> usize {
        let cnt = cmp::min(count, self.available_data());
        self.erase(self.position, self.position + cnt);
        self.position += cnt;
        if self.position > self.capacity / 2 {
            //trace!("consume shift: pos {}, end {}", self.position, self.end);
            self.shift();
        }
        cnt
    }

    /// displaces the end pointer to the right
    pub fn fill(&mut self, count: usize) -> usize {
        let cnt = cmp::min(count, self.available_space());
        self.end += cnt;
        if self.available_space() < self.available_data() + cnt {
            //trace!("fill shift: pos {}, end {}", self.position, self.end);
            self.shift();
        }

        cnt
    }

    pub fn reset(&mut self) {
        self.erase(self.position, self.end);
        self.position = 0;
        self.end = 0;
    }

    pub fn data(&self) -> &[u8] {
        &self.memory[self.position..self.end]
    }

    pub fn space(&mut self) -> &mut [u8] {
        &mut self.memory[self.end..self.capacity]
    }

    pub fn shift(&mut self) {
        if self.position > 0 {
            let previous_end = self.end;
            // SAFETY: src and dst point into `self.memory` (same
            // allocation); the slice indexing above bounds-checks both
            // ranges (`position..end` and `..length`) against the live
            // buffer length. `ptr::copy` is overlap-safe.
            unsafe {
                let length = self.end - self.position;
                ptr::copy(
                    self.memory[self.position..self.end].as_ptr(),
                    self.memory[..length].as_mut_ptr(),
                    length,
                );
                self.position = 0;
                self.end = length;
            }
            // The window moved down; what it used to cover above its new end
            // is a stale copy.
            self.erase(self.end, previous_end);
        }
    }

    /// Removes `length` bytes, `start` bytes into the pending data, and closes
    /// the gap. Returns the amount of pending data left, or `None`, with the
    /// buffer untouched, unless the removed range ends strictly before the end
    /// of the pending data.
    pub fn delete_slice(&mut self, start: usize, length: usize) -> Option<usize> {
        let deleted_end = start.checked_add(length)?;
        if deleted_end >= self.available_data() {
            return None;
        }

        let previous_end = self.end;
        let begin = self.position + start;
        debug_assert!(
            begin + length < previous_end,
            "the deleted range must end before the pending data does"
        );
        // `copy_within` checks both ranges against the buffer and allows them
        // to overlap.
        self.memory.copy_within(begin + length..previous_end, begin);
        self.end = previous_end - length;
        // The tail moved down over the deleted bytes; its old position above
        // the new end is a stale copy.
        self.erase(self.end, previous_end);
        debug_assert!(
            self.position <= self.end && self.end <= self.capacity,
            "the pending window must stay ordered and inside the buffer"
        );
        Some(self.available_data())
    }

    /// Replaces the `length` bytes found `start` bytes into the pending data
    /// with `data`, moving what follows them down or up. Returns the new
    /// amount of pending data, or `None`, with the buffer untouched, when the
    /// replaced range is not entirely pending data or when a longer `data`
    /// would push the end of the pending data past the capacity.
    pub fn replace_slice(&mut self, data: &[u8], start: usize, length: usize) -> Option<usize> {
        let data_len = data.len();
        let replaced_end = start.checked_add(length)?;
        if replaced_end > self.available_data() {
            return None;
        }
        // A longer replacement moves the tail up by `data_len - length`. The
        // tail must still end inside the buffer: checking where `data` ends
        // is not enough, the tail ends later.
        if data_len > length && data_len - length > self.available_space() {
            return None;
        }

        let previous_end = self.end;
        // `start` counts from the first pending byte, never from the start of
        // the allocation.
        let begin = self.position + start;
        let slice_end = begin + data_len;
        let next_end = previous_end - length + data_len;
        debug_assert!(
            begin + length <= previous_end,
            "the replaced range must lie inside the pending data"
        );
        debug_assert!(
            slice_end <= next_end && next_end <= self.capacity,
            "the replacement and the tail behind it must fit the buffer"
        );
        // The tail goes first, to where the replacement will end, then the
        // replacement is written before it. `copy_within` checks both ranges
        // against the buffer and allows them to overlap.
        self.memory
            .copy_within(begin + length..previous_end, slice_end);
        self.memory[begin..slice_end].copy_from_slice(data);
        self.end = next_end;
        // A reduced window leaves its old tail above the new end; a grown one
        // has nothing to erase (`previous_end <= end`).
        if self.end < previous_end {
            self.erase(self.end, previous_end);
        }
        Some(self.available_data())
    }

    /// Inserts `data`, `start` bytes into the pending data, moving what
    /// follows up. Returns the new amount of pending data, or `None`, with the
    /// buffer untouched, when `start` is past the pending data or `data` does
    /// not fit the free space.
    pub fn insert_slice(&mut self, data: &[u8], start: usize) -> Option<usize> {
        self.replace_slice(data, start, 0)
    }
}

impl Write for Buffer {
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

impl Read for Buffer {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = cmp::min(self.available_data(), buf.len());
        // SAFETY: `len = min(available_data, buf.len())`, so the source
        // range `position..position+len` lies inside `self.memory` and the
        // destination `buf[..len]` fits the caller's `&mut [u8]`. The two
        // slices are in different allocations; `ptr::copy` is overlap-safe
        // regardless.
        unsafe {
            ptr::copy(
                self.memory[self.position..self.position + len].as_ptr(),
                buf.as_mut_ptr(),
                len,
            );
        }
        // The caller owns the copy now; the buffer keeps none of it.
        self.erase(self.position, self.position + len);
        self.position += len;
        Ok(len)
    }
}

impl Reset for Buffer {
    fn reset(&mut self) {
        self.reset();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn fill_and_consume() {
        let mut b = Buffer::with_capacity(10);
        assert_eq!(b.available_data(), 0);
        assert_eq!(b.available_space(), 10);
        let res = b.write(&b"abcd"[..]);
        assert_eq!(res.ok(), Some(4));
        assert_eq!(b.available_data(), 4);
        assert_eq!(b.available_space(), 6);

        assert_eq!(b.data(), &b"abcd"[..]);

        b.consume(2);
        assert_eq!(b.available_data(), 2);
        assert_eq!(b.available_space(), 6);
        assert_eq!(b.data(), &b"cd"[..]);

        b.shift();
        assert_eq!(b.available_data(), 2);
        assert_eq!(b.available_space(), 8);
        assert_eq!(b.data(), &b"cd"[..]);

        assert_eq!(b.write(&b"efghijklmnop"[..]).ok(), Some(8));
        assert_eq!(b.available_data(), 10);
        assert_eq!(b.available_space(), 0);
        assert_eq!(b.data(), &b"cdefghijkl"[..]);
        b.shift();
        assert_eq!(b.available_data(), 10);
        assert_eq!(b.available_space(), 0);
        assert_eq!(b.data(), &b"cdefghijkl"[..]);
    }

    #[test]
    fn delete() {
        let mut b = Buffer::with_capacity(10);
        let _ = b.write(&b"abcdefgh"[..]).expect("should write");
        assert_eq!(b.available_data(), 8);
        assert_eq!(b.available_space(), 2);

        assert_eq!(b.delete_slice(2, 3), Some(5));
        assert_eq!(b.available_data(), 5);
        assert_eq!(b.available_space(), 5);
        assert_eq!(b.data(), &b"abfgh"[..]);

        assert_eq!(b.delete_slice(5, 2), None);
        assert_eq!(b.delete_slice(4, 2), None);
    }

    #[test]
    fn replace() {
        let mut b = Buffer::with_capacity(10);
        let _ = b.write(&b"abcdefgh"[..]).expect("should write");
        assert_eq!(b.available_data(), 8);
        assert_eq!(b.available_space(), 2);

        assert_eq!(b.replace_slice(&b"ABC"[..], 2, 3), Some(8));
        assert_eq!(b.available_data(), 8);
        assert_eq!(b.available_space(), 2);
        assert_eq!(b.data(), &b"abABCfgh"[..]);

        assert_eq!(b.replace_slice(&b"XYZ"[..], 8, 3), None);
        assert_eq!(b.replace_slice(&b"XYZ"[..], 6, 3), None);

        assert_eq!(b.replace_slice(&b"XYZ"[..], 2, 4), Some(7));
        assert_eq!(b.available_data(), 7);
        assert_eq!(b.available_space(), 3);
        assert_eq!(b.data(), &b"abXYZgh"[..]);

        assert_eq!(b.replace_slice(&b"123"[..], 2, 2), Some(8));
        assert_eq!(b.available_data(), 8);
        assert_eq!(b.available_space(), 2);
        assert_eq!(b.data(), &b"ab123Zgh"[..]);
    }

    /// The module's invariant: every byte outside the pending window is zero,
    /// and the window lies inside an allocation of exactly `capacity` bytes.
    fn assert_nothing_stale(b: &Buffer) {
        assert_eq!(b.memory.len(), b.capacity);
        assert!(b.position <= b.end && b.end <= b.capacity);
        assert!(
            b.memory[..b.position].iter().all(|byte| *byte == 0),
            "stale bytes before the pending window"
        );
        assert!(
            b.memory[b.end..].iter().all(|byte| *byte == 0),
            "stale bytes after the pending window"
        );
    }

    /// A replacement longer than what it replaces moves the tail up. The tail
    /// must still fit: `Buffer::replace_slice` used to check only where the
    /// replacement itself ended, and copied the tail past the allocation.
    ///
    /// TO SEE THIS RED: in `Buffer::replace_slice`, remove the early return
    /// that compares `data_len - length` with `available_space()`. The first
    /// assertion then trips the `debug_assert!` on where the tail ends, and in
    /// a release build the bounds check of `copy_within`; before the editors
    /// were rewritten without `unsafe` it was a heap overflow.
    #[test]
    fn replace_refuses_a_replacement_whose_tail_does_not_fit() {
        // Sixteen pending bytes in sixteen bytes: nothing can be added.
        let mut b = Buffer::from_slice(&[b'A'; 16]);
        assert_eq!(b.replace_slice(&[b'B'; 16], 0, 0), None);
        assert_eq!(b.replace_slice(b"BB", 15, 1), None);
        assert_eq!(b.insert_slice(b"B", 0), None);
        assert_eq!(b.insert_slice(b"B", 16), None);
        assert_eq!(b.capacity(), 16);
        assert_eq!(b.data(), &[b'A'; 16][..]);

        // Ten pending bytes: six more fit, to the last byte of the buffer.
        let mut b = Buffer::with_capacity(16);
        let _ = b.write(&b"abcdefghij"[..]).expect("should write");
        assert_eq!(b.replace_slice(b"1234567", 2, 1), Some(16));
        assert_eq!(b.data(), &b"ab1234567defghij"[..]);
        assert_eq!(b.available_space(), 0);
        assert_nothing_stale(&b);

        // Seven more do not, and the refusal leaves the buffer as it was.
        let mut b = Buffer::with_capacity(16);
        let _ = b.write(&b"abcdefghij"[..]).expect("should write");
        assert_eq!(b.replace_slice(b"12345678", 2, 1), None);
        assert_eq!(b.insert_slice(b"1234567", 10), None);
        assert_eq!(b.data(), &b"abcdefghij"[..]);
        assert_nothing_stale(&b);
    }

    /// `start` counts from the first pending byte. `Buffer::replace_slice` and
    /// `Buffer::insert_slice` used to take the tail from `start` counted from
    /// the start of the allocation, so they were only right on a buffer whose
    /// data began at offset zero.
    ///
    /// TO SEE THIS RED: in `Buffer::replace_slice`, compute `begin` as `start`
    /// alone.
    #[test]
    fn slice_editors_count_from_the_first_pending_byte() {
        let mut b = Buffer::with_capacity(32);
        let _ = b.write(&b"__abcdefgh"[..]).expect("should write");
        assert_eq!(b.consume(2), 2);
        assert_eq!(b.position, 2, "the data must not start the allocation");
        assert_eq!(b.data(), &b"abcdefgh"[..]);

        // Shorter replacement.
        assert_eq!(b.replace_slice(b"XY", 2, 3), Some(7));
        assert_eq!(b.data(), &b"abXYfgh"[..]);
        assert_nothing_stale(&b);
        // Longer replacement.
        assert_eq!(b.replace_slice(b"12345", 1, 1), Some(11));
        assert_eq!(b.data(), &b"a12345XYfgh"[..]);
        // Same length, up to the last pending byte.
        assert_eq!(b.replace_slice(b"zz", 9, 2), Some(11));
        assert_eq!(b.data(), &b"a12345XYfzz"[..]);
        // Insertion inside, then at the very end.
        assert_eq!(b.insert_slice(b"--", 1), Some(13));
        assert_eq!(b.data(), &b"a--12345XYfzz"[..]);
        assert_eq!(b.insert_slice(b"!", 13), Some(14));
        assert_eq!(b.data(), &b"a--12345XYfzz!"[..]);
        // Deletion.
        assert_eq!(b.delete_slice(1, 2), Some(12));
        assert_eq!(b.data(), &b"a12345XYfzz!"[..]);

        assert_eq!(b.position, 2, "no editor moves the start of the data");
        assert_nothing_stale(&b);
    }

    /// A range whose end does not fit a `usize` is refused like any other
    /// range outside the pending data, without an arithmetic overflow.
    #[test]
    fn slice_editors_refuse_a_range_that_overflows() {
        let mut b = Buffer::with_capacity(16);
        let _ = b.write(&b"abcdefgh"[..]).expect("should write");

        assert_eq!(b.delete_slice(usize::MAX, 2), None);
        assert_eq!(b.delete_slice(2, usize::MAX), None);
        assert_eq!(b.replace_slice(b"x", usize::MAX, 2), None);
        assert_eq!(b.replace_slice(b"x", 2, usize::MAX), None);
        assert_eq!(b.insert_slice(b"x", usize::MAX), None);

        assert_eq!(b.data(), &b"abcdefgh"[..]);
        assert_nothing_stale(&b);
    }

    /// The three editors against `Vec::splice` on a copy of the pending data,
    /// over seeded sequences that also write, consume and shift, so that the
    /// data sits at every offset and the buffer is often full.
    #[test]
    fn slice_editors_match_a_vec_model() {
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
        for capacity in [1usize, 7, 16, 33] {
            let mut b = Buffer::with_capacity(capacity);
            let mut model: Vec<u8> = Vec::new();
            for step in 0..4_000 {
                let operation = next(6);
                match operation {
                    0 => {
                        let bytes = &MARK[..next(MARK.len() + 1)];
                        let written = b.write(bytes).expect("should write");
                        model.extend_from_slice(&bytes[..written]);
                    }
                    1 => {
                        let consumed = b.consume(next(8));
                        model.drain(..consumed);
                    }
                    2 => b.shift(),
                    3 => {
                        let (start, length) = (next(capacity + 3), next(6));
                        let expected = (start + length < model.len()).then(|| {
                            model.drain(start..start + length);
                            model.len()
                        });
                        assert_eq!(b.delete_slice(start, length), expected, "step {step}");
                        outcomes[0][usize::from(expected.is_none())] += 1;
                    }
                    _ => {
                        let replace = operation == 4;
                        let start = next(capacity + 3);
                        let length = if replace { next(6) } else { 0 };
                        let data = &MARK[..next(MARK.len() + 1)];
                        let fits =
                            data.len() <= length || data.len() - length <= b.available_space();
                        let expected = (start + length <= model.len() && fits).then(|| {
                            model.splice(start..start + length, data.iter().copied());
                            model.len()
                        });
                        let got = if replace {
                            b.replace_slice(data, start, length)
                        } else {
                            b.insert_slice(data, start)
                        };
                        assert_eq!(got, expected, "step {step}, replace: {replace}");
                        outcomes[if replace { 1 } else { 2 }][usize::from(expected.is_none())] += 1;
                    }
                }
                assert_eq!(b.data(), &model[..], "step {step}, operation {operation}");
                assert_eq!(b.capacity(), capacity, "step {step}");
                assert_nothing_stale(&b);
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
}
