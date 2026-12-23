//! Regression guard: no package recipe installs a private key of the
//! repository.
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
