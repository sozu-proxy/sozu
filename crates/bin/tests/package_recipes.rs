//! Regression guards on the package recipes: none installs a private key of
//! the repository, none builds more than the `sozu` package, each builds the
//! vector scan of the HTTP/1 parser, and those with aws-lc-rs build the connector
//! and exporter commands. Each builds the locked dependencies, and the Arch recipe
//! installs files that exist and turns off the `lto` option of `makepkg`. The RPM
//! leaves the saved state alone. The last one is on the CI: it runs the tests that
//! `cargo test` ignores.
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
//!
//! # Connector and exporter commands
//!
//! Their features link aws-lc-rs whatever the provider of Sōzu is. A package with
//! aws-lc-rs, in FIPS mode or not, names the four. One with ring or OpenSSL names
//! none, or it would carry a second provider.
//!
//! # Licence texts
//!
//! Each package ships the texts of what its binary links, which
//! `os-build/third_party_licenses.py` writes from the features of the build. A build
//! with `fips` has none (sozu-proxy/sozu#2195).

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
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
    RELEASE_WORKFLOW,
];

/// What builds the archives of a release.
const RELEASE_WORKFLOW: &str = ".github/workflows/release.yml";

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

/// Every `cargo build` of a recipe builds the versions of `Cargo.lock`, which CI
/// tested, and stops when the lockfile does not match the manifests.
///
/// TO SEE THIS RED: take `--locked` out of one build of `os-build/linux-rpm/sozu.spec`,
/// where all three lacked it up to 2.3.8.
#[test]
fn every_package_recipe_builds_the_locked_dependencies() {
    for recipe in RECIPES {
        let text = fs::read_to_string(repository().join(recipe))
            .unwrap_or_else(|error| panic!("read {recipe}: {error}"));
        for arguments in cargo_builds(&text) {
            assert!(
                arguments
                    .iter()
                    .any(|argument| argument == "--locked" || argument == "--frozen"),
                "{recipe}: neither --locked nor --frozen: cargo build {}",
                arguments.join(" ")
            );
        }
    }
}

/// The files that `package()` of the Arch recipe takes from the source tree are
/// in it. The recipe has no other source than the repository, and works from its
/// root.
///
/// TO SEE THIS RED: install `$srcdir/config.toml` again, as the recipe did up to
/// 2.3.8 although nothing puts a file there.
#[test]
fn the_arch_recipe_installs_files_that_exist() {
    let recipe = "os-build/archlinux/PKGBUILD";
    let text = fs::read_to_string(repository().join(recipe))
        .unwrap_or_else(|error| panic!("read {recipe}: {error}"));
    let mut installed = BTreeSet::new();
    for line in text.lines() {
        let Some((_, command)) = line.split_once("install -Dm") else {
            continue;
        };
        let source = command
            .split_whitespace()
            .nth(1)
            .unwrap_or_else(|| panic!("no source: {line}"))
            .trim_matches('"');
        // What the build leaves.
        if source.starts_with("target/") {
            continue;
        }
        // The loop over the default pages.
        for page in ["404.html", "503.html"] {
            installed.insert(source.replace("$file", page));
        }
    }
    assert!(
        installed.contains("os-build/config.toml"),
        "the configuration file of the packages: {installed:?}"
    );
    for source in installed {
        assert!(
            repository().join(&source).is_file(),
            "{recipe} installs {source}, which the repository does not have"
        );
    }
}

/// The Arch recipe turns the `lto` option of `makepkg` off. With it, gcc leaves nothing but
/// its own bitcode in the C libraries that Cargo builds, and the link of `sozu` fails at the
/// end of the build: `undefined symbol: _rjem_realloc`. `/etc/makepkg.conf` turns it on.
///
/// TO SEE THIS RED: remove the `options=` line, as the recipe was up to 2.3.8.
#[test]
fn the_arch_recipe_turns_off_the_link_time_optimisation_of_gcc() {
    let recipe = "os-build/archlinux/PKGBUILD";
    let text = fs::read_to_string(repository().join(recipe))
        .unwrap_or_else(|error| panic!("read {recipe}: {error}"));
    let options: Vec<String> = recipe_lines(&text)
        .iter()
        .filter_map(|line| line.strip_prefix("options=(")?.strip_suffix(')'))
        .flat_map(|options| options.split_whitespace())
        .map(|option| option.trim_matches(['\'', '"']).to_owned())
        .collect();
    assert!(
        options.iter().any(|option| option == "!lto"),
        "{recipe} must have `options=('!lto')`, and has {options:?}"
    );
}

/// The saved state belongs to Sōzu, not to the RPM. With a file in its payload, each
/// upgrade or reinstallation of the package puts the empty `state.json` of the build over
/// it, and the next start serves nothing. `%ghost %config(noreplace)` keeps the file on an
/// upgrade from a package that installed it, on a reinstallation and on a removal.
///
/// TO SEE THIS RED: let `%files` have `%{_sharedstatedir}/%{name}` alone, as up to 2.3.8.
#[test]
fn the_rpm_does_not_install_over_the_saved_state() {
    let spec = "os-build/linux-rpm/sozu.spec";
    let text = fs::read_to_string(repository().join(spec))
        .unwrap_or_else(|error| panic!("read {spec}: {error}"));
    let (_, files) = text.split_once("\n%files\n").expect("a %files section");
    let state: Vec<String> = recipe_lines(files)
        .into_iter()
        .filter(|line| line.contains("%{_sharedstatedir}"))
        .collect();
    assert_eq!(
        state,
        [
            "%dir %{_sharedstatedir}/%{name}",
            "%ghost %config(noreplace) %attr(0600,root,root) \
             %{_sharedstatedir}/%{name}/state.json",
        ],
        "{spec} must own the saved state without a content for it"
    );
}

/// A step of `ci.yml` runs ignored tests of each file of `crates/bin/tests/` that
/// has one. `cargo test` skips such a test unless it is asked for. A step may choose
/// among the tests of a file, and this test does not say which ones it runs.
///
/// TO SEE THIS RED: take the line of `events_socket_e2e` out of
/// `.github/workflows/ci.yml`, where it was missing until 2.4.0.
#[test]
fn ci_runs_every_test_file_with_an_ignored_test() {
    let workflow = fs::read_to_string(repository().join(".github/workflows/ci.yml"))
        .expect("read the CI workflow");
    // The commands that run ignored tests: `--test <name>` of `cargo test`, or the
    // executable that a job without Cargo gets as `$<NAME>_EXE`.
    let commands: Vec<&str> = workflow
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter(|line| line.contains("--ignored") || line.contains("--include-ignored"))
        .filter(|line| !line.contains("--list"))
        .collect();
    let mut ignored = 0;
    for entry in fs::read_dir(repository().join("crates/bin/tests")).expect("the test directory") {
        let path = entry.expect("an entry of the test directory").path();
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read a test file");
        if !text
            .lines()
            .any(|line| line.trim_start().starts_with("#[ignore"))
        {
            continue;
        }
        ignored += 1;
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("the name of a test file");
        let executable = format!("\"${}_EXE\"", name.to_uppercase());
        assert!(
            commands.iter().any(|command| {
                command.contains(&format!("--test {name} ")) || command.contains(&executable)
            }),
            "no step of ci.yml runs the ignored tests of {name}"
        );
    }
    assert!(ignored > 0, "the test files with an ignored test");
}

/// Whether a `cargo build` with these arguments has `feature`, one of the default
/// features: they are on, or it is named. Quotes may hold a list with spaces, which
/// is several arguments here.
fn builds_feature(arguments: &[String], feature: &str) -> bool {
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
        if list
            .split([',', ' ', '"', '\''])
            .any(|name| name == feature)
        {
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
        assert_eq!(builds_feature(&builds[0], "simd"), has_simd, "{recipe}");
    }

    for recipe in RECIPES {
        let text = fs::read_to_string(repository().join(recipe))
            .unwrap_or_else(|error| panic!("read {recipe}: {error}"));
        let builds = cargo_builds(&text);
        assert!(!builds.is_empty(), "{recipe} must build Sōzu");
        for arguments in builds {
            assert!(
                builds_feature(&arguments, "simd"),
                "{recipe} must build with `simd`, or the package scans HTTP/1 heads byte by \
                 byte: cargo build {}",
                arguments.join(" ")
            );
        }
    }
}

/// The features of the connector and exporter commands that a package can have.
const COMMANDS: [&str; 4] = [
    "connector-pki",
    "connector-pulsar",
    "exporter-prometheus",
    "exporter-pulsar",
];

/// The `cargo build` commands that a shell recipe runs for `provider`. `Err` when the
/// recipe fails.
fn shell_builds(recipe: &str, provider: &str) -> Result<Vec<Vec<String>>, String> {
    shell_commands(recipe, provider).map(|commands| cargo_builds(&commands))
}

/// What writes the licence texts of a package.
const LICENCE_SCRIPT: &str = "python3 os-build/third_party_licenses.py";

/// The commands that a shell recipe runs for `provider`, one per line: its last `case`
/// before the build, up to the end of the build or of the call of [`LICENCE_SCRIPT`]
/// after it, run by `sh` with a `cargo` and a `python3` that print their arguments.
fn shell_commands(recipe: &str, provider: &str) -> Result<String, String> {
    let script = recipe
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
        .replace("\\\n", " ");
    let build = script.find("cargo build").expect("a recipe builds Sōzu");
    let start = script[..build]
        .rfind("case ")
        .expect("a recipe chooses the features of its provider");
    let last = script[build..]
        .find(LICENCE_SCRIPT)
        .map_or(build, |length| build + length);
    let end = script[last..]
        .find('\n')
        .map_or(script.len(), |length| last + length);
    let output = Command::new("sh")
        .arg("-euc")
        .arg(format!(
            "cargo() {{ echo \"cargo $*\"; }}\npython3() {{ echo \"python3 $*\"; }}\n\
             mkdir() {{ :; }}\ncp() {{ :; }}\n{}",
            &script[start..end]
        ))
        // The name of the provider in each recipe, then what else the build reads.
        .env("CRYPTO_PROVIDER", provider)
        .env("_crypto_provider", provider)
        .env("PROVIDER", provider)
        .env("TARGET", "x86_64-unknown-linux-gnu")
        .output()
        .expect("run sh");
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

/// The builds of the RPM spec, each with the provider of its `%if %{with …}`.
fn spec_builds(spec: &str) -> Vec<(String, Vec<Vec<String>>)> {
    spec_commands(spec)
        .into_iter()
        .map(|(provider, commands)| (provider, cargo_builds(&commands)))
        .collect()
}

/// The commands of each `%if %{with …}` of the RPM spec that builds, with its provider.
fn spec_commands(spec: &str) -> Vec<(String, String)> {
    spec.split("\n%if %{with ")
        .skip(1)
        .filter_map(|block| {
            let (condition, rest) = block.split_once("}\n")?;
            let (body, _) = rest.split_once("\n%endif")?;
            (!cargo_builds(body).is_empty()).then(|| (condition.replace('_', "-"), body.to_owned()))
        })
        .collect()
}

/// The lines of a recipe, comments left out, continued lines joined, spaces reduced.
fn recipe_lines(recipe: &str) -> Vec<String> {
    recipe
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
        .replace("\\\n", " ")
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

/// The value of each `provider:` key of a workflow, comments left out.
fn matrix_providers(workflow: &str) -> Vec<&str> {
    workflow
        .lines()
        .filter_map(|line| {
            let key = line.trim_start().trim_start_matches("- ");
            let value = key.strip_prefix("provider:")?;
            value.split(" #").next().map(str::trim)
        })
        .collect()
}

/// No archive of a release is built with `fips`, whose publication is held:
/// sozu-proxy/sozu#2195. The workflow has no cell with it, its build refuses it, and the
/// number of archives it waits for is the number of its cells.
///
/// TO SEE THIS RED, each measured on 2026-12-28: put back a `provider: fips` cell (`a
/// release must have no fips archive`), or `crypto-aws-lc-rs | fips)` in the build step
/// (`the release build must refuse fips`), or `-ne 10` in the count
/// (`the release must wait for its 8 archives`).
#[test]
fn no_release_archive_is_built_with_fips() {
    let text = fs::read_to_string(repository().join(RELEASE_WORKFLOW))
        .unwrap_or_else(|error| panic!("read {RELEASE_WORKFLOW}: {error}"));
    assert_eq!(
        matrix_providers("- provider: fips  # held\n  provider: crypto-ring\n# provider: x"),
        ["fips", "crypto-ring"]
    );
    let providers = matrix_providers(&text);
    for published in ["crypto-aws-lc-rs", "crypto-ring", "crypto-openssl"] {
        assert!(
            providers.contains(&published),
            "a release must have {published} archives: {providers:?}"
        );
    }
    assert!(
        !providers.iter().any(|provider| provider.contains("fips")),
        "a release must have no fips archive: {providers:?}"
    );
    assert!(
        shell_builds(&text, "fips").is_err(),
        "the release build must refuse fips"
    );
    let cells = providers.len();
    assert!(
        text.contains(&format!("[ \"${{count}}\" -ne {cells} ]")),
        "the release must wait for its {cells} archives"
    );
}

/// A recipe builds the connector and exporter commands with aws-lc-rs, in FIPS mode
/// or not, and none of them with ring or OpenSSL. No recipe builds those that a default
/// build does not have, `sozu connector acme`, `sozu connector issuer` and `sozu connector
/// token`. The shell recipes refuse a provider they do not know.
///
/// TO SEE THIS RED, each measured on 2026-12-28: take `connector-pki` out of any of
/// the four recipes (`Dockerfile with crypto-aws-lc-rs: connector-pki`), or add it to
/// the ring build of one (`os-build/linux-rpm/sozu.spec with crypto-ring:
/// connector-pki`). Measured on 2026-12-31: add `connector-acme` to a recipe
/// (``Dockerfile with crypto-aws-lc-rs: no package has `connector-acme` ``), and on
/// 2027-01-01 `connector-admin`, then `connector-http`.
#[test]
fn the_aws_lc_rs_packages_alone_have_the_connector_and_exporter_commands() {
    for recipe in RECIPES {
        let text = fs::read_to_string(repository().join(recipe))
            .unwrap_or_else(|error| panic!("read {recipe}: {error}"));
        let builds = if recipe.ends_with(".spec") {
            spec_builds(&text)
        } else {
            assert!(
                shell_builds(&text, "crypto-unknown").is_err(),
                "{recipe} must refuse a provider it does not know"
            );
            let mut providers = vec!["crypto-aws-lc-rs", "crypto-ring", "crypto-openssl"];
            // `no_release_archive_is_built_with_fips` holds that one to refuse it.
            if recipe != RELEASE_WORKFLOW {
                providers.push("fips");
            }
            providers
                .into_iter()
                .map(|provider| {
                    let builds = shell_builds(&text, provider)
                        .unwrap_or_else(|error| panic!("{recipe} with {provider}: {error}"));
                    (provider.to_owned(), builds)
                })
                .collect()
        };
        // The spec and the release archives have no FIPS build.
        let expected = if ["Dockerfile", "os-build/archlinux/PKGBUILD"].contains(&recipe) {
            4
        } else {
            3
        };
        assert_eq!(builds.len(), expected, "{recipe}: {builds:?}");
        assert_eq!(
            cargo_builds(&text).len(),
            if recipe.ends_with(".spec") {
                builds.len()
            } else {
                1
            },
            "{recipe} has a build that this test does not read"
        );
        for (provider, builds) in builds {
            assert_eq!(builds.len(), 1, "{recipe} with {provider} is one build");
            assert!(
                builds_feature(&builds[0], &provider),
                "{recipe} must build {provider}: {builds:?}"
            );
            let aws_lc_rs = ["crypto-aws-lc-rs", "fips"].contains(&provider.as_str());
            for command in COMMANDS {
                assert_eq!(
                    builds_feature(&builds[0], command),
                    aws_lc_rs,
                    "{recipe} with {provider}: {command}"
                );
            }
            for feature in ["connector-acme", "connector-admin", "connector-http"] {
                assert!(
                    !builds_feature(&builds[0], feature),
                    "{recipe} with {provider}: no package has `{feature}`"
                );
            }
        }
    }
}

/// What the test above cannot see, because it chooses the provider and replaces
/// `cargo`, held as exact lines, each in its part of the recipe:
///
/// - the Docker image, the RPM and the Arch package have aws-lc-rs by default;
/// - each recipe builds the zlib of the locked `libz-sys`, which the Pulsar commands
///   need, and not the one of the build machine;
/// - `release.yml` gives the provider of the cell to its build, and the commands that
///   it built to the `SOURCE.txt` of the archive.
///
/// TO SEE THIS RED, each measured on 2026-12-28: change the default provider of the
/// `Dockerfile`, the spec or the `PKGBUILD` to ring; write `LIBZ_SYS_STATIC=10`, or
/// take `export` off its line in the spec or the `PKGBUILD`; in `release.yml`, take
/// `id`, `PROVIDER` or `LIBZ_SYS_STATIC` out of the build step, or `COMMANDS` out of the
/// next one, or do not write `commands` to `GITHUB_OUTPUT`. Each names the recipe and
/// the line, the first one `ARG CRYPTO_PROVIDER=crypto-aws-lc-rs`.
#[test]
fn every_package_recipe_sets_its_provider_and_its_zlib() {
    for (recipe, from, to, required) in [
        (
            "Dockerfile",
            "",
            "cargo build",
            &[
                "ARG CRYPTO_PROVIDER=crypto-aws-lc-rs",
                "ENV AWS_LC_SYS_USE_SYSTEM=0 AWS_LC_FIPS_SYS_USE_SYSTEM=0 LIBZ_SYS_STATIC=1",
            ][..],
        ),
        (
            "os-build/archlinux/PKGBUILD",
            "",
            "cargo build",
            &[
                "_crypto_provider='crypto-aws-lc-rs'",
                "export AWS_LC_SYS_USE_SYSTEM=0 AWS_LC_FIPS_SYS_USE_SYSTEM=0 LIBZ_SYS_STATIC=1",
            ],
        ),
        (
            "os-build/linux-rpm/sozu.spec",
            "",
            "cargo build",
            &["%bcond crypto_aws_lc_rs 1", "export LIBZ_SYS_STATIC=1"],
        ),
        (
            ".github/workflows/release.yml",
            "- name: Build sozu (release)",
            "cargo build",
            &[
                "id: build",
                "PROVIDER: ${{ matrix.provider }}",
                "LIBZ_SYS_STATIC: '1'",
            ],
        ),
        (
            ".github/workflows/release.yml",
            "cargo build",
            "- name: ",
            &["echo \"commands=${commands}\" >> \"${GITHUB_OUTPUT}\""],
        ),
        (
            ".github/workflows/release.yml",
            "- name: Stage tarball contents",
            "- name: ",
            &["COMMANDS: ${{ steps.build.outputs.commands }}"],
        ),
    ] {
        let text = fs::read_to_string(repository().join(recipe))
            .unwrap_or_else(|error| panic!("read {recipe}: {error}"));
        let script = text
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n")
            .replace("\\\n", " ");
        let part = script
            .split_once(from)
            .and_then(|(_, rest)| rest.split_once(to))
            .unwrap_or_else(|| panic!("{recipe} must have `{from}`, then `{to}`"))
            .0;
        let lines: Vec<String> = part
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        for line in required {
            assert!(
                lines.iter().any(|found| found == line),
                "{recipe} must have, between `{from}` and `{to}`: {line}"
            );
        }
    }
}

/// Every package ships the licence texts of what its binary links, beside the AGPL and the
/// LGPL. The script that writes them gets the features and the target of the build, in the
/// recipe of each provider, and is not called for `fips`.
///
/// TO SEE THIS RED, each measured on 2026-12-28 and for each recipe: change the features of
/// the script (`Dockerfile with crypto-ring must give the script the features of the
/// build`), take its call out (`Dockerfile with crypto-aws-lc-rs must write the licence
/// texts once`), take out the line that ships the file (`Dockerfile must have: COPY
/// --from=builder …`), or take `--require-complete` out of the Dockerfile or `release.yml`
/// (`--require-complete is for what the project publishes`).
#[test]
fn every_package_ships_the_licence_texts_of_what_it_links() {
    for (recipe, output, shipped) in [
        (
            "Dockerfile",
            "target/licenses/THIRD-PARTY-LICENSES.txt",
            &["COPY --from=builder /usr/src/sozu/target/licenses/ /usr/share/licenses/sozu/"][..],
        ),
        (
            "os-build/archlinux/PKGBUILD",
            "target/THIRD-PARTY-LICENSES.txt",
            &[
                "install -Dm644 \"LICENSE\" \"$pkgdir/usr/share/licenses/${pkgname}/LICENSE\"",
                "install -Dm644 \"crates/command/LICENSE-LGPL3\" \
                 \"$pkgdir/usr/share/licenses/${pkgname}/LICENSE-LGPL3\"",
                "[ \"${_crypto_provider}\" = fips ] || install -Dm644 \
                 \"target/THIRD-PARTY-LICENSES.txt\" \
                 \"$pkgdir/usr/share/licenses/${pkgname}/THIRD-PARTY-LICENSES.txt\"",
            ],
        ),
        (
            "os-build/linux-rpm/sozu.spec",
            "target/THIRD-PARTY-LICENSES.txt",
            &[
                "install -m 644 crates/command/LICENSE-LGPL3 \
                 %{buildroot}%{_licensedir}/%{name}/LICENSE-LGPL3",
                "install -m 644 target/THIRD-PARTY-LICENSES.txt \
                 %{buildroot}%{_licensedir}/%{name}/THIRD-PARTY-LICENSES.txt",
                "%license %{_licensedir}/%{name}/LICENSE",
                "%license %{_licensedir}/%{name}/LICENSE-LGPL3",
                "%license %{_licensedir}/%{name}/THIRD-PARTY-LICENSES.txt",
            ],
        ),
        (
            RELEASE_WORKFLOW,
            "THIRD-PARTY-LICENSES.txt",
            &[
                "cp LICENSE \"${STAGE}/LICENSE-AGPL3\"",
                "cp crates/command/LICENSE-LGPL3 \"${STAGE}/LICENSE-LGPL3\"",
                "cp THIRD-PARTY-LICENSES.txt \"${STAGE}/THIRD-PARTY-LICENSES.txt\"",
            ],
        ),
    ] {
        let text = fs::read_to_string(repository().join(recipe))
            .unwrap_or_else(|error| panic!("read {recipe}: {error}"));
        let lines = recipe_lines(&text);
        for line in shipped {
            assert!(
                lines.iter().any(|found| found == line),
                "{recipe} must have: {line}"
            );
        }
        if recipe == "Dockerfile" {
            let copy = "cp LICENSE crates/command/LICENSE-LGPL3 target/licenses/ &&";
            assert!(
                lines.iter().any(|line| line.contains(copy)),
                "{recipe} must have: {copy}"
            );
        }

        let commands = if recipe.ends_with(".spec") {
            spec_commands(&text)
        } else {
            let mut providers = vec!["crypto-aws-lc-rs", "crypto-ring", "crypto-openssl"];
            if recipe != RELEASE_WORKFLOW {
                providers.push("fips");
            }
            providers
                .into_iter()
                .map(|provider| {
                    let commands = shell_commands(&text, provider)
                        .unwrap_or_else(|error| panic!("{recipe} with {provider}: {error}"));
                    (provider.to_owned(), commands)
                })
                .collect()
        };
        assert!(commands.len() >= 3, "{recipe}: {commands:?}");
        for (provider, commands) in commands {
            let scripts: Vec<Vec<&str>> = commands
                .lines()
                .filter_map(|line| line.strip_prefix(LICENCE_SCRIPT))
                .map(|arguments| arguments.split_whitespace().collect())
                .collect();
            if provider == "fips" {
                assert!(
                    scripts.is_empty(),
                    "{recipe} with fips must not call the script, which refuses it"
                );
                continue;
            }
            assert_eq!(
                scripts.len(),
                1,
                "{recipe} with {provider} must write the licence texts once: {commands}"
            );
            // The toolchain of a distribution can lack the document of its library: a warning
            // there, and an error in what the project publishes.
            assert_eq!(
                scripts[0].contains(&"--require-complete"),
                ["Dockerfile", RELEASE_WORKFLOW].contains(&recipe),
                "{recipe} with {provider}: --require-complete is for what the project publishes"
            );
            let builds = cargo_builds(&commands);
            let build: Vec<&str> = builds[0].iter().map(String::as_str).collect();
            for (flag, name) in [("--features", "features"), ("--target", "target")] {
                assert_eq!(
                    value_of(&scripts[0], flag),
                    value_of(&build, flag),
                    "{recipe} with {provider} must give the script the {name} of the build"
                );
            }
            assert_eq!(
                value_of(&scripts[0], "--output"),
                Some(output),
                "{recipe} with {provider} must write the file that it ships"
            );
        }
    }
}

/// The value of `flag` among the arguments of a command.
fn value_of<'a>(arguments: &[&'a str], flag: &str) -> Option<&'a str> {
    let at = arguments.iter().position(|word| *word == flag)?;
    arguments.get(at + 1).copied()
}
