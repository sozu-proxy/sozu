//! This crate decides from what it is given: it reads no clock, no file and no network, and draws
//! no random number.
//!
//! A service, an admin and a simulation of both share it, and two of them that are given the same
//! things decide the same. `crates/proto/tests/sans_io.rs` holds the core of Sōzu to the same rule.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use proc_macro2::{Delimiter, TokenStream, TokenTree};

/// What the crate may take of `std` and `core`. The rest of them reads the world, or needs a reason
/// to come here.
const OF_STD: [&str; 8] = [
    "collections",
    "fmt",
    "net",
    "num",
    "str",
    "time",
    "error",
    "sync",
];

/// What no source may name, wherever it comes from: what reads the world in an allowed module of
/// `std`, and what draws a random number.
const FORBIDDEN: [(&str, &str); 24] = [
    (
        "Instant",
        "reads the clock: take a `now: u64` from the caller",
    ),
    (
        "SystemTime",
        "reads the clock: take a `now: u64` from the caller",
    ),
    ("UNIX_EPOCH", "is of use with the clock only"),
    (
        "elapsed",
        "reads the clock: take a `now: u64` from the caller",
    ),
    ("TcpStream", "opens a socket"),
    ("TcpListener", "opens a socket"),
    ("UdpSocket", "opens a socket"),
    ("ToSocketAddrs", "asks a name server"),
    ("to_socket_addrs", "asks a name server"),
    ("async", "waits for something: take it from the caller"),
    ("await", "waits for something: take it from the caller"),
    ("extern", "can call anything"),
    ("unsafe", "can call anything"),
    ("include", "takes sources that this test does not read"),
    ("env", "reads the environment"),
    ("print", "writes: give the value to the caller"),
    ("println", "writes: give the value to the caller"),
    ("eprint", "writes: give the value to the caller"),
    ("eprintln", "writes: give the value to the caller"),
    ("dbg", "writes: give the value to the caller"),
    ("OsRng", "draws a random number: take a key from the caller"),
    ("rand", "draws a random number: take a key from the caller"),
    (
        "KeyPair",
        "draws a random number: take a key from the caller",
    ),
    (
        "new_with_algorithm",
        "draws a random number: take a key from the caller",
    ),
];

/// Calls that draw a random number under a common name.
const FORBIDDEN_CALLS: [&str; 5] = [
    "PrivateKey :: new",
    ". append (",
    ". append_third_party (",
    ". build_with_rng (",
    "Biscuit :: builder",
];

/// What the crate links. Each of them was read for what it does of its own: `biscuit-auth` reads
/// the monotonic clock while it evaluates, for the limit of `run_limits` only, and draws a key in
/// the functions of [`FORBIDDEN_CALLS`].
const DEPENDENCIES: [&str; 6] = [
    "biscuit-auth",
    "data-encoding",
    "serde",
    "serde_json",
    "sha2",
    "thiserror",
];

/// The tokens of a source, with the content of each group between its delimiters. Comments and
/// strings name no code: the first are gone, and the second are one token.
fn tokens(stream: TokenStream, all: &mut Vec<String>) {
    for token in stream {
        match token {
            TokenTree::Group(group) => {
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                all.push(open.to_owned());
                tokens(group.stream(), all);
                all.push(close.to_owned());
            }
            TokenTree::Ident(ident) => all.push(ident.to_string()),
            TokenTree::Literal(literal) => all.push(literal.to_string()),
            TokenTree::Punct(punct) if punct.as_char() == ':' => {
                // `::` is one token here.
                if all.last().is_some_and(|last| last == ":") {
                    all.pop();
                    all.push("::".to_owned());
                } else {
                    all.push(":".to_owned());
                }
            }
            TokenTree::Punct(punct) => all.push(punct.to_string()),
        }
    }
}

/// What a source does that this crate does not: one line for each.
fn faults(source: &str) -> Vec<String> {
    let stream: TokenStream = source.parse().expect("Rust");
    let mut all = Vec::new();
    tokens(stream, &mut all);
    let mut faults = Vec::new();

    for (index, token) in all.iter().enumerate() {
        if let Some((name, why)) = FORBIDDEN.iter().find(|(name, _)| name == token) {
            faults.push(format!("`{name}` {why}"));
        }
        if !matches!(token.as_str(), "std" | "core" | "alloc") {
            continue;
        }
        if all.get(index + 1).is_none_or(|next| next != "::") {
            faults.push(format!("`{token}` under another name"));
            continue;
        }
        // `std::fmt`, or `std::{fmt, net::SocketAddr}`.
        let modules: Vec<&str> = if all[index + 2] == "{" {
            let (mut depth, mut first, mut modules) = (0, true, Vec::new());
            for token in &all[index + 2..] {
                match token.as_str() {
                    "{" => depth += 1,
                    "}" => depth -= 1,
                    "," if depth == 1 => first = true,
                    name if first && depth == 1 => {
                        modules.push(name);
                        first = false;
                    }
                    _ => {}
                }
                if depth == 0 {
                    break;
                }
            }
            modules
        } else {
            vec![&all[index + 2]]
        };
        let unknown = modules.iter().filter(|module| !OF_STD.contains(module));
        faults.extend(unknown.map(|module| format!("`{token}::{module}` is not on the list")));
    }

    let code = all.join(" ");
    let called = FORBIDDEN_CALLS.iter().filter(|call| code.contains(**call));
    faults.extend(called.map(|call| format!("`{call}` draws a random number")));
    faults
}

fn sources(directory: &Path, found: &mut BTreeMap<PathBuf, String>) {
    for entry in fs::read_dir(directory).expect("a directory") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            sources(&path, found);
        } else {
            assert_eq!(
                path.extension().and_then(|e| e.to_str()),
                Some("rs"),
                "{path:?}"
            );
            let text = fs::read_to_string(&path).expect("a source");
            found.insert(path, text);
        }
    }
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn no_source_reads_the_clock_a_file_or_the_network() {
    let mut found = BTreeMap::new();
    sources(&root().join("src"), &mut found);
    let names: BTreeSet<_> = (found.keys())
        .map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .expect("a name")
        })
        .collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "actions.rs",
            "biscuit.rs",
            "canonical.rs",
            "identity.rs",
            "lib.rs",
            "reduction.rs",
            "types.rs"
        ])
    );
    let faults: Vec<_> = (found.iter())
        .flat_map(|(path, source)| {
            let faults = faults(source).into_iter();
            faults.map(|fault| format!("{}: {fault}", path.display()))
        })
        .collect();
    assert!(faults.is_empty(), "\n{}\n", faults.join("\n"));
}

/// The check finds what it looks for, and not what only looks like it.
#[test]
fn the_check_sees_what_it_forbids() {
    for source in [
        "fn now() -> u64 { std::time::SystemTime::now(); 0 }",
        "use std::time::Instant;",
        "use std::{fmt, time::{Duration, Instant as Clock}};",
        "fn age(t: T) -> u64 { t.elapsed() }",
        "fn read() { std::fs::read(\"/etc/passwd\"); }",
        "use std::{collections::HashMap, fs};",
        "use std::{fmt::{self, Debug}, io::Write};",
        "use std as base;",
        "fn open() { std::net::TcpStream::connect(\"[::1]:443\"); }",
        "use std::{net::{SocketAddr, UdpSocket}};",
        "use std::thread;",
        "use core::arch::asm;",
        "const HOME: &str = env!(\"HOME\");",
        "fn show() { if true { println!(\"{}\", 1) } }",
        "async fn wait() {}",
        "fn key() -> PrivateKey { PrivateKey::new() }",
        "fn add(t: T, b: B) { t.append(b) }",
        "fn sign() { Biscuit::builder() }",
    ] {
        assert!(!faults(source).is_empty(), "{source}");
    }
    for source in [
        "use std::{collections::HashMap, fmt, net::SocketAddr, time::Duration};",
        "/// `std::fs` and `Instant::now()` are for others.\nfn f() {}",
        "const TEXT: &str = \"std::fs::read SystemTime println!\";",
        "fn add(t: T, k: &K, b: B) { t.append_with_key(k, b) }",
        "const TEXT: &str = include_str!(\"../policies/common.datalog\");",
    ] {
        assert_eq!(faults(source), Vec::<String>::new(), "{source}");
    }
}

/// A new dependency can read all that the sources may not. It is read first, then listed.
#[test]
fn the_dependencies_are_those_that_were_read() {
    let manifest = fs::read_to_string(root().join("Cargo.toml")).expect("Cargo.toml");
    let sections: Vec<&str> = (manifest.lines())
        .filter(|line| line.starts_with('[') && line.contains("dependencies"))
        .collect();
    assert_eq!(sections, ["[dependencies]", "[dev-dependencies]"]);
    let section = manifest
        .split("[dependencies]\n")
        .nth(1)
        .expect("dependencies");
    let section = section.split("\n[").next().expect("a section");
    let names: Vec<_> = (section.lines())
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| Some(line.split_once('=')?.0.trim()))
        .collect();
    assert_eq!(names, DEPENDENCIES);
    assert!(
        !root().join("build.rs").exists(),
        "a build script reads the machine"
    );
}
