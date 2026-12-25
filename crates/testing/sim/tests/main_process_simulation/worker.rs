//! A simulated worker: the orders and the state of a real one, and no traffic.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    net::{TcpListener, UdpSocket},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    time::Duration,
};

use sozu::command::server::WorkerId;
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        ListenerType, Request, ResponseContent, ResponseStatus, WorkerRequest, WorkerResponse,
        request::RequestType, response_content::ContentType,
    },
    ready::Ready,
    scm_socket::{Listeners, ScmSocket},
    state::ConfigState,
};

use crate::{
    events::backend_event,
    objects::{Listener, active_listeners},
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
    /// The order it said that it was at work on.
    pub unfinished: Option<(String, Outcome)>,
    pub draining: Option<Draining>,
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
        inherited: Sockets,
    ) -> Worker {
        let mut worker = Worker {
            id,
            parent,
            pace: 1,
            state,
            channel: Some(channel),
            scm: Some(scm),
            sockets: inherited,
            returned: None,
            closed: BTreeSet::new(),
            inbox: VecDeque::new(),
            due: VecDeque::new(),
            done: BTreeSet::new(),
            swallowed: BTreeSet::new(),
            unfinished: None,
            draining: None,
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
        let active = active_listeners(&worker.state);
        worker.sockets.retain(|key, _| active.contains(key));
        for listener in active {
            worker.listen(listener);
        }
        worker
    }

    fn listen(&mut self, listener: Listener) {
        self.sockets
            .entry(listener)
            .or_insert_with_key(|(kind, key)| {
                if *kind == ListenerType::Udp as i32 {
                    UdpSocket::bind(key.address).expect("a free port").into()
                } else {
                    TcpListener::bind(key.address).expect("a free port").into()
                }
            });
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

    /// Whether it still has something to do.
    pub fn is_busy(&self) -> bool {
        let is_leaving = |draining: &Draining| !draining.is_endless;
        self.is_running()
            && !self.is_frozen
            && (!self.inbox.is_empty()
                || self.unfinished.is_some()
                || self.draining.as_ref().is_some_and(is_leaving))
    }

    pub fn answer(&mut self, order: &str, outcome: &Outcome) {
        if outcome.is_ok() {
            self.done.insert(order.to_owned());
        }
        self.say(match outcome {
            Ok(None) => WorkerResponse::ok(order),
            Ok(Some(content)) => WorkerResponse::ok_with_content(order, content.to_owned()),
            Err(message) => WorkerResponse::error(order, message),
        });
    }

    /// Say that `order` is in progress.
    pub fn stall(&mut self, order: &str) {
        self.say(WorkerResponse {
            id: order.to_owned(),
            status: ResponseStatus::Processing.into(),
            message: String::new(),
            content: None,
        });
    }

    /// Tell of a backend, as `push_event` does (`crates/lib/src/server.rs`).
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
        if let Some(channel) = &mut self.channel {
            write(channel, &response);
            self.has_spoken = true;
        }
    }

    /// Give the listening sockets to the main process, as
    /// `Server::return_listen_sockets` does (`crates/lib/src/server.rs`), or do so
    /// twice.
    pub fn return_sockets(&mut self, is_repeated: bool) {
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
        let scm = self.scm.as_ref().expect("a running worker").as_raw_fd();
        let scm = ScmSocket::new(scm).expect("an open socket");
        for _ in 0..1 + u32::from(is_repeated) {
            scm.send_listeners(&listeners).expect("a few listeners");
        }
        self.returned = Some(identities(&self.sockets));
        self.sockets.clear();
    }

    /// Apply a change as a worker does (`Server::notify_proxys`,
    /// `crates/lib/src/server.rs`), or say why not.
    pub fn apply(&mut self, request: &Request) -> Result<(), String> {
        if let Err(error) = self.state.dispatch(request) {
            if self.state.removed_with_its_cluster(request, &error) {
                return Ok(());
            }
            return Err(error.to_string());
        }
        match request.request_type.as_ref().expect("an order") {
            RequestType::ActivateListener(_) if self.draining.is_some() => {
                return Err("it is shutting down".to_owned());
            }
            RequestType::ActivateListener(activate) => {
                self.listen((activate.proxy, activate.listener_key()));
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
