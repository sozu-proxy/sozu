//! Regression guards on the package recipes: none installs a private key of
//! the repository, none builds more than the `sozu` package, and each builds the
//! vector scan of the HTTP/1 parser.
//!
//! # Private keys
//!
//! Every private key the source tree holds is a test fixture, and public.
//! Releases up to 2.3.8 packaged one of them all the same: the RPM spec
//! installed the key pair of `crates/lib/assets/` as `/usr/share/sozu/pki/key.pem`
//! and the Arch recipe as `/etc/sozu/pki/key.pem`, a ready-made certificate
//! and key under the proxy's own directories whose private half anyone can
//! read.
//!
//! The guard reads the recipes as text, comments left out, and holds two
//! rules:
//!
//! - no line names a file of the fixture directories that holds a private
//!   key, by its file name (this is what the two recipes did, in a brace
//!   list for one and a `for` loop for the other);
//! - a line that names a fixture directory names one file in it: not the
//!   directory itself and not a glob, either of which would carry the keys
//!   along without naming them.
//!
//! # Test hooks
//!
//! Cargo unifies features over the packages that one command builds.
//! `sozu-e2e` is a default member and turns on the `e2e-hooks` feature of
//! `sozu-lib`, so a `cargo build` that names no package puts those hooks in
//! the `sozu` it builds. The Docker image and the RPM shipped them up to
//! 2.3.8.
//!
//! # `simd`
//!
//! The recipes choose the crypto provider, so they build without the default
//! features and name each one they want. None named `simd` up to 2.3.8: Sōzu
//! scanned HTTP/1 heads byte by byte in every package (sozu-proxy/sozu#2057).

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

/// Where the repository keeps its test certificates and keys.
const FIXTURE_DIRECTORIES: [&str; 3] = [
    "crates/lib/assets",
    "crates/command/assets",
    "crates/testing/e2e/assets",
];

/// What builds a package, an image or a release archive.
const RECIPES: [&str; 4] = [
    "os-build/linux-rpm/sozu.spec",
    "os-build/archlinux/PKGBUILD",
    "Dockerfile",
    ".github/workflows/release.yml",
];

/// What every PEM or OpenSSL private key carries, whatever its algorithm and
/// whether it is encrypted.
const PRIVATE_KEY_MARKER: &[u8] = b"PRIVATE KEY-----";

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate sits two levels under the repository root")
        .to_path_buf()
}

/// The file names, under `directory`, of the files that hold a private key.
fn private_key_names(directory: &Path, names: &mut BTreeSet<String>) {
    let entries = fs::read_dir(directory)
        .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            private_key_names(&path, names);
            continue;
        }
        let content =
            fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        if content
            .windows(PRIVATE_KEY_MARKER.len())
            .any(|window| window == PRIVATE_KEY_MARKER)
        {
            names.insert(
                path.file_name()
                    .expect("a file has a name")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
}

/// Why `line` of a recipe is refused, one sentence per reason; empty for a
/// line the guard accepts.
fn refusals(line: &str, key_names: &BTreeSet<String>) -> Vec<String> {
    let mut reasons = Vec::new();
    if line.trim_start().starts_with('#') {
        return reasons;
    }
    for word in line
        .as_bytes()
        .split(|byte| !is_name_byte(*byte))
        .filter(|word| !word.is_empty())
    {
        let word = String::from_utf8_lossy(word);
        if key_names.contains(word.as_ref()) {
            reasons.push(format!("names `{word}`, a file that holds a private key"));
        }
    }
    for directory in FIXTURE_DIRECTORIES {
        for (at, _) in line.match_indices(directory) {
            let after = &line[at + directory.len()..];
            // What follows the directory, up to the end of the shell word.
            let rest: &str = after
                .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | ')'))
                .next()
                .unwrap_or("");
            // A glob takes files along without naming them.
            let globbed = rest.contains(['*', '?', '[']);
            // A variable or a brace list: the names it expands to are
            // written out elsewhere in the recipe, where the first rule
            // reads them.
            let expanded = rest.contains(['$', '{', '%']);
            // A path spelled out in full is looked up: the directory, or a
            // sub-directory of it, is not one file.
            let names_one_file =
                !globbed && (expanded || repository().join(format!("{directory}{rest}")).is_file());
            if !names_one_file {
                reasons.push(format!(
                    "takes `{directory}{rest}`, which is not one named file of a fixture directory"
                ));
            }
        }
    }
    reasons
}

fn fixture_key_names() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for directory in FIXTURE_DIRECTORIES {
        let mut found = BTreeSet::new();
        private_key_names(&repository().join(directory), &mut found);
        assert!(
            !found.is_empty(),
            "{directory} holds no private key: the guard would look for nothing there"
        );
        names.append(&mut found);
    }
    names
}

/// The guard refuses what the two recipes did up to 2.3.8, and the other ways
/// of taking the keys along; it accepts what they install today.
///
/// TO SEE THIS RED, each measured: make `refusals` return its empty list at
/// once, or drop its first rule (the RPM line `must be refused`); accept a
/// glob (`cp -p crates/lib/assets/$kind/*.pem dest must be refused`); skip the file
/// lookup (`cp -rp crates/lib/assets %{buildroot}… must be refused`); read the
/// comments too (`# cp -p crates/lib/assets/key.pem dest must be accepted`).
#[test]
fn the_guard_refuses_the_lines_that_shipped_the_test_key() {
    let key_names = fixture_key_names();
    assert!(
        key_names.contains("key.pem"),
        "the key the packages shipped: {key_names:?}"
    );
    assert!(
        !key_names.contains("certificate.pem"),
        "a certificate is not a private key"
    );

    for refused in [
        // `os-build/linux-rpm/sozu.spec` up to 2.3.8.
        "cp -p crates/lib/assets/{certificate.pem,key.pem,certificate_chain.pem} %{buildroot}%{_datadir}/%{name}/pki",
        // `os-build/archlinux/PKGBUILD` up to 2.3.8.
        "  for file in certificate.pem key.pem certificate_chain.pem; do",
        // The same keys taken along without being named.
        "cp -p crates/lib/assets/*.pem %{buildroot}%{_datadir}/%{name}/pki",
        "cp -p crates/lib/assets/$kind/*.pem dest",
        "cp -rp crates/lib/assets %{buildroot}%{_datadir}/%{name}/pki",
        "cp -rp crates/lib/assets/ dest",
        "COPY crates/testing/e2e/assets/tcp_sni/ /etc/sozu/pki/",
        "cp -rp crates/lib/assets/mtls dest",
        "install -Dm600 crates/command/assets/key.pem \"$pkgdir/etc/sozu/key.pem\"",
    ] {
        assert!(
            !refusals(refused, &key_names).is_empty(),
            "{refused} must be refused"
        );
    }
    for accepted in [
        "cp -p crates/command/assets/custom_404.html %{buildroot}%{_datadir}/%{name}/html/404.html",
        "    install -Dm644 \"crates/command/assets/custom_$file\" \"$pkgdir/etc/sozu/html/$file\"",
        "  for file in 404.html 503.html; do",
        "mkdir -p %{buildroot}%{_datadir}/%{name}/html",
        // A comment installs nothing.
        "# cp -p crates/lib/assets/key.pem dest",
    ] {
        assert_eq!(
            refusals(accepted, &key_names),
            Vec::<String>::new(),
            "{accepted} must be accepted"
        );
    }
}

/// No recipe of the repository installs a private key of the repository.
///
/// TO SEE THIS RED: put back in its recipe either of the first two lines of
/// `the_guard_refuses_the_lines_that_shipped_the_test_key`. Measured with
/// the RPM line: ``os-build/linux-rpm/sozu.spec:78: names `key.pem`, a file
/// that holds a private key``; with the Arch loop:
/// `os-build/archlinux/PKGBUILD:53:` and the same reason.
#[test]
fn no_package_recipe_installs_a_private_key_of_the_repository() {
    let key_names = fixture_key_names();
    let mut refused = Vec::new();
    for recipe in RECIPES {
        let text = fs::read_to_string(repository().join(recipe))
            .unwrap_or_else(|error| panic!("read {recipe}: {error}"));
        assert!(
            text.contains("sozu"),
            "{recipe} must be the recipe of a Sōzu package"
        );
        for (number, line) in text.lines().enumerate() {
            for reason in refusals(line, &key_names) {
                refused.push(format!(
                    "{recipe}:{}: {reason}: {}",
                    number + 1,
                    line.trim()
                ));
            }
        }
    }
    assert!(
        refused.is_empty(),
        "a package recipe must not install a test key, whose private half is public:\n{}",
        refused.join("\n")
    );
}

/// The `cargo build` commands of a recipe, one list of arguments each:
/// comments left out, continued lines joined, chained commands separated.
fn cargo_builds(recipe: &str) -> Vec<Vec<String>> {
    recipe
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
        .replace("\\\n", " ")
        .split(['\n', ';', '&', '|'])
        .filter_map(|command| {
            let mut words = command
                .split_whitespace()
                .map(ToOwned::to_owned)
                .skip_while(|word| word != "cargo")
                .skip(1)
                // `cargo +1.98.0 build`, `cargo --locked build`.
                .skip_while(|word| word.starts_with(['+', '-']));
            (words.next()? == "build").then(|| words.collect())
        })
        .collect()
}

/// Whether a `cargo build` with these arguments builds the `sozu` package and
/// no other.
fn builds_sozu_alone(arguments: &[String]) -> bool {
    let mut packages = Vec::new();
    let mut words = arguments.iter().map(String::as_str);
    while let Some(word) = words.next() {
        match word {
            "--workspace" | "--all" => return false,
            "-p" | "--package" => packages.extend(words.next()),
            _ => packages.extend(
                word.strip_prefix("--package=")
                    .or_else(|| word.strip_prefix("-p")),
            ),
        }
    }
    packages == ["sozu"]
}

/// Every `cargo build` of a recipe builds the `sozu` package and no other.
///
/// TO SEE THIS RED: take `-p sozu` out of the `Dockerfile`, as it was up to
/// 2.3.8. Measured: `Dockerfile must build -p sozu alone`.
#[test]
fn every_package_recipe_builds_the_sozu_package_alone() {
    for (recipe, alone) in [
        // The `Dockerfile` and `os-build/linux-rpm/sozu.spec` up to 2.3.8.
        (
            "RUN cargo build --release --frozen --no-default-features --features jemallocator,${CRYPTO_PROVIDER}",
            false,
        ),
        (
            "cargo build --release --no-default-features --features jemallocator,crypto-ring",
            false,
        ),
        ("cargo +1.98.0 build --release", false),
        ("cargo --locked build --release", false),
        ("cargo build -p sozu -p sozu-e2e", false),
        ("cargo build -p sozu --package=sozu-e2e", false),
        ("cargo build -p sozu --workspace", false),
        ("cargo build -p sozu --all", false),
        ("cargo build -p sozu \\\n  -psozu-e2e", false),
        ("cargo build --release \\\n  -p sozu", true),
        ("RUN mkdir -p .cargo && cargo build --package sozu", true),
        ("cargo build -psozu; strip target/release/sozu", true),
    ] {
        let builds = cargo_builds(recipe);
        assert_eq!(builds.len(), 1, "{recipe} is one build");
        assert_eq!(builds_sozu_alone(&builds[0]), alone, "{recipe}");
    }
    assert!(cargo_builds("# cargo build\nRUN cargo vendor --locked").is_empty());

    for recipe in RECIPES {
        let text = fs::read_to_string(repository().join(recipe))
            .unwrap_or_else(|error| panic!("read {recipe}: {error}"));
        let builds = cargo_builds(&text);
        assert!(!builds.is_empty(), "{recipe} must build Sōzu");
        for arguments in builds {
            assert!(
                builds_sozu_alone(&arguments),
                "{recipe} must build -p sozu alone, or the package ships the test hooks of \
                 `sozu-lib`: cargo build {}",
                arguments.join(" ")
            );
        }
    }
}

/// Whether a `cargo build` with these arguments has the feature `simd`: it is one of
/// the default features, or it is named. Quotes may hold a list with spaces, which
/// is several arguments here.
fn builds_simd(arguments: &[String]) -> bool {
    let has = |flag: &str| arguments.iter().any(|word| word == flag);
    if has("--all-features") || !has("--no-default-features") {
        return true;
    }
    let mut words = arguments.iter().map(String::as_str);
    while let Some(word) = words.next() {
        let first = match word {
            "-F" | "--features" => words.next(),
            _ => word.strip_prefix("--features="),
        };
        let Some(first) = first else { continue };
        let mut list = first.to_owned();
        if let Some(quote) = first.chars().next().filter(|c| ['"', '\''].contains(c)) {
            while list.matches(quote).count() < 2 {
                let Some(next) = words.next() else { break };
                list.push(' ');
                list.push_str(next);
            }
        }
        if list.split([',', ' ', '"', '\'']).any(|name| name == "simd") {
            return true;
        }
    }
    false
}

/// Every `cargo build` of a recipe has `simd`.
///
/// TO SEE THIS RED: take `simd` out of any of the four recipes, as they were up to
/// 2.3.8. The RPM spec has three builds, and each counts. Measured on 2026-12-28 for
/// the six builds: `Dockerfile must build with simd`, and the same for the others.
#[test]
fn every_package_recipe_builds_the_vector_scan() {
    for (recipe, has_simd) in [
        // `Dockerfile` and `os-build/archlinux/PKGBUILD` up to 2.3.8.
        (
            "RUN cargo build -p sozu --release --frozen --no-default-features --features jemallocator,${CRYPTO_PROVIDER}",
            false,
        ),
        (
            "cargo build --release -p sozu --locked --no-default-features --features \"jemallocator,${_crypto_provider}\"",
            false,
        ),
        (
            "cargo build --no-default-features --features simd-other",
            false,
        ),
        ("cargo build --no-default-features -p simd", false),
        (
            "cargo build --no-default-features --features \"crypto-ring fips\" simd",
            false,
        ),
        (
            "cargo build --no-default-features --features \"jemallocator,simd\"",
            true,
        ),
        (
            "cargo build --no-default-features --features \"crypto-ring simd\" -p sozu",
            true,
        ),
        (
            "cargo build --no-default-features --features='crypto-ring simd'",
            true,
        ),
        (
            "cargo build --no-default-features \\\n  --features simd,${{ matrix.provider }} \\\n  --target x",
            true,
        ),
        (
            "cargo build --no-default-features --features=crypto-ring,simd",
            true,
        ),
        (
            "cargo build --no-default-features -F crypto-ring --features simd",
            true,
        ),
        ("cargo build --no-default-features --all-features", true),
        // By default.
        ("cargo build -p sozu --features crypto-ring", true),
    ] {
        let builds = cargo_builds(recipe);
        assert_eq!(builds.len(), 1, "{recipe} is one build");
        assert_eq!(builds_simd(&builds[0]), has_simd, "{recipe}");
    }

    for recipe in RECIPES {
        let text = fs::read_to_string(repository().join(recipe))
            .unwrap_or_else(|error| panic!("read {recipe}: {error}"));
        let builds = cargo_builds(&text);
        assert!(!builds.is_empty(), "{recipe} must build Sōzu");
        for arguments in builds {
            assert!(
                builds_simd(&arguments),
                "{recipe} must build with `simd`, or the package scans HTTP/1 heads byte by \
                 byte: cargo build {}",
                arguments.join(" ")
            );
        }
    }
}
