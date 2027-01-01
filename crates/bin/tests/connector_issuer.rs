//! `sozu connector issuer` works where there is no Sōzu: without its configuration, and
//! without a main process.
//!
//! The test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`). What the commands do is tested in
//! `crates/connectors/issuer/tests/`.

// Each of the two features adds the command, and `required-features` would ask for both.
#![cfg(any(feature = "connector-admin", feature = "connector-http"))]

use std::{
    path::Path,
    process::{Command, Output},
};

fn issuer(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sozu"))
        // A configuration that does not exist, and no default one either.
        .args(["--config", "/nonexistent/sozu.toml"])
        .args(["connector", "issuer", "--state", "state"])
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
