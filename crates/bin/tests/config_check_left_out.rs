//! `sozu config check` names the entries that a start leaves out.
//!
//! The main process skips an entry that it refuses, and reverts one that its
//! workers refuse: the proxy starts without it, and one line of its log says
//! so. If the entry protects a path, the path is open. Up to 2.3.8 the check
//! found such a file valid (sozu-proxy/sozu#2271).
//!
//! Each test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`). `config check`
//! binds and connects to nothing. The one test that starts a proxy is
//! `#[ignore]`d, so that `cargo test` stays fast; CI runs it from its
//! process-level step. By hand:
//!
//! ```bash
//! cargo test -p sozu --test config_check_left_out -- --ignored
//! ```

use std::{
    fs,
    net::{TcpListener, UdpSocket},
    path::Path,
    process::{Child, Command, Output},
    thread::sleep,
    time::{Duration, Instant},
};

fn settings(directory: &Path) -> String {
    format!(
        "command_socket = {:?}\nworker_count = 1\nworker_automatic_restart = false\n\
         log_level = \"error\"\nlog_target = \"stdout\"\n",
        directory.join("sozu.sock")
    )
}

fn sozu(config: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args(["--config", config.to_str().expect("utf-8 path")])
        .args(arguments)
        .output()
        .expect("run sozu")
}

fn config_check(entries: &str, options: &[&str]) -> Output {
    let directory = tempfile::tempdir().expect("tempdir");
    let config = directory.path().join("config.toml");
    fs::write(&config, settings(directory.path()) + entries).expect("write the configuration");
    sozu(&config, &[options, &["config", "check"]].concat())
}

/// The lines of the check about the entries of the file.
fn named(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.contains("127.0.0.1:") || line.contains("answer page"))
        .map(ToOwned::to_owned)
        .collect()
}

fn said(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    format!("{stdout}{}", String::from_utf8_lossy(&output.stderr))
}

fn is_valid(output: &Output) -> bool {
    let is_said = String::from_utf8_lossy(&output.stdout).contains("Configuration file is valid");
    assert_eq!(output.status.success(), is_said, "{}", said(output));
    is_said
}

/// A file with seven entries that a start leaves out, each beside one that looks
/// like it and that a start takes. The ports are those of the listeners: HTTP,
/// HTTPS, TCP and UDP.
fn file_with_refused_entries([http, https, tcp, udp]: [u16; 4]) -> String {
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../lib/assets");
    let assets = assets.display();
    format!(
        r#"
[[listeners]]
protocol = "http"
address = "127.0.0.1:{http}"

[[listeners]]
protocol = "https"
address = "127.0.0.1:{https}"
certificate = "{assets}/certificate.pem"
key = "{assets}/key.pem"

[[listeners]]
protocol = "udp"
address = "127.0.0.1:{udp}"

[clusters.app]
protocol = "http"
backends = [{{ address = "127.0.0.1:1026" }}]
frontends = [
  {{ address = "127.0.0.1:{http}", hostname = "example.com", path = "/admin", path_type = "PREFIX" }},
  {{ address = "127.0.0.1:{https}", hostname = "a.example.com" }},
  {{ address = "127.0.0.1:{https}", hostname = "b.example.com" }},
]

[clusters.dot]
protocol = "http"
backends = []
frontends = [
  {{ address = "127.0.0.1:{http}", hostname = ".example.com" }},
  {{ address = "127.0.0.1:{http}", hostname = "*.example.com" }},
]

[clusters.guard]
protocol = "http"
backends = []
frontends = [
  {{ address = "127.0.0.1:{http}", hostname = "example.com", path = "/admin", path_type = "PREFIX", redirect = "unauthorized" }},
  {{ address = "127.0.0.1:{http}", hostname = "Example.com", path = "/admin", path_type = "PREFIX", redirect = "unauthorized" }},
  {{ address = "127.0.0.1:{http}", hostname = "example.com", path = "/admin", path_type = "PREFIX", redirect = "unauthorized", method = "PUT" }},
  {{ address = "127.0.0.1:{https}", hostname = "A.example.com", method = "PUT" }},
  {{ address = "127.0.0.1:{https}", hostname = "a.example.com", method = "PUT", required_auth = true }},
]

[clusters.key]
protocol = "http"
backends = []
frontends = [
  {{ address = "127.0.0.1:{https}", hostname = "key.example.com", certificate = "{assets}/local-certificate.pem", key = "{assets}/key.pem" }},
]

[clusters.tcp-1]
protocol = "tcp"
backends = [{{ address = "127.0.0.1:1026" }}]
frontends = [{{ address = "127.0.0.1:{tcp}" }}]

[clusters.tcp-2]
protocol = "tcp"
backends = [{{ address = "127.0.0.1:1027" }}]
frontends = [{{ address = "127.0.0.1:{tcp}" }}]

[clusters.udp-1]
protocol = "tcp"
backends = [{{ address = "127.0.0.1:1026" }}]
frontends = [{{ address = "127.0.0.1:{udp}" }}]

[clusters.udp-2]
protocol = "tcp"
backends = [{{ address = "127.0.0.1:1027" }}]
frontends = [{{ address = "127.0.0.1:{udp}" }}]
"#
    )
}

/// One run names every entry that a start leaves out, and no other: a route
/// that another cluster has, as the main process compares them and as the
/// router of a worker does (`Example.com`), a hostname that no request can be
/// routed by, a key that is not the one of its certificate, and a TCP or a UDP
/// address that another cluster has.
///
/// TO SEE THIS RED: in `Rehearsal::take` (`crates/bin/src/command/rehearsal.rs`),
/// return `Ok(())` in place of `self.route(&entry)`. Measured: the two lines of
/// the hostnames in capitals are missing. Up to 2.3.8, none of the lines was
/// there.
#[test]
fn config_check_names_every_entry_the_start_would_leave_out() {
    for options in [&[][..], &["--json"]] {
        let output = config_check(
            &file_with_refused_entries([8080, 8443, 8081, 8053]),
            options,
        );

        assert!(!is_valid(&output), "{options:?}: {}", said(&output));
        assert_eq!(
            named(&output),
            [
                "frontend dot/.example.com (prefix '') on 127.0.0.1:8080: Sōzu cannot route a request by this hostname",
                "frontend guard/example.com (prefix '/admin') on 127.0.0.1:8080: cluster app already has this route",
                "frontend guard/Example.com (prefix '/admin') on 127.0.0.1:8080: cluster app already has this route",
                "frontend guard/a.example.com (PUT, prefix '') on 127.0.0.1:8443: cluster guard already has this route",
                "certificate of frontend key/key.example.com (prefix '') on 127.0.0.1:8443: invalid private key: keys may not be consistent: KeyMismatch",
                "TCP frontend tcp-2 on 127.0.0.1:8081: cluster tcp-1 already has this route",
                "UDP frontend udp-2 on 127.0.0.1:8053: cluster udp-1 already has this route",
            ],
            "{options:?}"
        );
        assert!(
            said(&output).contains("entries that the proxy would leave out when it starts: 7"),
            "the error counts them ({options:?}): {}",
            said(&output)
        );
    }
}

/// A frontend written twice with the same settings: the proxy does all that the
/// file says, so the configuration is valid. The check names the second one,
/// which a later change of the file could forget.
///
/// TO SEE THIS RED: in `check_entries` (`crates/bin/src/ctl/mod.rs`), count the
/// entry of `LeftOut::Taken { same: true, .. }`. Measured: the check fails.
#[test]
fn config_check_warns_of_a_frontend_written_twice() {
    let output = config_check(
        r#"
[[listeners]]
protocol = "udp"
address = "127.0.0.1:8053"

[clusters.app]
protocol = "http"
backends = []
frontends = [
  { address = "127.0.0.1:8080", hostname = "app.test", redirect = "unauthorized" },
  { address = "127.0.0.1:8080", hostname = "app.test", redirect = "unauthorized" },
  { address = "127.0.0.1:8080", hostname = "APP.test", redirect = "unauthorized" },
]

[clusters.tcp]
protocol = "tcp"
backends = []
frontends = [{ address = "127.0.0.1:8081" }, { address = "127.0.0.1:8081" }]

[clusters.udp]
protocol = "tcp"
backends = []
frontends = [{ address = "127.0.0.1:8053" }, { address = "127.0.0.1:8053" }]
"#,
        &[],
    );

    assert!(is_valid(&output), "{}", said(&output));
    let again = |entry: &str, cluster: &str| {
        format!(
            "warning: {entry}: cluster {cluster} already has this route with the same settings, this one does nothing"
        )
    };
    assert_eq!(
        named(&output),
        [
            again("frontend app/app.test (prefix '') on 127.0.0.1:8080", "app"),
            again("frontend app/APP.test (prefix '') on 127.0.0.1:8080", "app"),
            again("TCP frontend tcp on 127.0.0.1:8081", "tcp"),
            again("UDP frontend udp on 127.0.0.1:8053", "udp"),
        ]
    );
}

/// A frontend that several clusters share is named with all of them, and holds its
/// route for each of them. A frontend that a cluster declares comes before it
/// (sozu-proxy/sozu#2009).
///
/// TO SEE THIS RED: in `http_frontend` (`crates/bin/src/command/rehearsal.rs`), drop
/// `AddHttpFrontendWithWeightedClusters`. Or read `cluster_id` instead of `clusters()`
/// in `taken_by`, or in `entry_name` (`crates/bin/src/ctl/mod.rs`).
#[test]
fn config_check_names_the_clusters_that_share_a_frontend() {
    let output = config_check(
        r#"
[clusters.blue]
protocol = "http"
backends = []
frontends = [{ address = "127.0.0.1:8080", hostname = "one.test" }]

[clusters.green]
protocol = "http"
backends = []
frontends = []

[[frontends]]
address = "127.0.0.1:8080"
hostname = "app.test"
weighted_clusters = [{ cluster_id = "blue", weight = 95 }, { cluster_id = "green", weight = 5 }]

[[frontends]]
address = "127.0.0.1:8080"
hostname = "app.test"
weighted_clusters = [{ cluster_id = "blue", weight = 95 }, { cluster_id = "green", weight = 5 }]

[[frontends]]
address = "127.0.0.1:8080"
hostname = "App.test"
weighted_clusters = [{ cluster_id = "blue", weight = 50 }, { cluster_id = "green", weight = 50 }]

[[frontends]]
address = "127.0.0.1:8080"
hostname = "one.test"
weighted_clusters = [{ cluster_id = "green", weight = 1 }]

[[frontends]]
address = "127.0.0.1:8080"
hostname = ".app.test"
weighted_clusters = [{ cluster_id = "green", weight = 1 }, { cluster_id = "blue", weight = 0 }]
"#,
        &[],
    );

    assert!(!is_valid(&output), "{}", said(&output));
    assert_eq!(
        named(&output),
        [
            "warning: frontend blue,green/app.test (prefix '') on 127.0.0.1:8080: cluster blue already has this route with the same settings, this one does nothing",
            "frontend blue,green/App.test (prefix '') on 127.0.0.1:8080: cluster blue already has this route",
            "frontend green/one.test (prefix '') on 127.0.0.1:8080: cluster blue already has this route",
            "frontend green,blue/.app.test (prefix '') on 127.0.0.1:8080: Sōzu cannot route a request by this hostname",
        ]
    );
}

/// What goes with an entry is not named: the frontends and the activation of a
/// listener, and the backends of a cluster, that an answer page leaves out. A
/// certificate without its key has no HTTPS frontend, and its listener takes no
/// other.
///
/// TO SEE THIS RED: in `Rehearsal::take` (`crates/bin/src/command/rehearsal.rs`),
/// open no router for a listener that is refused. Measured: `no HTTP listener has
/// this address`, for `app.test`.
#[test]
fn config_check_names_an_entry_and_not_what_goes_with_it() {
    let certificate =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../lib/assets/local-certificate.pem");
    let output = config_check(
        &format!(
            r#"
[[listeners]]
protocol = "http"
address = "127.0.0.1:8080"
[listeners.answers]
"404" = "no response"

[clusters.app]
protocol = "http"
backends = [{{ address = "127.0.0.1:1026" }}]
frontends = [{{ address = "127.0.0.1:8080", hostname = "app.test" }}]
[clusters.app.answers]
"503" = "no response"

[clusters.no-key]
protocol = "http"
backends = []
frontends = [{{ address = "127.0.0.1:8443", hostname = "key.test", certificate = {certificate:?} }}]
"#
        ),
        &[],
    );

    assert!(!is_valid(&output), "{}", said(&output));
    let starts = [
        "warning: frontend no-key/key.test on 127.0.0.1:8443: its certificate has no key, ",
        "HTTP listener 127.0.0.1:8080: answer page \"404\" does not compile: ",
        "cluster app: answer page \"503\" does not compile: ",
        "frontend no-key/key.test (prefix '') on 127.0.0.1:8443: no HTTP listener has this address",
    ];
    let named = named(&output);
    assert_eq!(named.len(), starts.len(), "{named:#?}");
    for (line, start) in named.iter().zip(starts) {
        assert!(line.starts_with(start), "{start:?} is named: {named:#?}");
    }
    assert!(
        said(&output).contains("entries that the proxy would leave out when it starts: 3"),
        "the error counts every entry, whatever the reason: {}",
        said(&output)
    );
}

struct Proxy(Child);

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The check is right about a real proxy: once it has read the file, the main
/// process holds the frontends that the check did not name, those that no worker
/// took included.
///
/// The proxy starts without an entry and `sozu reload` gives it the file: the
/// code is the one of a start (`load_static_config` in
/// `crates/bin/src/command/requests.rs`), and the command ends when the workers
/// have answered.
///
/// TO SEE THIS RED: the same change as for
/// `config_check_names_every_entry_the_start_would_leave_out`. Measured: the check
/// takes two frontends more than the proxy.
#[test]
#[ignore = "process-level: spawns a real master over a unix socket; run from the dedicated CI step or with --ignored (see module docs)"]
fn a_proxy_leaves_out_what_config_check_names() {
    let directory = tempfile::tempdir().expect("tempdir");
    let empty = directory.path().join("empty.toml");
    fs::write(&empty, settings(directory.path())).expect("write the configuration");
    let tcp = || {
        let socket = TcpListener::bind("127.0.0.1:0").expect("a free port");
        socket.local_addr().expect("its address").port()
    };
    let udp = {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("a free port");
        socket.local_addr().expect("its address").port()
    };
    let entries = file_with_refused_entries([tcp(), tcp(), tcp(), udp]);
    let declared =
        entries.matches("{ address = ").count() - entries.matches("backends = [{").count();
    let file = directory.path().join("config.toml");
    fs::write(&file, settings(directory.path()) + &entries).expect("write the configuration");

    let check = sozu(&file, &["config", "check"]);
    let named = named(&check);
    // The frontend of the certificate is served, with another certificate.
    let left_out = named
        .iter()
        .filter(|line| !line.starts_with("certificate of "))
        .count();

    let main = Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args(["start", "-c", empty.to_str().expect("utf-8 path")])
        .spawn()
        .expect("start sozu");
    let _proxy = Proxy(main);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !sozu(&empty, &["status"]).status.success() {
        assert!(Instant::now() < deadline, "the proxy answers");
        sleep(Duration::from_millis(50));
    }
    let reload = sozu(
        &empty,
        &["reload", "--file", file.to_str().expect("utf-8 path")],
    );
    let list = sozu(&empty, &["--json", "frontend", "list"]);
    let list: serde_json::Value = serde_json::from_slice(&list.stdout).expect("the frontends");
    let held: usize = ["http", "https", "tcp", "udp"]
        .iter()
        .filter_map(|kind| list["FRONTEND_LIST"][format!("{kind}_frontends")].as_array())
        .map(Vec::len)
        .sum();

    assert_eq!(
        held,
        declared - left_out,
        "check: {named:#?}\nreload: {}\nfrontends: {list:#}",
        said(&reload)
    );
}
