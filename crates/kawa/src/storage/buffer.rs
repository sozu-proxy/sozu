use std::{
    cmp::{max, min},
    io,
};

/// AsBuffer is the trait used by Buffer to oparate on an arbitrary buffer.
/// This is to allow the user to use Kawa over any type as long as it exposes a continious slice
/// of bytes. The previous solution directly used a slice of bytes but it introduces lifetimes.
/// In this approach Buffer owns the underlying buffer.
pub trait AsBuffer {
    fn as_buffer(&self) -> &[u8];
    fn as_mut_buffer(&mut self) -> &mut [u8];
}

/// Buffer is a pseudo ring buffer specifically designed to store data being parsed
/// ```txt
/// buffer        start   half     head  end   len
/// v             v       v         v     v     v
/// [             ████████:██████████░░░░░░     ]
/// <-------------------------------------------> buffer()        | capacity()
/// <------------------------------------->       used()          | end
///                                        <----> space()         | available_space()
///               <----------------------->       data()          | available_data()
///                                  <---->       unparsed_data() |
/// ```
/// `head` must be comprised between `start` and `end` and delimit parsed data from unparsed data.
/// The buffer is filled from `end` up to `buffer.len()`.
/// Data is assumed to be processed from left to right.
/// When data from the begining of the buffer can be discarded, `start` advances.
/// When `start` overshoot half the length of the buffer, it means half the buffer is unsued.
/// ```txt
/// buffer             half  start  head  end   len
/// v                     v  v      v     v     v
/// [                     :  ████████░░░░░░     ]
/// ```
/// At that point the remaining data of the buffer should be shifted.
/// Shifting the buffer memmoved the available data back at the begining of the buffer.
/// ```txt
/// buffer
/// start   head  end     half                  len
/// v       v     v       v                     v
/// [████████░░░░░░       :                     ]
/// ```
/// It is also recommended to shift an empty buffer if `start` is not 0.
/// ```txt
/// buffer   start/end    half                  len
/// v        v            v                     v
/// [        |            :                     ]
/// ```
pub struct Buffer<T: AsBuffer> {
    pub start: usize,
    pub head: usize,
    pub end: usize,
    pub buffer: T,
}

impl<T: AsBuffer + Clone> Clone for Buffer<T> {
    fn clone(&self) -> Self {
        Self {
            start: self.start,
            head: self.head,
            end: self.end,
            buffer: self.buffer.clone(),
        }
    }
}

impl<T: AsBuffer> Buffer<T> {
    pub fn new(buffer: T) -> Self {
        Self {
            start: 0,
            head: 0,
            end: 0,
            buffer,
        }
    }

    /// `start`, `head` and `end` are in that order, inside the buffer. Checked after every
    /// change, and compiled out in release.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        let (start, head, end, capacity) = (self.start, self.head, self.end, self.capacity());
        debug_assert!(
            start <= head && head <= end && end <= capacity,
            "start {start}, head {head} and end {end} are out of order, in {capacity} bytes"
        );
    }

    pub fn meter(&self, half: usize) -> String {
        let size = half * 2 + 1;
        let len = self.capacity();
        (0..size + 2)
            .map(|i| {
                if i == 0 {
                    '['
                } else if i - 1 == half {
                    ':'
                } else if i - 1 < (self.start * size / len) {
                    ' '
                } else if i - 1 < (self.head * size / len) {
                    '█'
                } else if i - 1 < (self.end * size / len) {
                    '░'
                } else if i - 1 < size {
                    ' '
                } else {
                    ']'
                }
            })
            .collect()
    }

    pub fn available_data(&self) -> usize {
        self.end - self.start
    }

    pub fn available_space(&self) -> usize {
        self.capacity() - self.end
    }

    pub fn capacity(&self) -> usize {
        self.buffer().len()
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    pub fn is_full(&self) -> bool {
        self.end == self.capacity()
    }

    pub fn fill(&mut self, count: usize) -> usize {
        let count = min(count, self.available_space());
        self.end += count;
        #[cfg(debug_assertions)]
        self.check_invariants();
        count
    }

    pub fn consume(&mut self, count: usize) -> usize {
        let count = min(count, self.available_data());
        self.start += count;
        // Bytes that leave without being parsed are not to be parsed any more.
        self.head = max(self.head, self.start);
        #[cfg(debug_assertions)]
        self.check_invariants();
        count
    }

    pub fn clear(&mut self) {
        self.start = 0;
        self.head = 0;
        self.end = 0;
    }

    pub fn buffer(&self) -> &[u8] {
        self.buffer.as_buffer()
    }

    pub fn mut_buffer(&mut self) -> &mut [u8] {
        self.buffer.as_mut_buffer()
    }

    pub fn data(&self) -> &[u8] {
        let range = self.start..self.end;
        &self.buffer()[range]
    }

    pub fn unparsed_data(&self) -> &[u8] {
        let range = self.head..self.end;
        &self.buffer()[range]
    }

    pub fn space(&mut self) -> &mut [u8] {
        let range = self.end..self.capacity();
        &mut self.mut_buffer()[range]
    }

    pub fn used(&self) -> &[u8] {
        let range = ..self.end;
        &self.buffer()[range]
    }

    pub fn should_shift(&self) -> bool {
        self.start > self.capacity() / 2 || (self.start > 0 && self.is_empty())
    }

    pub fn shift(&mut self) -> usize {
        let start = self.start;
        let end = self.end;
        if start > 0 {
            self.mut_buffer().copy_within(start..end, 0);
            self.start = 0;
            self.head -= start;
            self.end = end - start;
        }
        #[cfg(debug_assertions)]
        self.check_invariants();
        start
    }
}

impl<T: AsBuffer> io::Write for Buffer<T> {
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

impl<T: AsBuffer> io::Read for Buffer<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = min(self.available_data(), buf.len());
        buf[..len].copy_from_slice(&self.data()[..len]);
        Ok(self.consume(len))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    struct Memory([u8; 16]);

    impl AsBuffer for Memory {
        fn as_buffer(&self) -> &[u8] {
            &self.0
        }
        fn as_mut_buffer(&mut self) -> &mut [u8] {
            &mut self.0
        }
    }

    /// A tunnel forwards what it reads without parsing it. `head` stayed behind `start` then:
    /// the bytes that had left were still to parse, and `shift` took more off it than it had.
    #[test]
    fn bytes_that_leave_are_not_to_parse_any_more() {
        let mut buffer = Buffer::new(Memory([0; 16]));
        assert_eq!(buffer.write(b"0123456789").expect("a buffer"), 10);
        let mut left = [0; 9];
        assert_eq!(buffer.read(&mut left).expect("a buffer"), 9);
        assert_eq!(&left, b"012345678");
        assert_eq!(buffer.data(), b"9");
        assert_eq!(buffer.unparsed_data(), b"9");

        assert!(buffer.should_shift());
        assert_eq!(buffer.shift(), 9);
        assert_eq!(buffer.data(), b"9");
        assert_eq!(buffer.unparsed_data(), b"9");
        assert_eq!(buffer.available_space(), 15);
    }

    /// Parsed bytes that leave do not move `head`, which is past them.
    #[test]
    fn parsed_bytes_leave_what_is_to_parse() {
        let mut buffer = Buffer::new(Memory([0; 16]));
        assert_eq!(buffer.write(b"0123456789").expect("a buffer"), 10);
        buffer.head = 6;
        assert_eq!(buffer.consume(4), 4);
        assert_eq!(buffer.unparsed_data(), b"6789");
        assert_eq!(buffer.shift(), 4);
        assert_eq!(buffer.data(), b"456789");
        assert_eq!(buffer.unparsed_data(), b"6789");
        assert_eq!(buffer.consume(16), 6);
        assert!(buffer.is_empty() && buffer.unparsed_data().is_empty());
    }
}
