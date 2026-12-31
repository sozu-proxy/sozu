//! A random walk ([`moonpool_walk`]) over the frontends of HTTP and HTTPS
//! listeners: the [`Router`] that finds the frontend of a request and the
//! [`ConfigState`] that fills it again, against a model of both, the list of the
//! frontends in place in the order they were added, read whole for each request.
//!
//! # What must hold
//!
//! 1. A request gets, among the frontends in place, the one that
//!    `doc/configure.md` gives it (from "Path matching precedence within a
//!    frontend" to "Header predicates"), with the captures it announces for
//!    `rewrite_host` and `rewrite_path`. A priority comes before that
//!    precedence: a frontend has no say against one of a higher priority that
//!    matches in the same list, or on the same hostname of the trie
//!    ([`highest`]). A frontend that is replaced keeps its place among the
//!    others, or goes last when its priority changes ([`Present::replace`]). What
//!    was added and removed before has no say, but for the age of a regex label
//!    ([`Present::segments`]).
//! 2. A refused order changes nothing, whether the main process or its workers
//!    refuse it.
//! 3. The state holds the same frontends, in an order that routes the same. A
//!    worker that starts, a listener that comes back, a main process that was
//!    upgraded and one that loads what it saved therefore route as before.
//!
//! # How it is driven
//!
//! As in production: the main process records an order, then a worker records it
//! and applies it. If that worker refuses a frontend, both forget it. While a listener
//! is away, the worker refuses to remove or replace its frontends, and both keep them as
//! they were. One that is wrong by itself goes no further than the router on which the
//! main process tries it first ([`Listeners::refuse`]). After each order, a few
//! requests are routed, most of them aimed at a frontend in place. The world is
//! small, and most seeds play with a part of it ([`competing`]), so that many frontends
//! compete for each request. Its regexes are read in plain Rust ([`groups`]).

use std::{
    collections::BTreeMap,
    convert::Infallible,
    fmt::{self, Write},
};

use moonpool_walk::{Cx, Model, Phase, Rng, Walk, sometimes};
use sozu_command_lib::{
    proto::command::{
        Cluster, HeaderMatchKind, HeaderPredicate, PathRule, PathRuleKind, ReplaceHttpFrontend,
        Request, RequestHttpFrontend, RulePosition, SocketAddress, request::RequestType,
    },
    response::HttpFrontend,
    state::ConfigState,
};
use sozu_proto::{
    protocol::http::parser::Method,
    router::{HstsOrigin, RequestHeaders, Router, RouterError},
};
use sozu_sim::Campaign;

/// `SOZU_ROUTER_SIM_SEED`, `SOZU_ROUTER_SIM_SEEDS` and `SOZU_ROUTER_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "ROUTER",
    seeds: 64,
    steps: 150,
};

/// How many frontends are in place at most.
const CROWD: usize = 20;

/// How many requests follow each order.
const ASKED: usize = 16;

const HANDED: &str = "a hostname has nothing for a request and hands it over";
const ABANDONED: &str = "a hostname took a label of the host before it hands it over";
const OLDER: &str = "the older of two regexes that match a label answers";
const OUTLIVED: &str = "a regex keeps its place after the frontend that brought it";
const SHIFTED: &str = "a regex leaves two younger ones for the same label";
const EMPTY: &str = "a host with an empty first label escapes the trie";
const FIRST: &str = "the first of two PRE or POST frontends answers";
const TWIN: &str = "a frontend declared with a dot yields to its twin";
const PREDICATED: &str = "a header outranks a frontend declared later";
const LAST: &str = "the last of two exact paths without a method answers";
const SPELLED: &str = "two spellings of a hostname compete and the last frontend answers";
const DIVERGENT: &str = "a path is refused for one of its readings";
const REREAD: &str = "a canonical path is refused for the reading of a frontend";
const ROLLED_BACK: &str = "a router refuses what the state took";
const ABSENT: &str = "a frontend that is not in place is removed";
const MALFORMED: &str = "a dot is added in front of a regex that the trie holds";
const PRIORITISED: &str = "a priority gives a request to another frontend than the order would";
const OVER_TWIN: &str = "a frontend declared with a dot outranks its twin by its priority";
const OVER_HEADER: &str = "a priority outranks a header";
const NEGATIVE: &str = "a frontend without a priority outranks a negative one added first";
const CONFINED: &str = "a higher priority waits behind another position or hostname";
const REPRIORITISED: &str = "a frontend in place is refused with another priority";
const KEPT: &str = "a replaced frontend answers for the place that it kept";
const MOVED: &str = "the new priority of a replaced frontend changes an answer";
const RETAINED: &str = "a regex keeps its place when its only frontend is replaced";
const RESTORED: &str = "a router refuses a change of priority that the state took";

/// A hostname as the router reads it, with one kind of dot and the labels in
/// lower case and in ASCII, but for a regex; then written another way.
type Hostname = (&'static str, &'static str);

/// The hostnames of the frontends.
const HOSTNAMES: [Hostname; 28] = [
    ("example.test", "Example.test"),
    ("app1.example.test", "APP1.Example.Test"),
    ("app1.example.test.", "app1.example.test。"),
    ("foo.app1.example.test", "foo.App1.example.test"),
    ("b.example.test", "B.example.test"),
    ("b.example.test.", "b.example.test。"),
    ("xn--bcher-kva.test", "bücher.test"),
    ("*", "*"),
    ("*.", "*."),
    ("*.example.test", "*。EXAMPLE.test"),
    ("*.example.test.", "*.Example.Test."),
    ("*.app1.example.test", "*.APP1.example.test"),
    ("/app[0-9]+/.example.test", "/app[0-9]+/.example.TEST"),
    ("/APP[0-9]+/.example.test", "/APP[0-9]+/.Example.test"),
    (
        "/([a-z]+)([0-9])?/.example.test",
        "/([a-z]+)([0-9])?/.EXAMPLE.test",
    ),
    ("/a|app1|b/.example.test", "/a|app1|b/.Example。Test"),
    ("/a|app1|b/.xn--bcher-kva.test", "/a|app1|b/.Bücher.test"),
    ("/[a-z]*/.example.test", "/[a-z]*/.EXAMPLE.test"),
    ("/[a-z]*/.xn--bcher-kva.test", "/[a-z]*/.bücher.test"),
    (r"/(\D+)/.example.test", r"/(\D+)/.Example.test"),
    (
        "foo./app[0-9]+/.example.test",
        "foo./app[0-9]+/.Example.Test",
    ),
    ("*./app[0-9]+/.example.test", "*./app[0-9]+/.example.TEST"),
    (
        "/([a-z]+)([0-9])?/./([a-z]+)([0-9])?/.example.test",
        "/([a-z]+)([0-9])?/./([a-z]+)([0-9])?/.EXAMPLE.test",
    ),
    (
        r"/(\D+)/./([a-z]+)([0-9])?/.example.test",
        r"/(\D+)/./([a-z]+)([0-9])?/.Example.test",
    ),
    (
        "*./([a-z]+)([0-9])?/.example.test",
        "*./([a-z]+)([0-9])?/.Example.test",
    ),
    ("a./[a-z]*/.example.test", "A./[a-z]*/.example.test"),
    ("app1./[a-z]*/.test", "app1./[a-z]*/.TEST"),
    ("/.*/", "/.*/"),
];

/// The hosts that the clients ask.
const HOSTS: [&str; 23] = [
    "example.test",
    "app1.example.test",
    "APP1.example.TEST.",
    "app2.example.test",
    "xapp1.example.test",
    "a.example.test",
    "ab.example.test",
    "b.example.test.",
    "b2.example.test",
    "foo.app1.example.test",
    "*.app1.example.test",
    "b2.app1.example.test",
    "a.b.example.test",
    "xn--bcher-kva.test",
    "a.xn--bcher-kva.test",
    "app1.xn--BCHER-kva.test",
    "localhost",
    "127.0.0.1",
    // The rest has an empty label.
    ".example.test",
    ".app1.example.test",
    "a..example.test",
    "app1.example.test..",
    ".",
];

const PATHS: [(PathRuleKind, &str); 22] = [
    (PathRuleKind::Prefix, ""),
    (PathRuleKind::Prefix, "/"),
    (PathRuleKind::Prefix, "/a"),
    (PathRuleKind::Prefix, "/abc"),
    (PathRuleKind::Prefix, "/abc/"),
    (PathRuleKind::Prefix, "/admin"),
    (PathRuleKind::Prefix, "/%61dmin"),
    (PathRuleKind::Equals, "/abc"),
    (PathRuleKind::Equals, "/admin"),
    (PathRuleKind::Equals, "/admin?x=1"),
    (PathRuleKind::Equals, "/%61dmin"),
    (PathRuleKind::EqualsPath, "/abc"),
    (PathRuleKind::EqualsPath, "/admin"),
    (PathRuleKind::Regex, ".*"),
    (PathRuleKind::Regex, "/a.*"),
    (PathRuleKind::Regex, "/abc|/admin"),
    (PathRuleKind::Regex, "/(admin/)?([a-z]+)"),
    (PathRuleKind::Regex, "/.*=1"),
    (PathRuleKind::RegexPath, "/a.*"),
    (PathRuleKind::RegexPath, "/abc|/admin"),
    (PathRuleKind::RegexPath, "/(admin/)?([a-z]+)"),
    // Only a query ends that way.
    (PathRuleKind::RegexPath, "/.*=1"),
];

/// The paths that the clients ask, and how the backends may read them
/// ("Non-canonical request paths"). A path without a reading is only read as it
/// is.
const TARGETS: [(&str, &[&str]); 20] = [
    ("", &[]),
    ("/", &[]),
    ("?x=1", &[]),
    ("/?x=1", &[]),
    ("/abc", &[]),
    ("/abc?x=1", &[]),
    ("/abcd", &[]),
    ("/xabc", &[]),
    ("/admin", &[]),
    ("/admin?x=1", &[]),
    ("/admin?", &[]),
    ("/admin/x", &[]),
    ("/%61dmin", &["/admin"]),
    ("//admin?x=1", &["/admin?x=1", "//admin?x=1"]),
    ("/abc/../admin", &["/admin", "/abc/../admin"]),
    ("/admin/../abc?x=1", &["/abc?x=1", "/admin/../abc?x=1"]),
    (
        "/abc//../admin",
        &["/admin", "/abc/admin", "/abc//../admin", "/abc/../admin"],
    ),
    (
        "/admin%2F..%2Fabc",
        &["/admin%2F..%2Fabc", "/admin/../abc", "/abc"],
    ),
    (
        r"/abc\..\admin",
        &[r"/abc\..\admin", "/abc/../admin", "/admin"],
    ),
    (
        "/abc%5C..%5Cadmin",
        &["/abc%5C..%5Cadmin", "/abc/../admin", "/admin"],
    ),
];

const METHODS: [&str; 3] = ["GET", "POST", "get"];

type Predicate = (&'static str, HeaderMatchKind, Option<&'static str>);

const PREDICATES: [&[Predicate]; 5] = [
    &[],
    &[("X-Canary", HeaderMatchKind::Exact, Some("always"))],
    &[("X-Region", HeaderMatchKind::Regex, Some("eu-.*|us"))],
    &[
        ("X-Canary", HeaderMatchKind::Exact, Some("always")),
        ("X-Region", HeaderMatchKind::Present, None),
    ],
    // The same two, written another way.
    &[
        ("x-region", HeaderMatchKind::Present, None),
        ("x-canary", HeaderMatchKind::Exact, Some("always")),
        ("X-REGION", HeaderMatchKind::Present, None),
    ],
];

/// Predicates as they compare: in no order, once each, and whatever the case of
/// their names.
fn compared(predicates: &[Predicate]) -> Vec<(String, HeaderMatchKind, Option<&'static str>)> {
    let lower = |&(name, kind, value): &Predicate| (name.to_ascii_lowercase(), kind, value);
    let mut predicates: Vec<_> = predicates.iter().map(lower).collect();
    predicates.sort();
    predicates.dedup();
    predicates
}

/// The priorities that a seed plays with. An absent one is 0. The sets are
/// small, so that many frontends share a priority and the rest still decides.
const PRIORITIES: [&[Option<i32>]; 4] = [
    &[None],
    &[None, Some(1)],
    &[None, Some(0), Some(-1), Some(10)],
    &[
        None,
        Some(i32::MIN),
        Some(-7),
        Some(0),
        Some(7),
        Some(i32::MAX),
    ],
];

/// The headers that the clients send.
const HEADERS: [&[(&str, &str)]; 6] = [
    &[],
    &[("x-canary", "always")],
    &[("x-canary", "Always"), ("x-region", "eu-west")],
    &[("x-canary", "always"), ("x-region", "")],
    &[("x-region", "us")],
    &[("x-region", "us-eu-")],
];

/// What the groups of a regex hold when it matches the whole of `text`: one that
/// takes no part in the match holds nothing.
fn groups<'t>(regex: &str, text: &'t str) -> Option<Vec<&'t str>> {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let letters = |text: &str| text.bytes().all(|byte| byte.is_ascii_lowercase());
    let when = |matches: bool| matches.then(Vec::new);
    match regex {
        ".*" => when(true),
        "[a-z]*" => when(letters(text)),
        // The case of a host does not count.
        "app[0-9]+" | "APP[0-9]+" => when(digits(text.strip_prefix("app")?)),
        "a|app1|b" => when(["a", "app1", "b"].contains(&text)),
        "([a-z]+)([0-9])?" => {
            let digit = text.ends_with(|character: char| character.is_ascii_digit());
            let (word, digit) = text.split_at(text.len() - usize::from(digit));
            (!word.is_empty() && letters(word)).then(|| vec![word, digit])
        }
        r"(\D+)" => {
            let digit = |character: char| character.is_ascii_digit();
            (!text.is_empty() && !text.contains(digit)).then(|| vec![text])
        }
        "/a.*" => when(text.starts_with("/a")),
        "/abc|/admin" => when(["/abc", "/admin"].contains(&text)),
        "/.*=1" => when(text.strip_prefix('/')?.ends_with("=1")),
        "/(admin/)?([a-z]+)" => {
            let text = text.strip_prefix('/')?;
            let (folder, word) = match text.strip_prefix("admin/") {
                Some(word) => ("admin/", word),
                None => ("", text),
            };
            (!word.is_empty() && letters(word)).then(|| vec![folder, word])
        }
        "eu-.*|us" => when(text.starts_with("eu-") || text == "us"),
        _ => unreachable!("{regex} is not of this world"),
    }
}

/// [`groups`] for a label of a hostname, which is a regex between two slashes.
fn label<'t>(label: &str, text: &'t str) -> Option<Vec<&'t str>> {
    match label.strip_prefix('/').and_then(|l| l.strip_suffix('/')) {
        Some(regex) => groups(regex, text),
        None => (label == text).then(Vec::new),
    }
}

/// [`groups`] for labels that are compared one by one with those of the host:
/// `*` takes a whole one.
fn one_by_one<'h>(labels: &[&str], host: &'h str) -> Option<Vec<&'h str>> {
    let asked: Vec<&str> = host.split('.').collect();
    if asked.len() != labels.len() || asked[0].is_empty() {
        return None;
    }
    let mut taken = Vec::new();
    for (declared, asked) in labels.iter().zip(asked) {
        match *declared {
            "*" => taken.push(asked),
            declared => taken.extend(label(declared, asked)?),
        }
    }
    Some(taken)
}

/// [`groups`] for labels that are one pattern of the whole host: a regex may
/// take several of them, or an empty one, and `*` stands for itself.
fn pattern<'h>(labels: &[&str], host: &'h str) -> Option<Vec<&'h str>> {
    let (first, others) = labels.split_first()?;
    if others.is_empty() {
        return label(first, host);
    }
    host.match_indices('.').find_map(|(dot, _)| {
        let mut taken = label(first, &host[..dot])?;
        taken.extend(pattern(others, &host[dot + 1..])?);
        Some(taken)
    })
}

/// Two HTTP listeners, then an HTTPS one.
const PORTS: [u16; 3] = [80, 8080, 443];
const HTTPS: usize = 2;

fn address(listener: usize) -> SocketAddress {
    SocketAddress::new_v4(127, 0, 0, 1, PORTS[listener])
}

const CLUSTERS: usize = 4;

fn cluster(cluster: usize) -> String {
    format!("cluster-{cluster}")
}

/// A frontend.
#[derive(Clone)]
struct Front {
    id: u32,
    /// How many times it was replaced.
    renewed: u32,
    cluster: usize,
    listener: usize,
    position: RulePosition,
    hostname: &'static str,
    /// The hostname as the router reads it, without the dot of the absolute form.
    labels: Vec<&'static str>,
    /// Whether it is written in the absolute form.
    dotted: bool,
    kind: PathRuleKind,
    path: &'static str,
    method: Option<&'static str>,
    predicates: &'static [Predicate],
    priority: Option<i32>,
}

/// The labels of a hostname that is written as the router reads it, and whether
/// it ends with a dot.
fn split(hostname: &'static str) -> (Vec<&'static str>, bool) {
    let (mut rest, dotted) = match hostname.strip_suffix('.') {
        Some(relative) => (relative, true),
        None => (hostname, false),
    };
    let mut labels = Vec::new();
    while !rest.is_empty() {
        // A regex ends at the next slash, and may hold a dot.
        let end = match rest.strip_prefix('/') {
            Some(regex) => regex.find('/').expect("a second slash") + 2,
            None => rest.find('.').unwrap_or(rest.len()),
        };
        labels.push(&rest[..end]);
        rest = rest[end..].strip_prefix('.').unwrap_or_default();
    }
    (labels, dotted)
}

impl Front {
    /// Half of them take the hostname of one that is in place, or its twin, and
    /// most of what goes with it.
    fn draw(listeners: &Listeners, rng: &mut Rng) -> Self {
        let near = rng.pick(&listeners.present.fronts);
        let near = near.filter(|_| rng.chance(1, 2));
        let mut twins = HOSTNAMES.to_vec();
        twins.retain(|(name, _)| near.is_some_and(|near| split(name).0 == near.labels));
        let hostnames = near.map_or(&listeners.hostnames, |_| &twins);
        let (hostname, rewritten) = *rng.pick(hostnames).expect("its own at least");
        let (labels, dotted) = split(hostname);
        let hostname = match rng.chance(1, 3) {
            true => rewritten,
            false => hostname,
        };
        let positions = [RulePosition::Tree, RulePosition::Pre, RulePosition::Post];
        let (kind, path) = *rng.pick(&PATHS).expect("not empty");
        let mut front = Front {
            id: listeners.drawn,
            renewed: 0,
            cluster: rng.index(CLUSTERS).expect("not empty"),
            listener: rng.weighted(&listeners.ports).expect("not all zero"),
            position: positions[rng.weighted(&listeners.positions).expect("not all zero")],
            hostname,
            labels,
            dotted,
            kind,
            path,
            method: rng.pick(&METHODS).copied().filter(|_| rng.chance(1, 2)),
            predicates: match rng.chance(1, 3) {
                true => rng.pick(&PREDICATES).expect("not empty"),
                false => &[],
            },
            priority: *rng.pick(listeners.priorities).expect("not empty"),
        };
        if let Some(near) = near {
            front.listener = near.listener;
            if rng.chance(3, 4) {
                front.position = near.position;
            }
            if rng.chance(1, 2) {
                (front.kind, front.path) = (near.kind, near.path);
            }
            if rng.chance(3, 4) {
                front.method = near.method;
            }
            if rng.chance(3, 4) {
                front.predicates = near.predicates;
            }
        }
        front
    }

    /// What names the frontend, to remove it: the command line has no position.
    fn selector(&self) -> RequestHttpFrontend {
        let predicate = |&(name, kind, value): &Predicate| HeaderPredicate {
            name: name.to_owned(),
            kind: kind as i32,
            value: value.map(ToOwned::to_owned),
        };
        RequestHttpFrontend {
            cluster_id: Some(cluster(self.cluster)),
            address: address(self.listener),
            hostname: self.hostname.to_owned(),
            path: PathRule {
                kind: self.kind as i32,
                value: self.path.to_owned(),
            },
            method: self.method.map(ToOwned::to_owned),
            header_predicates: self.predicates.iter().map(predicate).collect(),
            ..Default::default()
        }
    }

    /// What it shows of itself: its id, and which of its contents it has.
    fn tag(&self) -> String {
        format!("{}.{}", self.id, self.renewed)
    }

    /// The whole frontend. It shows its tag and all that it captures.
    fn request(&self) -> RequestHttpFrontend {
        let template = |of: &str, captures: usize| {
            let captures = (0..captures).map(|n| format!("${of}[{n}]"));
            captures.collect::<Vec<_>>().join(",")
        };
        let groups = |regex: &str| regex.matches('(').count();
        let of_labels = self.labels.iter().map(|label| match *label {
            "*" if !self.is_any() && !self.is_pattern() => 1,
            label => groups(label),
        });
        let of_path = match self.kind {
            PathRuleKind::Equals | PathRuleKind::EqualsPath => 0,
            PathRuleKind::Prefix => 1,
            PathRuleKind::Regex | PathRuleKind::RegexPath => groups(self.path),
        };
        RequestHttpFrontend {
            position: self.position as i32,
            tags: BTreeMap::from([("id".to_owned(), self.tag())]),
            rewrite_host: Some(template("HOST", 1 + of_labels.sum::<usize>())),
            rewrite_path: Some(format!("/{}", template("PATH", 1 + of_path))),
            priority: self.priority,
            ..self.selector()
        }
    }

    fn stored(&self) -> HttpFrontend {
        self.request().to_frontend().expect("a known position")
    }

    /// The verb of a priority is the one that a worker without priorities does
    /// not know: only a frontend that has one takes it.
    fn add(&self) -> RequestType {
        let order = match self.listener {
            HTTPS => RequestType::add_https_frontend(self.request()),
            _ => RequestType::add_http_frontend(self.request()),
        };
        let prioritised = matches!(
            order,
            RequestType::AddHttpFrontendWithPriority(_)
                | RequestType::AddHttpsFrontendWithPriority(_)
        );
        assert_eq!(prioritised, self.priority() != 0, "{self:?}");
        order
    }

    /// The higher answers first.
    fn priority(&self) -> i32 {
        self.priority.unwrap_or(0)
    }

    fn remove(&self) -> RequestType {
        match self.listener {
            HTTPS => RequestType::remove_https_frontend(self.selector()),
            _ => RequestType::remove_http_frontend(self.selector()),
        }
    }

    /// Its replacement by `new`, `current` being the cluster that the order names.
    fn replace(&self, new: RequestHttpFrontend, current: Option<usize>) -> RequestType {
        let replace = ReplaceHttpFrontend {
            frontend: new,
            current_cluster_id: current.map(cluster),
        };
        match self.listener {
            HTTPS => RequestType::ReplaceHttpsFrontend(replace),
            _ => RequestType::ReplaceHttpFrontend(replace),
        }
    }

    /// What may take its place: another content under the same key.
    fn renew(&self, listeners: &Listeners, rng: &mut Rng) -> Self {
        Front {
            renewed: self.renewed + 1,
            cluster: match rng.chance(1, 2) {
                true => rng.index(CLUSTERS).expect("not empty"),
                false => self.cluster,
            },
            predicates: self.rewritten(rng),
            priority: match rng.chance(1, 2) {
                true => *rng.pick(listeners.priorities).expect("not empty"),
                false => self.priority,
            },
            ..self.clone()
        }
    }

    /// Its predicates, maybe written another way.
    fn rewritten(&self, rng: &mut Rng) -> &'static [Predicate] {
        let same = compared(self.predicates);
        let mut spellings = PREDICATES.to_vec();
        spellings.retain(|spelling| compared(spelling) == same);
        rng.pick(&spellings).expect("its own at least")
    }

    /// Whether the state takes `other` for this one.
    fn is_recorded_as(&self, other: &Front) -> bool {
        let read = |front: &Front| {
            let predicates = compared(front.predicates);
            (
                front.listener,
                front.kind,
                front.path,
                front.method,
                predicates,
            )
        };
        self.hostname == other.hostname && read(self) == read(other)
    }

    /// Whether the router takes `other` for this one.
    fn is_routed_as(&self, other: &Front) -> bool {
        // A pattern keeps the case of its labels, unless IDNA rewrites them,
        // which it only does here for what is not in ASCII.
        let in_ascii = self.hostname.is_ascii() && other.hostname.is_ascii();
        let kept_apart = self.is_pattern() && in_ascii && self.hostname != other.hostname;
        let renamed = Front {
            hostname: self.hostname,
            ..other.clone()
        };
        (&self.labels, self.dotted) == (&other.labels, other.dotted)
            && self.position == other.position
            && !kept_apart
            && self.is_recorded_as(&renamed)
    }

    /// Whether it answers for every host.
    fn is_any(&self) -> bool {
        self.position != RulePosition::Tree && self.hostname == "*"
    }

    /// Whether its hostname is one pattern for the whole host.
    fn is_pattern(&self) -> bool {
        let regex = |label: &&str| label.starts_with('/');
        self.position != RulePosition::Tree && self.labels.iter().any(regex)
    }

    /// What `*` and the regexes of the hostname take from a host that it matches.
    fn takes_host<'h>(&self, host: &'h str) -> Option<Vec<&'h str>> {
        if self.is_any() {
            return Some(Vec::new());
        }
        match self.is_pattern() {
            true => pattern(&self.labels, host),
            false => one_by_one(&self.labels, host),
        }
    }

    /// What it compares of a path that it matches, and then what the prefix
    /// leaves or what the regex takes. `path` is the one it declares, or a reading
    /// of it.
    fn takes_path<'p>(&self, path: &str, target: &'p str) -> Option<Vec<&'p str>> {
        let (alone, _) = split_query(target);
        let (compared, taken) = match self.kind {
            PathRuleKind::Prefix => (target, vec![target.strip_prefix(path)?]),
            PathRuleKind::Equals => (target, (target == path).then(Vec::new)?),
            PathRuleKind::EqualsPath => (alone, (alone == path).then(Vec::new)?),
            PathRuleKind::Regex => (target, groups(path, target)?),
            PathRuleKind::RegexPath => (alone, groups(path, alone)?),
        };
        Some([compared].into_iter().chain(taken).collect())
    }

    /// The path that it declares, or its reading.
    fn path(&self, reread: bool) -> &'static str {
        match self.path {
            "/%61dmin" if reread => "/admin",
            path => path,
        }
    }

    fn matches(&self, asked: &Asked<'_>) -> bool {
        let holds = |&(name, kind, value): &Predicate| {
            let name = name.to_ascii_lowercase();
            let sent = asked.request.headers.iter().find(|(sent, _)| *sent == name);
            sent.is_some_and(|(_, sent)| match kind {
                HeaderMatchKind::Exact => Some(*sent) == value,
                HeaderMatchKind::Regex => groups(value.expect("a regex"), sent).is_some(),
                HeaderMatchKind::Present => true,
            })
        };
        self.listener == asked.request.listener
            && self.takes_host(&asked.host).is_some()
            && self
                .takes_path(self.path(asked.reread), &asked.target)
                .is_some()
            && self
                .method
                .is_none_or(|method| method == asked.request.method)
            && self.predicates.iter().all(holds)
    }

    /// How much of `target` it covers. An exact path or a regex covers all of it.
    fn covers(&self, asked: &Asked<'_>) -> usize {
        match self.kind {
            PathRuleKind::Prefix => self.path(asked.reread).len(),
            _ => asked.target.len(),
        }
    }

    /// Whether it answers at once, whatever is declared next to it.
    fn is_decisive(&self) -> bool {
        self.kind != PathRuleKind::Prefix && self.method.is_some()
    }
}

impl fmt::Debug for Front {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (id, hostname) = (self.tag(), self.hostname);
        let position = self.position.as_str_name();
        let (kind, method) = (self.kind.as_str_name(), self.method.unwrap_or("any"));
        write!(
            f,
            "#{id} {position} {hostname} {kind} {:?} {method}",
            self.path
        )?;
        if !self.predicates.is_empty() {
            write!(f, " {:?}", self.predicates)?;
        }
        if let Some(priority) = self.priority {
            write!(f, " with the priority {priority}")?;
        }
        write!(
            f,
            ", on port {} for {}",
            PORTS[self.listener],
            cluster(self.cluster)
        )
    }
}

fn split_query(target: &str) -> (&str, &str) {
    target.split_at(target.find('?').unwrap_or(target.len()))
}

#[derive(Clone, Debug)]
struct Asking {
    listener: usize,
    host: &'static str,
    target: &'static str,
    readings: &'static [&'static str],
    method: &'static str,
    headers: &'static [(&'static str, &'static str)],
}

impl RequestHeaders for Asking {
    fn header(&self, name: &[u8]) -> Option<&[u8]> {
        let sent = |(sent, _): &&(&str, &str)| sent.as_bytes().eq_ignore_ascii_case(name);
        self.headers
            .iter()
            .find(sent)
            .map(|(_, value)| value.as_bytes())
    }
}

impl Asking {
    /// Most of them match the hostname and the path of a frontend in place.
    fn draw(present: &Present, rng: &mut Rng) -> Self {
        let aim = rng.pick(&present.fronts).filter(|_| rng.chance(3, 4));
        let hosts = HOSTS
            .iter()
            .filter(|host| aim.is_none_or(|front| front.takes_host(&normal(host)).is_some()));
        let hosts: Vec<_> = hosts.copied().collect();
        let targets = TARGETS.iter().filter(|(target, readings)| {
            let mut read = readings.iter().chain([target]);
            aim.is_none_or(|front| read.any(|t| front.takes_path(front.path(true), t).is_some()))
        });
        let targets: Vec<_> = targets.collect();
        let (target, readings) = **rng.pick(&targets).unwrap_or(&&TARGETS[1]);
        Asking {
            listener: match aim {
                Some(front) => front.listener,
                None => rng.index(PORTS.len()).expect("not empty"),
            },
            host: rng.pick(&hosts).unwrap_or(&HOSTS[0]),
            target,
            readings,
            method: match aim.and_then(|front| front.method) {
                Some(method) if rng.chance(3, 4) => method,
                _ => rng.pick(&METHODS).expect("not empty"),
            },
            headers: rng.pick(&HEADERS).expect("not empty"),
        }
    }
}

/// The host as the frontends compare it: in lower case, without the one dot of
/// the absolute form.
fn normal(host: &str) -> String {
    let relative = host.strip_suffix('.');
    let relative = relative.filter(|name| !name.is_empty() && !name.ends_with('.'));
    relative.unwrap_or(host).to_ascii_lowercase()
}

/// A request, or one reading of its path.
struct Asked<'r> {
    request: &'r Asking,
    host: String,
    target: String,
    /// Whether the paths of the frontends are read too.
    reread: bool,
}

/// What a request gets.
#[derive(Debug, PartialEq)]
enum Answer {
    /// The tag of a frontend, with the host and the path that it writes.
    Front(String, String, String),
    NotFound,
    Divergent,
}

/// The model: the frontends in place, in the order they were added, but for those
/// that [`Present::replace`] moved.
#[derive(Clone, Default)]
struct Present {
    fronts: Vec<Front>,
    /// The regex labels that the trie holds on each listener, with the labels on
    /// their right, from the oldest. One arrives with the first frontend that
    /// crosses it and leaves with the last: in between it keeps its place.
    segments: Vec<(usize, Vec<&'static str>)>,
}

fn segments(front: &Front) -> impl Iterator<Item = (usize, Vec<&'static str>)> {
    let on_the_trie = front.position == RulePosition::Tree;
    let labels = front.labels.iter().enumerate();
    labels
        .filter(move |(_, label)| on_the_trie && label.starts_with('/'))
        .map(|(at, _)| (front.listener, front.labels[at..].to_vec()))
}

/// Keep the `better` ones, if there are any.
fn prefer(fronts: &mut Vec<&Front>, better: impl Fn(&Front) -> bool) {
    if fronts.iter().any(|front| better(front)) {
        fronts.retain(|front| better(front));
    }
}

/// Keep those of the highest priority: the others have no say.
fn highest(fronts: &mut Vec<&Front>) {
    let highest = fronts.iter().map(|front| front.priority()).max();
    fronts.retain(|front| Some(front.priority()) == highest);
}

impl Present {
    fn add(&mut self, front: Front) {
        for segment in segments(&front) {
            if !self.segments.contains(&segment) {
                self.segments.push(segment);
            }
        }
        self.fronts.push(front);
    }

    fn remove(&mut self, removed: impl Fn(&Front) -> bool) {
        self.fronts.retain(|front| !removed(front));
        let crossed = |segment: &(usize, Vec<&'static str>)| {
            let mut fronts = self.fronts.iter();
            fronts.any(|front| segments(front).any(|s| s == *segment))
        };
        for (age, gone) in self.segments.iter().enumerate() {
            let mut younger = self.segments[age + 1..].to_vec();
            younger.retain(|held| held.0 == gone.0 && held.1[1..] == gone.1[1..] && crossed(held));
            sometimes!(!crossed(gone) && younger.len() > 1, SHIFTED);
        }
        self.segments.retain(crossed);
    }

    /// Put `new` in the place of the frontend that it replaces, or last if its
    /// priority is another one. It crosses the same regex labels, which therefore
    /// keep their places.
    fn replace(&mut self, new: Front) {
        let at = self.at(new.id);
        if self.fronts[at].priority() == new.priority() {
            self.fronts[at] = new;
        } else {
            self.fronts.remove(at);
            self.fronts.push(new);
        }
    }

    /// The place of a frontend among the others.
    fn at(&self, id: u32) -> usize {
        let at = self.fronts.iter().position(|front| front.id == id);
        at.expect("it is in place")
    }

    /// What there would be if the frontend had been removed, then added.
    fn readded(&self, id: u32) -> Self {
        let mut other = self.clone();
        let front = other.fronts.remove(self.at(id));
        let crossed = |segment: &_| {
            let mut fronts = other.fronts.iter();
            fronts.any(|front| segments(front).any(|s| s == *segment))
        };
        other.segments.retain(crossed);
        other.add(front);
        other
    }

    /// Where a hostname comes on the trie among those that match the same host:
    /// from the last label to the first, the name itself, then the regexes from
    /// the oldest, then `*`.
    fn place(&self, front: &Front) -> Vec<usize> {
        let place = |(at, label): (usize, &&str)| match *label {
            "*" => usize::MAX,
            label if label.starts_with('/') => {
                let mut held = self.segments.iter();
                let segment = held.position(|(listener, labels)| {
                    *listener == front.listener && *labels == front.labels[at..]
                });
                1 + segment.expect("a regex label is held")
            }
            _ => 0,
        };
        front.labels.iter().enumerate().rev().map(place).collect()
    }

    /// The one that answers among the frontends of the trie that match: of one
    /// hostname first, then of one priority.
    fn on_the_trie<'f>(&self, mut fronts: Vec<&'f Front>, asked: &Asked<'_>) -> Option<&'f Front> {
        let place = fronts.iter().map(|front| self.place(front)).min()?;
        fronts.retain(|front| self.place(front) == place);
        highest(&mut fronts);
        prefer(&mut fronts, |front| !front.dotted);
        prefer(&mut fronts, |front| !front.predicates.is_empty());
        let decisive = fronts.iter().find(|front| front.is_decisive());
        // The last of those that cover as much.
        let longest = || fronts.iter().max_by_key(|front| front.covers(asked));
        decisive.or_else(longest).copied()
    }

    /// The one that answers among the frontends of `PRE`, or those of `POST`,
    /// that match: of one priority first, whatever their hostnames.
    fn in_a_list<'f>(&self, mut fronts: Vec<&'f Front>) -> Option<&'f Front> {
        highest(&mut fronts);
        let yields = |front: &Front| {
            let twin =
                |twin: &&Front| !twin.is_any() && !twin.dotted && twin.labels == front.labels;
            front.dotted && fronts.iter().any(twin)
        };
        let mut kept: Vec<_> = fronts
            .iter()
            .copied()
            .filter(|front| !yields(front))
            .collect();
        prefer(&mut kept, |front| !front.predicates.is_empty());
        kept.first().copied()
    }

    fn chooses(&self, asked: &Asked<'_>) -> Option<&Front> {
        let matching = |position| {
            let fronts = self.fronts.iter();
            let matching =
                fronts.filter(|front| front.position == position && front.matches(asked));
            matching.collect::<Vec<_>>()
        };
        self.in_a_list(matching(RulePosition::Pre))
            .or_else(|| self.on_the_trie(matching(RulePosition::Tree), asked))
            .or_else(|| self.in_a_list(matching(RulePosition::Post)))
    }

    fn answers(&self, request: &Asking) -> Answer {
        let host = normal(request.host);
        // A query alone is the one of `/`.
        let root = if request.target.starts_with('?') {
            "/"
        } else {
            ""
        };
        let sent = Asked {
            request,
            host: host.clone(),
            target: format!("{root}{}", request.target),
            reread: false,
        };
        let Some(front) = self.chooses(&sent) else {
            return Answer::NotFound;
        };
        let canonical = request.readings.is_empty();
        let itself = [sent.target.as_str()];
        for reading in if canonical { &itself } else { request.readings } {
            let read = Asked {
                request,
                host: host.clone(),
                target: reading.to_string(),
                reread: true,
            };
            if self.chooses(&read).is_none_or(|other| other.id != front.id) {
                sometimes!(!canonical, DIVERGENT);
                sometimes!(canonical, REREAD);
                return Answer::Divergent;
            }
        }
        self.witness(front, &sent);

        let taken = front.takes_host(&host).expect("it was chosen");
        let host: Vec<_> = [host.as_str()].into_iter().chain(taken).collect();
        let path = front.takes_path(front.path, &sent.target);
        let mut path = format!("/{}", path.expect("it was chosen").join(","));
        let alone = matches!(
            front.kind,
            PathRuleKind::EqualsPath | PathRuleKind::RegexPath
        );
        if alone && !path.contains('?') {
            path.push_str(split_query(&sent.target).1);
        }
        Answer::Front(front.tag(), host.join(","), path)
    }

    /// Which of the rare cases an answer shows.
    fn witness(&self, chosen: &Front, asked: &Asked<'_>) {
        let on_the_trie = chosen.position == RulePosition::Tree;
        let mut level = self.clone();
        for front in &mut level.fronts {
            front.priority = None;
        }
        let otherwise = level.chooses(asked).map(|front| front.id);
        sometimes!(otherwise != Some(chosen.id), PRIORITISED);
        let chosen_at = self.at(chosen.id);
        for (at, front) in self.fronts.iter().enumerate() {
            let same_list = front.listener == chosen.listener && front.position == chosen.position;
            if front.id == chosen.id || front.listener != chosen.listener {
                continue;
            }
            let matches = front.matches(asked);
            let hosts =
                front.position == RulePosition::Tree && front.takes_host(&asked.host).is_some();
            let same_labels = front.labels == chosen.labels;
            if on_the_trie && hosts && !same_labels {
                let before = self.place(front) < self.place(chosen);
                sometimes!(before && !matches, HANDED);
                let siblings = front.labels[1..] == chosen.labels[1..];
                let takes = |label: &&str| label.contains('(');
                let taken = takes(&front.labels[0]) && chosen.labels[1..].iter().any(takes);
                sometimes!(before && !matches && siblings && taken, ABANDONED);
                let regexes = front.labels[0].starts_with('/') && chosen.labels[0].starts_with('/');
                sometimes!(!before && matches && regexes && siblings, OLDER);
            }
            let higher = matches && front.priority() > chosen.priority();
            sometimes!(higher && (!same_list || !same_labels), CONFINED);
            let same_priority = front.priority() == chosen.priority();
            if same_list && matches && !same_priority {
                let undotted = chosen.dotted && !front.dotted;
                sometimes!(same_labels && undotted, OVER_TWIN);
                let bare = chosen.predicates.is_empty() && !front.predicates.is_empty();
                sometimes!((!on_the_trie || same_labels) && bare, OVER_HEADER);
                let negative = chosen.priority() == 0 && front.priority() < 0;
                sometimes!(!on_the_trie && negative && at < chosen_at, NEGATIVE);
            }
            // What the rest decides, within one priority.
            if same_list && matches && same_priority {
                sometimes!(!on_the_trie && at > chosen_at, FIRST);
                sometimes!(same_labels && front.dotted && !chosen.dotted, TWIN);
                let outranked = !chosen.predicates.is_empty() && front.predicates.is_empty();
                sometimes!(outranked && at > chosen_at, PREDICATED);
                let exact = |front: &Front| front.covers(asked) == asked.target.len();
                let undecided = !front.is_decisive() && !chosen.is_decisive();
                let last = on_the_trie && same_labels && undecided && at < chosen_at;
                sometimes!(last && exact(front) && exact(chosen), LAST);
                let ranks = |front: &Front| (front.dotted, front.predicates.is_empty());
                let ties =
                    ranks(front) == ranks(chosen) && front.covers(asked) == chosen.covers(asked);
                sometimes!(last && ties && front.hostname != chosen.hostname, SPELLED);
            }
        }
        let escapes = |front: &Front| {
            // The same host behind a label, which its regexes and `*` take.
            front.position == RulePosition::Tree
                && front.listener == chosen.listener
                && front
                    .takes_host(asked.host.trim_start_matches('.'))
                    .is_some()
        };
        let empty = asked.host.starts_with('.') && self.fronts.iter().any(escapes);
        sometimes!(empty, EMPTY);
    }
}

/// What a worker keeps of the frontends.
struct Worker {
    state: ConfigState,
    routers: [Router; PORTS.len()],
    /// The listener that was removed, until it is added back.
    away: Option<usize>,
}

impl Default for Worker {
    fn default() -> Self {
        Worker {
            state: ConfigState::default(),
            routers: PORTS.map(|_| Router::new()),
            away: None,
        }
    }
}

impl Worker {
    /// `Worker::notify_proxys` (`crates/proto/src/server.rs`).
    fn apply(&mut self, request: &Request) -> Result<(), RouterError> {
        let order = request.request_type.as_ref().expect("an order");
        let owned = match order {
            RequestType::RemoveCluster(cluster) => self.state.cluster_removal_requests(cluster),
            _ => Vec::new(),
        };
        let undo = self.state.undo_for(order);
        let recorded = self.state.dispatch(request);
        recorded.expect("a worker records what the main process recorded");
        for removal in owned {
            let removal = removal.request_type.expect("an order");
            self.route(&removal)
                .expect("the frontend of a cluster is in place");
        }
        let routed = self.route(order);
        if routed.is_err() {
            let undone = self.state.undo(&undo.expect("it can be undone"));
            undone.expect("it was recorded");
        }
        routed
    }

    /// Hand an order to the router of its listener.
    fn route(&mut self, order: &RequestType) -> Result<(), RouterError> {
        let Some((front, change)) = frontend(order) else {
            return Ok(());
        };
        let listener = (0..PORTS.len()).find(|listener| address(*listener) == front.address.into());
        let listener = listener.expect("a listener");
        if self.away == Some(listener) {
            // `HttpProxy::listeners_at` (`crates/proto/src/http.rs`) finds none.
            return Err(RouterError::RemoveRoute(format!("{front:?}")));
        }
        let router = &mut self.routers[listener];
        match change {
            Change::Add => router.add_http_front(&front),
            Change::Remove => router.remove_http_front(&front),
            Change::Replace => {
                let prepared = router.prepare_replacement(&front, HstsOrigin::Explicit)?;
                router.commit_replacement(prepared);
                Ok(())
            }
        }
    }
}

/// What an order does to its frontend.
enum Change {
    Add,
    Remove,
    Replace,
}

/// The frontend that an order names, and what it does to it.
fn frontend(order: &RequestType) -> Option<(HttpFrontend, Change)> {
    let (front, change) = match order {
        RequestType::AddHttpFrontend(front)
        | RequestType::AddHttpFrontendWithHeaderPredicates(front)
        | RequestType::AddHttpFrontendWithPriority(front)
        | RequestType::AddHttpsFrontendWithPriority(front)
        | RequestType::AddHttpsFrontend(front)
        | RequestType::AddHttpsFrontendWithHeaderPredicates(front) => (front, Change::Add),
        RequestType::RemoveHttpFrontend(front)
        | RequestType::RemoveHttpFrontendWithHeaderPredicates(front)
        | RequestType::RemoveHttpsFrontend(front)
        | RequestType::RemoveHttpsFrontendWithHeaderPredicates(front) => (front, Change::Remove),
        RequestType::ReplaceHttpFrontend(replace) | RequestType::ReplaceHttpsFrontend(replace) => {
            (&replace.frontend, Change::Replace)
        }
        _ => return None,
    };
    let front = front.clone().to_frontend();
    Some((front.expect("a known position"), change))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// Add a frontend, maybe one that is in place.
    Add,
    /// Remove a frontend, maybe one that is not in place.
    Remove,
    /// Remove the frontends of a hostname, one by one.
    RemoveHostname,
    /// Remove a cluster with its frontends, and add it back.
    RemoveCluster,
    /// Add a frontend that must be refused.
    Refuse,
    /// Start another worker.
    Restart,
    /// Remove a listener of the worker and add it back.
    Relisten,
    /// Hand the state over to another main process.
    Upgrade,
    /// Save the state, and start again from what was saved.
    Load,
    /// Replace a frontend in place.
    Replace,
    /// Replace a frontend with an order that must be refused.
    RefuseReplace,
}

/// What makes a frontend wrong.
#[derive(Clone, Copy, Debug)]
enum Flaw {
    Hostname(&'static str),
    /// A hostname that only the trie refuses.
    OnTheTrie(&'static str),
    /// What the trie refuses before and after a hostname that it takes.
    Around(&'static str, &'static str),
    Path(PathRuleKind, &'static str),
    Predicate(Predicate),
    Capture,
}

const FLAWS: [Flaw; 17] = [
    Flaw::Hostname("app1.*.test"),
    Flaw::Hostname("/[a-z]*/.example.test."),
    Flaw::Hostname("/a)(b/.example.test"),
    Flaw::Hostname("/[a-z/.example.test"),
    Flaw::OnTheTrie(""),
    Flaw::OnTheTrie("app/[0-9]+/.example.test"),
    Flaw::Around("", "/"),
    Flaw::Path(PathRuleKind::Regex, "/a)(b"),
    Flaw::Path(PathRuleKind::RegexPath, "/[a-z"),
    Flaw::Path(PathRuleKind::EqualsPath, "/admin?x=1"),
    Flaw::Predicate(("Host", HeaderMatchKind::Present, None)),
    Flaw::Predicate(("Cookie", HeaderMatchKind::Exact, Some("a=1"))),
    Flaw::Predicate(("X-Region", HeaderMatchKind::Present, Some("us"))),
    Flaw::Predicate(("X-Region", HeaderMatchKind::Exact, None)),
    Flaw::Predicate(("X-Region", HeaderMatchKind::Regex, Some("("))),
    Flaw::Predicate(("X Region", HeaderMatchKind::Present, None)),
    Flaw::Capture,
];

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Added(Front),
    Removed(Front),
    RemovedCluster(usize),
    Refused(Flaw, Front),
    Replaced(Front),
    RefusedReplacement(Fault, Front),
}

/// What makes the replacement of a frontend wrong.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// It is not in place.
    Absent,
    /// It belongs to another cluster than those that the order names.
    Cluster,
    /// It is in another position.
    Position,
    /// The new one captures too much.
    Capture,
    /// The worker has no listener for it.
    Away,
}

#[derive(Debug, PartialEq)]
enum Refusal {
    Main,
    Worker,
}

struct Listeners {
    main: ConfigState,
    worker: Worker,
    present: Present,
    /// How many frontends were drawn: the id of the next one.
    drawn: u32,
    hostnames: Vec<Hostname>,
    /// How often it takes each listener, and each position: in some seeds, all
    /// the frontends are on one trie.
    ports: [u32; PORTS.len()],
    positions: [u32; 3],
    /// The priorities that it gives to its frontends.
    priorities: &'static [Option<i32>],
}

impl Listeners {
    /// What the main process does with an order (`worker_request` in
    /// `crates/bin/src/command/requests.rs`), without the router on which it
    /// tries a frontend first: [`Self::refuse`] does that.
    fn order(&mut self, mut order: RequestType) -> Result<(), Refusal> {
        self.main.align_frontend_removal(&mut order);
        let undo = self.main.undo_for(&order);
        let request = Request::from(order);
        self.main.dispatch(&request).map_err(|_| Refusal::Main)?;
        if self.worker.apply(&request).is_err() {
            let undone = self.main.undo(&undo.expect("it can be undone"));
            undone.expect("it was recorded");
            return Err(Refusal::Worker);
        }
        Ok(())
    }

    fn draw(&mut self, rng: &mut Rng) -> Front {
        self.drawn += 1;
        Front::draw(self, rng)
    }

    fn add(&mut self, front: Front, cx: &mut Cx<'_, Self>) {
        cx.record(Event::Added(front.clone()));
        let held = &self.present.fronts;
        let expected = if held.iter().any(|held| held.is_recorded_as(&front)) {
            Err(Refusal::Main)
        } else if held.iter().any(|held| held.is_routed_as(&front)) {
            Err(Refusal::Worker)
        } else {
            Ok(())
        };
        sometimes!(expected == Err(Refusal::Worker), ROLLED_BACK);
        let mut same = held.iter().filter(|held| held.is_recorded_as(&front));
        sometimes!(
            same.any(|held| held.priority() != front.priority()),
            REPRIORITISED
        );
        assert_eq!(self.order(front.add()), expected);
        if expected.is_ok() {
            self.present.add(front);
        }
    }

    fn remove(&mut self, front: Front, cx: &mut Cx<'_, Self>) {
        cx.record(Event::Removed(front.clone()));
        let is_front = |held: &Front| held.is_recorded_as(&front) && held.cluster == front.cluster;
        if self.present.fronts.iter().any(is_front) {
            assert_eq!(self.order(front.remove()), Ok(()));
            self.present.remove(is_front);
            return;
        }
        sometimes!(!self.present.fronts.is_empty(), ABSENT);
        assert_eq!(self.order(front.remove()), Err(Refusal::Main));
        // The state is not there to stop this one.
        if !self
            .present
            .fronts
            .iter()
            .any(|held| held.is_routed_as(&front))
        {
            let router = &mut self.worker.routers[front.listener];
            let _ = router.remove_http_front(&front.stored());
        }
    }

    fn refuse(&mut self, cx: &mut Cx<'_, Self>) {
        let flaw = match cx.rng().chance(1, 4) {
            true => Flaw::Around(".", ""),
            false => *cx.rng().pick(&FLAWS).expect("not empty"),
        };
        let mut front = self.draw(cx.rng());
        if let Flaw::Around(..) = flaw {
            // Around the hostname of another one, if the trie holds a regex.
            let held = self.present.fronts.iter();
            let regex = |front: &&Front| {
                front.position == RulePosition::Tree && front.labels[0].starts_with('/')
            };
            let held: Vec<_> = held.filter(regex).collect();
            if let Some(held) = cx.rng().pick(&held) {
                front = Front {
                    listener: held.listener,
                    position: held.position,
                    hostname: held.hostname,
                    labels: held.labels.clone(),
                    dotted: held.dotted,
                    ..front
                };
            }
        }
        cx.record(Event::Refused(flaw, front.clone()));
        if let Flaw::Path(kind, path) = flaw {
            (front.kind, front.path) = (kind, path);
        }
        let mut request = front.request();
        match flaw {
            Flaw::Hostname(hostname) => request.hostname = hostname.to_owned(),
            Flaw::OnTheTrie(hostname) => {
                request.hostname = hostname.to_owned();
                request.position = RulePosition::Tree as i32;
            }
            Flaw::Around(before, after) => {
                let mut held = self.present.fronts.iter();
                let new = !held.any(|held| held.is_routed_as(&front));
                sometimes!(
                    new && before == "." && front.labels[0].starts_with('/'),
                    MALFORMED
                );
                request.hostname = format!("{before}{}{after}", front.hostname);
                request.position = RulePosition::Tree as i32;
            }
            Flaw::Path(..) => {}
            Flaw::Predicate((name, kind, value)) => {
                request.header_predicates.push(HeaderPredicate {
                    name: name.to_owned(),
                    kind: kind as i32,
                    value: value.map(ToOwned::to_owned),
                });
            }
            Flaw::Capture => request.rewrite_path = Some("/$HOST[9]".to_owned()),
        }
        // The main process tries it on a router of its own and stops there.
        // The router of a worker refuses it too, whatever it holds.
        let stored = request.to_frontend().expect("a known position");
        for router in [&mut Router::new(), &mut self.worker.routers[front.listener]] {
            assert!(router.add_http_front(&stored).is_err(), "taken: {stored:?}");
        }
    }

    /// Replace a frontend, and give what there would be if it had been done in
    /// other ways, with the witness of each: a request that tells them apart shows it.
    fn replace(&mut self, cx: &mut Cx<'_, Self>) -> Vec<(&'static str, Present)> {
        let Some(held) = cx.rng().pick(&self.present.fronts).cloned() else {
            return Vec::new();
        };
        let new = held.renew(self, cx.rng());
        cx.record(Event::Replaced(new.clone()));
        // The order has to name the current cluster to give the route to another one.
        let named = new.cluster != held.cluster || cx.rng().chance(1, 2);
        let order = held.replace(new.request(), named.then_some(held.cluster));
        assert_eq!(self.order(order), Ok(()));

        let mut otherwise = Vec::new();
        if held.priority() != new.priority() {
            let mut level = self.present.clone();
            level.fronts[self.present.at(held.id)] = Front {
                priority: held.priority,
                ..new.clone()
            };
            otherwise.push((MOVED, level));
        }
        self.present.replace(new);
        let readded = self.present.readded(held.id);
        if readded.segments != self.present.segments {
            let mut younger = self.present.clone();
            younger.segments = readded.segments;
            otherwise.push((RETAINED, younger));
        } else if self.present.at(held.id) + 1 != self.present.fronts.len() {
            otherwise.push((KEPT, readded));
        }
        otherwise
    }

    fn refuse_replace(&mut self, cx: &mut Cx<'_, Self>) {
        let absent = self.draw(cx.rng());
        let faults = [Fault::Cluster, Fault::Position, Fault::Capture];
        let fault = *cx.rng().pick(&faults).expect("not empty");
        let held = cx.rng().pick(&self.present.fronts).cloned();
        let Some(held) = held.filter(|_| cx.rng().chance(4, 5)) else {
            let mut fronts = self.present.fronts.iter();
            if !fronts.any(|front| front.is_recorded_as(&absent)) {
                cx.record(Event::RefusedReplacement(Fault::Absent, absent.clone()));
                let order = absent.replace(absent.request(), Some(absent.cluster));
                assert_eq!(self.order(order), Err(Refusal::Main));
            }
            return;
        };
        let mut new = held.renew(self, cx.rng());
        let mut current = Some(held.cluster);
        match fault {
            Fault::Absent | Fault::Away => unreachable!("not one of these faults"),
            Fault::Cluster => {
                // The order names no current cluster, or one that is not it.
                new.cluster = (held.cluster + 1) % CLUSTERS;
                current = cx.rng().chance(1, 2).then_some(new.cluster);
            }
            Fault::Position => {
                let mut others = vec![RulePosition::Tree, RulePosition::Pre, RulePosition::Post];
                others.retain(|position| *position != held.position);
                new.position = *cx.rng().pick(&others).expect("two others");
            }
            Fault::Capture => {}
        }
        cx.record(Event::RefusedReplacement(fault, new.clone()));
        let mut request = new.request();
        if let Fault::Capture = fault {
            // As in `Self::refuse`, it goes no further than a router.
            request.rewrite_path = Some("/$HOST[9]".to_owned());
            let stored = request.to_frontend().expect("a known position");
            assert!(Router::new().add_http_front(&stored).is_err());
            let router = &mut self.worker.routers[held.listener];
            let prepared = router.prepare_replacement(&stored, HstsOrigin::Explicit);
            assert!(prepared.is_err(), "taken: {stored:?}");
            return;
        }
        let order = held.replace(request, current);
        assert_eq!(self.order(order), Err(Refusal::Main));
    }

    fn start(&mut self) {
        self.worker = Worker::default();
        for request in self.main.produce_initial_state().requests {
            let applied = self.worker.apply(&request.content);
            applied.expect("a worker takes what the others took");
        }
    }

    /// Route a request on the worker.
    fn routes(&self, request: &Asking) -> Answer {
        let router = &self.worker.routers[request.listener];
        let method = Method::new(request.method.as_bytes());
        match router.lookup_with_headers(request.host, request.target, &method, request) {
            Ok(route) => {
                let tags = route.tags.expect("each frontend has one");
                let id = tags.tags["id"].clone();
                let front = self.present.fronts.iter().find(|f| f.tag() == id);
                let front = front.unwrap_or_else(|| panic!("#{id} is not in place: {request:?}"));
                assert_eq!(route.cluster_id.as_deref(), Some(&*cluster(front.cluster)));
                let host = route.rewritten_host.expect("each frontend writes it");
                let path = route.rewritten_path.expect("each frontend writes it");
                Answer::Front(id, host, path)
            }
            Err(RouterError::RouteNotFound { .. }) => Answer::NotFound,
            Err(RouterError::PathDivergence { .. }) => Answer::Divergent,
            Err(error) => panic!("{request:?} gets {error}"),
        }
    }
}

/// The hostnames that a seed plays with: those that answer for one host, for
/// two or for most of them. Half of the seeds add the parents of these hosts,
/// which are on the same branches of the trie.
fn competing(rng: &mut Rng) -> Vec<Hostname> {
    let answers =
        |hostname: &Hostname, host: &str| one_by_one(&split(hostname.0).0, host).is_some();
    let asked = HOSTS.map(normal);
    let mut hosts = Vec::new();
    for _ in 0..*rng.pick(&[1, 2, HOSTNAMES.len()]).expect("not empty") {
        let hostname = rng.pick(&HOSTNAMES).expect("not empty");
        let mut asked: Vec<_> = asked.iter().collect();
        asked.retain(|host| answers(hostname, host));
        hosts.push(*rng.pick(&asked).expect("each hostname has one"));
    }
    let with_parents = rng.chance(1, 2);
    let mut hostnames = HOSTNAMES.to_vec();
    hostnames.retain(|hostname| {
        let mut family = hosts.iter().flat_map(|host| {
            let dots = host.match_indices('.').filter(|_| with_parents);
            let parents = dots.map(|(dot, _)| &host[dot + 1..]);
            parents.chain([host.as_str()])
        });
        // In a list, `*` answers for every host.
        hostname.0 == "*" || family.any(|host| answers(hostname, host))
    });
    hostnames
}

impl Model for Listeners {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        let mut listeners = Listeners {
            main: ConfigState::default(),
            worker: Worker::default(),
            present: Present::default(),
            drawn: 0,
            hostnames: competing(rng),
            ports: *rng
                .pick(&[[6, 1, 2], [1, 0, 0], [0, 0, 1]])
                .expect("not empty"),
            positions: *rng.pick(&[[6, 2, 2], [1, 0, 0]]).expect("not empty"),
            priorities: rng.pick(&PRIORITIES).expect("not empty"),
        };
        for id in 0..CLUSTERS {
            listeners.add_cluster(id);
        }
        listeners
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Add,
            Action::Remove,
            Action::RemoveHostname,
            Action::RemoveCluster,
            Action::Refuse,
            Action::Restart,
            Action::Relisten,
            Action::Upgrade,
            Action::Load,
            Action::Replace,
            Action::RefuseReplace,
        ]
    }

    fn weight(action: Action, phase: Phase) -> u32 {
        match (action, phase) {
            (Action::Remove, _) => 25,
            // The tail takes everything out.
            (_, Phase::Quiet | Phase::Settle) => 0,
            (Action::Add, _) => 50,
            (Action::Replace, _) => 25,
            (Action::Refuse | Action::RefuseReplace, _) => 10,
            (Action::RemoveHostname | Action::Restart | Action::Relisten, _) => 6,
            (Action::RemoveCluster | Action::Upgrade | Action::Load, _) => 4,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        let mut otherwise = Vec::new();
        match action {
            Action::Add => {
                if self.present.fronts.len() == CROWD {
                    let front = cx.rng().pick(&self.present.fronts).cloned();
                    self.remove(front.expect("a crowd"), cx);
                }
                let front = self.draw(cx.rng());
                self.add(front, cx);
            }
            Action::Remove if cx.phase() == Phase::Chaos => {
                let mut front = self.draw(cx.rng());
                // Often the oldest: a regex label can outlive the frontend
                // that brought it.
                let held = match cx.rng().chance(1, 2) {
                    true => self.present.fronts.first(),
                    false => cx.rng().pick(&self.present.fronts),
                };
                if let Some(held) = held
                    && cx.rng().chance(4, 5)
                {
                    let cluster = if cx.rng().chance(1, 8) {
                        front.cluster
                    } else {
                        held.cluster
                    };
                    front = Front {
                        cluster,
                        predicates: held.rewritten(cx.rng()),
                        ..held.clone()
                    };
                }
                self.remove(front, cx);
            }
            Action::Remove => {
                if let Some(front) = self.present.fronts.first().cloned() {
                    self.remove(front, cx);
                }
            }
            Action::RemoveHostname => {
                if let Some(named) = cx.rng().pick(&self.present.fronts).cloned() {
                    let mut fronts = self.present.fronts.clone();
                    fronts.retain(|f| f.listener == named.listener && f.labels == named.labels);
                    for front in fronts {
                        self.remove(front, cx);
                    }
                }
            }
            Action::RemoveCluster => {
                let id = cx.rng().index(CLUSTERS).expect("not empty");
                cx.record(Event::RemovedCluster(id));
                assert_eq!(self.order(RequestType::RemoveCluster(cluster(id))), Ok(()));
                self.present.remove(|front| front.cluster == id);
                self.add_cluster(id);
            }
            Action::Refuse => self.refuse(cx),
            Action::Restart => self.start(),
            Action::Relisten => {
                let listener = cx.rng().index(PORTS.len()).expect("not empty");
                self.worker.routers[listener] = Router::new();
                self.worker.away = Some(listener);
                let fronts = self.present.fronts.iter();
                let its_own = fronts.filter(|front| front.listener == listener);
                // If all of them came back last, their order would be the same.
                let every_other_one: Vec<_> = its_own.step_by(2).cloned().collect();
                for front in every_other_one {
                    assert_eq!(self.order(front.remove()), Err(Refusal::Worker));
                    let new = front.renew(self, cx.rng());
                    sometimes!(new.priority() != front.priority(), RESTORED);
                    cx.record(Event::RefusedReplacement(Fault::Away, new.clone()));
                    let order = front.replace(new.request(), Some(front.cluster));
                    assert_eq!(self.order(order), Err(Refusal::Worker));
                }
                self.worker.away = None;
                let state = &self.worker.state;
                let at = Some(address(listener).into());
                let held: Vec<_> = match listener {
                    HTTPS => state.https_fronts_in_replay_order(at).cloned().collect(),
                    _ => state.http_fronts_in_replay_order(at).cloned().collect(),
                };
                for front in held {
                    let added = self.worker.routers[listener].add_http_front(&front);
                    added.expect("it was in place");
                }
            }
            Action::Upgrade => {
                let state = serde_json::to_string(&self.main).expect("a state to hand over");
                self.main = serde_json::from_str(&state).expect("the same state");
                self.start();
            }
            Action::Load => {
                let saved = self.main.produce_initial_state().requests;
                self.main = ConfigState::default();
                for request in saved {
                    self.main
                        .dispatch(&request.content)
                        .expect("it was in place");
                }
                self.start();
            }
            Action::Replace => otherwise = self.replace(cx),
            Action::RefuseReplace => self.refuse_replace(cx),
        }

        // The regex labels numbered again, from the oldest frontend, whatever was
        // replaced since. Only they differ.
        let mut again = Present::default();
        let mut oldest = self.present.fronts.clone();
        oldest.sort_by_key(|front| front.id);
        for front in oldest {
            again.add(front);
        }
        again.fronts = self.present.fronts.clone();
        for _ in 0..ASKED {
            let request = Asking::draw(&self.present, cx.rng());
            let expected = self.present.answers(&request);
            assert_eq!(self.routes(&request), expected, "for {request:?}");
            if again.segments != self.present.segments {
                sometimes!(again.answers(&request) != expected, OUTLIVED);
            }
            for (witness, other) in &otherwise {
                let differs = other.answers(&request) != expected;
                sometimes!(differs && *witness == KEPT, KEPT);
                sometimes!(differs && *witness == MOVED, MOVED);
                sometimes!(differs && *witness == RETAINED, RETAINED);
            }
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    fn check(&mut self) {
        let fronts = self.present.fronts.iter();
        let expected: BTreeMap<_, _> = fronts
            .map(|front| (front.selector().to_string(), front.stored()))
            .collect();
        for (whose, state) in [("main", &self.main), ("worker", &self.worker.state)] {
            let held = state.http_fronts.iter().chain(&state.https_fronts);
            let held: BTreeMap<_, _> = held.map(|(k, v)| (k.clone(), v.clone())).collect();
            assert_eq!(held, expected, "the {whose} state");
        }
    }

    fn converged(&self) -> Result<(), String> {
        if self.present.fronts.is_empty() {
            return Ok(());
        }
        Err("some frontends are still in place".to_owned())
    }

    fn finish(&mut self) {
        for router in &self.worker.routers {
            assert!(router.tree.is_empty(), "the trie holds a label");
            for host in HOSTS {
                let route = router.lookup(host, "/", &Method::Get);
                assert!(route.is_err(), "something is left for {host}");
            }
        }
        for state in [&self.main, &self.worker.state] {
            assert!(state.http_fronts_order.is_empty(), "an order is left");
            assert!(state.https_fronts_order.is_empty(), "an order is left");
            assert!(
                state.http_regex_segments_order.is_empty(),
                "a label is left"
            );
            assert!(
                state.https_regex_segments_order.is_empty(),
                "a label is left"
            );
        }
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            HANDED,
            ABANDONED,
            OLDER,
            OUTLIVED,
            SHIFTED,
            EMPTY,
            FIRST,
            TWIN,
            PREDICATED,
            LAST,
            SPELLED,
            DIVERGENT,
            REREAD,
            ROLLED_BACK,
            ABSENT,
            MALFORMED,
            PRIORITISED,
            OVER_TWIN,
            OVER_HEADER,
            NEGATIVE,
            CONFINED,
            REPRIORITISED,
            KEPT,
            MOVED,
            RETAINED,
            RESTORED,
        ]
    }

    fn describe(&self) -> String {
        let mut state = String::from("in place, the last added or moved at the end:");
        for front in &self.present.fronts {
            write!(state, "\n{front:?}").expect("a string takes it");
        }
        state
    }
}

impl Listeners {
    fn add_cluster(&mut self, id: usize) {
        let order = RequestType::AddCluster(Cluster {
            cluster_id: cluster(id),
            ..Default::default()
        });
        assert_eq!(self.order(order), Ok(()));
    }
}

fn walk() -> Walk<Listeners> {
    // No message and nothing to crash: every step is one of the actions. Each
    // settle round removes one frontend.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        .settle_rounds(1_000)
}

#[test]
fn router_walk_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn router_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
