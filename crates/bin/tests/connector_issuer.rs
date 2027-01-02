//! `sozu connector issuer` and `sozu connector token` work where there is no Sōzu: without its
//! configuration, and without a main process.
//!
//! The test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`). What the commands do is tested in
//! `crates/connectors/issuer/tests/`.

// Each of the two features adds the command, and `required-features` would ask for both.
#![cfg(any(feature = "connector-admin", feature = "connector-http"))]

use std::{
    path::Path,
    process::{Command, Output},
};

/// Signed with a key that nobody kept.
const REQUEST: &str = "\
-----BEGIN CERTIFICATE REQUEST-----
MIHKMHICAQAwEDEOMAwGA1UEAwwFbGItMDMwWTATBgcqhkjOPQIBBggqhkjOPQMB
BwNCAAQmmUbRGPsPw9WGE0MxyFE1pacKX9Oi5esRwVwRiJ2mbEmPS5KzR87sWY8c
/Jo7hqB1zhogBsEQvgoG9YqhvIAwoAAwCgYIKoZIzj0EAwIDSAAwRQIhAOsQqrXa
KD/0GcUtvOCNkpVuLkQrex4rQLsb06eTeVgQAiAxBejWV+qTbP1Aw2xFiEITyWAr
yxj6p9PRxjTYgPBpLw==
-----END CERTIFICATE REQUEST-----
";

fn issuer(directory: &Path, arguments: &[&str]) -> Output {
    connector(
        directory,
        &[&["issuer", "--state", "state"], arguments].concat(),
    )
}

fn connector(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sozu"))
        // A configuration that does not exist, and no default one either.
        .args(["--config", "/nonexistent/sozu.toml"])
        .arg("connector")
        .args(arguments)
        .env_remove("SOZU_CONFIG")
        .current_dir(directory)
        .output()
        .expect("to run sozu")
}

/// TO SEE THIS RED: remove the first `SubCmd::Connector` of `ctl` (`crates/bin/src/ctl/mod.rs`).
/// The command then wants the configuration.
#[test]
fn the_issuer_needs_no_configuration_of_sozu() {
    let directory = tempfile::tempdir().expect("a directory");

    let created = issuer(directory.path(), &["init", "--lb-cluster", "jardin"]);
    let error = String::from_utf8_lossy(&created.stderr);
    assert!(created.status.success(), "{error}");

    let shown = issuer(directory.path(), &["--json", "show"]);
    let shown: serde_json::Value = serde_json::from_slice(&shown.stdout).expect("JSON");
    assert_eq!(shown["issuer"]["lb_cluster"], "jardin");
}

/// The holder of a token is often on another machine than the issuer.
///
/// TO SEE THIS RED: leave `ConnectorCmd::Token` out of the same `SubCmd::Connector`.
#[test]
fn the_holder_of_a_token_needs_no_configuration_of_sozu() {
    let directory = tempfile::tempdir().expect("a directory");
    let good = |arguments: &[&str], of: fn(&Path, &[&str]) -> Output| {
        let said = of(directory.path(), arguments);
        let error = String::from_utf8_lossy(&said.stderr);
        assert!(said.status.success(), "{arguments:?}: {error}");
        said.stdout
    };
    let request = directory.path().join("lb-03.csr");
    std::fs::write(request, REQUEST).expect("the request");
    for line in [
        "init --lb-cluster jardin",
        "member-certificate --member lb-03 --request lb-03.csr --out lb-03",
        "client-token --client dash --member lb-03 --allow config:read:backend \
         --allow config:read:frontend --bearer --out token",
    ] {
        good(&line.split_whitespace().collect::<Vec<_>>(), issuer);
    }
    std::fs::remove_dir_all(directory.path().join("state")).expect("no issuer here");

    let line = "token attenuate --token-file token --allow config:read:backend --out less";
    good(&line.split(' ').collect::<Vec<_>>(), connector);
    let line = "--json token show --token-file less --root-key lb-03/jardin-1.pub";
    let shown = good(&line.split(' ').collect::<Vec<_>>(), connector);
    let shown: serde_json::Value = serde_json::from_slice(&shown).expect("JSON");
    assert_eq!(shown["signature"], "good");
    assert_eq!(
        shown["operations"],
        serde_json::json!(["config:read:backend"])
    );
}

/// A refusal is a sentence on the standard error, and a failure for a script.
#[test]
fn a_refusal_of_the_issuer_is_a_failure() {
    let directory = tempfile::tempdir().expect("a directory");
    let created = issuer(directory.path(), &["init", "--lb-cluster", "jardin"]);
    assert!(created.status.success());

    let refused = issuer(directory.path(), &["account", "close", "alice", "--yes"]);
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&refused.stdout), "");
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("no account `alice`"), "{error}");
}
