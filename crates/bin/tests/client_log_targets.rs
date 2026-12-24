//! A `sozu` command does not open the log targets of the proxy.
//!
//! `log_target` and `access_logs_target` say where the proxy writes. Up to
//! 2.3.8 every command opened them too, before it even connected: `sozu
//! status` typed by root created a missing `file://` log file as root, mode
//! `0644`, in a directory that may belong to the account the proxy runs as,
//! and followed a symbolic link found at the path, creating its target with
//! root's rights. A command now logs to its standard output, and `sozu config
//! check`, whose job is to read the configuration, reads the two targets
//! without opening them.
//!
//! Each test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`) against a
//! configuration whose command socket does not exist: `config check` never
//! connects, and `status` fails to, which is after the point where it used to
//! open the log targets. No proxy, no port, a fraction of a second: not
//! `#[ignore]`d.

use std::{
    fs,
    os::unix::fs::symlink,
    path::Path,
    process::{Command, Output},
};

/// A configuration whose two log targets are files under `directory/logs`.
fn write_config(directory: &Path) -> String {
    let logs = directory.join("logs");
    fs::create_dir(&logs).expect("create the log directory");
    write_config_with(
        directory,
        &format!("file://{}/sozu.log", logs.display()),
        &format!("file://{}/access.log", logs.display()),
    )
}

/// A configuration with these two log targets.
fn write_config_with(directory: &Path, log_target: &str, access_logs_target: &str) -> String {
    let config = directory.join("config.toml");
    fs::write(
        &config,
        format!(
            r#"
log_level = "info"
log_target = "{log_target}"
access_logs_target = "{access_logs_target}"
command_socket = "{directory}/sozu.sock"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 1
max_connections = 500
buffer_size = 16393
activate_listeners = true
"#,
            directory = directory.display(),
        ),
    )
    .expect("write the configuration");
    config.to_str().expect("utf-8 path").to_owned()
}

fn sozu(config: &str, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args(["--config", config])
        .args(arguments)
        .output()
        .expect("run sozu")
}

fn entries(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .expect("read the directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// `sozu status` with no proxy to answer: it fails, and it has created
/// neither log file. Its own logger is on its standard output.
///
/// TO SEE THIS RED: in `ctl` (`crates/bin/src/ctl/mod.rs`), call
/// `setup_logging_with_config` for every command, as releases up to 2.3.8
/// did. Measured: `the log directory holds ["access.log", "sozu.log"]`.
#[test]
fn a_command_creates_no_log_file() {
    let directory = tempfile::tempdir().expect("tempdir");
    let config = write_config(directory.path());

    let output = sozu(&config, &["status"]);

    assert!(
        !output.status.success(),
        "no proxy listens on the command socket: the command must fail"
    );
    let logs = entries(&directory.path().join("logs"));
    assert!(
        logs.is_empty(),
        "the log directory holds {logs:?}: a command must not create the proxy's log files"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Logs will be sent to stdout"),
        "the command's logger must be on its standard output, got: {stdout}"
    );
    assert!(
        !stdout.contains("file://"),
        "the command must not name a log file as its target, got: {stdout}"
    );
}

/// A symbolic link at the path of a log file is left alone: the command
/// neither creates the file it points to nor writes through it.
///
/// TO SEE THIS RED: the same change as for `a_command_creates_no_log_file`.
/// Measured: `the command created the target of the dangling link`.
#[test]
fn a_command_follows_no_link_at_a_log_path() {
    let directory = tempfile::tempdir().expect("tempdir");
    let config = write_config(directory.path());
    let elsewhere = directory.path().join("elsewhere");
    fs::create_dir(&elsewhere).expect("create the other directory");
    let dangling = elsewhere.join("created-through-the-link");
    let existing = elsewhere.join("someone-else.txt");
    fs::write(&existing, b"line its owner wrote\n").expect("write the existing file");
    symlink(&dangling, directory.path().join("logs/sozu.log")).expect("plant the dangling link");
    symlink(&existing, directory.path().join("logs/access.log")).expect("plant the link");

    let output = sozu(&config, &["status"]);

    assert!(
        !output.status.success(),
        "no proxy listens on the command socket: the command must fail"
    );
    assert!(
        !dangling.exists(),
        "the command created the target of the dangling link"
    );
    assert_eq!(
        fs::read(&existing).expect("read the existing file"),
        b"line its owner wrote\n",
        "the file behind the link must be as its owner left it"
    );
    assert_eq!(
        entries(&directory.path().join("logs")),
        ["access.log", "sozu.log"],
        "the two links are still there, and nothing else"
    );
}

/// `sozu config check` finds the configuration valid and has created neither
/// log file: it reads the two targets, it does not open them.
///
/// TO SEE THIS RED: the same change as for `a_command_creates_no_log_file`.
/// Measured: `the log directory holds ["access.log", "sozu.log"]`.
#[test]
fn config_check_creates_no_log_file() {
    let directory = tempfile::tempdir().expect("tempdir");
    let config = write_config(directory.path());

    let output = sozu(&config, &["config", "check"]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("Configuration file is valid"),
        "the configuration is valid, got: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let logs = entries(&directory.path().join("logs"));
    assert!(
        logs.is_empty(),
        "the log directory holds {logs:?}: a check must not create the proxy's log files"
    );
}

/// An access log in a directory that does not exist stops the proxy at its
/// start. `config check` refuses the configuration beforehand, with or
/// without `--json`, names the target, and creates nothing.
///
/// TO SEE THIS RED: remove the call to `check_log_targets` from `ctl`
/// (`crates/bin/src/ctl/mod.rs`). Measured: `config check accepted an access log
/// the proxy cannot create`.
#[test]
fn config_check_refuses_an_access_log_no_account_can_create() {
    for arguments in [&["config", "check"][..], &["--json", "config", "check"]] {
        let directory = tempfile::tempdir().expect("tempdir");
        let missing = directory.path().join("missing");
        let target = format!("file://{}/access.log", missing.display());
        let config = write_config_with(directory.path(), "stdout", &target);

        let output = sozu(&config, arguments);

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && !stdout.contains("Configuration file is valid"),
            "config check accepted an access log the proxy cannot create ({arguments:?}): {stdout}"
        );
        assert!(
            stderr.contains(&format!("could not open log file {target}")),
            "the error names the target ({arguments:?}), got: {stderr}"
        );
        assert!(
            !missing.exists(),
            "the check created the directory of the log file"
        );
    }
}

/// An access log sent to a collector named without its port stops the proxy at
/// its start: `config check` refuses it, and says how to write it.
///
/// TO SEE THIS RED: in `parse_target` (`crates/command/src/logging/logs.rs`),
/// take a `tcp://` target as it is. Measured: `config check accepted a
/// collector without a port`.
#[test]
fn config_check_refuses_a_collector_without_a_port() {
    let directory = tempfile::tempdir().expect("tempdir");
    let config = write_config_with(directory.path(), "stdout", "tcp://collector");

    let output = sozu(&config, &["config", "check"]);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "config check accepted a collector without a port: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        stderr.contains("tcp://collector") && stderr.contains("tcp://<host>:<port>"),
        "the error names the target and its form, got: {stderr}"
    );
}

/// A `log_target` the proxy cannot use does not stop it: its logs go to its
/// standard output. `config check` says so and still finds the configuration
/// valid.
///
/// TO SEE THIS RED: make `check_log_targets` return the error of the
/// `log_target` (`check_target(&config.log_target)?`). Measured: `a
/// log_target the proxy replaces by its standard output is not an error`.
#[test]
fn config_check_warns_of_a_log_target_the_proxy_replaces() {
    let directory = tempfile::tempdir().expect("tempdir");
    let target = format!("file://{}/missing/sozu.log", directory.path().display());
    let config = write_config_with(directory.path(), &target, "stdout");

    let output = sozu(&config, &["config", "check"]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("Configuration file is valid"),
        "a log_target the proxy replaces by its standard output is not an error: {stdout}{stderr}"
    );
    assert!(
        stderr.contains(&format!("could not open log file {target}"))
            && stderr.contains("defaulting to stdout"),
        "the check says what the proxy will do, got: {stderr}"
    );
    assert!(
        !directory.path().join("missing").exists(),
        "the check created the directory of the log file"
    );
}
