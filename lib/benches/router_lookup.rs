//! Benchmarks for `Router::lookup`, the per-request routing decision.
//!
//! Every request goes through one lookup, so this is the cost the path-rule
//! divergence check (`lib/src/router/canonical_path.rs`) adds on top of the
//! historical raw match. Three cases are measured, on a route table holding
//! [`OTHER_HOSTS`] unrelated hostnames plus five path rules on the host under
//! test:
//!
//! - "canonical": a path the fast scan accepts as canonical, the common case,
//!   which must cost the scan alone;
//! - "non_canonical_agreeing": a path with a dot segment and a doubled slash
//!   every reading of which selects the same rule as the raw path, the slow
//!   path a legitimate client can take;
//! - "canonical_on_non_canonical_pattern_listener": the canonical path again,
//!   on a route table that also holds one `/%61pi` prefix rule on another
//!   host, which a reading rewrites and which takes every request of that
//!   listener off the fast path.
//!
//! It also counts heap allocations per lookup with a counting global
//! allocator, and asserts that the canonical case allocates no more than the
//! raw lookup did before the check ([`RAW_LOOKUP_ALLOCATIONS`]): a wall-clock
//! number alone cannot show that.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicUsize, Ordering},
};

use criterion::{Criterion, criterion_group, criterion_main};
use sozu_lib::{
    protocol::http::parser::Method,
    router::{MethodRule, PathRule, Route, Router},
};

struct CountingAllocator;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Unrelated hostnames in the trie, so the walk is not a one-node toy.
const OTHER_HOSTS: usize = 1000;
const HOST: &str = "lolcatho.st";
const CANONICAL: &str = "/static/js/app.min.js?v=3";
const NON_CANONICAL_AGREEING: &str = "/static/./js//app.min.js?v=3";
/// Heap allocations of one lookup of [`CANONICAL`] on this route table before
/// the divergence check existed, measured with this allocator on the router of
/// 118e2aede: the "canonical" case must stay at or under it.
const RAW_LOOKUP_ALLOCATIONS: usize = 2;

fn route_table(with_non_canonical_pattern: bool) -> Router {
    let mut router = Router::new();
    let any_method = MethodRule::new(None);
    for i in 0..OTHER_HOSTS {
        let hostname = format!("app-{i}.example.com");
        assert!(router.add_tree_rule(
            hostname.as_bytes(),
            &PathRule::Prefix("/".to_owned()),
            &any_method,
            &Route::ClusterId(format!("app-{i}").into()),
        ));
    }
    for (path, cluster) in [
        ("/", "public"),
        ("/admin", "admin"),
        ("/internal", "internal"),
        ("/api", "api"),
        ("/static", "static"),
    ] {
        assert!(router.add_tree_rule(
            HOST.as_bytes(),
            &PathRule::Prefix(path.to_owned()),
            &any_method,
            &Route::ClusterId(cluster.into()),
        ));
    }
    if with_non_canonical_pattern {
        assert!(router.add_tree_rule(
            b"app-0.example.com",
            &PathRule::Prefix("/%61pi".to_owned()),
            &any_method,
            &Route::ClusterId("encoded".into()),
        ));
    }
    router
}

fn cases() -> [(&'static str, Router, &'static str); 3] {
    [
        ("canonical", route_table(false), CANONICAL),
        (
            "non_canonical_agreeing",
            route_table(false),
            NON_CANONICAL_AGREEING,
        ),
        (
            "canonical_on_non_canonical_pattern_listener",
            route_table(true),
            CANONICAL,
        ),
    ]
}

fn report_allocations() {
    for (label, router, path) in cases() {
        let lookups = 10_000;
        let before = ALLOCATIONS.load(Ordering::Relaxed);
        for _ in 0..lookups {
            let routed = router.lookup(HOST, path, &Method::Get);
            assert!(routed.is_ok(), "{label}: the bench path must route");
            black_box(routed.ok());
        }
        let after = ALLOCATIONS.load(Ordering::Relaxed);
        println!(
            "allocations_per_lookup case={label}: {:.3}",
            (after - before) as f64 / lookups as f64
        );
        if label == "canonical" {
            assert!(
                after - before <= RAW_LOOKUP_ALLOCATIONS * lookups,
                "a canonical lookup allocates more than the raw lookup did: {} over {lookups} lookups",
                after - before,
            );
        }
    }
}

fn bench_lookup(c: &mut Criterion) {
    report_allocations();
    let mut group = c.benchmark_group("router_lookup");
    for (label, router, path) in cases() {
        group.bench_function(label, |bencher| {
            bencher.iter(|| {
                black_box(router.lookup(black_box(HOST), black_box(path), &Method::Get)).is_ok()
            })
        });
    }
    group.finish();
}

criterion_group!(benches, bench_lookup);
criterion_main!(benches);
