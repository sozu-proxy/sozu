use std::io::{self, Error, ErrorKind, Write};

/// A multiline writer used for logging
///
/// Lines wait in `buf` and leave together, in the order they were written.
/// Several processes append to the same log file, so the beginning of a line
/// waits there for its end: cut in two, the line could have one of another
/// process in its middle.
pub struct MultiLineWriter<W: Write> {
    inner: Option<W>,
    buf: Vec<u8>,
    /// How many bytes may wait in `buf` before its whole lines leave. A longer
    /// line makes `buf` grow, not this: the next lines wait no longer for it.
    capacity: usize,
    /// How many bytes of `buf`, from its start, are whole lines or records.
    whole_len: usize,
    panicked: bool,
}

impl<W: Write> MultiLineWriter<W> {
    pub fn new(inner: W) -> MultiLineWriter<W> {
        MultiLineWriter::with_capacity(4096, inner)
    }

    pub fn with_capacity(capacity: usize, inner: W) -> MultiLineWriter<W> {
        //MultiLineWriter { inner: BufWriter::with_capacity(capacity, inner), capacity, last_newline: usize, need_flush: false }
        MultiLineWriter {
            inner: Some(inner),
            buf: Vec::with_capacity(capacity),
            capacity,
            whole_len: 0,
            panicked: false,
        }
    }

    pub fn get_ref(&self) -> &W {
        self.inner.as_ref().unwrap()
    }

    pub fn get_mut(&mut self) -> &mut W {
        self.inner.as_mut().unwrap()
    }

    /// Write a whole record. As a line does, it leaves in one piece, although
    /// some of its bytes may read as line breaks and it may not end with one.
    pub fn write_record(&mut self, record: &[u8]) -> io::Result<()> {
        self.write_all(record)?;
        self.whole_len = self.buf.len();
        Ok(())
    }

    fn flush_buf(&mut self, flush_entire_buffer: bool) -> io::Result<()> {
        let mut written = 0;
        let len = if flush_entire_buffer {
            self.buf.len()
        } else {
            debug_assert!(
                self.whole_len <= self.buf.len(),
                "the whole lines and records are in the buffer"
            );
            self.whole_len
        };

        let mut ret = Ok(());
        while written < len {
            self.panicked = true;
            let r = self.inner.as_mut().unwrap().write(&self.buf[written..len]);
            self.panicked = false;

            match r {
                Ok(0) => {
                    ret = Err(Error::new(
                        ErrorKind::WriteZero,
                        "failed to write the buffered data",
                    ));
                    break;
                }
                Ok(n) => written += n,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    ret = Err(e);
                    break;
                }
            }
        }
        if written > 0 {
            //println!("FLUSHED: {}", ::std::str::from_utf8(&self.buf[..written]).unwrap());
            self.buf.drain(..written);
        }
        self.whole_len = self.whole_len.saturating_sub(written);

        ret
    }
}

impl<W: Write> Write for MultiLineWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.buf.len() + buf.len() > self.capacity {
            self.flush_buf(false)?;
        }
        // What the buffer has no room for goes straight out, but only when
        // nothing waits. A log line arrives in pieces, and some of them are
        // values that a client chose, as long as they like: none may reach the
        // file before the beginning of its own line.
        if self.buf.is_empty() && buf.len() >= self.capacity {
            self.panicked = true;
            let r = self.get_mut().write(buf);
            self.panicked = false;
            r
        } else {
            if let Some(i) = memchr::memrchr(b'\n', buf) {
                self.whole_len = self.buf.len() + i + 1;
            };

            self.buf.write(buf)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buf(true).and_then(|()| self.get_mut().flush())
    }
}

impl<W: Write> Drop for MultiLineWriter<W> {
    fn drop(&mut self) {
        if self.inner.is_some() && !self.panicked {
            // dtors should not panic, so we ignore a failed flush
            let _r = self.flush_buf(true);
        }
    }
}

/*
impl<W: Write> Write for MultiLineWriter<W> {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
    let buffer_len = self.inner.buffer().len();

    let i = match memchr::memrchr(b'\n', buf) {
      Some(i) => i,
      None => buf.len(),
    };

    if buffer_len + i > self.capacity {
      self.inner.flush()?;
      self.last_newline = 0;
    }




  }
}
*/

/*
impl<W: Write> Drop for BufWriter<W> {
  fn drop(&mut self) {
    if self.inner.is_some() && !self.panicked {
      // dtors should not panic, so we ignore a failed flush
      let _r = self.flush_buf();
    }
  }
}
*/

#[cfg(test)]
mod tests {
    //! `MultiLineWriter::write` must never index past its own buffer. The
    //! `file://` logger backend (`crates/command/src/logging/logs.rs`) and
    //! `MetricsWriter` (`crates/proto/src/metrics/writer.rs`) both wrap one of these
    //! around network-influenced records, so a record larger than the 4096-byte
    //! capacity is reachable from traffic — and it panics in RELEASE, where a
    //! slice index is not a `debug_assert!`.
    //!
    //! To SEE THESE RED (regression proof): make the partial branch of
    //! [`super::MultiLineWriter::flush_buf`] `self.whole_len + 1`, one byte
    //! past the whole lines, as it was — the two oversized-record expectations
    //! below then panic with
    //! `range end index 1 out of range for slice of length 0`.
    //!
    //! Nor may it send a piece of a line before those that wait, or cut a line
    //! in two: [`lines_leave_whole_and_in_order`].
    use super::MultiLineWriter;
    use std::io::{self, Write};

    /// Capacity of the writer under test. The production default is 4096
    /// (`MultiLineWriter::new`); the bug is a function of `record > capacity`,
    /// not of the capacity's value, so a small one keeps the fixtures readable.
    const CAPACITY: usize = 16;

    #[test]
    fn an_oversized_record_on_a_fresh_writer_does_not_panic() {
        // An EMPTY buffer is the initial state: the partial flush computed
        // `len = 1` against a zero-length `Vec`.
        let mut writer = MultiLineWriter::with_capacity(CAPACITY, Vec::new());
        let record = vec![b'a'; CAPACITY * 4];

        let written = writer
            .write(&record)
            .expect("a record larger than the capacity is written straight through");

        assert_eq!(
            written,
            record.len(),
            "the oversized record must be handed to the inner writer whole"
        );
        assert_eq!(
            writer.get_ref(),
            &record,
            "the inner writer must receive exactly the oversized record"
        );
    }

    #[test]
    fn an_oversized_record_after_a_flush_does_not_panic() {
        // The same empty buffer, reached the way a live logger reaches it: any
        // previous `flush()` leaves it behind.
        let mut writer = MultiLineWriter::with_capacity(CAPACITY, Vec::new());
        writer.write_all(b"x\n").expect("a short line is buffered");
        writer.flush().expect("the flush empties the buffer");
        assert_eq!(
            writer.get_ref(),
            b"x\n",
            "the short line reached the inner writer"
        );

        let record = vec![b'b'; CAPACITY * 4];
        let written = writer
            .write(&record)
            .expect("a record larger than the capacity is written straight through");

        assert_eq!(written, record.len());
        assert_eq!(
            &writer.get_ref()[2..],
            &record[..],
            "the oversized record must follow the already-flushed line"
        );
    }

    #[test]
    fn a_partial_flush_still_stops_at_the_last_newline() {
        // The clamp must not change the path it was NOT meant to touch: with a
        // non-empty buffer, a partial flush still writes up to and including
        // the last newline and keeps the unterminated tail buffered.
        let mut writer = MultiLineWriter::with_capacity(CAPACITY, Vec::new());
        writer
            .write_all(b"aaaa\nbb")
            .expect("buffered below capacity");
        assert!(
            writer.get_ref().is_empty(),
            "nothing reaches the inner writer before a flush is triggered"
        );

        // 7 + 10 > 16 triggers the partial flush of the completed line only.
        writer
            .write_all(b"cccccccccc")
            .expect("triggers a partial flush");
        assert_eq!(
            writer.get_ref(),
            b"aaaa\n",
            "a partial flush writes up to and including the last newline"
        );

        writer.flush().expect("the final flush drains the tail");
        assert_eq!(
            writer.get_ref(),
            b"aaaa\nbbcccccccccc",
            "the buffered tail must survive the partial flush"
        );
    }

    /// Keeps what each call gave it. In a log file that several processes
    /// share, a line of another one may come between two calls.
    #[derive(Default)]
    struct Calls(Vec<Vec<u8>>);

    impl Write for Calls {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.push(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A log line arrives in pieces, and a client chooses how long some of
    /// them are. Here three pieces of a line take every length around that of
    /// the buffer.
    ///
    /// TO SEE THIS RED: in `MultiLineWriter::write`, drop
    /// `self.buf.is_empty()`, and a long piece comes before the beginning of
    /// its line. Or make the partial branch of `flush_buf`
    /// `self.whole_len.max(1)`, which it was when no line was whole, and the
    /// first byte of a line leaves without the rest.
    #[test]
    fn lines_leave_whole_and_in_order() {
        let lengths = [0, 1, CAPACITY - 1, CAPACITY, CAPACITY + 1, CAPACITY * 3];
        for first in lengths {
            for second in lengths {
                for third in lengths {
                    let mut writer = MultiLineWriter::with_capacity(CAPACITY, Calls::default());
                    let line = [
                        b"<".to_vec(),
                        vec![b'a'; first],
                        vec![b'b'; second],
                        vec![b'c'; third],
                        b">\n".to_vec(),
                    ];
                    for piece in line.iter().chain(&line).chain(&line) {
                        writer.write_all(piece).expect("the piece is written");
                    }

                    let lengths = (first, second, third);
                    for call in &writer.get_ref().0 {
                        assert!(call.ends_with(b"\n"), "{lengths:?}: {call:?} cuts a line");
                    }
                    writer.flush().expect("the last lines leave");
                    assert_eq!(
                        writer.get_ref().0.concat(),
                        line.concat().repeat(3),
                        "{lengths:?}"
                    );
                }
            }
        }
    }

    /// One piece may hold several lines, and all of them leave.
    ///
    /// TO SEE THIS RED: in `MultiLineWriter::write`, look for the first line
    /// break of the piece instead of the last one.
    #[test]
    fn every_line_of_a_piece_leaves() {
        let mut writer = MultiLineWriter::with_capacity(CAPACITY, Calls::default());
        writer.write_all(b"a\nb\nc").expect("the piece is written");
        writer
            .write_all(&[b'd'; CAPACITY])
            .expect("the piece is written");
        assert_eq!(writer.get_ref().0, [b"a\nb\n"]);
    }

    /// TO SEE THIS RED: in `MultiLineWriter::write_record`, leave `whole_len`
    /// as `write_all` set it. A record is then cut after the last of its bytes
    /// that reads as a line break.
    #[test]
    fn a_record_leaves_whole_whatever_it_holds() {
        let mut writer = MultiLineWriter::with_capacity(CAPACITY, Calls::default());
        let mut records = Vec::new();
        for length in 0..CAPACITY * 3 {
            let record = [vec![b'a'; length], b"\nb;".to_vec()].concat();
            writer.write_record(&record).expect("the record is written");
            records.extend(record);
        }
        for call in &writer.get_ref().0 {
            assert!(call.ends_with(b"\nb;"), "{call:?} cuts a record");
        }
        writer.flush().expect("the last records leave");
        assert_eq!(writer.get_ref().0.concat(), records);
    }

    /// The buffer grows for a line that it has no room for. What waits before
    /// the lines leave does not: otherwise one long request would make every
    /// line after it reach the file later.
    ///
    /// TO SEE THIS RED: in `MultiLineWriter::write`, compare with
    /// `self.buf.capacity()` again instead of `self.capacity`.
    #[test]
    fn a_long_line_does_not_make_the_next_ones_wait() {
        let mut writer = MultiLineWriter::with_capacity(CAPACITY, Calls::default());
        for piece in [vec![b'a'; CAPACITY - 1], vec![b'b'; CAPACITY * 9]] {
            writer.write_all(&piece).expect("the piece is written");
        }
        writer.write_all(b"\n").expect("the line ends");

        for sent in 1..=5 {
            for _ in 0..CAPACITY / 4 {
                writer.write_all(b"abc\n").expect("a short line");
            }
            assert_eq!(
                writer.get_ref().0.len(),
                sent,
                "as many bytes as the buffer was made for send what waits"
            );
        }
    }
}
