//! What the health checks cost a turn of the event loop as more clusters have one.
//!
//! Context: at the end of every turn, `Server::run` polls the two checkers of the
//! worker, `sozu_lib::health_check::HealthChecker` and `sozu_lib::udp::UdpHealthChecker`.
//! Each of them used to go through every cluster that has a check, to find those that
//! are due. The clusters are now kept in the order of their dates (`ProbeSchedule`,
//! `crates/lib/src/probe_schedule.rs`), and a turn looks at the first one.
//!
//! This bench is the measurement behind that change, kept so the claim "a turn costs
//! the same however many clusters have a check" can be measured again. It decides
//! nothing itself, and nothing in CI reads its numbers: a test cannot hold that claim,
//! since a debug build still goes through every cluster to check the schedule
//! (`HealthChecker::check_nothing_missed`).
//!
//! One turn on the machine that measured it, before and after that change, the median of
//! three runs:
//!
//! | clusters | 1 | 100 | 1 000 | 10 000 |
//! |---|---|---|---|---|
//! | `no_cluster_is_due/http` | 77 → 21 ns | 5.9 µs → 22 ns | 66 µs → 21 ns | 1.3 ms → 34 ns |
//! | `no_cluster_is_due/udp` | 34 → 34 ns | 2.9 µs → 29 ns | 43 µs → 26 ns | 0.9 ms → 25 ns |
//! | `ten_thousand_turns_per_second/http` | 65 → 20 ns | 7.3 µs → 23 ns | 63 µs → 33 ns | 1.0 ms → 0.4 µs |
//! | `ten_thousand_turns_per_second/udp` | 36 → 23 ns | 2.9 µs → 26 ns | 41 µs → 46 ns | 0.8 ms → 0.3 µs |
//!
//! ## Groups
//!
//! - `no_cluster_is_due`: the clock stands still. This is what most turns are: a cluster
//!   is due every ten seconds, and a busy worker turns thousands of times a second.
//! - `ten_thousand_turns_per_second`: the average turn of such a worker, with the turns
//!   that begin a cycle. Every connection is refused at once, so a probe costs what the
//!   checker does and nothing of the kernel.

use std::{
    cell::RefCell,
    hint::black_box,
    io::{self, ErrorKind},
    net::{Ipv4Addr, SocketAddr},
    rc::Rc,
    time::{Duration, Instant},
};

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use mio::net::{TcpStream, UdpSocket};
use sozu_command_lib::proto::command::{HealthCheckConfig, UdpHealthConfig};
use sozu_lib::{
    Interest, Token,
    backends::{Backend, BackendMap},
    health_check::HealthChecker,
    transport::Network,
    udp::{UdpHealthChecker, UdpHealthSettings, UdpProbeNetwork},
};

/// How many clusters have a check.
const CLUSTERS: [u32; 4] = [1, 100, 1_000, 10_000];

/// The time between two cycles of a cluster.
const INTERVAL: Duration = Duration::from_secs(10);

/// A network on which every connection is refused at once.
struct Refusing;

impl Network for Refusing {
    type Stream = TcpStream;

    fn dial(&self, _: SocketAddr, _: Option<&str>) -> io::Result<TcpStream> {
        Err(ErrorKind::ConnectionRefused.into())
    }

    fn register(&self, _: &mut TcpStream, _: Token, _: Interest) -> io::Result<()> {
        Ok(())
    }

    fn deregister(&self, _: &mut TcpStream) -> io::Result<()> {
        Ok(())
    }
}

impl UdpProbeNetwork for Refusing {
    type Datagram = UdpSocket;

    fn connect_datagram(&self, _: SocketAddr) -> io::Result<UdpSocket> {
        Err(ErrorKind::ConnectionRefused.into())
    }

    fn register_datagram(&self, _: &mut UdpSocket, _: Token) -> io::Result<()> {
        Ok(())
    }

    fn deregister_datagram(&self, _: &mut UdpSocket) -> io::Result<()> {
        Ok(())
    }

    fn send(&self, _: &UdpSocket, _: &[u8]) -> io::Result<usize> {
        Err(ErrorKind::ConnectionRefused.into())
    }

    fn recv(&self, _: &UdpSocket, _: &mut [u8]) -> io::Result<usize> {
        Err(ErrorKind::ConnectionRefused.into())
    }
}

/// The two checkers of a worker. One of them has clusters to probe.
struct Worker {
    http: HealthChecker<Refusing>,
    udp: UdpHealthChecker<Refusing>,
    backends: Rc<RefCell<BackendMap>>,
    now: Instant,
}

impl Worker {
    /// A worker of `clusters` clusters of one backend, which no check marks down. Each
    /// began its cycle at another time, and the first one is almost due again.
    fn new(clusters: u32, is_udp: bool) -> Self {
        let mut worker = Worker {
            http: HealthChecker::new(),
            udp: UdpHealthChecker::new(),
            backends: Rc::new(RefCell::new(BackendMap::new())),
            now: Instant::now(),
        };
        for index in 0..clusters {
            let cluster_id = format!("app_{index:08x}-3b07-4bd2-a9f5-9d1c6e0f7a52");
            let address = (Ipv4Addr::from_bits(0x0a00_0000 + index), 80).into();
            let backend = Backend::new("backend-0", address, None, None, None);
            worker
                .backends
                .borrow_mut()
                .add_backend(&cluster_id, backend);
            if is_udp {
                worker.probe_over_udp(&cluster_id);
            } else {
                worker.check(&cluster_id);
            }
            worker.turn(INTERVAL / clusters);
        }
        worker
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
        self.udp.set_cluster(cluster_id, Some(settings), &Refusing);
        self.backends
            .borrow_mut()
            .set_udp_health_prober(cluster_id, true);
    }

    /// What a turn does with the checkers, `elapsed` after the last one.
    fn turn(&mut self, elapsed: Duration) {
        self.now += elapsed;
        if !self.http.is_idle(&self.backends) {
            self.http.poll(&self.backends, &Refusing, self.now);
        }
        if !self.udp.is_idle() {
            self.udp.poll(&self.backends, &Refusing, self.now);
        }
    }
}

/// Measure turns that come `elapsed` after one another.
fn bench_turns(criterion: &mut Criterion, group: &str, elapsed: Duration) {
    let mut group = criterion.benchmark_group(format!("health_check_turn/{group}"));
    for (checker, is_udp) in [("http", false), ("udp", true)] {
        for clusters in CLUSTERS {
            let mut worker = Worker::new(clusters, is_udp);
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

criterion_group!(benches, no_cluster_is_due, ten_thousand_turns_per_second);
criterion_main!(benches);
