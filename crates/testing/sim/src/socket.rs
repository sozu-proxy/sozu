//! A pair of Unix stream sockets held in memory, and the kernel under them.
//!
//! A harness gives a [`Socket`] to a `Channel` in place of the real one. It
//! chooses how much a pair holds and whether its calls may be cut short. The rest
//! is what Linux does with a real pair, and the tests of this module play the same
//! scripts against both:
//!
//! - **Bytes.** They are read in order, then `ECONNRESET` if the peer closed
//!   without having read everything, then the end of the stream. Writing to a peer
//!   that closed is `EPIPE`.
//! - **Room.** A write goes in, piece by piece, as long as the socket is not full,
//!   so it may exceed its size. A full socket is writable again once three quarters
//!   of it are free.
//! - **Events.** [`Socket::poll`] reports a change once, as `EPOLLET` does. Nothing
//!   reports again the bytes that a reader left behind.
//! - **Blocking calls.** The rest of the system runs in the meantime
//!   ([`Socket::while_blocked`]), and the clock only moves when that brought
//!   nothing.

use std::{
    cell::{RefCell, RefMut},
    collections::{BTreeMap, VecDeque},
    io::{self, ErrorKind, Read, Write},
    os::fd::{AsRawFd, RawFd},
    rc::Rc,
    time::{Duration, Instant},
};

use mio::{Interest, Registry, Token, event::Source};
use moonpool_walk::Rng;
use sozu_command_lib::{channel::ChannelStream, ready::Ready};

/// How many times one blocking call waits before it is called stuck.
const PATIENCE: usize = 10_000;

/// What a pair of sockets is like.
#[derive(Clone, Copy, Debug)]
pub struct Kernel {
    /// The bytes that each end may write before it has to wait for the other: the
    /// first of the pair, then the second.
    pub sizes: [usize; 2],
    /// Bytes may arrive in the middle of a read, and a signal may interrupt a
    /// blocking call.
    pub cuts: bool,
    /// An event names what changed, as `kqueue` does, and not all that holds, as
    /// `epoll` does.
    pub only_changes: bool,
}

/// One descriptor of one end, and the poller that watches it. The end closes with
/// its last descriptor.
pub struct Socket {
    pair: Rc<RefCell<Pair>>,
    side: usize,
    descriptor: usize,
}

struct Pair {
    kernel: Kernel,
    rng: Rng,
    now: Instant,
    ends: [End; 2],
}

#[derive(Default)]
struct End {
    /// The open descriptors, each with what changed since its poller last looked.
    /// `None` while nobody watches it.
    descriptors: BTreeMap<usize, Option<Ready>>,
    /// What the peer wrote, in the pieces that the kernel made of it. A piece
    /// takes its room until it was read to its end.
    pieces: VecDeque<Vec<u8>>,
    /// The bytes of the first piece that were read.
    read: usize,
    /// The bytes that this end wrote since the pair exists.
    written: u64,
    /// The peer closed without reading everything, and nobody was told yet.
    reset: bool,
    /// The next write fails.
    write_fails: bool,
    blocking: bool,
    read_timeout: Option<Duration>,
    others: Option<Rc<dyn Fn()>>,
}

impl End {
    fn held(&self) -> usize {
        self.pieces.iter().map(Vec::len).sum()
    }

    fn notify(&mut self, change: Ready) {
        for changes in self.descriptors.values_mut().flatten() {
            changes.insert(change);
        }
    }
}

impl Pair {
    /// `unix_writable`, in `net/unix/af_unix.c`.
    fn has_room(&self, side: usize) -> bool {
        self.ends[1 - side].held() * 4 <= self.kernel.sizes[side]
    }

    /// `unix_poll`, in `net/unix/af_unix.c`, as `Ready::from` reads it.
    fn state(&self, side: usize) -> Ready {
        let mut state = Ready::EMPTY;
        if !self.ends[side].pieces.is_empty() {
            state.insert(Ready::READABLE);
        }
        if self.has_room(side) {
            state.insert(Ready::WRITABLE);
        }
        if self.ends[1 - side].descriptors.is_empty() {
            state.insert(Ready::READABLE | Ready::HUP | Ready::WRITE_CLOSED);
        }
        if self.ends[side].reset {
            state.insert(Ready::ERROR);
        }
        state
    }

    fn read(&mut self, side: usize, space: &mut [u8]) -> io::Result<usize> {
        let closed = self.ends[1 - side].descriptors.is_empty();
        let end = &mut self.ends[side];
        let unread = end.held() - end.read;
        if unread == 0 {
            return match (std::mem::take(&mut end.reset), closed) {
                (true, _) => Err(ErrorKind::ConnectionReset.into()),
                (false, true) => Ok(0),
                (false, false) => Err(ErrorKind::WouldBlock.into()),
            };
        }
        let mut wanted = unread.min(space.len());
        if self.kernel.cuts && self.rng.chance(1, 4) {
            // The bytes after the cut arrived once the read was over.
            wanted = 1 + self.rng.index(wanted).unwrap_or(0);
            end.notify(Ready::READABLE);
        }
        let mut count = 0;
        while count < wanted {
            let end = &mut self.ends[side];
            let piece = &end.pieces[0][end.read..];
            let taken = piece.len().min(wanted - count);
            space[count..count + taken].copy_from_slice(&piece[..taken]);
            count += taken;
            end.read += taken;
            if end.read == end.pieces[0].len() {
                end.pieces.pop_front();
                end.read = 0;
                if self.has_room(1 - side) {
                    self.ends[1 - side].notify(Ready::WRITABLE);
                }
            }
        }
        Ok(count)
    }

    fn write(&mut self, side: usize, bytes: &[u8]) -> io::Result<usize> {
        if std::mem::take(&mut self.ends[side].write_fails) {
            return Err(ErrorKind::OutOfMemory.into());
        }
        let peer = &mut self.ends[1 - side];
        if peer.descriptors.is_empty() {
            return Err(ErrorKind::BrokenPipe.into());
        }
        let size = self.kernel.sizes[side];
        let mut count = 0;
        while count < bytes.len() && peer.held() < size {
            let piece = (bytes.len() - count).min((size / 2).max(1));
            peer.pieces.push_back(bytes[count..count + piece].to_vec());
            count += piece;
        }
        if count == 0 {
            return Err(ErrorKind::WouldBlock.into());
        }
        peer.notify(Ready::READABLE);
        self.ends[side].written += count as u64;
        Ok(count)
    }

    fn close(&mut self, side: usize) {
        self.ends[side].read = 0;
        let unread = !std::mem::take(&mut self.ends[side].pieces).is_empty();
        self.ends[1 - side].reset |= unread;
        let state = self.state(1 - side);
        self.ends[1 - side].notify(state);
    }
}

impl Socket {
    /// A connected pair. Both ends are nonblocking, and nobody watches them yet.
    pub fn pair(kernel: Kernel, rng: Rng) -> (Socket, Socket) {
        let end = || End {
            descriptors: BTreeMap::from([(0, None)]),
            ..End::default()
        };
        let pair = Rc::new(RefCell::new(Pair {
            kernel,
            rng,
            now: Instant::now(),
            ends: [end(), end()],
        }));
        let socket = |side| Socket {
            pair: Rc::clone(&pair),
            side,
            descriptor: 0,
        };
        (socket(0), socket(1))
    }

    fn end(&self) -> RefMut<'_, End> {
        RefMut::map(self.pair.borrow_mut(), |pair| &mut pair.ends[self.side])
    }

    /// Give this descriptor to a new poller, whose first poll reports all that
    /// holds.
    pub fn watch(&self) {
        let state = self.state();
        self.end().descriptors.insert(self.descriptor, Some(state));
    }

    /// The event that the poller of this descriptor returns now, `EMPTY` when it
    /// would wait.
    pub fn poll(&self) -> Ready {
        let event = self.event();
        if let Some(Some(changes)) = self.end().descriptors.get_mut(&self.descriptor) {
            *changes = Ready::EMPTY;
        }
        event
    }

    /// The event that [`poll`](Self::poll) would return.
    pub fn event(&self) -> Ready {
        let pair = self.pair.borrow();
        let state = pair.state(self.side);
        match pair.ends[self.side].descriptors[&self.descriptor] {
            None | Some(Ready::EMPTY) => Ready::EMPTY,
            Some(changes) if pair.kernel.only_changes => changes & state,
            Some(_) => state,
        }
    }

    /// All that holds, reported or not.
    pub fn state(&self) -> Ready {
        self.pair.borrow().state(self.side)
    }

    /// Another descriptor of the same end, as `dup(2)` makes. Nobody watches it.
    pub fn duplicate(&self) -> Socket {
        let mut end = self.end();
        let last = end.descriptors.last_key_value();
        let descriptor = last.map_or(0, |(last, _)| last + 1);
        end.descriptors.insert(descriptor, None);
        Socket {
            pair: Rc::clone(&self.pair),
            side: self.side,
            descriptor,
        }
    }

    /// What the other processes do each time a blocking call of this end waits.
    pub fn while_blocked(&self, others: Rc<dyn Fn()>) {
        self.end().others = Some(others);
    }

    /// Make the next write of this end fail, as when the kernel lacks memory.
    pub fn fail_next_write(&self) {
        self.end().write_fails = true;
    }

    /// The bytes that wait for this end to read them.
    pub fn unread(&self) -> usize {
        let end = self.end();
        end.held() - end.read
    }

    /// The bytes that this end wrote since the pair exists.
    pub fn written(&self) -> u64 {
        self.end().written
    }

    /// The bytes that the peer wrote since the pair exists, read or not.
    pub fn arrived(&self) -> u64 {
        self.pair.borrow().ends[1 - self.side].written
    }

    /// Wait in a blocking call. `false` when a signal interrupts it.
    fn wait(&self, waits: &mut usize) -> bool {
        *waits += 1;
        assert!(*waits < PATIENCE, "nothing would end this blocking call");
        let mut pair = self.pair.borrow_mut();
        if pair.kernel.cuts && pair.rng.chance(1, 8) {
            return false;
        }
        let others = pair.ends[self.side].others.to_owned();
        drop(pair);
        if let Some(others) = others {
            others();
        }
        true
    }
}

fn would_block<T>(result: &io::Result<T>) -> bool {
    matches!(result, Err(error) if error.kind() == ErrorKind::WouldBlock)
}

impl Read for Socket {
    fn read(&mut self, space: &mut [u8]) -> io::Result<usize> {
        assert!(!space.is_empty(), "no room to read into");
        let mut waits = 0;
        let mut result = self.pair.borrow_mut().read(self.side, space);
        while would_block(&result) && self.end().blocking {
            if !self.wait(&mut waits) {
                return Err(ErrorKind::Interrupted.into());
            }
            let mut pair = self.pair.borrow_mut();
            result = pair.read(self.side, space);
            if would_block(&result)
                && let Some(timeout) = pair.ends[self.side].read_timeout
            {
                pair.now += timeout;
                break;
            }
        }
        result
    }
}

impl Write for Socket {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        assert!(!bytes.is_empty(), "no byte to write");
        let mut waits = 0;
        let mut count = 0;
        loop {
            let result = self.pair.borrow_mut().write(self.side, &bytes[count..]);
            let error = match result {
                Ok(more) => {
                    count += more;
                    ErrorKind::WouldBlock.into()
                }
                Err(error) => error,
            };
            let blocked = error.kind() == ErrorKind::WouldBlock && count < bytes.len();
            if blocked && self.end().blocking {
                if self.wait(&mut waits) {
                    continue;
                }
                return if count == 0 {
                    Err(ErrorKind::Interrupted.into())
                } else {
                    Ok(count)
                };
            }
            return if count == 0 { Err(error) } else { Ok(count) };
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        -1
    }
}

impl ChannelStream for Socket {
    fn is_blocking(&self) -> io::Result<bool> {
        Ok(self.end().blocking)
    }

    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.end().blocking = !nonblocking;
        Ok(())
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.end().read_timeout = timeout;
        Ok(())
    }

    fn now(&self) -> Instant {
        self.pair.borrow().now
    }
}

/// The registry is only there for the callers that have one: a [`Socket`] is its
/// own poller.
impl Source for Socket {
    fn register(&mut self, _: &Registry, _: Token, interests: Interest) -> io::Result<()> {
        assert_eq!(interests, Interest::READABLE | Interest::WRITABLE);
        self.watch();
        Ok(())
    }

    fn reregister(&mut self, registry: &Registry, token: Token, of: Interest) -> io::Result<()> {
        self.register(registry, token, of)
    }

    fn deregister(&mut self, _: &Registry) -> io::Result<()> {
        self.end().descriptors.insert(self.descriptor, None);
        Ok(())
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let mut pair = self.pair.borrow_mut();
        let descriptors = &mut pair.ends[self.side].descriptors;
        descriptors.remove(&self.descriptor);
        if descriptors.is_empty() {
            pair.close(self.side);
        }
    }
}

// The readiness words and the room of a socket are those of Linux.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::fd::AsFd;

    use mio::{Events, Poll, net::UnixStream};

    use super::*;

    /// One end of a pair, with the poller that watches it.
    trait Watched: Read + Write {
        fn poll(&mut self) -> Ready;
        /// Close this descriptor once another one took its place, with a new
        /// poller: what a hot upgrade does.
        fn hand_over(self) -> Self;
    }

    impl Watched for Socket {
        fn poll(&mut self) -> Ready {
            Socket::poll(self)
        }

        fn hand_over(self) -> Self {
            let next = self.duplicate();
            next.watch();
            next
        }
    }

    struct Real {
        stream: UnixStream,
        poll: Poll,
        events: Events,
    }

    impl Real {
        fn new(mut stream: UnixStream) -> Real {
            let poll = Poll::new().expect("a poll opens");
            poll.registry()
                .register(
                    &mut stream,
                    Token(0),
                    Interest::READABLE | Interest::WRITABLE,
                )
                .expect("the stream registers");
            Real {
                stream,
                poll,
                events: Events::with_capacity(4),
            }
        }
    }

    impl Read for Real {
        fn read(&mut self, space: &mut [u8]) -> io::Result<usize> {
            self.stream.read(space)
        }
    }

    impl Write for Real {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.stream.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.stream.flush()
        }
    }

    impl Watched for Real {
        fn poll(&mut self) -> Ready {
            self.poll
                .poll(&mut self.events, Some(Duration::ZERO))
                .expect("the poll answers");
            self.events
                .iter()
                .fold(Ready::EMPTY, |all, event| all | event)
        }

        fn hand_over(self) -> Self {
            let next = self.stream.as_fd().try_clone_to_owned();
            let next = next.expect("the descriptor is duplicated");
            Real::new(UnixStream::from_std(next.into()))
        }
    }

    const SCRIPT_KERNEL: Kernel = Kernel {
        sizes: [1 << 20; 2],
        cuts: false,
        only_changes: false,
    };

    /// What one call of a script gave, for the two pairs to agree on.
    fn outcome<T: std::fmt::Debug>(result: io::Result<T>) -> String {
        match result {
            Ok(value) => format!("{value:?}"),
            Err(error) => format!("{:?}", error.kind()),
        }
    }

    /// Play the script of a seed, and note what every call gave. The socket never
    /// comes near being full: there the two pairs do not count their bytes alike.
    fn play<W: Watched>(seed: u64, pair: (W, W)) -> Vec<String> {
        let mut rng = Rng::new(seed);
        let mut ends = [Some(pair.0), Some(pair.1)];
        let mut unread = [0usize; 2];
        let mut log = Vec::new();
        for step in 0..200 {
            let side = rng.index(2).expect("there are two ends");
            let Some(end) = &mut ends[side] else {
                continue;
            };
            let (name, gave) = match rng.index(100).expect("a hundred is not zero") {
                0..30 if unread[1 - side] < 20_000 => {
                    let bytes = vec![step as u8; 1 + rng.index(2_000).unwrap_or(0)];
                    let count = end.write(&bytes);
                    unread[1 - side] += count.as_ref().map_or(0, |count| count + 1_000);
                    ("write", outcome(count))
                }
                30..60 => {
                    let mut space = vec![0; 1 + rng.index(3_000).unwrap_or(0)];
                    let count = end.read(&mut space);
                    if count.is_err() {
                        unread[side] = 0;
                    }
                    let read = count.map(|count| (count, space[..count].to_vec()));
                    ("read", outcome(read))
                }
                60..97 => ("poll", format!("{:?}", end.poll())),
                97 => {
                    ends[side] = ends[side].take().map(W::hand_over);
                    ("hand over", String::new())
                }
                98 => {
                    ends[side] = None;
                    ("close", String::new())
                }
                _ => continue,
            };
            log.push(format!("{step}: end {side}, {name}: {gave}"));
        }
        log
    }

    /// The pair in memory answers every call and every poll as a pair of the kernel.
    #[test]
    fn a_pair_does_what_the_kernel_does() {
        for seed in 0..256 {
            let (a, b) = UnixStream::pair().expect("a pair opens");
            let real = play(seed, (Real::new(a), Real::new(b)));
            let (a, b) = Socket::pair(SCRIPT_KERNEL, Rng::new(0));
            a.watch();
            b.watch();
            let simulated = play(seed, (a, b));
            for (simulated, real) in simulated.iter().zip(&real) {
                assert_eq!(simulated, real, "seed {seed}");
            }
            assert_eq!(simulated.len(), real.len());
        }
    }

    /// Fill a socket with messages of 1 kB, then have the peer read it by tenths.
    fn fill_then_drain<W: Watched>(mut writer: W, mut reader: W) -> Vec<String> {
        let mut log = vec![format!("{:?}", writer.poll())];
        let mut count = 0;
        let refused = loop {
            match writer.write(&[0; 1_024]) {
                Ok(1_024) => count += 1,
                other => break outcome(other),
            }
        };
        log.push(refused);
        log.push(format!("full: {:?}", writer.poll()));
        for tenth in 1..=10 {
            for _ in count * (tenth - 1) / 10..count * tenth / 10 {
                assert_eq!(reader.read(&mut [0; 1_024]).ok(), Some(1_024));
            }
            log.push(format!("{tenth} tenths read: {:?}", writer.poll()));
        }
        log
    }

    /// A full socket is reported writable once three quarters of it are free, not
    /// before.
    #[test]
    fn a_full_socket_is_writable_again_when_the_kernel_says_so() {
        let (a, b) = UnixStream::pair().expect("a pair opens");
        let real = fill_then_drain(Real::new(a), Real::new(b));
        let kernel = Kernel {
            sizes: [256 << 10; 2],
            ..SCRIPT_KERNEL
        };
        let (a, b) = Socket::pair(kernel, Rng::new(0));
        a.watch();
        b.watch();
        assert_eq!(fill_then_drain(a, b), real);
        assert_eq!(
            real[9..11],
            ["7 tenths read: (empty)", "8 tenths read: Writable"]
        );
    }

    /// A blocking read lets the others run, retries what they may have brought, and
    /// takes its timeout on the clock of the pair.
    #[test]
    fn a_blocking_read_waits_for_the_others_then_for_its_clock() {
        let (mut reader, writer) = Socket::pair(SCRIPT_KERNEL, Rng::new(0));
        let writer = Rc::new(RefCell::new(writer));
        let turns = Rc::new(RefCell::new(0));
        let others = {
            let (writer, turns) = (Rc::clone(&writer), Rc::clone(&turns));
            move || {
                *turns.borrow_mut() += 1;
                if *turns.borrow() == 3 {
                    writer.borrow_mut().write_all(b"late").expect("it has room");
                }
            }
        };
        reader.set_nonblocking(false).expect("the mode is set");
        reader.while_blocked(Rc::new(others));

        let timeout = Duration::from_millis(100);
        reader.set_read_timeout(Some(timeout)).expect("it is set");
        let start = reader.now();
        let mut space = [0; 16];
        for _ in 0..2 {
            let error = reader.read(&mut space).expect_err("nothing was written");
            assert_eq!(error.kind(), ErrorKind::WouldBlock);
        }
        assert_eq!(reader.now() - start, 2 * timeout);
        assert_eq!(reader.read(&mut space).expect("it was written"), 4);
        assert_eq!(reader.now() - start, 2 * timeout, "the bytes came in time");
        assert_eq!(*turns.borrow(), 3);
    }
}
