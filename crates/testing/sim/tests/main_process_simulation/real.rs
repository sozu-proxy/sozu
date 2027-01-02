//! The worker of production that stands behind a simulated one (`worker.rs`), and does the
//! orders that this one treats.
//!
//! It has the thread to itself (`sozu_proto::thread`), and the clock of the machine. The
//! sockets that it listens on are those of the kernel, and they come and go by the ones of
//! production (`ScmSocket`). Its visitors come through their doubles (`network.rs`). One
//! more client says nothing, and stays until the simulation says that it leaves.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    env, io,
    net::{Shutdown, SocketAddr},
    os::{fd::AsRawFd, unix::net::UnixStream},
    rc::Rc,
    time::{Instant, SystemTime},
};

use moonpool_walk::Rng;
use sozu_command_lib::{
    channel::Channel,
    listener_key::ListenerKey,
    logging::{LOGGER, setup_default_logging},
    proto::command::{
        QueryMetricsOptions, ServerConfig, WorkerRequest, WorkerResponse,
        response_content::ContentType,
    },
    ready::Ready,
    scm_socket::{Listeners, ScmSocket},
    state::ConfigState,
};
use sozu_proto::{
    Protocol, ProxySession, Token,
    clock::{self, GivenClock},
    metrics::METRICS,
    runtime::Runtime,
    server::{self, TIMER},
    thread::GivenThread,
    timer,
    turn::{AfterTurn, SharedSession},
};
use sozu_runtime_moonpool::{Kernel, Socket, net::ConnectionId};
use sozu_sim::worker::Running;

use crate::{
    machine::TICK,
    metrics::{Figures, names},
    network::Doors,
    traffic::SLOWNESS,
    worker::{read_all, write},
};

/// What this worker runs on.
struct Machine;

impl Runtime for Machine {
    type Network = Doors;
    type Channel = Socket;
    type Handoff = ScmSocket;

    /// A simulation has one thread.
    fn run_aside(_name: &'static str, work: fn()) -> io::Result<()> {
        work();
        Ok(())
    }
}

/// The client of a worker. It says nothing, and a soft stop waits for it.
struct Client {
    token: Token,
    has_left: Rc<Cell<bool>>,
}

impl ProxySession for Client {
    fn protocol(&self) -> Protocol {
        Protocol::HTTP
    }

    fn ready(&mut self, _: SharedSession) -> bool {
        self.has_left.get()
    }

    fn update_readiness(&mut self, _: Token, _: Ready) {}

    fn close(&mut self) {}

    fn timeout(&mut self, _: Token) -> bool {
        unreachable!("it has no timer")
    }

    fn last_event(&self) -> Instant {
        clock::now()
    }

    fn print_session(&self) {}

    fn frontend_token(&self) -> Token {
        self.token
    }

    fn shutting_down(&mut self) -> bool {
        self.has_left.get()
    }
}

/// The size of the channel. An order is always small.
const CHANNEL: usize = 1 << 20;
/// More turns than a worker needs to do all that its visitors ask for.
const TURNS: usize = 1_000;

/// The process of a worker, and what its main process has of it.
pub struct Real {
    its: GivenThread<Running<Machine>>,
    network: Doors,
    client: Token,
    has_client_left: Rc<Cell<bool>>,
    /// The other end of its channel.
    main: Channel<WorkerRequest, WorkerResponse, Socket>,
    /// The other end of the socket that its listening sockets go through, and its own end,
    /// which it only knows by number.
    scm: [UnixStream; 2],
    /// It left its event loop.
    pub is_over: bool,
}

impl Real {
    /// The process that was launched with `config`, `state` and the listening `sockets` of
    /// the worker that it replaces, message by message. Its visitors come through `network`.
    /// It is there once it has done its first `order`, at the time `now` of the machine.
    pub fn start(
        config: ServerConfig,
        state: &ConfigState,
        sockets: &[Listeners],
        network: Doors,
        order: &WorkerRequest,
        now: Instant,
    ) -> Real {
        let kernel = Kernel {
            sizes: [CHANNEL; 2],
            cuts: false,
            only_changes: false,
        };
        // The seed is for what this kernel does not do.
        let (here, there) = Socket::pair(kernel, Rng::new(0));
        let sizes = [config.command_buffer_size, config.max_command_buffer_size];
        let mut main = Channel::with_stream(here, sizes[0], sizes[1]);
        write(&mut main, order);

        let (scm, its_scm) = UnixStream::pair().expect("a pair of sockets");
        for message in sockets {
            let sent = scm_socket(&scm).send_listeners(message);
            sent.expect("room for the sockets of a message");
        }

        network.starts_with(state);
        let its_network = network.clone();
        let has_client_left = Rc::new(Cell::new(false));
        let mut its = GivenThread::new(|| {
            set_up_logger();
            let clock = GivenClock::new(now, SystemTime::UNIX_EPOCH);
            TIMER.set(timer::Builder::default().build_at(now));
            let watched = there.duplicate();
            let worker = server::Worker::try_new_from_config(
                its_network,
                Channel::with_stream(there, sizes[0], sizes[1]),
                scm_socket(&its_scm),
                config,
                state.produce_initial_state(),
                true,
            );
            let worker = worker.unwrap_or_else(|error| panic!("a worker does not start: {error}"));
            Running::new(worker, watched, clock)
        });
        let client = its.enter(|its| {
            let mut sessions = its.worker().sessions().borrow_mut();
            sessions.incr();
            let entry = sessions.slab.vacant_entry();
            let token = Token(entry.key());
            let has_left = Rc::clone(&has_client_left);
            entry.insert(Rc::new(RefCell::new(Client { token, has_left })));
            token
        });
        Real {
            its,
            network,
            client,
            has_client_left,
            main,
            scm: [scm, its_scm],
            is_over: false,
        }
    }

    /// Live until the time `now` of the machine, and serve the visitors: all of them, or
    /// for a `few` turns only. The others have to wait. They never do for long, so that no
    /// request takes more time than it has.
    pub fn live(&mut self, now: Instant, few: Option<usize>) {
        let is_far = now.saturating_duration_since(self.now()) >= SLOWNESS;
        let few = few.filter(|_| !is_far);
        self.starts();
        // Somebody who takes their time does not speak before, and the worker may not wait.
        while let Some(word) = self.next_word().filter(|word| *word <= now) {
            self.live_until(word - TICK, few);
            self.live_until(word, few);
        }
        self.live_until(now, few);
    }

    /// See [`Street::next_word`](crate::traffic::Street::next_word).
    fn next_word(&self) -> Option<Instant> {
        let street = self.network.street.borrow();
        street.next_word(self.network.worker)
    }

    fn live_until(&mut self, now: Instant, few: Option<usize>) {
        let haste = few.is_none();
        let worker = self.network.worker;
        self.network.street.borrow_mut().moves(worker, now, haste);
        for turn in 0..TURNS {
            let has_time = few.is_none_or(|few| turn < few);
            let network = &self.network;
            let after = self.its.enter(|its| {
                let left = now.saturating_duration_since(clock::now());
                // It never misses a deadline that has come. A turn takes some time: one that just
                // had its own does the rest in the next one, behind what comes meanwhile.
                let is_ahead = clock::now() > now;
                if !has_time && (is_ahead || its.wait(left + TICK) > left) {
                    its.advance(left);
                    return None;
                }
                let events = network.begins_a_turn();
                if !has_time || events.is_empty() {
                    its.advance(its.wait(left));
                }
                let heard_until = its.waits_since();
                let after = its.turn(events)?;
                network.ends_a_turn(its.worker().config_state(), after, heard_until, haste);
                Some(after)
            });
            match after {
                None => return,
                Some(after) => assert_eq!(after, AfterTurn::Wait, "nobody told it to stop"),
            }
        }
        panic!("it always has something to do");
    }

    /// Do `order`, in one turn.
    pub fn obey(&mut self, order: &WorkerRequest) {
        let request = order.content.request_type.as_ref().expect("an order");
        let network = &self.network;
        (self.its).enter(|its| network.is_told(request, its.worker().config_state()));
        self.starts();
        write(&mut self.main, order);
        self.turn(None);
    }

    /// Its client leaves.
    pub fn lose_client(&mut self) {
        self.has_client_left.set(true);
        self.turn(Some((self.client, Ready::READABLE | Ready::HUP)));
    }

    /// One turn, with what its visitors did and this other `event`.
    fn turn(&mut self, event: Option<(Token, Ready)>) {
        let network = &self.network;
        let events = event.into_iter().chain(network.begins_a_turn()).collect();
        let after = self.its.enter(|its| {
            let heard_until = its.waits_since();
            let after = its.turn(events).expect("something ends its wait");
            network.ends_a_turn(its.worker().config_state(), after, heard_until, false);
            after
        });
        self.is_over = after == AfterTurn::Stop;
    }

    /// What its clock says.
    pub fn now(&mut self) -> Instant {
        self.its.enter(|_| clock::now())
    }

    /// Its visitors.
    pub fn visitors(&self) -> BTreeSet<ConnectionId> {
        let street = self.network.street.borrow();
        street.visitors_of(&self.network.sim)
    }

    /// Its connections to the servers, each with the address of the server.
    pub fn connections(&self) -> BTreeMap<ConnectionId, SocketAddr> {
        let street = self.network.street.borrow();
        street.used_by(&self.network.sim)
    }

    /// What it does from now on is something else ([`Real::has_read`]).
    fn starts(&self) {
        let mut street = self.network.street.borrow_mut();
        street.starts(self.network.worker);
    }

    /// Whether it read a letter in what it did last.
    pub fn has_read(&self) -> bool {
        let street = self.network.street.borrow();
        street.has_read(self.network.worker)
    }

    /// How many letters wait at its socket, if it has one.
    pub fn unread(&self) -> usize {
        self.network.mailbox().map_or(0, |mailbox| mailbox.unread)
    }

    /// Its flows: where it speaks to each server from, and this server.
    pub fn flows(&self) -> BTreeMap<SocketAddr, SocketAddr> {
        let street = self.network.street.borrow();
        street.flows_of(self.network.worker)
    }

    /// What it has to say when it is asked for the metrics with these `options`.
    pub fn figures(&self, options: &QueryMetricsOptions) -> Figures {
        let street = self.network.street.borrow();
        let mut figures = street.figures(self.network.worker, &self.network.sim);
        // Its client is there as well.
        figures.has_clients(usize::from(!self.has_client_left.get()));
        if options.no_clusters {
            figures.forget_clusters();
        }
        figures
    }

    /// What it counted until now, whether or not somebody can still ask, and what it had to.
    pub fn accounts(&mut self) -> [Figures; 2] {
        let options = QueryMetricsOptions {
            metric_names: names(),
            ..QueryMetricsOptions::default()
        };
        let expected = self.figures(&options);
        let query = |_: &mut _| METRICS.with_borrow_mut(|metrics| metrics.query(&options));
        let counted = self.its.enter(query).expect("what it counted");
        let Some(ContentType::WorkerMetrics(counted)) = counted.content_type else {
            panic!("process {} counts something else", self.network.worker);
        };
        [Figures::of_worker(&counted), expected]
    }

    /// Whether it holds this connection.
    pub fn holds(&self, connection: ConnectionId) -> bool {
        self.network.sim.holds(connection)
    }

    /// What it said since the last time.
    pub fn hear(&mut self) -> Vec<WorkerResponse> {
        read_all(&mut self.main)
    }

    /// The listening sockets that it sent in one message, if it sent one.
    pub fn sent(&self) -> Option<Listeners> {
        let scm = ScmSocket {
            blocking: false,
            ..scm_socket(&self.scm[0])
        };
        scm.receive_listener_batch().ok()
    }

    /// Nobody takes the listening sockets that it sends from now on.
    pub fn has_no_taker(&self) {
        let closed = self.scm[0].shutdown(Shutdown::Both);
        closed.expect("an open socket");
    }

    /// The sockets that it listens on.
    pub fn open(&self) -> BTreeMap<u64, Option<ListenerKey>> {
        self.network.open.borrow().clone()
    }

    /// Look at the configuration that it applied.
    pub fn look<R>(&mut self, at: impl FnOnce(&ConfigState) -> R) -> R {
        self.its.enter(|its| at(its.worker().config_state()))
    }
}

/// `RUST_LOG` says how much of what the worker logs is written. Without it, its logger does
/// not start: it would say so for each worker, and a campaign launches thousands of them.
fn set_up_logger() {
    if env::var_os("RUST_LOG").is_some() {
        setup_default_logging(false, "off", "WRK").expect("the standard output is there");
    } else {
        LOGGER.with_borrow_mut(|logger| logger.set_directives(Vec::new()));
    }
}

fn scm_socket(end: &UnixStream) -> ScmSocket {
    ScmSocket::new(end.as_raw_fd()).expect("an open socket")
}
