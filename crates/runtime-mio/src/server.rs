//! The worker of production: [`Server`] waits for the sockets of the kernel with mio, and
//! gives their events to a [`Worker`].

use std::{
    cell::RefCell,
    io,
    ops::{Deref, DerefMut},
    rc::Rc,
    thread,
};

use mio::{Events, Poll, net::UnixStream};
use sozu_command_lib::{
    error,
    proto::command::{InitialState, ServerConfig},
    ready::Ready,
    scm_socket::ScmSocket,
};

use sozu_proto::{
    Interest, Token,
    backends::BackendMap,
    metrics::METRICS,
    pool::Pool,
    runtime::Runtime,
    server::{ServerError, SessionManager, Worker, WorkerChannel},
    turn::{AfterTurn, EVENTS_PER_TURN},
};

use crate::{
    network::MioNetwork,
    over_mio::{HttpProxy, HttpsProxy, TcpProxy},
    socket::register,
    statsd::MetricSocket,
};

/// The channel of a worker to the main process.
pub type ProxyChannel<S = UnixStream> = WorkerChannel<S>;

/// The runtime of production: mio, over the sockets of the kernel.
pub struct Mio;

impl Runtime for Mio {
    type Network = MioNetwork;
    type Channel = UnixStream;
    type Handoff = ScmSocket;

    /// Nobody waits for the thread. The process may exit before it ends.
    fn run_aside(name: &'static str, work: fn()) -> io::Result<()> {
        let builder = thread::Builder::new().name(name.to_owned());
        builder.spawn(work).map(drop)
    }
}

/// `Server` runs a [`Worker`] on mio: it waits for the events of the sockets of the
/// kernel, and gives them to the worker. It gives access to all that the worker can do.
pub struct Server {
    pub poll: Poll,
    worker: Worker<Mio>,
    current_poll_errors: i32,
    max_poll_errors: i32, // TODO: make this configurable? this defaults to 10000 for now
}

impl Server {
    pub fn try_new_from_config(
        mut worker_to_main_channel: ProxyChannel,
        worker_to_main_scm: ScmSocket,
        config: ServerConfig,
        initial_state: InitialState,
        expects_initial_status: bool,
    ) -> Result<Self, ServerError> {
        // The capacity of the kernel pipes of splice(2) is set once per worker
        // process, before any session opens one. The setter does nothing on `0`, so
        // that an explicit zero in the configuration does not collapse a pipe to
        // PAGE_SIZE. The kernel still rounds to a page, and clamps to
        // `/proc/sys/fs/pipe-max-size` when the pipe is made. Behind a feature because
        // the module only exists on Linux with `splice`.
        #[cfg(all(target_os = "linux", feature = "splice"))]
        if let Some(cap) = config.splice_pipe_capacity_bytes {
            crate::splice::set_pipe_capacity(cap as usize);
        }
        let poll = Poll::new().map_err(ServerError::CreatePoll)?;
        let network = Self::watch(&poll, &mut worker_to_main_channel)?;
        let worker = Worker::try_new_from_config(
            network,
            worker_to_main_channel,
            worker_to_main_scm,
            config,
            initial_state,
            expects_initial_status,
        )?;
        Ok(Self::around(poll, worker))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        poll: Poll,
        mut channel: ProxyChannel,
        scm: ScmSocket,
        sessions: Rc<RefCell<SessionManager>>,
        pool: Rc<RefCell<Pool>>,
        backends: Rc<RefCell<BackendMap>>,
        http: Option<HttpProxy>,
        https: Option<HttpsProxy>,
        tcp: Option<TcpProxy>,
        server_config: ServerConfig,
        initial_state: Option<InitialState>,
        expects_initial_status: bool,
    ) -> Result<Self, ServerError> {
        let network = Self::watch(&poll, &mut channel)?;
        let worker = Worker::new(
            network,
            channel,
            scm,
            sessions,
            pool,
            backends,
            http,
            https,
            tcp,
            server_config,
            initial_state,
            expects_initial_status,
        )?;
        Ok(Self::around(poll, worker))
    }

    /// Have `poll` report the events of what the network of a worker does not watch: the
    /// channel to the main process, and the statsd socket. Answers that network.
    fn watch(poll: &Poll, channel: &mut ProxyChannel) -> Result<MioNetwork, ServerError> {
        register(
            poll.registry(),
            channel,
            Token(0),
            Interest::READABLE | Interest::WRITABLE,
        )
        .map_err(ServerError::RegisterChannel)?;

        METRICS.with(|metrics| {
            if let Some(statsd) = (*metrics.borrow_mut()).socket_mut::<MetricSocket>() {
                register(
                    poll.registry(),
                    &mut statsd.socket,
                    Token(2),
                    Interest::WRITABLE,
                )
                .expect("should register the metrics socket");
            }
        });

        MioNetwork::of(poll).map_err(ServerError::CloneRegistry)
    }

    fn around(poll: Poll, worker: Worker<Mio>) -> Self {
        Server {
            poll,
            worker,
            current_poll_errors: 0,
            max_poll_errors: 10000, // TODO: make it configurable?
        }
    }

    /// The server runs in a loop until a shutdown is ordered
    pub fn run(&mut self) {
        let mut events = Events::with_capacity(EVENTS_PER_TURN);
        self.start();

        loop {
            self.check_for_poll_errors();

            let timeout = self.before_wait();

            match self.poll.poll(&mut events, timeout) {
                Ok(_) => self.current_poll_errors = 0,
                Err(error) => {
                    error!("Error while polling events: {:?}", error);
                    self.current_poll_errors += 1;
                    continue;
                }
            }

            let events = events.iter();
            let events = events.map(|event| (Token(event.token().0), Ready::from(event)));
            match self.turn(events) {
                AfterTurn::Wait => {}
                AfterTurn::Stop => return,
            }
        }
    }

    fn check_for_poll_errors(&mut self) {
        if self.current_poll_errors >= self.max_poll_errors {
            error!(
                "Something is going very wrong. Last {} poll() calls failed, crashing..",
                self.current_poll_errors
            );
            panic!(
                "poll() calls failed {} times in a row",
                self.current_poll_errors
            );
        }
    }
}

impl Deref for Server {
    type Target = Worker<Mio>;

    fn deref(&self) -> &Worker<Mio> {
        &self.worker
    }
}

impl DerefMut for Server {
    fn deref_mut(&mut self) -> &mut Worker<Mio> {
        &mut self.worker
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{collections::HashSet, net::UdpSocket, time::Instant};

    use sozu_proto::{
        turn::Heard,
        udp::{UdpNetwork, UdpProbeNetwork},
    };

    use super::*;

    /// The kernel reports its sockets in turn: epoll takes them from the head of its
    /// ready list and puts one that gets something at the tail, once however much it
    /// gets (`ep_send_events` and `ep_poll_callback`, `fs/eventpoll.c`). So the worker
    /// has heard who spoke before it asked, though others never stop.
    ///
    /// To SEE THIS RED: leave the count of the sockets out of `Heard::serve`
    /// (`crates/proto/src/turn.rs`).
    #[test]
    fn who_spoke_first_is_heard_however_noisy_the_others_are() {
        const EACH: usize = EVENTS_PER_TURN + 76;
        // It takes more descriptors than a session of a shell often has.
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: both calls only access `limit`, which lives longer than they do.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
            limit.rlim_cur = limit.rlim_max;
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
        }
        let mut poll = Poll::new().expect("a poll");
        let network = MioNetwork::of(&poll).expect("the network of the poll");
        // An address of its own: it takes thousands of ports, and other tests need some.
        let any_port = ([127, 0, 0, 2], 0).into();
        // They may share their ports (`SO_REUSEPORT`), so the kernel can give one of them
        // twice. Only one of both sockets would then hear what is sent there.
        let mut addresses = HashSet::new();
        let bound = std::iter::repeat_with(|| network.bind_datagram(any_port, None));
        let mut sockets: Vec<_> = bound
            .map(|socket| socket.expect("a socket"))
            .filter(|socket| addresses.insert(network.datagram_address(socket).expect("bound")))
            .take(2 * EACH)
            .collect();
        for (token, socket) in sockets.iter_mut().enumerate() {
            let registered = network.register_datagram(socket, Token(token));
            registered.expect("the poll watches it");
        }
        let peer = UdpSocket::bind("127.0.0.1:0").expect("the socket of the peers");
        let speak = |token: usize| {
            let address = network.datagram_address(&sockets[token]).expect("bound");
            peer.send_to(b"here", address).expect("the peer speaks");
        };

        // The noisy ones are ahead of the others too.
        let mut unheard: HashSet<usize> = (EACH..2 * EACH).collect();
        (0..2 * EACH).for_each(speak);
        let spoke_by = Instant::now();

        let mut heard = Heard::default();
        let mut events = Events::with_capacity(EVENTS_PER_TURN);
        let mut waits = 0;
        loop {
            heard.ask(Instant::now());
            let polled = poll.poll(&mut events, Some(std::time::Duration::ZERO));
            polled.expect("the poll reports");
            waits += 1;
            let told = events.iter().count();
            assert_eq!(told, EVENTS_PER_TURN, "wait {waits}: others are left");
            for token in events.iter().map(|event| event.token().0) {
                if !unheard.remove(&token) {
                    let read = network.recv_from(&sockets[token], &mut [0; 8]);
                    read.expect("it was reported for a datagram");
                    speak(token);
                }
            }
            let now = Instant::now();
            let until = heard.serve(now, now, told, sockets.len());
            if until.is_some_and(|until| until >= spoke_by) {
                break;
            }
        }
        assert_eq!(unheard.len(), 0, "judged unread after {waits} waits");
        assert_eq!(waits, 3, "as many events as sockets are enough");
    }
}
