//! What one datagram costs the sans-io UDP core as its flow table grows.
//!
//! Context: `sozu_lib::protocol::udp::manager::UdpManager` arms one timer for
//! the whole table, on the earliest idle deadline of its flows, and
//! `UdpManager::reschedule` recomputes that deadline after every forwarded
//! datagram and every closed flow. It used to recompute it with a pass over
//! the slab of flows, so each datagram cost as much as the table was large:
//! 1.7 µs at 500 flows, 37 µs at 10 000 and 0.8 ms at 100 000 in the first
//! group below, on the machine that measured it, against 0.2 µs, 0.4 µs and
//! 1 µs now. A table that fell due in one tick of the timer wheel, which is
//! what a burst of one-datagram sources leaves behind, cost the square of
//! its size, because each close rescheduled in turn: 55 s for 100 000 flows,
//! in one call.
//!
//! The flows are now also kept ordered by deadline (`UdpManager::deadlines`),
//! so the earliest deadline is the head of that index. This bench is the
//! measurement behind that change, kept so the claim "a datagram costs the
//! same whatever the table holds" can be re-measured rather than re-argued.
//! It decides nothing itself, and nothing in CI reads its numbers: the tests
//! cannot hold a complexity, since a debug build runs the full invariant
//! sweep (`UdpManager::check_invariants`), itself a pass over the table,
//! after every input.
//!
//! ## Groups
//!
//! - `client_datagram_known_flow`: one client datagram on a flow of the
//!   table. A table lookup, a refresh of the flow's deadline, which moves its
//!   entry of the index, an owned copy of the payload, and `reschedule`.
//! - `backend_reply_known_flow`: the same from the backend side.
//! - `fill_then_expire`: admit `n` flows, then deliver the one timer expiry
//!   that finds all of them due. The two phases that were quadratic.
//!
//! ## Clock
//!
//! Every datagram arrives one microsecond after the previous one. With a
//! clock that stood still a refresh would leave each deadline where it was,
//! and the index would never be touched: the bench would then measure the
//! table lookup alone.
//!
//! ## Probe order
//!
//! The known-flow groups probe the table in a seeded pseudo-random order
//! (`next_probe`), so successive datagrams land on flows that are far apart
//! in the slab and in the index. An ascending walk would keep one B-tree leaf
//! and a few slab pages hot, which flatters every size alike and the largest
//! most. A walk with a fixed stride spreads the slab but not the index: after
//! one lap the flows are refreshed in the order they were last refreshed, so
//! every datagram removes the head of the index and appends to its tail, the
//! cheapest move there is.
//!
//! ## Why these `n`
//!
//! 500 is the `max_connections` of the sample configuration, which caps the
//! automatic `max_flows`; 10 000 is the `max_connections` of the packaged
//! configuration; 100 000 is a table an operator sets by hand on a resolver
//! or a syslog collector.

use std::{
    hint::black_box,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use sozu_lib::protocol::udp::{BackendSource, ClusterConfig, ManagerInput, UdpManager};

/// Table sizes, see "Why these `n`".
const TABLE_SIZES: [u32; 3] = [500, 10_000, 100_000];

/// Where the probe order starts, see "Probe order". Any non-zero value does.
const PROBE_SEED: u64 = 0x9e37_79b9_7f4a_7c15;

/// The idle timeout of the bench cluster, in both directions: the default.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The address the listener is bound to, which the core only reads to build
/// a PROXY protocol header.
const LISTENER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 53);

/// A cluster of one backend that always serves.
struct OneBackend;

impl BackendSource for OneBackend {
    fn select(
        &mut self,
        _cluster: &str,
        _key: Option<u64>,
        _now: Instant,
    ) -> Option<(String, SocketAddr)> {
        Some((
            "backend-0".to_owned(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5300),
        ))
    }
}

/// The `n`-th client: 1 024 ports per address, addresses from `10.0.0.0` up.
fn source(n: u32) -> SocketAddr {
    let [a, b, c, d] = (0x0a00_0000u32 + (n >> 10)).to_be_bytes();
    SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(a, b, c, d)),
        10_000 + (n & 0x3ff) as u16,
    )
}

/// The next flow to probe among `flows`: one xorshift64 step, whose high
/// half is scaled to the table rather than reduced by a division the bench
/// would then measure.
fn next_probe(state: &mut u64, flows: u32) -> u32 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    (((x >> 32) * u64::from(flows)) >> 32) as u32
}

/// Drain the output queue as the shell does after every input, and return
/// how many outputs it held.
fn drain(manager: &mut UdpManager) -> usize {
    let mut outputs = 0;
    while let Some(output) = manager.poll_output() {
        black_box(&output);
        outputs += 1;
    }
    outputs
}

/// One client datagram from `src`, drained.
fn client_datagram(manager: &mut UdpManager, src: SocketAddr, now: Instant) -> usize {
    manager.handle_input(
        ManagerInput::ClientDatagram {
            src,
            dst: LISTENER,
            payload: b"q",
            backends: &mut OneBackend,
        },
        now,
    );
    drain(manager)
}

/// A table of `flows` flows admitted one microsecond apart from `epoch`,
/// under a cap that leaves it room.
fn table_of(flows: u32, epoch: Instant) -> UdpManager {
    let cluster = ClusterConfig {
        cluster: "bench".into(),
        front_timeout: IDLE_TIMEOUT,
        back_timeout: IDLE_TIMEOUT,
        ..Default::default()
    };
    let mut manager = UdpManager::new(cluster, flows as usize, 1500, 0x5eed);
    for n in 0..flows {
        client_datagram(
            &mut manager,
            source(n),
            epoch + Duration::from_micros(u64::from(n)),
        );
    }
    assert_eq!(manager.flow_count(), flows as usize);
    manager
}

/// One client datagram on a known flow.
fn bench_client_datagram_known_flow(c: &mut Criterion) {
    let mut group = c.benchmark_group("udp_flow_table/client_datagram_known_flow");
    for flows in TABLE_SIZES {
        let epoch = Instant::now();
        let mut manager = table_of(flows, epoch);
        let mut tick = u64::from(flows);
        let mut order = PROBE_SEED;
        group.bench_with_input(BenchmarkId::from_parameter(flows), &flows, |b, _| {
            b.iter(|| {
                tick += 1;
                let probe = next_probe(&mut order, flows);
                black_box(client_datagram(
                    &mut manager,
                    source(probe),
                    epoch + Duration::from_micros(tick),
                ))
            });
        });
        assert_eq!(manager.flow_count(), flows as usize, "no flow may expire");
    }
    group.finish();
}

/// One backend reply on a known flow.
fn bench_backend_reply_known_flow(c: &mut Criterion) {
    let mut group = c.benchmark_group("udp_flow_table/backend_reply_known_flow");
    for flows in TABLE_SIZES {
        let epoch = Instant::now();
        let mut manager = table_of(flows, epoch);
        let mut tick = u64::from(flows);
        let mut order = PROBE_SEED;
        group.bench_with_input(BenchmarkId::from_parameter(flows), &flows, |b, _| {
            b.iter(|| {
                tick += 1;
                let probe = next_probe(&mut order, flows);
                // The slab hands out ids from 0 up and none was freed, so the
                // ids are `0..flows`.
                manager.handle_input(
                    ManagerInput::BackendDatagram {
                        flow: probe as usize,
                        payload: b"r",
                    },
                    epoch + Duration::from_micros(tick),
                );
                black_box(drain(&mut manager))
            });
        });
        assert_eq!(manager.flow_count(), flows as usize, "no flow may expire");
    }
    group.finish();
}

/// Admit `n` flows, then the one expiry that finds every one of them due.
fn bench_fill_then_expire(c: &mut Criterion) {
    let mut group = c.benchmark_group("udp_flow_table/fill_then_expire");
    // One iteration admits and closes a whole table: a handful of samples is
    // enough to see a cost per flow that does or does not grow with `n`.
    group.sample_size(10);
    for flows in TABLE_SIZES {
        group.throughput(Throughput::Elements(u64::from(flows)));
        group.bench_with_input(BenchmarkId::from_parameter(flows), &flows, |b, &flows| {
            b.iter_batched(
                Instant::now,
                |epoch| {
                    let mut manager = table_of(flows, epoch);
                    // Past every deadline: the last flow was admitted `flows`
                    // microseconds after `epoch`.
                    manager.handle_timeout(epoch + IDLE_TIMEOUT + Duration::from_secs(1));
                    let outputs = drain(&mut manager);
                    assert_eq!(manager.flow_count(), 0, "every flow was due");
                    black_box(outputs)
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_client_datagram_known_flow,
    bench_backend_reply_known_flow,
    bench_fill_then_expire
);
criterion_main!(benches);
