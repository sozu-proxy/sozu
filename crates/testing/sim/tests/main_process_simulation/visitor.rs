//! Somebody who comes to a listener of a worker, and what this worker owes to them.
//!
//! A visitor asks for pages: one at a time over HTTP/1.1, up to [`STREAMS`] at once over HTTP/2.
//! What a worker is to answer is what its configuration says when it reads the question
//! ([`answer_of`]). At a TCP listener it reads nothing: it brings all that a visitor says to one
//! server ([`Tunnel`]). At the HTTPS listener, both agree on a server first ([`Handshake`]).

use std::{
    borrow::Cow,
    collections::BTreeSet,
    net::SocketAddr,
    rc::Rc,
    time::{Duration, Instant},
};

use moonpool_walk::{Rng, sometimes};
use sozu_command_lib::{
    response::{HttpFrontend, TcpFrontend},
    state::ConfigState,
};
use sozu_runtime_moonpool::net::{ConnectionId, ConnectionView, SimNetwork};
use sozu_sim::{
    certificates::Present,
    http1::Kind,
    peer::{
        Endpoint, Event as Word, Part,
        http1::Http1,
        http2::{Http2, Settings, Style},
    },
};

use crate::{
    ANSWERS_ALL, AWAITED, CUT_IN_HANDSHAKE, CUT_OFF, LET_GO, MISDIRECTED,
    files::{HOSTNAMES, LETTERS, SECURED, TUNNELS},
    machine::{Event, TICK},
    metrics::Figures,
    secured::Handshake,
};

/// How many pages a visitor waits for at once, over HTTP/2.
const STREAMS: usize = 3;
/// How long any listener lets a visitor keep quiet: 20 seconds (`front_timeout`), but for half
/// a tick, as a timer may be that early.
const QUIET: Duration = Duration::from_millis(20_000 - 50);
/// How long a worker that is told to leave waits for the end of a handshake, and for a word of
/// the visitor at a time.
pub const PATIENCE: Duration = Duration::from_secs(2);
/// How many seconds a listener of HTTP or HTTPS waits then for the next question of who had an
/// answer, if it says nothing.
const GRACE: u32 = 5;
/// The last stream of a GOAWAY that only says that another one comes (RFC 9113, section 6.8).
const SOON: u32 = (1 << 31) - 1;
/// Why somebody resets a stream: the page is of no use any more (section 7).
const CANCEL: u32 = 8;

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
pub fn servers_of(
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
    let secured = state.https_fronts.values();
    let fronts = state.http_fronts.values().chain(secured);
    fronts.filter(move |front| front.address == address)
}

/// How long the listener at `address` of a worker whose configuration is `state` leaves to those
/// who are there once the worker was told to leave, if it does: to a session of the TCP one, and
/// to a visitor of another who is between two questions.
fn drain_of(state: &ConfigState, address: SocketAddr) -> Option<Duration> {
    let at = address.into();
    let seconds = if address == TUNNELS {
        let mut listeners = state.tcp_listeners.values();
        listeners.find(|it| it.address == at)?.drain_timeout_seconds
    } else {
        let http = state.http_listeners.values();
        let http = http.map(|it| (it.address, it.drain_timeout_seconds));
        let https = state.https_listeners.values();
        let https = https.map(|it| (it.address, it.drain_timeout_seconds));
        let (_, own) = http.chain(https).find(|(address, _)| *address == at)?;
        own.or(Some(GRACE))
    };
    let seconds = seconds.filter(|drain| *drain > 0)?;
    Some(Duration::from_secs(seconds.into()))
}

/// What a visitor waits for.
#[derive(Debug)]
pub struct Question {
    pub number: usize,
    stream: u32,
    host: &'static str,
    /// How many bytes the visitor had sent once all of it had left.
    sent: Option<usize>,
    /// The same for the word that it does not want the answer any more, if it said so.
    dropped: Option<usize>,
    /// The cluster that it is for, unless this one was removed since.
    pub cluster: Option<String>,
    /// What the worker that read it is to answer.
    due: Option<Answer>,
    /// A server has sent its page.
    pub is_served: bool,
    /// Its worker was told to leave before that. Over HTTP/1.1, it says that the connection ends
    /// with this answer.
    is_last: bool,
    /// The status and the page so far.
    pub status: Option<u16>,
    page: Vec<u8>,
}

impl Question {
    fn new(number: usize, stream: u32, host: &'static str) -> Question {
        Question {
            number,
            stream,
            host,
            sent: None,
            dropped: None,
            cluster: None,
            due: None,
            is_served: false,
            is_last: false,
            status: None,
            page: Vec::new(),
        }
    }

    /// Whether its worker has read it.
    pub fn is_read(&self) -> bool {
        self.due.is_some()
    }

    /// Whether the visitor waits for the answer.
    pub fn is_open(&self) -> bool {
        self.dropped.is_none()
    }

    /// Whether the visitor has said all of it.
    pub fn is_asked(&self) -> bool {
        self.sent.is_some()
    }

    /// The visitor has the whole answer. Returns the server whose page it is.
    pub fn is_answered(&self) -> Option<SocketAddr> {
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

/// The session of a visitor who came to the TCP listener. The worker calls a server for it in
/// the turn that follows the one in which it begins, and no other one until it ends.
#[derive(Debug)]
pub struct Tunnel {
    /// The cluster that the listener was for when it began.
    destination: String,
    /// The same, unless this one was removed since.
    pub cluster: Option<String>,
    /// The servers that the worker chose from. Until then, it has called none.
    servers: Option<BTreeSet<SocketAddr>>,
    /// The one that it called has answered.
    is_open: bool,
    /// What [`drain_of`] said when the listener was removed. That stays the rule for who is
    /// there.
    drain: Option<Option<Duration>>,
}

impl Tunnel {
    /// Whether the worker has called a server that has yet to answer.
    pub fn is_calling(&self) -> bool {
        self.servers.is_some() && !self.is_open
    }
}

/// What a listener had when its worker removed it. That stays the rule for who is there.
pub struct Remains {
    fronts: Vec<HttpFrontend>,
    certificates: Option<Present>,
    drain: Option<Duration>,
}

impl Remains {
    /// The one at `address` of a worker whose configuration is `state`, and whose HTTPS listener
    /// has the certificates `shown`.
    pub fn of(state: &ConfigState, address: SocketAddr, shown: Option<Present>) -> Rc<Remains> {
        Rc::new(Remains {
            fronts: fronts_at(state, address).cloned().collect(),
            certificates: shown.filter(|_| address == SECURED),
            drain: drain_of(state, address),
        })
    }
}

/// A visitor whose connection ended before it had its answer, or while it still wanted it. Or
/// somebody who wrote, and whose letter or flow is gone ([`Loss::of_letter`]).
#[derive(Debug)]
pub struct Loss {
    pub question: Option<usize>,
    pub address: SocketAddr,
    /// The worker that accepted it.
    pub worker: Option<u32>,
    /// See [`Visitor::is_turned_away`].
    pub is_turned_away: bool,
    /// See [`Visitor::is_sent_away`].
    pub is_sent_away: bool,
    /// Whether that worker had read the question.
    pub is_read: bool,
    /// It had said nothing for as long as a listener allows ([`QUIET`]).
    pub was_quiet: bool,
}

impl Loss {
    /// A letter went with its socket, or a flow with its `worker`.
    pub fn of_letter(worker: Option<u32>) -> Loss {
        Loss {
            question: None,
            address: LETTERS,
            worker,
            is_turned_away: false,
            is_sent_away: false,
            is_read: true,
            was_quiet: false,
        }
    }
}

/// What a worker has at the end of a turn, when it answers.
pub struct Served<'a> {
    pub state: &'a ConfigState,
    /// The certificates of its HTTPS listener.
    pub shown: Option<&'a Present>,
    /// What time it is, by when it has heard everybody, and since when it was told to leave, if
    /// it was.
    pub now: Instant,
    pub heard_until: Instant,
    pub told: Option<Instant>,
}

pub struct Visitor {
    pub address: SocketAddr,
    /// The last process that had been launched when it came.
    pub last_launch: u32,
    /// The worker that accepted it.
    pub worker: Option<u32>,
    /// That one was told to remove the listener before it gave it a session, or to leave if this
    /// is the one of TCP.
    pub is_turned_away: bool,
    /// Its listener is no more.
    remains: Option<Rc<Remains>>,
    /// What it says and hears goes through TLS, if it came to the HTTPS listener.
    tls: Option<Handshake>,
    /// How much its worker has read there, and when it read the last of it.
    heard: Option<(usize, Instant)>,
    /// That one was told to leave, and waits for the end of the handshake.
    is_awaited: bool,
    /// Its session, if it came to the TCP listener and has one.
    pub tunnel: Option<Tunnel>,
    /// The worker has to end that session, or to give it none: there is no server for it, or
    /// the time of those who are there when the worker leaves is over ([`PATIENCE`] for a
    /// handshake).
    pub is_sent_away: bool,
    voice: Box<dyn Endpoint>,
    pub is_http2: bool,
    /// Its worker was told to leave before it asked for the last time.
    pub is_late: bool,
    /// How many questions it asked.
    asked: u32,
    /// How many bytes it sent.
    sent: usize,
    /// The same when its worker began its last turn.
    arrived: usize,
    /// This one had then been told to leave, and had read all of it and owed nothing.
    is_idle: bool,
    /// At the end of that turn, this one had no time left for another question (HTTP/1.1).
    is_out_of_time: bool,
    pub questions: Vec<Question>,
    /// The stream of the last one that its worker read.
    last_read: u32,
    /// Its worker read one.
    has_asked: bool,
    /// Over HTTP/2, its worker has to tell it that it leaves.
    has_to_know: bool,
    /// What its worker said of that (GOAWAY).
    farewell: Option<u32>,
    /// When it had its last answer, or its worker learnt that it does not want one any more.
    answered: Option<Instant>,
    /// When its worker last read a question of it, or it last heard a piece of an answer. Its
    /// silence counts from then on: that it does not want an answer any more changes nothing.
    moved: Option<Instant>,
    /// The servers that it had a page of.
    known: BTreeSet<SocketAddr>,
    /// It keeps its connection, to ask something else.
    stays: bool,
    /// It left without its answer.
    pub has_given_up: bool,
    /// Its worker began a turn with a session for it, and had nothing left to do for it.
    is_done: bool,
}

impl Visitor {
    /// Somebody who comes to the listener at `address`, on a street where `last_launch` is the
    /// number of the last process that was launched.
    pub fn new(address: SocketAddr, last_launch: u32, rng: &mut Rng) -> Visitor {
        let is_secured = address == SECURED;
        let is_http2 = is_secured && rng.chance(2, 3);
        let voice: Box<dyn Endpoint> = if is_http2 {
            let voice = Http2::new(Kind::Response, Settings::default(), Style::default());
            Box::new(voice.over_tls())
        } else {
            Box::new(Http1::new(Kind::Response))
        };
        Visitor {
            address,
            last_launch,
            worker: None,
            is_turned_away: false,
            remains: None,
            tls: is_secured.then(|| Handshake::draw(rng, is_http2)),
            heard: None,
            is_awaited: false,
            tunnel: None,
            is_sent_away: false,
            voice,
            is_http2,
            is_late: false,
            asked: 0,
            sent: 0,
            arrived: 0,
            is_idle: false,
            is_out_of_time: false,
            questions: Vec::new(),
            last_read: 0,
            has_asked: false,
            has_to_know: false,
            farewell: None,
            answered: None,
            moved: None,
            known: BTreeSet::new(),
            stays: false,
            has_given_up: false,
            is_done: false,
        }
    }

    /// What it waits for.
    pub fn waits(&self) -> impl Iterator<Item = &Question> {
        let asked = self.questions.iter().filter(|_| !self.has_given_up);
        asked.filter(|question| question.is_open())
    }

    /// Whether it can ask something more, on this `connection`.
    pub fn may_ask(&self, connection: &ConnectionView) -> bool {
        let may = self.room() > 0 && self.farewell.is_none();
        may && connection.held && !connection.send_ended && !connection.peer_ended
    }

    /// How many questions more it can have at once.
    fn room(&self) -> usize {
        let most = if self.is_http2 { STREAMS } else { 1 };
        most - self.questions.len()
    }

    /// How many pages it asks for, when it has something to ask.
    pub fn needs(&self, rng: &mut Rng) -> usize {
        1 + rng.below(self.room() as u64) as usize
    }

    /// It asks for a page, on the connection `id` of a `network`. The question has this `number`.
    pub fn asks(
        &mut self,
        network: &SimNetwork,
        id: ConnectionId,
        number: usize,
        rng: &mut Rng,
    ) -> Event {
        // Somebody who named a server to the TLS of the worker mostly wants this one.
        let named = self.tls.as_ref().map(|tls| tls.name);
        let named = named.filter(|_| rng.chance(1, 2));
        let host = named.unwrap_or_else(|| *rng.pick(&HOSTNAMES).expect("not empty"));
        let is_slow = rng.chance(1, if self.is_http2 { 2 } else { 4 });
        let pace = if is_slow { "slow" } else { "fast" };
        // Over HTTP/1.1, the answers come in the order of the questions.
        let stream = self.asked * 2 + 1;
        let stream = if self.is_http2 { stream } else { self.asked };
        self.asked += 1;
        let start = ["GET", &format!("/{number}/{pace}"), "HTTP/1.1"];
        let fields = [("host", host.to_owned())];
        self.voice.head(stream, start, &fields, true);
        self.questions.push(Question::new(number, stream, host));
        self.speaks(network, id);
        let is_brief = !self.is_http2 && self.address != TUNNELS;
        self.stays = rng.chance(if is_brief { 1 } else { 2 }, 3);
        Event::Asked {
            question: number,
            address: self.address,
            host,
            name: self.tls.as_ref().map(|tls| tls.name),
            is_http2: self.is_http2,
            is_regular: self.answered.is_some(),
        }
    }

    /// What it has to say leaves, unless its handshake comes first.
    pub fn speaks(&mut self, network: &SimNetwork, id: ConnectionId) {
        let words: Vec<u8> = self.voice.out().drain(..).collect();
        let (bytes, is_all) = match &mut self.tls {
            Some(tls) => (tls.say(&words), tls.has_said_all()),
            None => (words, true),
        };
        if !bytes.is_empty() {
            let taken = network.send(id, &bytes);
            let is_over = || network.connection(id).ending.is_some();
            assert!(taken == bytes.len() || is_over(), "room for all of it");
            self.sent += taken;
        }
        if is_all {
            for question in &mut self.questions {
                question.sent.get_or_insert(self.sent);
            }
        }
    }

    /// It leaves without the answers that it waits for. Over HTTP/2, it may give up on one of them
    /// only, and stay. Returns the numbers of those that it does not wait for any more.
    pub fn gives_up(
        &mut self,
        network: &SimNetwork,
        id: ConnectionId,
        rng: &mut Rng,
    ) -> Vec<usize> {
        let is_known = |it: &Question| it.is_open() && it.is_read();
        if self.is_http2
            && rng.chance(1, 2)
            && let Some(place) = self.questions.iter().position(is_known)
        {
            self.voice.reset(self.questions[place].stream, CANCEL);
            self.speaks(network, id);
            let question = &mut self.questions[place];
            question.dropped = Some(self.sent);
            return vec![question.number];
        }
        self.has_given_up = true;
        network.reset(id);
        let open = self.questions.iter().filter(|it| it.is_open());
        open.map(|question| question.number).collect()
    }

    /// It has nothing to ask any more.
    pub fn leaves(&mut self, network: &SimNetwork, id: ConnectionId) {
        if network.connection(id).peer_ended {
            return;
        }
        if let Some(tls) = &mut self.tls {
            tls.end();
        }
        self.speaks(network, id);
        network.end(id);
    }

    /// Its worker, whose listener had what `remains`, was told to remove this one.
    pub fn loses_its_listener(&mut self, remains: &Rc<Remains>) {
        self.remains.get_or_insert_with(|| Rc::clone(remains));
        if let Some(tunnel) = &mut self.tunnel {
            tunnel.drain.get_or_insert(remains.drain);
        }
    }

    /// Its worker counts nothing for `cluster` at the end of what is under way.
    pub fn is_told_to_forget(&mut self, cluster: &str) {
        let asked = self.questions.iter_mut();
        let its = asked.map(|question| &mut question.cluster);
        for its in its.chain(self.tunnel.as_mut().map(|it| &mut it.cluster)) {
            its.take_if(|its| its == cluster);
        }
    }

    /// Its worker ended a turn: what it read of this `connection` then, it answers with what it
    /// has (`served`). It has `counted` that much.
    pub fn is_served(
        &mut self,
        connection: &ConnectionView,
        served: &Served<'_>,
        counted: &mut Figures,
    ) {
        if self.address == TUNNELS {
            if self.is_carried(served.state, served.told.map(|told| served.now - told)) {
                counted.opens_a_tunnel();
            }
            if !connection.held
                && let Some(tunnel) = self.tunnel.take()
            {
                counted.answers(tunnel.cluster.as_deref(), None);
            }
            return;
        }
        let is_leaving = served.told.is_some();
        let remains = self.remains.as_deref();
        let drain = match remains {
            Some(remains) => remains.drain,
            None => drain_of(served.state, self.address),
        };
        let is_over = |told| drain.is_none_or(|drain| served.now - told >= drain);
        let is_late = served.told.is_some_and(is_over);
        if let Some(tls) = &mut self.tls {
            if connection.read == self.sent && !self.has_given_up {
                let kept = remains.map(|remains| remains.certificates.as_ref());
                let shown = kept.unwrap_or(served.shown);
                tls.is_read(shown.expect("an HTTPS listener"));
            }
            // Its session has just begun if there is nothing yet.
            let quiet = self.heard.filter(|(read, _)| *read == connection.read);
            let (_, last_word) = *self
                .heard
                .insert(quiet.unwrap_or((connection.read, served.now)));
            if !tls.is_over() {
                if let Some(told) = served.told {
                    // The order came before its turn, and a word is read in one.
                    let heard_until = served.heard_until;
                    let is_late = heard_until - told >= PATIENCE + TICK
                        || heard_until - last_word >= PATIENCE;
                    self.is_awaited |= !is_late;
                    self.is_sent_away = is_late;
                    self.is_done |= is_late;
                    sometimes!(is_late, CUT_IN_HANDSHAKE);
                }
                return;
            }
        }
        self.has_to_know |= is_leaving && self.is_http2;
        let has_read = |sent: Option<usize>| sent.is_some_and(|sent| sent <= connection.read);
        let is_dropped = |question: &mut Question| has_read(question.dropped);
        for question in self.questions.extract_if(.., is_dropped) {
            counted.answers(question.cluster.as_deref(), None);
            self.answered = Some(served.now);
            if let Some(Answer::Page(servers)) = question.due {
                self.known.extend(servers);
            }
        }
        for place in 0..self.questions.len() {
            // The worker may have a connection for each of the others.
            let others = self.questions.iter().filter_map(|it| match &it.due {
                Some(Answer::Page(servers)) => Some(servers),
                _ => None,
            });
            let known: BTreeSet<_> = others.flatten().chain(&self.known).copied().collect();
            let question = &mut self.questions[place];
            if !question.is_read() && has_read(question.sent) {
                // They all have the same path, so there is one at most.
                let is_for = |front: &&HttpFrontend| front.hostname == question.host;
                let front = match remains {
                    Some(remains) => remains.fronts.iter().find(is_for),
                    None => fronts_at(served.state, self.address).find(is_for),
                };
                let is_for_another = |tls: &Handshake| !tls.is_for(question.host);
                let due = if self.tls.as_ref().is_some_and(is_for_another) {
                    sometimes!(true, MISDIRECTED);
                    Answer::Refusal(421)
                } else {
                    answer_of(served.state, front, &known)
                };
                let is_routed = !matches!(due, Answer::Refusal(401 | 404 | 421));
                let front = front.filter(|_| is_routed);
                let cluster = front.and_then(|front| front.cluster_id.as_deref());
                question.cluster = cluster.map(str::to_owned);
                question.due = Some(due);
                self.last_read = question.stream;
                self.moved = Some(served.now);
                self.has_asked = true;
                counted.reads();
                sometimes!(self.is_awaited, AWAITED);
            }
            question.is_last |= is_leaving && !question.is_served;
        }
        if !self.has_asked || self.is_http2 {
            return;
        }
        // What it asked before the turn is for this worker, however late it is.
        let has_come = |sent: usize| sent <= self.arrived;
        let is_owed = |it: &Question| it.is_read() || it.sent.is_some_and(has_come);
        self.is_out_of_time = is_late;
        self.is_sent_away = is_late && !self.questions.iter().any(is_owed);
        self.is_done |= self.is_sent_away && self.is_idle;
        sometimes!(self.is_sent_away && self.is_idle && drain.is_some(), LET_GO);
    }

    /// Whether its worker waits for the next question of it, and for nothing else. The first one
    /// has another rule ([`PATIENCE`]), and so has HTTP/2.
    pub fn may_ask_again(&self) -> bool {
        let has_none = !self.questions.iter().any(Question::is_read);
        self.address != TUNNELS && !self.is_http2 && self.has_asked && has_none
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
            let drain = tunnel.drain.unwrap_or_else(|| drain_of(state, TUNNELS));
            let is_late = drain.is_none_or(|drain| since >= drain);
            sometimes!(is_late && drain.is_some(), CUT_OFF);
            self.is_sent_away |= is_late;
        }
        self.is_done |= self.is_sent_away;
        for question in &mut self.questions {
            let servers = tunnel.servers.clone().expect("it has called one");
            question.due = Some(Answer::Page(servers));
        }
        false
    }

    /// Its worker begins a turn, and learns in this one that it left, if it did. A worker that
    /// `is_leaving` has nothing more to do for somebody who has all the answers, once it does
    /// not wait for another question either.
    pub fn begins_a_turn(&mut self, connection: &ConnectionView, is_leaving: bool) {
        let has_left = self.has_given_up || connection.peer_ended;
        let is_over = if self.address == TUNNELS {
            // It hears nothing before the server that it called answers.
            has_left && (self.tunnel.as_ref()).is_some_and(|it| it.servers.is_some())
        } else {
            has_left || (is_leaving && !self.may_ask_again() && self.questions.is_empty())
        };
        let is_inside = connection.held && !connection.is_outside();
        self.arrived = self.sent;
        self.is_idle =
            is_leaving && is_inside && self.may_ask_again() && connection.read == self.sent;
        self.is_done = is_over && is_inside;
    }

    /// Whether its worker keeps this `connection` for nobody at the end of a turn. Over HTTP/2,
    /// it ends its side, and waits for the visitor to end the other one.
    pub fn is_kept_for_nothing(&self, connection: &ConnectionView) -> bool {
        let is_ending = self.is_http2 && connection.send_ended && !connection.peer_ended;
        self.is_done && !is_ending
    }

    /// It received `bytes` at the time `now`, and nothing comes behind if the connection
    /// `is_over`. Returns the questions that have their answer. `number` is for one that nobody
    /// asked.
    pub fn hears(
        &mut self,
        bytes: &[u8],
        is_over: bool,
        now: Instant,
        number: &mut usize,
    ) -> Vec<Question> {
        let bytes = match &mut self.tls {
            Some(tls) => Cow::Owned(tls.hear(bytes, now)),
            None => Cow::Borrowed(bytes),
        };
        self.voice.receive(&bytes);
        let mut answered = Vec::new();
        while let Some(word) = self.voice.next(&|_, _| false).expect("HTTP") {
            let (stream, part) = match word {
                Word::Part(stream, part) => (stream, part),
                Word::GoAway(last, code) => {
                    self.is_told_the_last(last, code, now);
                    continue;
                }
                Word::Reset(stream, code) => panic!("stream {stream} is reset ({code})"),
            };
            let place = self.questions.iter().position(|it| it.stream == stream);
            let place = place.unwrap_or_else(|| {
                // It kept quiet for too long, and the worker tells it to leave.
                let is_told = !self.is_http2 && self.address != TUNNELS && self.is_quiet(now);
                assert!(is_told, "nobody asked for this");
                let mut question = Question::new(*number, stream, "");
                question.due = Some(Answer::Refusal(408));
                *number += 1;
                self.questions.push(question);
                self.questions.len() - 1
            });
            self.moved = Some(now);
            let question = &mut self.questions[place];
            match part {
                Part::Head(head) => {
                    let is_last = head.field("connection") == Some("close");
                    assert!(
                        is_last || !question.is_last || self.is_http2,
                        "it can ask again: {question:?}"
                    );
                    self.stays &= !is_last;
                    question.status = Some(head.status());
                }
                Part::Body(bytes) => question.page.extend(bytes),
                Part::End(_) => answered.push(self.questions.remove(place)),
            }
        }
        let is_told = self.farewell.is_some() || !self.has_to_know;
        assert!(
            is_told || is_over,
            "it does not know that its worker leaves"
        );
        // A page of HTTP/1.1 may end with the connection.
        let has_status = |question: &mut Question| question.status.is_some();
        if is_over && !self.is_http2 && self.questions.last_mut().is_some_and(has_status) {
            let is_whole = self.voice.close();
            answered.extend(self.questions.pop_if(|_| is_whole));
        }
        answered
    }

    /// Whether it has asked nothing for as long as a listener lets it.
    fn is_quiet(&self, now: Instant) -> bool {
        let quiet = self.moved.map(|since| now - since);
        self.questions.is_empty() && quiet >= Some(QUIET)
    }

    /// It has an answer at the time `now`, which is the page of `server` if there is one.
    pub fn has_answer(&mut self, server: Option<SocketAddr>, now: Instant) {
        self.answered = Some(now);
        self.known.extend(server);
        if let Some(tunnel) = &mut self.tunnel {
            tunnel.servers = Some(server.into_iter().collect());
        }
    }

    /// Its worker lives at the time `now`. In `haste`, it does not take its time
    /// ([`Handshake::goes_on`]).
    pub fn takes_its_time(&mut self, now: Instant, haste: bool) {
        if let Some(tls) = &mut self.tls {
            tls.goes_on(now, haste);
        }
    }

    /// When it says the last word of its handshake, if it takes its time.
    pub fn next_word(&self) -> Option<Instant> {
        let tls = self.tls.as_ref().filter(|_| !self.has_given_up);
        tls.and_then(|tls| tls.hesitates)
    }

    /// It does what it has to.
    pub fn goes_on(&mut self, network: &SimNetwork, id: ConnectionId) {
        self.speaks(network, id);
        // Once it knows that the worker leaves, it waits for the end.
        if self.questions.is_empty() && !self.stays && self.farewell.is_none() {
            self.leaves(network, id);
        }
    }

    /// Its `connection` is over at the time `now`. Returns what it misses.
    pub fn is_cut(&mut self, connection: &ConnectionView, now: Instant) -> Vec<Loss> {
        let was_quiet = self.moved.is_some_and(|since| now - since >= QUIET);
        let is_secured = self.tls.as_ref().is_some_and(Handshake::is_over);
        let loss = |question: Option<&Question>| Loss {
            question: question.map(|question| question.number),
            address: self.address,
            worker: self.worker,
            is_turned_away: self.is_turned_away,
            // Once the handshake is over, it has to be told the end, whatever the time.
            is_sent_away: self.is_sent_away && (question.is_some() || !is_secured),
            is_read: self.address == TUNNELS || question.is_none_or(Question::is_read),
            was_quiet,
        };
        let open = self.questions.iter().filter(|it| it.is_open());
        let mut losses: Vec<Loss> = open.map(|question| loss(Some(question))).collect();
        // Whoever stays may keep quiet for a while, but over HTTP/2. If the worker leaves, that
        // while may be over in the turn of the last answer, which does not say so when the server
        // had sent it before. A session of TLS ends with a word (`close_notify`), so that nobody
        // takes what came for all there was. One of HTTP/2 ends with the last question that the
        // worker looked at.
        let has_time = !was_quiet && !self.is_out_of_time;
        let may_stay = self.stays && self.answered.is_some() && has_time;
        let is_unsaid = match &mut self.tls {
            Some(tls) => {
                let is_told = !self.is_http2 || self.farewell == Some(self.last_read);
                !tls.is_told_the_end() || !is_told || (may_stay && !self.is_http2)
            }
            None => may_stay,
        };
        if losses.is_empty() && is_unsaid && !connection.peer_ended {
            losses.push(loss(None));
        }
        self.questions.clear();
        losses
    }

    /// Its worker says that it looks at no question behind the one of the stream `last`.
    fn is_told_the_last(&mut self, last: u32, code: u32, now: Instant) {
        assert_eq!(code, 0, "the worker reports an error");
        assert!(self.has_to_know || self.is_quiet(now), "it can ask again");
        // A worker that leaves says it a first time as soon as it knows.
        let is_first = self.has_to_know && self.farewell.is_none();
        let open = self.questions.iter().filter(|it| it.is_open());
        sometimes!(is_first && open.count() > 1, ANSWERS_ALL);
        let right = if is_first { SOON } else { self.last_read };
        assert_eq!(last, right, "the last one that it answers");
        self.farewell = Some(last);
    }
}
