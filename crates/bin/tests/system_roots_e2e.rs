//! Health checks that name no authority, on systems that trust different ones.
//!
//! `SSL_CERT_FILE` says what the system trusts: the authority of the backend, another
//! one, or nobody. It belongs to a whole process, so each case has a `sozu` of its own.
//! The backend is the HTTPS listener of that same `sozu`, with a certificate of
//! `crates/testing/e2e/assets/health_tls/`.
//!
//! - The backend passes its probes on the first system, and fails them on the second.
//! - On the third no probe is sent and the proxy still starts and reloads. Its main
//!   process refuses an order that sets such a check, with or without header values, and
//!   takes one that brings a `--ca-file`.
//!
//! `#[ignore]`d so a contributor's `cargo test` stays fast; CI runs it from its
//! process-level e2e step (`.github/workflows/ci.yml`). Run it by hand with:
//!
//! ```bash
//! cargo test -p sozu --test system_roots_e2e -- --ignored
//! ```

use std::{
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Output},
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        QueryMetricsOptions, Request, Response, ResponseStatus, filtered_metrics::Inner,
        request::RequestType, response_content::ContentType,
    },
};
use sozu_lib::metrics::names::health_check::{FAILURE, SUCCESS, TLS_CLIENT_ERROR};

const ASSETS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../testing/e2e/assets/health_tls"
);
const CHECK: &str = "tls = true\nsni = \"app.internal\"\ninterval = 1\ntimeout = 5\n\
                     healthy_threshold = 1\nunhealthy_threshold = 1\n";
const BUDGET: Duration = Duration::from_secs(20);

/// Stops the main process when the test leaves, whichever way it leaves. Its worker
/// follows when the channel between them closes.
struct Proxy {
    main: Child,
    directory: tempfile::TempDir,
}

impl Proxy {
    /// A `sozu` whose system trusts what is in `roots`. A cluster of its configuration
    /// has a check inside TLS without a `ca_file` and with a header, and no backend.
    /// The one whose backend is the listener has the check `probed`, if there is one.
    fn start(roots: &Path, probed: &str) -> Self {
        let directory = tempfile::tempdir().expect("a directory");
        let reserved = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = reserved.local_addr().expect("an address").port();
        drop(reserved);
        let at = |name: &str| directory.path().join(name);
        let configuration = format!(
            "command_socket = {socket:?}\nworker_count = 1\nworker_automatic_restart = false\n\
             ctl_command_timeout = 20000\nlog_level = \"info\"\nlog_target = \"stdout\"\n\
             [[listeners]]\nprotocol = \"https\"\naddress = \"127.0.0.1:{port}\"\n\
             [clusters.probed]\nprotocol = \"http\"\nfrontends = []\n\
             backends = [{{ address = \"127.0.0.1:{port}\" }}]\n\
             {probed}\
             [clusters.authorized]\nprotocol = \"http\"\nfrontends = []\nbackends = []\n\
             [clusters.authorized.health_check]\nuri = \"/\"\n{CHECK}\
             [[clusters.authorized.health_check.headers]]\nname = \"Authorization\"\n\
             value_file = {value:?}\n\
             [clusters.unchecked]\nprotocol = \"http\"\nbackends = []\n\
             [[clusters.unchecked.frontends]]\naddress = \"127.0.0.1:{port}\"\n\
             hostname = \"app.internal\"\ncertificate = \"{ASSETS}/app.pem\"\n\
             certificate_chain = \"{ASSETS}/ca.pem\"\nkey = \"{ASSETS}/key.pem\"\n",
            socket = at("sozu.sock"),
            value = at("value"),
        );
        fs::write(at("value"), "a synthetic value").expect("a header value");
        fs::write(at("config.toml"), configuration).expect("a configuration");
        // Through its standard output: a `file://` target writes only once its buffer is full.
        let log = fs::File::create(at("sozu.log")).expect("a log");
        let main = Command::new(env!("CARGO_BIN_EXE_sozu"))
            .args(["start", "-c", at("config.toml").to_str().expect("UTF-8")])
            .env("SSL_CERT_FILE", roots)
            .env_remove("SSL_CERT_DIR")
            .stdout(log)
            .spawn()
            .expect("start sozu");
        let proxy = Proxy { main, directory };
        let deadline = Instant::now() + BUDGET;
        while !proxy.run(&["status"]).status.success() {
            assert!(Instant::now() < deadline, "{}", proxy.log());
            thread::sleep(Duration::from_millis(50));
        }
        proxy
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn log(&self) -> String {
        fs::read_to_string(self.path("sozu.log")).unwrap_or_default()
    }

    fn run(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_sozu"))
            .args(["-c", self.path("config.toml").to_str().expect("UTF-8")])
            .args(arguments)
            .output()
            .expect("run sozu")
    }

    /// Set the check of `cluster`, inside TLS, with these options.
    fn set_check(&self, cluster: &str, options: &[&str]) -> Output {
        let mut arguments = vec!["cluster", "health-check", "set", "--id", cluster];
        arguments.extend(["--tls", "--sni", "app.internal"]);
        arguments.extend(options);
        self.run(&arguments)
    }

    /// Probe the listener from now on. The worker gets this order after its configuration,
    /// so the listener accepts connections before the first probe.
    fn probe(&self) {
        let every_second = [
            "--mode",
            "tcp",
            "--interval",
            "1",
            "--unhealthy-threshold",
            "1",
        ];
        let set = self.set_check("probed", &every_second);
        assert!(set.status.success(), "{}", said(&set));
    }

    /// The probes that passed, the ones that failed, and the cycles without a client.
    fn counters(&self) -> [i64; 3] {
        let names = [SUCCESS, FAILURE, TLS_CLIENT_ERROR];
        let socket = self.path("sozu.sock");
        let mut channel: Channel<Request, Response> =
            Channel::from_path(socket.to_str().expect("UTF-8"), 4096, 163_840)
                .expect("the command socket");
        channel.blocking().expect("a blocking channel");
        let query = RequestType::QueryMetrics(QueryMetricsOptions {
            metric_names: names.iter().map(|&name| name.to_owned()).collect(),
            no_clusters: true,
            workers: true,
            ..Default::default()
        });
        channel.write_message(&query.into()).expect("a query");
        let answer = loop {
            let answer = channel
                .read_message_blocking_timeout(Some(BUDGET))
                .expect("an answer");
            if answer.status != ResponseStatus::Processing as i32 {
                break answer;
            }
        };
        let content = answer.content.and_then(|content| content.content_type);
        let Some(ContentType::Metrics(metrics)) = content else {
            panic!("the metrics were asked for");
        };
        names.map(|name| {
            let workers = metrics.workers.values();
            let held = workers.filter_map(|worker| worker.proxy.get(name)?.inner.as_ref());
            held.map(|inner| match inner {
                Inner::Count(count) => *count,
                _ => 0,
            })
            .sum()
        })
    }

    /// The first counters that say something, `index` first.
    fn wait_for(&self, index: usize) -> [i64; 3] {
        let deadline = Instant::now() + BUDGET;
        loop {
            let counters = self.counters();
            if counters[index] > 0 {
                return counters;
            }
            assert!(Instant::now() < deadline, "{counters:?}\n{}", self.log());
            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.main.kill();
        let _ = self.main.wait();
    }
}

fn said(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    format!("{stdout}{}", String::from_utf8_lossy(&output.stderr))
}

/// TO SEE THIS RED: hand an empty store to `HealthChecker::new` in `Server::new`
/// (`crates/lib/src/server.rs`).
#[test]
#[ignore = "process-level: spawns a real master over a unix socket; run from the dedicated CI step or with --ignored (see module docs)"]
fn a_backend_is_verified_with_the_authorities_that_the_system_trusts() {
    let trusting = Proxy::start(&Path::new(ASSETS).join("ca.pem"), "");
    trusting.probe();
    assert_eq!(trusting.wait_for(0)[1..], [0, 0], "{}", trusting.log());
    let log = trusting.log();
    assert!(
        log.contains("1 system root certificates loaded from SSL_CERT_FILE"),
        "{log}"
    );
    assert!(
        !log.contains(ASSETS),
        "the name of the variable only: {log}"
    );

    let distrusting = Proxy::start(&Path::new(ASSETS).join("other-ca.pem"), "");
    distrusting.probe();
    let [success, _, unbuilt] = distrusting.wait_for(1);
    let log = distrusting.log();
    assert_eq!([success, unbuilt], [0, 0], "{log}");
    let reason = "marked DOWN (health check failed 1 consecutive times, the last one: certificate not trusted)";
    assert!(log.contains(reason), "{log}");
}

/// TO SEE THIS RED: in `crates/bin/src/command/`, give `judge_tls_client` the opposite
/// `needs_roots` in `validate_health_check_request` or in `begin_change`.
#[test]
#[ignore = "process-level: spawns a real master over a unix socket; run from the dedicated CI step or with --ignored (see module docs)"]
fn a_system_without_roots_sends_no_probe_and_keeps_serving() {
    let empty = tempfile::NamedTempFile::new().expect("an empty file");
    let check = format!("[clusters.probed.health_check]\nmode = \"TCP\"\n{CHECK}");
    let proxy = Proxy::start(empty.path(), &check);
    let [success, failure, _] = proxy.wait_for(2);
    assert_eq!(
        [success, failure],
        [0, 0],
        "nothing was said of the backend"
    );
    // The reload brings a third check, to a cluster that is served already.
    let mut configuration = fs::read_to_string(proxy.path("config.toml")).expect("it was written");
    configuration.push_str("[clusters.unchecked.health_check]\nmode = \"TCP\"\ntls = true\n");
    fs::write(proxy.path("config.toml"), configuration).expect("a configuration");
    let reload = proxy.run(&["reload"]);
    assert!(reload.status.success(), "{}", said(&reload));
    let log = proxy.log();
    for cluster in ["probed", "authorized", "unchecked"] {
        let warning = format!("no probe will be sent to cluster {cluster}:");
        assert!(log.contains(&warning), "{log}");
    }

    let value = format!("Authorization={}", proxy.path("value").display());
    for options in [&[][..], &["--header-file", &value]] {
        let set = proxy.set_check("unchecked", options);
        assert!(!set.status.success(), "{options:?}: {}", said(&set));
        let reason = said(&set);
        assert!(reason.contains("which has none"), "{reason}");
        let authority = format!("{ASSETS}/ca.pem");
        let set = proxy.set_check("unchecked", &[options, &["--ca-file", &authority]].concat());
        assert!(set.status.success(), "{options:?}: {}", said(&set));
    }
}
