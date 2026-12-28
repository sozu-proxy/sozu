//! `sozu exporter prometheus` logs to the `log_target` of Sōzu's configuration.
//!
//! The test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`) with an exporter
//! that stops at its start: the test holds the port that its file names. No
//! proxy.

use std::{fs, net::TcpListener, process::Command};

/// The error is in the file, at once, and not on the standard output.
///
/// TO SEE THIS RED: remove `SubCmd::Exporter` from `runs_as_a_service`
/// (`crates/bin/src/ctl/mod.rs`).
#[test]
fn the_error_of_the_exporter_is_in_the_log_file() {
    let directory = tempfile::tempdir().expect("a directory");
    let path = |name: &str| directory.path().join(name).display().to_string();
    let (config, exporter_config, log) =
        (path("config.toml"), path("exporter.toml"), path("sozu.log"));
    let taken = TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = taken.local_addr().expect("its address").to_string();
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
        &exporter_config,
        format!(
            r#"
                listening-address = "{address}"

                [sozu]
                configuration = "{config}"
            "#
        ),
    )
    .expect("to write the configuration of the exporter");

    let output = Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args([
            "-c",
            &config,
            "exporter",
            "prometheus",
            "-e",
            &exporter_config,
        ])
        // It would take the place of `log_level`.
        .env_remove("RUST_LOG")
        .output()
        .expect("to run sozu");

    let error = "Could not execute sozu-prometheus-connector properly";
    let logged = fs::read_to_string(&log).expect("the log file");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !output.status.success(),
        "another program listens on this port, got {output:?}"
    );
    assert!(
        logged
            .lines()
            .any(|line| line.contains(error) && line.contains(&address)),
        "the log file says why the exporter stopped, got {logged:?}"
    );
    assert!(!stdout.contains(error), "got {stdout:?}");
}
