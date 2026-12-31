//! What the health checks cost a turn of the event loop as more clusters have one.
//!
//! Context: at the end of every turn, `Server::run` polls the two checkers of the
//! worker, `sozu_lib::health_check::HealthChecker` and `sozu_lib::udp::UdpHealthChecker`.
//! Each of them used to go through every cluster that has a check, to find those that
//! are due, and through every probe in flight, to find a free token for each new one.
//! The clusters are now kept in the order of their dates (`ProbeSchedule`,
//! `crates/proto/src/probe_schedule.rs`), and a turn looks at the first one. The tokens
//! that are lent are now remembered (`ProbeTokens`, `crates/proto/src/probe_tokens.rs`).
//!
//! This bench is the measurement behind those two changes, kept so the claims "a turn
//! costs the same however many clusters have a check" and "a new probe does not pay for
//! those in flight" can be measured again. It decides nothing itself, and nothing in CI
//! reads its numbers: a test cannot hold those claims, since a debug build still goes
//! through every cluster and every probe to check the schedule and the tokens
//! (`HealthChecker::check_nothing_missed`, `ProbeTokens::check_held`).
//!
//! One turn on the machine that measured it, before and after those changes, the median
//! of three runs:
//!
//! | clusters | 1 | 100 | 1 000 | 10 000 |
//! |---|---|---|---|---|
//! | `no_cluster_is_due/http` | 77 → 21 ns | 5.9 µs → 22 ns | 66 µs → 21 ns | 1.3 ms → 34 ns |
//! | `no_cluster_is_due/udp` | 34 → 34 ns | 2.9 µs → 29 ns | 43 µs → 26 ns | 0.9 ms → 25 ns |
//! | `ten_thousand_turns_per_second/http` | 65 → 20 ns | 7.3 µs → 23 ns | 63 µs → 33 ns | 1.0 ms → 0.4 µs |
//! | `ten_thousand_turns_per_second/udp` | 36 → 23 ns | 2.9 µs → 26 ns | 41 µs → 46 ns | 0.8 ms → 0.3 µs |
//! | `every_cluster_is_due/http` | 0.7 → 0.7 µs | 188 → 104 µs | 8.9 → 1.6 ms | 749 → 23 ms |
//! | `every_cluster_is_due/udp` | 0.4 → 0.4 µs | 126 → 53 µs | 8.0 → 0.8 ms | 747 → 14 ms |
//!
//! A TLS probe costs far more: 0.3 to 0.6 ms for its whole handshake, and 29 to 87 ms for
//! a hundred of them, in four runs on a machine that was busy with other work. Only the
//! turns of the checker are timed, not what the backends do. It launches 32 probes at most
//! in a turn: the longest turn of these hundred took 10 to 29 ms.
//!
//! ## Groups
//!
//! - `no_cluster_is_due`: the clock stands still. This is what most turns are: a cluster
//!   is due every ten seconds, and a busy worker turns thousands of times a second.
//! - `ten_thousand_turns_per_second`: the average turn of such a worker, with the turns
//!   that begin a cycle.
//! - `every_cluster_is_due`: the first turn of a worker, which probes every cluster.
//!
//! - `tls`: the probes of mode `TLS`, from the connection to the end of the handshake, with
//!   a backend that has an RSA key of 2048 bits. `whole` is the time that the turns took
//!   together for that many probes, and `longest_turn` the one that took the most. The
//!   work of the backends is done between two turns, and is not counted.
//!
//! There is no kernel here: a connection is refused at once in the first two groups, and
//! waits for ever in the last one, so a probe costs what the checker does.

use std::{
    cell::RefCell,
    hint::black_box,
    io::{self, ErrorKind, IoSlice, Read},
    net::{Ipv4Addr, Shutdown, SocketAddr},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use rustls::{
    RootCertStore, ServerConfig, ServerConnection,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use sozu_command_lib::proto::command::{
    BackendTlsConfig, BackendTlsVerification, HealthCheckConfig, HealthCheckMode, UdpHealthConfig,
};
use sozu_lib::{
    Interest, Token,
    backends::{Backend, BackendMap},
    clock,
    crypto::default_provider,
    health_check::HealthChecker,
    socket::{SocketResult, TransportProtocol},
    transport::{Network, Transport},
    udp::{UdpHealthChecker, UdpHealthSettings, UdpProbeNetwork},
};

/// How many clusters have a check.
const CLUSTERS: [u32; 4] = [1, 100, 1_000, 10_000];

/// The time between two cycles of a cluster.
const INTERVAL: Duration = Duration::from_secs(10);

/// A network where no backend answers.
#[derive(Clone, Copy)]
enum Nowhere {
    /// Every connection is refused at once.
    Refused,
    /// Every connection is left waiting.
    Silent,
}

impl Network for Nowhere {
    type Stream = Silence;
    type Listener = std::convert::Infallible;

    fn dial(&self, _: SocketAddr, _: Option<&str>) -> io::Result<Silence> {
        match self {
            Nowhere::Refused => Err(ErrorKind::ConnectionRefused.into()),
            Nowhere::Silent => Ok(Silence),
        }
    }

    fn register(&self, _: &mut Silence, _: Token, _: Interest) -> io::Result<()> {
        Ok(())
    }

    fn deregister(&self, _: &mut Silence) -> io::Result<()> {
        Ok(())
    }
}

impl UdpProbeNetwork for Nowhere {
    type Datagram = Silence;

    fn connect_datagram(&self, address: SocketAddr) -> io::Result<Silence> {
        self.dial(address, None)
    }

    fn register_datagram(&self, _: &mut Silence, _: Token) -> io::Result<()> {
        Ok(())
    }

    fn deregister_datagram(&self, _: &mut Silence) -> io::Result<()> {
        Ok(())
    }

    fn send(&self, _: &Silence, payload: &[u8]) -> io::Result<usize> {
        Ok(payload.len())
    }

    fn recv(&self, _: &Silence, _: &mut [u8]) -> io::Result<usize> {
        Err(ErrorKind::WouldBlock.into())
    }
}

/// A connection that is never established.
#[derive(Debug)]
struct Silence;

impl Transport for Silence {
    fn socket_read(&mut self, _: &mut [u8]) -> (usize, SocketResult) {
        (0, SocketResult::WouldBlock)
    }

    fn socket_write(&mut self, _: &[u8]) -> (usize, SocketResult) {
        (0, SocketResult::WouldBlock)
    }

    fn socket_write_vectored(&mut self, _: &[IoSlice]) -> (usize, SocketResult) {
        (0, SocketResult::WouldBlock)
    }

    fn protocol(&self) -> TransportProtocol {
        TransportProtocol::Tcp
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        None
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        None
    }

    fn raw_read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(ErrorKind::WouldBlock.into())
    }

    fn raw_write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(ErrorKind::WouldBlock.into())
    }

    fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
        Err(ErrorKind::WouldBlock.into())
    }

    fn shutdown(&self, _: Shutdown) -> io::Result<()> {
        Ok(())
    }

    fn connect_outcome(&self) -> io::Result<bool> {
        Ok(false)
    }

    fn set_nodelay(&self, _: bool) -> io::Result<()> {
        Ok(())
    }
}

/// The two checkers of a worker. One of them has clusters to probe.
struct Worker {
    http: HealthChecker<Nowhere>,
    udp: UdpHealthChecker<Nowhere>,
    backends: Rc<RefCell<BackendMap>>,
    network: Nowhere,
    now: Instant,
}

impl Worker {
    fn new(network: Nowhere) -> Self {
        Worker {
            http: HealthChecker::new(clock::tls_time(), Arc::new(RootCertStore::empty())),
            udp: UdpHealthChecker::new(),
            backends: Rc::new(RefCell::new(BackendMap::new())),
            network,
            now: Instant::now(),
        }
    }

    /// Add a cluster of one backend, which no check marks down.
    fn add_cluster(&mut self, index: u32, is_udp: bool) {
        let cluster_id = format!("app_{index:08x}-3b07-4bd2-a9f5-9d1c6e0f7a52");
        let address = (Ipv4Addr::from_bits(0x0a00_0000 + index), 80).into();
        let backend = Backend::new("backend-0", address, None, None, None);
        self.backends.borrow_mut().add_backend(&cluster_id, backend);
        if is_udp {
            self.probe_over_udp(&cluster_id);
        } else {
            self.check(&cluster_id);
        }
    }

    fn check(&mut self, cluster_id: &str) {
        let config = HealthCheckConfig {
            uri: "/".to_owned(),
            interval: INTERVAL.as_secs() as u32,
            timeout: 5,
            healthy_threshold: 1,
            unhealthy_threshold: u32::MAX,
            ..Default::default()
        };
        self.backends
            .borrow_mut()
            .set_health_check_config(cluster_id, Some(config));
    }

    fn probe_over_udp(&mut self, cluster_id: &str) {
        let settings = UdpHealthSettings::from_proto(&UdpHealthConfig {
            fall: Some(u32::MAX),
            probe_interval_seconds: Some(INTERVAL.as_secs() as u32),
            ..Default::default()
        });
        self.udp
            .set_cluster(cluster_id, Some(settings), &self.network);
        self.backends
            .borrow_mut()
            .set_udp_health_prober(cluster_id, true);
    }

    /// What a turn does with the checkers, `elapsed` after the last one.
    fn turn(&mut self, elapsed: Duration) {
        self.now += elapsed;
        if !self.http.is_idle(&self.backends) {
            self.http.poll(&self.backends, &self.network, self.now);
        }
        if !self.udp.is_idle() {
            self.udp.poll(&self.backends, &self.network, self.now);
        }
    }
}

/// Measure turns that come `elapsed` after one another.
fn bench_turns(criterion: &mut Criterion, group: &str, elapsed: Duration) {
    let mut group = criterion.benchmark_group(format!("health_check_turn/{group}"));
    for (checker, is_udp) in [("http", false), ("udp", true)] {
        for clusters in CLUSTERS {
            // Each cluster begins its cycles at another time. In the end, the first one is
            // almost due again.
            let mut worker = Worker::new(Nowhere::Refused);
            for index in 0..clusters {
                worker.add_cluster(index, is_udp);
                worker.turn(INTERVAL / clusters);
            }
            group.bench_function(BenchmarkId::new(checker, clusters), |bencher| {
                bencher.iter(|| black_box(&mut worker).turn(elapsed));
            });
        }
    }
    group.finish();
}

fn no_cluster_is_due(criterion: &mut Criterion) {
    bench_turns(criterion, "no_cluster_is_due", Duration::ZERO);
}

fn ten_thousand_turns_per_second(criterion: &mut Criterion) {
    let elapsed = Duration::from_micros(100);
    bench_turns(criterion, "ten_thousand_turns_per_second", elapsed);
}

fn every_cluster_is_due(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("health_check_turn/every_cluster_is_due");
    group.sample_size(10);
    for (checker, is_udp) in [("http", false), ("udp", true)] {
        for clusters in CLUSTERS {
            let first_turn = || {
                let mut worker = Worker::new(Nowhere::Silent);
                (0..clusters).for_each(|index| worker.add_cluster(index, is_udp));
                let start = Instant::now();
                worker.turn(Duration::ZERO);
                start.elapsed()
            };
            group.bench_function(BenchmarkId::new(checker, clusters), |bencher| {
                bencher.iter_custom(|turns| (0..turns).map(|_| first_turn()).sum());
            });
        }
    }
    group.finish();
}

/// A fixture of the e2e tests. The published crate has no such file, so it is not read
/// before the bench runs.
fn asset(name: &str) -> String {
    let directory = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../testing/e2e/assets/health_tls"
    );
    std::fs::read_to_string(format!("{directory}/{name}.pem")).expect("a fixture")
}

/// The two ends of a connection with a TLS backend, in memory.
#[derive(Debug)]
struct Wire {
    backend: ServerConnection,
    to_probe: Vec<u8>,
    to_backend: Vec<u8>,
}

/// The connection of a probe to a TLS backend.
#[derive(Debug)]
struct Secured(Rc<RefCell<Wire>>);

/// A network where every backend speaks TLS.
struct SecuredNetwork {
    config: Arc<ServerConfig>,
    wires: RefCell<Vec<Rc<RefCell<Wire>>>>,
    /// The probes in flight, by index in `wires`.
    tokens: RefCell<Vec<Option<Token>>>,
}

impl Network for SecuredNetwork {
    type Stream = Secured;
    type Listener = std::convert::Infallible;

    fn dial(&self, _: SocketAddr, _: Option<&str>) -> io::Result<Secured> {
        let wire = Rc::new(RefCell::new(Wire {
            backend: ServerConnection::new(Arc::clone(&self.config)).expect("a session"),
            to_probe: Vec::new(),
            to_backend: Vec::new(),
        }));
        self.wires.borrow_mut().push(Rc::clone(&wire));
        self.tokens.borrow_mut().push(None);
        Ok(Secured(wire))
    }

    fn register(&self, stream: &mut Secured, token: Token, _: Interest) -> io::Result<()> {
        self.set_token(stream, Some(token));
        Ok(())
    }

    fn deregister(&self, stream: &mut Secured) -> io::Result<()> {
        self.set_token(stream, None);
        Ok(())
    }
}

impl SecuredNetwork {
    fn set_token(&self, stream: &Secured, token: Option<Token>) {
        let wires = self.wires.borrow();
        let index = wires.iter().position(|wire| Rc::ptr_eq(wire, &stream.0));
        self.tokens.borrow_mut()[index.expect("dialed here")] = token;
    }

    /// Have each backend answer, and return the probes in flight.
    fn answer(&self) -> Vec<Token> {
        for wire in self.wires.borrow().iter() {
            let mut wire = wire.borrow_mut();
            let received = std::mem::take(&mut wire.to_backend);
            let mut received = &received[..];
            while !received.is_empty() {
                wire.backend.read_tls(&mut received).expect("a slice");
                wire.backend.process_new_packets().expect("a good probe");
            }
            let mut flight = Vec::new();
            while wire.backend.wants_write() {
                wire.backend.write_tls(&mut flight).expect("a vector");
            }
            wire.to_probe.append(&mut flight);
        }
        self.tokens.borrow().iter().flatten().copied().collect()
    }
}

impl Transport for Secured {
    fn socket_read(&mut self, _: &mut [u8]) -> (usize, SocketResult) {
        (0, SocketResult::WouldBlock)
    }

    fn socket_write(&mut self, _: &[u8]) -> (usize, SocketResult) {
        (0, SocketResult::WouldBlock)
    }

    fn socket_write_vectored(&mut self, _: &[IoSlice]) -> (usize, SocketResult) {
        (0, SocketResult::WouldBlock)
    }

    fn protocol(&self) -> TransportProtocol {
        TransportProtocol::Tcp
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        None
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        None
    }

    fn raw_read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let mut wire = self.0.borrow_mut();
        let size = (&wire.to_probe[..]).read(bytes)?;
        if size == 0 {
            return Err(ErrorKind::WouldBlock.into());
        }
        wire.to_probe.drain(..size);
        Ok(size)
    }

    fn raw_write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().to_backend.extend(bytes);
        Ok(bytes.len())
    }

    fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
        Err(ErrorKind::WouldBlock.into())
    }

    fn shutdown(&self, _: Shutdown) -> io::Result<()> {
        Ok(())
    }

    fn connect_outcome(&self) -> io::Result<bool> {
        Ok(true)
    }

    fn set_nodelay(&self, _: bool) -> io::Result<()> {
        Ok(())
    }
}

/// How long the turns took that `probes` need, from the first one to the end of each
/// handshake: together, and for the longest one.
fn shake(config: &Arc<ServerConfig>, ca: &str, probes: u32) -> (Duration, Duration) {
    let backends = Rc::new(RefCell::new(BackendMap::new()));
    for index in 0..probes {
        let address = (Ipv4Addr::from_bits(0x0a00_0000 + index), 443).into();
        let backend = Backend::new(&format!("backend-{index}"), address, None, None, None);
        backends.borrow_mut().add_backend("app", backend);
    }
    let check = HealthCheckConfig {
        mode: HealthCheckMode::Tls as i32,
        interval: INTERVAL.as_secs() as u32,
        timeout: 5,
        healthy_threshold: 1,
        unhealthy_threshold: 1,
        tls: Some(BackendTlsConfig {
            server_name: Some("app.internal".to_owned()),
            verification: Some(BackendTlsVerification::CaCertificates as i32),
            ca_certificates: vec![ca.to_owned()],
        }),
        ..Default::default()
    };
    backends
        .borrow_mut()
        .set_health_check_config("app", Some(check));
    let network = SecuredNetwork {
        config: Arc::clone(config),
        wires: RefCell::default(),
        tokens: RefCell::default(),
    };
    let mut checker = HealthChecker::new(clock::tls_time(), Arc::new(RootCertStore::empty()));
    let now = Instant::now();
    let (mut whole, mut longest) = (Duration::ZERO, Duration::ZERO);
    loop {
        let start = Instant::now();
        checker.poll(&backends, &network, now);
        let turn = start.elapsed();
        whole += turn;
        longest = longest.max(turn);
        let in_flight = network.answer();
        if in_flight.is_empty() && !checker.has_launches_left() {
            break;
        }
        in_flight.into_iter().for_each(|token| checker.ready(token));
    }
    let wires = network.wires.borrow();
    assert_eq!(wires.len(), probes as usize);
    let is_over = |wire: &Rc<RefCell<Wire>>| !wire.borrow().backend.is_handshaking();
    assert!(wires.iter().all(is_over), "every handshake went to its end");
    (whole, longest)
}

fn tls(criterion: &mut Criterion) {
    let chain = vec![CertificateDer::from_pem_slice(asset("app").as_bytes()).expect("PEM")];
    let key = PrivateKeyDer::from_pem_slice(asset("key").as_bytes()).expect("a key");
    let config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .expect("the versions of the provider")
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .expect("a server");
    let config = Arc::new(config);
    let ca = asset("ca");
    let mut group = criterion.benchmark_group("health_check_turn/tls");
    group.sample_size(10);
    for probes in [1, 100] {
        group.bench_function(BenchmarkId::new("whole", probes), |bencher| {
            bencher.iter_custom(|runs| (0..runs).map(|_| shake(&config, &ca, probes).0).sum());
        });
        group.bench_function(BenchmarkId::new("longest_turn", probes), |bencher| {
            bencher.iter_custom(|runs| (0..runs).map(|_| shake(&config, &ca, probes).1).sum());
        });
    }
    group.finish();
}

/// What a worker pays once, before it serves, for the authorities of this machine.
fn system_roots(criterion: &mut Criterion) {
    let count = sozu_lib::system_roots::load().len();
    criterion.bench_function(&format!("system_roots/load/{count}"), |bencher| {
        bencher.iter(sozu_lib::system_roots::load);
    });
}

criterion_group!(
    benches,
    no_cluster_is_due,
    ten_thousand_turns_per_second,
    every_cluster_is_due,
    tls,
    system_roots
);
criterion_main!(benches);
