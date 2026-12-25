//! What the loader finds to say about a configuration it accepts is told once:
//! in the logs of the proxy when it starts, on the standard error of `sozu
//! config check`, and by no other command.
//!
//! The configuration says where to log and at which level, so it is read
//! before the logger starts. Up to 2.3.8 its warnings went to a logger that
//! was not started, which drops them: only a `sozu reload --file` on a running
//! proxy showed them.
//!
//! Each test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`). The start
//! stops by itself on a PID file it cannot create, right after its logger is
//! up: no worker, no port, a fraction of a second, so not `#[ignore]`d.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

/// What the configuration below makes the loader say: a warning of the whole
/// file, one of a listener and one of a frontend.
const WARNINGS: [&str; 3] = [
    "evict_on_queue_full enabled with a capacity of 50 sessions",
    "HTTPS listener 127.0.0.1:8443: client_auth is \"none\"",
    "HSTS max_age = 60s on frontend app/app.test is below 1 day",
];

fn write_config(directory: &Path) -> String {
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../lib/assets");
    let config = directory.join("config.toml");
    fs::write(
        &config,
        format!(
            r#"
log_level = "info"
log_target = "stdout"
command_socket = "{directory}/sozu.sock"
pid_file_path = "{directory}/missing/sozu.pid"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 1
max_connections = 50
evict_on_queue_full = true
buffer_size = 16393

[[listeners]]
protocol = "https"
address = "127.0.0.1:8443"
client_auth = "none"
client_ca_certificates = ["{directory}/ca.pem"]

[clusters.app]
protocol = "http"
backends = []
[[clusters.app.frontends]]
address = "127.0.0.1:8443"
hostname = "app.test"
certificate = "{assets}/certificate.pem"
key = "{assets}/key.pem"
hsts = {{ enabled = true, max_age = 60 }}
"#,
            directory = directory.display(),
            assets = assets.display(),
        ),
    )
    .expect("write the configuration");
    config.to_str().expect("utf-8 path").to_owned()
}

fn sozu(config: &str, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sozu"))
        .env_remove("RUST_LOG")
        .args(["--config", config])
        .args(arguments)
        .output()
        .expect("run sozu")
}

/// The lines of `output` that hold each of [`WARNINGS`].
fn lines_with_a_warning(output: &[u8]) -> Vec<Vec<String>> {
    let output = String::from_utf8_lossy(output);
    WARNINGS
        .iter()
        .map(|warning| {
            output
                .lines()
                .filter(|line| line.contains(warning))
                .map(ToOwned::to_owned)
                .collect()
        })
        .collect()
}

/// TO SEE THIS RED: call `Config::load_from_path` in `begin_main_process`
/// (`crates/bin/src/command/mod.rs`), as releases up to 2.3.8. Measured: `the
/// start logs each warning once`, with no line at all.
#[test]
fn the_start_logs_the_warnings_of_the_configuration() {
    let directory = tempfile::tempdir().expect("tempdir");
    let config = write_config(directory.path());

    let output = sozu(&config, &["start"]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("could not create pid file"),
        "the start stops on the PID file it cannot create: {stdout}{stderr}"
    );
    for (warning, lines) in WARNINGS
        .iter()
        .zip(lines_with_a_warning(output.stdout.as_slice()))
    {
        assert_eq!(
            lines.len(),
            1,
            "the start logs each warning once ({warning}): {stdout}"
        );
        assert!(
            lines[0].contains("WARN") && lines[0].contains("MAIN"),
            "the warning is a line of the logger of the main process, got: {}",
            lines[0]
        );
    }
}

/// A warning is not an error: the configuration stays valid, and the standard
/// output holds the verdict alone.
///
/// TO SEE THIS RED: remove the loop over `warnings` from `ctl`
/// (`crates/bin/src/ctl/mod.rs`). Measured: `the check tells each warning
/// once`, with an empty standard error.
#[test]
fn config_check_tells_the_warnings_of_the_configuration() {
    for arguments in [&["config", "check"][..], &["--json", "config", "check"]] {
        let directory = tempfile::tempdir().expect("tempdir");
        let config = write_config(directory.path());

        let output = sozu(&config, arguments);

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("Configuration file is valid"),
            "a configuration with warnings is valid ({arguments:?}): {stdout}{stderr}"
        );
        for (warning, lines) in WARNINGS
            .iter()
            .zip(lines_with_a_warning(output.stderr.as_slice()))
        {
            assert_eq!(
                lines.len(),
                1,
                "the check tells each warning once ({warning}, {arguments:?}): {stderr}"
            );
            assert!(
                lines[0].starts_with("warning: "),
                "the line says what it is, got: {}",
                lines[0]
            );
        }
        assert!(
            lines_with_a_warning(output.stdout.as_slice())
                .concat()
                .is_empty(),
            "the standard output holds no warning ({arguments:?}): {stdout}"
        );
    }
}

/// A command that only reads the file to find the socket says nothing of it.
///
/// TO SEE THIS RED: print the warnings for every command in `ctl`
/// (`crates/bin/src/ctl/mod.rs`).
#[test]
fn another_command_says_nothing_of_the_configuration() {
    let directory = tempfile::tempdir().expect("tempdir");
    let config = write_config(directory.path());

    let output = sozu(&config, &["status"]);

    assert!(
        !output.status.success(),
        "no proxy listens on the command socket: the command must fail"
    );
    for stream in [&output.stdout, &output.stderr] {
        assert!(
            lines_with_a_warning(stream).concat().is_empty(),
            "the command repeats a warning of the configuration: {}",
            String::from_utf8_lossy(stream)
        );
    }
}
