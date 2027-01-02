//! What the audit trail holds of the orders sent on the command socket.
//!
//! Each test drives a real [`CommandHub`] that has one worker, and reads the
//! trail where an operator does: in the file of `audit_logs_json_target`.

use std::{
    collections::BTreeSet,
    fs,
    io::Write as _,
    os::{fd::IntoRawFd, unix::net::UnixStream as StdUnixStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use mio::{
    Token,
    net::{UnixListener, UnixStream},
};
use serde_json::{Value, json};
use sozu_command_lib::{
    channel::Channel,
    config::Config,
    proto::command::{
        AddBackend, CloseSessions, Cluster, Event, EventKind, HardStop, HealthCheckConfig,
        MetricDetail, MetricDetailTransition, QueryClustersHashes, QueryHealthChecks,
        QueryMaxConnectionsPerIp, QueryMaxConnectionsPerSubnet, RedirectPolicy, RemoveBackend,
        ReplaceHttpFrontend, RequestHttpFrontend, ResponseStatus, RunState, SetHealthCheck,
        SetMetricDetail, SocketAddress, SoftStop, Status, UpdateHttpListenerConfig,
        WeightedCluster, WorkerRequest, WorkerResponse, filtered_metrics, request::RequestType,
        response_content::ContentType,
    },
    ready::Ready,
    scm_socket::ScmSocket,
};
use sozu_lib::metrics::METRICS;

use super::{
    requests::{begin_stop, is_mutating_verb, load_static_config},
    server::{CommandHub, ServerState},
    sessions::AUDIT_COLUMNS,
    tasks::{TaskRestoreTiming, TaskSnapshot},
};

/// Name of the trail in the directory of a [`Rig`].
const TRAIL: &str = "audit.jsonl";
/// The cluster that a [`Rig`] has from the start, with one backend.
const SERVED: &str = "served";
/// What the worker answers. Written as it is, it would add a column to a line,
/// so the trail holds `no? result?ok`.
const ANSWER: &str = "no, result=ok";

/// A main process with one worker, which answers what the test decides.
struct Rig {
    hub: CommandHub,
    worker: Channel<WorkerResponse, WorkerRequest>,
    dir: tempfile::TempDir,
    /// The other end of every client connection.
    peers: Vec<StdUnixStream>,
    /// Where the worker would send its listening sockets.
    _scm: StdUnixStream,
}

impl Rig {
    fn new() -> Self {
        Self::with(|_| {})
    }

    fn with(configure: impl FnOnce(&mut Config)) -> Self {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let listener = UnixListener::bind(dir.path().join("sozu.sock")).expect("a command socket");
        // `Config::default()` gives a channel no capacity and a task no time.
        let mut config = Config {
            command_buffer_size: 4096,
            max_command_buffer_size: 65536,
            worker_timeout: 10,
            audit_logs_json_target: Some(dir.path().join(TRAIL).display().to_string()),
            ..Config::default()
        };
        configure(&mut config);
        let mut hub = CommandHub::new(listener, None, config, "sozu".to_owned()).expect("a hub");
        let (main_side, worker) =
            Channel::generate_nonblocking(4096, 65536).expect("a worker channel");
        // The main process closes its end.
        let (scm_main, scm) = StdUnixStream::pair().expect("a pair of sockets");
        let scm_socket = ScmSocket::new(scm_main.into_raw_fd()).expect("an SCM socket");
        hub.server
            .register_worker(0, 0, main_side, scm_socket)
            .expect("a worker");
        for session in hub.server.workers.values_mut() {
            session.run_state = RunState::Running;
        }
        for order in [
            add_cluster(SERVED),
            RequestType::add_backend(backend(0, None)),
        ] {
            hub.server
                .state
                .dispatch(&order.into())
                .expect("a cluster and its backend");
        }
        Self {
            hub,
            worker,
            dir,
            peers: Vec::new(),
            _scm: scm,
        }
    }

    /// The only client of the main process, connected for real: the kernel
    /// says who it is.
    fn connect(&mut self) -> Token {
        let (peer, accepted) = StdUnixStream::pair().expect("a client connection");
        accepted.set_nonblocking(true).expect("a nonblocking end");
        self.peers.push(peer);
        self.hub.register_client(UnixStream::from_std(accepted));
        self.hub.only_client_token()
    }

    fn send(&mut self, token: &Token, order: RequestType) {
        let (server, client) = self.hub.get_client_mut(token).expect("the client");
        server.handle_client_request(client, order.into());
    }

    /// The worker reads everything the main process sent it, and answers it.
    fn answer(&mut self, status: ResponseStatus) {
        for session in self.hub.server.workers.values_mut() {
            session.update_readiness(Ready::WRITABLE);
            let _ = session.ready();
        }
        self.worker.handle_events(Ready::READABLE);
        self.worker
            .readable()
            .expect("the orders of the main process");
        while let Ok(request) = self.worker.read_message() {
            let response = WorkerResponse {
                id: request.id,
                status: status.into(),
                message: ANSWER.to_owned(),
                content: None,
            };
            self.hub.handle_worker_response(0, response);
        }
    }

    /// End every order: those the worker did not answer time out, then what it is told to
    /// undo, which it does not answer either.
    fn end(&mut self) {
        let late = Instant::now() + Duration::from_secs(100_000);
        self.hub.finish_ready_tasks(late);
        self.hub.finish_ready_tasks(late);
        assert_eq!(self.hub.live_task_count(), 0, "every order ended");
    }

    fn lines(&self) -> Vec<Value> {
        fs::read_to_string(self.dir.path().join(TRAIL))
            .expect("the audit trail")
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON record"))
            .collect()
    }
}

/// `line` without `keys`, and with the word `measured` for a duration.
fn without(mut line: Value, keys: &[&str]) -> Value {
    let record = line.as_object_mut().expect("a JSON object");
    for key in keys {
        assert!(record.remove(*key).is_some(), "every line has a {key}");
    }
    let extras = record["extras"].as_object_mut().expect("the extras");
    if let Some(elapsed) = extras.get_mut("elapsed_ms") {
        assert!(elapsed.is_u64(), "{elapsed}");
        *elapsed = "measured".into();
    }
    line
}

/// `verb result error_code reason` of every line, the last two when there is
/// something to say.
fn outcomes(lines: &[Value]) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            [
                &line["verb"],
                &line["result"],
                &line["extras"]["error_code"],
                &line["extras"]["reason"],
            ]
            .into_iter()
            .filter_map(Value::as_str)
            .filter(|field| !field.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
        })
        .collect()
}

fn counter(key: &str) -> i64 {
    METRICS.with(|metrics| {
        let metrics = metrics.borrow_mut().dump_local_proxy_metrics();
        match metrics.get(key).and_then(|metric| metric.inner.as_ref()) {
            Some(filtered_metrics::Inner::Count(count)) => *count,
            _ => 0,
        }
    })
}

fn add_cluster(id: &str) -> RequestType {
    RequestType::AddCluster(Cluster {
        cluster_id: id.to_owned(),
        ..Cluster::default()
    })
}

fn add_frontend() -> RequestType {
    RequestType::AddHttpFrontend(RequestHttpFrontend {
        cluster_id: Some(SERVED.to_owned()),
        address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
        hostname: "example.com".to_owned(),
        ..RequestHttpFrontend::default()
    })
}

/// A backend of the cluster that a [`Rig`] has, whose first one is number 0.
fn backend(number: u16, unix_path: Option<&str>) -> AddBackend {
    AddBackend {
        cluster_id: SERVED.to_owned(),
        backend_id: format!("{SERVED}-{number}"),
        address: SocketAddress::new_v4(127, 0, 0, 1, 1026 + number),
        unix_path: unix_path.map(ToOwned::to_owned),
        ..AddBackend::default()
    }
}

fn close_sessions(backend_id: Option<&str>, address: Option<SocketAddress>) -> RequestType {
    RequestType::CloseSessions(CloseSessions {
        cluster_id: SERVED.to_owned(),
        backend_id: backend_id.map(ToOwned::to_owned),
        address,
    })
}

/// The orders that go to the workers and raise no event, with the verb, the
/// target, the cluster and the backend that their lines name.
fn orders_without_event() -> [(RequestType, Value); 10] {
    let health_check = SetHealthCheck {
        cluster_id: SERVED.to_owned(),
        config: HealthCheckConfig {
            uri: "/".to_owned(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            ..HealthCheckConfig::default()
        },
    };
    let first = backend(0, None);
    let address = first.address;
    let removal = RemoveBackend {
        cluster_id: first.cluster_id,
        backend_id: first.backend_id,
        address,
    };
    [
        (
            RequestType::add_backend(backend(1, None)),
            json!([
                "backend_added",
                "cluster:served backend:served-1 address:127.0.0.1:1027",
                SERVED,
                "served-1"
            ]),
        ),
        (
            RequestType::add_backend(backend(2, Some("/run/app.sock"))),
            json!([
                "backend_added",
                "cluster:served backend:served-2 address:127.0.0.1:1028 unix_path:/run/app.sock",
                SERVED,
                "served-2"
            ]),
        ),
        (
            RequestType::RemoveBackend(removal),
            json!([
                "backend_removed",
                "cluster:served backend:served-0 address:127.0.0.1:1026",
                SERVED,
                "served-0"
            ]),
        ),
        (
            RequestType::SetHealthCheck(health_check),
            json!(["health_check_set", "cluster:served", SERVED, null]),
        ),
        (
            RequestType::RemoveHealthCheck(SERVED.to_owned()),
            json!(["health_check_removed", "cluster:served", SERVED, null]),
        ),
        (
            RequestType::SetMaxConnectionsPerIp(10),
            json!([
                "max_connections_per_ip_changed",
                "max_connections_per_ip:10",
                null,
                null
            ]),
        ),
        (
            RequestType::SetMaxConnectionsPerSubnet(20),
            json!([
                "max_connections_per_subnet_changed",
                "max_connections_per_subnet:20",
                null,
                null
            ]),
        ),
        (
            RequestType::SetMaxConnectionAttempts(3),
            json!([
                "max_connection_attempts_changed",
                "max_connection_attempts:3",
                null,
                null
            ]),
        ),
        (
            close_sessions(None, None),
            json!(["sessions_closed", "cluster:served", SERVED, null]),
        ),
        (
            close_sessions(Some("served-0"), Some(address)),
            json!([
                "sessions_closed",
                "cluster:served backend:served-0 address:127.0.0.1:1026",
                SERVED,
                "served-0"
            ]),
        ),
    ]
}

fn set_metric_detail() -> RequestType {
    RequestType::SetMetricDetail(SetMetricDetail {
        client_id: "top:1:cafe".to_owned(),
        detail: Some(MetricDetail::DetailBackend.into()),
        ..SetMetricDetail::default()
    })
}

/// The load of a state file that holds one cluster, as `sozu state save`
/// writes it in `dir`.
fn load_state(dir: &Path) -> RequestType {
    let path: PathBuf = dir.join("saved.state");
    let mut file = fs::File::create(&path).expect("a state file");
    let request = WorkerRequest::new("SAVE-0".to_owned(), add_cluster("new").into());
    serde_json::to_writer(&mut file, &request).expect("a saved order");
    file.write_all(b"\n\0").expect("its delimiter");
    RequestType::LoadState(path.display().to_string())
}

/// The lines and the events of `order`, whose author waits for its end or
/// leaves at once. The worker answers `answer`, or never does.
fn trail_of(
    order: &RequestType,
    answer: Option<ResponseStatus>,
    waits: bool,
) -> (Vec<Value>, Vec<Event>) {
    trail_in(Rig::new(), order, answer, waits)
}

/// [`trail_of`] in `rig`, which no client was connected to yet.
fn trail_in(
    mut rig: Rig,
    order: &RequestType,
    answer: Option<ResponseStatus>,
    waits: bool,
) -> (Vec<Value>, Vec<Event>) {
    METRICS.with(|metrics| metrics.borrow_mut().clear_local());
    let client = rig.connect();
    rig.send(&client, order.to_owned());
    if !waits {
        rig.hub.forget_client(&client);
    }
    if let Some(status) = answer {
        rig.answer(status);
    }
    rig.end();

    let lines = rig.lines();
    let verb = lines[0]["verb"].as_str().expect("a verb");
    let counted = counter(&format!("config.{verb}"));
    assert_eq!(counted, lines.len() as i64, "one count for one line");
    let sessions: Vec<_> = lines.iter().map(|line| &line["session_ulid"]).collect();
    assert!(sessions.windows(2).all(|pair| pair[0] == pair[1]));

    // What two runs of the same order never share.
    let own = ["ts", "connect_ts", "session_ulid", "request_ulid"];
    let lines = lines.into_iter().map(|line| without(line, &own)).collect();
    (lines, rig.hub.server.pending_audit_events.into())
}

/// The keys of `record`, those of its `actor` included.
fn keys_of(record: &Value) -> Vec<String> {
    let keys = |value: &Value| -> Vec<String> {
        let object = value.as_object().expect("a JSON object");
        object.keys().map(ToOwned::to_owned).collect()
    };
    let actor = keys(&record["actor"]);
    let actor = actor.into_iter().map(|key| format!("actor.{key}"));
    let mut keys: Vec<_> = keys(record).into_iter().chain(actor).collect();
    keys.sort();
    keys
}

/// The two records that `doc/observability.md` prints have the keys of those
/// that the main process writes. An order that names no cluster and no backend
/// has these keys all the same, without a value, and its `extras` hold only
/// what there is to say.
///
/// TO SEE THIS RED: have `audit_record_to_json`
/// (`crates/bin/src/command/requests.rs`) leave out a `cluster_id` that is
/// `None`, or take a key out of the page.
#[test]
fn the_documented_records_have_the_keys_of_the_trail() {
    let page = include_str!("../../../../doc/observability.md");
    let section = page
        .split_once("### JSON sink: `audit_logs_json_target`")
        .and_then(|(_, rest)| rest.split_once("### Retention policy"))
        .map(|(section, _)| section)
        .expect("the section of the JSON sink");
    let documented: Vec<Value> = section
        .split("```json")
        .skip(1)
        .map(|block| block.split("```").next().expect("the end of the block"))
        .map(|block| serde_json::from_str(block).expect("a JSON record"))
        .collect();

    let mut rig = Rig::new();
    let client = rig.connect();
    rig.send(&client, RequestType::SetMaxConnectionsPerIp(10));
    let transition = MetricDetailTransition {
        previous_effective: MetricDetail::DetailBackend.into(),
        effective: MetricDetail::DetailCluster.into(),
        transition_kind: "lease_clear".to_owned(),
        client_id: Some("top:1:cafe".to_owned()),
    };
    let event = Event {
        kind: EventKind::MetricDetailChanged.into(),
        metric_detail: Some(transition),
        ..Event::default()
    };
    let response = WorkerResponse::ok_with_content("", ContentType::Event(event).into());
    rig.hub.handle_worker_response(0, response);

    let written = rig.lines();
    let [order, change] = &written[..] else {
        panic!("one line for the order and one for the change, got {written:?}");
    };
    assert_eq!(
        written.iter().map(keys_of).collect::<Vec<_>>(),
        documented.iter().map(keys_of).collect::<Vec<_>>()
    );
    assert_eq!(change["verb"], documented[1]["verb"]);
    assert_eq!(order["cluster_id"], Value::Null);
    assert_eq!(order["backend_id"], Value::Null);
    let extras = order["extras"].as_object().expect("the extras");
    assert_eq!(extras.keys().collect::<Vec<_>>(), ["request_sha256"]);
}

/// An order goes on when its author leaves, so the trail says how it ended
/// all the same: the line of the attempt alone says `ok` of an order that the
/// workers refused, and a state load has no line but its last.
///
/// TO SEE THIS RED: have `author_of` (`crates/bin/src/command/requests.rs`)
/// forget the author that the task kept.
#[test]
fn the_trail_of_an_order_is_the_same_whether_its_author_waits_or_leaves() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let load = load_state(dir.path());
    let (ok, failure) = (Some(ResponseStatus::Ok), Some(ResponseStatus::Failure));
    let cases: [(RequestType, Option<ResponseStatus>, &[&str]); 8] = [
        (load.to_owned(), ok, &["state_loaded ok"]),
        (
            load.to_owned(),
            failure,
            &["state_loaded err worker_failure"],
        ),
        (load, None, &["state_loaded err worker_timeout"]),
        (
            add_cluster("new"),
            ok,
            &["cluster_added ok", "cluster_added ok"],
        ),
        (
            add_frontend(),
            failure,
            &[
                "http_frontend_added ok",
                "http_frontend_added err worker_failure 0: no? result?ok",
            ],
        ),
        (
            set_metric_detail(),
            ok,
            &["metric_detail_changed ok", "metric_detail_changed ok"],
        ),
        (
            set_metric_detail(),
            failure,
            &[
                "metric_detail_changed ok",
                "metric_detail_changed err worker_failure 0: no? result?ok",
            ],
        ),
        (
            set_metric_detail(),
            None,
            &[
                "metric_detail_changed ok",
                "metric_detail_changed err worker_timeout",
            ],
        ),
    ];

    for (order, answer, expected) in cases {
        let [waited, left] = [true, false].map(|waits| trail_of(&order, answer, waits));
        let (lines, events) = &waited;
        assert_eq!(outcomes(lines), expected);
        assert_eq!(events.len(), expected.len(), "one event for one line");
        assert_eq!(left, waited);
    }
}

/// An add with a priority leaves the trail of any other add of its protocol: the
/// verb, the target, the cluster and the event are the same, whichever verb of the
/// command socket carried it. It changes the configuration, so systemd is told of it
/// (sozu-proxy/sozu#1963). So does the add of a 303 or of a 307 (sozu-proxy/sozu#2010).
///
/// TO SEE THIS RED: in `crates/bin/src/command/requests.rs`, take one of the two
/// priority verbs, or of the two extended-redirect ones, out of `is_mutating_verb`, or
/// move it to the arm of the other protocol in `audit_entry_for`.
#[test]
fn an_add_with_a_priority_has_the_trail_of_an_add() {
    let front = |priority: Option<i32>| RequestHttpFrontend {
        cluster_id: Some(SERVED.to_owned()),
        address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
        hostname: "example.com".to_owned(),
        priority,
        ..RequestHttpFrontend::default()
    };
    let (plain, first) = (front(None), front(Some(10)));
    let redirected = |policy: RedirectPolicy| RequestHttpFrontend {
        redirect: Some(policy.into()),
        ..front(None)
    };
    for (prioritised, historical, verb) in [
        (
            RequestType::AddHttpFrontendWithExtendedRedirect(redirected(RedirectPolicy::SeeOther)),
            RequestType::AddHttpFrontend(plain.to_owned()),
            "http_frontend_added",
        ),
        (
            RequestType::AddHttpsFrontendWithExtendedRedirect(redirected(
                RedirectPolicy::TemporaryRedirect,
            )),
            RequestType::AddHttpsFrontend(plain.to_owned()),
            "https_frontend_added",
        ),
        (
            RequestType::AddHttpFrontendWithPriority(first.to_owned()),
            RequestType::AddHttpFrontend(plain.to_owned()),
            "http_frontend_added",
        ),
        (
            RequestType::AddHttpsFrontendWithPriority(first),
            RequestType::AddHttpsFrontend(plain),
            "https_frontend_added",
        ),
    ] {
        assert!(is_mutating_verb(&prioritised), "{verb}");
        for (answer, end) in [
            (Some(ResponseStatus::Ok), "ok"),
            (
                Some(ResponseStatus::Failure),
                "err worker_failure 0: no? result?ok",
            ),
            (None, "err worker_timeout"),
        ] {
            let trail = |order: &RequestType| {
                let (lines, events) = trail_of(order, answer, true);
                // Another request has another fingerprint.
                let lines: Vec<Value> = lines
                    .into_iter()
                    .map(|mut line| {
                        let extras = line["extras"].as_object_mut().expect("the extras");
                        assert!(extras.remove("request_sha256").is_some());
                        line
                    })
                    .collect();
                (lines, events)
            };
            let (lines, events) = trail(&prioritised);
            assert_eq!(
                outcomes(&lines),
                [format!("{verb} ok"), format!("{verb} {end}")]
            );
            assert_eq!(events.len(), 2, "one event for one line");
            assert_eq!((lines, events), trail(&historical));
        }
    }
}

/// The replacement of a frontend has a verb and an event of its own, and its lines name
/// the cluster of the new frontend. The command socket takes it, the worker is asked,
/// and the state is given back what the worker refuses (sozu-proxy/sozu#2181).
///
/// TO SEE THIS RED: in `crates/bin/src/command/requests.rs`, take one of the two verbs
/// out of `is_mutating_verb`, or have `Server::handle_client_request` answer it as
/// `LaunchWorker`, or have `audit_entry_for` give it the event or the verb of the add.
#[test]
fn a_replaced_frontend_is_on_the_trail_with_its_new_cluster() {
    let front = |cluster_id: &str| RequestHttpFrontend {
        cluster_id: Some(cluster_id.to_owned()),
        address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
        hostname: "example.com".to_owned(),
        ..RequestHttpFrontend::default()
    };
    let replacement = ReplaceHttpFrontend {
        frontend: front("next"),
        current_cluster_id: Some(SERVED.to_owned()),
    };
    for (held, order, protocol) in [
        (
            RequestType::AddHttpFrontend(front(SERVED)),
            RequestType::ReplaceHttpFrontend(replacement.to_owned()),
            "http",
        ),
        (
            RequestType::AddHttpsFrontend(front(SERVED)),
            RequestType::ReplaceHttpsFrontend(replacement.to_owned()),
            "https",
        ),
    ] {
        assert!(is_mutating_verb(&order), "{protocol}");
        for (answer, end) in [
            (Some(ResponseStatus::Ok), "ok"),
            (
                Some(ResponseStatus::Failure),
                "err worker_failure 0: no? result?ok",
            ),
            (None, "err worker_timeout"),
        ] {
            let mut rig = Rig::new();
            rig.hub
                .server
                .state
                .dispatch(&held.to_owned().into())
                .expect("a frontend");
            let (lines, events) = trail_in(rig, &order, answer, true);
            let verb = format!("{protocol}_frontend_replaced");
            assert_eq!(
                outcomes(&lines),
                [format!("{verb} ok"), format!("{verb} {end}")]
            );
            for line in &lines {
                assert_eq!(
                    line["target"],
                    format!("frontend:{protocol}:example.com:127.0.0.1:8080")
                );
                assert_eq!(line["cluster_id"], "next");
            }
            assert_eq!(events.len(), 2, "one event for one line");
            for event in &events {
                assert_eq!(event.kind, EventKind::FrontendReplaced as i32);
                assert_eq!(event.cluster_id.as_deref(), Some("next"));
            }
        }
    }
}

/// The line of a frontend that several clusters share gives the weight of each: the
/// steps of a rollout differ by nothing else. No single cluster is named, in the line
/// nor in the event (sozu-proxy/sozu#2009).
///
/// TO SEE THIS RED: in `crates/bin/src/command/requests.rs`, take one of the four verbs
/// out of `is_mutating_verb`, or leave `weighted_clusters` out of `audit_http_frontend`.
#[test]
fn a_shared_frontend_is_on_the_trail_with_the_weight_of_each_cluster() {
    let front = |blue, green| RequestHttpFrontend {
        address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
        hostname: "example.com".to_owned(),
        weighted_clusters: vec![
            WeightedCluster::new("blue", blue),
            WeightedCluster::new("green", green),
        ],
        ..RequestHttpFrontend::default()
    };
    let replacement = ReplaceHttpFrontend {
        frontend: front(50, 50),
        current_cluster_id: None,
    };
    for (protocol, add, replace, remove) in [
        (
            "http",
            RequestType::add_http_frontend(front(95, 5)),
            RequestType::replace_http_frontend(replacement.to_owned()),
            RequestType::remove_http_frontend(front(50, 50)),
        ),
        (
            "https",
            RequestType::add_https_frontend(front(95, 5)),
            RequestType::replace_https_frontend(replacement.to_owned()),
            RequestType::remove_https_frontend(front(50, 50)),
        ),
    ] {
        let mut held = None;
        for (order, action, kind, weights) in [
            (add, "added", EventKind::FrontendAdded, "blue:95;green:5"),
            (
                replace,
                "replaced",
                EventKind::FrontendReplaced,
                "blue:50;green:50",
            ),
            (
                remove,
                "removed",
                EventKind::FrontendRemoved,
                "blue:50;green:50",
            ),
        ] {
            assert!(is_mutating_verb(&order), "{order:?}");
            let mut rig = Rig::new();
            if let Some(held) = held {
                let state = &mut rig.hub.server.state;
                state.dispatch(&held).expect("a frontend");
            }
            let (lines, events) = trail_in(rig, &order, Some(ResponseStatus::Ok), true);
            let verb = format!("{protocol}_frontend_{action}");
            assert_eq!(
                outcomes(&lines),
                [format!("{verb} ok"), format!("{verb} ok")]
            );
            for line in &lines {
                assert_eq!(line["cluster_id"], Value::Null, "{line}");
                let written = &line["extras"]["weighted_clusters"];
                assert_eq!(*written, weights, "{line}");
            }
            assert_eq!(events.len(), 2, "one event for one line");
            for event in &events {
                assert_eq!((event.kind(), &event.cluster_id), (kind, &None));
            }
            held = Some(if protocol == "http" {
                RequestType::add_http_frontend(front(95, 5)).into()
            } else {
                RequestType::add_https_frontend(front(95, 5)).into()
            });
        }
    }
}

/// An order that raises no event has its two lines all the same, and both
/// carry the fingerprint of the request, so they can be put together.
///
/// TO SEE THIS RED: have `audit_entry_for`
/// (`crates/bin/src/command/requests.rs`) answer `None` for one of them.
#[test]
fn an_order_without_an_event_is_on_the_trail() {
    let ends = [
        (Some(ResponseStatus::Ok), "ok", "ok"),
        (
            Some(ResponseStatus::Failure),
            "err worker_failure 0: no? result?ok",
            "partial",
        ),
        (None, "err worker_timeout", "timeout"),
    ];
    for (order, names) in orders_without_event() {
        for (answer, end, fanout) in ends {
            let [waited, left] = [true, false].map(|waits| trail_of(&order, answer, waits));
            assert_eq!(left, waited);
            let (lines, events) = waited;
            assert!(events.is_empty(), "{events:?}");
            let verb = names[0].as_str().expect("a verb");
            assert_eq!(
                outcomes(&lines),
                [format!("{verb} ok"), format!("{verb} {end}")]
            );
            for line in &lines {
                let keys = ["verb", "target", "cluster_id", "backend_id"];
                assert_eq!(json!(keys.map(|key| &line[key])), names);
            }
            let [first, last] = [0, 1].map(|line| &lines[line]["extras"]);
            assert_eq!(last["fanout"]["status"], fanout);
            assert_eq!(last["elapsed_ms"], "measured");
            assert!(first["request_sha256"].is_string(), "{first}");
            assert_eq!(first["request_sha256"], last["request_sha256"]);
        }
    }
}

/// A change that goes no further than the main process leaves one line, which says why,
/// how long it took and which order it was: the main process refused it, or what it
/// removes had left with its cluster. The same order has the same fingerprint when it
/// goes to the workers.
///
/// TO SEE THIS RED: in `worker_request` (`crates/bin/src/command/requests.rs`), write
/// one of these two lines without its reason, its duration or its fingerprint.
#[test]
fn a_change_that_the_workers_never_see_says_why() {
    let first = backend(0, None);
    let orders = [
        RequestType::RemoveBackend(RemoveBackend {
            cluster_id: first.cluster_id,
            backend_id: first.backend_id,
            address: first.address,
        }),
        RequestType::RemoveCluster(SERVED.to_owned()),
    ];
    let mut rig = Rig::new();
    let client = rig.connect();
    for order in &orders {
        rig.send(&client, order.to_owned());
        rig.answer(ResponseStatus::Ok);
        rig.end();
    }
    // Nothing is left to remove.
    for order in &orders {
        rig.send(&client, order.to_owned());
        assert_eq!(rig.hub.live_task_count(), 0, "nothing sent to the worker");
    }

    let lines = rig.lines();
    assert_eq!(
        outcomes(&lines),
        [
            "backend_removed ok",
            "backend_removed ok",
            "cluster_removed ok",
            "cluster_removed ok",
            "backend_removed ok Did not find Backend with address or id_bytes=8",
            "cluster_removed err dispatch_error Did not find Cluster with address or id_bytes=6",
        ]
    );
    for (line, accepted) in [(&lines[4], &lines[0]), (&lines[5], &lines[2])] {
        let fingerprint = &accepted["extras"]["request_sha256"];
        assert!(fingerprint.is_string(), "{accepted}");
        assert_eq!(&line["extras"]["request_sha256"], fingerprint);
        assert!(line["extras"]["elapsed_ms"].is_u64(), "{line}");
    }
}

/// The line of a stop, or of a lease of metric detail, says which of its two forms it is.
///
/// TO SEE THIS RED: in `stop` or in `set_metric_detail_request`
/// (`crates/bin/src/command/requests.rs`), swap the two targets.
#[test]
fn the_line_of_a_stop_or_of_a_lease_says_which_one_it_is() {
    let lease = SetMetricDetail {
        client_id: "top:1:cafe".to_owned(),
        detail: Some(MetricDetail::DetailBackend.into()),
        ..SetMetricDetail::default()
    };
    let release = SetMetricDetail {
        clear: Some(true),
        ..lease.to_owned()
    };
    for (order, target) in [
        (RequestType::SoftStop(SoftStop {}), "stop:soft"),
        (RequestType::HardStop(HardStop {}), "stop:hard"),
        (
            RequestType::SetMetricDetail(lease),
            "metric_detail:DetailBackend",
        ),
        (RequestType::SetMetricDetail(release), "metric_detail:clear"),
    ] {
        let mut rig = Rig::new();
        let client = rig.connect();
        rig.send(&client, order);
        let [line] = &rig.lines()[..] else {
            panic!("one line for {target}: {:?}", rig.lines());
        };
        assert_eq!(line["target"], target);
    }
}

/// Reading leaves nothing on the trail.
#[test]
fn a_read_leaves_no_line() {
    let mut rig = Rig::new();
    let client = rig.connect();
    for order in [
        RequestType::Status(Status {}),
        RequestType::QueryClustersHashes(QueryClustersHashes {}),
        RequestType::QueryHealthChecks(QueryHealthChecks::default()),
        RequestType::QueryMaxConnectionsPerIp(QueryMaxConnectionsPerIp {}),
        RequestType::QueryMaxConnectionsPerSubnet(QueryMaxConnectionsPerSubnet {}),
    ] {
        rig.send(&client, order);
        rig.answer(ResponseStatus::Ok);
        rig.end();
    }
    assert_eq!(rig.lines(), Vec::<Value>::new());
}

/// A configuration file that adds one cluster.
const ONE_CLUSTER: &str = "[clusters.new]\nprotocol = \"http\"\nfrontends = []\nbackends = []\n";

/// The path of a configuration file that holds `text`, written in `dir`.
fn configuration(dir: &Path, text: &str) -> String {
    let path = dir.join("sozu.toml");
    fs::write(&path, text).expect("a configuration file");
    path.display().to_string()
}

/// A reload has the two lines of an order that goes to the workers: the first
/// one alone says `ok` of a file that they refused. It raises one event, as it
/// did before it had a second line.
///
/// TO SEE THIS RED: drop `ReloadAudit::write` from one end of
/// `LoadStaticConfigTask::on_finish` (`crates/bin/src/command/requests.rs`).
#[test]
fn a_reload_is_on_the_trail_from_its_start_to_its_end() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The orders are to add the listener, the only one that Sōzu undoes when
    // no worker applies it, to add the cluster, and to activate the listener.
    let listener = "[[listeners]]\nprotocol = \"http\"\naddress = \"127.0.0.1:8080\"\n";
    let path = configuration(dir.path(), &format!("{listener}{ONE_CLUSTER}"));
    let order = RequestType::ReloadConfiguration(path.to_owned());
    let refused = ["0: no? result?ok"; 3].join(", ");
    let ends = [
        (
            Some(ResponseStatus::Ok),
            "ok".to_owned(),
            0,
            json!({"status": "ok", "workers_ok": 3, "workers_err": 0, "workers_expected": 3}),
        ),
        (
            Some(ResponseStatus::Failure),
            format!("err worker_failure {refused}"),
            1,
            json!({"status": "partial", "workers_ok": 0, "workers_err": 3, "workers_expected": 3}),
        ),
        (
            None,
            "err worker_timeout".to_owned(),
            1,
            json!({"status": "timeout", "workers_ok": 0, "workers_err": 0, "workers_expected": 3}),
        ),
    ];
    for (answer, end, reverted, fanout) in ends {
        let [waited, left] = [true, false].map(|waits| trail_of(&order, answer, waits));
        assert_eq!(left, waited);
        let (lines, events) = waited;
        assert_eq!(
            outcomes(&lines),
            [
                "configuration_reloaded ok".to_owned(),
                format!("configuration_reloaded {end}")
            ]
        );
        assert_eq!(lines[0]["target"], format!("config:{path}"));
        assert_eq!(
            lines[1]["target"],
            format!("config:{path} reverted:{reverted}")
        );
        assert_eq!(lines[1]["extras"]["fanout"], fanout);
        assert_eq!(lines[1]["extras"]["elapsed_ms"], "measured");
        let events: Vec<_> = events.iter().map(Event::kind).collect();
        assert_eq!(events, [EventKind::ConfigurationReloaded]);
    }

    // Nobody asked for the configuration that a main process starts with.
    let mut rig = Rig::new();
    load_static_config(&mut rig.hub.server, None, Some(&path));
    rig.answer(ResponseStatus::Failure);
    rig.end();
    assert_eq!(rig.lines(), Vec::<Value>::new());
}

/// The main process leaves once its workers had the time to stop. An order that came
/// after the stop is still in flight then, and the trail says how it ended all the same,
/// as when its own time is over: the first line alone says `ok` of an order that no worker
/// is known to have taken, and a state load has no line but its last.
///
/// TO SEE THIS RED: do not call `GatheringTask::on_finish` in
/// `CommandHub::end_orders_in_flight` (`crates/bin/src/command/server.rs`).
#[test]
fn the_trail_of_an_order_has_its_end_when_the_main_process_stops_before() {
    const TICK: Duration = Duration::from_millis(1);

    let dir = tempfile::tempdir().expect("a temporary directory");
    let orders = [
        load_state(dir.path()),
        RequestType::ReloadConfiguration(configuration(dir.path(), ONE_CLUSTER)),
        add_cluster("new"),
        set_metric_detail(),
    ];
    let without_event = orders_without_event().map(|(order, _)| order);
    for order in orders.into_iter().chain(without_event) {
        let mut rig = Rig::new();
        let client = rig.connect();
        assert!(begin_stop(&mut rig.hub.server, None, true));
        let time_to_stop = Duration::from_secs(rig.hub.config.worker_timeout.into());
        let stopped_at = Instant::now() + time_to_stop + TICK;
        // The order comes after the stop, so its time ends later.
        thread::sleep(TICK);
        rig.send(&client, order.to_owned());
        rig.hub.finish_ready_tasks(stopped_at);
        assert_eq!(rig.hub.run_state, ServerState::Stopping);

        let (expected, _) = trail_of(&order, None, true);
        assert_eq!(outcomes(&rig.lines()), outcomes(&expected));
    }
}

/// A file that the main process does not take leaves one line, which says
/// why, and changes nothing.
///
/// TO SEE THIS RED: give one of the calls to `audit_refused_reload`
/// (`crates/bin/src/command/requests.rs`) another code, or no reason.
#[test]
fn a_reload_that_stops_at_once_says_why() {
    let header = "[clusters.new.health_check]\nuri = \"/\"\n\
                  [[clusters.new.health_check.headers]]\n\
                  name = \"x-token\"\nvalue_file = \"no-such-value\"\n";
    let cases = [
        (None, "io_error", "Could not read file"),
        (
            Some("[clusters".to_owned()),
            "invalid_input",
            "toml decoding error",
        ),
        (
            Some(format!("{ONE_CLUSTER}{header}")),
            "invalid_input",
            "could not read the health check header values: cluster new: ",
        ),
    ];
    for (text, error_code, reason) in cases {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = match text {
            Some(text) => configuration(dir.path(), &text),
            None => dir.path().join("no-such-file").display().to_string(),
        };
        let mut rig = Rig::new();
        let state = rig.hub.server.state.hash_state();
        let client = rig.connect();
        rig.send(&client, RequestType::ReloadConfiguration(path.to_owned()));
        assert_eq!(rig.hub.live_task_count(), 0, "nothing sent to the worker");
        let after = rig.hub.server.state.hash_state();
        assert_eq!(after, state, "nothing applied");

        let lines = rig.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["target"], format!("config:{path}"));
        let outcome = outcomes(&lines).remove(0);
        let expected = format!("configuration_reloaded err {error_code} {reason}");
        assert!(outcome.starts_with(&expected), "{outcome}");
        assert!(!outcome.contains("no-such-value"), "{outcome}");
        assert_eq!(rig.hub.server.pending_audit_events.len(), 1);
    }
}

/// A plain reload of a file that no longer loads leaves the line of a `reload
/// --file` of that file: the trail names the file, not an empty path.
///
/// TO SEE THIS RED: in `load_static_config`
/// (`crates/bin/src/command/requests.rs`), apply `server.config` for the empty
/// path. Measured: `nothing sent to the worker`.
#[test]
fn a_plain_reload_of_a_broken_file_names_the_file() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = configuration(dir.path(), "[clusters");
    let mut rig = Rig::with(|config| config.config_path = path.to_owned());
    let client = rig.connect();
    rig.send(&client, RequestType::ReloadConfiguration(String::new()));
    assert_eq!(rig.hub.live_task_count(), 0, "nothing sent to the worker");

    let lines = rig.lines();
    let [outcome] = outcomes(&lines).try_into().expect("one line");
    let expected = "configuration_reloaded err invalid_input toml decoding error";
    assert!(outcome.starts_with(expected), "{outcome}");
    assert_eq!(lines[0]["target"], format!("config:{path}"));
}

/// The order that `rig` has in flight, as a main upgrade hands it over.
fn handed_over(rig: &Rig) -> Value {
    let mut snapshots = rig.hub.task_snapshot_results();
    let snapshot = snapshots.pop().expect("a task").expect("its snapshot");
    assert!(snapshots.is_empty(), "one order is one task");
    serde_json::to_value(snapshot).expect("the snapshot on the wire")["job"].take()
}

/// The fields of the task that was `handed` over.
fn fields_of(handed: &mut Value) -> &mut serde_json::Map<String, Value> {
    let tasks = handed["Request"].as_object_mut().expect("a task");
    let fields = tasks.values_mut().next().expect("its variant");
    fields.as_object_mut().expect("its fields")
}

/// The last line of the order `handed` over, whose workers never answer: the
/// new main process, which took over in five seconds, writes it with its
/// client `connected` or gone.
fn taken_over(handed: &Value, connected: bool) -> Option<Value> {
    let mut new = Rig::new();
    let task = serde_json::from_value::<TaskSnapshot>(handed.to_owned())
        .expect("the snapshot of the old main process")
        .restore(TaskRestoreTiming {
            now: Instant::now(),
            handoff_elapsed: Duration::from_secs(5),
        })
        .expect("the task of the old main process");
    if connected {
        let client = new.connect();
        let (server, client) = new.hub.get_client_mut(&client).expect("the client");
        task.on_finish(server, &mut Some(client), true);
    } else {
        task.on_finish(&mut new.hub.server, &mut None, true);
    }
    let line = new.lines().pop();
    if let Some(elapsed) = line
        .as_ref()
        .and_then(|line| line["extras"]["elapsed_ms"].as_u64())
    {
        assert!(elapsed >= 5_000, "{elapsed} ms without the upgrade");
    }
    line
}

/// A main upgrade hands over who sent the orders in flight, so the new main
/// process signs their last line with their author, there or not. The main
/// processes before this one kept no author: a client that is still there
/// signs for them.
///
/// TO SEE THIS RED: capture `author: None` in the snapshot of one of the three
/// tasks that keep an author.
#[test]
fn a_new_main_process_signs_the_end_of_an_order_with_its_author() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let orders = [
        load_state(dir.path()),
        add_cluster("new"),
        set_metric_detail(),
    ];
    let without_event = orders_without_event().map(|(order, _)| order);
    for order in orders.into_iter().chain(without_event) {
        let mut old = Rig::new();
        let client = old.connect();
        old.send(&client, order);
        let handed = handed_over(&old);
        let mut unsigned = handed.to_owned();
        let author = fields_of(&mut unsigned).remove("author");
        assert!(author.is_some(), "the snapshot names the author");
        old.end();
        let expected = old.lines().pop().expect("the last line of the order");

        let own = ["ts", "request_ulid"];
        let expected = without(expected, &own);
        for connected in [false, true] {
            let line = taken_over(&handed, connected).expect("the last line of the order");
            assert_eq!(without(line, &own), expected, "connected: {connected}");
        }

        assert_eq!(taken_over(&unsigned, false), None, "nobody to name");
        let line = taken_over(&unsigned, true).expect("the last line of the order");
        assert_ne!(line["session_ulid"], expected["session_ulid"]);
        assert_eq!(outcomes(&[line]), outcomes(&[expected]));
    }
}

/// The main processes before this one wrote nothing about `CloseSessions`: its
/// end alone would be a line without the first one.
#[test]
fn a_close_that_began_without_a_line_ends_without_one() {
    let mut old = Rig::new();
    let client = old.connect();
    old.send(&client, close_sessions(None, None));
    let mut handed = handed_over(&old);
    let fields = fields_of(&mut handed);
    for field in ["started_at", "audit", "author"] {
        assert!(fields.remove(field).is_some(), "the snapshot has {field}");
    }
    assert_eq!(taken_over(&handed, true), None);
}

/// A main upgrade does not cut the trail of a reload in flight: the new main
/// process writes how it ended. The main processes before this one wrote no
/// such line, and hand over nothing to write it with.
///
/// TO SEE THIS RED: leave `audit` out of the snapshot of
/// `LoadStaticConfigTask` (`crates/bin/src/command/requests.rs`).
#[test]
fn a_new_main_process_writes_how_a_reload_ended() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mut old = Rig::new();
    let client = old.connect();
    let path = configuration(dir.path(), ONE_CLUSTER);
    old.send(&client, RequestType::ReloadConfiguration(path));
    let handed = handed_over(&old);
    let mut silent = handed.to_owned();
    let audit = fields_of(&mut silent).remove("audit");
    assert!(audit.is_some(), "the snapshot has what the line needs");
    old.end();

    let own = ["ts", "request_ulid"];
    let expected = old.lines().pop().expect("the last line of the reload");
    let expected = without(expected, &own);
    for connected in [false, true] {
        let line = taken_over(&handed, connected).expect("the last line of the reload");
        assert_eq!(without(line, &own), expected, "connected: {connected}");
        assert_eq!(taken_over(&silent, connected), None);
    }
}

/// The ids that an order names are where a line begins. One that holds a line
/// break, tabs and columns stays in there: it does not start a line of its own,
/// which could name any author, nor gives the line a verb before the true one.
///
/// TO SEE THIS RED: have `audit_log_context!`
/// (`crates/bin/src/command/requests.rs`) take the ids as they are.
#[test]
fn an_order_cannot_forge_a_line() {
    let forged = "x -]\n[- - x -]\tAUDIT\tCommand(verb=cluster_removed, actor_uid=1000)";
    let dir = tempfile::tempdir().expect("a temporary directory");
    let text = dir.path().join("audit.log");
    let target = text.display().to_string();
    let mut rig = Rig::with(|config| config.audit_logs_target = Some(target));
    let client = rig.connect();
    rig.send(&client, add_cluster(forged));
    let close = CloseSessions {
        cluster_id: forged.to_owned(),
        backend_id: Some(forged.to_owned()),
        address: None,
    };
    rig.send(&client, RequestType::CloseSessions(close));
    rig.answer(ResponseStatus::Ok);
    rig.end();

    let records = rig.lines();
    assert_eq!(records.len(), 4, "two lines for each order");
    let text = fs::read_to_string(text).expect("the text of the trail");
    assert_eq!(text.lines().count(), records.len(), "{text}");
    for (line, record) in text.lines().zip(&records) {
        let session = record["session_ulid"].as_str().expect("a session");
        assert!(line.starts_with(&format!("[{session} ")), "{line}");
        assert_eq!(line.split('\t').count(), 3, "{line}");
        let first_verb = line.split("verb=").nth(1).expect("a verb");
        let verb = record["verb"].as_str().expect("a verb");
        assert!(first_verb.starts_with(verb), "{line}");
        for id in ["cluster_id", "backend_id"] {
            let id = record[id].as_str().unwrap_or_default();
            assert!(!id.contains(char::is_control), "{id:?}");
        }
    }
}

/// The columns that a reader finds in a line of the text when it cuts it at every
/// `, `, and each piece at its first `=`.
fn columns(line: &str) -> Vec<(&str, &str)> {
    let (_, command) = line.split_once("Command(").expect("a command");
    let command = command.strip_suffix(')').expect("the end of the command");
    let pieces = command.split(", ");
    pieces.filter_map(|piece| piece.split_once('=')).collect()
}

/// Orders that hold `name` where a client chooses what a line says: the target of
/// each, and the reason why some are refused.
fn orders_with_a_name(name: &str, dir: &Path) -> [RequestType; 8] {
    let path = |file: String| dir.join(file).display().to_string();
    let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
    [
        add_cluster(name),
        RequestType::RemoveCluster(format!("no {name}")),
        RequestType::SaveState(path(name.to_owned())),
        RequestType::LoadState(path(format!("no {name}"))),
        RequestType::Logging(format!("sozu=no {name}")),
        RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
            address,
            sticky_name: Some(name.to_owned()),
            ..UpdateHttpListenerConfig::default()
        }),
        RequestType::SetMetricDetail(SetMetricDetail {
            client_id: "top".to_owned(),
            detail: Some(MetricDetail::DetailBackend.into()),
            reason: Some(name.to_owned()),
            ..SetMetricDetail::default()
        }),
        // The removal of a frontend that is not there. Its target does not have the name:
        // the clusters are in a column of their own.
        RequestType::remove_http_frontend(RequestHttpFrontend {
            address,
            hostname: "shared.example.com".to_owned(),
            weighted_clusters: vec![WeightedCluster::new(name, 1)],
            ..RequestHttpFrontend::default()
        }),
    ]
}

/// A name that holds a column stays in its own one: the line has the columns that it
/// has for any other name, once each. A reader could otherwise take from it the author
/// of the order, or how it ended.
///
/// TO SEE THIS RED: in `audit_log_context!`
/// (`crates/bin/src/command/requests.rs`), clean `target` or `reason` with
/// `sanitize_for_audit`.
#[test]
fn an_order_cannot_forge_a_column() {
    let trail_of = |name: &str| {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let text = dir.path().join("trail.log");
        let target = text.display().to_string();
        let mut rig = Rig::with(|config| config.audit_logs_target = Some(target));
        let client = rig.connect();
        for order in orders_with_a_name(name, dir.path()) {
            rig.send(&client, order);
            rig.answer(ResponseStatus::Ok);
            rig.end();
        }
        let transition = Event {
            kind: EventKind::MetricDetailChanged.into(),
            metric_detail: Some(MetricDetailTransition {
                transition_kind: name.to_owned(),
                client_id: Some(name.to_owned()),
                ..MetricDetailTransition::default()
            }),
            ..Event::default()
        };
        let response = WorkerResponse {
            content: Some(ContentType::Event(transition).into()),
            ..WorkerResponse::default()
        };
        rig.hub.handle_worker_response(0, response);
        let text = fs::read_to_string(text).expect("the text of the trail");
        (text, rig.lines())
    };

    let (plain, _) = trail_of("x");
    let written = plain.lines().flat_map(columns).map(|(name, _)| name);
    assert_eq!(
        written.collect::<BTreeSet<_>>(),
        BTreeSet::from(AUDIT_COLUMNS),
        "the columns of every line that Sōzu writes"
    );
    for column in AUDIT_COLUMNS {
        let name = format!("x, {column}=forged");
        let (forged, records) = trail_of(&name);
        assert_eq!(forged.lines().count(), plain.lines().count(), "{forged}");
        for (line, plain) in forged.lines().zip(plain.lines()) {
            let names = |line| columns(line).into_iter().map(|(name, _)| name);
            assert!(names(line).eq(names(plain)), "{line}");
            assert!(!line.contains("=forged"), "{line}");
        }
        let exact = |record: &&Value| record["target"].as_str().unwrap().contains(&name);
        assert_eq!(
            records.iter().filter(exact).count(),
            7,
            "the JSON keeps the name"
        );
    }
}

/// What the JSON `record` of an order holds for a `column` of its text line.
fn recorded(record: &Value, column: &str) -> String {
    let extras = &record["extras"];
    let value = match column {
        "fanout" => &extras["fanout"]["status"],
        "workers" => {
            let counts = ["workers_ok", "workers_err", "workers_expected"];
            let [ok, err, expected] = counts.map(|count| &extras["fanout"][count]);
            return format!("{ok}/{err}/{expected}");
        }
        _ => match column.strip_prefix("actor_") {
            Some(name) => &record["actor"][name],
            None => record.get(column).unwrap_or(&extras[column]),
        },
    };
    match value {
        Value::Null => "unknown".to_owned(),
        Value::String(text) => text.to_owned(),
        number => number.to_string(),
    }
}

/// The text and the JSON say the same of an order: a site can keep only one of them.
///
/// TO SEE THIS RED: leave a field out of `audit_log_context!` or of
/// `audit_record_to_json` (`crates/bin/src/command/requests.rs`).
#[test]
fn the_text_and_the_json_say_the_same_of_an_order() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let text = dir.path().join("trail.log");
    let target = text.display().to_string();
    let mut rig = Rig::with(|config| config.audit_logs_target = Some(target));
    // The id of the first client is 0, as good as none.
    let first = rig.connect();
    rig.hub.forget_client(&first);
    let client = rig.connect();
    for answer in [ResponseStatus::Ok, ResponseStatus::Failure] {
        let without_event = orders_without_event().map(|(order, _)| order);
        let named = orders_with_a_name("x", dir.path());
        for order in named.into_iter().chain(without_event) {
            rig.send(&client, order);
            rig.answer(answer);
            rig.end();
        }
    }

    let text = fs::read_to_string(text).expect("the text of the trail");
    let records = rig.lines();
    assert_eq!(text.lines().count(), records.len(), "{text}");
    let mut written = BTreeSet::new();
    for (line, record) in text.lines().zip(&records) {
        let ids = ["session_ulid", "request_ulid", "cluster_id", "backend_id"];
        let ids = ids.map(|id| record[id].as_str().unwrap_or("-"));
        assert!(
            line.starts_with(&format!("[{}]\t", ids.join(" "))),
            "{line}"
        );
        let columns = columns(line);
        for (column, value) in &columns {
            // Each of the two reads the clock.
            if *column != "ts" {
                assert_eq!(*value, recorded(record, column), "{column} of {line}");
            }
        }
        let names: BTreeSet<_> = columns.into_iter().map(|(name, _)| name).collect();
        let extras = record["extras"].as_object().expect("the extras");
        for key in extras.keys() {
            assert!(names.contains(key.as_str()), "{key} is not in {line}");
        }
        written.extend(names);
    }
    // The line of a worker has these two, and a shape of its own.
    let of_a_worker = ["worker_id", "transition_kind"];
    let of_an_order = AUDIT_COLUMNS.into_iter();
    let of_an_order = of_an_order.filter(|column| !of_a_worker.contains(column));
    assert_eq!(written, of_an_order.collect());
}

/// A text line holds at most 256 characters of a reason: a longer one is cut there, and
/// ends with `…`. One of exactly 256 characters is whole, and so is the longest lease id
/// that is accepted. The JSON record cuts the reason of a lease only, without a mark.
///
/// TO SEE THIS RED: in `audit_log_context!` or `audit_record_to_json`
/// (`crates/bin/src/command/requests.rs`), take one character more, or one less.
#[test]
fn a_long_reason_is_cut_in_the_text() {
    const REFUSAL: &str = "Invalid log level: sozu=";
    let of_length = |length: usize| "x".repeat(length);

    let dir = tempfile::tempdir().expect("a temporary directory");
    let text = dir.path().join("trail.log");
    let target = text.display().to_string();
    let mut rig = Rig::with(|config| config.audit_logs_target = Some(target));
    let client = rig.connect();
    for length in [256, 257] {
        let filter = of_length(length - REFUSAL.len());
        rig.send(&client, RequestType::Logging(format!("sozu={filter}")));
        let lease = SetMetricDetail {
            client_id: of_length(64),
            detail: Some(MetricDetail::DetailBackend.into()),
            reason: Some(of_length(length)),
            ..SetMetricDetail::default()
        };
        rig.send(&client, RequestType::SetMetricDetail(lease));
    }

    let text = fs::read_to_string(text).expect("the text of the trail");
    let written = |line: &str, column: &str| {
        let (_, value) = columns(line)
            .into_iter()
            .find(|(name, _)| *name == column)
            .unwrap_or_else(|| panic!("no {column} in {line}"));
        value.to_owned()
    };
    let lines: Vec<_> = text.lines().zip(rig.lines()).collect();
    let [refused, lease, refused_longer, lease_longer] = &lines[..] else {
        panic!("a line for each order: {text}");
    };
    for (cut, (refused, record), (lease, lease_record)) in
        [("", refused, lease), ("…", refused_longer, lease_longer)]
    {
        let whole = record["extras"]["reason"].as_str().expect("a reason");
        assert_eq!(whole.len(), 256 + usize::from(!cut.is_empty()));
        assert!(whole.starts_with(REFUSAL), "{whole}");
        assert_eq!(
            written(refused, "reason"),
            format!("{}{cut}", &whole[..256])
        );

        let [reason, id] = [of_length(256), of_length(64)];
        assert_eq!(
            written(lease, "metric_detail_reason"),
            format!("{reason}{cut}")
        );
        assert_eq!(written(lease, "lease_id"), id);
        let extras = &lease_record["extras"];
        assert_eq!(extras["metric_detail_reason"], reason);
        assert_eq!(extras["lease_id"], id);
    }
}

/// A request from a UID that `command_allowed_uids` does not list is on the
/// trail, reads included, and does nothing else. The line says how many it
/// stands for, so a peer that asks in a loop does not fill the disk.
///
/// TO SEE THIS RED: in `refuse_uid` (`crates/bin/src/command/requests.rs`),
/// drop the line, or write one whatever the ledger answers.
#[test]
fn a_refused_uid_is_on_the_trail_and_cannot_fill_it() {
    METRICS.with(|metrics| metrics.borrow_mut().clear_local());
    let mut rig = Rig::with(|config| config.command_allowed_uids = Some(vec![]));
    let state = rig.hub.server.state.hash_state();
    let client = rig.connect();
    for _ in 0..500 {
        rig.send(&client, add_cluster("new"));
        rig.send(&client, RequestType::Status(Status {}));
    }
    // A new connection has no line of its own either.
    rig.hub.forget_client(&client);
    let client = rig.connect();
    rig.send(&client, add_cluster("new"));

    let lines = rig.lines();
    let targets: Vec<_> = lines.iter().map(|line| &line["target"]).collect();
    assert_eq!(
        targets,
        ["request:AddCluster refusals:1", "request:Status refusals:1"]
    );
    assert_eq!(
        outcomes(&lines),
        ["request_refused err uid_not_permitted"; 2]
    );
    assert_eq!(counter("config.request_refused"), 1001, "every refusal");
    let after = rig.hub.server.state.hash_state();
    assert_eq!(after, state, "nothing applied");
    assert_eq!(rig.hub.live_task_count(), 0, "nothing sent to the worker");
    assert!(rig.hub.server.pending_audit_events.is_empty(), "no change");
}

/// The allow list changes nothing for the UIDs it holds.
#[cfg(target_os = "linux")]
#[test]
fn a_listed_uid_is_not_refused() {
    // SAFETY: `geteuid` reads the credentials of the process, nothing else.
    let own = unsafe { libc::geteuid() };
    let mut rig = Rig::with(|config| config.command_allowed_uids = Some(vec![own]));
    let client = rig.connect();
    rig.send(&client, add_cluster("new"));
    rig.answer(ResponseStatus::Ok);
    rig.end();
    assert_eq!(outcomes(&rig.lines()), ["cluster_added ok"; 2]);
}

/// A logging filter becomes the `RUST_LOG` of the workers to come, so one that the
/// environment cannot hold is refused. A NUL stopped the main process, and with a filter
/// of 128 KiB no worker could start.
///
/// TO SEE THIS RED: in `set_logging_level` (`crates/bin/src/command/requests.rs`), leave
/// `refusal_of_environment` out.
#[test]
fn a_filter_that_the_environment_cannot_hold_is_refused() {
    let mut rig = Rig::new();
    let client = rig.connect();
    let long = "x".repeat(128 * 1024);
    for name in ["so\0zu", &long] {
        rig.send(&client, RequestType::Logging(format!("error,{name}=info")));
    }
    for line in rig.lines() {
        assert_eq!(line["result"], "err");
        assert_eq!(line["extras"]["error_code"], "invalid_input");
    }
    assert_eq!(rig.lines().len(), 2);
    assert_eq!(rig.hub.live_task_count(), 0, "no order left for the worker");
}
