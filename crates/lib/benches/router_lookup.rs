//! Benchmarks for `Router::lookup`, the per-request routing decision.
//!
//! Every request goes through one lookup, so this is the cost the path-rule
//! divergence check (`crates/lib/src/router/canonical_path.rs`) adds on top of the
//! historical raw match. Ten cases are measured, on a route table holding
//! [`OTHER_HOSTS`] unrelated hostnames plus five path rules on the host under
//! test:
//!
//! - "canonical": a path the fast scan accepts as stable, the common case,
//!   which must cost the scan alone;
//! - "non_canonical_agreeing": a path with a dot segment and a doubled slash
//!   every reading of which selects the same rule as the raw path, the slow
//!   path a legitimate client can take; it holds no escape, so only the
//!   readings of the canonical form's own decoding run;
//! - "canonical_on_non_canonical_pattern_listener": the canonical path again,
//!   on a route table that also holds one `/%61pi` prefix rule on another
//!   host, which a reading rewrites and which takes every request of that
//!   listener off the fast path;
//! - "escaped_space" and "escaped_non_ascii": `/files/my%20file.txt` and
//!   `/caf%C3%A9/menu`, ordinary traffic whose escapes the canonical form
//!   keeps and a decoding backend decodes, so they leave the fast path;
//! - "raw_non_ascii": `/café/menu`, a raw byte above 0x7F, which kawa
//!   delivers with `tolerant-http1-parser` (bytes 0xA0 to 0xFF, and `é` is
//!   0xC3 0xA9) and HTTP/2 always does; no reading changes it;
//! - "raw_backslash": `/files/a\b.txt`, a raw `\`, which the decoding that
//!   reads it as `/` and the URL stage both read;
//! - "twenty_readings_distinct": a path every one of whose twenty readings as
//!   sent is distinct and selects the raw path's rule;
//! - "every_lookup_distinct": a path with as many distinct forms as the check
//!   looks up at most (`MAX_CHECK_LOOKUPS`, 34), every one selecting the raw
//!   path's rule, the most the check can cost in lookups;
//! - "long_separators_and_dots": a path of almost 16 KiB, the
//!   "every_lookup_distinct" path followed by one unit of escaped and raw
//!   separators, dot segments and an empty segment, repeated, every form of
//!   which selects the raw path's rule: the most lookups the check takes, each
//!   form computed over the whole path, so the time grows with its length.
//!
//! It also prints the heap allocations per lookup, counted with a counting
//! global allocator: a wall-clock number alone cannot show them. The unit test
//! `a_lookup_allocates_what_the_raw_lookup_did`
//! (`crates/lib/src/router/canonical_path.rs`) holds the same route table to the
//! raw lookup's count, which `cargo test` runs and a bench does not.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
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
const ESCAPED_SPACE: &str = "/files/my%20file.txt";
const ESCAPED_NON_ASCII: &str = "/caf%C3%A9/menu";
const RAW_NON_ASCII: &str = "/caf\u{e9}/menu";
const RAW_BACKSLASH: &str = "/files/a\\b.txt";
const TWENTY_READINGS_DISTINCT: &str = "/static/%61//../b//./c/%40%2F%5C";
const EVERY_LOOKUP_DISTINCT: &str = "/\\h/%61//../b//./c/%40/q%2Fq/../x%2F%2F..%2Fy/z%5C%5C..%5Cw";
/// The unit "long_separators_and_dots" repeats: no reading of it climbs out of
/// the segment it starts in.
const LONG_UNIT: &str = "/a%2Fb%5Cc\\d/./e//..";

/// [`EVERY_LOOKUP_DISTINCT`] followed by as many [`LONG_UNIT`] as fit in
/// 16 KiB.
fn long_separators_and_dots() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        let mut path = String::from(EVERY_LOOKUP_DISTINCT);
        while path.len() + LONG_UNIT.len() <= 16 * 1024 {
            path.push_str(LONG_UNIT);
        }
        path
    })
}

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

fn cases() -> [(&'static str, Router, &'static str); 10] {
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
        ("escaped_space", route_table(false), ESCAPED_SPACE),
        ("escaped_non_ascii", route_table(false), ESCAPED_NON_ASCII),
        ("raw_non_ascii", route_table(false), RAW_NON_ASCII),
        ("raw_backslash", route_table(false), RAW_BACKSLASH),
        (
            "twenty_readings_distinct",
            route_table(false),
            TWENTY_READINGS_DISTINCT,
        ),
        (
            "every_lookup_distinct",
            route_table(false),
            EVERY_LOOKUP_DISTINCT,
        ),
        (
            "long_separators_and_dots",
            route_table(false),
            long_separators_and_dots(),
        ),
    ]
}

fn report_allocations() {
    for (label, router, path) in cases() {
        // A long path costs milliseconds a lookup: fewer of them.
        let lookups = if path.len() > 1024 { 100 } else { 10_000 };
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
