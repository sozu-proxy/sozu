//! A worker over `sozu-runtime-moonpool`, in a simulated world with its peers.

use std::{
    cell::RefCell,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    panic::resume_unwind,
    pin::pin,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread,
    time::Duration,
};

use futures::future;
use moonpool_core::{LocalNetworkProvider, LocalTimeProvider, Providers};
use moonpool_sim::{
    ChaosConfiguration, LatencyDistribution, NetworkConfiguration, SimProviders, SimWorld,
};
use moonpool_walk::Rng;
use sozu_command_lib::proto::command::{Event, Status, WorkerResponse, request::RequestType};
use sozu_runtime_moonpool::{MainProcess, MoonpoolNetwork, MoonpoolWorker, Story};

use crate::{
    Places, Record, Scenario, World,
    logs::AccessLog,
    orders::{initial_state, server_config},
    play::{self, Shared, Sites, play},
    scenario::{LEAST_ROOM, Traffic},
};

const WORKER: IpAddr = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1));
const CLIENTS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
const PEERS: IpAddr = IpAddr::V4(CLIENTS);

/// How long a peer waits before it says that the worker is stuck. The `front` deadline is
/// longer, but where a client goes silent: a connection that the worker forgets, and closes
/// at that deadline, is stuck too.
const PATIENCE: Duration = Duration::from_secs(50);

/// The same where nothing waits for a deadline. A worker that missed an event wakes within a
/// second all the same, and nobody would see it.
const A_MOMENT: Duration = Duration::from_millis(200);

/// How long the main process waits before it asks again whether the worker runs.
const A_WHILE: Duration = Duration::from_millis(1);

/// Play `scenario`, in virtual time. The [`Story`] is what the runtime told the worker.
pub fn run(scenario: &Scenario) -> (Record, Story) {
    // The timers and the metrics of a worker belong to its thread.
    thread::scope(|scope| scope.spawn(|| run_here(scenario)).join())
        .unwrap_or_else(|panic| resume_unwind(panic))
}

fn run_here(scenario: &Scenario) -> (Record, Story) {
    let log = AccessLog::start("MOONPOOL");
    let mut rng = Rng::new(scenario.seed ^ 0x6d6f_6f6e);
    let room = Room::draw(&mut rng, scenario);
    let mut config = network(&mut rng, room.window);
    if scenario.has_a_backend_that_never_accepts() {
        config.accept_backlog_capacity = 1;
    }
    let world = SimWorld::new_with_network_config_and_seed(config, scenario.seed);
    let places = Places {
        front: SocketAddr::new(WORKER, 80),
        backend: SocketAddr::new(PEERS, 8080),
        nobody: SocketAddr::new(PEERS, 8081),
        clients: CLIENTS,
        sites: Sites {
            fronts: std::array::from_fn(|number| SocketAddr::new(WORKER, 81 + number as u16)),
            backends: std::array::from_fn(|number| {
                let its = Ipv4Addr::new(192, 0, 2, 11 + number as u8);
                SocketAddr::new(its.into(), 9001 + number as u16)
            }),
            beside: 9000,
        },
    };
    let peers = SimProviders::new(world.downgrade(), PEERS);
    let its = SimProviders::new(world.downgrade(), WORKER);
    let network = MoonpoolNetwork::new(its, room.sent, room.received);
    network.arrive_in_two_parts([0.0, 0.3, 1.0][rng.below(3) as usize]);
    let world = Rc::new(RefCell::new(world));
    let reset: Rc<dyn Fn(_)> = {
        let world = Rc::clone(&world);
        Rc::new(move |stream: play::Stream<SimProviders>| {
            world
                .borrow()
                .close_connection_abort(stream.connection_id());
        })
    };
    let there = Rc::clone(&reset);
    network.reset_with(move |stream| there(stream));

    let state = initial_state(scenario, &places, false);
    let worker = MoonpoolWorker::new(network, server_config(scenario), state);
    let (worker, process) = worker.expect("a worker");
    let patience = match &scenario.traffic {
        Traffic::Changed(_) => A_MOMENT,
        Traffic::Written(its) if !its.waits_for_a_deadline => A_MOMENT,
        _ => PATIENCE,
    };
    let peers = World::new(peers, places, reset, patience, true);
    // A probe leaves as the worker starts, and has to find who listens.
    let starts = Shared::<bool>::default();
    let plays = async {
        let network = Providers::network(&peers.providers).clone();
        let listener = async |at: SocketAddr| {
            let listener = LocalNetworkProvider::bind(&network, &at.to_string()).await;
            listener.expect("a free address")
        };
        let backends = listener(places.backend).await;
        let [first, second, third] = places.sites.backends;
        let sites = [
            listener(first).await,
            listener(second).await,
            listener(third).await,
        ];
        let nobody = places.nobody.to_string();
        let _full = match scenario.has_a_backend_that_never_accepts() {
            true => Some((
                listener(places.nobody).await,
                LocalNetworkProvider::connect(&network, &nobody)
                    .await
                    .expect("room for one"),
            )),
            false => None,
        };
        let time = Providers::time(&peers.providers).clone();
        let start = || {
            starts.change(|its| *its = true);
            Main { process, time }
        };
        play(&peers, scenario, backends, sites, start).await
    };
    let works = async {
        starts.until(|its| *its).await;
        worker.run().await
    };
    let (record, story) = drive(&world, future::join(plays, works));
    (peers.judge(record, &log.end(), scenario), story)
}

/// How many bytes wait on their way at most.
struct Room {
    /// In a socket of the worker, before they leave.
    sent: usize,
    /// In a socket of the worker, once they arrived.
    received: usize,
    /// Between two machines, in each direction.
    window: usize,
}

impl Room {
    /// What Linux gives to a socket at first, or less. When a client naps, most often there
    /// is just enough for what it leaves and a few bytes more: the next head finds no room.
    fn draw(rng: &mut Rng, scenario: &Scenario) -> Self {
        let mut room = Room {
            sent: [87_040, 16_384, LEAST_ROOM][rng.below(3) as usize],
            received: [131_072, 16_384, 4_096][rng.below(3) as usize],
            window: [65_536, 16_384, 2_000][rng.below(3) as usize],
        };
        if let Some(left) = scenario.left_by_a_nap()
            && rng.chance(2, 3)
        {
            let whole = left + rng.below(150) as usize;
            room.sent = whole / 2;
            room.window = whole - room.sent;
        }
        room
    }
}

/// A network that delays and cuts, and loses nothing.
fn network(rng: &mut Rng, window: usize) -> NetworkConfiguration {
    let up_to = |micros: u64| LatencyDistribution::Uniform {
        start: Duration::from_micros(1),
        end: Duration::from_micros(2 + micros),
    };
    NetworkConfiguration {
        accept_latency: up_to(rng.below(1_000)),
        connect_latency: up_to(rng.below(1_000)),
        write_latency: up_to([1, 100, 2_000][rng.below(3) as usize]),
        tcp_send_window_bytes: window,
        chaos: ChaosConfiguration {
            partial_write_max_bytes: [usize::MAX, 1_000][rng.below(2) as usize],
            partial_read_max_bytes: [usize::MAX, 1_000][rng.below(2) as usize],
            ..ChaosConfiguration::disabled()
        },
        ..NetworkConfiguration::fast_local()
    }
}

/// What `future` gives, while the world moves. As in a runtime, it is only polled when
/// something woke it.
fn drive<T>(world: &RefCell<SimWorld>, future: impl Future<Output = T>) -> T {
    let bell = Arc::new(Bell(AtomicBool::new(true)));
    let waker = Waker::from(Arc::clone(&bell));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if bell.0.swap(false, Ordering::Relaxed)
            && let Poll::Ready(value) = future.as_mut().poll(&mut cx)
        {
            return value;
        }
        if !bell.0.load(Ordering::Relaxed) {
            let mut world = world.borrow_mut();
            assert!(world.has_pending_events(), "everybody sleeps");
            world.step();
        }
    }
}

struct Bell(AtomicBool);

impl Wake for Bell {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn status() -> RequestType {
    RequestType::Status(Status {})
}

/// The main process of the worker.
struct Main {
    process: MainProcess,
    time: <SimProviders as Providers>::Time,
}

impl play::Worker for Main {
    async fn ask(&mut self, order: RequestType) -> WorkerResponse {
        self.process.ask(order).await.expect("an answer")
    }

    fn news(&mut self) -> Vec<Event> {
        self.process.news()
    }

    async fn gone(mut self) {
        // One that still runs answers.
        while self.process.ask(status()).await.is_some() {
            let slept = LocalTimeProvider::sleep(&self.time, A_WHILE).await;
            slept.expect("time passes");
        }
    }
}
