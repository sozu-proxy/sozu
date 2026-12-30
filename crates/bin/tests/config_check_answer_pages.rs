//! `sozu config check` compiles the custom answer pages of the configuration.
//!
//! The proxy compiles each page when it starts, and leaves out the listener or
//! the cluster that carries one it cannot compile. Up to 2.3.8 the check only
//! read the pages: it found the configuration valid, and the operator learned
//! of the missing listener from its clients.
//!
//! Each test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`). `config check`
//! binds and connects to nothing, so the addresses below are only names. No
//! proxy, no port, a fraction of a second: not `#[ignore]`d.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

/// `%RETRY_AFTER` is a value for the header of that name, not for a body.
const PLACEHOLDER_OUT_OF_PLACE: &str =
    "HTTP/1.1 429 Too Many Requests\nConnection: close\n\nretry in %RETRY_AFTER seconds\n";
/// The status line of another answer.
const STATUS_OF_ANOTHER_ANSWER: &str = "HTTP/1.1 200 OK\nConnection: close\n\nno page\n";
const NOT_A_RESPONSE: &str = "<html><body>down for maintenance</body></html>\n";

/// Run `sozu config check` on a configuration made of `entries`, whose relative
/// paths are those of `directory`.
fn config_check(directory: &Path, entries: &str, options: &[&str]) -> Output {
    let config = directory.join("config.toml");
    fs::write(
        &config,
        format!(
            r#"
log_level = "info"
log_target = "stdout"
command_socket = "{directory}/sozu.sock"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 1
max_connections = 500
buffer_size = 16393
activate_listeners = true
{entries}
"#,
            directory = directory.display(),
        ),
    )
    .expect("write the configuration");
    Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args(["--config", config.to_str().expect("utf-8 path")])
        .args(options)
        .args(["config", "check"])
        .output()
        .expect("run sozu")
}

/// Write `content` in `directory` and return its path.
fn page_file(directory: &Path, name: &str, content: &str) -> String {
    let path = directory.join(name);
    fs::write(&path, content).expect("write the page");
    path.to_str().expect("utf-8 path").to_owned()
}

/// The page of a status that compiles, with a placeholder.
fn good_page(status: u16) -> String {
    format!("HTTP/1.1 {status} Page\nConnection: close\n\nrequest %REQUEST_ID\n")
}

/// Pages that do not compile in each place a page can stand: the `answers`
/// map of an HTTP listener (two of them), an `answer_NNN` file of an HTTPS
/// one, and the `answer_503` file and the `answers` map of a cluster, TCP
/// included. The check refuses the configuration, with or without `--json`,
/// and names all of them in one run.
///
/// TO SEE THIS RED: remove the call to `check_answer_pages` from `ctl`
/// (`crates/bin/src/ctl/mod.rs`), as releases up to 2.3.8. Measured: `config
/// check accepted pages the proxy cannot compile`.
#[test]
fn config_check_names_every_page_the_start_would_refuse() {
    for options in [&[][..], &["--json"]] {
        let directory = tempfile::tempdir().expect("tempdir");
        let https_404 = page_file(directory.path(), "404.http", STATUS_OF_ANOTHER_ANSWER);
        let cluster_503 = page_file(directory.path(), "503.http", NOT_A_RESPONSE);
        let map_502 = page_file(directory.path(), "502.http", STATUS_OF_ANOTHER_ANSWER);
        let entries = format!(
            r#"
[[listeners]]
protocol = "http"
address = "127.0.0.1:8080"
[listeners.answers]
"404" = """{good_404}"""
"429" = """{PLACEHOLDER_OUT_OF_PLACE}"""
"502" = """{STATUS_OF_ANOTHER_ANSWER}"""

[[listeners]]
protocol = "https"
address = "127.0.0.1:8443"
answer_404 = "{https_404}"

[[listeners]]
protocol = "tcp"
address = "127.0.0.1:8081"

[clusters.legacy]
protocol = "http"
answer_503 = "{cluster_503}"
frontends = [{{ address = "127.0.0.1:8080", hostname = "legacy.test" }}]
backends = []

[clusters.map]
protocol = "http"
frontends = [{{ address = "127.0.0.1:8080", hostname = "map.test" }}]
backends = []
[clusters.map.answers]
"502" = "file://{map_502}"
"503" = """{good_503}"""

[clusters.tcp]
protocol = "tcp"
frontends = [{{ address = "127.0.0.1:8081" }}]
backends = []
[clusters.tcp.answers]
"503" = """{STATUS_OF_ANOTHER_ANSWER}"""
"#,
            good_404 = good_page(404),
            good_503 = good_page(503),
        );

        let output = config_check(directory.path(), &entries, options);

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && !stdout.contains("Configuration file is valid"),
            "config check accepted pages the proxy cannot compile ({options:?}): {stdout}{stderr}"
        );
        let named: Vec<&str> = stderr
            .lines()
            .filter(|line| line.contains("answer page \""))
            .collect();
        let expected = [
            r#"HTTP listener 127.0.0.1:8080: answer page "429" does not compile: template variable RETRY_AFTER is not allowed in body"#,
            r#"HTTP listener 127.0.0.1:8080: answer page "502" does not compile: unexpected status code: 200"#,
            r#"HTTPS listener 127.0.0.1:8443: answer page "404" does not compile: unexpected status code: 200"#,
            r#"cluster legacy: answer page "503" does not compile: template seems invalid or incomplete: "#,
            r#"cluster map: answer page "502" does not compile: unexpected status code: 200"#,
            r#"cluster tcp: answer page "503" does not compile: unexpected status code: 200"#,
        ];
        assert_eq!(
            named.len(),
            expected.len(),
            "the check names each page that does not compile, and no other ({options:?}): {stderr}"
        );
        for (line, expected) in named.iter().zip(expected) {
            assert!(
                line.starts_with(expected),
                "{expected:?} is named, in the order of the file's entries ({options:?}), got: {stderr}"
            );
        }
        assert!(
            stderr.contains("custom answer pages that do not compile: 6."),
            "the error counts the pages ({options:?}), got: {stderr}"
        );
    }
}

/// Pages that compile, in the same places. So does a configuration whose
/// `answer_404` file does not compile while the `answers` map names the same
/// status: the map wins, and the proxy never compiles the file.
///
/// TO SEE THIS RED: in `answer_pages` (`crates/bin/src/command/requests.rs`),
/// let the legacy `answer_503` of a cluster replace the page of the map
/// (`pages.insert`). Measured: `cluster both: answer page "503" does not
/// compile`.
#[test]
fn config_check_accepts_the_pages_the_start_accepts() {
    let directory = tempfile::tempdir().expect("tempdir");
    let good_404 = page_file(directory.path(), "404.http", &good_page(404));
    let good_502 = page_file(directory.path(), "502.http", &good_page(502));
    let shadowed = page_file(directory.path(), "shadowed.http", NOT_A_RESPONSE);
    let entries = format!(
        r#"
[[listeners]]
protocol = "http"
address = "127.0.0.1:8080"
answer_404 = "{shadowed}"
[listeners.answers]
"404" = "file://{good_404}"
"429" = """
HTTP/1.1 429 Too Many Requests
Connection: close
Retry-After: %RETRY_AFTER

later
"""

[[listeners]]
protocol = "https"
address = "127.0.0.1:8443"
answer_404 = "{good_404}"

[clusters.both]
protocol = "http"
answer_503 = "{shadowed}"
frontends = [{{ address = "127.0.0.1:8080", hostname = "both.test" }}]
backends = []
[clusters.both.answers]
"502" = "file://{good_502}"
"503" = """{good_503}"""
"#,
        good_503 = good_page(503),
    );

    let output = config_check(directory.path(), &entries, &[]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("Configuration file is valid"),
        "every page the proxy compiles is one it can compile: {stdout}{stderr}"
    );
    assert!(
        !stderr.contains("does not compile"),
        "the check names no page, got: {stderr}"
    );
}

/// A `redirect_template` the proxy cannot compile does not stop its frontend,
/// which answers the usual page of its redirect. The check names it and finds
/// the configuration valid. The template of a frontend that does not redirect
/// is never read: it is not named.
///
/// TO SEE THIS RED: remove the loop over `config.clusters` from
/// `check_answer_pages` (`crates/bin/src/ctl/mod.rs`). Measured: `the check
/// says what the proxy will do`, with an empty standard error.
#[test]
fn config_check_warns_of_a_redirect_page_the_proxy_replaces() {
    let directory = tempfile::tempdir().expect("tempdir");
    let frontend = |path: &str, redirect: &str, template: &str| {
        format!(
            r#"
[[clusters.moved.frontends]]
address = "127.0.0.1:8080"
hostname = "moved.test"
path = "{path}"
redirect = "{redirect}"
redirect_template = """{template}"""
"#
        )
    };
    let entries = [
        r#"
[[listeners]]
protocol = "http"
address = "127.0.0.1:8080"

[clusters.moved]
protocol = "http"
backends = []
"#
        .to_owned(),
        // the page of another redirect
        frontend("/status", "permanent", &good_page(302)),
        // unlike `answers`, this key takes no path
        frontend("/path", "permanent", "file:///etc/sozu/301.http"),
        frontend("/good", "permanent", &good_page(301)),
        frontend("/empty", "permanent", ""),
        frontend("/forward", "forward", NOT_A_RESPONSE),
    ]
    .concat();

    let output = config_check(directory.path(), &entries, &[]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("Configuration file is valid"),
        "a redirect page the proxy replaces by its usual one is not an error: {stdout}{stderr}"
    );
    let named: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("redirect_template"))
        .collect();
    assert_eq!(
        named.len(),
        2,
        "the check says what the proxy will do, got: {stderr}"
    );
    for (line, path) in named.iter().zip(["/status", "/path"]) {
        assert!(
            line.starts_with(&format!(
                "frontend moved/moved.test (prefix '{path}'): redirect_template does not compile: "
            )) && line.ends_with("defaulting to the usual 301 page"),
            "the check names the frontend and the page it will answer, got: {line}"
        );
    }
}

/// The packaged units run the check before each start and start the proxy
/// whatever it finds: a page that does not compile costs one listener or one
/// cluster, not the proxy. A configuration that cannot be loaded stops the
/// start by itself.
///
/// TO SEE THIS RED: remove the `-` that follows `ExecStartPre=` in one of the
/// two units.
#[test]
fn the_packaged_units_start_the_proxy_whatever_the_check_finds() {
    let units = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../os-build/systemd");
    for unit in ["sozu.service", "sozu@.service"] {
        let content = fs::read_to_string(units.join(unit)).expect("read the unit");
        let checks: Vec<&str> = content
            .lines()
            .filter(|line| !line.starts_with('#') && line.contains("config check"))
            .collect();
        assert_eq!(checks.len(), 1, "{unit} runs the check once: {checks:?}");
        assert!(
            checks[0].starts_with("ExecStartPre=-/usr/bin/sozu config check "),
            "{unit} must ignore the result of the check, got: {}",
            checks[0]
        );
    }
}

/// A health check whose headers take their values from files is part of a valid
/// configuration: the start reads the files itself, and `config check` opens none.
///
/// TO SEE THIS RED: give `config` itself to `generate_config_messages` in
/// `check_answer_pages` (`crates/bin/src/ctl/mod.rs`). The cluster then yields no
/// order, and the check refuses a file that the proxy loads.
#[test]
fn config_check_accepts_a_health_check_header_from_a_file() {
    let directory = tempfile::tempdir().expect("tempdir");
    for (protocol, hostname) in [("http", ", hostname = \"app.test\""), ("tcp", "")] {
        let output = config_check(
            directory.path(),
            &format!(
                r#"
[[listeners]]
protocol = "{protocol}"
address = "127.0.0.1:8080"

[clusters.app]
protocol = "{protocol}"
frontends = [{{ address = "127.0.0.1:8080"{hostname} }}]
backends = [{{ address = "127.0.0.1:1026" }}]

[clusters.app.health_check]
uri = "/health"

[[clusters.app.health_check.headers]]
name = "Authorization"
value_file = "/run/secrets/sozu-probe-authorization"
"#
            ),
            &[],
        );
        assert!(
            output.status.success(),
            "{protocol}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
