//! A random walk ([`moonpool_walk`]) over the command channel: a session of the
//! main process at one end of a socket held in memory, its peer at the other.
//!
//! # What must hold
//!
//! 1. A message arrives once, whole and in order, also when a hot upgrade takes
//!    the session over in the middle of it. What does not decode is skipped.
//! 2. An end that waits for its poller has nothing left to read, to parse or to
//!    write. The poller reports a change once: nobody else would wake it up.
//! 3. A session that asks to run again without an event has something to do.
//! 4. A message over the ceiling of its sender is refused there: a client reads a
//!    failure in the place of the answer to its order, and nothing in that of a
//!    step before it. One over the ceiling of its receiver closes the
//!    connection, and so does a client that does not read its answers. A worker
//!    then answers the orders ahead of it, as far as its socket has room, and
//!    takes nothing behind it. Nothing else closes a connection whose two ends
//!    are there and whose socket works.
//! 5. The main process reads what a worker wrote before it left, and a client what
//!    the main process wrote.
//! 6. An event is dropped only when the queue of its reader has no place for it.
//! 7. A buffer stays under its ceiling, returns to its first size once it is
//!    empty, and its free space keeps no copy of what left it.
//! 8. A blocking read gives up when its time is over, and not later than 100 ms
//!    after that.
//!
//! # How it is driven
//!
//! The sessions of the main process are the real ones, driven as
//! `CommandHub::run` does (`crates/bin/src/command/server.rs`), through hot
//! upgrades that commit or abort. `main_process_simulation.rs` holds the real
//! loop. Their peer drives a real [`Channel`] as its own program does: a worker
//! (`Server::run`, `crates/proto/src/server.rs`), a client over tokio
//! (`Connection`, `crates/client/src/channel.rs`), or the command line, whose
//! calls block.
//!
//! A connection follows the other within a seed, each with its own kernel and
//! its own buffers. These are small, so that a few messages fill them.

use std::{
    cell::RefCell,
    collections::VecDeque,
    convert::Infallible,
    fmt::Debug,
    io::Write,
    os::{
        fd::{IntoRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use mio::Token;
use moonpool_walk::{Cx, Model, Phase, Rng, Walk, sometimes};
use prost::Message;
use serde::{Serialize, de::DeserializeOwned};
use sozu::command::{
    server::{MessageClient, PeerCred},
    sessions::{
        ClientResult, ClientSession, EventSession, EventSessionResult, PausedClientSession,
        PausedWorkerSession, WorkerResult, WorkerSession, wants_to_tick,
    },
};
use sozu_command_lib::{
    channel::{Channel, ChannelError, ChannelStream, delimiter_size},
    logging::setup_default_logging,
    proto::command::{
        Request, Response, ResponseStatus, Status, WorkerRequest, WorkerResponse,
        request::RequestType,
    },
    ready::Ready,
    scm_socket::ScmSocket,
};
use sozu_runtime_moonpool::{Kernel, Socket};
use sozu_sim::Campaign;

/// `SOZU_COMMAND_CHANNEL_SIM_SEED`, `SOZU_COMMAND_CHANNEL_SIM_SEEDS` and
/// `SOZU_COMMAND_CHANNEL_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "COMMAND_CHANNEL",
    seeds: 256,
    steps: 1_500,
};

const PIECES: &str = "an end holds the beginning of a message";
const FULL: &str = "an end has bytes to send and a full socket";
const BACKLOG: &str = "more messages wait in a socket than a buffer holds";
const PARKED: &str = "requests wait behind the full channel of a worker";
const DEFERRED: &str = "responses wait behind the full channel of a client";
const REPLACED: &str = "a failure takes the place of an answer over the ceiling";
const UNREAD: &str = "a client is cut off for not reading its answers";
const OVER: &str = "a client is cut off for a message over the ceiling";
const SKIPPED: &str = "a message is read behind a frame that holds none";
const STOPPED: &str = "a worker leaves on a length over the ceiling, and answers first";
const DROPPED: &str = "an event is dropped";
const LAST_WORDS: &str = "a worker leaves before its messages are read";
const RESET: &str = "an end leaves without having read everything";
const EARLY: &str = "a worker starts its loop with a message that it already read";
const EXPIRED: &str = "a blocking read gives up";
const HANDED_OVER: &str = "an upgrade hands over a session with a message cut in two";
const ABORTED: &str = "an upgrade aborts after the socket moved";

/// Nobody adds a message to this many that did not arrive, except a worker, which
/// answers all that it reads.
const OWED: usize = 40;
/// The largest ceiling of a buffer.
const CEILING: usize = 256;
/// More turns than any loop of a peer needs.
const PATIENCE: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// The main process sends a few messages.
    MainSends,
    /// One turn of the event loop of the main process.
    MainTurn,
    /// A new main process prepares to take the session over, or does it.
    Upgrade,
    /// The socket refuses the next write of the main process.
    MainWriteFails,
    MainLeaves,
    /// The peer sends a few messages.
    PeerSends,
    /// One turn of the event loop of the peer, or one of its calls.
    PeerTurn,
    PeerLeaves,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Connected {
        kind: Kind,
        kernel: Kernel,
        main: Sizes,
        peer: Sizes,
    },
    Sent {
        by: &'static str,
        text: String,
        len: usize,
    },
    Refused {
        by: &'static str,
        len: usize,
    },
    Noise(Vec<u8>),
    Read {
        by: &'static str,
        text: String,
    },
    GaveUp(ChannelError),
    Prepared,
    Committed,
    Aborted,
    Left(&'static str),
}

/// What is at the other end of the socket.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Worker,
    /// A client over tokio.
    Client,
    /// The command line.
    Cli,
    /// A client of the events socket, which only reads.
    Reader,
}

/// A message of the command socket, of which only one text matters here.
trait Carrier: Message + Default {
    fn new(text: String) -> Self;
    fn text(self) -> String;
}

impl Carrier for Request {
    fn new(text: String) -> Self {
        RequestType::SaveState(text).into()
    }

    fn text(self) -> String {
        match self.request_type {
            Some(RequestType::SaveState(text)) => text,
            other => panic!("nobody sent {other:?}"),
        }
    }
}

impl Carrier for WorkerRequest {
    fn new(id: String) -> Self {
        let content = RequestType::Status(Status {}).into();
        WorkerRequest { id, content }
    }

    fn text(self) -> String {
        self.id
    }
}

impl Carrier for Response {
    fn new(message: String) -> Self {
        Response {
            status: ResponseStatus::Processing.into(),
            message,
            content: None,
        }
    }

    fn text(self) -> String {
        self.message
    }
}

impl Carrier for WorkerResponse {
    fn new(message: String) -> Self {
        WorkerResponse {
            status: ResponseStatus::Ok.into(),
            message,
            ..WorkerResponse::default()
        }
    }

    fn text(self) -> String {
        self.message
    }
}

fn frame_len(message: &impl Message) -> usize {
    message.encoded_len() + delimiter_size()
}

/// The sizes of the two buffers of a channel.
#[derive(Clone, Copy, Debug)]
struct Sizes {
    /// The size that they are made with, and come back to.
    first: usize,
    /// Their ceiling.
    max: usize,
    /// The first size was asked above the ceiling, which caps it.
    is_capped: bool,
}

impl Sizes {
    fn draw(rng: &mut Rng) -> Sizes {
        let max = CEILING - rng.index(CEILING - 47).unwrap_or(0);
        let is_capped = rng.chance(1, 8);
        let first = 8 + rng.index(41).unwrap_or(0);
        Sizes {
            first: if is_capped { max } else { first },
            max,
            is_capped,
        }
    }

    fn channel<Tx, Rx>(self, socket: Socket) -> Channel<Tx, Rx, Socket>
    where
        Tx: Debug + Message + Default,
        Rx: Debug + Message + Default,
    {
        let asked = self.first + usize::from(self.is_capped);
        Channel::with_stream(socket, asked as u64, self.max as u64)
    }
}

/// What was sent one way and has not arrived.
#[derive(Default)]
struct Flow {
    owed: VecDeque<Frame>,
    /// How many messages were drawn.
    drawn: usize,
    /// The length of all the frames so far.
    bytes: u64,
}

#[derive(Debug)]
struct Frame {
    /// `None` when it holds no message.
    text: Option<String>,
    len: usize,
    /// Where it ends among the bytes sent this way.
    end: u64,
    /// A length over the ceiling of the receiver, which reads nothing behind it.
    is_last: bool,
}

impl Flow {
    /// The next message to send, whose frame has a length that matters to
    /// buffers of these sizes.
    fn draw<M: Carrier>(&mut self, rng: &mut Rng, sizes: Sizes, over: bool) -> M {
        let Sizes { first, max, .. } = sizes;
        let around = rng.index(5).unwrap_or(0);
        let len = match rng.weighted(&[4, 2, 2, 2]) {
            _ if over => max + 1 + around,
            Some(0) => 0,
            Some(1) => (first + around).min(max),
            Some(2) => max / 2 + around,
            _ => max - around,
        };
        let number = self.drawn;
        self.drawn += 1;
        let letter = ["a", "b", "c", "d", "e", "f", "g"][number % 7];
        let message = |padding| M::new(format!("{number} {}", letter.repeat(padding)));
        let padding = len.saturating_sub(frame_len(&message(0)));
        let mut drawn = message(padding);
        if padding > 0 && frame_len(&drawn) > len {
            // The length of a long text takes one byte more.
            drawn = message(padding - 1);
        }
        drawn
    }

    fn push(&mut self, text: Option<String>, len: usize) {
        self.bytes += len as u64;
        let end = self.bytes;
        self.owed.push_back(Frame {
            text,
            len,
            end,
            is_last: false,
        });
    }

    /// The next message, whatever comes before it, unless nothing is read behind
    /// that.
    fn next(&self) -> Option<&Frame> {
        let mut read = self.owed.iter().take_while(|frame| !frame.is_last);
        read.find(|frame| frame.text.is_some())
    }

    fn is_cut(&self) -> bool {
        self.owed.iter().any(|frame| frame.is_last)
    }

    /// Whether the receiver read all the messages that end within these bytes.
    fn is_read(&self, arrived: u64) -> bool {
        self.next().is_none_or(|frame| frame.end > arrived)
    }

    fn is_long(&self) -> bool {
        self.owed.len() >= OWED
    }

    fn ends_with(&self, text: &str) -> bool {
        self.owed
            .back()
            .is_some_and(|frame| frame.text.as_deref() == Some(text))
    }

    fn starts_with_noise(&self) -> bool {
        self.owed.front().is_some_and(|frame| frame.text.is_none())
    }

    fn read(&mut self, text: &str) {
        while self.starts_with_noise() {
            sometimes!(true, SKIPPED);
            let noise = self.owed.pop_front();
            assert!(
                noise.is_some_and(|frame| !frame.is_last),
                "{text:?} is read behind a length over the ceiling"
            );
        }
        let next = self.owed.pop_front().and_then(|frame| frame.text);
        assert_eq!(
            next.as_deref(),
            Some(text),
            "a message arrives in the place of the next one (left)"
        );
    }
}

/// One end of a channel, whatever its messages are.
#[derive(Debug, PartialEq)]
struct Look {
    readiness: Ready,
    interest: Ready,
    to_parse: usize,
    front_capacity: usize,
    to_send: usize,
    back_capacity: usize,
    /// The bytes to parse start with a frame that can be read, or refused.
    has_frame: bool,
    /// The free space of the buffers holds nothing but zeros.
    is_wiped: bool,
    unread: usize,
    written: u64,
    /// What holds of the socket, and what the poller has to say.
    state: Ready,
    event: Ready,
}

impl Look {
    fn at<Tx, Rx>(channel: &mut Channel<Tx, Rx, Socket>, sizes: Sizes) -> Look {
        let is_zero = |space: &mut [u8]| space.iter().all(|byte| *byte == 0);
        let is_wiped = is_zero(channel.front_buf.space()) && is_zero(channel.back_buf.space());
        let data = channel.front_buf.data();
        let has_frame = data.first_chunk().is_some_and(|delimiter| {
            let len = usize::from_le_bytes(*delimiter);
            len > sizes.max || len <= data.len()
        });
        Look {
            readiness: channel.readiness,
            interest: channel.interest,
            to_parse: data.len(),
            front_capacity: channel.front_buf.capacity(),
            to_send: channel.back_buf.available_data(),
            back_capacity: channel.back_buf.capacity(),
            has_frame,
            is_wiped,
            unread: channel.sock.unread(),
            written: channel.sock.written(),
            state: channel.sock.state(),
            event: channel.sock.event(),
        }
    }

    /// `blocked` counts the bytes that this end wrote in blocking mode, which
    /// leaves its buffer as large as it grew.
    fn check(&self, end: &str, sizes: Sizes, blocked: u64, incoming: &Flow) {
        sometimes!(self.to_parse > 0 && !self.has_frame, PIECES);
        sometimes!(self.to_send > 0 && !self.state.is_writable(), FULL);
        sometimes!(self.unread > sizes.max, BACKLOG);
        let Sizes { first, max, .. } = sizes;
        assert!(
            self.front_capacity <= max && self.back_capacity <= max,
            "a buffer of {end} is over its ceiling of {max}: {self:?}"
        );
        assert!(
            self.is_wiped,
            "a buffer of {end} keeps what left it: {self:?}"
        );
        assert!(
            self.to_send > 0 || self.back_capacity == first || self.written <= blocked,
            "{end} sent everything and its buffer stays larger than {first}: {self:?}"
        );
        // A message that is read leaves the buffer to its first size, unless
        // the next ones take a quarter of that. A frame that holds none does not.
        assert!(
            self.to_parse * 4 >= first
                || self.front_capacity == first
                || incoming.starts_with_noise(),
            "{end} read everything and its buffer stays larger than {first}: {self:?}"
        );
    }

    /// The end waits for an event, to read and to write what it still can.
    fn check_sleep(&self, end: &str, reads: bool, writes: bool) {
        if self.event != Ready::EMPTY || !(reads || writes) {
            return;
        }
        assert!(
            !self.state.is_hup(),
            "{end} sleeps and its peer is gone: {self:?}"
        );
        assert!(
            !reads || self.unread == 0,
            "{end} sleeps on bytes that it never read: {self:?}"
        );
        assert!(
            !reads || !self.has_frame,
            "{end} sleeps on a message that it holds: {self:?}"
        );
        assert!(
            !writes || !self.state.is_writable(),
            "{end} sleeps on bytes to send, and there is room: {self:?}"
        );
    }
}

enum Session {
    Worker(WorkerSession<Socket>),
    Client(ClientSession<Socket>),
    Events(EventSession<Socket>),
}

impl Session {
    fn sock(&self) -> &Socket {
        match self {
            Session::Worker(worker) => &worker.channel.sock,
            Session::Client(client) => &client.channel.sock,
            Session::Events(reader) => &reader.channel.sock,
        }
    }

    fn look(&mut self, sizes: Sizes) -> Look {
        match self {
            Session::Worker(worker) => Look::at(&mut worker.channel, sizes),
            Session::Client(client) => Look::at(&mut client.channel, sizes),
            Session::Events(reader) => Look::at(&mut reader.channel, sizes),
        }
    }

    fn wants_to_tick(&self) -> bool {
        match self {
            Session::Worker(worker) => wants_to_tick(&worker.channel),
            Session::Client(client) => client.wants_to_tick(),
            Session::Events(reader) => reader.wants_to_tick(),
        }
    }

    fn close(self) {
        if let Session::Worker(worker) = self {
            let closed = worker.close_descriptors();
            closed.expect("nobody else closes this descriptor");
        }
    }
}

/// A session in the hands of the next main process, before the current one
/// lets it go.
enum Upgrade {
    Worker(PausedWorkerSession<Socket>),
    Client(PausedClientSession<Socket>),
}

/// What the sessions ask of the system beside their socket.
struct System {
    /// Registering a [`Socket`] asks for a registry and leaves it alone.
    poll: mio::Poll,
    /// Never written to.
    scm: OwnedFd,
}

impl System {
    fn scm(&self) -> OwnedFd {
        self.scm.try_clone().expect("could not duplicate it")
    }
}

/// The main process, and what the two ends owe each other.
struct Main {
    system: Rc<System>,
    rng: Rng,
    sizes: Sizes,
    /// The bytes that it wrote before the worker started.
    blocked: u64,
    /// The events that it holds for a reader whose channel is full.
    queue_size: usize,
    session: Option<Session>,
    /// A client asked for an upgrade in this turn.
    is_asked: bool,
    upgrade: Option<Upgrade>,
    /// The upgrade asked for a turn without an event.
    tick: bool,
    /// The session may close although its peer is there.
    may_close: bool,
    /// The turns that it made for the blocking call under way.
    waits: usize,
    from_peer: Flow,
    to_peer: Flow,
    log: Vec<Event>,
}

/// The form that an upgrade gives to a snapshot.
fn through_json<T: Serialize + DeserializeOwned>(snapshot: &T) -> T {
    let json = serde_json::to_string(snapshot).expect("a snapshot serializes");
    serde_json::from_str(&json).expect("a snapshot reads back")
}

impl Main {
    fn new(system: &Rc<System>, sizes: Sizes, rng: &mut Rng) -> Main {
        Main {
            system: Rc::clone(system),
            rng: rng.fork(),
            sizes,
            blocked: 0,
            queue_size: 1 + rng.index(8).unwrap_or(0),
            session: None,
            is_asked: false,
            upgrade: None,
            tick: false,
            may_close: false,
            waits: 0,
            from_peer: Flow::default(),
            to_peer: Flow::default(),
            log: Vec::new(),
        }
    }

    fn send(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        // The loop of the main process stops for the length of an upgrade.
        if self.upgrade.is_some() || self.to_peer.is_long() || self.from_peer.is_long() {
            return;
        }
        let max = self.sizes.max;
        let over = self.rng.chance(1, 32);
        let (text, len, sent) = match session {
            Session::Worker(worker) => {
                let request: WorkerRequest = self.to_peer.draw(&mut self.rng, self.sizes, over);
                let len = frame_len(&request);
                let sent = worker.send(&request).is_ok();
                assert_eq!(sent, len <= max, "{len} bytes under a ceiling of {max}");
                (request.text(), len, sent)
            }
            Session::Client(client) => {
                let response: Response = self.to_peer.draw(&mut self.rng, self.sizes, over);
                let drawn = frame_len(&response);
                let is_over = drawn > max;
                let is_last = is_over && self.rng.chance(1, 2);
                let text = response.text();
                // What the client has to read of it, which may be nothing.
                let read: Option<Response> = if is_last {
                    let failure = format!(
                        "the response of {drawn} bytes exceeds the {max} bytes the command \
                         channel can carry (max_command_buffer_size)"
                    );
                    // The session counts the same answer, twice in a row, as one.
                    if self.to_peer.ends_with(&failure) {
                        return;
                    }
                    Some(Carrier::new(failure))
                } else {
                    (!is_over).then(|| Carrier::new(text.to_owned()))
                };
                let len = read.as_ref().map_or(0, frame_len);
                let unsent = self.to_peer.bytes - client.channel.sock.written();
                let unsent = usize::try_from(unsent).expect("a few messages") + len;
                if !is_over && unsent > 2 * max && !self.rng.chance(1, 8) {
                    // The hub does not know when to stop. The walk does, or few
                    // connections would last.
                    return;
                }
                if is_last {
                    client.finish_ok(text.to_owned());
                } else {
                    client.return_processing(text.to_owned());
                }
                let readiness = client.channel.readiness;
                let is_open = !readiness.is_error() && !readiness.is_hup();
                assert!(
                    !is_open || (len <= max && unsent <= 3 * max),
                    "{unsent} bytes wait for a client, {len} of them for the last answer"
                );
                sometimes!(client.has_deferred_responses(), DEFERRED);
                sometimes!(is_open && is_last, REPLACED);
                sometimes!(!is_open && len <= max && unsent > 2 * max, UNREAD);
                self.may_close |= len > max || unsent > 2 * max;
                match read {
                    Some(read) => (read.text(), len, is_open),
                    None => (text, drawn, false),
                }
            }
            Session::Events(reader) => {
                let response: Response = self.to_peer.draw(&mut self.rng, self.sizes, over);
                let len = frame_len(&response);
                let to_send = reader.channel.back_buf.available_data();
                let in_channel = reader.channel.sock.written() + to_send as u64;
                let behind = self
                    .to_peer
                    .owed
                    .iter()
                    .filter(|frame| frame.end > in_channel);
                let queue: Vec<usize> = behind.map(|frame| frame.len).collect();
                let has_room = queue.is_empty() && to_send + len <= max;
                let has_place =
                    queue.len() < self.queue_size && queue.iter().sum::<usize>() + len <= max;
                let dropped = reader.dropped();
                reader.publish(&response);
                let is_dropped = reader.dropped() > dropped;
                sometimes!(is_dropped, DROPPED);
                assert!(
                    !is_dropped || !(has_room || has_place),
                    "an event of {len} bytes is dropped behind {to_send} bytes and {queue:?}"
                );
                let readiness = reader.channel.readiness;
                let sent = !is_dropped && !readiness.is_error() && !readiness.is_hup();
                (response.text(), len, sent)
            }
        };
        let by = "main";
        if sent {
            self.to_peer.push(Some(text.to_owned()), len);
            self.log.push(Event::Sent { by, text, len });
        } else {
            self.log.push(Event::Refused { by, len });
        }
        if let Session::Worker(worker) = session
            && self.rng.chance(1, 8)
        {
            // No main process writes such a length. It goes between two orders:
            // the one before it is whole in the channel, and none is parked.
            let channel = &mut worker.channel;
            channel.back_buf.shift();
            let in_channel = channel.sock.written() + channel.back_buf.available_data() as u64;
            let has_room = channel.back_buf.available_space() >= delimiter_size();
            if has_room && in_channel == self.to_peer.bytes {
                let too_long = max + 1 + self.rng.index(5).unwrap_or(0);
                let noise: Vec<u8> = too_long.to_le_bytes().into();
                let written = channel.back_buf.write_all(&noise);
                written.expect("there is room");
                channel.interest.insert(Ready::WRITABLE);
                self.to_peer.push(None, noise.len());
                let frame = self.to_peer.owed.back_mut().expect("it was just pushed");
                frame.is_last = true;
                self.log.push(Event::Noise(noise));
            }
        }
    }

    fn turn(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        if self.upgrade.is_some() {
            return;
        }
        let before = session.look(self.sizes);
        let ticks = std::mem::take(&mut self.tick) || session.wants_to_tick();
        let event = session.sock().poll();
        if ticks {
            self.ready(Ready::EMPTY);
        }
        if event != Ready::EMPTY {
            self.ready(event);
        } else if ticks && let Some(session) = &mut self.session {
            assert!(
                !session.wants_to_tick() || session.look(self.sizes) != before,
                "the main process spins: a turn changes nothing and it asks for one more: {before:?}"
            );
        }
        if std::mem::take(&mut self.is_asked) {
            self.prepare_upgrade();
        }
    }

    fn ready(&mut self, event: Ready) {
        let mut read = Vec::new();
        let closes = match &mut self.session {
            None => return,
            Some(Session::Worker(worker)) => {
                worker.update_readiness(event);
                match worker.ready() {
                    WorkerResult::NothingToDo => false,
                    WorkerResult::NewResponses(responses) => {
                        read.extend(responses.into_iter().map(Carrier::text));
                        false
                    }
                    WorkerResult::CloseSession => true,
                }
            }
            Some(Session::Client(client)) => {
                client.update_readiness(event);
                match client.ready() {
                    ClientResult::NothingToDo => false,
                    ClientResult::NewRequest(request) => {
                        read.push(request.text());
                        false
                    }
                    ClientResult::CloseSession => true,
                }
            }
            Some(Session::Events(reader)) => {
                reader.update_readiness(event);
                let result = reader.ready();
                if reader.channel.sock.unread() == 0 {
                    // What a reader says is thrown away.
                    self.from_peer.owed.clear();
                }
                matches!(result, EventSessionResult::CloseSession)
            }
        };
        for text in read {
            self.from_peer.read(&text);
            self.log.push(Event::Read { by: "main", text });
            if matches!(self.session, Some(Session::Client(_))) {
                // Requests are answered, and an upgrade is one of them.
                match self.rng.index(16) {
                    Some(0) => self.is_asked = true,
                    Some(1..9) => self.send(),
                    _ => {}
                }
            }
        }
        if closes {
            self.close();
        }
    }

    fn close(&mut self) {
        let session = self.session.take().expect("it just asked for it");
        let sock = session.sock();
        let is_alone = sock.state().is_hup();
        let is_over = self.from_peer.next().is_some_and(|frame| {
            let delimiter = frame.end - (frame.len - delimiter_size()) as u64;
            frame.len > self.sizes.max && delimiter <= sock.arrived()
        });
        sometimes!(is_over, OVER);
        assert!(
            is_alone || is_over || self.may_close,
            "the main process closes a connection that works"
        );
        // A client that leaves takes its requests back, a worker answered.
        if matches!(session, Session::Worker(_)) && !self.may_close {
            assert!(
                self.from_peer.is_read(sock.arrived()),
                "the main process never read {:?}, from a worker that left",
                self.from_peer.next()
            );
        }
        self.log.push(Event::Left("main"));
        session.close();
    }

    fn leave(&mut self) {
        self.upgrade = None;
        if let Some(session) = self.session.take() {
            sometimes!(session.sock().unread() > 0, RESET);
            self.log.push(Event::Left("main"));
            session.close();
        }
    }

    fn prepare_upgrade(&mut self) {
        let Sizes { first, max, .. } = self.sizes;
        let registry = self.system.poll.registry();
        let upgrade = match &self.session {
            None => return,
            Some(Session::Worker(worker)) => {
                let snapshot = through_json(&worker.snapshot());
                let sock = worker.channel.sock.duplicate();
                let scm = self.system.scm();
                let paused = WorkerSession::restore_paused(sock, scm, snapshot, first, max);
                let mut paused = paused.expect("a worker session restores");
                paused.register(registry).expect("it registers");
                Upgrade::Worker(paused)
            }
            // The upgrade is refused until these are in the channel.
            Some(Session::Client(client)) if client.has_deferred_responses() => return,
            Some(Session::Client(client)) => {
                let snapshot = through_json(&client.snapshot());
                let sock = client.channel.sock.duplicate();
                let paused = ClientSession::restore_paused(sock, snapshot, first, max);
                let mut paused = paused.expect("a client session restores");
                paused.register(registry).expect("it registers");
                Upgrade::Client(paused)
            }
            // A reader connects again to the next main process.
            Some(Session::Events(_)) => return self.leave(),
        };
        self.log.push(Event::Prepared);
        self.upgrade = Some(upgrade);
        // The peer may do nothing before the outcome.
        if self.rng.chance(1, 2) {
            self.finish_upgrade();
        }
    }

    fn finish_upgrade(&mut self) {
        let Some(upgrade) = self.upgrade.take() else {
            return;
        };
        let old = self.session.as_mut().expect("it waits for the outcome");
        let look = old.look(self.sizes);
        if self.rng.chance(1, 4) {
            sometimes!(look.event != Ready::EMPTY, ABORTED);
            self.log.push(Event::Aborted);
            return;
        }
        sometimes!(look.to_parse > 0 && !look.has_frame, HANDED_OVER);
        let (new, tick) = match upgrade {
            Upgrade::Worker(paused) => {
                let tick = paused.requires_post_commit_tick();
                let worker = paused.resume().expect("a worker session resumes");
                (Session::Worker(worker), tick)
            }
            Upgrade::Client(paused) => {
                let tick = paused.requires_post_commit_tick();
                (Session::Client(paused.resume()), tick)
            }
        };
        self.tick = tick;
        self.log.push(Event::Committed);
        if let Some(old) = self.session.replace(new) {
            old.close();
        }
    }

    fn check(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        let look = session.look(self.sizes);
        look.check("main", self.sizes, self.blocked, &self.from_peer);
        let unsent = self.to_peer.bytes - look.written;
        let is_parked = unsent > self.sizes.max as u64;
        sometimes!(is_parked && matches!(session, Session::Worker(_)), PARKED);
        if self.upgrade.is_none() && !self.tick && !session.wants_to_tick() {
            look.check_sleep("main", true, look.to_send > 0);
        }
    }
}

impl Drop for Main {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.close();
        }
    }
}

/// A frame that holds no message: a length that none can have, or bytes that do
/// not decode.
fn draw_noise(rng: &mut Rng) -> Vec<u8> {
    let small = rng.index(8).unwrap_or(0);
    if rng.chance(1, 2) {
        return small.to_le_bytes().into();
    }
    let len = delimiter_size() + 1 + small;
    let mut noise: Vec<u8> = len.to_le_bytes().into();
    noise.resize(len, 0xFF);
    noise
}

fn queue_noise<Tx, Rx>(channel: &mut Channel<Tx, Rx, Socket>, noise: Vec<u8>, main: &mut Main) {
    if noise.len() <= channel.back_buf.available_space() {
        let written = channel.back_buf.write_all(&noise);
        written.expect("there is room");
        channel.interest.insert(Ready::WRITABLE);
        main.is_noise(noise);
    }
}

/// A worker that has not run yet. Its configuration is in the socket, and what
/// the hub sends comes behind it.
struct NewWorker {
    channel: Channel<WorkerResponse, Request, Socket>,
    sizes: Sizes,
    /// The socket was large enough for its configuration.
    is_configured: bool,
}

impl NewWorker {
    /// The main process writes the configuration in blocking mode
    /// (`fork_main_into_worker`, `crates/bin/src/worker.rs`).
    fn launch(
        main: &mut Main,
        kernel: Kernel,
        (here, there): (Socket, Socket),
        rng: &mut Rng,
    ) -> (Channel<WorkerRequest, WorkerResponse, Socket>, NewWorker) {
        let sizes = main.sizes;
        let mut channel: Channel<Request, WorkerResponse, Socket> = sizes.channel(here);
        let configuration: Request = main.to_peer.draw(rng, sizes, false);
        let len = frame_len(&configuration);
        let is_configured = len <= kernel.sizes[0];
        if is_configured {
            channel.blocking().expect("a socket");
            let sent = channel.write_message(&configuration);
            sent.expect("there is room for it");
            channel.nonblocking().expect("a socket");
            main.blocked = channel.sock.written();
            main.to_peer.push(Some(configuration.text()), len);
        }
        let worker = NewWorker {
            channel: sizes.channel(there),
            sizes,
            is_configured,
        };
        (channel.into(), worker)
    }

    /// `begin_worker_process` (`crates/bin/src/worker.rs`).
    fn start(mut self, main: &RefCell<Main>, rng: &mut Rng) -> Worker {
        let mut initial = 0;
        if self.is_configured {
            self.channel.blocking().expect("a socket");
            let configuration = self.channel.read_message().expect("it is in the socket");
            main.borrow_mut().to_peer.read(&configuration.text());
            self.channel.nonblocking().expect("a socket");
            initial = 1 + rng.index(3).unwrap_or(0);
        }
        let mut channel: Channel<WorkerResponse, WorkerRequest, Socket> = self.channel.into();
        channel.readiness.insert(Ready::READABLE);
        channel.sock.watch();
        if initial > 0 {
            channel.blocking().expect("a socket");
        }
        Worker {
            channel,
            sizes: self.sizes,
            queue: VecDeque::new(),
            initial,
            blocked: 0,
            is_polled: false,
        }
    }
}

/// A worker, whose event loop is `Server::run` (`crates/proto/src/server.rs`).
struct Worker {
    channel: Channel<WorkerResponse, WorkerRequest, Socket>,
    sizes: Sizes,
    /// What waits for room in the channel.
    queue: VecDeque<WorkerResponse>,
    /// The requests that it answers in blocking mode before its loop starts.
    initial: usize,
    /// The bytes that it wrote until then.
    blocked: u64,
    /// The poller reported the channel once.
    is_polled: bool,
}

impl Worker {
    fn read(&mut self, request: WorkerRequest, main: &RefCell<Main>) {
        let mut main = main.borrow_mut();
        let text = request.text();
        main.to_peer.read(&text);
        main.log.push(Event::Read { by: "worker", text });
    }

    fn answer(&mut self, main: &RefCell<Main>, rng: &mut Rng) -> WorkerResponse {
        let mut main = main.borrow_mut();
        // `Worker::send_queue` sends a failure in the place of an answer that
        // is over the ceiling.
        let response: WorkerResponse = main.from_peer.draw(rng, self.sizes, false);
        let (by, text, len) = ("worker", response.message.to_owned(), frame_len(&response));
        main.from_peer.push(Some(text.to_owned()), len);
        main.log.push(Event::Sent { by, text, len });
        response
    }

    /// What it has to say beside the answers, an event for instance.
    fn send(&mut self, noise: Option<Vec<u8>>, main: &RefCell<Main>, rng: &mut Rng) -> bool {
        if self.initial > 0 {
            return true;
        }
        match noise {
            // The queue holds messages only.
            Some(_) if !self.queue.is_empty() => {}
            Some(noise) => queue_noise(&mut self.channel, noise, &mut main.borrow_mut()),
            None => {
                let answer = self.answer(main, rng);
                self.queue.push_back(answer);
            }
        }
        true
    }

    /// `Worker::await_initial_status`.
    fn answer_initial(&mut self, main: &RefCell<Main>, rng: &mut Rng) -> bool {
        let is_idle = {
            let main = main.borrow();
            let to_peer = &main.to_peer;
            main.session.is_some() && to_peer.next().is_none() && !to_peer.is_cut()
        };
        if is_idle {
            return true;
        }
        let Ok(request) = self.channel.read_message() else {
            return false;
        };
        self.read(request, main);
        let answer = self.answer(main, rng);
        if self.channel.write_message(&answer).is_err() {
            return false;
        }
        self.initial -= 1;
        if self.initial == 0 {
            sometimes!(self.look().has_frame, EARLY);
            self.channel.nonblocking().expect("any socket can be");
            self.blocked = self.channel.sock.written();
        }
        true
    }

    fn turn(&mut self, main: &RefCell<Main>, rng: &mut Rng) -> bool {
        if self.initial > 0 {
            return self.answer_initial(main, rng);
        }
        self.send_queue();
        let event = self.channel.sock.poll();
        if event.is_error() || event.is_hup() {
            return false;
        }
        if event == Ready::EMPTY {
            return true;
        }
        self.is_polled = true;
        self.channel.handle_events(event);
        for _ in 0..PATIENCE {
            self.wait_for_room();
            if self.channel.readiness() == Ready::EMPTY {
                return true;
            }
            if self.read_requests(main, rng) {
                return false;
            }
            self.wait_for_room();
            self.send_queue();
        }
        panic!("the worker never polls again");
    }

    fn wait_for_room(&mut self) {
        if !self.queue.is_empty() {
            self.channel.interest.insert(Ready::WRITABLE);
        }
    }

    /// `Worker::read_channel_messages_and_notify`.
    fn read_requests(&mut self, main: &RefCell<Main>, rng: &mut Rng) -> bool {
        if !self.channel.readiness().is_readable() {
            return false;
        }
        let _ = self.channel.readable();
        for _ in 0..PATIENCE {
            let unread = self.channel.front_buf.available_data();
            match self.channel.read_message() {
                Ok(request) => {
                    self.read(request, main);
                    let answer = self.answer(main, rng);
                    self.queue.push_back(answer);
                }
                Err(ChannelError::MessageTooLarge { .. }) => {
                    let has_answers = !self.queue.is_empty();
                    self.send_queue();
                    self.check_last_words(&main.borrow().to_peer, has_answers);
                    return true;
                }
                Err(_) if self.channel.readiness().is_readable() => {
                    let _ = self.channel.readable();
                }
                Err(_) if self.channel.front_buf.available_data() == unread => return false,
                Err(_) => {}
            }
        }
        panic!("the worker never stops reading");
    }

    /// It leaves on a length over the ceiling. What it read before that was
    /// checked one by one.
    fn check_last_words(&mut self, orders: &Flow, has_answers: bool) {
        assert!(
            orders.is_cut() && orders.next().is_none(),
            "the worker leaves and never read {:?}",
            orders.next()
        );
        let waits = !self.queue.is_empty() || self.channel.back_buf.available_data() > 0;
        assert!(
            !waits || !self.channel.sock.state().is_writable(),
            "the worker leaves with answers to send, and there is room"
        );
        sometimes!(has_answers, STOPPED);
    }

    /// `Worker::send_queue`.
    fn send_queue(&mut self) {
        if !self.channel.readiness.is_writable() {
            return;
        }
        for _ in 0..PATIENCE {
            if let Some(response) = self.queue.pop_front()
                && self.channel.write_message(&response).is_err()
            {
                self.queue.push_front(response);
            }
            if self.channel.back_buf.available_data() > 0 {
                let _ = self.channel.writable();
            }
            let is_done = self.channel.back_buf.available_data() == 0 && self.queue.is_empty();
            if is_done || !self.channel.readiness.is_writable() {
                return;
            }
        }
        panic!("the worker never stops writing");
    }

    /// Answer a `HardStop`, whatever still waits.
    fn stop(&mut self, main: &RefCell<Main>, rng: &mut Rng) {
        {
            let flow = &mut main.borrow_mut().from_peer;
            for _ in 0..self.queue.len() {
                let frame = flow.owed.pop_back().expect("it owes its queue");
                flow.bytes -= frame.len as u64;
            }
        }
        let answer = self.answer(main, rng);
        if self.channel.write_message(&answer).is_ok() {
            let _ = self.channel.run();
        }
    }

    fn look(&mut self) -> Look {
        Look::at(&mut self.channel, self.sizes)
    }
}

/// What the two kinds of client share.
impl Main {
    fn draw_request(&mut self, rng: &mut Rng, sizes: Sizes) -> Request {
        let over = rng.chance(1, 32);
        self.from_peer.draw(rng, sizes, over)
    }

    fn is_sent_by_client(&mut self, request: Request, sent: bool, sizes: Sizes) {
        let (by, len, max) = ("client", frame_len(&request), sizes.max);
        assert_eq!(sent, len <= max, "{len} bytes under a ceiling of {max}");
        if sent {
            let text = request.text();
            self.from_peer.push(Some(text.to_owned()), len);
            self.log.push(Event::Sent { by, text, len });
        } else {
            self.log.push(Event::Refused { by, len });
        }
    }

    fn is_noise(&mut self, noise: Vec<u8>) {
        self.from_peer.push(None, noise.len());
        self.log.push(Event::Noise(noise));
    }

    fn is_read_by_client(&mut self, response: Response) {
        let text = response.text();
        self.to_peer.read(&text);
        self.log.push(Event::Read { by: "client", text });
    }

    /// A client gives up for a good reason.
    fn check_give_up(&self, error: &ChannelError, sock: &Socket, sizes: Sizes) {
        let is_over = self
            .to_peer
            .next()
            .is_some_and(|frame| frame.len > sizes.max);
        let is_right = match error {
            ChannelError::MessageTooLarge { .. } => is_over,
            ChannelError::NoByteToRead | ChannelError::Read(_) | ChannelError::Write(_) => {
                sock.state().is_hup()
            }
            _ => false,
        };
        assert!(is_right, "the client gives up: {error}");
    }
}

/// A client over tokio, whose calls are those of `Connection`
/// (`crates/client/src/channel.rs`).
struct Client {
    channel: Channel<Request, Response, Socket>,
    sizes: Sizes,
    /// What tokio saw of the socket, and was not told to forget.
    seen: Ready,
    /// What the call under way waits for.
    awaited: Ready,
}

impl Client {
    fn connect(socket: Socket, sizes: Sizes) -> Client {
        socket.watch();
        Client {
            channel: sizes.channel(socket),
            sizes,
            seen: Ready::EMPTY,
            awaited: Ready::EMPTY,
        }
    }

    /// `AsyncFd::ready_mut`.
    fn is_ready(&mut self, awaited: Ready) -> bool {
        self.seen.insert(self.channel.sock.poll());
        let is_ready = (self.seen & (awaited | Ready::HUP)) != Ready::EMPTY;
        self.awaited = if is_ready { Ready::EMPTY } else { awaited };
        is_ready
    }

    /// The end of `Connection::write_message`. `None` when it waits.
    fn flush(&mut self) -> Option<Result<(), ChannelError>> {
        while self.channel.back_buf.available_data() > 0 {
            if !self.is_ready(Ready::WRITABLE) {
                return None;
            }
            self.channel.handle_events(Ready::WRITABLE);
            if let Err(error) = self.channel.writable() {
                return Some(Err(error));
            }
            if self.channel.back_buf.available_data() > 0 {
                self.seen.remove(Ready::WRITABLE);
            }
        }
        Some(Ok(()))
    }

    /// `Connection::read_message`. `None` when it waits.
    fn read(&mut self) -> Option<Result<Response, ChannelError>> {
        loop {
            match self.channel.read_message() {
                Err(ChannelError::NothingRead) => {}
                result => return Some(result),
            }
            if !self.is_ready(Ready::READABLE) {
                return None;
            }
            self.channel.handle_events(Ready::READABLE);
            let result = self.channel.readable();
            if !self.channel.readiness.is_readable() {
                self.seen.remove(Ready::READABLE);
            }
            match result {
                Ok(_) => {}
                Err(ChannelError::NoByteToRead) => {
                    return Some(match self.channel.read_message() {
                        Err(ChannelError::NothingRead) => Err(ChannelError::NoByteToRead),
                        result => result,
                    });
                }
                Err(error) => return Some(Err(error)),
            }
        }
    }

    fn turn(&mut self, main: &mut Main) -> bool {
        let result = match self.flush() {
            None => return true,
            Some(Err(error)) => Err(error),
            Some(Ok(())) => match self.read() {
                None => return true,
                Some(result) => result,
            },
        };
        match result {
            Ok(response) => {
                main.is_read_by_client(response);
                true
            }
            Err(error) => self.give_up(error, main),
        }
    }

    /// A call of `Connection::write_message`, unless the last one still waits.
    fn send(&mut self, noise: Option<Vec<u8>>, main: &mut Main, rng: &mut Rng) -> bool {
        match (self.flush(), noise) {
            (None, _) => return true,
            (Some(Err(error)), _) => return self.give_up(error, main),
            (Some(Ok(())), Some(noise)) => queue_noise(&mut self.channel, noise, main),
            (Some(Ok(())), None) => {
                let request = main.draw_request(rng, self.sizes);
                let sent = self.channel.write_message(&request).is_ok();
                main.is_sent_by_client(request, sent, self.sizes);
            }
        }
        match self.flush() {
            Some(Err(error)) => self.give_up(error, main),
            _ => true,
        }
    }

    fn give_up(&self, error: ChannelError, main: &mut Main) -> bool {
        main.check_give_up(&error, &self.channel.sock, self.sizes);
        assert!(
            !matches!(error, ChannelError::NoByteToRead)
                || main.to_peer.is_read(self.channel.sock.arrived()),
            "the client never read {:?}, from a main process that left",
            main.to_peer.next()
        );
        main.log.push(Event::GaveUp(error));
        false
    }
}

/// The command line, whose calls block.
struct Cli {
    channel: Channel<Request, Response, Socket>,
    sizes: Sizes,
}

impl Cli {
    fn connect(socket: Socket, sizes: Sizes) -> Cli {
        let mut channel: Channel<Request, Response, Socket> = sizes.channel(socket);
        channel.blocking().expect("a socket");
        Cli { channel, sizes }
    }

    fn send(&mut self, noise: Option<Vec<u8>>, main: &RefCell<Main>, rng: &mut Rng) -> bool {
        if let Some(noise) = noise {
            main.borrow_mut().is_noise(noise.to_owned());
            return self.channel.sock.write_all(&noise).is_ok();
        }
        let request = main.borrow_mut().draw_request(rng, self.sizes);
        let sent = frame_len(&request) <= self.sizes.max;
        main.borrow_mut()
            .is_sent_by_client(request.clone(), sent, self.sizes);
        match self.channel.write_message(&request) {
            Ok(()) => {
                assert!(sent, "a request over the ceiling leaves");
                assert_eq!(self.channel.back_buf.available_data(), 0, "sent means sent");
                true
            }
            Err(ChannelError::MessageTooLarge { .. }) if !sent => true,
            Err(error) => {
                main.borrow()
                    .check_give_up(&error, &self.channel.sock, self.sizes);
                main.borrow_mut().log.push(Event::GaveUp(error));
                false
            }
        }
    }

    fn turn(&mut self, main: &RefCell<Main>, rng: &mut Rng) -> bool {
        let is_owed = main.borrow().to_peer.next().is_some();
        let timeout = if is_owed && rng.chance(1, 2) {
            None
        } else {
            let choices = [0, 50, 100, 1_000];
            let millis = rng.pick(&choices).expect("not empty");
            Some(Duration::from_millis(*millis))
        };
        let start = self.channel.sock.now();
        let result = self.channel.read_message_blocking_timeout(timeout);
        let waited = self.channel.sock.now() - start;
        let look = self.look();
        let main = &mut *main.borrow_mut();
        match result {
            Ok(response) => main.is_read_by_client(response),
            Err(ChannelError::TimeoutReached(limit)) => {
                sometimes!(true, EXPIRED);
                assert_eq!(Some(limit), timeout);
                let slice = Duration::from_millis(100);
                assert!(
                    waited >= limit && waited < limit + slice,
                    "waited {waited:?} for a limit of {limit:?}"
                );
                assert!(
                    limit.is_zero() || (look.unread == 0 && !look.has_frame),
                    "the read gives up beside a message: {look:?}"
                );
            }
            Err(error) => {
                main.check_give_up(&error, &self.channel.sock, self.sizes);
                let is_over = matches!(error, ChannelError::MessageTooLarge { .. });
                assert!(
                    is_over || main.to_peer.is_read(self.channel.sock.arrived()),
                    "the client never read {:?}, from a main process that left",
                    main.to_peer.next()
                );
                main.log.push(Event::GaveUp(error));
                return false;
            }
        }
        true
    }

    fn look(&mut self) -> Look {
        Look::at(&mut self.channel, self.sizes)
    }
}

enum Peer {
    NewWorker(NewWorker),
    Worker(Worker),
    Client(Client),
    Cli(Cli),
}

impl Peer {
    fn sock(&self) -> &Socket {
        match self {
            Peer::NewWorker(worker) => &worker.channel.sock,
            Peer::Worker(worker) => &worker.channel.sock,
            Peer::Client(client) => &client.channel.sock,
            Peer::Cli(cli) => &cli.channel.sock,
        }
    }

    fn check(&mut self, main: &Main) {
        let flow = &main.to_peer;
        match self {
            Peer::NewWorker(_) => {}
            Peer::Worker(worker) => {
                let look = worker.look();
                let runs = worker.initial == 0;
                let blocked = if runs { worker.blocked } else { u64::MAX };
                look.check("worker", worker.sizes, blocked, flow);
                // It tries again by itself as long as it believes in the room.
                let holds = look.to_send > 0 || !worker.queue.is_empty();
                let waits = holds && !look.readiness.is_writable();
                look.check_sleep("worker", runs && worker.is_polled, runs && waits);
            }
            Peer::Client(client) => {
                let look = Look::at(&mut client.channel, client.sizes);
                look.check("client", client.sizes, 0, flow);
                let (reads, writes) = (client.awaited.is_readable(), client.awaited.is_writable());
                look.check_sleep("client", reads, writes);
            }
            Peer::Cli(cli) => cli.look().check("client", cli.sizes, u64::MAX, flow),
        }
    }
}

struct Connection {
    kind: Kind,
    /// An end that is busy elsewhere takes one turn out of this many.
    main_pace: u64,
    peer_pace: u64,
    /// How many frames of the peer hold no message, out of four.
    noise: u64,
    main: Rc<RefCell<Main>>,
    /// `None` once it left.
    peer: Option<Peer>,
}

impl Connection {
    fn open(system: &Rc<System>, rng: &mut Rng) -> Connection {
        let kind = match rng.weighted(&[4, 3, 2, 2]) {
            Some(0) => Kind::Worker,
            Some(1) => Kind::Client,
            Some(2) => Kind::Cli,
            _ => Kind::Reader,
        };
        let choices = [1, 2, 7, 16, 64, 200, 1_024, 65_536];
        let mut size = || *rng.pick(&choices).expect("not empty");
        let kernel = Kernel {
            sizes: [size(), size()],
            cuts: rng.chance(1, 2),
            only_changes: rng.chance(1, 4),
        };
        let sizes = Sizes::draw(rng);
        // A client has its own configuration, a worker that of the main process.
        let peer_sizes = match kind {
            Kind::Worker => sizes,
            _ => Sizes::draw(rng),
        };
        let (here, there) = Socket::pair(kernel, rng.fork());
        let mut main = Main::new(system, sizes, rng);
        main.log.push(Event::Connected {
            kind,
            kernel,
            main: sizes,
            peer: peer_sizes,
        });
        let (cred, path) = (PeerCred::default(), Arc::from("/run/sozu/sock"));
        let (session, peer) = match kind {
            Kind::Worker => {
                let (channel, worker) = NewWorker::launch(&mut main, kernel, (here, there), rng);
                let scm = ScmSocket::new(system.scm().into_raw_fd()).expect("a socket");
                let session = WorkerSession::new(channel, 0, 1, Token(1), scm);
                (Session::Worker(session), Peer::NewWorker(worker))
            }
            Kind::Client | Kind::Cli => {
                let channel = sizes.channel(here);
                let session = ClientSession::new(channel, 0, Token(1), cred, None, None, path);
                let peer = if kind == Kind::Client {
                    Peer::Client(Client::connect(there, peer_sizes))
                } else {
                    Peer::Cli(Cli::connect(there, peer_sizes))
                };
                (Session::Client(session), peer)
            }
            Kind::Reader => {
                let (channel, size) = (sizes.channel(here), main.queue_size);
                let session = EventSession::new(channel, 0, Token(1), cred, None, None, path, size);
                let peer = Client::connect(there, peer_sizes);
                (Session::Events(session), Peer::Client(peer))
            }
        };
        session.sock().watch();
        main.session = Some(session);
        let main = Rc::new(RefCell::new(main));
        let others = Rc::downgrade(&main);
        peer.sock().while_blocked(Rc::new(move || {
            if let Some(main) = others.upgrade() {
                let mut main = main.borrow_mut();
                main.waits += 1;
                assert!(main.waits < PATIENCE, "a blocking call never ends");
                main.finish_upgrade();
                main.turn();
            }
        }));
        let paces = [1, 1, 4, 16];
        Connection {
            kind,
            main_pace: *rng.pick(&paces).expect("not empty"),
            peer_pace: *rng.pick(&paces).expect("not empty"),
            noise: match kind {
                _ if rng.chance(1, 2) => 0,
                // It has nothing to say, and may write all the same.
                Kind::Reader => 4,
                _ => 1,
            },
            main,
            peer: Some(peer),
        }
    }

    fn play(&mut self, action: Action, is_settling: bool, rng: &mut Rng) {
        let pace = match action {
            Action::MainTurn => self.main_pace,
            Action::PeerTurn => self.peer_pace,
            _ => 1,
        };
        if !is_settling && !rng.chance(1, pace) {
            return;
        }
        let main = &*self.main;
        main.borrow_mut().waits = 0;
        if action == Action::PeerTurn && matches!(self.peer, Some(Peer::NewWorker(_))) {
            let Some(Peer::NewWorker(worker)) = self.peer.take() else {
                unreachable!("it is a new worker");
            };
            self.peer = Some(Peer::Worker(worker.start(main, rng)));
            return;
        }
        let stays = match (action, &mut self.peer) {
            (Action::MainSends, _) => {
                for _ in 0..=rng.index(8).unwrap_or(0) {
                    main.borrow_mut().send();
                }
                true
            }
            (Action::MainTurn, _) => {
                main.borrow_mut().turn();
                true
            }
            (Action::Upgrade, _) => {
                let mut main = main.borrow_mut();
                if main.upgrade.is_some() {
                    main.finish_upgrade();
                } else if !is_settling {
                    main.prepare_upgrade();
                }
                true
            }
            (Action::MainWriteFails, _) => {
                let mut main = main.borrow_mut();
                if let Some(session) = &main.session {
                    session.sock().fail_next_write();
                    main.may_close = true;
                }
                true
            }
            (Action::MainLeaves, _) => {
                main.borrow_mut().leave();
                true
            }
            (_, None) => true,
            (Action::PeerLeaves, Some(Peer::NewWorker(_))) => false,
            (_, Some(Peer::NewWorker(_))) => true,
            (Action::PeerSends, Some(_)) if self.kind == Kind::Reader && self.noise == 0 => true,
            (Action::PeerSends, Some(peer)) => (0..=rng.index(8).unwrap_or(0)).all(|_| {
                if main.borrow().from_peer.is_long() {
                    return true;
                }
                let noise = rng.chance(self.noise, 4).then(|| draw_noise(rng));
                match peer {
                    Peer::NewWorker(_) => true,
                    Peer::Worker(worker) => worker.send(noise, main, rng),
                    Peer::Client(client) => client.send(noise, &mut main.borrow_mut(), rng),
                    Peer::Cli(cli) => cli.send(noise, main, rng),
                }
            }),
            (Action::PeerTurn, Some(Peer::Worker(worker))) => worker.turn(main, rng),
            (Action::PeerTurn, Some(Peer::Client(client))) => client.turn(&mut main.borrow_mut()),
            (Action::PeerTurn, Some(Peer::Cli(cli))) => cli.turn(main, rng),
            (Action::PeerLeaves, Some(peer)) => {
                if let Peer::Worker(worker) = peer
                    && worker.initial == 0
                    && rng.chance(1, 2)
                {
                    worker.stop(main, rng);
                }
                false
            }
        };
        if !stays && let Some(peer) = self.peer.take() {
            let mut main = main.borrow_mut();
            let unread = main.session.as_ref().map_or(0, |main| main.sock().unread());
            sometimes!(unread > 0 && self.kind == Kind::Worker, LAST_WORDS);
            sometimes!(peer.sock().unread() > 0, RESET);
            main.log.push(Event::Left("peer"));
        }
    }

    fn is_over(&self) -> bool {
        self.peer.is_none() && self.main.borrow().session.is_none()
    }
}

struct CommandChannel {
    system: Rc<System>,
    connection: Option<Connection>,
}

impl Model for CommandChannel {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(_cx: &mut Cx<'_, Self>) -> Self {
        let (scm, _) = UnixStream::pair().expect("could not make a pair of sockets");
        let system = System {
            poll: mio::Poll::new().expect("could not make a poller"),
            scm: scm.into(),
        };
        CommandChannel {
            system: Rc::new(system),
            connection: None,
        }
    }

    fn actions() -> &'static [Action] {
        &[
            Action::MainSends,
            Action::MainTurn,
            Action::Upgrade,
            Action::MainWriteFails,
            Action::MainLeaves,
            Action::PeerSends,
            Action::PeerTurn,
            Action::PeerLeaves,
        ]
    }

    fn weight(action: Action, phase: Phase) -> u32 {
        match (action, phase) {
            (Action::MainTurn | Action::PeerTurn, _) => 20,
            (Action::Upgrade, _) => 8,
            // Nothing new in the tail: what is owed must arrive in it.
            (_, Phase::Quiet | Phase::Settle) => 0,
            (Action::MainSends | Action::PeerSends, _) => 20,
            (Action::MainWriteFails | Action::MainLeaves | Action::PeerLeaves, _) => 1,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        let is_settling = cx.phase() == Phase::Settle;
        if self.connection.is_none() && is_settling {
            return;
        }
        let connection = self
            .connection
            .get_or_insert_with(|| Connection::open(&self.system, cx.rng()));
        let played = catch_unwind(AssertUnwindSafe(|| {
            connection.play(action, is_settling, cx.rng());
        }));
        for event in std::mem::take(&mut connection.main.borrow_mut().log) {
            cx.record(event);
        }
        if let Err(panic) = played {
            resume_unwind(panic);
        }
        if connection.is_over() {
            self.connection = None;
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    fn check(&mut self) {
        if let Some(connection) = &mut self.connection {
            let mut main = connection.main.borrow_mut();
            main.check();
            if let Some(peer) = &mut connection.peer {
                peer.check(&main);
            }
        }
    }

    fn converged(&self) -> Result<(), String> {
        let Some(connection) = &self.connection else {
            return Ok(());
        };
        let main = connection.main.borrow();
        let is_whole = main.session.is_some() && connection.peer.is_some();
        let (to_peer, from_peer) = (main.to_peer.next(), main.from_peer.next());
        if is_whole && main.upgrade.is_none() && to_peer.is_none() && from_peer.is_none() {
            return Ok(());
        }
        Err(format!(
            "main is {}, its peer is {}, {to_peer:?} and {from_peer:?} did not arrive",
            if main.session.is_some() {
                "there"
            } else {
                "gone"
            },
            if connection.peer.is_some() {
                "there"
            } else {
                "gone"
            },
        ))
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            PIECES,
            FULL,
            BACKLOG,
            PARKED,
            DEFERRED,
            UNREAD,
            OVER,
            SKIPPED,
            STOPPED,
            DROPPED,
            LAST_WORDS,
            RESET,
            EARLY,
            EXPIRED,
            HANDED_OVER,
            ABORTED,
        ]
    }
}

fn walk() -> Walk<CommandChannel> {
    // The channel reports every message that it refuses. `RUST_LOG` brings that
    // back.
    setup_default_logging(false, "off", "SIM").expect("could not silence the logger");
    // No message and nothing to crash: every step is one of the actions. The
    // smallest socket lets one byte through in a round, and there may be as many
    // requests as `OWED`, then their answers behind as many others.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        .settle_rounds((3 * OWED * CEILING) as u64)
}

#[test]
fn command_channel_walk_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn command_channel_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
