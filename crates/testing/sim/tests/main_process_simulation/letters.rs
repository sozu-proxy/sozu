//! Who writes to the workers over UDP, and the servers that answer.
//!
//! A letter is one datagram. It has a number, and a server answers it once, with this number and
//! its own address, or not at all. A worker keeps a flow for each writer: an address of its own,
//! from which it speaks to one server on behalf of this writer.
//!
//! What a worker reads in a turn goes on in this turn, once and to where it has to, and nothing
//! else leaves ([`Post::is_served`]). What nobody reads waits at the socket, for whoever has it,
//! and is only lost with the last of them. The network itself loses nothing: `udp_with_losses`
//! (`crates/testing/differential`) is about that.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    net::SocketAddr,
    rc::Rc,
    time::{Duration, Instant},
};

use moonpool_walk::{Rng, sometimes};
use sozu_command_lib::{response::UdpFrontend, state::ConfigState};
use sozu_proto::udp::UdpNetwork;
use sozu_runtime_moonpool::net::{Arrival, Datagram, SimNetwork, SimUdp};

use crate::{
    ANSWERED_BY_ANOTHER, IN_TWO_WORKERS, NOBODY_SPEAKS, READ_BY_HEIR,
    files::LETTERS,
    machine::Event,
    metrics::Figures,
    traffic::SLOWNESS,
    visitor::{Loss, servers_of},
};

/// Where the letters come. The listener has no port in the configuration ([`LETTERS`]), and here
/// all its sockets have the same one.
pub const MAILBOX: SocketAddr = SocketAddr::new(LETTERS.ip(), 53);
/// How many people write, each from an address of their own.
const WRITERS: u64 = 4;
/// How many letters may come at once: more than a worker reads in one go.
pub const HEAP: u64 = 70;
/// How many letters wait for a worker at most. One that does nothing more never reads its own.
const UNREAD: usize = 2 * HEAP as usize;
/// How many answers wait on a flow at most: the worker reads all of them in one go.
const ANSWERS: usize = 32;
/// What a letter says of its server: it answers at once, takes its time, or has nothing to say.
const PACES: [&str; 3] = ["fast", "slow", "mute"];
/// A timer is late by two ticks at most.
const LATE: Duration = Duration::from_millis(200);

/// What a worker keeps for a writer.
#[derive(Debug)]
struct Flow {
    /// The address that it speaks to the server from.
    from: SocketAddr,
    server: SocketAddr,
    /// How long it lasts once the writer says nothing more, and once the server does. The
    /// listener said so when it began.
    patience: [Duration; 2],
    /// When it is over, if nobody says anything.
    until: Instant,
    /// The letters that the server has yet to answer, and since when.
    asked: Vec<(String, Instant)>,
    /// How many answers the worker has yet to read.
    due: usize,
}

/// Those who write, and what the workers do with it.
pub struct Post {
    /// How many letters there were.
    letters: usize,
    /// Those that nobody has read, each with the last process that had been launched when it
    /// came.
    unread: BTreeMap<usize, u32>,
    /// What each worker read since its last turn ended, in order.
    read: BTreeMap<u32, Vec<Datagram>>,
    /// The workers that read a letter in what they did last.
    readers: BTreeSet<u32>,
    /// What each worker keeps for each writer.
    flows: BTreeMap<(u32, SocketAddr), Flow>,
    /// The writers whose answer went with the flow of a worker, and who had none since.
    unanswered: BTreeMap<SocketAddr, u32>,
    log: Rc<RefCell<Vec<Event>>>,
}

/// The number that a letter or an answer begins with.
fn number_of(payload: &[u8]) -> usize {
    let text = std::str::from_utf8(payload).expect("a letter");
    let (number, _) = text.split_once(' ').expect("a number, then a word");
    number.parse().expect("a number")
}

/// One of those who write.
pub fn draw_writer(rng: &mut Rng) -> SocketAddr {
    SocketAddr::from(([198, 51, 100, 2], 4_000 + rng.below(WRITERS) as u16))
}

/// The rule: the servers that a worker whose configuration is `state` may bring the letters of
/// somebody new to.
fn servers_at(state: &ConfigState) -> BTreeSet<SocketAddr> {
    let is_its = |fronts: &Vec<UdpFrontend>| fronts.iter().any(|front| front.address == LETTERS);
    // There is one at most.
    let mut clusters = state.udp_fronts.iter();
    let cluster = clusters.find(|(_, fronts)| is_its(fronts));
    let servers = cluster.map(|(name, _)| servers_of(state, name, &BTreeSet::new()));
    servers.unwrap_or_default()
}

/// How long a flow lasts that begins with the configuration `state`: see [`Flow::patience`].
fn patience_of(state: &ConfigState) -> [Duration; 2] {
    let mut listeners = state.udp_listeners.values();
    let listener = listeners.find(|listener| listener.address == LETTERS.into());
    let listener = listener.expect("the listener where the letter came");
    [listener.front_timeout, listener.back_timeout]
        .map(|seconds| Duration::from_secs(seconds.into()))
}

/// A worker at the end of a turn.
pub struct Turn<'a> {
    pub worker: u32,
    pub network: &'a SimNetwork,
    pub state: &'a ConfigState,
    pub now: Instant,
    /// The worker knows all that was sent to it by then.
    pub heard_until: Instant,
}

impl Post {
    pub fn new(log: &Rc<RefCell<Vec<Event>>>) -> Post {
        Post {
            letters: 0,
            unread: BTreeMap::new(),
            read: BTreeMap::new(),
            readers: BTreeSet::new(),
            flows: BTreeMap::new(),
            unanswered: BTreeMap::new(),
            log: Rc::clone(log),
        }
    }

    /// This `writer` writes from `outside`. Returns whether there is a socket. `last_launch` is
    /// the number of the last process that was launched.
    pub fn is_written_to(
        &mut self,
        outside: &SimNetwork,
        writer: SocketAddr,
        last_launch: u32,
        rng: &mut Rng,
    ) -> bool {
        if self.unread.len() >= UNREAD {
            return true;
        }
        let letter = self.letters;
        let pace = rng.pick(&PACES).expect("not empty");
        let arrival = outside.bring(Datagram {
            from: writer,
            to: MAILBOX,
            payload: format!("{letter} {pace}").into_bytes(),
        });
        if arrival == Arrival::Refused {
            return false;
        }
        assert_eq!(arrival, Arrival::Queued, "the queue has room for all");
        self.letters += 1;
        self.unread.insert(letter, last_launch);
        self.log.borrow_mut().push(Event::Wrote { letter, writer });
        true
    }

    /// The process `worker` starts something else.
    pub fn starts(&mut self, worker: u32) {
        self.readers.remove(&worker);
    }

    /// Whether the process `worker` read a letter since then.
    pub fn has_read(&self, worker: u32) -> bool {
        self.readers.contains(&worker)
    }

    /// The process `worker` read `datagram`, a letter or an answer.
    pub fn is_read(&mut self, worker: u32, datagram: Datagram) {
        if datagram.to == MAILBOX {
            let letter = number_of(&datagram.payload);
            let last_launch = self.unread.remove(&letter);
            let last_launch = last_launch.expect("nobody reads a letter twice");
            sometimes!(worker > last_launch, READ_BY_HEIR);
            self.readers.insert(worker);
        }
        self.read.entry(worker).or_default().push(datagram);
    }

    /// The process `worker` is told to leave, or to close its listener. Its flows are over at
    /// once, and nobody has the answers that were to come.
    pub fn is_told_to_end(&mut self, worker: u32, counted: &mut Figures) {
        let theirs = |(process, _): &(u32, SocketAddr), _: &mut Flow| *process == worker;
        for ((_, writer), flow) in self.flows.extract_if(.., theirs) {
            counted.ends_a_flow();
            if flow.due > 0 {
                self.unanswered.insert(writer, worker);
            }
        }
    }

    /// The rule for a worker that ended a turn: what it read in this one, it sent on, in order.
    /// It sent nothing else, and it has a socket for each of its flows and no other one.
    pub fn is_served(&mut self, turn: &Turn, counted: &mut Figures) {
        let Turn { worker, now, .. } = *turn;
        let sockets = turn.network.udp_sockets();
        let theirs = || sockets.iter().filter(|socket| socket.token.is_some());
        let has_mailbox = theirs().any(|socket| socket.peer.is_none());
        let mut sent = turn.network.take_datagrams().into_iter();
        for datagram in self.read.remove(&worker).unwrap_or_default() {
            if datagram.to == MAILBOX {
                self.brings_a_letter(turn, datagram, &mut sent, counted);
            } else {
                self.brings_an_answer(turn, datagram, has_mailbox, &mut sent, counted);
            }
        }
        assert_eq!(
            sent.next(),
            None,
            "process {worker} sends more than it read"
        );

        let with_servers = || theirs().filter(|socket| socket.peer.is_some());
        let mut open: BTreeSet<SocketAddr> = with_servers().map(|socket| socket.local).collect();
        let is_over = |(process, _): &(u32, SocketAddr), flow: &mut Flow| {
            *process == worker && !open.remove(&flow.from)
        };
        for (_, flow) in self.flows.extract_if(.., is_over) {
            assert!(
                flow.until <= now,
                "process {worker} drops {flow:?} at {now:?}"
            );
            sometimes!(true, NOBODY_SPEAKS);
            counted.ends_a_flow();
        }
        assert!(
            open.is_empty(),
            "process {worker} speaks for nobody from {open:?}"
        );
        let left = with_servers().find(|socket| socket.unread > 0);
        assert_eq!(left, None, "process {worker} leaves an answer unread");
        let kept = self.flows.iter().find(|((process, _), flow)| {
            // The timer has come.
            *process == worker && flow.until + LATE <= now
        });
        assert!(kept.is_none(), "process {worker} keeps {kept:?} at {now:?}");
    }

    /// A letter goes to the server of the flow that this writer has in this worker. For somebody
    /// new, the configuration says who may have it, if anybody does.
    fn brings_a_letter(
        &mut self,
        turn: &Turn,
        letter: Datagram,
        sent: &mut impl Iterator<Item = Datagram>,
        counted: &mut Figures,
    ) {
        let Turn {
            worker, state, now, ..
        } = *turn;
        let writer = letter.from;
        let number = number_of(&letter.payload);
        let is_there_too =
            |(process, other): &(u32, SocketAddr)| *other == writer && *process != worker;
        sometimes!(self.flows.keys().any(is_there_too), IN_TWO_WORKERS);
        let taken: BTreeSet<SocketAddr> = self.flows.values().map(|flow| flow.from).collect();
        let place = match self.flows.entry((worker, writer)) {
            Entry::Vacant(_) if servers_at(state).is_empty() => {
                counted.drops_a_letter();
                self.log.borrow_mut().push(Event::Brought {
                    letter: number,
                    worker,
                    server: None,
                });
                return;
            }
            place => place,
        };
        let brought = sent.next();
        let brought =
            brought.unwrap_or_else(|| panic!("process {worker} does nothing with {letter:?}"));
        assert_eq!(
            brought.payload, letter.payload,
            "process {worker} brings something else"
        );
        let flow = place.or_insert_with(|| {
            let servers = servers_at(state);
            assert!(
                servers.contains(&brought.to) && !taken.contains(&brought.from),
                "process {worker} begins with {brought:?}, for one of {servers:?}"
            );
            counted.begins_a_flow();
            Flow {
                from: brought.from,
                server: brought.to,
                patience: patience_of(state),
                until: now,
                asked: Vec::new(),
                due: 0,
            }
        });
        assert_eq!(
            (brought.from, brought.to),
            (flow.from, flow.server),
            "process {worker} changes the server of {writer}"
        );
        counted.brings_a_letter();
        flow.until = now + flow.patience[0];
        let text = String::from_utf8(letter.payload).expect("a letter");
        if !text.ends_with("mute") {
            flow.asked.push((text, now));
            flow.due += 1;
        }
        self.log.borrow_mut().push(Event::Brought {
            letter: number,
            worker,
            server: Some(flow.server),
        });
    }

    /// An answer goes to who wrote the letter, from where they wrote to. A worker that gave its
    /// sockets away keeps its flows, and has nowhere to send it from.
    fn brings_an_answer(
        &mut self,
        turn: &Turn,
        answer: Datagram,
        has_mailbox: bool,
        sent: &mut impl Iterator<Item = Datagram>,
        counted: &mut Figures,
    ) {
        let Turn { worker, now, .. } = *turn;
        let mut flows = self.flows.iter_mut();
        let flow = flows.find(|((process, _), flow)| *process == worker && flow.from == answer.to);
        let ((_, writer), flow) = flow.expect("an answer comes on a flow");
        flow.due -= 1;
        flow.until = now + flow.patience[1];
        counted.brings_an_answer();
        let letter = number_of(&answer.payload);
        if has_mailbox {
            let expected = Datagram {
                from: MAILBOX,
                to: *writer,
                payload: answer.payload,
            };
            assert_eq!(sent.next(), Some(expected), "what process {worker} answers");
            let left = self.unanswered.remove(writer);
            sometimes!(left.is_some_and(|left| left != worker), ANSWERED_BY_ANOTHER);
        } else {
            counted.drops_a_letter();
        }
        self.log.borrow_mut().push(Event::Replied {
            letter,
            worker,
            is_heard: has_mailbox,
        });
    }

    /// The servers answer at the time `now`. In `haste`, those that take their time do as well.
    pub fn moves(&mut self, outside: &SimNetwork, now: Instant, haste: bool) {
        for flow in self.flows.values_mut() {
            let room = ANSWERS - (flow.due - flow.asked.len());
            let is_ready = |(letter, since): &mut (String, Instant)| {
                haste || letter.ends_with("fast") || *since + SLOWNESS <= now
            };
            for (letter, _) in flow.asked.extract_if(.., is_ready).take(room) {
                // Nobody has it if the worker was killed since.
                outside.bring(Datagram {
                    from: flow.server,
                    to: flow.from,
                    payload: format!("{} {}", number_of(letter.as_bytes()), flow.server).into(),
                });
            }
        }
    }

    /// The machine closes a `mailbox` that nobody has any more, with the letters that wait there.
    pub fn is_closed(&mut self, outside: &SimNetwork, mailbox: &SimUdp) -> Vec<Loss> {
        let mut losses = Vec::new();
        let mut buffer = [0; 64];
        while let Ok((size, _)) = outside.recv_from(mailbox, &mut buffer) {
            self.unread.remove(&number_of(&buffer[..size]));
            losses.push(Loss::of_letter(None));
        }
        losses
    }

    /// The flows that went with a worker, although nobody told it to end them.
    pub fn settles(&mut self, outside: &SimNetwork) -> Vec<Loss> {
        let sockets = outside.udp_sockets();
        let open: BTreeSet<SocketAddr> = sockets.iter().map(|socket| socket.local).collect();
        let is_gone = |_: &(u32, SocketAddr), flow: &mut Flow| !open.contains(&flow.from);
        let mut losses = Vec::new();
        for ((worker, writer), flow) in self.flows.extract_if(.., is_gone) {
            if flow.due > 0 {
                self.unanswered.insert(writer, worker);
            }
            losses.push(Loss::of_letter(Some(worker)));
        }
        losses
    }

    /// The flows of the process `worker`: where it speaks to each server from, and this server.
    pub fn flows_of(&self, worker: u32) -> BTreeMap<SocketAddr, SocketAddr> {
        let flows = self.flows.iter();
        let theirs = flows.filter(|((process, _), _)| *process == worker);
        theirs.map(|(_, flow)| (flow.from, flow.server)).collect()
    }

    /// The letters that wait, and the answers: the worker that has each, and what to say of it.
    pub fn waiting(&self) -> impl Iterator<Item = (Option<u32>, String)> {
        let unread = self.unread.keys();
        let unread = unread.map(|letter| (None, format!("letter {letter}")));
        let due = self.flows.iter().filter(|(_, flow)| flow.due > 0);
        unread.chain(due.map(|((worker, writer), flow)| {
            (Some(*worker), format!("the letter of {writer} on {flow:?}"))
        }))
    }
}
