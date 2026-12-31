//! Benchmarks for returning a buffer to the worker's buffer pool.
//!
//! `Drop for Checkout` (`crates/proto/src/pool.rs`) clears the whole buffer before it
//! goes back to the pool, so that the next session never finds the bytes of
//! the previous one. This bench measures one `Pool::checkout` followed by the
//! drop that hands the buffer back, which is what every session pays twice
//! (one buffer per direction) and an H2 connection pays twice per stream.
//!
//! Two cases are measured for each buffer size:
//!
//! - `steady`: the same buffer is checked out and returned again and again.
//!   Its pages are resident, so this is the cost of the clearing itself, and
//!   the cost a worker pays once its pool has warmed up.
//! - `first_use`: every iteration returns a buffer from a pool created for
//!   it. The pool is an anonymous memory map, and a page nobody has written
//!   to is not backed by memory yet: clearing the whole buffer is the first
//!   write to most of its pages, so this case adds the page faults. A worker
//!   pays it once per buffer, the first time that buffer goes back to the
//!   pool, and keeps the pages afterwards.
//! - `cold`: 512 buffers, what 256 sessions hold, are checked out, each
//!   receives a 512-byte message, and all of them are returned; the time is
//!   per batch, the throughput per buffer. Together they outgrow the
//!   per-core caches, so most of each clearing writes memory that is no
//!   longer cached, as in a worker serving many sessions at once.
//!
//! `16393` is the default `buffer_size` (one 16 KiB H2 frame and its 9-byte
//! header), `4096` the smallest common one and `65536` a large one.

use std::{hint::black_box, io::Write};

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use sozu_lib::pool::Pool;

const BUFFER_SIZES: [usize; 3] = [4096, 16_393, 65_536];
const COLD_BUFFERS: usize = 512;
const MESSAGE: [u8; 512] = [b'm'; 512];

fn pool_checkin(c: &mut Criterion) {
    let mut group = c.benchmark_group("pool_checkin");
    for buffer_size in BUFFER_SIZES {
        group.throughput(Throughput::Bytes(buffer_size as u64));

        group.bench_with_input(
            BenchmarkId::new("steady", buffer_size),
            &buffer_size,
            |b, &buffer_size| {
                let mut pool = Pool::with_capacity(1, 1, buffer_size);
                b.iter(|| {
                    let buffer = pool.checkout().expect("the only buffer is free");
                    drop(black_box(buffer));
                });
            },
        );

        group.bench_with_input(
            BenchmarkId::new("first_use", buffer_size),
            &buffer_size,
            |b, &buffer_size| {
                b.iter_batched(
                    || Pool::with_capacity(1, 1, buffer_size),
                    |mut pool| {
                        let buffer = pool.checkout().expect("the only buffer is free");
                        drop(black_box(buffer));
                        // Returned, so that unmapping the pool is not timed.
                        pool
                    },
                    BatchSize::SmallInput,
                );
            },
        );
    }

    // One iteration returns all the buffers: the time is per batch, the
    // throughput per buffer.
    let buffer_size = 16_393;
    group.throughput(Throughput::Elements(COLD_BUFFERS as u64));
    group.bench_with_input(
        BenchmarkId::new("cold", buffer_size),
        &buffer_size,
        |b, &buffer_size| {
            let mut pool = Pool::with_capacity(COLD_BUFFERS, COLD_BUFFERS, buffer_size);
            b.iter_batched(
                || {
                    (0..COLD_BUFFERS)
                        .map(|_| {
                            let mut buffer = pool.checkout().expect("the pool holds them all");
                            buffer.write_all(&MESSAGE).expect("the message fits");
                            buffer
                        })
                        .collect::<Vec<_>>()
                },
                |buffers| drop(black_box(buffers)),
                BatchSize::PerIteration,
            );
        },
    );
    group.finish();
}

criterion_group!(benches, pool_checkin);
criterion_main!(benches);
