//! No file of `sozu-proto` does I/O, and few read the clock themselves.
//!
//! What drives the core hands it the bytes and the time, so a simulator can replay a
//! whole session from a seed (`doc/testing.md`). The kernel is behind the traits of
//! `transport.rs` and `runtime.rs`, which `sozu-runtime-mio` implements. The files that
//! read the clock are listed below, and the list may only shrink: these tests fail when
//! another file joins it, and when a listed file no longer belongs.
//!
//! The clock is `sozu_proto::clock`, which a simulator can hold. What drives a core
//! or measures what it did asks it the time; the core itself takes a `now:
//! Instant`. Only `clock.rs` reads the system's clock, or takes it over.
//!
//! A simulation can also have several workers on one thread, and `sozu_proto::thread` gives
//! each of them its own variables.
//!
//! Test code is not counted, in a `#[cfg(test)]` item or in a `tests.rs`.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};

/// The sources of this crate, and those of the runtime of production.
const CRATES: [&str; 2] = ["src", "../runtime-mio/src"];

/// The files that read the clock. The others are given a `now`.
const READ_THE_CLOCK: [&str; 18] = [
    "src/backends.rs",
    "src/clock.rs",
    "src/http.rs",
    "src/https.rs",
    "src/lib.rs",
    "src/metrics/local_drain.rs",
    "src/metrics/mod.rs",
    "src/metrics/network_drain.rs",
    "src/protocol/mux/connection.rs",
    "src/protocol/mux/mod.rs",
    "src/protocol/rustls.rs",
    "src/protocol/tcp_preread/shell.rs",
    "src/router/mod.rs",
    "src/server.rs",
    "src/tcp.rs",
    // It reads none, and gives each worker of a simulation its own.
    "src/thread.rs",
    "src/timer.rs",
    "src/udp.rs",
];

/// What reads the clock, as [`production_code`] writes it: the one of `sozu_proto`,
/// then the system's. `Ulid::generate` reads the date, and a random generator with
/// it.
const CLOCK: [&str; 5] = [
    " clock : : ",
    " Instant : : now ",
    " SystemTime : : now ",
    " . elapsed ( ",
    " Ulid : : generate ",
];

/// What takes the clock of a thread over, or all its variables, for a simulation or a test.
const GIVEN: [&str; 3] = [" GivenClock ", " GivenThread ", " swap_with_thread "];

/// What names mio, the runtime of production, or calls the kernel.
const KERNEL: [&str; 4] = [" mio ", " socket2 ", " libc ", " nix "];

/// The sources of all that runs in a worker.
const WORKER: [&str; 5] = [
    "src",
    "../runtime-mio/src",
    "../command/src",
    "../kawa/src",
    "../poule/src",
];

/// The variables of a thread that `src/thread.rs` leaves where they are.
const NOT_SWAPPED: [&str; 6] = [
    // `Logger::swap_with_thread` does it.
    "LOGGER",
    "LOGGER_COLORED",
    // The environment of the process says them, once.
    "FEATURES",
    // They are there while a file of configuration is read.
    "KEPT_WARNINGS",
    // Empty pipes, which any worker can take.
    "SPLICE_PIPE_POOL",
    // What a test of kawa counts.
    "VECTOR_BLOCKS",
];

#[test]
fn no_other_file_reads_the_clock() {
    check(
        &CRATES,
        &READ_THE_CLOCK,
        &CLOCK,
        "take a `now: Instant` from the caller instead of reading the clock",
    );
}

#[test]
fn only_the_clock_reads_the_system_s() {
    check(
        &CRATES,
        &["src/clock.rs"],
        &CLOCK[1..],
        "ask `clock` the time, or take a `now: Instant` from the caller",
    );
}

/// A worker whose clock stood still would hold its sessions forever.
#[test]
fn no_production_code_takes_the_clock_over() {
    check(
        &CRATES,
        &["src/clock.rs", "src/thread.rs"],
        &GIVEN,
        "only a simulation or a test may hold the clock of a worker, or swap its variables",
    );
}

#[test]
fn no_other_file_names_mio() {
    check(
        &["src"],
        &[],
        &KERNEL,
        "take bytes, events and addresses from the caller instead of a type of mio or a \
         call of the kernel",
    );
}

/// Two workers of a simulation on one thread would find there what the other one left.
#[test]
fn each_worker_has_its_own_variables() {
    let files = production_files(&WORKER);
    let names = files.values().flat_map(|code| variables_of_a_thread(code));
    let found: BTreeSet<&str> = names.collect();
    let swaps = |name: &&str| files["src/thread.rs"].contains(&format!(" {name} "));
    let (swapped, left): (BTreeSet<_>, BTreeSet<_>) = found.into_iter().partition(swaps);
    assert!(swapped.contains("TIMER"), "nothing is found");
    assert_eq!(
        left,
        BTreeSet::from(NOT_SWAPPED),
        "a variable of a thread goes in `Variables` (`src/thread.rs`), or in `NOT_SWAPPED` \
         when no worker can tell that another one used it"
    );
}

/// The names of the variables that `code` declares for each thread.
fn variables_of_a_thread(code: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for declared in code.split(" thread_local ! ").skip(1) {
        let mut depth = 0;
        let mut tokens = declared.split(' ');
        while let Some(token) = tokens.next() {
            match token {
                "{" | "(" | "[" => depth += 1,
                "}" | ")" | "]" => depth -= 1,
                "static" => names.extend(tokens.next()),
                // A lifetime, such as `'static`.
                "'" => drop(tokens.next()),
                _ => (),
            }
            if depth == 0 {
                break;
            }
        }
    }
    names
}

#[test]
fn only_the_variables_of_a_thread_are_found() {
    let source = "
        static A: u8 = 0;
        thread_local! {
            static B: Cell<&'static str> = const { Cell::new(NAME) };
            #[cfg(test)] static C: Cell<u8> = Cell::new(0);
            pub(crate) static D: Cell<u8> = Cell::new(0);
        }
        #[cfg(test)] thread_local! { static E: Cell<u8> = Cell::new(0); }
        fn f() { static F: u8 = 0; std::thread_local!(static G: Cell<u8> = Cell::new(0)); }
        static H: u8 = 0;";
    let code = production_code(source.parse().expect("valid Rust"));
    assert_eq!(variables_of_a_thread(&code), ["B", "D", "G"]);
}

/// The production code of the files of `sources`, by their path from here.
fn production_files(sources: &[&str]) -> BTreeMap<String, String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = BTreeMap::new();
    let mut read = |path: &Path| {
        let source = fs::read_to_string(path).expect("a source file is readable");
        let tokens = source.parse().expect("a source file is valid Rust");
        let name = path.strip_prefix(root).expect("a file of `sources`");
        let name = name.to_string_lossy().replace('\\', "/");
        files.insert(name, production_code(tokens));
    };
    for directory in sources {
        visit(&root.join(directory), &mut read);
    }
    files
}

/// Fail unless the files of `sources` that contain one of `uses` are the `listed` ones.
fn check(sources: &[&str], listed: &[&str], uses: &[&str], instead: &str) {
    let files = production_files(sources).into_iter();
    let uses = files.filter(|(_, code)| uses.iter().any(|needle| code.contains(needle)));
    let found: BTreeSet<String> = uses.map(|(name, _)| name).collect();
    let listed: BTreeSet<String> = listed.iter().map(|&name| name.to_owned()).collect();
    let new: Vec<_> = found.difference(&listed).collect();
    let gone: Vec<_> = listed.difference(&found).collect();
    assert!(
        new.is_empty(),
        "{new:?}: {instead}, or a simulator cannot drive this code (see the head of {})",
        file!()
    );
    assert!(
        gone.is_empty(),
        "{gone:?}: no longer needs to be listed, remove it from {}",
        file!()
    );
}

/// Every source file under `dir`, but those that only hold tests.
fn visit(dir: &Path, on_file: &mut dyn FnMut(&Path)) {
    for entry in fs::read_dir(dir).expect("a source directory is readable") {
        let path = entry.expect("a source directory is readable").path();
        if path.is_dir() {
            visit(&path, on_file);
        } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs") {
            on_file(&path);
        }
    }
}

/// The tokens of `source` separated by single spaces, without its comments,
/// its literals and its test-only items.
fn production_code(source: TokenStream) -> String {
    let mut code = " ".to_owned();
    write_code(source, &mut code);
    code
}

fn write_code(source: TokenStream, code: &mut String) {
    let mut tokens = source.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Punct(punct) if punct.as_char() == '#' => {
                // `#![..]` is about what encloses it, `#[..]` about what follows.
                let encloses = tokens
                    .next_if(|next| matches!(next, TokenTree::Punct(p) if p.as_char() == '!'))
                    .is_some();
                let Some(TokenTree::Group(attribute)) = tokens.next() else {
                    continue;
                };
                if is_test_only(&attribute) {
                    if encloses {
                        return;
                    }
                    skip_item(&mut tokens);
                }
            }
            TokenTree::Group(group) => {
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ("( ", ") "),
                    Delimiter::Brace => ("{ ", "} "),
                    Delimiter::Bracket => ("[ ", "] "),
                    Delimiter::None => ("", ""),
                };
                code.push_str(open);
                write_code(group.stream(), code);
                code.push_str(close);
            }
            TokenTree::Literal(_) => code.push_str("_ "),
            token => {
                code.push_str(&token.to_string());
                code.push(' ');
            }
        }
    }
}

/// Whether an attribute is a `cfg(..)` that only a test build satisfies. In any
/// other form the item counts: a simulator runs what `debug_assertions` adds.
fn is_test_only(attribute: &Group) -> bool {
    let mut condition = attribute.stream().to_string();
    condition.retain(|c| !c.is_whitespace());
    condition == "cfg(test)"
        || condition.starts_with("cfg(all(test,")
        || condition == "cfg(any(test,feature=\"e2e-hooks\"))"
}

/// Skip to the end of an item: its braces, its `;`, or its `,` for a field.
fn skip_item(tokens: &mut impl Iterator<Item = TokenTree>) {
    let mut angles = 0;
    let mut arrow = false;
    for token in tokens {
        match token {
            TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => return,
            TokenTree::Punct(punct) => {
                match punct.as_char() {
                    ';' => return,
                    ',' if angles == 0 => return,
                    '<' => angles += 1,
                    '>' if !arrow => angles -= 1,
                    _ => (),
                }
                arrow = punct.as_char() == '-';
            }
            _ => arrow = false,
        }
    }
}

#[test]
fn only_production_code_is_scanned() {
    let code = |source: &str| production_code(source.parse().expect("valid Rust"));
    let reads = |source: &str| CLOCK.iter().any(|needle| code(source).contains(needle));

    for source in [
        "fn f() -> Instant { Instant::now() }",
        "fn f() { let clock = std::time::Instant::now; }",
        "fn f() { incr!(\"a\", since . elapsed()); }",
        "fn f() -> u64 { SystemTime\n    ::now() }",
        "fn f() -> Ulid { Ulid::generate() }",
        "#[cfg(not(test))] fn f() { Instant::now(); }",
        "#[cfg(unix)] fn f() { Instant::now(); }",
        "#[cfg(any(debug_assertions, test))] fn f() { Instant::now(); }",
        "#[cfg(test)] use a::b; fn f() { Instant::now(); }",
        "#[cfg(test)] fn t<A, B>(a: A) -> B { todo!() } fn f() { Instant::now(); }",
        "struct S { #[cfg(test)] t: Map<A, B>, b: u8 } fn f() { Instant::now(); }",
        "fn f() { g(#[cfg(test)] 1, Instant::now()); }",
    ] {
        assert!(reads(source), "missed: {source}");
    }
    for source in [
        "// Instant::now()\n/* Instant::now() */ /// `Instant::now()`\nfn f() {}",
        "fn f() { log(\"Instant::now()\", r#\"\"Instant::now()\"#); }",
        "fn f(now: Instant) { now.saturating_duration_since(now); }",
        "fn f() { elapsed(); self.elapsed; }",
        "#[cfg(test)] mod tests { fn t() { Instant::now(); } }",
        "#[cfg(any(test, feature = \"e2e-hooks\"))] fn t() { Instant::now(); }",
        "#[cfg(all(test, target_os = \"linux\"))] mod tests { fn t() { Instant::now(); } }",
        "#[cfg(test)] #[allow(dead_code)] fn t<A, B>(a: A) -> B { Instant::now(); }",
        "mod t { #![cfg(test)] fn t() { Instant::now(); } }",
        "struct S { #[cfg(test)] t: Map<fn() -> A, B>, b: u8 }",
    ] {
        assert!(!reads(source), "counted: {source}");
    }
    assert!(code("use mio::net::TcpStream;").contains(KERNEL[0]));
    assert!(!code("fn mio_free() {} // mio").contains(KERNEL[0]));
}
