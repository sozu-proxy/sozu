//! What the audit trail holds of the orders sent on the command socket.
//!
//! Each test drives a real [`CommandHub`] that has one worker, and reads the
//! trail where an operator does: in the file of `audit_logs_json_target`.

use std::{
    fs,
    io::Write as _,
    os::{fd::AsRawFd, unix::net::UnixStream as StdUnixStream},
    path::{Path, PathBuf},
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
        AddBackend, CloseSessions, Cluster, Event, HealthCheckConfig, MetricDetail,
        QueryClustersHashes, QueryHealthChecks, QueryMaxConnectionsPerIp,
        QueryMaxConnectionsPerSubnet, RemoveBackend, RequestHttpFrontend, ResponseStatus, RunState,
        SetHealthCheck, SetMetricDetail, SocketAddress, Status, WorkerRequest, WorkerResponse,
        filtered_metrics, request::RequestType,
    },
    ready::Ready,
    scm_socket::ScmSocket,
};
use sozu_lib::metrics::METRICS;

use super::server::{CommandHub, TaskRestoreTiming, TaskSnapshot};

/// Name of the trail in the directory of a [`Rig`].
const TRAIL: &str = "audit.jsonl";
/// The cluster that a [`Rig`] has from the start.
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
    /// `ScmSocket` borrows the descriptor of the first one.
    _scm: (StdUnixStream, StdUnixStream),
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
        let scm = StdUnixStream::pair().expect("a pair of sockets");
        let scm_socket = ScmSocket::new(scm.0.as_raw_fd()).expect("an SCM socket");
        hub.server
            .register_worker(0, 0, main_side, scm_socket)
            .expect("a worker");
        for session in hub.server.workers.values_mut() {
            session.run_state = RunState::Running;
        }
        hub.server
            .state
            .dispatch(&add_cluster(SERVED).into())
            .expect("a cluster");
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

    /// End every order: those the worker did not answer time out.
    fn end(&mut self) {
        let late = Instant::now() + Duration::from_secs(100_000);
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

fn close_sessions(backend_id: Option<&str>, address: Option<SocketAddress>) -> RequestType {
    RequestType::CloseSessions(CloseSessions {
        cluster_id: SERVED.to_owned(),
        backend_id: backend_id.map(ToOwned::to_owned),
        address,
    })
}

/// The orders that go to the workers and raise no event, with the verb, the
/// target, the cluster and the backend that their lines name.
fn orders_without_event() -> [(RequestType, Value); 7] {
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
    let address = SocketAddress::new_v4(127, 0, 0, 1, 1026);
    [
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
    METRICS.with(|metrics| metrics.borrow_mut().clear_local());
    let mut rig = Rig::new();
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

/// Reading leaves nothing on the trail. The orders on backends are the only
/// changes that leave nothing either (`doc/observability.md`, "Changes without
/// a line").
#[test]
fn what_leaves_no_line() {
    let backend = AddBackend {
        cluster_id: SERVED.to_owned(),
        backend_id: "served-0".to_owned(),
        address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
        ..AddBackend::default()
    };
    let removal = RemoveBackend {
        cluster_id: backend.cluster_id.to_owned(),
        backend_id: backend.backend_id.to_owned(),
        address: backend.address,
    };
    let mut rig = Rig::new();
    let client = rig.connect();
    for order in [
        RequestType::Status(Status {}),
        RequestType::QueryClustersHashes(QueryClustersHashes {}),
        RequestType::QueryHealthChecks(QueryHealthChecks::default()),
        RequestType::QueryMaxConnectionsPerIp(QueryMaxConnectionsPerIp {}),
        RequestType::QueryMaxConnectionsPerSubnet(QueryMaxConnectionsPerSubnet {}),
        RequestType::AddBackend(backend),
        RequestType::RemoveBackend(removal),
    ] {
        rig.send(&client, order);
        rig.answer(ResponseStatus::Ok);
        rig.end();
    }
    assert_eq!(rig.lines(), Vec::<Value>::new());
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
        let mut snapshots = old.hub.task_snapshot_results();
        let snapshot = snapshots.pop().expect("a task").expect("its snapshot");
        assert!(snapshots.is_empty(), "one order is one task");
        let handed =
            serde_json::to_value(snapshot).expect("the snapshot on the wire")["job"].take();
        let mut unsigned = handed.to_owned();
        let fields = unsigned["Request"].as_object_mut().expect("a task");
        for fields in fields.values_mut() {
            let author = fields.as_object_mut().expect("its fields").remove("author");
            assert!(author.is_some(), "the snapshot names the author");
        }
        old.end();
        let expected = old.lines().pop().expect("the last line of the order");

        let upgrade = Duration::from_secs(5);
        let take_over = |handed: &Value, connected: bool| {
            let mut new = Rig::new();
            let task = serde_json::from_value::<TaskSnapshot>(handed.to_owned())
                .expect("the snapshot of the old main process")
                .restore(TaskRestoreTiming {
                    now: Instant::now(),
                    handoff_elapsed: upgrade,
                })
                .expect("the task of the old main process");
            if connected {
                let client = new.connect();
                let (server, client) = new.hub.get_client_mut(&client).expect("the client");
                task.on_finish(server, &mut Some(client), true);
            } else {
                task.on_finish(&mut new.hub.server, &mut None, true);
            }
            new.lines().pop()
        };
        let own = ["ts", "request_ulid"];
        let expected = without(expected, &own);
        for connected in [false, true] {
            let line = take_over(&handed, connected).expect("the last line of the order");
            if let Some(elapsed) = line["extras"]["elapsed_ms"].as_u64() {
                assert!(elapsed >= 5_000, "{elapsed} ms without the upgrade");
            }
            assert_eq!(without(line, &own), expected, "connected: {connected}");
        }

        assert_eq!(take_over(&unsigned, false), None, "nobody to name");
        let line = take_over(&unsigned, true).expect("the last line of the order");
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
    let snapshot = old.hub.task_snapshot_results().pop().expect("a task");
    let snapshot = snapshot.expect("its snapshot");
    let mut handed =
        serde_json::to_value(snapshot).expect("the snapshot on the wire")["job"].take();
    let fields = handed["Request"]["CloseSessions"]
        .as_object_mut()
        .expect("its fields");
    for field in ["started_at", "audit", "author"] {
        assert!(fields.remove(field).is_some(), "the snapshot has {field}");
    }

    let mut new = Rig::new();
    let client = new.connect();
    let (server, client) = new.hub.get_client_mut(&client).expect("the client");
    serde_json::from_value::<TaskSnapshot>(handed)
        .expect("the snapshot of the old main process")
        .restore(TaskRestoreTiming {
            now: Instant::now(),
            handoff_elapsed: Duration::ZERO,
        })
        .expect("the task of the old main process")
        .on_finish(server, &mut Some(client), true);
    assert_eq!(new.lines(), Vec::<Value>::new());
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
