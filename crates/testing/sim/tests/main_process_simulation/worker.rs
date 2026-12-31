//! A simulated worker: the orders and the state of a real one, and no traffic.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File},
    io::ErrorKind,
    net::{Ipv4Addr, TcpListener, UdpSocket},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    time::Duration,
};

use moonpool_walk::sometimes;
use sozu::command::server::WorkerId;
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        ListenerHandoff, ListenerType, Request, ResponseContent, ResponseStatus, WorkerRequest,
        WorkerResponse, request::RequestType, response_content::ContentType,
    },
    ready::Ready,
    scm_socket::{Listeners, ScmSocket, ScmSocketError},
    state::ConfigState,
};

use crate::{
    TAKEN_BACK,
    events::backend_event,
    objects::{Listener, active_listeners, is_about_listener},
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

/// The sockets themselves, whatever the descriptors that name them.
pub fn identities(sockets: &Sockets) -> BTreeMap<Listener, u64> {
    let identity = |socket: &OwnedFd| {
        let socket = File::from(socket.try_clone().expect("an open socket"));
        socket.metadata().expect("an open socket").ino()
    };
    sockets
        .iter()
        .map(|(listener, socket)| (listener.to_owned(), identity(socket)))
        .collect()
}

/// How far a worker is that gives its listening sockets in several messages.
struct Handoff {
    id: String,
    /// What it has to give.
    sockets: BTreeMap<Listener, u64>,
    messages: Vec<Listeners>,
    /// How many it sent. An empty one ends them.
    sent: usize,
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

/// The sockets that have a port, even if they only wait unread between two processes.
/// Linux tells it.
pub fn bound_sockets() -> Option<BTreeSet<u64>> {
    let mut bound = BTreeSet::new();
    for table in ["/proc/net/tcp", "/proc/net/udp"] {
        for line in fs::read_to_string(table).ok()?.lines().skip(1) {
            let inode = line.split_whitespace().nth(9).expect("an inode");
            bound.insert(inode.parse().expect("a number"));
        }
    }
    Some(bound)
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
}

pub struct Worker {
    pub id: WorkerId,
    /// The main process that launched it.
    pub parent: u32,
    /// It treats an order at one step out of this many.
    pub pace: u64,
    pub state: ConfigState,
    /// `None` once the process has left.
    channel: Option<Channel<WorkerResponse, WorkerRequest>>,
    scm: Option<UnixStream>,
    pub sockets: Sockets,
    /// The sockets that it gave back, for the worker that replaces it.
    pub returned: Option<BTreeMap<Listener, u64>>,
    /// Every socket that it sent to the main process.
    pub given: BTreeSet<u64>,
    /// It sent some of them twice, which the main process cannot expect.
    pub has_sent_twice: bool,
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
    /// How many events it told of its backends.
    pub events: u32,
    /// Those that the main process had read when its last turn ended.
    pub events_read: u32,
    /// It runs, and does nothing more.
    pub is_frozen: bool,
    /// It did all that it was asked, in time.
    pub is_sound: bool,
    pub is_ready: bool,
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
    pub fn start(
        id: WorkerId,
        parent: u32,
        state: ConfigState,
        channel: Channel<WorkerResponse, WorkerRequest>,
        scm: UnixStream,
        inherited: Option<Sockets>,
        handoff: Option<&str>,
    ) -> Worker {
        let handoff = handoff.map(str::to_owned);
        let mut worker = Worker {
            id,
            parent,
            pace: 1,
            state,
            channel: Some(channel),
            scm: Some(scm),
            sockets: Sockets::new(),
            returned: None,
            given: BTreeSet::new(),
            has_sent_twice: false,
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
            events: 0,
            events_read: 0,
            is_frozen: false,
            is_sound: true,
            is_ready: false,
            exit: Exit::Running,
            is_killed: false,
            agony: Duration::ZERO,
            is_reaped: false,
            watched_by: Vec::new(),
        };
        if let Some(inherited) = inherited {
            worker.open(inherited);
        }
        worker
    }

    /// Have a socket for each listener that accepts traffic: the `inherited` one, or a new
    /// one.
    fn open(&mut self, inherited: Sockets) {
        let active = active_listeners(&self.state);
        self.sockets = inherited;
        self.sockets.retain(|key, _| active.contains(key));
        for listener in active {
            self.listen(listener);
        }
    }

    fn listen(&mut self, listener: Listener) {
        self.sockets
            .entry(listener)
            .or_insert_with_key(|(kind, key)| {
                // This machine does not have the interface of a crowd.
                let address = match key.interface {
                    Some(_) => (Ipv4Addr::LOCALHOST, 0).into(),
                    None => key.address,
                };
                if *kind == ListenerType::Udp as i32 {
                    UdpSocket::bind(address).expect("a free port").into()
                } else {
                    TcpListener::bind(address).expect("a free port").into()
                }
            });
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
    pub fn receive_sockets(&mut self) -> Option<BTreeMap<Listener, u64>> {
        let mut awaited = self.awaited.take()?;
        let scm = ScmSocket {
            blocking: false,
            ..self.scm()
        };
        loop {
            match scm.receive_listener_batch() {
                Ok(message) if message.is_empty() => {
                    let given = identities(&awaited);
                    self.open(awaited);
                    return Some(given);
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
        self.channel = None;
        self.scm = None;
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

    /// The listeners among the `wanted` ones on which it should listen, and does not. It said
    /// so of those that it could not open.
    pub fn missing(&self, wanted: &BTreeSet<Listener>) -> BTreeSet<Listener> {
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

    /// Tell of a backend, as `push_event` does (`crates/proto/src/server.rs`).
    pub fn tell(&mut self) {
        self.events += 1;
        self.say(WorkerResponse {
            id: "EVENT".to_owned(),
            status: ResponseStatus::Processing.into(),
            message: String::new(),
            content: Some(ContentType::Event(backend_event(self.events)).into()),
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

    /// Its listening sockets, by number.
    fn listeners(&self) -> Listeners {
        let mut listeners = Listeners::default();
        for ((kind, key), socket) in &self.sockets {
            let kind = ListenerType::try_from(*kind).expect("a type of listener");
            let entries = match kind {
                ListenerType::Http => &mut listeners.http,
                ListenerType::Https => &mut listeners.tls,
                ListenerType::Tcp => &mut listeners.tcp,
                ListenerType::Udp => &mut listeners.udp,
            };
            entries.push((key.to_owned(), socket.as_raw_fd()));
        }
        listeners
    }

    /// Give the listening sockets to the main process, as
    /// `Worker::return_listen_sockets` does (`crates/proto/src/server.rs`), or do so
    /// twice.
    pub fn return_sockets(&mut self, is_repeated: bool) -> Result<(), String> {
        if self.paused.is_some() {
            return Err("it accepts nothing".to_owned());
        }
        self.handoff = None;
        self.send(&self.listeners(), is_repeated)?;
        self.returned = Some(identities(&self.sockets));
        self.sockets.clear();
        Ok(())
    }

    /// Send a message of listening sockets, or do so twice.
    fn send(&mut self, listeners: &Listeners, is_repeated: bool) -> Result<(), String> {
        self.given.extend(identities(&self.sockets).into_values());
        self.has_sent_twice |= is_repeated;
        for _ in 0..1 + u32::from(is_repeated) {
            let sent = self.scm().send_listeners(listeners);
            sent.map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Take one `step` of a handoff in several messages, as
    /// `Worker::handle_listener_handoff` does (`crates/proto/src/server.rs`), or send the
    /// message of this step twice.
    pub fn hand_over(&mut self, step: &ListenerHandoff, is_repeated: bool) -> Result<(), String> {
        let id = &step.transfer_id;
        match (step.prepare, step.batch, step.resume()) {
            (Some(false), None, false) => {
                if self.paused.is_some() || self.draining.is_some() {
                    return Err("it accepts nothing".to_owned());
                }
                self.handoff = Some(Handoff {
                    id: id.to_owned(),
                    sockets: identities(&self.sockets),
                    messages: self.listeners().into_batches().expect("short names"),
                    sent: 0,
                });
            }
            (None, Some(message), false) => {
                let under_way = self.handoff.take_if(|handoff| {
                    let is_next = u32::try_from(handoff.sent) == Ok(message);
                    handoff.id == *id && is_next && handoff.sent <= handoff.messages.len()
                });
                let mut handoff = under_way.ok_or("it is not at this message")?;
                let message = handoff.messages.get(handoff.sent);
                self.send(message.unwrap_or(&Listeners::default()), is_repeated)?;
                handoff.sent += 1;
                self.handoff = Some(handoff);
            }
            (None, None, false) => {
                let under_way = self.handoff.take_if(|handoff| {
                    handoff.id == *id && handoff.sent == handoff.messages.len() + 1
                });
                let handoff = under_way.ok_or("it did not give all its sockets")?;
                self.returned = Some(handoff.sockets);
                self.paused = Some(handoff.id);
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
            }
            _ => unreachable!("no main process sends {step:?}"),
        }
        Ok(())
    }

    /// Apply a change as a worker does (`Worker::notify_proxys`,
    /// `crates/proto/src/server.rs`), or say why not.
    pub fn apply(&mut self, request: &Request) -> Result<(), String> {
        let order = request.request_type.as_ref().expect("an order");
        if is_about_listener(order) {
            // The sockets that it was giving may not be the right ones any more.
            self.handoff = None;
        }
        if let Err(error) = self.state.dispatch(request) {
            if self.state.removed_with_its_cluster(request, &error) {
                return Ok(());
            }
            return Err(error.to_string());
        }
        match order {
            RequestType::ActivateListener(_) if self.draining.is_some() => {
                return Err("it is shutting down".to_owned());
            }
            RequestType::ActivateListener(activate) => {
                let listener = (activate.proxy, activate.listener_key());
                assert!(
                    self.paused.is_none() || self.sockets.contains_key(&listener),
                    "worker {} opens a socket of its own while it accepts nothing",
                    self.id
                );
                self.listen(listener);
            }
            RequestType::DeactivateListener(deactivate) => {
                let key = (deactivate.proxy, deactivate.listener_key());
                self.sockets.remove(&key);
            }
            RequestType::RemoveListener(remove) => {
                self.sockets.remove(&(remove.proxy, remove.listener_key()));
            }
            _ => {}
        }
        Ok(())
    }
}

pub fn read_all<Tx, Rx>(channel: &mut Channel<Tx, Rx>) -> Vec<Rx>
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
pub fn write<Tx, Rx>(channel: &mut Channel<Tx, Rx>, message: &Tx)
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
