//! The commands that the documentation shows exist.
//!
//! The pages kept the commands of an earlier command line for years: `sozu
//! query clusters`, `sozu clusters list`, options that no subcommand has. An
//! operator copies them and gets a usage error. These tests read the pages and
//! give each command to the parser of the command line; nothing runs.
//!
//! The pages of `doc/upgrade/` describe older releases, so they are not read.

use std::path::{Path, PathBuf};

use clap::{
    CommandFactory, Parser,
    error::{ContextKind, ContextValue},
};
use sozu::cli::Args;

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the root of the repository")
}

/// The pages, and the `LIFECYCLE.md` of the crates.
fn pages() -> Vec<(String, String)> {
    let root = repository();
    let mut paths = vec![
        root.join("README.md"),
        root.join("crates/bin/README.md"),
        root.join("crates/bin/src/command/LIFECYCLE.md"),
        root.join("crates/proto/src/protocol/mux/LIFECYCLE.md"),
    ];
    for entry in std::fs::read_dir(root.join("doc")).expect("the directory doc") {
        let path = entry.expect("an entry of doc").path();
        if path.extension().is_some_and(|extension| extension == "md") {
            paths.push(path);
        }
    }
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            let name = path.strip_prefix(&root).unwrap_or(&path);
            (name.display().to_string(), text)
        })
        .collect()
}

/// The text of a page in its fenced blocks, and outside of them. A block may be
/// inside a quote, whose `>` is removed. A block with lines and arrows is a
/// drawing: the names of commands in it are not commands to run.
fn fenced_and_prose(page: &str) -> (String, String) {
    let (mut fenced, mut prose) = (String::new(), String::new());
    let mut block: Option<String> = None;
    for line in page.lines() {
        let line = line.trim_start_matches(['>', ' ']);
        if line.starts_with("```") {
            let Some(text) = block.take() else {
                block = Some(String::new());
                continue;
            };
            if !text.contains(|c| ('\u{2500}'..='\u{257f}').contains(&c)) {
                fenced.push_str(&text);
            }
            // A command never goes on after the end of its block.
            fenced.push('\n');
            continue;
        }
        let text = block.as_mut().unwrap_or(&mut prose);
        text.push_str(line);
        text.push('\n');
    }
    (fenced, prose)
}

/// What the tests give to the parser in the place of `<name>`, the page's way to
/// say "your value".
const YOUR_VALUE: &str = "1";

/// The words of a command as a shell would give them, up to a comment, a pipe or
/// a redirection, with [`YOUR_VALUE`] in the place of `<name>`.
fn words(command: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), _) if c == open => quote = None,
            (Some(_), _) => word.get_or_insert_default().push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '<') if chars.peek().is_some_and(char::is_ascii_alphabetic) => {
                for skipped in chars.by_ref() {
                    if skipped == '>' {
                        break;
                    }
                }
                word.get_or_insert_default().push_str(YOUR_VALUE);
            }
            (None, '|' | '<' | '>' | '#' | ';' | '&') => break,
            (None, _) if c.is_whitespace() => words.extend(word.take()),
            (None, _) => word.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() {
        return Err("a quote is never closed".to_owned());
    }
    words.extend(word);
    // `[...]` stands for the options of the reader.
    words.retain(|word| word != "[...]" && word != "...");
    Ok(words)
}

fn is_sozu(word: &str) -> bool {
    word == "sozu" || word.ends_with("/sozu")
}

/// The subcommands that need a feature of the crate, and whether this build has it.
const OPTIONAL_SUBCOMMANDS: [(&str, bool); 3] = [
    ("top", cfg!(feature = "tui")),
    (
        "exporter",
        cfg!(any(
            feature = "exporter-pulsar",
            feature = "exporter-prometheus"
        )),
    ),
    (
        "connector",
        cfg!(any(
            feature = "connector-acme",
            feature = "connector-admin",
            feature = "connector-http",
            feature = "connector-pki",
            feature = "connector-pulsar"
        )),
    ),
];

/// The connectors, what their tokens need and the exporters, with the features that add each:
/// `sozu connector` alone says nothing of the ones this build has.
const SERVICES: [(&str, &str, bool); 7] = [
    ("connector", "pulsar", cfg!(feature = "connector-pulsar")),
    ("connector", "pki", cfg!(feature = "connector-pki")),
    ("connector", "acme", cfg!(feature = "connector-acme")),
    (
        "connector",
        "issuer",
        cfg!(any(feature = "connector-admin", feature = "connector-http")),
    ),
    (
        "connector",
        "token",
        cfg!(any(feature = "connector-admin", feature = "connector-http")),
    ),
    ("exporter", "pulsar", cfg!(feature = "exporter-pulsar")),
    (
        "exporter",
        "prometheus",
        cfg!(feature = "exporter-prometheus"),
    ),
];

/// Whether this build lacks the feature of a subcommand of `words`.
fn needs_a_feature(words: &[String]) -> bool {
    OPTIONAL_SUBCOMMANDS
        .iter()
        .any(|(name, built)| !built && words.iter().any(|word| word == name))
        || SERVICES.iter().any(|(group, name, built)| {
            !built
                && words
                    .windows(2)
                    .any(|pair| pair[0] == *group && pair[1] == *name)
        })
}

/// What the parser has against the words of a command, or nothing. `<ip:port>`
/// or `<http|https>` is a good page although the option refuses [`YOUR_VALUE`].
fn refusal(words: &[String]) -> Option<clap::Error> {
    let error = Args::try_parse_from(words).err()?;
    let refused = error.get(ContextKind::InvalidValue);
    let of_the_reader = matches!(refused, Some(ContextValue::String(value)) if value == YOUR_VALUE);
    (error.use_stderr() && !of_the_reader).then_some(error)
}

/// The test reads what a page shows, and only that.
///
/// TO SEE THIS RED: keep the blocks with lines and arrows, or make `refusal` return
/// every error of the parser.
#[test]
fn a_drawing_and_a_value_of_the_reader_are_accepted() {
    let page = "```\n   │\n sozu events   sozu top ◄──┘\n```\n\n```bash\nsozu status\n```\n";
    assert_eq!(fenced_and_prose(page).0.trim(), "sozu status");

    let parse = |command: &str| refusal(&words(command).expect("the words"));
    let add = "sozu backend add --id api --backend-id api-0 --address";
    assert!(parse(&format!("{add} <ip:port>")).is_none());
    assert!(parse(&format!("{add} nowhere")).is_some());
    assert!(parse(&format!("{add} <ip:port> --no-such-option")).is_some());
}

/// Each connector and each exporter is left out of the builds without its own
/// feature, and checked in the others.
///
/// TO SEE THIS RED: with `--no-default-features --features crypto-aws-lc-rs`, give
/// `connector-pki` without `connector-pulsar` to Cargo, or `exporter-prometheus`
/// without `exporter-pulsar`, and remove `SERVICES` from `needs_a_feature`.
#[test]
fn a_service_needs_its_own_feature() {
    let needs = |command: &str| needs_a_feature(&words(command).expect("the words"));
    let pulsar = cfg!(feature = "connector-pulsar");
    let pki = cfg!(feature = "connector-pki");
    let acme = cfg!(feature = "connector-acme");
    let issuer = cfg!(any(feature = "connector-admin", feature = "connector-http"));

    assert_eq!(needs("sozu -c sozu.toml connector pulsar"), !pulsar);
    assert_eq!(needs("sozu -c sozu.toml connector pki"), !pki);
    assert_eq!(needs("sozu -c sozu.toml connector acme"), !acme);
    assert_eq!(needs("sozu connector issuer show"), !issuer);
    assert_eq!(needs("sozu connector token show"), !issuer);
    assert_eq!(needs("sozu connector"), !(pulsar || pki || acme || issuer));

    let pulsar = cfg!(feature = "exporter-pulsar");
    let prometheus = cfg!(feature = "exporter-prometheus");

    assert_eq!(needs("sozu -c sozu.toml exporter pulsar"), !pulsar);
    assert_eq!(needs("sozu -c sozu.toml exporter prometheus"), !prometheus);
    assert_eq!(needs("sozu exporter"), !pulsar && !prometheus);
}

#[test]
fn every_command_of_a_block_parses() {
    let mut refused = Vec::new();
    let mut commands = 0;
    for (page, text) in pages() {
        let (fenced, _) = fenced_and_prose(&text);
        for line in fenced.replace("\\\n", " ").lines() {
            let line = line.trim_start().trim_start_matches("$ ");
            if !line.split_whitespace().next().is_some_and(is_sozu) {
                continue;
            }
            let words = match words(line) {
                Ok(words) => words,
                Err(error) => {
                    refused.push(format!("{page}: {line}\n{error}"));
                    continue;
                }
            };
            if needs_a_feature(&words) {
                continue;
            }
            commands += 1;
            if let Some(error) = refusal(&words) {
                refused.push(format!("{page}: {line}\n{error}"));
            }
        }
    }
    assert!(refused.is_empty(), "{}", refused.join("\n"));
    assert!(commands > 50, "{commands} commands found: are they read?");
}

/// A command quoted in a sentence is often incomplete, as `sozu cluster add`,
/// so only its subcommands are checked.
#[test]
fn every_command_of_a_sentence_exists() {
    let mut unknown = Vec::new();
    let mut commands = 0;
    for (page, text) in pages() {
        let (_, prose) = fenced_and_prose(&text);
        // What a pair of backticks holds is one piece out of two.
        for paragraph in prose.split("\n\n") {
            for quoted in paragraph.split('`').skip(1).step_by(2) {
                let mut words = quoted.split_whitespace();
                if words.next() != Some("sozu") {
                    continue;
                }
                let words: Vec<String> = words
                    .take_while(|word| {
                        word.starts_with(|c: char| c.is_ascii_lowercase())
                            && word
                                .chars()
                                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                    })
                    .map(str::to_owned)
                    .collect();
                if words.is_empty() || needs_a_feature(&words) {
                    continue;
                }
                commands += 1;
                let mut command = &Args::command();
                for word in &words {
                    match command.find_subcommand(word) {
                        Some(subcommand) => command = subcommand,
                        // A value, as the identifier in `sozu upgrade`.
                        None if command.get_positionals().next().is_some() => break,
                        None => {
                            unknown.push(format!("{page}: `{quoted}`: no {word:?}"));
                            break;
                        }
                    }
                }
            }
        }
    }
    assert!(unknown.is_empty(), "{}", unknown.join("\n"));
    assert!(commands > 50, "{commands} commands found: are they read?");
}
