//! A random walk ([`moonpool_walk`]) over the buffers of a worker, [`Checkout`],
//! and over the [`Pool`] that lends them, against a model of each buffer: a
//! `Vec` of the bytes that are still to be read.
//!
//! # What must hold
//!
//! 1. A buffer gives back what was put in it, in order, less what was consumed.
//! 2. No size is a problem: a count is cut to what there is, and an edit that
//!    does not fit is refused, and changes nothing.
//! 3. Room is not hidden for long. After bytes came in, as many can come again,
//!    or as many as the buffer can hold. A buffer without room is at least half
//!    full: an empty one would make its session wait forever.
//! 4. Nobody changes the buffer of another session.
//! 5. A buffer is lent empty and all its bytes are zero, whoever had it before.
//! 6. The pool refuses a buffer when it has lent its maximum, and only then. It
//!    and its gauge tell how many are lent.
//!
//! # How it is driven
//!
//! As the sessions of a worker use them. An HTTP session gives its buffer to
//! kawa, which writes in it with positions of its own. When it becomes a
//! WebSocket, [`Checkout::sync`] takes these positions over, and the session
//! goes on like a TCP one, with the methods of [`Checkout`]. The walk calls the
//! other methods there too, such as the slice editors, which no session uses.
//!
//! `pool_walk.rs` covers the pool of values below this one, `poule::Pool`.

use std::{
    convert::Infallible,
    io::{Read, Write},
    mem::ManuallyDrop,
    sync::{Mutex, MutexGuard, PoisonError},
};

use moonpool_walk::{Cx, Model, Phase, Walk, sometimes};
use sozu_command_lib::proto::command::filtered_metrics::Inner;
use sozu_proto::{
    metrics::{METRICS, names},
    pool::{Checkout, Pool},
};
use sozu_sim::Campaign;

/// `SOZU_CHECKOUT_SIM_SEED`, `SOZU_CHECKOUT_SIM_SEEDS` and
/// `SOZU_CHECKOUT_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "CHECKOUT",
    seeds: 256,
    steps: 400,
};

const REFUSED: &str = "the pool refuses a buffer";
const GROWN: &str = "the pool grows while buffers are lent";
const FROM_NOTHING: &str = "a pool that preallocates nothing lends a buffer";
const FULL: &str = "a buffer is full to its last byte";
const CUT: &str = "a count is cut to what there is";
const ROOM: &str = "consuming makes room";
const BEHIND: &str = "an edit of bytes that follow consumed ones";
const EXACT: &str = "an edit fills the buffer to its last byte";
const TAIL: &str = "an edit is refused only for the bytes behind it";
const OVERFLOW: &str = "the end of an edit does not fit in a usize";
const UPGRADED: &str = "an upgrade with bytes that came behind the request";
const UNREAD: &str = "a buffer comes back with bytes that nobody read";
const OUTLIVED: &str = "the pool is dropped while buffers are lent";

/// The largest pool. A session holds two buffers.
const LARGEST: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// A session takes a buffer.
    Lend,
    /// Put bytes in a buffer, as a read from a socket does.
    Receive,
    /// Consume bytes, as a write to a socket does.
    Send,
    /// Put bytes in a buffer through [`Write`].
    Write,
    /// Consume bytes through [`Read`].
    Read,
    Shift,
    Reset,
    Insert,
    Replace,
    Delete,
    /// An HTTP session becomes a WebSocket.
    Upgrade,
    /// A session gives its buffer back.
    Return,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Pool {
        minimum: usize,
        maximum: usize,
        size: usize,
    },
    /// The number of the loan, or none if the pool refused it.
    Lent(Option<usize>),
    /// So many bytes should go in or out.
    Move { loan: usize, count: usize },
    /// So many `new` bytes should replace a range.
    Edit {
        loan: usize,
        start: usize,
        length: usize,
        new: usize,
    },
    /// Any other action, on this loan.
    Other(usize),
}

/// A buffer, as its session holds it.
enum Held {
    Http(kawa::Buffer<Checkout>),
    /// A TCP session or a WebSocket.
    Pipe(Checkout),
}

struct Loan {
    /// Never dropped by a seed that failed: a broken buffer would panic again,
    /// and hide the seed.
    held: ManuallyDrop<Held>,
    number: usize,
    capacity: usize,
    /// The model: what is still to be read.
    bytes: Vec<u8>,
    /// The last byte that was put in the buffer.
    last: u8,
}

impl Loan {
    /// Bytes that follow the last ones. None of them is zero.
    fn next_bytes(&mut self, count: usize) -> Vec<u8> {
        let mut next = || {
            self.last = self.last.checked_add(1).unwrap_or(1);
            self.last
        };
        (0..count).map(|_| next()).collect()
    }

    fn room(&self) -> usize {
        match &*self.held {
            Held::Http(storage) => storage.available_space(),
            Held::Pipe(buffer) => buffer.available_space(),
        }
    }

    fn pipe(&mut self) -> &mut Checkout {
        match &mut *self.held {
            Held::Http(_) => unreachable!("kawa holds this buffer"),
            Held::Pipe(buffer) => buffer,
        }
    }

    fn receive(&mut self, count: usize) -> usize {
        let new = self.next_bytes(count.min(self.room()));
        let received = match &mut *self.held {
            Held::Http(storage) => {
                storage.space()[..new.len()].copy_from_slice(&new);
                storage.fill(count)
            }
            Held::Pipe(buffer) => {
                buffer.space()[..new.len()].copy_from_slice(&new);
                buffer.fill(count)
            }
        };
        assert_eq!(received, new.len(), "bytes received");
        self.bytes.extend(new);

        let room = self.room();
        assert!(
            matches!(*self.held, Held::Http(_))
                || room >= received
                || room + self.bytes.len() == self.capacity,
            "{received} bytes came in, {room} more can, and the rest is hidden"
        );
        received
    }

    fn send(&mut self, count: usize) -> usize {
        let expected = count.min(self.bytes.len());
        let sent = match &mut *self.held {
            // As `kawa::Kawa::consume` does, once the bytes are parsed.
            Held::Http(storage) => {
                storage.head += expected;
                let sent = storage.consume(count);
                if storage.should_shift() {
                    storage.shift();
                }
                sent
            }
            Held::Pipe(buffer) => buffer.consume(count),
        };
        assert_eq!(sent, expected, "bytes sent");
        self.bytes.drain(..sent);
        sent
    }

    fn write(&mut self, count: usize) -> usize {
        let room = self.room();
        let new = self.next_bytes(count.min(room + 3));
        let written = self.pipe().write(&new).expect("it cannot fail");
        assert_eq!(written, new.len().min(room), "bytes written");
        self.bytes.extend(&new[..written]);
        written
    }

    fn read(&mut self, count: usize) -> usize {
        let mut out = vec![0; count.min(self.bytes.len() + 3)];
        let read = self.pipe().read(&mut out).expect("it cannot fail");
        assert_eq!(read, out.len().min(self.bytes.len()), "bytes read");
        assert!(
            self.bytes.drain(..read).eq(out.drain(..read)),
            "wrong bytes"
        );
        read
    }

    /// Calls one of the three slice editors, with `new` bytes to put there.
    fn edit(&mut self, editor: Action, start: usize, length: usize, new: usize) {
        let (there_are, room) = (self.bytes.len(), self.room());
        let consumed = self.capacity - there_are - room;
        let new = self.next_bytes(new);
        let end = start.checked_add(length);
        let is_there = end.is_some_and(|end| match editor {
            // It never removes the last byte.
            Action::Delete => end < there_are,
            _ => end <= there_are,
        });
        let is_done = is_there && new.len() <= length + room;

        sometimes!(end.is_none(), OVERFLOW);
        sometimes!(is_done && consumed > 0, BEHIND);
        sometimes!(is_done && new.len() == length + room && room > 0, EXACT);
        let ends_inside = is_there && consumed + start + new.len() <= self.capacity;
        sometimes!(ends_inside && !is_done, TAIL);

        let answer = match editor {
            Action::Insert => self.pipe().insert_slice(&new, start),
            Action::Replace => self.pipe().replace_slice(&new, start, length),
            _ => self.pipe().delete_slice(start, length),
        };
        if is_done {
            self.bytes.splice(start..start + length, new);
        }
        assert_eq!(answer, is_done.then_some(self.bytes.len()), "{editor:?}");
    }

    /// What `inherited_bytes` (`crates/proto/src/protocol/pipe.rs`) does when nothing
    /// parsed is left to write, before a `Pipe` takes the buffer.
    fn upgrade(mut self) -> Self {
        let Held::Http(mut storage) = ManuallyDrop::into_inner(self.held) else {
            unreachable!("kawa does not hold this buffer");
        };
        storage.buffer.sync(storage.end, storage.head);
        self.held = ManuallyDrop::new(Held::Pipe(storage.buffer));
        self
    }

    fn check(&self) {
        let (number, room) = (self.number, self.room());
        let (data, length, is_empty, capacity) = match &*self.held {
            Held::Http(storage) => (
                storage.data(),
                storage.available_data(),
                storage.is_empty(),
                storage.capacity(),
            ),
            Held::Pipe(buffer) => (
                buffer.data(),
                buffer.available_data(),
                buffer.empty(),
                buffer.capacity(),
            ),
        };
        assert_eq!(data, self.bytes, "the bytes of buffer {number}");
        assert_eq!(length, self.bytes.len(), "how many has buffer {number}");
        assert_eq!(is_empty, self.bytes.is_empty(), "is buffer {number} empty");
        assert_eq!(capacity, self.capacity, "the capacity of buffer {number}");
        assert!(
            room > 0 || 2 * length >= capacity,
            "no room in buffer {number}, with {length} bytes in {capacity}"
        );
    }

    /// Gives the buffer back to its pool.
    fn end(self) {
        drop(ManuallyDrop::into_inner(self.held));
    }
}

struct Worker {
    /// Gone at the end, before the last buffer is back or after it. Like a
    /// [`Loan`], a seed that failed does not drop it.
    pool: Option<ManuallyDrop<Pool>>,
    minimum: usize,
    maximum: usize,
    size: usize,
    lent: Vec<Loan>,
    /// How many buffers were ever lent.
    loans: usize,
    /// What the gauge says when none of them is lent.
    others: usize,
}

impl Worker {
    /// Takes a buffer from the pool, for an HTTP session or for another one.
    fn lend(&mut self, is_http: bool) -> Option<usize> {
        let lent = self.lent.len();
        let pool = self.pool.as_mut().expect("the pool is still there");
        let before = pool.inner.capacity();
        let buffer = pool.checkout().map(ManuallyDrop::new);
        assert_eq!(
            buffer.is_some(),
            lent < self.maximum,
            "is there one more buffer when {lent} are lent, of {}",
            self.maximum
        );
        sometimes!(buffer.is_none(), REFUSED);
        sometimes!(lent > 0 && pool.inner.capacity() > before, GROWN);
        let buffer = buffer?;
        sometimes!(self.minimum == 0, FROM_NOTHING);

        let memory = buffer.inner.extra();
        let capacity = memory.len();
        assert!(capacity >= self.size, "a buffer of {capacity} bytes");
        // Compared as slices, which is fast in a debug build too.
        assert!(
            capacity == 0 || (memory[0] == 0 && memory[1..] == memory[..capacity - 1]),
            "a buffer is lent with bytes of another session"
        );
        assert_eq!(buffer.available_space(), capacity, "the room at first");

        self.loans += 1;
        let buffer = ManuallyDrop::into_inner(buffer);
        let held = if is_http {
            Held::Http(kawa::Buffer::new(buffer))
        } else {
            Held::Pipe(buffer)
        };
        self.lent.push(Loan {
            held: ManuallyDrop::new(held),
            number: self.loans,
            capacity,
            bytes: Vec::new(),
            // Two sessions do not write the same bytes at the same place.
            last: u8::try_from(self.loans * 37 % 256).expect("a byte"),
        });
        Some(self.loans)
    }

    /// One of the loans that `action` is for.
    fn any_loan(&self, action: Action, cx: &mut Cx<'_, Self>) -> Option<usize> {
        let is_possible = |loan: &Loan| match (&*loan.held, action) {
            (_, Action::Receive | Action::Send | Action::Return) => true,
            (Held::Http(_), action) => action == Action::Upgrade,
            (Held::Pipe(_), action) => action != Action::Upgrade,
        };
        let possible: Vec<usize> = (0..self.lent.len())
            .filter(|index| is_possible(&self.lent[*index]))
            .collect();
        cx.rng().pick(&possible).copied()
    }

    fn drop_pool(&mut self) {
        drop(self.pool.take().map(ManuallyDrop::into_inner));
    }
}

/// How many buffers are in use, according to the gauge.
fn in_use() -> usize {
    let metrics = METRICS.with_borrow_mut(|metrics| metrics.dump_local_proxy_metrics());
    let gauge = metrics.get(names::buffer::IN_USE);
    match gauge.and_then(|metric| metric.inner.as_ref()) {
        Some(Inner::Gauge(count)) => usize::try_from(*count).expect("a small count"),
        _ => panic!("{} is {gauge:?}", names::buffer::IN_USE),
    }
}

/// Any size around `limit`, which is often drawn itself.
fn any_size(cx: &mut Cx<'_, Worker>, limit: usize) -> usize {
    let few = cx.rng().index(4).expect("not empty");
    match cx.rng().below(8) {
        0 => usize::MAX - few,
        1 => limit + few,
        2 | 3 => limit,
        _ => cx.rng().index(limit + 1).expect("not empty"),
    }
}

impl Model for Worker {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        let maximum = 1 + rng.index(LARGEST).expect("not empty");
        let minimum = rng.index(maximum + 1).expect("not empty");
        let size = match rng.below(8) {
            0 => 0,
            // `DEFAULT_BUFFER_SIZE` (`crates/command/src/config.rs`).
            1 => 16_393,
            2 | 3 => rng.index(1_000).expect("not empty"),
            _ => rng.index(65).expect("not empty"),
        };
        cx.record(Event::Pool {
            minimum,
            maximum,
            size,
        });

        // The gauge counts the buffers of the whole process. A loan sets it.
        drop(Pool::with_capacity(1, 1, 0).checkout());
        let mut worker = Worker {
            pool: Some(ManuallyDrop::new(Pool::with_capacity(
                minimum, maximum, size,
            ))),
            minimum,
            maximum,
            size,
            lent: Vec::new(),
            loans: 0,
            others: in_use(),
        };
        // A seed that never lends another one has these two to work with.
        for is_http in [true, false] {
            cx.record(Event::Lent(worker.lend(is_http)));
        }
        worker
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Lend,
            Action::Receive,
            Action::Send,
            Action::Write,
            Action::Read,
            Action::Shift,
            Action::Reset,
            Action::Insert,
            Action::Replace,
            Action::Delete,
            Action::Upgrade,
            Action::Return,
        ]
    }

    fn weight(action: Action, phase: Phase) -> u32 {
        match (action, phase) {
            (Action::Return, _) => 10,
            // Nothing new in the tail: all the buffers come back.
            (_, Phase::Quiet | Phase::Settle) => 0,
            (Action::Receive, _) => 25,
            (Action::Send, _) => 20,
            (Action::Lend | Action::Upgrade, _) => 10,
            (Action::Insert | Action::Replace | Action::Delete, _) => 10,
            (Action::Write | Action::Read, _) => 5,
            (Action::Shift | Action::Reset, _) => 2,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        if action == Action::Lend {
            let is_http = cx.rng().chance(1, 2);
            cx.record(Event::Lent(self.lend(is_http)));
            return;
        }

        let Some(index) = self.any_loan(action, cx) else {
            return;
        };
        let loan = &mut self.lent[index];
        let (number, there_are, room) = (loan.number, loan.bytes.len(), loan.room());
        match action {
            Action::Lend => unreachable!("done above"),
            Action::Receive | Action::Write | Action::Send | Action::Read => {
                let is_in = matches!(action, Action::Receive | Action::Write);
                let count = any_size(cx, if is_in { room } else { there_are });
                cx.record(Event::Move {
                    loan: number,
                    count,
                });
                let moved = match action {
                    Action::Receive => loan.receive(count),
                    Action::Write => loan.write(count),
                    Action::Send => loan.send(count),
                    _ => loan.read(count),
                };
                sometimes!(0 < moved && moved < count, CUT);
                sometimes!(moved > 0 && loan.bytes.len() == loan.capacity, FULL);
                sometimes!(!is_in && loan.room() > room, ROOM);
            }
            Action::Insert | Action::Replace | Action::Delete => {
                let start = any_size(cx, there_are);
                let length = match action {
                    Action::Insert => 0,
                    _ => any_size(cx, there_are.saturating_sub(start)),
                };
                let new = match action {
                    Action::Delete => 0,
                    _ => any_size(cx, length.min(there_are) + room).min(loan.capacity + 3),
                };
                cx.record(Event::Edit {
                    loan: number,
                    start,
                    length,
                    new,
                });
                loan.edit(action, start, length, new);
            }
            Action::Shift | Action::Reset => {
                cx.record(Event::Other(number));
                if action == Action::Shift {
                    loan.pipe().shift();
                } else {
                    loan.pipe().reset();
                    loan.bytes.clear();
                }
                let all = loan.bytes.len() + loan.room();
                assert_eq!(all, loan.capacity, "{action:?} hides room");
            }
            Action::Upgrade => {
                // The request goes out. What came behind it stays there.
                let count = any_size(cx, there_are);
                cx.record(Event::Move {
                    loan: number,
                    count,
                });
                loan.send(count);
                let left = loan.bytes.len();
                let is_behind = left > 0 && left + loan.room() < loan.capacity;
                sometimes!(is_behind, UPGRADED);
                let loan = self.lent.swap_remove(index);
                self.lent.push(loan.upgrade());
            }
            Action::Return => {
                cx.record(Event::Other(number));
                sometimes!(there_are > 0, UNREAD);
                self.lent.swap_remove(index).end();
            }
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    /// Half of the pools go before the buffers that they lent.
    fn calm(&mut self, cx: &mut Cx<'_, Self>) {
        if cx.rng().chance(1, 2) {
            sometimes!(!self.lent.is_empty(), OUTLIVED);
            self.drop_pool();
        }
    }

    fn check(&mut self) {
        for loan in &self.lent {
            loan.check();
        }
        let lent = self.lent.len();
        assert_eq!(in_use(), self.others + lent, "buffers in use");
        if let Some(pool) = &self.pool {
            assert_eq!(pool.used(), lent, "buffers lent by the pool");
            assert_eq!(pool.available(), self.maximum - lent, "buffers available");
        }
    }

    fn converged(&self) -> Result<(), String> {
        if self.lent.is_empty() {
            return Ok(());
        }
        Err(format!("{} buffers are still lent", self.lent.len()))
    }

    /// All the buffers can be lent again, and not one more.
    fn finish(&mut self) {
        if self.pool.is_some() {
            while self.lend(false).is_some() {}
            self.check();
            self.lent.drain(..).for_each(Loan::end);
            self.check();
            self.drop_pool();
        }
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            REFUSED,
            GROWN,
            FROM_NOTHING,
            FULL,
            CUT,
            ROOM,
            BEHIND,
            EXACT,
            TAIL,
            OVERFLOW,
            UPGRADED,
            UNREAD,
            OUTLIVED,
        ]
    }

    fn describe(&self) -> String {
        let lent = self.lent.iter().map(|loan| {
            let kind = match &*loan.held {
                Held::Http(_) => "HTTP",
                Held::Pipe(_) => "pipe",
            };
            format!(
                "\n{}, {kind}: {} bytes to read, room for {}, of {}",
                loan.number,
                loan.bytes.len(),
                loan.room(),
                loan.capacity
            )
        });
        format!(
            "{} buffers lent of {}{}",
            self.lent.len(),
            self.maximum,
            lent.collect::<String>()
        )
    }
}

fn walk() -> Walk<Worker> {
    // No message and nothing to crash: every step is one of the actions. Each
    // settle round returns one buffer.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        .settle_rounds(u64::try_from(LARGEST).expect("a small pool"))
}

/// The gauge counts the buffers of the whole process: one test at a time.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

#[test]
fn checkout_walk_seed_sweep() {
    let _alone = alone();
    CAMPAIGN.walk(walk);
}

#[test]
fn checkout_walk_is_deterministic() {
    let _alone = alone();
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
