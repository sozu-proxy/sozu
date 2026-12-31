//! Benchmarks for `Router::lookup`, the per-request routing decision.
//!
//! Every request goes through one lookup, so this is the cost the path-rule
//! divergence check (`crates/proto/src/router/canonical_path.rs`) adds on top of the
//! historical raw match, and of the scan of the rules of one host. Twenty-eight
//! cases are measured. Ten of them take a route table holding [`OTHER_HOSTS`]
//! unrelated hostnames plus five path rules on the host under test:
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
//! The eighteen others take [`MANY_RULES`] rules on the host under test and no other
//! host: method-less `EQUALS` rules of distinct paths of one length, so a
//! request matches at most one of them and every rule that does not match is
//! told apart at its last bytes. Their paths are stable, so the divergence
//! check costs its scan alone:
//!
//! - "leaf_32_first", "leaf_32_last" and "leaf_32_none": the rules are one
//!   trie leaf, and the request matches the first one added, the last one, or
//!   none. A method-less `EQUALS` match does not end the scan of a leaf (the
//!   last one wins), so all of its rules are read wherever the match is: twice
//!   for a hit, which selects once to accept the leaf and once to take the
//!   rule, and once for a miss;
//! - "pre_32_first", "pre_32_last" and "pre_32_none": the rules are the `PRE`
//!   list, where the first match wins. The rules after it are stepped over
//!   without comparing their hostname or path, so the first rule costs less
//!   than the last, and a miss goes on to an empty trie.
//!
//! These six have one priority on every rule. The twelve last cases are the
//! same requests on the same rules with several of them, the first rule having
//! the highest. The rules of a priority are read before those of the next one,
//! so a match ends the scan at the end of its own group:
//!
//! - "leaf_32_grouped_*" and "pre_32_grouped_*": four priorities of
//!   [`GROUPED`] rules each;
//! - "leaf_32_distinct_*" and "pre_32_distinct_*": a priority for each rule,
//!   the most groups a list can hold.
//!
//! It also prints the heap allocations per lookup, counted with a counting
//! global allocator: a wall-clock number alone cannot show them. Those of a
//! request that matches no rule are the hostname and the path its
//! `RouterError::RouteNotFound` owns. The unit test
//! `a_lookup_allocates_what_the_raw_lookup_did`
//! (`crates/proto/src/router/canonical_path.rs`) holds the route table of the
//! first ten cases to the raw lookup's count, which `cargo test` runs and a
//! bench does not. Before it counts a case, the bench checks that the request
//! selects the cluster the case names.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use criterion::{Criterion, criterion_group, criterion_main};
use sozu_command_lib::proto::command::{
    PathRule as CommandPathRule, RequestHttpFrontend, RulePosition, SocketAddress,
};
use sozu_lib::{
    protocol::http::parser::Method,
    router::{DomainRule, MethodRule, PathRule, Route, Router, RouterError},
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
/// Rules on the host under test in the "leaf_32_*" and "pre_32_*" cases.
const MANY_RULES: usize = 32;
/// The first and last of the [`many_rules`], and a path none of them matches.
const FIRST_RULE: &str = "/service/route-00";
const LAST_RULE: &str = "/service/route-31";
const NO_RULE: &str = "/service/route-99";
/// Rules of each priority in the "*_grouped_*" cases.
const GROUPED: usize = 8;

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

/// The path of each of the [`MANY_RULES`], in the order they are added; the
/// cluster of a rule is named after its path.
fn many_rules() -> impl Iterator<Item = String> {
    (0..MANY_RULES).map(|i| format!("/service/route-{i:02}"))
}

/// The [`many_rules`] in one trie leaf.
fn leaf_table() -> Router {
    let mut router = Router::new();
    let any_method = MethodRule::new(None);
    for path in many_rules() {
        let route = Route::ClusterId(path.as_str().into());
        assert!(router.add_tree_rule(
            HOST.as_bytes(),
            &PathRule::Equals(path),
            &any_method,
            &route,
        ));
    }
    router
}

/// The [`many_rules`] in the `PRE` list, before an empty trie.
fn pre_table() -> Router {
    let mut router = Router::new();
    let any_method = MethodRule::new(None);
    let domain: DomainRule = HOST.parse().expect("the bench host must parse");
    for path in many_rules() {
        let route = Route::ClusterId(path.as_str().into());
        assert!(router.add_pre_rule(&domain, &PathRule::Equals(path), &any_method, &route));
    }
    router
}

/// The [`many_rules`] at `position`, `per_priority` of them for each
/// priority, from the highest to the lowest.
fn prioritised_table(position: RulePosition, per_priority: usize) -> Router {
    let mut router = Router::new();
    for (rank, path) in many_rules().enumerate() {
        let front = RequestHttpFrontend {
            cluster_id: Some(path.clone()),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
            hostname: HOST.to_owned(),
            path: CommandPathRule::equals(path),
            position: position as i32,
            priority: Some(((MANY_RULES - 1 - rank) / per_priority) as i32),
            ..Default::default()
        };
        let front = front.to_frontend().expect("the position is known");
        router
            .add_http_front(&front)
            .expect("the rules of the bench are distinct");
    }
    router
}

struct Case {
    label: &'static str,
    router: Router,
    path: &'static str,
    /// The cluster the request is routed to, `None` when no rule matches it.
    cluster: Option<&'static str>,
}

fn cases() -> Vec<Case> {
    let case = |label, router, path, cluster| Case {
        label,
        router,
        path,
        cluster,
    };
    vec![
        case("canonical", route_table(false), CANONICAL, Some("static")),
        case(
            "non_canonical_agreeing",
            route_table(false),
            NON_CANONICAL_AGREEING,
            Some("static"),
        ),
        case(
            "canonical_on_non_canonical_pattern_listener",
            route_table(true),
            CANONICAL,
            Some("static"),
        ),
        case(
            "escaped_space",
            route_table(false),
            ESCAPED_SPACE,
            Some("public"),
        ),
        case(
            "escaped_non_ascii",
            route_table(false),
            ESCAPED_NON_ASCII,
            Some("public"),
        ),
        case(
            "raw_non_ascii",
            route_table(false),
            RAW_NON_ASCII,
            Some("public"),
        ),
        case(
            "raw_backslash",
            route_table(false),
            RAW_BACKSLASH,
            Some("public"),
        ),
        case(
            "twenty_readings_distinct",
            route_table(false),
            TWENTY_READINGS_DISTINCT,
            Some("static"),
        ),
        case(
            "every_lookup_distinct",
            route_table(false),
            EVERY_LOOKUP_DISTINCT,
            Some("public"),
        ),
        case(
            "long_separators_and_dots",
            route_table(false),
            long_separators_and_dots(),
            Some("public"),
        ),
        case("leaf_32_first", leaf_table(), FIRST_RULE, Some(FIRST_RULE)),
        case("leaf_32_last", leaf_table(), LAST_RULE, Some(LAST_RULE)),
        case("leaf_32_none", leaf_table(), NO_RULE, None),
        case("pre_32_first", pre_table(), FIRST_RULE, Some(FIRST_RULE)),
        case("pre_32_last", pre_table(), LAST_RULE, Some(LAST_RULE)),
        case("pre_32_none", pre_table(), NO_RULE, None),
        case(
            "leaf_32_grouped_first",
            prioritised_table(RulePosition::Tree, GROUPED),
            FIRST_RULE,
            Some(FIRST_RULE),
        ),
        case(
            "leaf_32_grouped_last",
            prioritised_table(RulePosition::Tree, GROUPED),
            LAST_RULE,
            Some(LAST_RULE),
        ),
        case(
            "leaf_32_grouped_none",
            prioritised_table(RulePosition::Tree, GROUPED),
            NO_RULE,
            None,
        ),
        case(
            "leaf_32_distinct_first",
            prioritised_table(RulePosition::Tree, 1),
            FIRST_RULE,
            Some(FIRST_RULE),
        ),
        case(
            "leaf_32_distinct_last",
            prioritised_table(RulePosition::Tree, 1),
            LAST_RULE,
            Some(LAST_RULE),
        ),
        case(
            "leaf_32_distinct_none",
            prioritised_table(RulePosition::Tree, 1),
            NO_RULE,
            None,
        ),
        case(
            "pre_32_grouped_first",
            prioritised_table(RulePosition::Pre, GROUPED),
            FIRST_RULE,
            Some(FIRST_RULE),
        ),
        case(
            "pre_32_grouped_last",
            prioritised_table(RulePosition::Pre, GROUPED),
            LAST_RULE,
            Some(LAST_RULE),
        ),
        case(
            "pre_32_grouped_none",
            prioritised_table(RulePosition::Pre, GROUPED),
            NO_RULE,
            None,
        ),
        case(
            "pre_32_distinct_first",
            prioritised_table(RulePosition::Pre, 1),
            FIRST_RULE,
            Some(FIRST_RULE),
        ),
        case(
            "pre_32_distinct_last",
            prioritised_table(RulePosition::Pre, 1),
            LAST_RULE,
            Some(LAST_RULE),
        ),
        case(
            "pre_32_distinct_none",
            prioritised_table(RulePosition::Pre, 1),
            NO_RULE,
            None,
        ),
    ]
}

fn report_allocations() {
    for Case {
        label,
        router,
        path,
        cluster,
    } in cases()
    {
        // The rule the case names is the one selected, outside the count.
        match (router.lookup(HOST, path, &Method::Get), cluster) {
            (Ok(routed), Some(_)) => {
                assert_eq!(routed.cluster_id.as_deref(), cluster, "{label}")
            }
            (Err(RouterError::RouteNotFound { .. }), None) => {}
            (routed, _) => panic!("{label}: expected {cluster:?}, got {routed:?}"),
        }
        // A long path costs milliseconds a lookup: fewer of them.
        let lookups = if path.len() > 1024 { 100 } else { 10_000 };
        let before = ALLOCATIONS.load(Ordering::Relaxed);
        for _ in 0..lookups {
            let routed = router.lookup(HOST, path, &Method::Get);
            if cluster.is_some() {
                assert!(routed.is_ok(), "{label}: the bench path must route");
            }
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
    for Case {
        label,
        router,
        path,
        ..
    } in cases()
    {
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
