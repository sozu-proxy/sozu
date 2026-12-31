//! The visitors of the service, and the servers behind it.
//!
//! A visitor connects to a listener, asks for a page over HTTP/1.1, and waits for the answer.
//! It does not know which worker it meets: that is up to the kernel. A page names the
//! question and the server, so nobody takes the answer of somebody else for its own. What a
//! worker is to answer is what its configuration says when it reads the question
//! ([`answer_of`]). At a TCP listener it reads nothing: it brings all that a visitor says to
//! one server ([`Tunnel`]). At the HTTPS listener, both agree on a server first
//! ([`Handshake`]).

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    rc::Rc,
    time::{Duration, Instant},
};

use moonpool_walk::{Rng, sometimes};
use sozu_command_lib::{
    response::{HttpFrontend, TcpFrontend},
    state::ConfigState,
};
use sozu_runtime_moonpool::net::{ConnectionId, Phase, SimListener, SimNetwork};
use sozu_sim::{
    certificates::Present,
    http1::Kind,
    peer::{
        Part,
        http1::{Reader, head},
    },
};

use crate::{
    CUT_IN_HANDSHAKE, CUT_OFF, MISDIRECTED, OUTLIVES, SERVED_BY_HEIR,
    files::{DOORS, HOSTNAMES, SECURED, TUNNELS},
    machine::Event,
    metrics::Figures,
    secured::Handshake,
    worker::bound_sockets,
};

/// Room for all that somebody says at once.
const BUFFER: usize = 1 << 14;
/// How many visitors there are at most.
const VISITORS: usize = 12;
/// How long a server takes that takes its time. No deadline of a request is that short.
pub const SLOWNESS: Duration = Duration::from_secs(1);
/// How long any listener lets a visitor keep quiet: 20 seconds (`front_timeout`), but for half
/// a tick, as a timer may be that early.
const QUIET: Duration = Duration::from_millis(20_000 - 50);

/// What a worker is to answer.
#[derive(Clone, Debug, PartialEq)]
enum Answer {
    /// It asks no server, and says why.
    Refusal(u16),
    /// The page of one of these servers.
    Page(BTreeSet<SocketAddr>),
}

/// The rule: what a worker whose configuration is `state` answers to a request that `front` is
/// for, if one is. It comes from a visitor who had pages of the `known` servers.
fn answer_of(
    state: &ConfigState,
    front: Option<&HttpFrontend>,
    known: &BTreeSet<SocketAddr>,
) -> Answer {
    let Some(front) = front else {
        return Answer::Refusal(404);
    };
    if front.required_auth == Some(true) {
        // No cluster knows anybody.
        return Answer::Refusal(401);
    }
    let cluster = front.cluster_id.as_ref().expect("a frontend of a cluster");
    let asked = servers_of(state, cluster, known);
    if asked.is_empty() {
        return Answer::Refusal(503);
    }
    Answer::Page(asked)
}

/// The servers of `cluster` that a worker whose configuration is `state` may ask, for a visitor
/// who had pages of the `known` ones.
fn servers_of(
    state: &ConfigState,
    cluster: &str,
    known: &BTreeSet<SocketAddr>,
) -> BTreeSet<SocketAddr> {
    let servers = || state.backends.get(cluster).into_iter().flatten();
    // A backup is for when all the others are down, and no server ever is. The worker may
    // also have kept a connection to one, and asks it again.
    let are_backups = servers().all(|server| server.backup == Some(true));
    let asked = servers().filter(|server| {
        are_backups || server.backup != Some(true) || known.contains(&server.address)
    });
    asked.map(|server| server.address).collect()
}

/// The frontends of the listener at `address` of a worker whose configuration is `state`.
fn fronts_at(state: &ConfigState, address: SocketAddr) -> impl Iterator<Item = &HttpFrontend> {
    let fronts = state
        .http_fronts
        .values()
        .chain(state.https_fronts.values());
    fronts.filter(move |front| front.address == address)
}

/// How long the TCP listener of a worker whose configuration is `state` lets its sessions go on
/// once the worker was told to leave, if it does.
fn drain_of(state: &ConfigState) -> Option<Duration> {
    let mut listeners = state.tcp_listeners.values();
    let listener = listeners.find(|listener| listener.address == TUNNELS.into())?;
    let seconds = listener.drain_timeout_seconds.filter(|drain| *drain > 0)?;
    Some(Duration::from_secs(seconds.into()))
}

/// What a visitor waits for.
#[derive(Debug)]
struct Question {
    number: usize,
    host: &'static str,
    /// The cluster that it is for, unless this one was removed since.
    cluster: Option<String>,
    /// What the worker that read it is to answer.
    due: Option<Answer>,
    /// A server has sent its page.
    is_served: bool,
    /// Its worker was told to leave before that. It says that the connection ends with this
    /// answer.
    is_last: bool,
    /// The status and the page so far.
    status: Option<u16>,
    page: Vec<u8>,
}

/// The session of a visitor who came to the TCP listener. The worker calls a server for it in
/// the turn that follows the one in which it begins, and no other one until it ends.
#[derive(Debug)]
struct Tunnel {
    /// The cluster that the listener was for when it began.
    destination: String,
    /// The same, unless this one was removed since.
    cluster: Option<String>,
    /// The servers that the worker chose from. Until then, it has called none.
    servers: Option<BTreeSet<SocketAddr>>,
    /// The one that it called has answered.
    is_open: bool,
    /// What [`drain_of`] said when the listener was removed. That stays the rule for who is
    /// there.
    drain: Option<Option<Duration>>,
}

/// What a listener had when its worker removed it. That stays the rule for who is there.
struct Remains {
    fronts: Vec<HttpFrontend>,
    certificates: Option<Present>,
}

struct Visitor {
    address: SocketAddr,
    /// The last process that had been launched when it came.
    last_launch: u32,
    /// The worker that accepted it.
    worker: Option<u32>,
    /// That one was told to leave, or to remove the listener, before it gave it a session.
    is_turned_away: bool,
    /// Its listener is no more.
    remains: Option<Rc<Remains>>,
    /// What it says and hears goes through TLS, if it came to the HTTPS listener.
    tls: Option<Handshake>,
    /// Its session, if it came to the TCP listener and has one.
    tunnel: Option<Tunnel>,
    /// The worker has to end that session, or to give it none: there is no server for it, or
    /// the time of those who are there when the worker leaves is over. There is none for a
    /// handshake.
    is_sent_away: bool,
    reader: Reader,
    /// How many bytes it sent.
    sent: usize,
    question: Option<Question>,
    /// When it had its last answer.
    answered: Option<Instant>,
    /// The servers that it had a page of.
    known: BTreeSet<SocketAddr>,
    /// It keeps its connection, to ask something else.
    stays: bool,
    /// It left without its answer.
    has_given_up: bool,
    /// Its worker began a turn with a session for it, and had nothing left to do for it.
    is_done: bool,
}

struct Server {
    address: SocketAddr,
    reader: Reader,
    /// The path that it was asked for and did not answer, and since when.
    asked: Option<(String, Instant)>,
}

/// A visitor whose connection ended before it had its answer, or while it still wanted it.
#[derive(Debug)]
#[expect(dead_code, reason = "some of it is read through `Debug`")]
pub struct Loss {
    question: Option<usize>,
    pub address: SocketAddr,
    /// The worker that accepted it.
    pub worker: Option<u32>,
    /// See [`Visitor::is_turned_away`].
    pub is_turned_away: bool,
    /// See [`Visitor::is_sent_away`].
    pub is_sent_away: bool,
    /// Whether that worker had read the question.
    pub is_read: bool,
    pub is_regular: bool,
}

/// What is around the workers of a machine: who comes to them, and where they go.
pub struct Street {
    outside: SimNetwork,
    /// The double of each listening socket, by what the kernel calls it. It is one more
    /// holder of it, for the processes that are no workers.
    doubles: BTreeMap<u64, SimListener>,
    /// How many workers have each socket.
    held: BTreeMap<u64, usize>,
    /// Whether the kernel tells which sockets there are. Nobody comes if it does not.
    is_told: bool,
    visitors: BTreeMap<ConnectionId, Visitor>,
    servers: BTreeMap<ConnectionId, Server>,
    questions: usize,
    losses: Vec<Loss>,
    /// The workers that were told to leave, and since when.
    leaving: BTreeMap<u32, Instant>,
    /// The certificates that the HTTPS listener of each worker has, if it has this listener.
    shown: BTreeMap<u32, Present>,
    /// What each worker has counted, but for what is still under way.
    counted: BTreeMap<u32, Figures>,
    log: Rc<RefCell<Vec<Event>>>,
}

impl Street {
    pub fn new(log: &Rc<RefCell<Vec<Event>>>) -> Rc<RefCell<Street>> {
        Rc::new(RefCell::new(Street {
            outside: SimNetwork::new(BUFFER, BUFFER),
            doubles: BTreeMap::new(),
            held: BTreeMap::new(),
            is_told: bound_sockets().is_some(),
            visitors: BTreeMap::new(),
            servers: BTreeMap::new(),
            questions: 0,
            losses: Vec::new(),
            leaving: BTreeMap::new(),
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
    pub fn watch(&mut self, socket: u64, double: &SimListener) {
        self.doubles.insert(socket, self.outside.share(double));
    }

    /// Give the network of a worker the double of a listening `socket` that it was given.
    pub fn double(&self, socket: u64, network: &SimNetwork) -> SimListener {
        network.share(&self.doubles[&socket])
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

    /// Close the doubles of the sockets that no process has any more, with their queues. The
    /// kernel takes its time to tell, so it is only asked about those that no worker has.
    fn close_doors(&mut self) {
        let held = &self.held;
        if !self.doubles.keys().all(|socket| held.contains_key(socket))
            && let Some(bound) = bound_sockets()
        {
            let is_open = |socket: &u64| held.contains_key(socket) || bound.contains(socket);
            self.doubles.retain(|socket, _| is_open(socket));
        }
    }

    /// The addresses where a visitor finds a socket, whether or not a process accepts there.
    pub fn open_doors(&mut self) -> BTreeSet<SocketAddr> {
        self.close_doors();
        let open = self.outside.listeners();
        open.into_iter().map(|listener| listener.address).collect()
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
        let idle = self.visitors.iter().filter(|(id, visitor)| {
            let view = self.outside.connection(**id);
            visitor.question.is_none() && view.held && !view.send_ended && !view.peer_ended
        });
        let idle: Vec<ConnectionId> = idle.map(|(id, _)| *id).collect();
        let is_full = self.visitors.len() >= VISITORS;
        let id = match rng.pick(&idle) {
            Some(id) if is_full || rng.chance(1, 2) => {
                if rng.chance(1, 4) {
                    let visitor = self.visitors.get_mut(id).expect("a visitor");
                    visitor.leaves(&self.outside, *id);
                    return None;
                }
                *id
            }
            _ if is_full => return None,
            _ => {
                // Most of them know where a socket is.
                let open: Vec<SocketAddr> = self.open_doors().into_iter().collect();
                let known = rng.pick(&open).filter(|_| rng.chance(3, 4));
                let address = *known.or_else(|| rng.pick(&DOORS)).expect("not empty");
                let port = 1_024 + rng.below(60_000) as u16;
                let peer = SocketAddr::from(([198, 51, 100, 1], port));
                let Ok(id) = self.outside.connect(peer, address) else {
                    return Some(address);
                };
                let name = rng.pick(&HOSTNAMES).filter(|_| address == SECURED);
                let visitor = Visitor {
                    address,
                    last_launch,
                    worker: None,
                    is_turned_away: false,
                    remains: None,
                    tls: name.map(|name| Handshake::new(name, rng.chance(1, 4))),
                    tunnel: None,
                    is_sent_away: false,
                    reader: Reader::new(Kind::Response),
                    sent: 0,
                    question: None,
                    answered: None,
                    known: BTreeSet::new(),
                    stays: false,
                    has_given_up: false,
                    is_done: false,
                };
                self.visitors.insert(id, visitor);
                id
            }
        };
        let visitor = self.visitors.get_mut(&id).expect("a visitor");
        let number = self.questions;
        self.questions += 1;
        let host = *rng.pick(&HOSTNAMES).expect("not empty");
        let pace = if rng.chance(1, 4) { "slow" } else { "fast" };
        let start = format!("GET /{number}/{pace} HTTP/1.1");
        visitor.says(
            &self.outside,
            id,
            &head(&start, &[("host", host.to_owned())]),
        );
        let odds = if visitor.address == TUNNELS { 2 } else { 1 };
        visitor.stays = rng.chance(odds, 3);
        visitor.question = Some(Question::new(number, host, None));
        let asked = Event::Asked {
            question: number,
            address: visitor.address,
            host,
            name: visitor.tls.as_ref().map(|tls| tls.name),
            is_regular: visitor.answered.is_some(),
        };
        self.note(asked);
        None
    }

    /// Somebody who waits for an answer leaves without it.
    fn gives_up(&mut self, rng: &mut Rng) {
        let waiting = self.visitors.iter_mut();
        let mut waiting: Vec<_> = waiting
            .filter(|(_, visitor)| visitor.question.is_some() && !visitor.has_given_up)
            .collect();
        if waiting.is_empty() {
            return;
        }
        let (id, visitor) = waiting.swap_remove(rng.below(waiting.len() as u64) as usize);
        let question = visitor.question.as_ref().expect("a question").number;
        visitor.has_given_up = true;
        self.outside.reset(*id);
        self.note(Event::GivenUp { question });
    }

    fn note(&self, event: Event) {
        self.log.borrow_mut().push(event);
    }

    /// The process `worker` accepted the visitor `id`.
    pub fn is_accepted(&mut self, id: ConnectionId, worker: u32) {
        let visitor = self.visitors.get_mut(&id).expect("a visitor");
        assert_eq!(visitor.worker.replace(worker), None, "it has one already");
        self.counted.entry(worker).or_default().accepts();
    }

    /// The process `worker` is told to leave at the time `now`. It gives no session any more,
    /// not even to those that it has accepted already.
    pub fn is_told_to_leave(&mut self, worker: u32, now: Instant) {
        self.leaving.entry(worker).or_insert(now);
        self.turns_away(worker, |_| true);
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

    /// The process `worker`, whose configuration is `state`, is told to remove its listener at
    /// `address`. Those that it accepted there and that have no session yet go with it. The
    /// others keep the frontends and the certificates of then.
    pub fn is_told_to_remove(&mut self, worker: u32, address: SocketAddr, state: &ConfigState) {
        self.turns_away(worker, |visitor| visitor.address == address);
        let remains = Rc::new(Remains {
            fronts: fronts_at(state, address).cloned().collect(),
            certificates: self.shown_by(worker).filter(|_| address == SECURED),
        });
        let theirs = self.visitors.values_mut();
        for visitor in theirs.filter(|visitor| visitor.worker == Some(worker)) {
            if visitor.address == address {
                visitor.remains.get_or_insert_with(|| Rc::clone(&remains));
                if let Some(tunnel) = &mut visitor.tunnel {
                    tunnel.drain.get_or_insert_with(|| drain_of(state));
                }
            }
        }
    }

    /// The process `worker` is told to remove `cluster`. It forgets what it counted for it, and
    /// counts nothing for it at the end of the requests that are under way.
    pub fn is_told_to_forget(&mut self, worker: u32, cluster: &str) {
        self.counted.entry(worker).or_default().forget(cluster);
        let theirs = self.visitors.values_mut();
        for visitor in theirs.filter(|visitor| visitor.worker == Some(worker)) {
            let question = visitor.question.as_mut();
            let tunnel = visitor.tunnel.as_mut();
            let its = question.map(|question| &mut question.cluster);
            for its in its.into_iter().chain(tunnel.map(|it| &mut it.cluster)) {
                its.take_if(|its| its == cluster);
            }
        }
    }

    fn turns_away(&mut self, worker: u32, which: impl Fn(&Visitor) -> bool) {
        for (id, visitor) in &mut self.visitors {
            let is_new = || self.outside.connection(*id).is_outside();
            visitor.is_turned_away |= visitor.worker == Some(worker) && which(visitor) && is_new();
        }
    }

    /// A worker connects to the server at `address`.
    pub fn is_dialed(&mut self, id: ConnectionId, address: SocketAddr) {
        let server = Server {
            address,
            reader: Reader::new(Kind::Request),
            asked: None,
        };
        self.servers.insert(id, server);
    }

    /// The process `worker` ended a turn at the time `now`, with the configuration `state`: what
    /// it read then, it answers with it.
    pub fn is_served(&mut self, worker: u32, state: &ConfigState, now: Instant) {
        let told = self.leaving.get(&worker).copied();
        let theirs = self.visitors.iter_mut();
        for (id, visitor) in theirs.filter(|(_, visitor)| visitor.worker == Some(worker)) {
            let connection = self.outside.connection(*id);
            if visitor.address == TUNNELS {
                let counted = self.counted.entry(worker).or_default();
                if visitor.is_carried(state, told.map(|told| now - told)) {
                    counted.opens_a_tunnel();
                }
                if !connection.held
                    && let Some(tunnel) = visitor.tunnel.take()
                {
                    counted.answers(tunnel.cluster.as_deref(), None);
                }
                continue;
            }
            let has_read = connection.read == visitor.sent;
            let remains = visitor.remains.as_ref();
            if has_read
                && !visitor.has_given_up
                && let Some(tls) = &mut visitor.tls
            {
                let present = match remains {
                    Some(remains) => remains.certificates.as_ref(),
                    None => self.shown.get(&worker),
                };
                tls.is_read(present.expect("an HTTPS listener"));
            }
            if visitor.tls.as_ref().is_some_and(|tls| !tls.is_over()) {
                visitor.is_sent_away = told.is_some();
                visitor.is_done |= visitor.is_sent_away;
                sometimes!(visitor.is_sent_away, CUT_IN_HANDSHAKE);
                continue;
            }
            let Some(question) = &mut visitor.question else {
                continue;
            };
            if question.due.is_none() && has_read {
                // They all have the same path, so there is one at most.
                let is_for = |front: &&HttpFrontend| front.hostname == question.host;
                let front = match remains {
                    Some(remains) => remains.fronts.iter().find(is_for),
                    None => fronts_at(state, visitor.address).find(is_for),
                };
                let is_for_another = |tls: &Handshake| !tls.is_for(question.host);
                let due = if visitor.tls.as_ref().is_some_and(is_for_another) {
                    sometimes!(true, MISDIRECTED);
                    Answer::Refusal(421)
                } else {
                    answer_of(state, front, &visitor.known)
                };
                let is_routed = !matches!(due, Answer::Refusal(401 | 404 | 421));
                question.cluster = front
                    .filter(|_| is_routed)
                    .and_then(|front| front.cluster_id.as_deref())
                    .map(str::to_owned);
                question.due = Some(due);
                self.counted.entry(worker).or_default().reads();
            }
            question.is_last |= told.is_some() && !question.is_served;
        }
    }

    /// The process `worker` begins a turn. It learns in this one who left. If it has to leave
    /// itself, those who have their answer are to go as well.
    pub fn begins_a_turn(&mut self, worker: u32) {
        let is_leaving = self.leaving.contains_key(&worker);
        let theirs = self.visitors.iter_mut();
        for (id, visitor) in theirs.filter(|(_, visitor)| visitor.worker == Some(worker)) {
            let connection = self.outside.connection(*id);
            let has_left = visitor.has_given_up || connection.peer_ended;
            let is_over = if visitor.address == TUNNELS {
                // It hears nothing before the server that it called answers.
                has_left && (visitor.tunnel.as_ref()).is_some_and(|it| it.servers.is_some())
            } else {
                has_left || (is_leaving && visitor.question.is_none())
            };
            visitor.is_done = is_over && connection.held && !connection.is_outside();
        }
    }

    /// The process `worker` ended a turn on its `network`. The sessions that had nothing left
    /// to do when it began are over, and no connection to a server outlives the sessions.
    pub fn keeps_nobody(&self, worker: u32, network: &SimNetwork) {
        for id in self.visitors_of(network) {
            assert!(
                !self.visitors[&id].is_done,
                "process {worker} keeps a session for nobody: {:?}",
                self.outside.connection(id)
            );
        }
        let used = self.used_by(network);
        assert!(
            used.is_empty() || !self.visitors_of(network).is_empty(),
            "process {worker} keeps connections for nobody: {used:?}"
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
        let has_asked = |visitor: &&Visitor| {
            let question = visitor.question.as_ref();
            visitor.address != TUNNELS && question.is_some_and(|question| question.due.is_some())
        };
        figures.waits(theirs().filter(has_asked).count());
        let tunnels = || theirs().filter_map(|visitor| visitor.tunnel.as_ref());
        if self.leaving.contains_key(&worker) {
            figures.drains(tunnels().count());
        }
        // The one of a TCP session counts once the server has answered.
        let calls = tunnels().filter(|tunnel| tunnel.servers.is_some() && !tunnel.is_open);
        figures.uses(self.used_by(network).len() - calls.count());
        figures
    }

    /// The visitors who wait for an answer: the worker that has each, and what to say of it.
    pub fn waiting(&self) -> Vec<(Option<u32>, String)> {
        let visitors = self.visitors.iter();
        let waiting = visitors.filter_map(|(id, visitor)| {
            let question = visitor.question.as_ref();
            let question = question.filter(|_| !visitor.has_given_up)?;
            let connection = self.outside.connection(*id);
            Some((visitor.worker, format!("{question:?} on {connection:?}")))
        });
        waiting.collect()
    }

    /// Those who left without their answer since the last time.
    pub fn take_losses(&mut self) -> Vec<Loss> {
        std::mem::take(&mut self.losses)
    }

    /// The machine closes the sockets that nobody has, and those who waited there leave.
    pub fn settles(&mut self, now: Instant) {
        self.close_doors();
        self.visitors_move(now, false);
    }

    /// Everybody around the workers does what it has to at the time `now`. In `haste`, those who
    /// take their time do as well.
    pub fn moves(&mut self, now: Instant, haste: bool) {
        self.servers_move(now, haste);
        self.visitors_move(now, haste);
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
                    let asked = server.asked.replace((head.start[1].to_owned(), now));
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
                let number = path.split('/').nth(1).expect("the number of the question");
                served.insert(number.parse().expect("a number"));
                let page = format!("{number} {}", server.address);
                let length = [("content-length", page.len().to_string())];
                let mut answer = head("HTTP/1.1 200 OK", &length);
                answer.extend(page.into_bytes());
                assert_eq!(self.outside.send(*id, &answer), answer.len());
            }
            true
        });
        let visitors = self.visitors.values_mut();
        for question in visitors.filter_map(|visitor| visitor.question.as_mut()) {
            question.is_served |= served.contains(&question.number);
        }
    }

    fn visitors_move(&mut self, now: Instant, haste: bool) {
        self.visitors.retain(|id, visitor| {
            if visitor.has_given_up {
                let is_held = self.outside.connection(*id).held;
                let is_read = |question: &mut Question| question.due.is_some();
                if !is_held
                    && visitor.address != TUNNELS
                    && let Some(question) = visitor.question.take_if(is_read)
                {
                    let worker = visitor.worker.expect("the one that read it");
                    let counted = self.counted.entry(worker).or_default();
                    counted.answers(question.cluster.as_deref(), None);
                }
                return is_held;
            }
            let mut bytes = self.outside.receive(*id, usize::MAX);
            if let Some(tls) = &mut visitor.tls {
                bytes = tls.hear(&bytes, now);
                tls.goes_on(now, haste);
            }
            visitor.reader.push(&bytes);
            let mut is_whole = false;
            while let Some(part) = visitor.reader.next(|_| false).expect("HTTP/1.1") {
                let question = visitor.question.get_or_insert_with(|| {
                    // It kept quiet for too long, and the worker tells it to leave.
                    let quiet = visitor.answered.map(|since| now - since);
                    let is_told = visitor.address != TUNNELS && quiet >= Some(QUIET);
                    assert!(is_told, "nobody asked for this");
                    self.questions += 1;
                    Question::new(self.questions - 1, "", Some(Answer::Refusal(408)))
                });
                match part {
                    Part::Head(head) => {
                        let is_last = head.field("connection") == Some("close");
                        assert!(
                            is_last || !question.is_last,
                            "it can ask again: {question:?}"
                        );
                        visitor.stays &= !is_last;
                        question.status = Some(head.status());
                    }
                    Part::Body(bytes) => question.page.extend(bytes),
                    Part::End(_) => is_whole = true,
                }
            }
            let is_over = self.outside.connection(*id).ending.is_some();
            let has_status = |question: &Question| question.status.is_some();
            if is_over && visitor.question.as_ref().is_some_and(has_status) {
                is_whole |= visitor.reader.close();
            }
            if is_whole {
                let question = visitor.question.take().expect("a question");
                let server = question.is_answered();
                visitor.known.extend(server);
                let worker = visitor.worker.expect("the one that answers");
                if let Some(tunnel) = &mut visitor.tunnel {
                    tunnel.servers = Some(server.into_iter().collect());
                    let goes_on = self.outside.connection(*id).held;
                    sometimes!(goes_on && self.leaving.contains_key(&worker), OUTLIVES);
                } else if visitor.address != TUNNELS {
                    let counted = self.counted.entry(worker).or_default();
                    counted.answers(question.cluster.as_deref(), question.status);
                }
                sometimes!(visitor.worker > Some(visitor.last_launch), SERVED_BY_HEIR);
                self.log.borrow_mut().push(Event::Heard {
                    question: question.number,
                    status: question.status,
                });
                visitor.answered = Some(now);
                if !visitor.stays {
                    visitor.leaves(&self.outside, *id);
                }
            }
            visitor.says(&self.outside, *id, &[]);
            let question = visitor.question.take_if(|_| is_over);
            // A session of the TCP listener may keep quiet for a while. One of TLS ends with a
            // word (`close_notify`), so that nobody takes what came for all there was.
            let is_cut = match &mut visitor.tls {
                Some(tls) => !tls.is_told_the_end(),
                None => {
                    let is_quiet = |since| now - since >= QUIET;
                    visitor.address == TUNNELS
                        && visitor.stays
                        && !visitor.answered.is_none_or(is_quiet)
                }
            };
            let is_cut = is_cut && is_over && !self.outside.connection(*id).peer_ended;
            if question.is_some() || is_cut {
                let number = question.as_ref().map(|question| question.number);
                self.log.borrow_mut().push(Event::Lost {
                    question: number,
                    worker: visitor.worker,
                });
                let is_read = |question: Question| question.due.is_some();
                self.losses.push(Loss {
                    question: number,
                    address: visitor.address,
                    worker: visitor.worker,
                    is_turned_away: visitor.is_turned_away,
                    is_sent_away: visitor.is_sent_away,
                    is_read: visitor.address == TUNNELS || question.is_none_or(is_read),
                    is_regular: visitor.answered.is_some(),
                });
            }
            !is_over
        });
    }
}

impl Visitor {
    /// It says `bytes`, and what its handshake wants it to say.
    fn says(&mut self, network: &SimNetwork, id: ConnectionId, bytes: &[u8]) {
        let bytes = match &mut self.tls {
            Some(tls) => Cow::Owned(tls.say(bytes)),
            None => Cow::Borrowed(bytes),
        };
        if !bytes.is_empty() {
            let taken = network.send(id, &bytes);
            let is_over = || network.connection(id).ending.is_some();
            assert!(taken == bytes.len() || is_over(), "room for all of it");
            self.sent += taken;
        }
    }

    /// It has nothing to ask any more.
    fn leaves(&mut self, network: &SimNetwork, id: ConnectionId) {
        if let Some(tls) = &mut self.tls {
            tls.end();
        }
        self.says(network, id, &[]);
        network.end(id);
    }

    /// The worker of a visitor who came to the TCP listener ended a turn with the configuration
    /// `state`, `since` a while after it was told to leave, if it was. Returns whether the
    /// session begins.
    fn is_carried(&mut self, state: &ConfigState, since: Option<Duration>) -> bool {
        let Some(tunnel) = &mut self.tunnel else {
            let is_its = |fronts: &Vec<TcpFrontend>| {
                fronts.iter().any(|front| front.address == self.address)
            };
            // There is one at most.
            let mut clusters = state.tcp_fronts.iter();
            let cluster = clusters.find(|(_, fronts)| is_its(fronts));
            self.is_sent_away = cluster.is_none();
            self.is_done = self.is_sent_away;
            self.tunnel = cluster
                .filter(|_| !self.is_turned_away)
                .map(|(name, _)| Tunnel {
                    destination: name.to_string(),
                    cluster: Some(name.to_string()),
                    servers: None,
                    is_open: false,
                    drain: None,
                });
            return self.tunnel.is_some();
        };
        match &tunnel.servers {
            Some(_) => tunnel.is_open = true,
            None => {
                let servers = servers_of(state, &tunnel.destination, &BTreeSet::new());
                self.is_sent_away = servers.is_empty();
                tunnel.servers = Some(servers);
            }
        }
        if let Some(since) = since {
            let drain = tunnel.drain.unwrap_or_else(|| drain_of(state));
            let is_late = drain.is_none_or(|drain| since >= drain);
            sometimes!(is_late && drain.is_some(), CUT_OFF);
            self.is_sent_away |= is_late;
        }
        self.is_done |= self.is_sent_away;
        if let Some(question) = &mut self.question {
            let servers = tunnel.servers.clone().expect("it has called one");
            question.due = Some(Answer::Page(servers));
        }
        false
    }
}

impl Question {
    fn new(number: usize, host: &'static str, due: Option<Answer>) -> Question {
        Question {
            number,
            host,
            cluster: None,
            due,
            is_served: false,
            is_last: false,
            status: None,
            page: Vec::new(),
        }
    }

    /// A visitor has the whole answer. Returns the server whose page it is.
    fn is_answered(&self) -> Option<SocketAddr> {
        let page = String::from_utf8_lossy(&self.page);
        let server = page.strip_prefix(&format!("{} ", self.number));
        let server = server.and_then(|server| server.parse().ok());
        let is_right = match (&self.due, self.status) {
            (Some(Answer::Refusal(refusal)), Some(status)) => status == *refusal,
            (Some(Answer::Page(servers)), Some(200)) => {
                server.is_some_and(|server| servers.contains(&server))
            }
            _ => false,
        };
        assert!(is_right, "the answer to {self:?} is {page:?}");
        server
    }
}
