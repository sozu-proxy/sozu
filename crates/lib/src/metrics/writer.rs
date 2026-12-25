#[cfg(target_env = "musl")]
use std::mem;
use std::{
    io::{self, Write},
    net::SocketAddr,
};
#[cfg(target_os = "linux")]
use std::{
    io::{Error, ErrorKind},
    os::unix::io::{AsRawFd, RawFd},
};

#[cfg(target_os = "linux")]
use libc::{c_uint, c_void, iovec, msghdr};
use mio::net::UdpSocket;

pub struct MetricSocket {
    pub addr: SocketAddr,
    pub socket: UdpSocket,
}

impl Write for MetricSocket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.socket.send_to(buf, self.addr)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
pub type MetricsWriter = sozu_command::writer::MultiLineWriter<MetricSocket>;

/// The payload a packet may reach before the line that would pass it opens the next one.
#[cfg(target_os = "linux")]
const PACKET_SIZE: usize = 502;

/// Writes metrics on its UDP socket
///
/// The lines wait in `buf`, cut into packets that end on a line boundary, and one
/// `sendmmsg(2)` sends every packet that is closed. The packet that is still open stays in
/// `buf` until a later line closes it, or `MetricsWriter::flush_lines` does.
///
/// `packet_indexes`, `last_packet_start` and `last_newline` are offsets into `buf`. Whatever
/// removes bytes from the front of `buf` moves all three back by as much, and only
/// `MetricsWriter::release_sent` does: a send that fails, or that takes part of the packets,
/// leaves the offsets where the bytes are.
#[cfg(target_os = "linux")]
pub struct MetricsWriter {
    inner: Option<MetricSocket>,
    buf: Vec<u8>,
    /// Offset of the last newline written, or 0 when `buf` holds none.
    last_newline: usize,
    /// Offset where the open packet starts: the end of the last closed one.
    last_packet_start: usize,
    panicked: bool,
    /// Where each closed packet ends, in order. A packet starts where the previous one ends,
    /// the first one at 0, and every end is the offset of a newline: the newline opens the
    /// next packet.
    packet_indexes: Vec<usize>,
}

#[cfg(target_os = "linux")]
impl MetricsWriter {
    pub fn new(inner: MetricSocket) -> MetricsWriter {
        MetricsWriter::with_capacity(16384, inner)
    }

    pub fn with_capacity(capacity: usize, inner: MetricSocket) -> MetricsWriter {
        MetricsWriter {
            inner: Some(inner),
            buf: Vec::with_capacity(capacity),
            panicked: false,
            last_newline: 0,
            last_packet_start: 0,
            packet_indexes: vec![],
        }
    }

    pub fn get_ref(&self) -> &MetricSocket {
        self.inner.as_ref().unwrap()
    }

    pub fn get_mut(&mut self) -> &mut MetricSocket {
        self.inner.as_mut().unwrap()
    }

    /// Close the open packet at its last line, and send every packet. `Write::flush` leaves
    /// the open one in `buf`, for the lines to come.
    pub fn flush_lines(&mut self) -> io::Result<()> {
        if self.last_newline > self.last_packet_start {
            self.packet_indexes.push(self.last_newline);
            self.last_packet_start = self.last_newline;
        }

        #[cfg(debug_assertions)]
        self.check_invariants();

        self.flush()
    }

    /// Send every closed packet on the socket.
    fn flush_buf(&mut self) -> io::Result<()> {
        let fd = self.get_ref().socket.as_raw_fd();
        // SAFETY: `flush_with` hands over headers it has just built over `self.buf`, which
        // nothing touches until the call returns.
        self.flush_with(|messages| unsafe { send_messages(fd, messages) })
    }

    /// Hand the closed packets to `send` until none is left or `send` fails. `send` answers
    /// how many of the messages it was given left, counted from the first.
    ///
    /// The packets that left are released after each call, so the writer describes its
    /// buffer exactly whenever this returns: after a batch the kernel took in part, and
    /// after an error that follows such a batch.
    fn flush_with<F>(&mut self, mut send: F) -> io::Result<()>
    where
        F: FnMut(&mut [libc::mmsghdr]) -> io::Result<usize>,
    {
        while !self.packet_indexes.is_empty() {
            let Some(iovs) = self.packet_iovecs() else {
                // Offsets that do not describe `buf` cannot be sent and cannot be repaired:
                // drop what is buffered instead of describing memory that is not a packet.
                debug_assert!(false, "a packet offset points outside the buffer");
                self.discard();
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "the metrics packets were out of step with their buffer and were dropped",
                ));
            };
            let mut messages = iovs.iter().map(message_for).collect::<Vec<_>>();

            self.panicked = true;
            let outcome = send(&mut messages);
            self.panicked = false;

            match outcome {
                Ok(0) => {
                    return Err(Error::new(
                        ErrorKind::WriteZero,
                        "failed to write the buffered data",
                    ));
                }
                Ok(sent) => {
                    debug_assert!(sent <= messages.len(), "more packets left than were given");
                    self.release_sent(sent.min(messages.len()));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The closed packets as `iovec`s over `buf`, or `None` if an offset does not fit `buf`.
    fn packet_iovecs(&self) -> Option<Vec<iovec>> {
        let mut start = 0;
        let mut iovs = Vec::with_capacity(self.packet_indexes.len());
        for &end in &self.packet_indexes {
            // `get` refuses an end before its start as well as one past the buffer.
            let packet = self.buf.get(start..end)?;
            iovs.push(iovec {
                iov_base: packet.as_ptr() as *mut c_void,
                iov_len: packet.len(),
            });
            start = end;
        }
        Some(iovs)
    }

    /// The first `sent` packets left: remove their bytes from `buf` and move every offset
    /// back by as much, so that the packets that stay are described as they were.
    fn release_sent(&mut self, sent: usize) {
        debug_assert!(sent > 0, "nothing to release");
        debug_assert!(
            sent <= self.packet_indexes.len(),
            "more packets released than were closed"
        );
        let Some(&written) = sent
            .checked_sub(1)
            .and_then(|last| self.packet_indexes.get(last))
        else {
            return;
        };
        debug_assert!(written <= self.buf.len(), "a packet ends past the buffer");
        debug_assert!(
            written <= self.last_packet_start && written <= self.last_newline,
            "a closed packet ends past the open one"
        );

        self.packet_indexes.drain(..sent);
        self.buf.drain(..written.min(self.buf.len()));
        for index in &mut self.packet_indexes {
            *index = index.saturating_sub(written);
        }
        self.last_packet_start = self.last_packet_start.saturating_sub(written);
        self.last_newline = self.last_newline.saturating_sub(written);

        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Forget the line a failed write leaves unfinished. The caller gives that line up, and
    /// what it had already written of it would otherwise be sent glued to the next line.
    fn drop_unfinished_line(&mut self) {
        let complete = match self.buf.get(self.last_newline) {
            Some(b'\n') => self.last_newline + 1,
            _ => 0,
        };
        debug_assert!(
            self.packet_indexes.iter().all(|end| *end < complete),
            "a closed packet reaches into the unfinished line"
        );
        self.buf.truncate(complete);

        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Drop everything that is buffered.
    fn discard(&mut self) {
        self.buf.clear();
        self.packet_indexes.clear();
        self.last_packet_start = 0;
        self.last_newline = 0;
    }

    /// What `flush_with` relies on before it describes `buf` to the kernel, checked after
    /// every change of the buffer or of an offset. Compiled out in release.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        let mut start = 0;
        for &end in &self.packet_indexes {
            debug_assert!(
                start < end,
                "packet ends must strictly increase: {start} then {end}"
            );
            debug_assert!(
                self.buf.get(end) == Some(&b'\n'),
                "a packet must end on a newline of the buffer, not at {end}"
            );
            start = end;
        }
        debug_assert_eq!(
            self.last_packet_start, start,
            "the open packet must start where the last closed one ends"
        );
        debug_assert!(
            self.last_packet_start <= self.last_newline,
            "the last newline ({}) must not precede the open packet ({})",
            self.last_newline,
            self.last_packet_start
        );
        debug_assert!(
            self.last_newline == 0 || self.buf.get(self.last_newline) == Some(&b'\n'),
            "last_newline ({}) must be 0 or the offset of a newline",
            self.last_newline
        );
    }
}

/// The `sendmmsg(2)` header of one packet.
#[cfg(all(target_os = "linux", not(target_env = "musl")))]
fn message_for(iov: &iovec) -> libc::mmsghdr {
    libc::mmsghdr {
        msg_hdr: msghdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: iov as *const iovec as *mut iovec,
            msg_iovlen: 1,
            msg_control: std::ptr::null_mut(),
            msg_controllen: 0,
            msg_flags: 0,
        },
        msg_len: 0,
    }
}

/// The `sendmmsg(2)` header of one packet.
#[cfg(all(target_os = "linux", target_env = "musl"))]
fn message_for(iov: &iovec) -> libc::mmsghdr {
    // Musl's `msghdr` has private padding fields, so we cannot construct it with struct
    // literal syntax. `mem::uninitialized` has been UB since Rust 1.39 (its frozen-bits
    // guarantee was removed in favour of `MaybeUninit`). All non-padding fields are explicit
    // pointers, lengths, or flags for which zero is the valid null / empty representation,
    // so `MaybeUninit::zeroed` is both safe and correct.
    // SAFETY: `msghdr` is a C POD — every byte pattern is a legal representation, so
    // zero-init satisfies `assume_init`'s invariant.
    let mut mhdr: msghdr = unsafe { mem::MaybeUninit::zeroed().assume_init() };
    mhdr.msg_name = std::ptr::null_mut();
    mhdr.msg_namelen = 0;
    mhdr.msg_iov = iov as *const iovec as *mut _;
    mhdr.msg_iovlen = 1;
    mhdr.msg_control = std::ptr::null_mut();
    mhdr.msg_controllen = 0;
    mhdr.msg_flags = 0;
    libc::mmsghdr {
        msg_hdr: mhdr,
        msg_len: 0,
    }
}

/// One `sendmmsg(2)` on `fd`: how many of `messages` left, counted from the first.
///
/// # Safety
///
/// Every header's `msg_iov` must point to one `iovec` that describes initialized memory, and
/// both must stay alive and unchanged until the call returns.
#[cfg(target_os = "linux")]
unsafe fn send_messages(fd: RawFd, messages: &mut [libc::mmsghdr]) -> io::Result<usize> {
    // SAFETY: the pointer and the length come from one live slice, and the caller vouches
    // for what the headers point to. The kernel writes `msg_len` in place and returns the
    // number of messages sent, or -1.
    let sent = unsafe { libc::sendmmsg(fd, messages.as_mut_ptr(), messages.len() as c_uint, 0) };
    if sent < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(sent as usize)
    }
}

#[cfg(target_os = "linux")]
impl Write for MetricsWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.buf.len() + buf.len() > self.buf.capacity()
            && let Err(e) = self.flush_buf()
        {
            self.drop_unfinished_line();
            return Err(e);
        }
        if buf.len() >= self.buf.capacity() {
            self.panicked = true;
            let r = self.get_mut().write(buf);
            self.panicked = false;
            r
        } else {
            if let Some(i) = memchr::memrchr(b'\n', buf) {
                let newline_index = self.buf.len() + i;

                // we limit UDP payload size to 502 bytes: the line that passes it closes the
                // packet at the newline before it. A packet with no line in it is not
                // closed, there is nothing to send.
                if newline_index - self.last_packet_start > PACKET_SIZE
                    && self.last_newline > self.last_packet_start
                {
                    self.last_packet_start = self.last_newline;
                    self.packet_indexes.push(self.last_newline);
                }

                self.last_newline = newline_index;
            };

            let written = self.buf.write(buf);

            #[cfg(debug_assertions)]
            self.check_invariants();

            written
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buf().and_then(|()| self.get_mut().flush())
    }
}

#[cfg(target_os = "linux")]
impl Drop for MetricsWriter {
    fn drop(&mut self) {
        // No flush while the thread unwinds: an assertion that fails in it would turn the
        // panic that is already under way into an abort.
        if self.inner.is_some() && !self.panicked && !std::thread::panicking() {
            // dtors should not panic, so we ignore a failed flush
            let _r = self.flush_buf();
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{net::UdpSocket as StdUdpSocket, time::Duration};

    use super::*;

    /// A collector on the loopback interface.
    fn collector() -> StdUdpSocket {
        let collector = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        collector
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        collector
    }

    /// A writer whose socket is bound on the loopback interface and connected to nothing:
    /// every `sendmmsg(2)` fails with `EDESTADDRREQ` until `connect` gives it a collector.
    fn unconnected_writer() -> MetricsWriter {
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        MetricsWriter::new(MetricSocket {
            addr: socket.local_addr().unwrap(),
            socket: UdpSocket::from_std(socket),
        })
    }

    fn connect(writer: &MetricsWriter, collector: &StdUdpSocket) {
        writer
            .get_ref()
            .socket
            .connect(collector.local_addr().unwrap())
            .unwrap();
    }

    /// The next `count` datagrams `collector` receives.
    fn datagrams(collector: &StdUdpSocket, count: usize) -> Vec<Vec<u8>> {
        let mut buffer = [0u8; 65_536];
        (0..count)
            .map(|_| {
                let size = collector.recv(&mut buffer).expect("a datagram is missing");
                buffer[..size].to_vec()
            })
            .collect()
    }

    /// A small deterministic generator: the cases must replay.
    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % bound as u64) as usize
        }
    }

    /// One metric line, written the way `NetworkDrain` writes them: `write_fmt` hands the
    /// writer one piece per argument. Returns the line if the writer took it.
    fn write_line(writer: &mut MetricsWriter, key: &str, value: usize) -> Option<Vec<u8>> {
        writer
            .write_fmt(format_args!("sozu.{}.{}:{}|c\n", "WRK-00", key, value))
            .ok()
            .map(|()| format!("sozu.WRK-00.{key}:{value}|c\n").into_bytes())
    }

    /// What must hold for datagrams that carry `taken`, the lines the writer took, when
    /// `buffered` is what it still holds: every byte left once and in order, the cuts fall
    /// on line boundaries, no datagram is empty, and none passes the packet size unless it
    /// is one line that does.
    fn assert_whole_lines(datagrams: &[Vec<u8>], buffered: &[u8], taken: &[u8]) {
        let mut stream = datagrams.concat();
        let mut cut = 0;
        for (number, datagram) in datagrams.iter().enumerate() {
            assert!(!datagram.is_empty(), "datagram {number} is empty");
            assert!(
                cut == 0 || taken.get(cut) == Some(&b'\n'),
                "datagram {number} starts inside a line, at offset {cut} of what was written"
            );
            let lines = datagram[1..].iter().filter(|byte| **byte == b'\n').count() + 1;
            assert!(
                datagram.len() <= PACKET_SIZE || lines == 1,
                "datagram {number} holds {} bytes in {lines} lines",
                datagram.len()
            );
            cut += datagram.len();
        }
        stream.extend_from_slice(buffered);
        assert!(
            stream == taken,
            "what left and what is buffered differ from what was written, from offset {:?} on \
             ({} bytes against {})",
            stream
                .iter()
                .zip(taken)
                .position(|(got, wanted)| got != wanted),
            stream.len(),
            taken.len()
        );
    }

    /// The collector is down: a flush fails with nothing sent. It comes back: the packets
    /// that waited leave, then the lines written during the outage, each of them whole.
    ///
    /// A failed flush used to reset `last_newline` and `last_packet_start` as if the buffer
    /// had left, while `packet_indexes` kept its offsets. The next packet was then closed at
    /// offset 0, behind the ones that waited.
    ///
    /// TO SEE THIS RED: in `MetricsWriter::flush_with`, set `last_newline` and
    /// `last_packet_start` to 0 before returning the error of `send`, as the code did. This
    /// case then stops on `the open packet must start where the last closed one ends`.
    #[test]
    fn a_collector_that_comes_back_receives_whole_lines() {
        let mut writer = unconnected_writer();
        let mut taken = Vec::new();

        for value in 0..100 {
            let line = write_line(&mut writer, "outage.before.the.failed.flush", value);
            taken.extend(line.expect("the buffer has room"));
        }
        let waiting = writer.packet_indexes.len();
        assert!(waiting >= 3, "several packets must be closed");

        let refused = writer.flush().expect_err("no collector is connected");
        assert_eq!(refused.raw_os_error(), Some(libc::EDESTADDRREQ));
        assert_eq!(
            writer.packet_indexes.len(),
            waiting,
            "a flush that sent nothing keeps its packets"
        );
        assert_eq!(writer.buf, taken, "and keeps their bytes");

        for value in 0..100 {
            let line = write_line(&mut writer, "outage.after.the.failed.flush", value);
            taken.extend(line.expect("the buffer has room"));
        }

        let collector = collector();
        connect(&writer, &collector);
        let closed = writer.packet_indexes.len();
        writer.flush().expect("the collector is back");
        assert!(writer.packet_indexes.is_empty());
        assert_whole_lines(&datagrams(&collector, closed), &writer.buf, &taken);
    }

    /// A batch the kernel takes in part, then an error: the packets that left are gone and
    /// the others are still described where they are.
    ///
    /// TO SEE THIS RED: in `MetricsWriter::release_sent`, remove the loop that moves
    /// `packet_indexes` back. The case then stops on `a packet must end on a newline of the
    /// buffer`.
    #[test]
    fn a_batch_cut_short_then_refused_keeps_the_rest() {
        let collector = collector();
        let mut writer = unconnected_writer();
        connect(&writer, &collector);
        let fd = writer.get_ref().socket.as_raw_fd();
        let mut taken = Vec::new();

        for value in 0..120 {
            let line = write_line(&mut writer, "partial.before", value);
            taken.extend(line.expect("the buffer has room"));
        }
        let closed = writer.packet_indexes.len();
        assert!(closed >= 4, "several packets must be closed");
        let first_packets = writer.packet_indexes[..2].to_vec();
        let length = writer.buf.len();

        // The kernel takes two packets, then refuses the rest.
        let mut calls = 0;
        let refused = writer
            .flush_with(|messages| {
                calls += 1;
                if calls == 1 {
                    // SAFETY: the headers are the ones `flush_with` built, over its buffer.
                    unsafe { send_messages(fd, &mut messages[..2]) }
                } else {
                    Err(Error::from(ErrorKind::ConnectionRefused))
                }
            })
            .expect_err("the second call fails");
        assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
        assert_eq!(writer.packet_indexes.len(), closed - 2);
        assert_eq!(writer.buf.len(), length - first_packets[1]);
        let mut received = datagrams(&collector, 2);
        assert_eq!(received[0].len(), first_packets[0]);

        // More lines, and a flush that goes through.
        for value in 0..60 {
            let line = write_line(&mut writer, "partial.after", value);
            taken.extend(line.expect("the buffer has room"));
        }
        let closed = writer.packet_indexes.len();
        writer.flush().expect("the collector takes everything");
        received.extend(datagrams(&collector, closed));
        assert_whole_lines(&received, &writer.buf, &taken);
    }

    /// Lines of every length, flushed at random through batches the kernel takes whole, in
    /// part, or refuses: what the collector receives is what was written, cut on lines.
    ///
    /// TO SEE THIS RED: in `MetricsWriter::release_sent`, remove any of the three
    /// `saturating_sub` that move an offset back. Or, in `Write::write`, close a packet
    /// without asking that `last_newline` be past `last_packet_start`: a packet with no line
    /// in it is closed and the case stops on `packet ends must strictly increase: 0 then 0`.
    #[test]
    fn partial_batches_and_errors_never_change_what_leaves() {
        let mut cut_then_refused = 0;
        for seed in 1..=150u64 {
            let collector = collector();
            let mut writer = unconnected_writer();
            connect(&writer, &collector);
            let fd = writer.get_ref().socket.as_raw_fd();
            let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut taken = Vec::new();
            let mut received = Vec::new();

            for value in 0..150 + random.below(300) {
                // One key in sixteen is longer than a packet.
                let key = if random.below(16) == 0 {
                    "k".repeat(PACKET_SIZE + random.below(300))
                } else {
                    "k".repeat(1 + random.below(120))
                };
                let line = write_line(&mut writer, &key, value);
                taken.extend(line.expect("the flushes below keep room in the buffer"));

                if random.below(8) == 0 || writer.buf.len() > 8_192 {
                    let mut sent = 0;
                    let mut cut = false;
                    let must_drain = writer.buf.len() > 8_192;
                    let outcome = writer.flush_with(|messages| {
                        let take = match random.below(4) {
                            _ if must_drain => messages.len(),
                            0 => 0,
                            1 => messages.len(),
                            _ => 1 + random.below(messages.len()),
                        };
                        if take == 0 {
                            if cut {
                                cut_then_refused += 1;
                            }
                            return Err(Error::from(ErrorKind::ConnectionRefused));
                        }
                        cut = take < messages.len();
                        sent += take;
                        // SAFETY: the headers are the ones `flush_with` built, over its
                        // buffer.
                        unsafe { send_messages(fd, &mut messages[..take]) }
                    });
                    assert!(
                        outcome.is_ok() || !must_drain,
                        "seed {seed}: the collector took everything"
                    );
                    received.extend(datagrams(&collector, sent));
                }
            }

            let closed = writer.packet_indexes.len();
            writer.flush().expect("the collector takes everything");
            received.extend(datagrams(&collector, closed));
            assert_whole_lines(&received, &writer.buf, &taken);
        }
        // The cases must reach what they are about, or the comparison proves nothing.
        assert!(
            cut_then_refused >= 100,
            "only {cut_then_refused} batches were cut short and then refused"
        );
    }

    /// The buffer is full and the collector is down: the line that does not fit is refused
    /// whole. What `write_fmt` had already written of it is not left in the buffer, where
    /// the next line would follow it.
    ///
    /// TO SEE THIS RED: in `Write::write` for `MetricsWriter`, remove the call to
    /// `drop_unfinished_line`. The buffer then ends with `sozu.WRK-00.full.buffer:`.
    #[test]
    fn a_line_refused_for_lack_of_room_leaves_nothing_behind() {
        let mut writer = unconnected_writer();
        let capacity = writer.buf.capacity();
        let mut taken = Vec::new();

        let mut refused = 0;
        for value in 0..2_000 {
            match write_line(&mut writer, "full.buffer", value) {
                Some(line) => taken.extend(line),
                None => refused += 1,
            }
            assert!(
                writer.buf == taken,
                "the buffer ends with {:?}, which no accepted line ends with",
                String::from_utf8_lossy(&writer.buf[writer.buf.len().saturating_sub(24)..])
            );
        }
        assert!(refused >= 1_000, "the buffer must fill: {refused} refusals");
        assert_eq!(writer.buf.capacity(), capacity, "the buffer must not grow");

        let collector = collector();
        connect(&writer, &collector);
        let closed = writer.packet_indexes.len();
        writer.flush().expect("the collector is back");
        assert_whole_lines(&datagrams(&collector, closed), &writer.buf, &taken);
    }

    /// A collector that answers "port unreachable": the kernel reports each ICMP error on a
    /// later send, so a batch is cut after its first datagram and a flush now and then fails
    /// before it sends anything. The writer keeps describing its buffer through all of it.
    ///
    /// TO SEE THIS RED: as for `a_collector_that_comes_back_receives_whole_lines`.
    #[test]
    fn an_unreachable_collector_does_not_wedge_the_writer() {
        // A socket connected to itself holds a port and matches no datagram of ours: the
        // kernel answers them with ICMP port unreachable, and no other test can be given
        // that port in the meantime.
        let holder = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        holder.connect(holder.local_addr().unwrap()).unwrap();
        let mut writer = unconnected_writer();
        connect(&writer, &holder);
        let capacity = writer.buf.capacity();
        let mut taken = Vec::new();

        for round in 0..20 {
            for value in 0..100 {
                if let Some(line) = write_line(&mut writer, "unreachable.collector", value) {
                    taken.extend(line);
                }
            }
            match writer.flush() {
                Ok(()) => assert!(
                    writer.packet_indexes.is_empty(),
                    "round {round}: a flush that succeeds leaves no closed packet"
                ),
                Err(e) => assert_eq!(
                    e.kind(),
                    ErrorKind::ConnectionRefused,
                    "round {round}: the only error is the collector's refusal"
                ),
            }
            assert!(
                taken.ends_with(&writer.buf),
                "round {round}: the buffer is not the end of what was written"
            );
            assert_eq!(
                writer.buf.capacity(),
                capacity,
                "round {round}: the buffer must not grow"
            );
        }
    }

    /// `flush_lines` sends the line just written, which `flush` keeps for the packet to
    /// fill up, and sends no line twice.
    ///
    /// TO SEE THIS RED: in `MetricsWriter::flush_lines`, call `flush` and nothing else. The
    /// first datagram never comes.
    #[test]
    fn flush_lines_sends_the_open_packet() {
        let collector = collector();
        let mut writer = unconnected_writer();
        connect(&writer, &collector);
        let mut taken = Vec::new();

        for value in 0..3 {
            taken.extend(write_line(&mut writer, "one.line", value).expect("room"));
            let before = writer.buf.clone();
            writer.flush().expect("no packet is closed");
            assert_eq!(writer.buf, before, "`flush` keeps the open packet");

            writer.flush_lines().expect("the collector takes it");
            assert_eq!(
                writer.buf, b"\n",
                "only the newline that opens a packet is left"
            );
            writer.flush_lines().expect("nothing to send");
        }

        let received = datagrams(&collector, 3);
        assert_whole_lines(&received, &writer.buf, &taken);
        collector.set_nonblocking(true).unwrap();
        let more = collector.recv(&mut [0; 16]).map_err(|e| e.kind());
        assert_eq!(more, Err(ErrorKind::WouldBlock), "a datagram too many");
    }

    /// Both flushes, at random between lines of every length: what the collector receives
    /// is what was written, cut on lines.
    ///
    /// TO SEE THIS RED: in `MetricsWriter::flush_lines`, leave `last_packet_start` where it
    /// is. The case then stops on `the open packet must start where the last closed one
    /// ends`.
    #[test]
    fn the_two_flushes_never_change_what_leaves() {
        for seed in 1..=50u64 {
            let collector = collector();
            let mut writer = unconnected_writer();
            connect(&writer, &collector);
            let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut taken = Vec::new();
            let mut received = Vec::new();

            for value in 0..200 {
                let key = "k".repeat(1 + random.below(PACKET_SIZE + 100));
                taken.extend(write_line(&mut writer, &key, value).expect("room"));
                let closed = writer.packet_indexes.len();
                match random.below(4) {
                    0 => {
                        writer.flush().expect("the collector takes everything");
                        received.extend(datagrams(&collector, closed));
                    }
                    1 => {
                        writer
                            .flush_lines()
                            .expect("the collector takes everything");
                        received.extend(datagrams(&collector, closed + 1));
                    }
                    _ => {}
                }
            }
            assert_whole_lines(&received, &writer.buf, &taken);
        }
    }

    /// Offsets that do not describe the buffer are refused before any pointer is built.
    ///
    /// TO SEE THIS RED: in `MetricsWriter::packet_iovecs`, skip a packet that `get` refuses
    /// instead of answering `None`.
    #[test]
    fn packets_out_of_step_with_the_buffer_are_not_described() {
        let mut writer = unconnected_writer();
        for value in 0..60 {
            write_line(&mut writer, "offsets", value).expect("the buffer has room");
        }
        assert!(writer.packet_iovecs().is_some());

        let ends = writer.packet_indexes.clone();
        writer.packet_indexes = vec![ends[1], ends[0]];
        assert!(writer.packet_iovecs().is_none(), "an end before its start");
        writer.packet_indexes = vec![ends[0], writer.buf.len() + 1];
        assert!(writer.packet_iovecs().is_none(), "an end past the buffer");

        // Leave a state `Drop` can flush.
        writer.packet_indexes = ends;
    }
}
