//! The garden of rules of the web site (`www/js/router.js`) routes the request
//! of a visitor with a router of its own, in JavaScript. This test answers a
//! few thousand drawn cases with the router of Sōzu and compares them with
//! `www/test/router-cases.txt`, which `www/test/router.test.mjs` replays in
//! JavaScript: the site then shows what Sōzu does, or a test is red.
//!
//! A change of the router that is meant to change an answer goes in three
//! steps: write the new cases with
//! `SOZU_WWW_WRITE_CASES=1 cargo test -p sozu-lib --test www_router_cases`,
//! run `node --test www/test/*.test.mjs`, and correct `www/js/router.js`.
//!
//! The file has one case per line, its fields separated by a space, `-` for a
//! field left out and `""` for an empty one:
//!
//! ```text
//! = 12                                     a new route table
//! + TREE *.example.com PREFIX / - 0 -      a rule Sōzu takes: position, hostname,
//!                                          path type, path, method, priority, header
//! ! TREE a.*.com PREFIX / - 0 -            a rule Sōzu refuses
//! ? GET a.example.com /cart - 0            a request: method, hostname, path, header,
//!                                          and the rule that answers it (`-`: 404)
//! ```

use std::{fmt::Write, fs, path::Path};

use sozu_command_lib::{
    proto::command::{
        HeaderMatchKind, HeaderPredicate, PathRule, PathRuleKind, RequestHttpFrontend,
        RulePosition, SocketAddress,
    },
    response::HttpFrontend,
};
use sozu_lib::{
    protocol::http::parser::Method,
    router::{RequestHeaders, Router, RouterError},
};

/// Route tables in the file, and what each one holds at most.
const TABLES: usize = 300;
const RULES: usize = 16;
const REQUESTS: usize = 12;

const POSITIONS: [(&str, RulePosition); 3] = [
    ("PRE", RulePosition::Pre),
    ("TREE", RulePosition::Tree),
    ("POST", RulePosition::Post),
];
const PATH_TYPES: [(&str, PathRuleKind); 5] = [
    ("PREFIX", PathRuleKind::Prefix),
    ("EQUALS", PathRuleKind::Equals),
    ("REGEX", PathRuleKind::Regex),
    ("EQUALS_PATH", PathRuleKind::EqualsPath),
    ("REGEX_PATH", PathRuleKind::RegexPath),
];

/// Few names and few paths, so that the rules of a table overlap. The last
/// ones of each list are refused by Sōzu.
const HOSTNAMES: [&str; 17] = [
    "example.com",
    "api.example.com",
    "test4.example.com",
    "a.test4.example.com",
    "TEST4.Example.com",
    "*.example.com",
    "*.test4.example.com",
    "*.com",
    "*",
    "localhost",
    "/test[0-9]/.example.com",
    "/[a-z]+[0-9]?/.example.com",
    "a./test[0-9]/.example.com",
    "/api|test4/.example.com",
    "/T.*/.example.com",
    "api.*.com",
    "/test[/.example.com",
];
const PREFIXES: [&str; 8] = ["", "/", "/a", "/api", "/api/", "/api/v1", "/api?x", "/shop"];
const PATTERNS: [&str; 10] = [
    "/api/.*",
    "/api",
    "/a[a-z]+",
    "/api|/shop",
    ".*",
    "/(api|shop)/v[0-9]+.*",
    "/api\\?.*",
    "/shop/.+\\.js",
    "",
    "/api(",
];
const METHODS: [&str; 3] = ["GET", "POST", "DELETE"];
/// The first ones are those that most rules take.
const REQUEST_HOSTNAMES: [&str; 13] = [
    "test4.example.com",
    "api.example.com",
    "example.com",
    "test7.example.com",
    "a.test4.example.com",
    "b.test4.example.com",
    "shop.example.com",
    "API.example.COM",
    "test4.example.com.",
    "localhost",
    "other.com",
    ".example.com",
    "a.b.c.example.org",
];
const REQUEST_PATHS: [&str; 14] = [
    "/",
    "/a",
    "/api",
    "/api/",
    "/api?x=1",
    "/api/?x=1",
    "/api/v1",
    "/api/v1/users?page=2",
    "/apix",
    "/shop",
    "/shop/v2/app.js",
    "/shop/app.js?v=3",
    "/admin",
    "?x=1",
];
const HEADER: &str = "X-Canary";
const HEADER_VALUES: [&str; 3] = ["always", "never", "1"];

/// SplitMix64: the cases must not move with a version of a `rand` crate.
struct Draw(u64);

impl Draw {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn from<T: Copy>(&mut self, choices: &[T]) -> T {
        choices[self.below(choices.len())]
    }
}

/// The one header a request of the file may carry.
struct Sent(Option<&'static str>);

impl RequestHeaders for Sent {
    fn header(&self, name: &[u8]) -> Option<&[u8]> {
        (name.eq_ignore_ascii_case(HEADER.as_bytes()))
            .then_some(self.0?)
            .map(str::as_bytes)
    }
}

fn field(value: &str) -> &str {
    if value.is_empty() { "\"\"" } else { value }
}

/// Draw a rule, and write the fields of its line.
fn rule(draw: &mut Draw, index: usize) -> (HttpFrontend, String) {
    // Half of the rules in TREE, where the choice is the richest.
    let (position_name, position) = if draw.one_in(2) {
        POSITIONS[1]
    } else {
        draw.from(&POSITIONS)
    };
    let hostname = draw.from(&HOSTNAMES);
    let (type_name, kind) = if draw.one_in(2) {
        PATH_TYPES[0]
    } else {
        draw.from(&PATH_TYPES)
    };
    let path = match kind {
        PathRuleKind::Regex | PathRuleKind::RegexPath => draw.from(&PATTERNS),
        _ => draw.from(&PREFIXES),
    };
    let method = draw.one_in(3).then(|| draw.from(&METHODS));
    let priority = if draw.one_in(5) {
        draw.below(5) as i32 - 2
    } else {
        0
    };
    let (header, predicates) = if draw.one_in(3) {
        let (name, kind, value) = draw.from(&[
            ("present", HeaderMatchKind::Present, None),
            ("exact", HeaderMatchKind::Exact, Some("always")),
            ("regex", HeaderMatchKind::Regex, Some("a.*|1")),
        ]);
        (
            format!("{name}={}", value.unwrap_or("")),
            vec![HeaderPredicate {
                name: HEADER.to_owned(),
                kind: kind.into(),
                value: value.map(ToOwned::to_owned),
            }],
        )
    } else {
        ("-".to_owned(), Vec::new())
    };

    let frontend = RequestHttpFrontend {
        cluster_id: Some(index.to_string()),
        address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
        hostname: hostname.to_owned(),
        path: PathRule {
            kind: kind.into(),
            value: path.to_owned(),
        },
        method: method.map(ToOwned::to_owned),
        position: position.into(),
        priority: (priority != 0).then_some(priority),
        header_predicates: predicates,
        ..Default::default()
    }
    .to_frontend()
    .expect("a drawn frontend converts");
    let line = format!(
        "{position_name} {hostname} {type_name} {} {} {priority} {header}",
        field(path),
        method.unwrap_or("-"),
    );
    (frontend, line)
}

fn cases() -> String {
    let mut draw = Draw(1);
    let mut text = String::new();
    let (mut answered, mut missed, mut refused) = (0, 0, 0);
    for table in 0..TABLES {
        writeln!(text, "= {table}").unwrap();
        let mut router = Router::new();
        for index in 0..RULES / 4 + draw.below(RULES * 3 / 4 + 1) {
            let (frontend, line) = rule(&mut draw, index);
            let taken = router.add_http_front(&frontend).is_ok();
            refused += usize::from(!taken);
            writeln!(text, "{} {line}", if taken { '+' } else { '!' }).unwrap();
        }
        for _ in 0..REQUESTS {
            let method = draw.from(&METHODS);
            let hostname = if draw.one_in(2) {
                draw.from(&REQUEST_HOSTNAMES[..2])
            } else {
                draw.from(&REQUEST_HOSTNAMES)
            };
            let path = draw.from(&REQUEST_PATHS);
            let header = draw.one_in(2).then(|| draw.from(&HEADER_VALUES));
            let answer = match router.lookup_with_headers(
                hostname,
                path,
                &Method::new(method.as_bytes()),
                &Sent(header),
            ) {
                Ok(route) => {
                    answered += 1;
                    route
                        .cluster_id
                        .expect("every rule has a cluster")
                        .to_string()
                }
                Err(RouterError::RouteNotFound { .. }) => {
                    missed += 1;
                    "-".to_owned()
                }
                Err(error) => panic!("no path of this file is read two ways: {error}"),
            };
            let header = header.unwrap_or("-");
            writeln!(text, "? {method} {hostname} {path} {header} {answer}").unwrap();
        }
    }
    // A file of 404s would compare nothing.
    assert!(
        answered > 1_000 && missed > 200 && refused > 50,
        "{answered} answered, {missed} missed, {refused} refused",
    );
    text
}

#[test]
fn the_router_of_the_site_is_compared_with_this_one() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../www/test/router-cases.txt");
    if std::env::var_os("SOZU_WWW_WRITE_CASES").is_some() {
        fs::write(&file, cases()).expect("the cases are written");
        return;
    }
    // The published crate comes without the site.
    let Ok(written) = fs::read_to_string(&file) else {
        assert!(
            !file.parent().is_some_and(Path::exists),
            "{} is missing",
            file.display()
        );
        return;
    };
    let answered = cases();
    for (number, (written, answered)) in written.lines().zip(answered.lines()).enumerate() {
        assert_eq!(
            written,
            answered,
            "www/test/router-cases.txt, line {}: the router of Sōzu answers this case \
             differently now. The head of this test says how to bring the site along",
            number + 1,
        );
    }
    assert_eq!(written.lines().count(), answered.lines().count());
}
