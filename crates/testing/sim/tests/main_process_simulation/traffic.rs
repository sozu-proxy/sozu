//! Who comes to the workers of a machine, and the servers behind them.
//!
//! A visitor ([`Visitor`]) connects to a listener. It does not know which worker it meets: that
//! is up to the kernel. The path that it asks for has the number of its question, and the page
//! that a server sends has this number and its own address, so nobody takes the answer of
//! somebody else for its own.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    os::fd::OwnedFd,
    rc::Rc,
    time::{Duration, Instant},
};

use moonpool_walk::{Rng, sometimes};
use sozu_command_lib::{config::DEFAULT_BACK_TIMEOUT, state::ConfigState};
use sozu_runtime_moonpool::net::{ConnectionId, Datagram, Phase, SimListener, SimNetwork, SimUdp};
use sozu_sim::{
    certificates::Present,
    http1::Kind,
    peer::{
        Part,
        http1::{Reader, head},
    },
};

use crate::{
    AT_REST, OUTLIVES, PASSED_ON, SERVED_BY_HEIR, SERVED_LAST,
    files::{DOORS, LETTERS, SECURED, TUNNELS},
    letters::{HEAP, Post, Turn, draw_writer},
    machine::Event,
    metrics::Figures,
    visitor::{Loss, Remains, Served, Visitor},
    worker::{OpenSockets, identity},
};

/// Room for all that somebody says at once.
const BUFFER: usize = 1 << 14;
/// How many visitors there are at most.
const VISITORS: usize = 12;
/// How long somebody takes who takes their time. No deadline of a request is that short.
pub const SLOWNESS: Duration = Duration::from_secs(1);
/// How long a worker keeps a connection to a server for whoever comes next. It looks at the
/// time once in a turn, and a turn lasts a second at most.
const LONGEST_REST: Duration = Duration::from_secs(DEFAULT_BACK_TIMEOUT as u64 + 1);

/// The number of the question that asks for `path`.
fn number_of(path: &str) -> usize {
    let number = path.split('/').nth(1).expect("the number of the question");
    number.parse().expect("a number")
}

struct Server {
    address: SocketAddr,
    reader: Reader,
    /// The path that it was asked for and did not answer, and since when.
    asked: Option<(String, Instant)>,
    /// Whether it has answered anybody.
    has_served: bool,
    /// The visitor that it was asked for last, if they were still there.
    visitor: Option<ConnectionId>,
    /// Since when nobody has needed it: it has answered, and the worker has read that.
    at_rest: Option<Instant>,
}

/// What is around the workers of a machine: who comes to them, and where they go.
pub struct Street {
    outside: SimNetwork,
    sockets: OpenSockets,
    /// The double of each listening socket, by what the kernel calls it. It is one more
    /// holder of it, for the processes that are no workers.
    doubles: BTreeMap<u64, SimListener>,
    /// The same for the sockets of the UDP listener.
    mailboxes: BTreeMap<u64, SimUdp>,
    /// How many workers have each socket.
    held: BTreeMap<u64, usize>,
    /// Whether the kernel tells which sockets there are. Nobody comes if it does not.
    is_told: bool,
    visitors: BTreeMap<ConnectionId, Visitor>,
    servers: BTreeMap<ConnectionId, Server>,
    questions: usize,
    /// Those who write to the UDP listener.
    post: Post,
    losses: Vec<Loss>,
    /// The workers that were told to leave, and since when.
    leaving: BTreeMap<u32, Instant>,
    /// Those that were told to stop at once.
    stopped: BTreeSet<u32>,
    /// The certificates that the HTTPS listener of each worker has, if it has this listener.
    shown: BTreeMap<u32, Present>,
    /// What each worker has counted, but for what is still under way.
    counted: BTreeMap<u32, Figures>,
    log: Rc<RefCell<Vec<Event>>>,
}

impl Street {
    pub fn new(log: &Rc<RefCell<Vec<Event>>>) -> Rc<RefCell<Street>> {
        let sockets = OpenSockets::new();
        Rc::new(RefCell::new(Street {
            outside: SimNetwork::new(BUFFER, BUFFER),
            is_told: sockets.list().is_some(),
            sockets,
            doubles: BTreeMap::new(),
            mailboxes: BTreeMap::new(),
            held: BTreeMap::new(),
            visitors: BTreeMap::new(),
            servers: BTreeMap::new(),
            questions: 0,
            post: Post::new(log),
            losses: Vec::new(),
            leaving: BTreeMap::new(),
            stopped: BTreeSet::new(),
            shown: BTreeMap::new(),
            counted: BTreeMap::new(),
            log: Rc::clone(log),
        }))
    }

    /// The network of a new worker.
    pub fn another_process(&self) -> SimNetwork {
        self.outside.another_process()
    }

    /// Keep a double of a listening `socket` that a worker opened, as long as a process has it.
    pub fn watch(&mut self, socket: &OwnedFd, double: &SimListener) {
        self.sockets.follow(socket);
        let double = self.outside.share(double);
        self.doubles.insert(identity(socket), double);
    }

    /// Give the network of a worker the double of a listening `socket` that it was given.
    pub fn double(&self, socket: u64, network: &SimNetwork) -> SimListener {
        network.share(&self.doubles[&socket])
    }

    /// The same as [`Street::watch`] for a UDP socket. The listeners of a crowd have no double.
    pub fn watch_mailbox(&mut self, socket: &OwnedFd, double: Option<&SimUdp>) {
        self.sockets.follow(socket);
        let double = double.map(|double| self.outside.share_udp(double));
        let mailbox = double.map(|double| (identity(socket), double));
        self.mailboxes.extend(mailbox);
    }

    /// The same as [`Street::double`] for a UDP socket.
    pub fn mailbox(&self, socket: u64, network: &SimNetwork) -> Option<SimUdp> {
        let double = self.mailboxes.get(&socket);
        double.map(|double| network.share_udp(double))
    }

    /// A worker has this `socket`.
    pub fn is_held(&mut self, socket: u64) {
        *self.held.entry(socket).or_default() += 1;
    }

    /// A worker closed this `socket`.
    pub fn is_let_go(&mut self, socket: u64) {
        let holders = self.held.get_mut(&socket).expect("a socket of a worker");
        *holders -= 1;
        if *holders == 0 {
            self.held.remove(&socket);
        }
    }

    /// Which listening sockets are open. `None` if the system does not tell.
    pub fn sockets(&self) -> Option<BTreeSet<u64>> {
        self.sockets.list()
    }

    /// Close the doubles of the sockets that no process has any more, with their queues. The
    /// kernel takes its time to tell, so it is only asked about those that no worker has.
    fn close_doors(&mut self) {
        let held = &self.held;
        let mut sockets = self.doubles.keys().chain(self.mailboxes.keys());
        if !sockets.all(|socket| held.contains_key(socket))
            && let Some(open) = self.sockets()
        {
            let is_open = |socket: &u64| held.contains_key(socket) || open.contains(socket);
            self.doubles.retain(|socket, _| is_open(socket));
            let closed = self.mailboxes.extract_if(.., |socket, _| !is_open(socket));
            for (_, mailbox) in closed {
                self.losses
                    .extend(self.post.is_closed(&self.outside, &mailbox));
            }
        }
    }

    /// The addresses where a visitor finds a socket, whether or not a process accepts there.
    pub fn open_doors(&mut self) -> BTreeSet<SocketAddr> {
        self.close_doors();
        let open = self.outside.listeners();
        let open = open.into_iter().map(|listener| listener.address);
        let mailbox = self.mailboxes.values().next().map(|_| LETTERS);
        open.chain(mailbox).collect()
    }

    /// Somebody comes to a listener and asks for a page, or somebody who is there does.
    /// Returns the address when there is no socket. `last_launch` is the number of the last
    /// process that was launched.
    pub fn arrive(&mut self, rng: &mut Rng, last_launch: u32) -> Option<SocketAddr> {
        if !self.is_told {
            return None;
        }
        self.close_doors();
        if rng.chance(1, 8) {
            self.gives_up(rng);
            return None;
        }
        let present = self.visitors.iter();
        let free = present.filter(|(id, visitor)| visitor.may_ask(&self.outside.connection(**id)));
        let free: Vec<ConnectionId> = free.map(|(id, _)| *id).collect();
        let is_full = self.visitors.len() >= VISITORS;
        let id = match rng.pick(&free) {
            Some(id) if is_full || rng.chance(1, 2) => {
                let visitor = self.visitors.get_mut(id).expect("a visitor");
                if visitor.questions.is_empty() && rng.chance(1, 4) {
                    visitor.leaves(&self.outside, *id);
                    return None;
                }
                *id
            }
            _ if is_full => return None,
            _ => {
                // Most of them know where a socket is, and prefer the one of HTTPS.
                let open = self.open_doors().into_iter();
                let mut open: Vec<SocketAddr> = open.filter(|it| *it != LETTERS).collect();
                open.extend(open.contains(&SECURED).then_some(SECURED));
                let known = rng.pick(&open).filter(|_| rng.chance(3, 4));
                let address = *known.or_else(|| rng.pick(&DOORS)).expect("not empty");
                let port = 1_024 + rng.below(60_000) as u16;
                let peer = SocketAddr::from(([198, 51, 100, 1], port));
                let Ok(id) = self.outside.connect(peer, address) else {
                    return Some(address);
                };
                let visitor = Visitor::new(address, last_launch, rng);
                self.visitors.insert(id, visitor);
                id
            }
        };
        let visitor = self.visitors.get_mut(&id).expect("a visitor");
        let leaves = |worker: u32| self.leaving.contains_key(&worker);
        visitor.is_late = visitor.worker.is_some_and(leaves);
        for _ in 0..visitor.needs(rng) {
            let asked = visitor.asks(&self.outside, id, self.questions, rng);
            self.log.borrow_mut().push(asked);
            self.questions += 1;
        }
        None
    }

    /// Somebody writes to the UDP listener: a few letters, or a heap of them once in so `often`.
    /// The rest is as for [`Street::arrive`].
    pub fn somebody_writes(
        &mut self,
        often: u64,
        rng: &mut Rng,
        last_launch: u32,
    ) -> Option<SocketAddr> {
        if !self.is_told {
            return None;
        }
        self.close_doors();
        let letters = if rng.chance(1, often) {
            HEAP
        } else {
            1 + rng.below(3)
        };
        let writer = draw_writer(rng);
        let is_there = (0..letters)
            .all(|_| (self.post).is_written_to(&self.outside, writer, last_launch, rng));
        (!is_there).then_some(LETTERS)
    }

    /// Somebody who waits for an answer leaves without it.
    fn gives_up(&mut self, rng: &mut Rng) {
        let waiting = self.visitors.iter_mut();
        let mut waiting: Vec<_> = waiting
            .filter(|(_, visitor)| visitor.waits().next().is_some())
            .collect();
        if waiting.is_empty() {
            return;
        }
        let (id, visitor) = waiting.swap_remove(rng.below(waiting.len() as u64) as usize);
        let numbers = visitor.gives_up(&self.outside, *id, rng).into_iter();
        let events = numbers.map(|question| Event::GivenUp { question });
        self.log.borrow_mut().extend(events);
    }

    /// The process `worker` accepted the visitor `id`.
    pub fn is_accepted(&mut self, id: ConnectionId, worker: u32) {
        let visitor = self.visitors.get_mut(&id).expect("a visitor");
        assert_eq!(visitor.worker.replace(worker), None, "it has one already");
        self.counted.entry(worker).or_default().accepts();
    }

    /// The process `worker` is told to leave at the time `now`. It gives no session of TCP any
    /// more, not even to those that it has accepted already.
    pub fn is_told_to_leave(&mut self, worker: u32, now: Instant) {
        self.leaving.entry(worker).or_insert(now);
        self.turns_away(worker, TUNNELS);
    }

    /// The process `worker` is told what certificates its HTTPS listener has from now on, if it
    /// has this listener.
    pub fn is_told_what_to_show(&mut self, worker: u32, present: Option<Present>) {
        match present {
            Some(present) => self.shown.insert(worker, present),
            None => self.shown.remove(&worker),
        };
    }

    /// Those that it has.
    pub fn shown_by(&self, worker: u32) -> Option<Present> {
        self.shown.get(&worker).cloned()
    }

    /// The process `worker` is told to stop at once. It does nothing more for anybody.
    pub fn is_told_to_stop(&mut self, worker: u32) {
        self.stopped.insert(worker);
    }

    /// The process `worker`, whose configuration is `state`, is told to remove its listener at
    /// `address`. Those that it accepted there and that have no session yet go with it. For the
    /// others, what the listener had stays the rule.
    pub fn is_told_to_remove(&mut self, worker: u32, address: SocketAddr, state: &ConfigState) {
        self.turns_away(worker, address);
        let remains = Remains::of(state, address, self.shown_by(worker));
        for visitor in self.theirs(worker) {
            if visitor.address == address {
                visitor.loses_its_listener(&remains);
            }
        }
    }

    /// The process `worker` is told to remove `cluster`. It forgets what it counted for it, and
    /// counts nothing for it at the end of the requests that are under way.
    pub fn is_told_to_forget(&mut self, worker: u32, cluster: &str) {
        self.counted.entry(worker).or_default().forget(cluster);
        for visitor in self.theirs(worker) {
            visitor.is_told_to_forget(cluster);
        }
    }

    /// The process `worker` is told something that ends its flows ([`Post::is_told_to_end`]).
    pub fn is_told_to_end_flows(&mut self, worker: u32) {
        let counted = self.counted.entry(worker).or_default();
        self.post.is_told_to_end(worker, counted);
    }

    /// The process `worker` read `datagram`.
    pub fn is_read(&mut self, worker: u32, datagram: Datagram) {
        self.post.is_read(worker, datagram);
    }

    /// The process `worker` starts something else, and [`Street::has_read`] is about that.
    pub fn starts(&mut self, worker: u32) {
        self.post.starts(worker);
    }

    /// Whether the process `worker` has read a letter since.
    pub fn has_read(&self, worker: u32) -> bool {
        self.post.has_read(worker)
    }

    /// The flows of the process `worker` ([`Post::flows_of`]).
    pub fn flows_of(&self, worker: u32) -> BTreeMap<SocketAddr, SocketAddr> {
        self.post.flows_of(worker)
    }

    /// Those that the process `worker` accepted.
    fn theirs(&mut self, worker: u32) -> impl Iterator<Item = &mut Visitor> {
        let visitors = self.visitors.values_mut();
        visitors.filter(move |visitor| visitor.worker == Some(worker))
    }

    /// Those that it accepted at its listener at `address`, and that have no session yet, get
    /// none.
    fn turns_away(&mut self, worker: u32, address: SocketAddr) {
        for (id, visitor) in &mut self.visitors {
            let is_new = || self.outside.connection(*id).is_outside();
            let is_there = visitor.worker == Some(worker) && visitor.address == address;
            visitor.is_turned_away |= is_there && is_new();
        }
    }

    /// When the next one of them who takes their time in the middle of a handshake speaks again.
    pub fn next_word(&self, worker: u32) -> Option<Instant> {
        let visitors = self.visitors.iter();
        let theirs = visitors.filter(|(_, visitor)| visitor.worker == Some(worker));
        let there = theirs.filter(|(id, _)| self.outside.connection(**id).ending.is_none());
        there.filter_map(|(_, visitor)| visitor.next_word()).min()
    }

    /// A worker connects to the server at `address`.
    pub fn is_dialed(&mut self, id: ConnectionId, address: SocketAddr) {
        let server = Server {
            address,
            reader: Reader::new(Kind::Request),
            asked: None,
            has_served: false,
            visitor: None,
            at_rest: None,
        };
        self.servers.insert(id, server);
    }

    /// A worker ended a `turn`: what it read then, it answers with the configuration that it has.
    pub fn is_served(&mut self, turn: &Turn) {
        let worker = turn.worker;
        let served = Served {
            state: turn.state,
            shown: self.shown.get(&worker),
            now: turn.now,
            heard_until: turn.heard_until,
            told: self.leaving.get(&worker).copied(),
        };
        let counted = self.counted.entry(worker).or_default();
        self.post.is_served(turn, counted);
        if self.stopped.contains(&worker) {
            return;
        }
        for (id, visitor) in &mut self.visitors {
            if visitor.worker == Some(worker) {
                visitor.is_served(&self.outside.connection(*id), &served, counted);
            }
        }
    }

    /// The process `worker` begins a turn. It learns in this one who left. If it has to leave
    /// itself, those who have their answer are to go as well once their time is over.
    pub fn begins_a_turn(&mut self, worker: u32) {
        let is_leaving = self.leaving.contains_key(&worker);
        for (id, visitor) in &mut self.visitors {
            if visitor.worker == Some(worker) {
                visitor.begins_a_turn(&self.outside.connection(*id), is_leaving);
            }
        }
    }

    /// The process `worker` ended a turn on its `network` at the time `now`, with the
    /// configuration `state`. The sessions that had nothing left to do when it began are over.
    /// A connection to a server outlives them for whoever comes next: one that has answered,
    /// of a server that the worker still has, for a while. A worker that leaves closes those
    /// that it has in its last turn, which [`Self::leaves_nothing`] looks at.
    pub fn keeps_nobody(
        &mut self,
        worker: u32,
        network: &SimNetwork,
        state: &ConfigState,
        now: Instant,
    ) {
        for id in self.visitors_of(network) {
            let connection = self.outside.connection(id);
            assert!(
                !self.visitors[&id].is_kept_for_nothing(&connection),
                "process {worker} keeps a session for nobody: {connection:?}"
            );
        }
        let is_alone = self.visitors_of(network).is_empty();
        for (id, address) in self.used_by(network) {
            let server = self.servers.get_mut(&id).expect("one of them");
            let connection = self.outside.connection(id);
            let is_over = server.asked.is_none() && server.has_served;
            let is_at_rest = is_over && connection.unread == 0 && connection.unsent == 0;
            server.at_rest = is_at_rest.then(|| server.at_rest.unwrap_or(now));
            // With somebody there, it may be theirs.
            if !is_alone {
                continue;
            }
            let Some(since) = server.at_rest else {
                panic!("process {worker} keeps a connection for nobody: {connection:?}");
            };
            let mut listed = state.backends.values().flatten();
            assert!(
                listed.any(|backend| backend.address == address),
                "process {worker} keeps a connection to {address}, which it was told to forget"
            );
            assert!(
                now.saturating_duration_since(since) <= LONGEST_REST,
                "process {worker} keeps a connection for {:?}: {connection:?}",
                now - since
            );
        }
        sometimes!(is_alone && !self.used_by(network).is_empty(), AT_REST);
    }

    /// The process `worker` ended its last turn on its `network`. No connection to a server is
    /// left, but those of the visitors who are still there.
    pub fn leaves_nothing(&self, worker: u32, network: &SimNetwork) {
        let used = self.used_by(network);
        assert!(
            used.is_empty() || !self.visitors_of(network).is_empty(),
            "process {worker} stops with connections that nobody uses: {used:?}"
        );
    }

    /// The visitors of a worker, by its `network`.
    pub fn visitors_of(&self, network: &SimNetwork) -> BTreeSet<ConnectionId> {
        let visitors = self.visitors.keys();
        visitors.filter(|id| network.holds(**id)).copied().collect()
    }

    /// The connections of a worker to the servers, by its `network`, each with the address of
    /// the server.
    pub fn used_by(&self, network: &SimNetwork) -> BTreeMap<ConnectionId, SocketAddr> {
        let servers = self.servers.iter();
        let used = servers.filter(|(id, _)| network.holds(**id));
        used.map(|(id, server)| (*id, server.address)).collect()
    }

    /// The rule: what the process `worker`, on its `network`, says when it is asked for the
    /// metrics.
    pub fn figures(&self, worker: u32, network: &SimNetwork) -> Figures {
        let mut figures = self.counted.get(&worker).cloned().unwrap_or_default();
        let theirs = self.visitors_of(network);
        let has_session = |id: &&ConnectionId| !self.outside.connection(**id).is_outside();
        figures.has_clients(theirs.iter().filter(has_session).count());
        let theirs = || theirs.iter().map(|id| &self.visitors[id]);
        let asked = theirs().filter(|visitor| visitor.address != TUNNELS);
        let asked = asked.flat_map(|visitor| &visitor.questions);
        figures.waits(asked.filter(|question| question.is_read()).count());
        let tunnels = || theirs().filter_map(|visitor| visitor.tunnel.as_ref());
        if self.leaving.contains_key(&worker) {
            let idle = theirs().filter(|visitor| visitor.may_ask_again());
            figures.drains(tunnels().count(), idle.count());
        }
        // The one of a TCP session counts once the server has answered.
        let calls = tunnels().filter(|tunnel| tunnel.is_calling()).count();
        figures.uses(self.used_by(network).len() - calls);
        figures.has_flows(self.post.flows_of(worker).len());
        figures
    }

    /// Those who have asked and wait for an answer: the worker that has each, and what to say of
    /// it.
    pub fn waiting(&self) -> Vec<(Option<u32>, String)> {
        let waiting = self.visitors.iter().flat_map(|(id, visitor)| {
            let connection = self.outside.connection(*id);
            let say = move |question| format!("{question:?} on {connection:?}");
            let waits = visitor.waits().filter(|question| question.is_asked());
            waits.map(move |question| (visitor.worker, say(question)))
        });
        waiting.chain(self.post.waiting()).collect()
    }

    /// Those who left without their answer since the last time.
    pub fn take_losses(&mut self) -> Vec<Loss> {
        std::mem::take(&mut self.losses)
    }

    /// The machine closes the sockets that nobody has, and those who waited there leave.
    pub fn settles(&mut self, now: Instant) {
        self.close_doors();
        self.losses.extend(self.post.settles(&self.outside));
        self.visitors_move(None, now, false);
    }

    /// Everybody around the workers does what it has to at the time `now` of the process
    /// `worker`. In `haste`, those who take their time do as well.
    pub fn moves(&mut self, worker: u32, now: Instant, haste: bool) {
        self.servers_move(now, haste);
        self.post.moves(&self.outside, now, haste);
        self.visitors_move(Some(worker), now, haste);
    }

    fn servers_move(&mut self, now: Instant, haste: bool) {
        let mut served: BTreeSet<usize> = BTreeSet::new();
        self.servers.retain(|id, server| {
            if self.outside.connection(*id).phase == Phase::Connecting {
                self.outside.establish(*id);
            }
            server.reader.push(&self.outside.receive(*id, usize::MAX));
            while let Some(part) = server.reader.next(|_| false).expect("HTTP/1.1") {
                if let Part::Head(head) = part {
                    let path = head.start[1].to_owned();
                    let number = number_of(&path);
                    let asks = |visitor: &Visitor| {
                        let mut questions = visitor.questions.iter();
                        questions.any(|question| question.number == number)
                    };
                    let mut visitors = self.visitors.iter();
                    let visitor = visitors.find(|(_, visitor)| asks(visitor));
                    let visitor = visitor.map(|(id, _)| *id);
                    let before = server.visitor;
                    sometimes!(
                        before.is_some() && visitor.is_some() && before != visitor,
                        PASSED_ON
                    );
                    server.visitor = visitor;
                    let asked = server.asked.replace((path, now));
                    assert_eq!(asked, None, "a server is asked twice at once");
                }
            }
            if self.outside.connection(*id).ending.is_some() {
                self.outside.end(*id);
                return false;
            }
            let is_ready = |(path, since): &mut (String, Instant)| {
                haste || !path.ends_with("slow") || *since + SLOWNESS <= now
            };
            if let Some((path, _)) = server.asked.take_if(is_ready) {
                let number = number_of(&path);
                server.has_served = true;
                served.insert(number);
                let page = format!("{number} {}", server.address);
                let length = [("content-length", page.len().to_string())];
                let mut answer = head("HTTP/1.1 200 OK", &length);
                answer.extend(page.into_bytes());
                assert_eq!(self.outside.send(*id, &answer), answer.len());
            }
            true
        });
        let visitors = self.visitors.values_mut();
        for question in visitors.flat_map(|visitor| &mut visitor.questions) {
            question.is_served |= served.contains(&question.number);
        }
    }

    fn visitors_move(&mut self, worker: Option<u32>, now: Instant, haste: bool) {
        self.visitors.retain(|id, visitor| {
            if visitor.has_given_up {
                let is_held = self.outside.connection(*id).held;
                if !is_held && visitor.address != TUNNELS {
                    for question in visitor.questions.drain(..).filter(|it| it.is_read()) {
                        let worker = visitor.worker.expect("the one that read it");
                        let counted = self.counted.entry(worker).or_default();
                        counted.answers(question.cluster.as_deref(), None);
                    }
                }
                return is_held;
            }
            let bytes = self.outside.receive(*id, usize::MAX);
            let is_over = self.outside.connection(*id).ending.is_some();
            let answered = visitor.hears(&bytes, is_over, now, &mut self.questions);
            for question in answered {
                let server = question.is_answered();
                let worker = visitor.worker.expect("the one that answers");
                visitor.has_answer(server, now);
                if visitor.address != TUNNELS {
                    sometimes!(visitor.is_late && !visitor.is_http2, SERVED_LAST);
                    let counted = self.counted.entry(worker).or_default();
                    counted.answers(question.cluster.as_deref(), question.status);
                } else {
                    let goes_on = self.outside.connection(*id).held;
                    sometimes!(goes_on && self.leaving.contains_key(&worker), OUTLIVES);
                }
                sometimes!(worker > visitor.last_launch, SERVED_BY_HEIR);
                self.log.borrow_mut().push(Event::Heard {
                    question: question.number,
                    status: question.status,
                });
            }
            // The others may not be there yet.
            if visitor.worker == worker {
                visitor.takes_its_time(now, haste);
            }
            visitor.goes_on(&self.outside, *id);
            if !is_over {
                return true;
            }
            for loss in visitor.is_cut(&self.outside.connection(*id), now) {
                self.log.borrow_mut().push(Event::Lost {
                    question: loss.question,
                    worker: loss.worker,
                });
                self.losses.push(loss);
            }
            // It ends its side as well, and the worker may wait for that.
            visitor.leaves(&self.outside, *id);
            self.outside.connection(*id).held
        });
    }
}
