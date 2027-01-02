//! A simulated worker: a link with the main process that goes wrong, and behind it the worker
//! of production (`real.rs`), which does the orders. The rule here says what it makes of each
//! ([`Worker::apply`]), and it is held to that.
//!
//! Its visitors (`traffic.rs`) keep a worker from leaving, and so does one more client, for
//! as long as the simulation says.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File},
    io::ErrorKind,
    net::SocketAddr,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    time::{Duration, Instant},
};

use mio::{Interest, Poll, Token, unix::SourceFd};
use moonpool_walk::sometimes;
use sozu::command::{server::WorkerId, system::WorkerLaunch};
use sozu_command_lib::{
    channel::{Channel, ChannelStream},
    proto::command::{
        ClusterHashes, Event, EventKind, FilteredMetrics, ListenerHandoff, ListenerType,
        MetricDetail, MetricDetailTransition, QueryMetricsOptions, Request, ResponseContent,
        ResponseStatus, ServerConfig, WorkerMetricDetailStatus, WorkerRequest, WorkerResponse,
        filtered_metrics::Inner, request::RequestType, response_content::ContentType,
    },
    ready::Ready,
    response::Backend,
    scm_socket::{Listeners, ScmSocket, ScmSocketError, validate_listener_batch},
    state::{ConfigState, StateError},
};
use sozu_proto::metrics::LEASE_TTL_DEFAULT;
use sozu_runtime_moonpool::net::ConnectionId;

use crate::{
    COUNTED, FINISHED, READ_AT_LAST, TAKEN_BACK,
    metrics::Figures,
    network::Doors,
    objects::{
        Listener, active_listeners, assert_same, hashes, label, listened_at, listener_of,
        listeners, rules,
    },
    real::Real,
    world::parts_of,
};

/// The end of a process, as its parent sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Exit {
    Running,
    /// Its sockets are closed since then, and it is not waitable yet.
    Underway {
        since: Duration,
    },
    Done,
}

/// The listening sockets that go from one process to another.
pub type Sockets = BTreeMap<Listener, OwnedFd>;

/// Listening sockets by what the kernel calls them, whatever the descriptors that name them.
pub type Identities = BTreeMap<Listener, u64>;

/// Own the sockets that a new worker is given.
pub fn own(listeners: Listeners) -> Sockets {
    let kinds = [
        (ListenerType::Http, listeners.http),
        (ListenerType::Https, listeners.tls),
        (ListenerType::Tcp, listeners.tcp),
        (ListenerType::Udp, listeners.udp),
    ];
    let sockets = kinds.into_iter().flat_map(|(kind, entries)| {
        entries.into_iter().map(move |(key, fd)| {
            // SAFETY: the launch owns the descriptors that it is given, and nobody
            // else names them.
            ((kind as i32, key), unsafe { OwnedFd::from_raw_fd(fd) })
        })
    });
    sockets.collect()
}

/// What the kernel calls the socket that a descriptor names.
pub fn identity(socket: &OwnedFd) -> u64 {
    let socket = File::from(socket.try_clone().expect("an open socket"));
    socket.metadata().expect("an open socket").ino()
}

pub fn identities(sockets: &Sockets) -> Identities {
    sockets
        .iter()
        .map(|(listener, socket)| (listener.to_owned(), identity(socket)))
        .collect()
}

/// Listening sockets by type, as a message has them. `number` says how each is named.
fn by_type<T>(sockets: &BTreeMap<Listener, T>, number: impl Fn(&T) -> RawFd) -> Listeners {
    let mut listeners = Listeners::default();
    for ((kind, key), socket) in sockets {
        let kind = ListenerType::try_from(*kind).expect("a type of listener");
        let entries = match kind {
            ListenerType::Http => &mut listeners.http,
            ListenerType::Https => &mut listeners.tls,
            ListenerType::Tcp => &mut listeners.tcp,
            ListenerType::Udp => &mut listeners.udp,
        };
        entries.push((key.to_owned(), number(socket)));
    }
    listeners
}

/// How far a worker is that gives its listening sockets in several messages.
struct Handoff {
    id: String,
    /// What it has yet to give.
    left: Identities,
    /// How many messages it sent.
    sent: u32,
    /// It sent the empty one that ends them.
    is_whole: bool,
}

/// How many descriptors of this process name each socket. Linux tells it.
pub fn open_sockets() -> Option<BTreeMap<u64, usize>> {
    let mut open = BTreeMap::new();
    for descriptor in fs::read_dir("/proc/self/fd").ok()?.flatten() {
        // It reads `socket:[1234]`. Another thread may have closed it since.
        let target = fs::read_link(descriptor.path()).unwrap_or_default();
        let socket = target
            .to_str()
            .and_then(|target| target.strip_prefix("socket:["));
        if let Some(socket) = socket.and_then(|socket| socket.strip_suffix(']')) {
            *open.entry(socket.parse().expect("a number")).or_default() += 1;
        }
    }
    Some(open)
}

/// Which listening sockets are still open, even if they only wait unread between two processes.
/// Linux takes a socket out of an epoll with its last descriptor, and tells what is left.
///
/// `/proc/net/udp` has them too, but Linux gives it in several parts: when somebody else closes a
/// socket in between, it may leave out one that is open.
pub struct OpenSockets(Poll);

impl OpenSockets {
    pub fn new() -> OpenSockets {
        OpenSockets(Poll::new().expect("an epoll"))
    }

    /// Follow `socket`, which has just been opened.
    pub fn follow(&self, socket: &OwnedFd) {
        let name = usize::try_from(identity(socket)).expect("a system of 64 bits");
        let mut source = SourceFd(&socket.as_raw_fd());
        let registry = self.0.registry();
        let is_new = registry.register(&mut source, Token(name), Interest::READABLE);
        is_new.expect("a new socket");
    }

    /// Those that are open, by what the kernel calls them. `None` if the system does not tell.
    pub fn list(&self) -> Option<BTreeSet<u64>> {
        let epoll = self.0.as_raw_fd();
        let followed = fs::read_to_string(format!("/proc/self/fdinfo/{epoll}")).ok()?;
        // One reads `tfd: 5 events: 80002001 data: 61af pos:0 ino:61af sdev:8`.
        let sockets = followed.lines().filter_map(|line| line.split_once("data:"));
        let names = sockets.map(|(_, socket)| {
            let name = socket.split_whitespace().next().expect("its name");
            u64::from_str_radix(name, 16).expect("a number")
        });
        Some(names.collect())
    }
}

/// What a worker says of an order.
pub type Outcome = Result<Option<ResponseContent>, String>;

/// The order to stop once its sessions are over.
#[derive(Debug)]
pub struct Draining {
    pub order: String,
    /// It says so when it leaves.
    pub says_so: bool,
    /// One of its sessions never ends.
    pub is_endless: bool,
    /// It had visitors when it was told to stop.
    pub has_visitors: bool,
}

/// What a worker is to tell of a backend that was removed.
struct Owed {
    event: Event,
    /// The connections to it. It says nothing before they are over.
    connections: BTreeSet<ConnectionId>,
    /// The same for the flows, each by the address that the worker speaks from.
    flows: BTreeSet<SocketAddr>,
    /// The visitors that the worker had. A session remembers the backends that it used, even
    /// once it has no connection to them, so this can wait until they left.
    visitors: BTreeSet<ConnectionId>,
    /// When the last one left.
    since: Option<Instant>,
}

/// The order of a client that a worker collect more metrics.
struct Lease {
    /// The process and the session of that client. No other one can renew it.
    holder: (Option<i32>, Option<String>),
    until: Instant,
}

/// How late a worker can notice that a lease is over (`tick_metric_detail_leases`,
/// `crates/proto/src/server.rs`).
const LEASE_DELAY: Duration = Duration::from_secs(6);
/// How long a worker can sleep on something to tell. The sessions queue it, and it goes to the
/// main process when the next turn begins (`Worker::turn`, `crates/proto/src/server.rs`).
const EVENT_DELAY: Duration = Duration::from_secs(1);

pub struct Worker {
    pub id: WorkerId,
    /// The main process that launched it.
    pub parent: u32,
    /// It treats an order at one step out of this many.
    pub pace: u64,
    /// The one of production, from its first order until it leaves its event loop.
    real: Option<Real>,
    /// What that one is launched with.
    config: ServerConfig,
    network: Doors,
    /// The sockets that it was given and that nobody uses before it starts.
    inherited: Sockets,
    pub state: ConfigState,
    /// `None` once the process has left.
    channel: Option<Channel<WorkerResponse, WorkerRequest>>,
    scm: Option<UnixStream>,
    /// Those that it listens on. Until it starts, those that it was given.
    pub sockets: Identities,
    /// The sockets that it gave back, for the worker that replaces it.
    pub returned: Option<Identities>,
    /// Every socket that it sent to the main process.
    pub given: BTreeSet<u64>,
    /// The last task by which the main process has it listen.
    pub told_to_listen: Option<usize>,
    /// The handoff that gave it its sockets, if they came in several messages.
    pub heir_of: Option<String>,
    /// The sockets that it has so far, until it has them all.
    awaited: Option<Sockets>,
    /// The handoff of its own sockets.
    handoff: Option<Handoff>,
    /// The handoff for which it holds its sockets, and accepts nothing on them.
    pub paused: Option<String>,
    /// The listeners that it was asked to open, and did not.
    pub closed: BTreeSet<Listener>,
    pub inbox: VecDeque<WorkerRequest>,
    /// The entries of `History::entries` that the main process has yet to send it, in
    /// order.
    pub due: VecDeque<usize>,
    /// The orders that it did, and said so.
    pub done: BTreeSet<String>,
    /// The orders that it will never answer.
    pub swallowed: BTreeSet<String>,
    /// It did not tell whether it is done with the last order of an upgrade, and the main
    /// process has not heard of it since.
    pub is_silent: bool,
    /// It answered something that the main process has not read.
    pub has_answered: bool,
    /// The order it said that it was at work on.
    pub unfinished: Option<(String, Outcome)>,
    pub draining: Option<Draining>,
    /// The order to stop that it answered with `Ok`. It reads and says nothing more, and
    /// one that is replaced can take a while to leave.
    pub finished: Option<String>,
    /// The main process that runs has read that answer.
    pub is_known_to_have_finished: bool,
    /// The order to leave its place to another worker.
    pub farewell: Option<String>,
    /// It wrote something that the main process has not read.
    pub has_spoken: bool,
    /// The events that it told of, each with its number in the place of a cluster.
    pub events: Vec<Event>,
    /// How many of them the main process had read when its last turn ended.
    pub events_read: usize,
    /// The main process closed its link with it while it ran, and reads nothing more of it.
    pub is_cut_off: bool,
    owed: Vec<Owed>,
    /// Its visitors were not served to the end.
    pub is_cut_short: bool,
    /// The listeners that its proxies have, whatever its configuration says.
    listeners: BTreeSet<Listener>,
    /// The metrics that it collects (`MetricDetail`), as it told last.
    level: i32,
    /// The order of a client that it collect more of them.
    lease: Option<Lease>,
    /// The changes of that which are not on the trail yet, each with the number of its
    /// event.
    pub levels: VecDeque<(usize, MetricDetailTransition)>,
    /// It runs, and does nothing more.
    pub is_frozen: bool,
    /// It did all that it was asked, in time.
    pub is_sound: bool,
    pub is_ready: bool,
    pub has_started: bool,
    pub exit: Exit,
    /// The main process ended it.
    pub is_killed: bool,
    /// How long the kernel takes to end it.
    pub agony: Duration,
    pub is_reaped: bool,
    /// Closed when the process has ended, for those who watch it.
    pub watched_by: Vec<UnixStream>,
}

impl Worker {
    /// The process that the main process of the generation `parent` launches. It is given
    /// the `inherited` sockets at once, or in the messages of a handoff.
    pub fn launch(
        launch: &WorkerLaunch<'_>,
        parent: u32,
        channel: Channel<WorkerResponse, WorkerRequest>,
        scm: UnixStream,
        inherited: Option<Sockets>,
        network: Doors,
    ) -> Worker {
        let handoff = launch.paused_transfer.map(str::to_owned);
        let mut worker = Worker {
            id: launch.id,
            parent,
            pace: 1,
            real: None,
            config: ServerConfig {
                listener_scm_batches: handoff.as_ref().map(|_| true),
                paused_listener_transfer: handoff.to_owned(),
                ..launch.config.into()
            },
            network,
            inherited: Sockets::new(),
            state: launch.state.clone(),
            channel: Some(channel),
            scm: Some(scm),
            sockets: Identities::new(),
            returned: None,
            given: BTreeSet::new(),
            told_to_listen: None,
            heir_of: handoff.to_owned(),
            awaited: handoff.as_ref().map(|_| Sockets::new()),
            handoff: None,
            paused: handoff,
            closed: BTreeSet::new(),
            inbox: VecDeque::new(),
            due: VecDeque::new(),
            done: BTreeSet::new(),
            swallowed: BTreeSet::new(),
            is_silent: false,
            has_answered: false,
            unfinished: None,
            draining: None,
            finished: None,
            is_known_to_have_finished: false,
            farewell: None,
            has_spoken: false,
            events: Vec::new(),
            events_read: 0,
            is_cut_off: false,
            owed: Vec::new(),
            is_cut_short: false,
            listeners: BTreeSet::new(),
            level: MetricDetail::DetailCluster.into(),
            lease: None,
            levels: VecDeque::new(),
            is_frozen: false,
            is_sound: true,
            is_ready: false,
            has_started: false,
            exit: Exit::Running,
            is_killed: false,
            agony: Duration::ZERO,
            is_reaped: false,
            watched_by: Vec::new(),
        };
        if let Some(inherited) = inherited {
            worker.inherit(inherited);
        }
        worker
    }

    fn inherit(&mut self, sockets: Sockets) {
        self.sockets = identities(&sockets);
        self.inherited = sockets;
    }

    /// The one of production starts, and does its first `order`. It listens for each
    /// listener that accepts traffic: on the socket that it was given, or on a new one.
    fn start(&mut self, order: &WorkerRequest, now: Instant) {
        let given = std::mem::take(&mut self.inherited);
        let given = by_type(&given, |socket| socket.as_raw_fd());
        let messages = if self.heir_of.is_some() {
            let mut messages = given.into_batches().expect("short names");
            messages.push(Listeners::default());
            messages
        } else {
            vec![given]
        };
        let config = self.config.to_owned();
        let network = self.network.clone();
        let real = Real::start(config, &self.state, &messages, network, order, now);
        self.real = Some(real);
        self.has_started = true;
        for (listener, is_active) in listeners(&self.state) {
            if is_active {
                self.listen(listener.to_owned());
            }
            self.listeners.insert(listener);
        }
    }

    /// The rule: it listens there, on the socket that the one of production opened unless it
    /// had one.
    fn listen(&mut self, listener: Listener) {
        if self.sockets.contains_key(&listener) {
            return;
        }
        let known: BTreeSet<u64> = self.sockets.values().copied().collect();
        let open = self.real.as_ref().map(Real::open).unwrap_or_default();
        let mut opened = open
            .into_iter()
            .filter(|(socket, key)| !known.contains(socket) && key.as_ref() == Some(&listener.1));
        let Some((socket, _)) = opened.next() else {
            panic!("worker {} opens no socket for {listener:?}", self.id);
        };
        self.sockets.insert(listener, socket);
    }

    /// Whether it accepts traffic on the interface of a crowd, which this machine does not
    /// have. The main process sees that, unless the sockets take several messages.
    pub fn is_in_crowd(&self) -> bool {
        let mut listeners = self.sockets.keys();
        listeners.any(|(_, key)| key.interface.is_some())
    }

    /// Whether it waits for the sockets of the worker that it replaces, and does nothing
    /// before.
    pub fn awaits_sockets(&self) -> bool {
        self.awaited.is_some()
    }

    /// Whether it accepts the traffic of the worker that gave it its sockets in several
    /// messages.
    pub fn has_taken_over(&self) -> bool {
        self.heir_of.is_some() && self.paused.is_none()
    }

    /// Read the sockets that the main process sent since the last time. Returns them all
    /// once the empty message has come.
    pub fn receive_sockets(&mut self) -> Option<Identities> {
        let mut awaited = self.awaited.take()?;
        let scm = ScmSocket {
            blocking: false,
            ..self.scm()
        };
        loop {
            match scm.receive_listener_batch() {
                Ok(message) if message.is_empty() => {
                    self.inherit(awaited);
                    return Some(self.sockets.to_owned());
                }
                Ok(message) => {
                    for (listener, socket) in own(message) {
                        let twice = awaited.insert(listener, socket);
                        assert!(twice.is_none(), "worker {} gets a socket twice", self.id);
                    }
                }
                Err(ScmSocketError::ReceiveIo(error)) if error.kind() == ErrorKind::WouldBlock => {
                    self.awaited = Some(awaited);
                    return None;
                }
                Err(error) => panic!("worker {} does not get its sockets: {error}", self.id),
            }
        }
    }

    fn scm(&self) -> ScmSocket {
        let scm = self.scm.as_ref().expect("a running worker").as_raw_fd();
        ScmSocket::new(scm).expect("an open socket")
    }

    pub fn is_running(&self) -> bool {
        self.exit == Exit::Running
    }

    /// Whether the main process had already killed it at the time `now`.
    pub fn was_killed_before(&self, now: Duration) -> bool {
        self.is_killed && !matches!(self.exit, Exit::Underway { since } if since >= now)
    }

    pub fn leave(&mut self, now: Duration) {
        self.is_cut_short |= self.real.take().is_some();
        self.channel = None;
        self.scm = None;
        self.inherited.clear();
        self.sockets.clear();
        self.awaited = None;
        self.exit = Exit::Underway { since: now };
    }

    /// Read what the main process wrote. Returns the new orders, and whether no more
    /// can come.
    pub fn read(&mut self) -> (Vec<WorkerRequest>, bool) {
        let Some(channel) = &mut self.channel else {
            return (Vec::new(), true);
        };
        let orders = read_all(channel);
        self.inbox.extend(orders.iter().cloned());
        (orders, channel.readiness.is_hup())
    }

    /// Whether it runs, and will never answer `order`.
    pub fn has_swallowed(&self, order: &str) -> bool {
        let is_endless = |draining: &Draining| draining.is_endless && draining.order == order;
        self.is_running()
            && (self.is_frozen
                || self.swallowed.contains(order)
                || self.draining.as_ref().is_some_and(is_endless))
    }

    /// Accept nothing more, and leave once the sessions are over.
    pub fn drain(&mut self, draining: Draining) {
        self.handoff = None;
        self.sockets.clear();
        self.draining = Some(draining);
    }

    /// The one of production stops at the time `now`, as `order` says. It answers at once
    /// only if it leaves without its client.
    pub fn stop(&mut self, order: &WorkerRequest, now: Instant) {
        let is_hard = matches!(order.content.request_type, Some(RequestType::HardStop(_)));
        self.is_cut_short |= is_hard;
        let answer = is_hard.then_some(Ok(None));
        assert_eq!(self.ask(order, now), answer, "worker {} stops", self.id);
        assert_eq!(self.real.is_none(), is_hard, "worker {} stops", self.id);
    }

    /// The last client leaves at the time `now`. The one of production is done with the
    /// last order to stop, as `draining` says.
    pub fn lose_client(&mut self, draining: &Draining, now: Instant) {
        self.live(now, Some(0));
        self.real.as_mut().expect("a worker at work").lose_client();
        let answer = self.hear(&draining.order);
        assert_eq!(answer, Some(Ok(None)), "worker {} stops", self.id);
        assert!(self.real.is_none(), "worker {} stays", self.id);
        sometimes!(draining.has_visitors, FINISHED);
    }

    /// How many visitors it has.
    pub fn visitors(&self) -> usize {
        (self.real.as_ref()).map_or(0, |real| real.visitors().len())
    }

    /// The listeners among the `wanted` ones on which it should listen once it has started,
    /// and does not. It said so of those that it could not open.
    pub fn missing(&self, wanted: &BTreeSet<Listener>) -> BTreeSet<Listener> {
        if !self.has_started {
            return BTreeSet::new();
        }
        let mut missing = active_listeners(&self.state);
        missing.retain(|listener| {
            wanted.contains(listener)
                && !self.sockets.contains_key(listener)
                && !self.closed.contains(listener)
        });
        missing
    }

    /// Whether it runs, but only because it has yet to leave: it said that it is done with
    /// the order that has it replaced, and accepts nothing.
    pub fn lingers(&self) -> bool {
        self.is_running()
            && self.finished.is_some()
            && self.finished == self.farewell
            && self.sockets.is_empty()
            && self.handoff.is_none()
            && self.draining.is_none()
            && self.unfinished.is_none()
    }

    /// Whether it still has something to do.
    pub fn is_busy(&self) -> bool {
        let is_leaving = |draining: &Draining| !draining.is_endless;
        self.is_running()
            && !self.is_frozen
            && (!self.inbox.is_empty()
                || self.finished.is_some()
                || self.unfinished.is_some()
                || self.draining.as_ref().is_some_and(is_leaving))
    }

    pub fn answer(&mut self, order: &str, outcome: &Outcome) {
        if outcome.is_ok() {
            self.done.insert(order.to_owned());
        }
        self.has_answered = true;
        self.say(match outcome {
            Ok(None) => WorkerResponse::ok(order),
            Ok(Some(content)) => WorkerResponse::ok_with_content(order, content.to_owned()),
            Err(message) => WorkerResponse::error(order, message),
        });
    }

    /// Say that `order` is in progress.
    pub fn stall(&mut self, order: &str) {
        self.has_answered = true;
        self.say(WorkerResponse {
            id: order.to_owned(),
            status: ResponseStatus::Processing.into(),
            message: String::new(),
            content: None,
        });
    }

    /// Tell of `event`, with its number.
    pub fn tell(&mut self, event: Event) {
        if let Some(change) = &event.metric_detail {
            let number = self.events.len();
            self.levels.push_back((number, change.to_owned()));
        }
        let event = Event {
            cluster_id: Some(self.events.len().to_string()),
            ..event
        };
        self.events.push(event.to_owned());
        self.say(WorkerResponse {
            id: "EVENT".to_owned(),
            status: ResponseStatus::Processing.into(),
            message: String::new(),
            content: Some(ContentType::Event(event).into()),
        });
    }

    fn say(&mut self, response: WorkerResponse) {
        assert!(
            self.finished.is_none(),
            "worker {} has finished, and says {response:?}",
            self.id
        );
        if let Some(channel) = &mut self.channel {
            write(channel, &response);
            self.has_spoken = true;
        }
    }

    /// Whether the main process has closed its end of the socket that the listening sockets
    /// go through. It sends nothing there once the worker has started. If it closed its end
    /// with a message unread, Linux says so once by a reset, and by an end from then on.
    pub fn has_no_taker(&self) -> bool {
        let scm = ScmSocket {
            blocking: false,
            ..self.scm()
        };
        match scm.receive_msg_and_fds(&mut [0]) {
            Ok((length, _)) => length == 0,
            Err(ScmSocketError::ReceiveIo(error)) => error.kind() == ErrorKind::ConnectionReset,
            Err(error) => panic!("worker {} cannot look: {error}", self.id),
        }
    }

    /// Pass a message of listening sockets on to the main process. Returns what the one of
    /// production put there, unless it could not send it.
    fn pass_on(&mut self) -> Result<Identities, String> {
        let real = self.real.as_ref().expect("a worker at work");
        let message = real.sent();
        if self.has_no_taker() {
            assert!(message.is_none(), "worker {} gives to nobody", self.id);
            return Err("nobody takes its sockets".to_owned());
        }
        let message = own(message.expect("a message of listening sockets"));
        let sent = self
            .scm()
            .send_listeners(&by_type(&message, |socket| socket.as_raw_fd()));
        sent.expect("room for the sockets of a message");
        let given = identities(&message);
        self.given.extend(given.values());
        Ok(given)
    }

    /// The rule for a worker that gives its listening sockets to the main process in one
    /// message (`Worker::return_listen_sockets`, `crates/proto/src/server.rs`). It keeps them
    /// if nobody takes them.
    fn return_sockets(&mut self) -> Result<(), String> {
        if self.paused.is_some() {
            return Err("it accepts nothing".to_owned());
        }
        self.handoff = None;
        validate_listener_batch(&by_type(&self.sockets, |_| 0)).map_err(|e| e.to_string())?;
        let given = self.pass_on()?;
        assert_eq!(
            given, self.sockets,
            "worker {} gives other sockets",
            self.id
        );
        self.returned = Some(std::mem::take(&mut self.sockets));
        Ok(())
    }

    /// The rule for one `step` of a handoff in several messages
    /// (`Worker::handle_listener_handoff`, `crates/proto/src/server.rs`).
    fn hand_over(&mut self, step: &ListenerHandoff) -> Result<(), String> {
        let id = &step.transfer_id;
        match (step.prepare, step.batch, step.resume()) {
            (Some(false), None, false) => {
                if self.paused.is_some() || self.draining.is_some() {
                    return Err("it accepts nothing".to_owned());
                }
                self.handoff = Some(Handoff {
                    id: id.to_owned(),
                    left: self.sockets.to_owned(),
                    sent: 0,
                    is_whole: false,
                });
            }
            (None, Some(message), false) => {
                let under_way = self.handoff.take_if(|handoff| {
                    handoff.id == *id && handoff.sent == message && !handoff.is_whole
                });
                let mut handoff = under_way.ok_or("it is not at this message")?;
                let given = self.pass_on()?;
                for (listener, socket) in &given {
                    let left = handoff.left.remove(listener);
                    assert_eq!(left, Some(*socket), "worker {} gives {listener:?}", self.id);
                }
                handoff.sent += 1;
                handoff.is_whole = given.is_empty();
                assert!(
                    !handoff.is_whole || handoff.left.is_empty(),
                    "worker {} does not give {:?}",
                    self.id,
                    handoff.left
                );
                self.handoff = Some(handoff);
            }
            (None, None, false) => {
                let under_way = self
                    .handoff
                    .take_if(|handoff| handoff.id == *id && handoff.is_whole);
                let handoff = under_way.ok_or("it did not give all its sockets")?;
                self.returned = Some(self.sockets.to_owned());
                self.paused = Some(handoff.id);
                // Not even the rest of what it was reading.
                self.check_letters(false);
            }
            (Some(false), None, true) => {
                let under_way = self.handoff.as_ref().map(|handoff| &handoff.id);
                let mut others = self.paused.iter().chain(under_way);
                if self.draining.is_some() || others.any(|other| other != id) {
                    return Err("it is about something else".to_owned());
                }
                self.handoff = None;
                let has_paused = self.paused.take().is_some();
                sometimes!(has_paused && !self.has_taken_over(), TAKEN_BACK);
                let has_read = self.real.as_ref().is_some_and(Real::has_read);
                sometimes!(has_paused && has_read, READ_AT_LAST);
            }
            _ => unreachable!("no main process sends {step:?}"),
        }
        Ok(())
    }

    /// Live until the time `now` of the machine ([`Real::live`]). By itself, the one of
    /// production only tells that a lease is over, and that a backend is out of use.
    pub fn live(&mut self, now: Instant, few: Option<usize>) {
        if !self.is_running() || self.is_frozen {
            return;
        }
        if let Some(real) = &mut self.real {
            real.live(now, few);
            assert_eq!(self.hear(""), None, "worker {} answers nobody", self.id);
            self.check_letters(few.is_none());
            let is_late = |lease: &Lease| lease.until + LEASE_DELAY <= now;
            let keeps = self.lease.as_ref().is_some_and(is_late);
            assert!(!keeps, "worker {} keeps a lease that is over", self.id);
        }
    }

    /// The rule: as long as it accepts nothing, it reads no letter. Otherwise, none waits at its
    /// socket once it `had_time`, not even those that came before.
    fn check_letters(&self, had_time: bool) {
        let real = self.real.as_ref().expect("a worker at work");
        if self.paused.is_some() {
            assert!(!real.has_read(), "worker {} reads a letter", self.id);
        } else if had_time {
            assert_eq!(real.unread(), 0, "letters that worker {} leaves", self.id);
        }
    }

    /// The one of production has counted what it had to.
    pub fn check_accounts(&mut self) {
        if let Some(real) = &mut self.real {
            let [counted, expected] = real.accounts();
            assert_eq!(counted, expected, "what worker {} counted", self.id);
        }
    }

    /// The one of production does `order` at the time `now`, or starts with it. Returns its
    /// answer, if it has one yet.
    fn ask(&mut self, order: &WorkerRequest, now: Instant) -> Option<Outcome> {
        self.live(now, Some(0));
        match &mut self.real {
            Some(real) => real.obey(order),
            None => self.start(order, now),
        }
        self.hear(&order.id)
    }

    /// Read what the one of production said. All goes to the main process, but for its answer
    /// to `order`, which is returned.
    fn hear(&mut self, order: &str) -> Option<Outcome> {
        let real = self.real.as_mut().expect("a worker at work");
        let mut answer = None;
        for response in real.hear() {
            let content = response.content.and_then(|content| content.content_type);
            if let Some(ContentType::Event(event)) = content {
                match &event.metric_detail {
                    Some(change) => self.change_level(change),
                    None => self.is_out_of_use(&event),
                }
                self.tell(event);
                continue;
            }
            assert_eq!(
                response.id, order,
                "worker {} answers another order",
                self.id
            );
            let outcome = match ResponseStatus::try_from(response.status) {
                Ok(ResponseStatus::Processing) => {
                    self.stall(order);
                    continue;
                }
                Ok(ResponseStatus::Ok) => Ok(content.map(ResponseContent::from)),
                _ => Err(response.message),
            };
            assert!(
                answer.replace(outcome).is_none(),
                "worker {} answers {order} twice",
                self.id
            );
        }
        let real = self.real.as_mut().expect("a worker at work");
        if real.is_over {
            self.check_accounts();
            self.real = None;
            self.owed.clear();
            return answer;
        }
        let (now, flows) = (real.now(), real.flows());
        for owed in &mut self.owed {
            let is_there = |flow| flows.contains_key(flow);
            if !owed.visitors.iter().any(|id| real.holds(*id)) && !owed.flows.iter().any(is_there) {
                let since = *owed.since.get_or_insert(now);
                assert!(
                    now <= since + EVENT_DELAY,
                    "worker {} does not say {:?}",
                    self.id,
                    owed.event
                );
            }
        }
        answer
    }

    /// The one of production tells that nobody uses a backend that was removed.
    fn is_out_of_use(&mut self, event: &Event) {
        let real = self.real.as_ref().expect("a worker at work");
        let flows = real.flows();
        let place = self.owed.iter().position(|owed| {
            owed.event == *event
                && !owed.connections.iter().any(|id| real.holds(*id))
                && !owed.flows.iter().any(|flow| flows.contains_key(flow))
        });
        let place = place.unwrap_or_else(|| panic!("worker {} says {event:?}", self.id));
        self.owed.swap_remove(place);
    }

    /// The one of production collects other metrics than before: more of them for a lease,
    /// or less once that one is over.
    fn change_level(&mut self, change: &MetricDetailTransition) {
        let levels = (change.previous_effective, change.effective);
        let (less, more) = (
            MetricDetail::DetailCluster.into(),
            MetricDetail::DetailBackend.into(),
        );
        let expected = if self.level == less {
            (less, more)
        } else {
            (more, less)
        };
        assert_eq!(levels, expected, "worker {} changes its metrics", self.id);
        self.level = change.effective;
        if self.level == less {
            let now = self.now();
            let lease = self.lease.take_if(|lease| lease.until <= now);
            assert!(lease.is_some(), "worker {} ends a lease too early", self.id);
        }
    }

    /// Do `order` at the time `now`, as the one of production does, and hold that one to the
    /// rule.
    pub fn obey(&mut self, order: &WorkerRequest, now: Instant) -> Outcome {
        let request = order.content.request_type.as_ref().expect("an order");
        self.live(now, Some(0));
        if let RequestType::QueryMetrics(options) = request {
            return self.count(order, options, now);
        }
        self.owe(request);
        if let Some(real) = self.real.as_ref().filter(|_| self.has_no_taker()) {
            real.has_no_taker();
        }
        let answer = self.ask(order, now).expect("an answer at once");
        let who = format!("worker {} behind {}", self.id, label(request));
        let expected = self.rule(request);
        match (&answer, &expected) {
            (Ok(answer), Ok(expected)) => assert_eq!(answer, expected, "the answer of {who}"),
            (Err(_), Err(_)) => {}
            _ => panic!("the answer of {who} is {answer:?}, and not {expected:?}"),
        }
        self.check(&who);
        answer.map(|content| content.map(|content| self.sign(content, &order.id)))
    }

    /// Whether `order` adds a TCP or UDP frontend that is there, for the same cluster. One of
    /// production has nothing to change, and says that it is done.
    fn has_already(&self, order: &RequestType) -> bool {
        let state = &self.state;
        match order {
            RequestType::AddTcpFrontend(front) => {
                let known = state.tcp_fronts.get(front.cluster_id.as_str());
                (known.into_iter().flatten()).any(|known| known.address == front.address.into())
            }
            RequestType::AddUdpFrontend(front) => {
                let known = state.udp_fronts.get(front.cluster_id.as_str());
                (known.into_iter().flatten()).any(|known| known.address == front.address.into())
            }
            _ => false,
        }
    }

    /// Have the one of production say what it counted, as `order` asks at the time `now`, and
    /// hold it to what its visitors went through.
    fn count(
        &mut self,
        order: &WorkerRequest,
        options: &QueryMetricsOptions,
        now: Instant,
    ) -> Outcome {
        let real = self.real.as_ref().expect("a worker at work");
        let expected = real.figures(options);
        let answer = self.ask(order, now).expect("an answer at once");
        let answer = answer.expect("a worker counts").expect("what it counted");
        let Some(ContentType::WorkerMetrics(mut metrics)) = answer.content_type else {
            panic!("worker {} answers something else", self.id);
        };
        let counted = Figures::of_worker(&metrics);
        assert_eq!(counted, expected, "what worker {} counted", self.id);
        sometimes!(self.draining.is_some() && expected.has_requests(), COUNTED);
        // It says which order this is about: no other one is the same.
        let one = FilteredMetrics {
            inner: Some(Inner::Count(1)),
        };
        metrics.proxy.insert(order.id.to_owned(), one);
        Ok(Some(ContentType::WorkerMetrics(metrics).into()))
    }

    /// What the clock of the one of production says.
    fn now(&mut self) -> Instant {
        self.real.as_mut().expect("a worker at work").now()
    }

    /// The rule: what a worker is to tell of once it has done `order`, which it is about to
    /// do. A backend is out of use when the last connection or flow to it that was there is over.
    fn owe(&mut self, order: &RequestType) {
        let backends = |cluster: &str| self.state.backends.get(cluster).into_iter().flatten();
        let removed: Vec<&Backend> = match order {
            RequestType::RemoveCluster(cluster) => backends(cluster).collect(),
            RequestType::RemoveBackend(remove) => backends(&remove.cluster_id)
                .filter(|backend| {
                    backend.backend_id == remove.backend_id
                        && backend.address == remove.address.into()
                })
                .collect(),
            _ => Vec::new(),
        };
        for backend in removed {
            let real = self.real.as_ref().expect("a worker at work");
            let mut connections = real.connections();
            connections.retain(|_, address| *address == backend.address);
            let mut flows = real.flows();
            flows.retain(|_, address| *address == backend.address);
            // Those that an older removal waits for were not made through this one.
            for older in &self.owed {
                connections.retain(|connection, _| !older.connections.contains(connection));
                flows.retain(|flow, _| !older.flows.contains(flow));
            }
            self.owed.push(Owed {
                event: Event {
                    kind: EventKind::RemovedBackendHasNoConnections.into(),
                    backend_id: Some(backend.backend_id.to_owned()),
                    address: Some(backend.address.into()),
                    ..Event::default()
                },
                connections: connections.into_keys().collect(),
                flows: flows.into_keys().collect(),
                visitors: real.visitors(),
                since: None,
            });
        }
    }

    /// Have an answer say which order it is about: no other one is the same.
    fn sign(&self, content: ResponseContent, order: &str) -> ResponseContent {
        match content.content_type {
            Some(ContentType::ClusterHashes(mut hashes)) => {
                hashes.map.insert(order.to_owned(), 0);
                ContentType::ClusterHashes(hashes).into()
            }
            Some(ContentType::WorkerMetricDetailStatus(status)) => {
                let (_, task, _) = parts_of(order);
                ContentType::WorkerMetricDetailStatus(WorkerMetricDetailStatus {
                    active_lease_count: u32::try_from(task).expect("a small number"),
                    ..status
                })
                .into()
            }
            _ => content,
        }
    }

    /// The one of production is where the rule says, behind the order that `who` names.
    fn check(&mut self, who: &str) {
        let level = match self.lease {
            Some(_) => MetricDetail::DetailBackend,
            None => MetricDetail::DetailCluster,
        };
        assert_eq!(self.level, level as i32, "the metrics that {who} collects");
        let real = self.real.as_mut().expect("a worker at work");
        real.look(|theirs| {
            assert_same(who, &self.state, theirs, &BTreeSet::new());
            assert_eq!(
                rules(theirs),
                rules(&self.state),
                "the order of the rules of {who}"
            );
        });
        let open: BTreeSet<u64> = real.open().into_keys().collect();
        let expected: BTreeSet<u64> = self.sockets.values().copied().collect();
        assert_eq!(open, expected, "the sockets of {who}");
        self.check_letters(false);
    }

    /// The rule: what a worker answers to an order that it just did, and what it makes of it.
    fn rule(&mut self, order: &RequestType) -> Outcome {
        match order {
            RequestType::Status(_) => Ok(None),
            RequestType::QueryClustersHashes(_) => {
                let map = hashes(&self.state);
                Ok(Some(
                    ContentType::ClusterHashes(ClusterHashes { map }).into(),
                ))
            }
            RequestType::SetMetricDetail(lease) => {
                // Every client takes the same one.
                let holder = (lease.peer_pid, lease.peer_session_ulid.to_owned());
                let before = match &self.lease {
                    Some(lease) if lease.holder != holder => {
                        return Err("another client has the lease".to_owned());
                    }
                    Some(_) => MetricDetail::DetailBackend,
                    None => MetricDetail::DetailCluster,
                };
                let until = self.now() + LEASE_TTL_DEFAULT;
                self.lease = Some(Lease { holder, until });
                let status = WorkerMetricDetailStatus {
                    configured: MetricDetail::DetailCluster.into(),
                    effective: MetricDetail::DetailBackend.into(),
                    previous_effective: before.into(),
                    active_lease_count: 1,
                };
                Ok(Some(ContentType::WorkerMetricDetailStatus(status).into()))
            }
            RequestType::ReturnListenSockets(_) => self.return_sockets().map(|()| None),
            RequestType::ListenerHandoff(step) => self.hand_over(step).map(|()| None),
            _ => self.apply(order).map(|()| None),
        }
    }

    /// The rule for a change (`Worker::notify_proxys`, `crates/proto/src/server.rs`). What
    /// the configuration refuses may still go to the proxies, and it is what they answer that
    /// counts.
    fn apply(&mut self, order: &RequestType) -> Result<(), String> {
        if listener_of(order).is_some() {
            // The sockets that it was giving may not be the right ones any more.
            self.handoff = None;
        }
        let request = Request::from(order.to_owned());
        let undo = self.state.undo_for(order);
        // The proxies look a rule up at the position that the order says.
        let removed = match order {
            RequestType::RemoveHttpFrontend(front) => Some((front, &self.state.http_fronts)),
            RequestType::RemoveHttpsFrontend(front) => Some((front, &self.state.https_fronts)),
            _ => None,
        };
        let is_elsewhere = removed.is_some_and(|(front, fronts)| {
            let known = fronts.get(&front.to_string());
            known.is_some_and(|known| known.position != front.position())
        });
        let is_there = self.has_already(order);
        let taken = self.state.dispatch(&request);
        if let Err(error) = &taken {
            if self.state.removed_with_its_cluster(&request, error) {
                return Ok(());
            }
            let has_no_cluster = matches!(error, StateError::ClusterNotFound { .. });
            let is_new_listener = matches!(
                order,
                RequestType::AddHttpListener(_)
                    | RequestType::AddHttpsListener(_)
                    | RequestType::AddTcpListener(_)
                    | RequestType::AddUdpListener(_)
            );
            let is_frontend = listened_at(order).is_some()
                && !matches!(order, RequestType::ReplaceCertificate(_));
            if has_no_cluster || is_new_listener || (is_frontend && !is_there) {
                return Err(error.to_string());
            }
        } else if self.changes_what_waits(order) {
            return Ok(());
        }
        let answer = match is_elsewhere {
            true => Err("it has no such rule at this position".to_owned()),
            false => self.ask_proxies(order),
        };
        if answer.is_err()
            && taken.is_ok()
            && let Some(undo) = undo
        {
            self.state.undo(&undo).expect("what it just did");
        }
        answer
    }

    /// Whether a listener of the type `kind` is at `address`.
    fn has_listener_at(&self, (kind, address): (i32, SocketAddr)) -> bool {
        let is_there = |(other, key): &Listener| *other == kind && key.address == address;
        self.listeners.iter().any(is_there)
    }

    /// Whether `order` removes or replaces a frontend or a certificate whose listener was
    /// removed. No proxy has it: the configuration alone keeps it, for the listener that comes
    /// back.
    fn changes_what_waits(&self, order: &RequestType) -> bool {
        let is_added = matches!(
            order,
            RequestType::AddHttpFrontend(_)
                | RequestType::AddHttpFrontendWithPriority(_)
                | RequestType::AddHttpsFrontend(_)
                | RequestType::AddHttpsFrontendWithPriority(_)
                | RequestType::AddCertificate(_)
                | RequestType::AddTcpFrontend(_)
                | RequestType::AddUdpFrontend(_)
        );
        !is_added && listened_at(order).is_some_and(|at| !self.has_listener_at(at))
    }

    /// The rule: what the proxies of a worker answer to a change, and what they make of it.
    fn ask_proxies(&mut self, order: &RequestType) -> Result<(), String> {
        let is_known = if let Some(at) = listened_at(order) {
            self.has_listener_at(at)
        } else if let Some(listener) = listener_of(order) {
            let is_known = self.listeners.contains(&listener);
            match order {
                RequestType::ActivateListener(_) if self.draining.is_some() => {
                    return Err("it is shutting down".to_owned());
                }
                RequestType::ActivateListener(_) if is_known => {
                    assert!(
                        self.paused.is_none() || self.sockets.contains_key(&listener),
                        "worker {} opens a socket of its own while it accepts nothing",
                        self.id
                    );
                    self.listen(listener);
                    true
                }
                RequestType::DeactivateListener(_) => self.sockets.remove(&listener).is_some(),
                RequestType::RemoveListener(_) => {
                    self.sockets.remove(&listener);
                    self.listeners.remove(&listener);
                    // The removal of an HTTP or HTTPS one always succeeds.
                    let always = [ListenerType::Http, ListenerType::Https];
                    is_known || always.map(i32::from).contains(&listener.0)
                }
                RequestType::AddHttpListener(_)
                | RequestType::AddHttpsListener(_)
                | RequestType::AddTcpListener(_)
                | RequestType::AddUdpListener(_) => self.listeners.insert(listener),
                _ => is_known,
            }
        } else {
            true
        };
        is_known
            .then_some(())
            .ok_or_else(|| "it has no such listener".to_owned())
    }
}

pub fn read_all<Tx, Rx, S: ChannelStream>(channel: &mut Channel<Tx, Rx, S>) -> Vec<Rx>
where
    Tx: std::fmt::Debug + prost::Message + Default,
    Rx: std::fmt::Debug + prost::Message + Default,
{
    let mut messages = Vec::new();
    channel.handle_events(Ready::READABLE);
    while channel.readiness().is_readable() {
        // Its end is read here too, and leaves nothing to wait for.
        let _ = channel.readable();
        while let Ok(message) = channel.read_message() {
            messages.push(message);
        }
    }
    messages
}

/// Write `message` whole. A socket of the simulation always has room: what
/// happens when it has none is the subject of `command_channel_walk`.
pub fn write<Tx, Rx, S: ChannelStream>(channel: &mut Channel<Tx, Rx, S>, message: &Tx)
where
    Tx: std::fmt::Debug + prost::Message + Default,
    Rx: std::fmt::Debug + prost::Message + Default,
{
    channel.write_message(message).expect("a small message");
    channel.handle_events(Ready::WRITABLE);
    if channel.run().is_ok() {
        assert!(
            channel.back_buf.empty(),
            "a socket of the simulation is full"
        );
    }
}
