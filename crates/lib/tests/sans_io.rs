//! Which files of `sozu-lib` still do I/O or read the clock themselves.
//!
//! Sōzu is on its way to a core that does neither: what drives it hands it the
//! bytes and the time, so a simulator can replay a whole session from a seed
//! (`doc/testing.md`). Each file listed here is one a simulator cannot reach,
//! or only by going around part of it. So the two lists below may only shrink:
//! these tests fail when another file joins them, and when a listed file no
//! longer belongs.
//!
//! The clock is `sozu_lib::clock`, which a simulator can hold. What drives a core
//! or measures what it did asks it the time; the core itself takes a `now:
//! Instant`. Only `clock.rs` reads the system's clock, or takes it over.
//!
//! Test code is not counted, in a `#[cfg(test)]` item or in a `tests.rs`.

use std::{collections::BTreeSet, fs, path::Path};

use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};

/// The files that read the clock. The others are given a `now`.
const READ_THE_CLOCK: [&str; 17] = [
    "backends.rs",
    "clock.rs",
    "http.rs",
    "https.rs",
    "lib.rs",
    "metrics/local_drain.rs",
    "metrics/mod.rs",
    "metrics/network_drain.rs",
    "protocol/mux/connection.rs",
    "protocol/mux/mod.rs",
    "protocol/rustls.rs",
    "protocol/tcp_preread/shell.rs",
    "router/mod.rs",
    "server.rs",
    "tcp.rs",
    "timer.rs",
    "udp.rs",
];

/// The files that name mio, the runtime.
const NAME_MIO: [&str; 29] = [
    "backends.rs",
    "http.rs",
    "https.rs",
    "lib.rs",
    "metrics/mod.rs",
    "metrics/network_drain.rs",
    "metrics/writer.rs",
    "protocol/h2c.rs",
    "protocol/mod.rs",
    "protocol/mux/connection.rs",
    "protocol/mux/debug.rs",
    "protocol/mux/h2.rs",
    "protocol/mux/h2_write_pass.rs",
    "protocol/mux/mod.rs",
    "protocol/mux/router.rs",
    "protocol/mux/shared.rs",
    "protocol/mux/stream.rs",
    "protocol/pipe.rs",
    "protocol/proxy_protocol/expect.rs",
    "protocol/proxy_protocol/relay.rs",
    "protocol/proxy_protocol/send.rs",
    "protocol/proxy_protocol/source.rs",
    "protocol/rustls.rs",
    "protocol/tcp_preread/shell.rs",
    "server.rs",
    "socket.rs",
    "tcp.rs",
    "timer.rs",
    "udp.rs",
];

/// What reads the clock, as [`production_code`] writes it: the one of `sozu_lib`,
/// then the system's. `Ulid::generate` reads the date, and a random generator with
/// it.
const CLOCK: [&str; 5] = [
    " clock : : ",
    " Instant : : now ",
    " SystemTime : : now ",
    " . elapsed ( ",
    " Ulid : : generate ",
];

/// What takes the clock of a thread over, for a simulation or a test.
const GIVEN_CLOCK: [&str; 1] = [" GivenClock "];

const MIO: [&str; 1] = [" mio "];

#[test]
fn no_other_file_reads_the_clock() {
    check(
        &READ_THE_CLOCK,
        &CLOCK,
        "take a `now: Instant` from the caller instead of reading the clock",
    );
}

#[test]
fn only_the_clock_reads_the_system_s() {
    check(
        &["clock.rs"],
        &CLOCK[1..],
        "ask `clock` the time, or take a `now: Instant` from the caller",
    );
}

/// A worker whose clock stood still would hold its sessions forever.
#[test]
fn no_production_code_takes_the_clock_over() {
    check(
        &["clock.rs"],
        &GIVEN_CLOCK,
        "only a simulation or a test may hold the clock of a worker",
    );
}

#[test]
fn no_other_file_names_mio() {
    check(
        &NAME_MIO,
        &MIO,
        "take bytes, events and addresses from the caller instead of a mio type",
    );
}

/// Fail unless the files that contain one of `uses` are the `listed` ones.
fn check(listed: &[&str], uses: &[&str], instead: &str) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = BTreeSet::new();
    visit(&src, &mut |path| {
        let source = fs::read_to_string(path).expect("a source file is readable");
        let tokens = source.parse().expect("a source file is valid Rust");
        let code = production_code(tokens);
        if uses.iter().any(|needle| code.contains(needle)) {
            let name = path.strip_prefix(&src).expect("a file of src");
            found.insert(name.to_string_lossy().replace('\\', "/"));
        }
    });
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
    assert!(code("use mio::net::TcpStream;").contains(MIO[0]));
    assert!(!code("fn mio_free() {} // mio").contains(MIO[0]));
}
