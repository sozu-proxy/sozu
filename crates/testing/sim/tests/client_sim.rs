//! Deterministic simulation of `sozu-client`, against a Sōzu that answers late,
//! badly or not at all.
//!
//! # What runs, and what is replaced
//!
//! The client is the production one from end to end: `Client`,
//! `unpooled::Client`, their connect loop, the channel, and `bb8`, the pool.
//! Three things are replaced:
//!
//! - the Unix socket, by a [`Wire`], behind the client's own `Transport`
//!   ([`the_wire_answers_like_a_unix_socket`] compares what the two answer);
//! - the clock, by Tokio's own, paused: it jumps to the next timer as soon as
//!   nothing can run. The client and `bb8` both wait on that clock, so it is the
//!   only one that moves them together;
//! - Sōzu, by [`serve`], which draws a [`Reply`] for each request.
//!
//! moonpool gives the seeds, the random numbers and the verdict. Its network has
//! no Unix socket, so it is not used.
//!
//! # The model
//!
//! [`State`] sees every byte, and keeps two things. For a connection ([`Link`]):
//! the call that uses it, and whether it is spoiled, because Sōzu closed it or
//! wrote what nobody asked for. For a [`Call`]: its [`Fate`], which is what Sōzu
//! made of the request, and the instant when the last byte of that was on the
//! wire. What must hold follows from them:
//!
//! 1. A call is told its own fate, at that instant, or that it timed out, at its
//!    deadline.
//! 2. A request leaves whole and once, on a connection that no other call uses
//!    and that is not spoiled.
//! 3. A call that ends without its final answer closes its connection. One that
//!    has it leaves a good connection open. Nobody closes a good one that is idle,
//!    save a call that took it and wrote nothing, because it was interrupted or
//!    its request was too large.
//! 4. A call waits for a free place of the pool, for its turn on an unpooled
//!    client, or for Sōzu, and no longer than that: the client finds Sōzu at most
//!    [`RETRY`] after its return.
//! 5. An unpooled call is refused with `Unavailable` when the connection of its
//!    client is closed or spoiled, and only then.
//! 6. While Sōzu is away, each place of the pool tries to connect once per
//!    [`RETRY`].
//! 7. In the end, Sōzu behaves, every client gets an answer, and none leaves a
//!    connection open behind it.
//!
//! A loop that waits for nothing never lets the paused clock move. [`State::work`]
//! counts what happens at one instant, and fails the seed that has no end.
//!
//! # What stays out of reach
//!
//! - A message that Sōzu sends out of turn while a request is under way: a
//!   `Response` does not say which request it answers, so no client can tell. Sōzu
//!   writes out of turn here only behind an answer or on an idle connection.
//! - `send_all`, which writes a file on another thread: Tokio does not move a
//!   paused clock while one works.
//! - The limits of `bb8` itself. It reads the host clock to age its connections
//!   and to give up on one that fails to open, so the pool here has no age limit,
//!   and connecting fails only because Sōzu is away. It also gives up on a call
//!   that has waited for 30 seconds, and every deadline here is shorter.
//! - A stream of `Processing` that never lets the client rest. The paused clock
//!   does not move then, and the deadline comes in real time only: see
//!   `test_a_ready_processing_stream_cannot_starve_the_request_deadline`
//!   (`crates/client/tests/transport_deadline.rs`).
//! - Two threads at once: the client and its pool run on one here.
//! - `UnixTransport` itself, which the tests of `sozu-client` drive over real
//!   sockets.

use std::{
    cmp::{max, min},
    collections::VecDeque,
    fmt,
    future::{Future, poll_fn},
    io::{self, ErrorKind, Read, Write},
    mem,
    os::fd::{AsRawFd, RawFd},
    panic::resume_unwind,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, Waker},
    thread,
    time::{Duration, Instant as HostInstant},
};

use async_trait::async_trait;
use bb8::Pool;
use moonpool_sim::{
    RandomProvider, SimContext, SimulationResult, Workload, assert_sometimes, current_sim_seed,
};
use prost::Message;
use sozu_client::{
    Client, Error, Sender,
    channel::{ConnectionManager, ConnectionProperties},
    transport::{AsyncChannel, Transport},
    unpooled,
};
use sozu_command_lib::{
    channel::{Channel, ChannelError, ChannelStream},
    logging::LOGGER,
    proto::command::{Request, Response, ResponseStatus, request::RequestType},
};
use sozu_sim::{Campaign, Grammar, Run, SwarmConfig, run_seeds};
use tokio::{
    io::Interest,
    sync::{Mutex as AsyncMutex, Notify},
    task::{JoinHandle, yield_now},
    time::{Instant, sleep, timeout},
};

const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "CLIENT",
    seeds: 256,
    steps: 60,
};

/// The pause of the client between two attempts to connect, in milliseconds.
const RETRY: u64 = 100;

/// The length prefix of a frame, which counts itself.
const PREFIX: usize = size_of::<usize>();

/// More than any seed does at one instant.
const ENDLESS: usize = 100_000;

/// Longer than any step lasts, on the paused clock.
const LONGEST_STEP: Duration = Duration::from_secs(10);

// --------------------------------------------------------------------------
// What a seed draws from.
// --------------------------------------------------------------------------

/// The next action of a caller.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// A request with seconds to live.
    Send,
    /// A request larger than the largest message.
    SendTooLarge,
    /// A request with milliseconds to live.
    Hurry,
    /// A request whose caller leaves before the end.
    Abandon,
    Rest,
    /// Sōzu closes an idle connection, or writes on it.
    SpoilIdle,
    /// Sōzu closes every connection, and comes back later.
    Restart,
}

impl Grammar<7> for Step {
    const SIM: &'static str = "client_steps";
    const MANDATORY: usize = 1;
    const TABLE: [(Self, u32); 7] = [
        (Step::Send, 14),
        (Step::SendTooLarge, 1),
        (Step::Hurry, 5),
        (Step::Abandon, 5),
        (Step::Rest, 2),
        (Step::SpoilIdle, 3),
        (Step::Restart, 1),
    ];
}

/// What Sōzu does with a request.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Reply {
    /// `Processing` up to twice, then `Ok` or `Failure`.
    Answer,
    /// More `Processing` at once than the client's buffer holds, then the answer.
    Burst,
    /// `Processing` for seconds, then the answer.
    Late,
    /// The same as [`Reply::Answer`], at the instant of the deadline.
    LastMoment,
    Silent,
    /// A part of the answer, and the rest seconds later.
    Stall,
    /// A part of the answer, then the end of the connection.
    Cut,
    /// The end of the connection, with the request read or not.
    Close,
    AnswerThenClose,
    UnknownStatus,
    /// Bytes that are no message.
    Garbage,
    /// The answer, with something right behind it.
    Extra,
    /// The request is read a few bytes at a time, then answered.
    Deaf,
}

impl Grammar<13> for Reply {
    const SIM: &'static str = "client_replies";
    const MANDATORY: usize = 1;
    const TABLE: [(Self, u32); 13] = [
        (Reply::Answer, 12),
        (Reply::Burst, 2),
        (Reply::Late, 3),
        (Reply::LastMoment, 3),
        (Reply::Silent, 2),
        (Reply::Stall, 2),
        (Reply::Cut, 2),
        (Reply::Close, 2),
        (Reply::AnswerThenClose, 3),
        (Reply::UnknownStatus, 1),
        (Reply::Garbage, 1),
        (Reply::Extra, 2),
        (Reply::Deaf, 3),
    ];
}

/// What a seed keeps from its first instant to its last.
#[derive(Clone, Copy, Debug)]
struct Shape {
    /// How many callers share the pooled client, and how many connections it has.
    pooled: usize,
    places: usize,
    /// How many callers share each of the unpooled clients.
    unpooled: [usize; 2],
    /// What the client's buffers hold at first, and at most.
    buffer_size: usize,
    max_buffer_size: usize,
    /// How often a request is close to the largest message.
    large: f64,
    /// What a stream holds in each direction.
    capacity: usize,
    /// How often a read or a write moves less than it could.
    short: f64,
    /// How often the client looks at a stream that is not ready, as it does when
    /// it has already read what epoll wakes it for.
    stale: f64,
    /// How often a call that could go on lets the others run first.
    yields: f64,
}

impl Shape {
    fn draw(random: &impl RandomProvider) -> Self {
        let max_buffer_size = 1 << random.random_range(6..11);
        Self {
            pooled: random.random_range(1..5),
            places: random.random_range(1..4),
            unpooled: [0; 2].map(|_| random.random_range(0..3)),
            buffer_size: random.random_range(PREFIX..max_buffer_size + 1),
            max_buffer_size,
            large: [0.0, 0.2, 0.8][random.random_range(0..3)],
            capacity: 1 << random.random_range(5..13),
            short: [0.0, 0.1, 0.5][random.random_range(0..3)],
            stale: [0.0, 0.1][random.random_range(0..2)],
            yields: [0.0, 0.1, 0.5][random.random_range(0..3)],
        }
    }
}

// --------------------------------------------------------------------------
// The stream.
// --------------------------------------------------------------------------

/// The two ends of a Unix socket, as Linux keeps them.
struct Wire {
    /// What each direction holds.
    capacity: usize,
    to_sozu: VecDeque<u8>,
    to_client: VecDeque<u8>,
    client_closed: bool,
    sozu_closed: bool,
    /// Sōzu closed with bytes unread. The client finds out once, behind the data.
    reset: bool,
    /// What epoll last said to the client, until a read or a write says otherwise.
    readable: bool,
    writable: bool,
    waker: Option<Waker>,
}

impl Wire {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            to_sozu: VecDeque::new(),
            to_client: VecDeque::new(),
            client_closed: false,
            sozu_closed: false,
            reset: false,
            readable: false,
            writable: true,
            waker: None,
        }
    }

    fn client_read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.to_client.is_empty() {
            return if mem::take(&mut self.reset) {
                Err(ErrorKind::ConnectionReset.into())
            } else if self.sozu_closed {
                Ok(0)
            } else {
                Err(ErrorKind::WouldBlock.into())
            };
        }
        let count = min(buffer.len(), self.to_client.len());
        buffer
            .iter_mut()
            .zip(self.to_client.drain(..count))
            .for_each(|(to, from)| *to = from);
        Ok(count)
    }

    fn client_write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.sozu_closed {
            return Err(ErrorKind::BrokenPipe.into());
        }
        let count = min(self.capacity - self.to_sozu.len(), bytes.len());
        if count == 0 {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.to_sozu.extend(&bytes[..count]);
        Ok(count)
    }

    fn sozu_read(&mut self, buffer: &mut [u8]) -> usize {
        let count = min(buffer.len(), self.to_sozu.len());
        buffer
            .iter_mut()
            .zip(self.to_sozu.drain(..count))
            .for_each(|(to, from)| *to = from);
        if count > 0 && self.has_room_again() {
            self.writable = true;
            self.wake();
        }
        count
    }

    fn sozu_write(&mut self, bytes: &[u8]) -> usize {
        let count = min(self.capacity - self.to_client.len(), bytes.len());
        if count > 0 {
            self.to_client.extend(&bytes[..count]);
            self.readable = true;
            // An event brings the whole state with it.
            self.writable |= self.has_room_again();
            self.wake();
        }
        count
    }

    fn sozu_close(&mut self) {
        self.sozu_closed = true;
        self.reset = !self.to_sozu.is_empty();
        self.wake();
    }

    /// Linux calls a stream writable again once a quarter of it is in use.
    fn has_room_again(&self) -> bool {
        4 * self.to_sozu.len() <= self.capacity
    }

    fn is_ready(&self, interest: Interest) -> bool {
        // Tokio never takes back that a stream is closed.
        self.sozu_closed
            || (interest.is_readable() && self.readable)
            || (interest.is_writable() && self.writable)
    }

    fn clear(&mut self, interest: Interest) {
        self.readable &= !interest.is_readable();
        self.writable &= !interest.is_writable();
    }

    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

// --------------------------------------------------------------------------
// The model.
// --------------------------------------------------------------------------

type CallId = usize;
type LinkId = usize;
type DialerId = usize;

/// The pool, or an unpooled client.
struct Dialer {
    pooled: bool,
    /// How many calls may have a connection at once, and how many do.
    places: usize,
    used: usize,
    /// Since when one more could.
    free_since: Option<u64>,
    /// When it tried to connect in vain.
    missed: Vec<u64>,
}

/// A connection, and what the model knows of it.
struct Link {
    dialer: DialerId,
    wire: Wire,
    /// Tells Sōzu that the client read, wrote or closed.
    bell: Arc<Notify>,
    blocking: bool,
    /// The call whose request it carries, until that call ends.
    user: Option<CallId>,
    /// Since when no call may use it, and why.
    spoiled: Option<(u64, Spoil)>,
    /// The last answer that it brought was a refusal.
    refused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Spoil {
    /// Sōzu closed it.
    Closed,
    /// Sōzu wrote what nobody asked for.
    Stray,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Pooled,
    Unpooled,
    /// An unpooled client connects. No request leaves.
    Connect,
}

struct Call {
    kind: Kind,
    dialer: DialerId,
    started: u64,
    deadline: u64,
    /// The bytes that must leave the client, all of them and nothing else.
    frame: Vec<u8>,
    sent: usize,
    /// The connection that carries them, from the first one on.
    link: Option<LinkId>,
    /// How much Sōzu said before the last byte of the fate.
    heard: usize,
    fate: Option<(u64, Fate)>,
    /// A good connection that it closed without a request on it.
    threw: Option<LinkId>,
    ended: bool,
}

/// What Sōzu made of a request.
#[derive(Clone, Debug)]
enum Fate {
    /// `Ok` or `Failure`.
    Answer(Response),
    UnknownStatus(i32),
    /// Bytes that are no message.
    Unreadable,
    /// The end of the connection, with some of the request unread or not.
    Broken {
        unread: bool,
    },
}

/// What a caller is told.
#[derive(Debug)]
enum Told {
    Answer(Response),
    UnknownStatus(i32),
    NotSent(ChannelError),
    NotRead(ChannelError),
    Timeout(Duration),
    Unavailable,
    /// The unpooled client is there.
    Connected,
    /// The caller left.
    Nothing,
    /// What no fate explains.
    Nonsense(#[expect(dead_code, reason = "it is printed with the rest")] String),
}

struct State {
    start: Instant,
    dialers: Vec<Dialer>,
    links: Vec<Link>,
    calls: Vec<Call>,
    /// The call whose code is running, if one is.
    running: Option<CallId>,
    /// Since when Sōzu listens.
    up_since: Option<u64>,
    steps_left: usize,
    /// Sōzu behaves from now on.
    quiet: bool,
    /// The clients are gone.
    over: bool,
    /// How many things the clients did to a stream, and how many of them before
    /// the present instant.
    work: usize,
    instant: (u64, usize),
    tasks: Vec<JoinHandle<()>>,
    verbose: bool,
    journal: Vec<String>,
    /// The first thing that went wrong. `bb8` runs some of this in tasks of its
    /// own, where a panic is lost.
    failure: Option<String>,
}

/// Fail the seed, unless `$holds`. `$state` is a [`State`].
macro_rules! must {
    ($state:expr, $holds:expr, $($otherwise:tt)+) => {
        if !$holds {
            let otherwise = format!($($otherwise)+);
            $state.fail(otherwise);
        }
    };
}

impl State {
    fn new(steps_left: usize, verbose: bool) -> Self {
        Self {
            start: Instant::now(),
            dialers: Vec::new(),
            links: Vec::new(),
            calls: Vec::new(),
            running: None,
            up_since: None,
            steps_left,
            quiet: false,
            over: false,
            work: 0,
            instant: (0, 0),
            tasks: Vec::new(),
            verbose,
            journal: Vec::new(),
            failure: None,
        }
    }

    /// Milliseconds since the seed began. The clock moves by whole ones.
    fn now(&self) -> u64 {
        let elapsed = self.start.elapsed();
        assert_eq!(elapsed.subsec_nanos() % 1_000_000, 0, "a timer is off");
        u64::try_from(elapsed.as_millis()).expect("a seed is short")
    }

    fn fail(&mut self, failure: String) -> ! {
        let recent = self.journal.len().saturating_sub(40);
        let failure = format!("{failure}\nlast:\n{}", self.journal[recent..].join("\n"));
        panic!("{}", self.failure.get_or_insert(failure));
    }

    fn log(&mut self, what: fmt::Arguments<'_>) {
        let line = format!("{:>8} {:.200}", self.now(), what.to_string());
        if self.verbose {
            eprintln!("{line}");
        }
        self.journal.push(line);
    }

    /// A client does one more thing to a stream.
    fn work(&mut self) {
        let now = self.now();
        if self.instant.0 != now {
            self.instant = (now, self.work);
        }
        self.work += 1;
        let endless = self.work - self.instant.1 > ENDLESS;
        must!(self, !endless, "a loop waits for nothing at {now} ms");
    }

    /// Sōzu listens or stops, a call has a connection or ends.
    fn settle(&mut self) {
        let now = self.now();
        for dialer in &mut self.dialers {
            // An unpooled client keeps its connection, or none.
            let can_open = self.up_since.is_some() || !dialer.pooled;
            let free = can_open && dialer.used < dialer.places;
            dialer.free_since = free.then(|| dialer.free_since.unwrap_or(now));
        }
    }

    /// Property 6: `dialer` tries to connect, and Sōzu is away.
    fn miss(&mut self, dialer: DialerId) {
        let now = self.now();
        let Dialer { places, missed, .. } = &mut self.dialers[dialer];
        missed.push(now);
        // One attempt for each place, and one more: the second of some place.
        if let Some(first) = missed.len().checked_sub(*places + 1) {
            let pause = now - missed[first];
            must!(
                self,
                pause >= RETRY,
                "dialer {dialer} tries again after {pause} ms"
            );
        }
    }

    /// Property 4: call `id` has had no connection until now.
    fn check_wait(&mut self, id: CallId) {
        let call = &self.calls[id];
        let free = self.dialers[call.dialer].free_since;
        // The client may have been pausing when Sōzu came back.
        let found = self.up_since.map(|since| since + RETRY);
        let ready = match call.kind {
            Kind::Pooled => free.zip(found).map(|(free, found)| max(free, found)),
            Kind::Unpooled => free,
            Kind::Connect => found,
        };
        if let Some(ready) = ready {
            let late = self.now().saturating_sub(max(ready, call.started));
            must!(
                self,
                late == 0,
                "call {id} has waited {late} ms too long for a connection"
            );
        }
    }

    /// Property 2: call `id` writes its first byte on `link`.
    fn take(&mut self, id: CallId, link: LinkId) {
        self.check_wait(id);
        self.log(format_args!("call {id} leaves on link {link}"));
        let now = self.now();
        let Call {
            kind,
            dialer,
            started,
            link: before,
            ..
        } = self.calls[id];
        let Link {
            user,
            spoiled,
            refused,
            ..
        } = self.links[link];
        must!(
            self,
            before.is_none(),
            "call {id} leaves twice, on {before:?} before"
        );
        must!(
            self,
            user.is_none(),
            "call {id} leaves on link {link}, which {user:?} uses"
        );
        match spoiled {
            None => {}
            // No client can see that one come.
            Some((since, Spoil::Closed)) if since == now => {
                self.calls[id].fate = Some((now, Fate::Broken { unread: false }));
            }
            Some((since, spoil)) => self.fail(format!(
                "call {id} leaves on link {link}, {spoil:?} since {since} ms"
            )),
        }
        self.calls[id].link = Some(link);
        self.links[link].user = Some(id);
        self.dialers[dialer].used += 1;
        self.settle();

        let waited = started < now;
        let up = self.up_since.is_some_and(|since| since <= started);
        assert_sometimes!(waited && !up, "a call waits for Sōzu to come back");
        assert_sometimes!(
            waited && up && kind == Kind::Pooled,
            "a call waits for a place"
        );
        assert_sometimes!(
            waited && kind == Kind::Unpooled,
            "a call waits for its turn"
        );
        assert_sometimes!(refused, "a connection serves again after a refusal");
    }

    /// Sōzu closes `link`.
    fn hang_up(&mut self, link: LinkId) {
        let now = self.now();
        let it = &mut self.links[link];
        if it.wire.client_closed || it.wire.sozu_closed {
            return;
        }
        it.wire.sozu_close();
        it.bell.notify_one();
        it.spoiled.get_or_insert((now, Spoil::Closed));
        if let Some(id) = it.user {
            let unread = it.wire.reset;
            self.calls[id]
                .fate
                .get_or_insert((now, Fate::Broken { unread }));
        }
        self.log(format_args!("Sōzu closes link {link}"));
    }

    /// Property 3: a client closes `link`, which may be idle.
    fn close(&mut self, link: LinkId) {
        self.log(format_args!("the client closes link {link}"));
        let it = &mut self.links[link];
        it.wire.client_closed = true;
        it.bell.notify_one();
        let (idle, spoil) = (it.user.is_none(), it.spoiled.map(|(_, spoil)| spoil));
        if self.over || !idle {
            return;
        }
        assert_sometimes!(spoil == Some(Spoil::Closed), "a closed connection is found");
        assert_sometimes!(spoil == Some(Spoil::Stray), "a stray message is found");
        if spoil.is_none() {
            let Some(id) = self.running else {
                self.fail(format!("a client closes link {link}, which is good"));
            };
            // `judge` says whether it had to.
            self.calls[id].threw = Some(link);
        }
    }

    /// Properties 1, 3 and 5: call `id` ends. Whether it has its answer.
    fn judge(&mut self, id: CallId, told: &Told) -> bool {
        let work = self.work;
        self.log(format_args!(
            "call {id} is told {told:?}, after {work} in all"
        ));
        let now = self.now();
        let call = &self.calls[id];
        let (kind, dialer, link, threw) = (call.kind, call.dialer, call.link, call.threw);
        let too_large = matches!(told, Told::NotSent(ChannelError::MessageTooLarge { .. }));
        let interrupted = matches!(told, Told::Nothing | Told::Timeout(_));
        let has_answer = matches!(told, Told::Answer(_));

        let late = now.saturating_sub(call.deadline);
        let known = call.fate.as_ref().map_or(0, |(at, _)| now - at);
        let fits = match (told, &call.fate) {
            (Told::Nothing, _) => true,
            (Told::Timeout(after), _) => {
                now == call.deadline && *after == millis(call.deadline - call.started)
            }
            (told, Some((_, fate))) => fate.explains(told, call.sent == call.frame.len()),
            (Told::NotSent(ChannelError::MessageTooLarge { max, .. }), None) => {
                call.frame.len() > *max
            }
            (Told::Unavailable, None) => kind == Kind::Unpooled && !self.can_serve(dialer),
            (Told::Connected, None) => kind == Kind::Connect,
            _ => false,
        };
        must!(
            self,
            late == 0,
            "call {id} ends {late} ms after its deadline"
        );
        must!(
            self,
            known == 0,
            "call {id} is told {told:?}, {known} ms after its fate"
        );
        must!(
            self,
            fits,
            "call {id} is told {told:?}, and its fate is {:?}",
            self.calls[id].fate
        );

        if let Some(link) = link {
            let it = &mut self.links[link];
            it.user = None;
            it.refused = !matches!(told, Told::Answer(answer) if is(answer, ResponseStatus::Ok));
            let (closed, good) = (it.wire.client_closed, it.spoiled.is_none());
            must!(
                self,
                has_answer || closed,
                "call {id} fails, and the client keeps link {link}"
            );
            must!(
                self,
                !(has_answer && good && closed),
                "call {id} has its answer, and the client closes link {link}"
            );
            self.dialers[dialer].used -= 1;
            self.settle();
        } else {
            self.check_wait(id);
        }
        must!(
            self,
            threw.is_none() || interrupted || too_large,
            "call {id} closes link {threw:?}, which was good, and is told {told:?}"
        );
        self.calls[id].ended = true;
        self.cover(id, told);
        has_answer
    }

    /// The rare ends of a call.
    fn cover(&self, id: CallId, told: &Told) {
        let now = self.now();
        let call = &self.calls[id];
        let half_sent = 0 < call.sent && call.sent < call.frame.len();
        let answered = matches!(call.fate, Some((_, Fate::Answer(_))));

        let timeout = matches!(told, Told::Timeout(_));
        let half_heard = call.heard > 0 && call.fate.is_none();
        assert_sometimes!(
            timeout && call.link.is_none(),
            "a deadline comes before a connection"
        );
        assert_sometimes!(timeout && half_sent, "a deadline cuts a request");
        assert_sometimes!(timeout && half_heard, "a deadline cuts an answer");
        assert_sometimes!(timeout && answered, "an answer comes just too late");

        let left = matches!(told, Told::Nothing);
        assert_sometimes!(
            left && call.link.is_none(),
            "a caller leaves without a connection"
        );
        assert_sometimes!(
            left && half_sent,
            "a caller leaves in the middle of its request"
        );
        assert_sometimes!(
            left && answered,
            "a caller leaves with its answer on the wire"
        );

        let ends = call
            .link
            .is_some_and(|link| self.links[link].spoiled == Some((now, Spoil::Closed)));
        let has_answer = matches!(told, Told::Answer(_));
        assert_sometimes!(
            has_answer && now == call.deadline,
            "an answer comes just in time"
        );
        assert_sometimes!(
            has_answer && ends,
            "an answer comes with the end of the connection"
        );
        assert_sometimes!(
            matches!(told, Told::NotSent(ChannelError::Write(_))),
            "a request meets the end of the connection"
        );
        assert_sometimes!(
            matches!(told, Told::NotRead(ChannelError::Read(_))),
            "Sōzu closes without reading the request"
        );
        assert_sometimes!(
            matches!(told, Told::Unavailable) && call.started < now,
            "a call waits for one that spoils the connection"
        );
    }

    /// Whether the unpooled client `dialer` has a good connection.
    fn can_serve(&self, dialer: DialerId) -> bool {
        self.links
            .iter()
            .any(|link| link.dialer == dialer && !link.wire.client_closed && link.spoiled.is_none())
    }
}

impl Fate {
    /// Whether a call with that fate may be told `told`. `sent` says that its whole
    /// request is on the wire.
    fn explains(&self, told: &Told, sent: bool) -> bool {
        match (self, told) {
            (Fate::Answer(answer), Told::Answer(told)) => answer == told,
            (Fate::UnknownStatus(status), Told::UnknownStatus(told)) => status == told,
            (Fate::Unreadable, Told::NotRead(error)) => matches!(
                error,
                ChannelError::MessageTooLarge { .. }
                    | ChannelError::MessageLengthUnderDelimiter { .. }
                    | ChannelError::InvalidProtobufMessage(_)
            ),
            (Fate::Broken { .. }, Told::NotSent(ChannelError::Write(error))) => {
                !sent && error.kind() == ErrorKind::BrokenPipe
            }
            (Fate::Broken { unread }, Told::NotRead(ChannelError::Read(error))) => {
                sent && *unread && error.kind() == ErrorKind::ConnectionReset
            }
            (Fate::Broken { unread }, Told::NotRead(ChannelError::NoByteToRead)) => sent && !unread,
            _ => false,
        }
    }
}

impl From<Result<Response, Error>> for Told {
    fn from(result: Result<Response, Error>) -> Self {
        match result {
            Ok(response) if is(&response, ResponseStatus::Ok) => Told::Answer(response),
            Err(Error::Failure(status, text, response))
                if is(&response, ResponseStatus::Failure)
                    && status == "FAILURE"
                    && text == response.message.to_lowercase() =>
            {
                Told::Answer(*response)
            }
            Err(Error::InvalidStatusCode(status)) => Told::UnknownStatus(status),
            Err(Error::Send(error)) => Told::NotSent(error),
            Err(Error::Receive(error)) => Told::NotRead(error),
            Err(Error::Timeout(after)) => Told::Timeout(after),
            other => Told::Nonsense(format!("{other:?}")),
        }
    }
}

impl From<Result<Response, unpooled::Error>> for Told {
    fn from(result: Result<Response, unpooled::Error>) -> Self {
        match result {
            Ok(response) if is(&response, ResponseStatus::Ok) => Told::Answer(response),
            Err(unpooled::Error::Failure(response)) if is(&response, ResponseStatus::Failure) => {
                Told::Answer(*response)
            }
            Err(unpooled::Error::InvalidStatusCode(status)) => Told::UnknownStatus(status),
            Err(unpooled::Error::Send(error)) => Told::NotSent(error),
            Err(unpooled::Error::Receive(error)) => Told::NotRead(error),
            Err(unpooled::Error::Timeout(after)) => Told::Timeout(after),
            Err(unpooled::Error::Unavailable) => Told::Unavailable,
            other => Told::Nonsense(format!("{other:?}")),
        }
    }
}

// --------------------------------------------------------------------------
// The world: the model, and the random numbers.
// --------------------------------------------------------------------------

struct World {
    ctx: SimContext,
    shape: Shape,
    steps: SwarmConfig<Step, 7>,
    replies: SwarmConfig<Reply, 13>,
    state: Mutex<State>,
}

impl World {
    fn state(&self) -> MutexGuard<'_, State> {
        // The seed fails anyway once something has panicked.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn below(&self, end: usize) -> usize {
        self.ctx.random().random_range(0..end)
    }

    fn within(&self, from: u64, to: u64) -> u64 {
        self.ctx.random().random_range(from..to + 1)
    }

    fn chance(&self, probability: f64) -> bool {
        probability > 0.0 && self.ctx.random().random_bool(probability)
    }

    /// How many of `size` bytes a read or a write moves at most.
    fn portion(&self, size: usize) -> usize {
        if size > 1 && self.chance(self.shape.short) {
            1 + self.below(size - 1)
        } else {
            size
        }
    }

    /// The transport of a new pool or of a new unpooled client.
    fn dialer(self: &Arc<Self>, pooled: bool, places: usize) -> SimTransport {
        let mut state = self.state();
        let dialer = state.dialers.len();
        let missed = Vec::new();
        state.dialers.push(Dialer {
            pooled,
            places,
            used: 0,
            free_since: None,
            missed,
        });
        state.settle();
        SimTransport {
            world: Arc::clone(self),
            dialer,
        }
    }

    fn properties(&self) -> ConnectionProperties {
        ConnectionProperties {
            socket: PathBuf::from("/run/sozu/simulated.sock"),
            buffer_size: self.shape.buffer_size as u64,
            max_buffer_size: self.shape.max_buffer_size as u64,
        }
    }

    /// Sōzu closes everything, and listens again after a while.
    fn restart(self: &Arc<Self>) {
        let away = self.within(0, 1500);
        let mut state = self.state();
        if state.up_since.take().is_none() {
            return;
        }
        state.settle();
        state.log(format_args!("Sōzu stops for {away} ms"));
        (0..state.links.len()).for_each(|link| state.hang_up(link));
        let world = Arc::clone(self);
        state.tasks.push(tokio::spawn(async move {
            sleep(millis(away)).await;
            world.listen();
        }));
    }

    fn listen(&self) {
        let mut state = self.state();
        state.log(format_args!("Sōzu listens"));
        state.up_since = Some(state.now());
        state.settle();
    }

    /// Close an idle connection, or write on it. Only when no call may have just
    /// looked at it, since that one could not know.
    fn spoil_idle(&self) {
        let mut state = self.state();
        let idle: Vec<LinkId> = (0..state.links.len())
            .filter(|link| {
                let link = &state.links[*link];
                let looks =
                    |call: &Call| !call.ended && call.link.is_none() && call.dialer == link.dialer;
                link.user.is_none()
                    && link.spoiled.is_none()
                    && !link.wire.client_closed
                    && !state.calls.iter().any(looks)
            })
            .collect();
        if idle.is_empty() {
            return;
        }
        let link = idle[self.below(idle.len())];
        if self.chance(0.5) {
            state.hang_up(link);
        } else {
            state.log(format_args!("Sōzu writes out of turn on link {link}"));
            let now = state.now();
            let it = &mut state.links[link];
            it.wire.sozu_write(&self.stray());
            it.spoiled = Some((now, Spoil::Stray));
        }
    }

    /// The result of a task, or the first thing that went wrong.
    async fn join<T>(&self, task: JoinHandle<T>) -> T {
        let result = task.await;
        if let Some(failure) = &self.state().failure {
            panic!("{failure}");
        }
        result.unwrap_or_else(|error| resume_unwind(error.into_panic()))
    }
}

fn millis(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

// --------------------------------------------------------------------------
// The messages.
// --------------------------------------------------------------------------

fn response(status: i32, message: String) -> Response {
    Response {
        status,
        message,
        content: None,
    }
}

fn is(response: &Response, status: ResponseStatus) -> bool {
    response.status == status as i32
}

fn processing() -> Vec<u8> {
    frame(&response(ResponseStatus::Processing as i32, String::new()))
}

/// The bytes that a channel writes for `message`.
fn frame(message: &impl Message) -> Vec<u8> {
    let mut frame = (PREFIX + message.encoded_len()).to_le_bytes().to_vec();
    message.encode(&mut frame).expect("a vector has room");
    frame
}

/// `text`, longer, so that the frame of `message` has `size` bytes. Shorter or
/// larger by one or two where the length of the text needs one more byte itself,
/// and larger when `text` alone is.
fn fill<M: Message>(mut text: String, size: usize, message: impl Fn(String) -> M) -> String {
    let shortest = text.len();
    let length = |text: &str| PREFIX + message(text.to_owned()).encoded_len();
    text.push_str(&".".repeat(size.saturating_sub(length(&text))));
    while length(&text) > size && text.len() > shortest {
        text.pop();
    }
    text
}

impl World {
    /// `Ok` or `Failure`, in the name of call `id`.
    fn answer(&self, id: CallId) -> Response {
        let (status, text) = match self.chance(0.7) {
            true => (ResponseStatus::Ok, format!("Call-{id} done")),
            false => (ResponseStatus::Failure, format!("Call-{id} refused")),
        };
        let largest = if self.chance(0.7) {
            64
        } else {
            self.shape.max_buffer_size
        };
        let size = self.below(largest + 1);
        response(
            status as i32,
            fill(text, size, |text| response(status as i32, text)),
        )
    }

    /// Bytes that are no message: the length is too small or too large, or what
    /// follows is not protobuf.
    fn garbage(&self) -> Vec<u8> {
        match self.below(3) {
            0 => self.below(PREFIX).to_le_bytes().to_vec(),
            1 => (self.shape.max_buffer_size + 1 + self.below(1000))
                .to_le_bytes()
                .to_vec(),
            _ => [&(PREFIX + 3).to_le_bytes()[..], &[0xff; 3]].concat(),
        }
    }

    /// Something that answers no request, whole or not.
    fn stray(&self) -> Vec<u8> {
        let mut stray = match self.below(3) {
            0 => frame(&response(
                ResponseStatus::Ok as i32,
                "nobody asked".to_owned(),
            )),
            1 => processing(),
            _ => self.garbage(),
        };
        if self.chance(0.3) {
            stray.truncate(1 + self.below(stray.len()));
        }
        stray
    }
}

// --------------------------------------------------------------------------
// Sōzu. What it does with a connection stops, with `None`, once one end has
// closed it.
// --------------------------------------------------------------------------

/// What comes at once with the last byte of a reply.
enum Then {
    Nothing,
    Say(Vec<u8>),
    Close,
}

/// Answer the requests of one connection.
async fn serve(world: Arc<World>, link: LinkId) {
    let mut last = None;
    while let Some(id) = world
        .until(link, |state| {
            state.links[link].user.filter(|id| last != Some(*id))
        })
        .await
    {
        last = Some(id);
        let quiet = world.state().quiet;
        let reply = if quiet {
            Reply::Answer
        } else {
            world.replies.pick(&world.ctx)
        };
        world
            .state()
            .log(format_args!("Sōzu has call {id} on link {link}: {reply:?}"));
        if world.reply(link, id, reply).await.is_none() {
            return;
        }
    }
}

impl World {
    /// Wait until `look` finds something.
    async fn until<T>(
        &self,
        link: LinkId,
        mut look: impl FnMut(&mut State) -> Option<T>,
    ) -> Option<T> {
        loop {
            let bell = {
                let mut state = self.state();
                let it = &state.links[link];
                if it.wire.client_closed || it.wire.sozu_closed {
                    return None;
                }
                let bell = Arc::clone(&it.bell);
                if let Some(found) = look(&mut state) {
                    return Some(found);
                }
                bell
            };
            bell.notified().await;
        }
    }

    /// Do nothing for `ms`.
    async fn rest(&self, link: LinkId, ms: u64) -> Option<()> {
        match timeout(millis(ms), self.until(link, |_| None::<()>)).await {
            Ok(_) => None,
            Err(_) => Some(()),
        }
    }

    /// Do nothing for up to `longest` ms, unless Sōzu behaves.
    async fn pause(&self, link: LinkId, longest: u64) -> Option<()> {
        let longest = if self.state().quiet { 0 } else { longest };
        self.rest(link, self.within(0, longest)).await
    }

    /// Read `count` bytes, as they come.
    async fn hear(&self, link: LinkId, count: usize) -> Option<()> {
        let mut buffer = vec![0; count];
        let mut heard = 0;
        while heard < count {
            let room = &mut buffer[heard..];
            heard += self
                .until(link, |state| {
                    let read = state.links[link].wire.sozu_read(room);
                    (read > 0).then_some(read)
                })
                .await?;
        }
        Some(())
    }

    /// Write `bytes`, as room comes.
    async fn say(&self, link: LinkId, mut bytes: &[u8]) -> Option<()> {
        while !bytes.is_empty() {
            let said = self
                .until(link, |state| {
                    let it = &mut state.links[link];
                    let said = it.wire.sozu_write(bytes);
                    if let Some(id) = it.user {
                        state.calls[id].heard += said;
                    }
                    (said > 0).then_some(said)
                })
                .await?;
            bytes = &bytes[said..];
        }
        Some(())
    }

    /// Write `bytes`. With the last one, call `id` has its `fate`, and `then`
    /// happens: later, another call could be on that connection.
    async fn conclude(
        &self,
        link: LinkId,
        id: CallId,
        bytes: &[u8],
        fate: Fate,
        then: Then,
    ) -> Option<()> {
        let (last, before) = bytes.split_last().expect("no frame is empty");
        self.say(link, before).await?;
        let mut end = vec![*last];
        if let Then::Say(stray) = &then {
            end.push(stray[0]);
        }
        self.until(link, |state| {
            let now = state.now();
            let it = &mut state.links[link];
            if it.wire.capacity - it.wire.to_client.len() < end.len() {
                return None;
            }
            it.wire.sozu_write(&end);
            state.calls[id].fate = Some((now, fate.to_owned()));
            match then {
                Then::Nothing => {}
                Then::Say(_) => it.spoiled = Some((now, Spoil::Stray)),
                Then::Close => state.hang_up(link),
            }
            Some(())
        })
        .await?;
        match then {
            Then::Say(stray) => self.say(link, &stray[1..]).await,
            _ => Some(()),
        }
    }

    fn hang_up(&self, link: LinkId) -> Option<()> {
        self.state().hang_up(link);
        None
    }

    async fn reply(&self, link: LinkId, id: CallId, reply: Reply) -> Option<()> {
        let size = self.state().calls[id].frame.len();
        // Sōzu may be busy with someone else.
        self.pause(link, 20).await?;
        match reply {
            Reply::Close => {
                self.hear(link, self.below(size + 1)).await?;
                self.pause(link, 20).await?;
                return self.hang_up(link);
            }
            Reply::Deaf => {
                let mut left = size;
                while left > 0 {
                    let bite = 1 + self.below(left);
                    self.hear(link, bite).await?;
                    self.pause(link, 20).await?;
                    left -= bite;
                }
            }
            _ => self.hear(link, size).await?,
        }

        if reply == Reply::LastMoment {
            let deadline = self.state().calls[id].deadline;
            let left = deadline.saturating_sub(self.state().now());
            self.rest(link, left).await?;
        }
        let (times, apart) = match reply {
            Reply::LastMoment => (self.below(3), 0),
            Reply::Late => (self.below(13), 800),
            Reply::Burst => (100 + self.below(200), 0),
            _ => (self.below(3), 20),
        };
        for _ in 0..times {
            self.say(link, &processing()).await?;
            self.pause(link, apart).await?;
        }
        self.pause(link, apart).await?;

        let answer = self.answer(id);
        let bytes = frame(&answer);
        let answer = Fate::Answer(answer);
        match reply {
            Reply::Silent | Reply::Close => self.until(link, |_| None).await,
            Reply::Answer | Reply::Burst | Reply::Late | Reply::LastMoment | Reply::Deaf => {
                self.conclude(link, id, &bytes, answer, Then::Nothing).await
            }
            Reply::Stall => {
                let (part, rest) = bytes.split_at(1 + self.below(bytes.len() - 1));
                self.say(link, part).await?;
                self.pause(link, 3000).await?;
                self.conclude(link, id, rest, answer, Then::Nothing).await
            }
            Reply::Cut => {
                self.say(link, &bytes[..self.below(bytes.len())]).await?;
                self.pause(link, 20).await?;
                self.hang_up(link)
            }
            Reply::AnswerThenClose if self.chance(0.5) => {
                self.conclude(link, id, &bytes, answer, Then::Close).await
            }
            Reply::AnswerThenClose => {
                self.conclude(link, id, &bytes, answer, Then::Nothing)
                    .await?;
                self.pause(link, 50).await?;
                self.hang_up(link)
            }
            Reply::UnknownStatus => {
                let status = 3 + self.below(100) as i32;
                let bytes = frame(&response(status, format!("call-{id}")));
                self.conclude(link, id, &bytes, Fate::UnknownStatus(status), Then::Nothing)
                    .await
            }
            Reply::Garbage => {
                self.conclude(link, id, &self.garbage(), Fate::Unreadable, Then::Nothing)
                    .await
            }
            Reply::Extra => {
                self.conclude(link, id, &bytes, answer, Then::Say(self.stray()))
                    .await
            }
        }
    }
}

// --------------------------------------------------------------------------
// The callers.
// --------------------------------------------------------------------------

/// What a caller asks for.
#[derive(Clone, Copy, Debug)]
struct Plan {
    /// The bytes of the request, if its name takes no more.
    size: usize,
    deadline: u64,
    patience: Patience,
}

/// When a caller leaves.
#[derive(Clone, Copy, Debug)]
enum Patience {
    Endless,
    Millis(u64),
    /// Once its call has run so many times, and would run again.
    Polls(u32),
}

/// An unpooled client, and the deadline of its requests.
type Unpooled = (Arc<unpooled::Client<SimTransport>>, DialerId, u64);

/// One who sends requests, and what it sends them with.
enum Caller {
    Pooled(Client<SimTransport>, DialerId),
    /// The client that some callers share, once one of them has connected it.
    Unpooled(Arc<AsyncMutex<Option<Unpooled>>>),
}

impl Caller {
    async fn run(self, world: Arc<World>) -> Self {
        while let Some(step) = world.next_step() {
            match step {
                Step::Rest => sleep(millis(world.within(1, 400))).await,
                Step::SpoilIdle => world.spoil_idle(),
                Step::Restart => world.restart(),
                step => {
                    self.call(&world, world.plan(step)).await;
                }
            }
        }
        self
    }

    /// Send a request, or connect if there is no client. Whether an answer came.
    async fn call(&self, world: &Arc<World>, mut plan: Plan) -> bool {
        let shared = match self {
            Caller::Pooled(client, dialer) => {
                let client = client
                    .to_owned()
                    .with_request_timeout(millis(plan.deadline));
                let (id, request) = world.begin(Kind::Pooled, *dialer, plan);
                let result = world.watch(id, plan.patience, client.send(request)).await;
                return world.end(id, result.map_or(Told::Nothing, Told::from));
            }
            Caller::Unpooled(shared) => shared,
        };
        let mut slot = shared.lock().await;
        let Some((client, dialer, deadline)) = slot.to_owned() else {
            let transport = world.dialer(false, 1);
            let dialer = transport.dialer;
            let (id, _) = world.begin(Kind::Connect, dialer, plan);
            let deadline = millis(plan.deadline);
            let connect = unpooled::Client::connect_over(transport, world.properties(), deadline);
            let told = match world.watch(id, plan.patience, connect).await {
                None => Told::Nothing,
                Some(Err(error)) => Told::from(Err(error)),
                Some(Ok(client)) => {
                    *slot = Some((Arc::new(client), dialer, plan.deadline));
                    Told::Connected
                }
            };
            return world.end(id, told);
        };
        drop(slot);
        plan.deadline = deadline;
        let (id, request) = world.begin(Kind::Unpooled, dialer, plan);
        let result = world.watch(id, plan.patience, client.send(request)).await;
        let spent = matches!(result, Some(Err(unpooled::Error::Unavailable)));
        let answered = world.end(id, result.map_or(Told::Nothing, Told::from));
        // Another caller may have done it, and connected again since.
        shared
            .lock()
            .await
            .take_if(|(_, current, _)| spent && *current == dialer);
        answered
    }
}

impl World {
    fn next_step(&self) -> Option<Step> {
        let mut state = self.state();
        state.steps_left = state.steps_left.checked_sub(1)?;
        Some(self.steps.pick(&self.ctx))
    }

    fn plan(&self, step: Step) -> Plan {
        let largest = self.shape.max_buffer_size;
        let size = match step {
            Step::SendTooLarge => largest + 1 + self.below(64),
            _ if self.chance(self.shape.large) => largest / 2 + self.below(largest / 2 + 1),
            _ => self.below(64),
        };
        let deadline = match step {
            Step::Hurry => self.within(1, 50),
            _ => self.within(500, 5000),
        };
        let patience = match step {
            Step::Abandon if self.chance(0.5) => Patience::Polls(self.within(1, 8) as u32),
            Step::Abandon => Patience::Millis(self.within(0, 50)),
            _ => Patience::Endless,
        };
        Plan {
            size,
            deadline,
            patience,
        }
    }

    /// A call starts, with a request that says which call it is.
    fn begin(&self, kind: Kind, dialer: DialerId, plan: Plan) -> (CallId, RequestType) {
        let mut state = self.state();
        let id = state.calls.len();
        let request = |text| Request {
            request_type: Some(RequestType::SaveState(text)),
        };
        let text = fill(format!("call-{id}"), plan.size, request);
        let frame = match kind {
            Kind::Connect => Vec::new(),
            Kind::Pooled | Kind::Unpooled => frame(&request(text.to_owned())),
        };
        state.log(format_args!(
            "call {id} starts, {kind:?}, dialer {dialer}, {} bytes, {} ms, {:?}",
            frame.len(),
            plan.deadline,
            plan.patience,
        ));
        let started = state.now();
        state.calls.push(Call {
            kind,
            dialer,
            started,
            deadline: started + plan.deadline,
            frame,
            sent: 0,
            link: None,
            heard: 0,
            fate: None,
            threw: None,
            ended: false,
        });
        (id, RequestType::SaveState(text))
    }

    /// Run `call`, which is call `id`, until its caller leaves.
    async fn watch<T>(
        &self,
        id: CallId,
        patience: Patience,
        call: impl Future<Output = T> + Send,
    ) -> Option<T> {
        let polls_left = match patience {
            Patience::Polls(polls) => polls,
            Patience::Endless | Patience::Millis(_) => u32::MAX,
        };
        let watched = Watched {
            world: self,
            id,
            polls_left,
            call: Some(Box::pin(call)),
        };
        match patience {
            Patience::Millis(ms) => timeout(millis(ms), watched).await.ok().flatten(),
            Patience::Endless | Patience::Polls(_) => watched.await,
        }
    }

    /// Whether the call has its answer.
    fn end(&self, id: CallId, told: Told) -> bool {
        self.state().judge(id, &told)
    }
}

/// The future of a call. What the client does to a connection while it runs, or
/// while it is dropped, is the doing of that call.
struct Watched<'a, T> {
    world: &'a World,
    id: CallId,
    polls_left: u32,
    call: Option<Pin<Box<dyn Future<Output = T> + Send + 'a>>>,
}

impl<T> Future for Watched<'_, T> {
    type Output = Option<T>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<T>> {
        if self.polls_left == 0 {
            return Poll::Ready(None);
        }
        if self.world.chance(self.world.shape.yields) {
            context.waker().wake_by_ref();
            return Poll::Pending;
        }
        self.polls_left -= 1;
        self.world.state().running = Some(self.id);
        let call = self.call.as_mut().expect("only a drop takes it");
        let result = call.as_mut().poll(context);
        self.world.state().running = None;
        result.map(Some)
    }
}

impl<T> Drop for Watched<'_, T> {
    fn drop(&mut self) {
        self.world.state().running = Some(self.id);
        self.call = None;
        self.world.state().running = None;
    }
}

// --------------------------------------------------------------------------
// The transport.
// --------------------------------------------------------------------------

#[derive(Clone)]
struct SimTransport {
    world: Arc<World>,
    dialer: DialerId,
}

/// The client's end of a [`Wire`].
struct SimStream {
    world: Arc<World>,
    link: LinkId,
}

#[derive(Debug)]
struct SimChannel {
    channel: Channel<Request, Response, SimStream>,
}

impl fmt::Debug for SimTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "SimTransport({})", self.dialer)
    }
}

impl fmt::Debug for SimStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "SimStream({})", self.link)
    }
}

impl Transport for SimTransport {
    type Stream = SimStream;
    type Channel = SimChannel;

    fn connect(&self, _socket: &Path) -> io::Result<SimStream> {
        let world = Arc::clone(&self.world);
        let mut state = self.world.state();
        state.work();
        if state.up_since.is_none() {
            state.miss(self.dialer);
            // The socket is gone, or nobody listens on it.
            let away = [ErrorKind::NotFound, ErrorKind::ConnectionRefused];
            return Err(away[world.below(2)].into());
        }
        let link = state.links.len();
        state.log(format_args!("dialer {} opens link {link}", self.dialer));
        state.links.push(Link {
            dialer: self.dialer,
            wire: Wire::new(world.shape.capacity),
            bell: Arc::default(),
            blocking: true,
            user: None,
            spoiled: None,
            refused: false,
        });
        state
            .tasks
            .push(tokio::spawn(serve(Arc::clone(&world), link)));
        Ok(SimStream { world, link })
    }

    unsafe fn register(channel: Channel<Request, Response, SimStream>) -> io::Result<SimChannel> {
        assert!(
            !channel.sock.is_blocking()?,
            "a blocking stream stops the executor"
        );
        Ok(SimChannel { channel })
    }
}

impl AsyncChannel<SimStream> for SimChannel {
    fn channel(&self) -> &Channel<Request, Response, SimStream> {
        &self.channel
    }

    fn channel_mut(&mut self) -> &mut Channel<Request, Response, SimStream> {
        &mut self.channel
    }

    async fn when_ready<R, F>(&mut self, interest: Interest, io: F) -> io::Result<R>
    where
        R: Send,
        F: FnOnce(&mut Channel<Request, Response, SimStream>) -> (R, bool) + Send,
    {
        let (world, link) = (Arc::clone(&self.channel.sock.world), self.channel.sock.link);
        if world.chance(world.shape.yields) {
            yield_now().await;
        }
        if !world.chance(world.shape.stale) {
            poll_fn(|context| {
                let mut state = world.state();
                state.work();
                let wire = &mut state.links[link].wire;
                if wire.is_ready(interest) {
                    return Poll::Ready(());
                }
                wire.waker = Some(context.waker().to_owned());
                Poll::Pending
            })
            .await;
        }
        let (result, still_ready) = io(&mut self.channel);
        assert_sometimes!(
            still_ready && interest.is_readable(),
            "a full buffer leaves bytes on the stream"
        );
        if !still_ready {
            world.state().links[link].wire.clear(interest);
        }
        Ok(result)
    }
}

impl Read for SimStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.world.portion(buffer.len());
        let mut state = self.world.state();
        state.work();
        let it = &mut state.links[self.link];
        it.bell.notify_one();
        it.wire.client_read(&mut buffer[..count])
    }
}

impl Write for SimStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.world.portion(bytes.len());
        let mut state = self.world.state();
        state.work();
        let Some(id) = state.running else {
            state.fail(format!(
                "no call runs, and something is written on link {}",
                self.link
            ));
        };
        if state.links[self.link].user != Some(id) {
            state.take(id, self.link);
        }
        let it = &mut state.links[self.link];
        it.bell.notify_one();
        let written = it.wire.client_write(&bytes[..count]);
        let full = written
            .as_ref()
            .is_err_and(|error| error.kind() == ErrorKind::WouldBlock);
        assert_sometimes!(full, "a request waits for room");
        let written = written?;
        let call = &mut state.calls[id];
        let expected = call.frame[call.sent..].starts_with(&bytes[..written]);
        call.sent += written;
        must!(state, expected, "call {id} does not send its request");
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for SimStream {
    fn drop(&mut self) {
        // One failure is enough.
        if !thread::panicking() {
            self.world.state().close(self.link);
        }
    }
}

impl AsRawFd for SimStream {
    fn as_raw_fd(&self) -> RawFd {
        -1
    }
}

impl ChannelStream for SimStream {
    fn is_blocking(&self) -> io::Result<bool> {
        Ok(self.world.state().links[self.link].blocking)
    }

    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.world.state().links[self.link].blocking = !nonblocking;
        Ok(())
    }

    fn set_read_timeout(&self, _timeout: Option<Duration>) -> io::Result<()> {
        Ok(())
    }

    fn now(&self) -> HostInstant {
        Instant::now().into_std()
    }
}

// --------------------------------------------------------------------------
// One seed.
// --------------------------------------------------------------------------

type Journals = Arc<Mutex<Vec<Vec<String>>>>;

struct ClientSim {
    run: Run,
    /// Where to leave the journal of each seed.
    journals: Option<Journals>,
}

#[async_trait]
impl Workload for ClientSim {
    fn name(&self) -> &'static str {
        "client_simulation"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let seed = current_sim_seed();
        let Run {
            steps: steps_left,
            verbose,
            swarm,
            ..
        } = self.run;
        let (steps, replies) = match swarm {
            true => (SwarmConfig::draw(ctx, seed), SwarmConfig::draw(ctx, seed)),
            false => (SwarmConfig::full(), SwarmConfig::full()),
        };
        eprintln!(
            "{}\n{}",
            steps.log_line(seed, swarm),
            replies.log_line(seed, swarm)
        );
        let shape = Shape::draw(ctx.random());
        if verbose {
            eprintln!("{shape:?}");
        } else {
            // The channel reports each frame that it cannot read.
            LOGGER.with(|logger| logger.borrow_mut().set_directives(Vec::new()));
        }

        // moonpool's executor is not Tokio's, so one can run inside the other.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()?;
        let ctx = ctx.to_owned();
        // A few steps more, for what comes behind the last one.
        let limit = LONGEST_STEP * u32::try_from(steps_left + 10).expect("a seed is short");
        let journal = runtime.block_on(async move {
            let state = Mutex::new(State::new(steps_left, verbose));
            let world = Arc::new(World {
                ctx,
                shape,
                steps,
                replies,
                state,
            });
            let ended = timeout(limit, play(&world)).await.is_ok();
            let mut state = world.state();
            must!(state, ended, "some call never ends");
            mem::take(&mut state.journal)
        });
        if let Some(journals) = &self.journals {
            journals.lock().expect("no seed has failed").push(journal);
        }
        Ok(())
    }
}

async fn play(world: &Arc<World>) {
    world.listen();
    let Shape {
        pooled,
        places,
        unpooled,
        ..
    } = world.shape;
    let transport = world.dialer(true, places);
    let dialer = transport.dialer;
    // bb8 tells the age of a connection by the host clock.
    let pool = Pool::builder()
        .max_size(u32::try_from(places).expect("a pool is small"))
        .max_lifetime(None)
        .idle_timeout(None)
        .build_unchecked(ConnectionManager::with_transport(
            world.properties(),
            transport,
        ));
    let client = Client::from(pool);
    let mut callers: Vec<Caller> = (0..pooled)
        .map(|_| Caller::Pooled(client.to_owned(), dialer))
        .collect();
    drop(client);
    for sharing in unpooled {
        let shared = Arc::default();
        callers.extend((0..sharing).map(|_| Caller::Unpooled(Arc::clone(&shared))));
    }
    let tasks: Vec<_> = callers
        .into_iter()
        .map(|caller| tokio::spawn(caller.run(Arc::clone(world))))
        .collect();
    let mut callers = Vec::new();
    for task in tasks {
        callers.push(world.join(task).await);
    }

    // Property 7, once all that is under way has ended.
    sleep(Duration::from_secs(10)).await;
    world.state().quiet = true;
    let plan = Plan {
        size: 0,
        deadline: 1000,
        patience: Patience::Endless,
    };
    for caller in &callers {
        let mut answered = caller.call(world, plan).await;
        if let Caller::Unpooled(_) = caller {
            // Its client may have none left: that call says so, or connects.
            for _ in 0..2 {
                answered = answered || caller.call(world, plan).await;
            }
        }
        must!(
            world.state(),
            answered,
            "Sōzu behaves, and a client has no answer"
        );
    }
    world.state().over = true;
    drop(callers);
    sleep(millis(2 * RETRY)).await;
    let tasks = {
        let mut state = world.state();
        let open = state.links.iter().position(|link| !link.wire.client_closed);
        must!(
            state,
            open.is_none(),
            "the clients are gone, and link {open:?} is open"
        );
        mem::take(&mut state.tasks)
    };
    for task in tasks {
        world.join(task).await;
    }
}

/// The seed runs on Tokio's clock: moonpool's does not move.
fn budget(_steps: usize) -> Duration {
    Duration::from_secs(1)
}

#[test]
fn client_simulation_seed_sweep() {
    CAMPAIGN.sweep(budget, |run| ClientSim {
        run,
        journals: None,
    });
}

/// A seed gives the same history twice, to the instant and to the last read.
#[test]
fn client_simulation_is_deterministic() {
    let journals = Journals::default();
    let run = Run {
        steps: CAMPAIGN.steps,
        verbose: false,
        swarm: true,
        counted: false,
    };
    for seed in [0, 0, 1, 1, 0xc11e47, 0xc11e47] {
        let journals = Some(Arc::clone(&journals));
        run_seeds(vec![seed], budget(run.steps), ClientSim { run, journals });
    }
    let journals = journals.lock().expect("no seed has failed");
    for pair in journals.chunks(2) {
        assert!(pair[0].len() > run.steps, "something happens at each step");
        assert_eq!(pair[0], pair[1]);
    }
    assert_ne!(journals[0], journals[2]);
}

/// Do the same to a [`Wire`] and to a pair of sockets, and compare what each end sees.
#[cfg(target_os = "linux")]
#[test]
fn the_wire_answers_like_a_unix_socket() {
    use std::os::unix::net::UnixStream;

    use rand::{RngExt, SeedableRng, rngs::StdRng};

    fn seen(result: io::Result<usize>, buffer: &[u8]) -> Result<Vec<u8>, ErrorKind> {
        result
            .map(|count| buffer[..count].to_vec())
            .map_err(|error| error.kind())
    }

    let mut resets = 0;
    for seed in 0..500 {
        let mut random = StdRng::seed_from_u64(seed);
        let (mut client, sozu) = UnixStream::pair().expect("a pair of sockets");
        client.set_nonblocking(true).expect("a non-blocking socket");
        sozu.set_nonblocking(true).expect("a non-blocking socket");
        let mut sozu = Some(sozu);
        // More than what follows, because Linux counts more than the bytes.
        let mut wire = Wire::new(1 << 16);
        for step in 0..40 {
            let bytes: Vec<u8> = (0..random.random_range(1..100))
                .map(|_| random.random::<u8>())
                .collect();
            let (mut left, mut right) = (vec![0; bytes.len()], vec![0; bytes.len()]);
            let (simulated, real) = match (random.random_range(0..9), &mut sozu) {
                (0..3, _) => (
                    seen(wire.client_read(&mut left), &left),
                    seen(client.read(&mut right), &right),
                ),
                (3..5, _) => (
                    seen(wire.client_write(&bytes), &bytes),
                    seen(client.write(&bytes), &bytes),
                ),
                (5..7, Some(sozu)) => (
                    seen(Ok(wire.sozu_write(&bytes)), &bytes),
                    seen(sozu.write(&bytes), &bytes),
                ),
                (7, Some(sozu)) if !wire.to_sozu.is_empty() => (
                    seen(Ok(wire.sozu_read(&mut left)), &left),
                    seen(sozu.read(&mut right), &right),
                ),
                (8, Some(_)) if step > 10 => {
                    wire.sozu_close();
                    sozu = None;
                    continue;
                }
                _ => continue,
            };
            assert_eq!(simulated, real, "seed {seed}, step {step}");
            resets += usize::from(real == Err(ErrorKind::ConnectionReset));
        }
    }
    assert!(resets > 0, "no seed closed a socket with bytes unread");
}
