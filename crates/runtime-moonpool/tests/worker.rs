//! A whole worker on Moonpool: its orders, its sessions, its end. That it serves as the one
//! on mio does is for `sozu-differential`.

mod machines;

use std::{net::SocketAddr, thread, time::Duration};

use futures::{
    future,
    io::{AsyncReadExt, AsyncWriteExt},
};
use moonpool_core::{NetworkProvider, TcpListenerTrait};
use moonpool_sim::SimProviders;
use sozu_command_lib::{
    config::{ConfigBuilder, FileConfig, ListenerBuilder},
    proto::command::{
        ActivateListener, AddBackend, Cluster, HardStop, InitialState, ListenerType,
        RequestTcpFrontend, ResponseStatus, ServerConfig, SoftStop, Status, request::RequestType,
    },
    state::ConfigState,
};
use sozu_runtime_moonpool::{MainProcess, MoonpoolWorker, Story};

use machines::{Machines, PEER, WORKER};

const CLUSTER: &str = "tunnel";

fn server_config() -> ServerConfig {
    let config = ConfigBuilder::new(FileConfig::default(), "").into_config();
    ServerConfig::from(&config.expect("the defaults are valid"))
}

/// A listener that hands its connections to [`PEER`].
fn a_tunnel() -> InitialState {
    let listener = ListenerBuilder::new_tcp(WORKER.into()).to_tcp(None);
    let orders = [
        RequestType::AddTcpListener(listener.expect("a valid listener")),
        activate(ListenerType::Tcp, WORKER),
        RequestType::AddCluster(Cluster {
            cluster_id: CLUSTER.to_owned(),
            ..Default::default()
        }),
        RequestType::AddTcpFrontend(RequestTcpFrontend {
            cluster_id: CLUSTER.to_owned(),
            address: WORKER.into(),
            ..Default::default()
        }),
        RequestType::AddBackend(AddBackend {
            cluster_id: CLUSTER.to_owned(),
            backend_id: "peer".to_owned(),
            address: PEER.into(),
            ..Default::default()
        }),
    ];
    let mut state = ConfigState::new();
    for order in orders {
        state.dispatch(&order.into()).expect("a valid order");
    }
    state.produce_initial_state()
}

fn activate(proxy: ListenerType, address: SocketAddr) -> RequestType {
    RequestType::ActivateListener(ActivateListener {
        address: address.into(),
        proxy: proxy.into(),
        from_scm: false,
        ..Default::default()
    })
}

fn soft_stop() -> RequestType {
    RequestType::SoftStop(SoftStop {})
}

/// Run a worker that has [`a_tunnel`] beside its peers, on a thread of its own: the timers
/// and the metrics of a worker belong to its thread. Answers once both are over.
fn beside<T: Send>(
    peers: impl AsyncFnOnce(&Machines, MainProcess) -> T + Send,
) -> (Duration, Story, T) {
    let run = || {
        let machines = Machines::new(16_384, 16_384);
        let worker = MoonpoolWorker::<SimProviders>::new(
            machines.network.clone(),
            server_config(),
            a_tunnel(),
        );
        let (worker, main) = worker.expect("a worker");
        let (story, seen) = machines.run(future::join(worker.run(), peers(&machines, main)));
        (machines.now(), story, seen)
    };
    thread::scope(|scope| scope.spawn(run).join().expect("no panic"))
}

/// The worker answers each order, and serves until it is told to stop. The time is the one of
/// the simulation: nobody waits for a worker that has nothing to do.
#[test]
fn a_worker_serves_and_obeys() {
    let (_, story, heard) = beside(async |machines, mut main| {
        let network = machines.peers();
        let backends = network
            .bind(&PEER.to_string())
            .await
            .expect("a free address");
        let status = main.ask(RequestType::Status(Status {})).await;
        assert_eq!(status.expect("an answer").status(), ResponseStatus::Ok);

        let mut client = network
            .connect(&WORKER.to_string())
            .await
            .expect("a client");
        client.write_all(b"ping").await.expect("some room");
        let (mut backend, _) = backends.accept().await.expect("the worker dials");
        let mut heard = [0; 4];
        backend.read_exact(&mut heard).await.expect("four bytes");
        backend.write_all(b"pong").await.expect("some room");
        backend.close().await.expect("an end");
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.expect("an end");

        let stopped = main.ask(soft_stop()).await;
        assert_eq!(stopped.expect("an answer").status(), ResponseStatus::Ok);
        (heard, answer)
    });
    assert_eq!(heard, (*b"ping", b"pong".to_vec()));
    assert!(story.turns > 4, "{story:?}");
}

/// A hard stop leaves the sessions where they are. In production the end of the process closes
/// their sockets.
///
/// TO SEE THIS RED: do not call `SimNetwork::exit` in `MoonpoolNetwork::drain`. The worker
/// never ends.
#[test]
fn a_hard_stop_closes_an_open_session() {
    let (.., (to_client, to_backend)) = beside(async |machines, mut main| {
        let network = machines.peers();
        let address = PEER.to_string();
        let backends = network.bind(&address).await.expect("a free address");
        let mut client = network
            .connect(&WORKER.to_string())
            .await
            .expect("a client");
        client.write_all(b"ping").await.expect("some room");
        let (mut backend, _) = backends.accept().await.expect("the worker dials");
        let mut heard = [0; 4];
        backend.read_exact(&mut heard).await.expect("four bytes");

        let stopped = main.ask(RequestType::HardStop(HardStop {})).await;
        assert_eq!(stopped.expect("an answer").status(), ResponseStatus::Ok);
        let (mut to_client, mut to_backend) = (Vec::new(), Vec::new());
        client.read_to_end(&mut to_client).await.expect("an end");
        backend.read_to_end(&mut to_backend).await.expect("an end");
        (to_client, to_backend)
    });
    assert_eq!((to_client, to_backend), (Vec::new(), Vec::new()));
}

/// No socket of the worker outlives it, but the kernel goes on for the bytes that it wrote.
///
/// To SEE THIS RED: do not call `MoonpoolNetwork::drain` in `MoonpoolWorker::run`.
#[test]
fn what_a_worker_wrote_leaves_after_its_end() {
    // Moonpool holds 64 KiB of it, and the socket of the worker the rest.
    const SIZE: usize = 70_000;
    let (.., received) = beside(async |machines, mut main| {
        let network = machines.peers();
        let backends = network
            .bind(&PEER.to_string())
            .await
            .expect("a free address");
        let mut client = network
            .connect(&WORKER.to_string())
            .await
            .expect("a client");
        client.write_all(&[7; SIZE]).await.expect("some room");
        client.close().await.expect("an end");
        let (mut backend, _) = backends.accept().await.expect("the worker dials");
        machines.sleep(Duration::from_millis(10)).await;
        let stopped = main.ask(soft_stop()).await;
        assert_eq!(stopped.expect("an answer").status(), ResponseStatus::Ok);
        machines.sleep(Duration::from_millis(10)).await;
        let mut received = Vec::new();
        backend.read_to_end(&mut received).await.expect("an end");
        received
    });
    assert_eq!(received.len(), SIZE);
}

/// A main process that dies takes its workers with it, and one that asks for it as well.
#[test]
fn a_worker_ends_with_its_main_process() {
    let (time, story, ()) = beside(async |_, main| drop(main));
    // One turn hears that the channel has room, the next one that nobody is there.
    assert!(time < Duration::from_millis(1), "{time:?}");
    assert_eq!(story.turns, 2);
    let (_, _, answer) = beside(async |_, mut main| {
        let stopped = main.ask(RequestType::HardStop(HardStop {})).await;
        assert_eq!(stopped.expect("an answer").status(), ResponseStatus::Ok);
        main.ask(RequestType::Status(Status {})).await
    });
    assert_eq!(answer, None, "nobody is left to answer");
}

/// `moonpool-core` 0.9 has no datagram, and nobody was asked to carry those of this worker
/// (`DatagramNetwork`). It says so and goes on.
#[test]
fn a_udp_listener_is_refused() {
    let (.., answer) = beside(async |_, mut main| {
        let address = SocketAddr::new(WORKER.ip(), 53);
        let listener = ListenerBuilder::new_udp(address.into()).to_udp(None);
        let add = RequestType::AddUdpListener(listener.expect("a valid listener"));
        let added = main.ask(add).await.expect("an answer");
        assert_eq!(added.status(), ResponseStatus::Ok);
        let activate = activate(ListenerType::Udp, address);
        let refused = main.ask(activate).await.expect("an answer");
        main.ask(soft_stop()).await.expect("an answer");
        refused
    });
    assert_eq!(answer.status(), ResponseStatus::Failure, "{answer:?}");
}

/// A worker that nobody talks to looks at its clock once per second, and at nothing else.
#[test]
fn an_idle_worker_only_wakes_up_for_its_deadline() {
    let (_, story, ()) = beside(async |machines, mut main| {
        machines.sleep(Duration::from_secs(100)).await;
        main.ask(soft_stop()).await.expect("an answer");
    });
    assert!((100..=104).contains(&story.turns), "{story:?}");
}
