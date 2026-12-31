//! `sozu connector acme` logs to the `log_target` of Sōzu's configuration.
//!
//! The test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`) with a connector
//! that stops at its start: its file names a configuration of Sōzu that does not
//! exist. No proxy, and no port but one that the system chooses.

use std::{fs, process::Command};

/// The error is in the file, at once, and not on the standard output.
///
/// TO SEE THIS RED: remove `SubCmd::Connector` from `runs_as_a_service`
/// (`crates/bin/src/ctl/mod.rs`).
#[test]
fn the_error_of_the_connector_is_in_the_log_file() {
    let directory = tempfile::tempdir().expect("a directory");
    let path = |name: &str| directory.path().join(name).display().to_string();
    let (config, connector_config, log) = (
        path("config.toml"),
        path("connector.toml"),
        path("sozu.log"),
    );
    fs::write(
        &config,
        format!(
            r#"
                log_level = "info"
                log_target = "file://{log}"
                command_socket = "{}"
                worker_count = 1
                max_connections = 500
            "#,
            path("sozu.sock")
        ),
    )
    .expect("to write the configuration of Sōzu");
    fs::write(
        &connector_config,
        format!(
            r#"
                listening-address = "127.0.0.1:0"
                interval = 1000
                state-directory = "{}"

                [sozu]
                listener = "127.0.0.1:8443"
                configuration = "{}"

                [acme]
                directory-url = "https://127.0.0.1:1/directory"
                accept-terms-of-service = true

                [dns.rfc2136]
                server = "127.0.0.1:1"
                zones = ["example.com"]
                key-name = "sozu-acme"
                secret-file = "{}"

                [[certificates]]
                name = "example"
                domains = ["example.com"]
            "#,
            path("state"),
            path("missing.toml"),
            path("tsig.secret")
        ),
    )
    .expect("to write the configuration of the connector");

    let output = Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args(["-c", &config, "connector", "acme", "-n", &connector_config])
        // It would take the place of `log_level`.
        .env_remove("RUST_LOG")
        .output()
        .expect("to run sozu");

    let error = "Could not execute sozu-acme-connector properly";
    let logged = fs::read_to_string(&log).expect("the log file");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !output.status.success(),
        "there is no configuration of Sōzu to load, got {output:?}"
    );
    assert!(
        logged
            .lines()
            .any(|line| line.contains(error) && line.contains("missing.toml")),
        "the log file says why the connector stopped, got {logged:?}"
    );
    assert!(!stdout.contains(error), "got {stdout:?}");
}
