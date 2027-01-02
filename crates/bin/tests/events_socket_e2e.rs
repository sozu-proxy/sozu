//! `events_socket` end-to-end test: `sozu start` must publish one
//! `BackendEvent` per backend state change on the dedicated read-only socket,
//! carrying the cluster's folded frontend tags, and must keep the control-plane
//! audit trail off it (#2001).
//!
//! Spawns the real `sozu` binary (`CARGO_BIN_EXE_sozu`) with one worker, a real
//! HTTP listener, one cluster with a tagged frontend and a one-second health
//! check, and a backend pointing at a `TcpListener` this test owns. Dropping
//! that listener takes the backend down; binding it again brings it back.
//!
//! What it holds, beyond "events arrive":
//!
//! - only the six backend-health kinds reach the socket — a `cluster add` run
//!   during the window must not;
//! - every frame carries the tags folded from the frontend, and
//!   `frontend_count`;
//! - `sequence` increases strictly, so a reader can tell a gap from a restart;
//! - what happens while nobody reads has its numbers, so the next reader finds
//!   out how many events it missed, and `counted_since` tells another Sōzu;
//! - a concurrent `SubscribeEvents` client still receives the plain, tagless
//!   `Event`, which #2001 requires to stay unchanged;
//! - the socket file carries the configured mode.
//!
//! `#[ignore]`d so a contributor's `cargo test` stays fast; CI runs it from its
//! process-level e2e step. Run it by hand with:
//!
//! ```bash
//! cargo test -p sozu --test events_socket_e2e -- --ignored --nocapture
//! ```
#![cfg(target_os = "linux")]

use std::{
    io::Read,
    net::TcpListener,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use prost::Message;
use sozu_command_lib::proto::command::{
    BackendEvent, EventKind, Response, ResponseContent, response_content::ContentType,
};
use sozu_lib::testing::provide_port;

/// Long enough for a one-second probe interval plus scheduling jitter.
const TRANSITION_TIMEOUT: Duration = Duration::from_secs(25);

fn master_answers(config_path: &Path) -> bool {
    Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args(["-c", config_path.to_str().unwrap(), "status"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn stop(mut master: Child) {
    let _ = kill(Pid::from_raw(master.id() as i32), Signal::SIGTERM);
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        if master.try_wait().expect("try_wait").is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = master.kill();
    let _ = master.wait();
}

/// Reads length-prefixed `Response` frames off the events socket.
///
/// The framing is the command channel's: an 8-byte little-endian total size
/// that *includes* the prefix itself, then the protobuf payload.
struct EventReader {
    stream: UnixStream,
    buffer: Vec<u8>,
}

impl EventReader {
    fn connect(path: &Path) -> Self {
        let stream = UnixStream::connect(path).expect("connect to the events socket");
        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .expect("set a read timeout");
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    /// Pull whatever is available and decode every whole frame in it.
    fn drain(&mut self) -> Vec<BackendEvent> {
        let mut scratch = [0u8; 8192];
        loop {
            match self.stream.read(&mut scratch) {
                Ok(0) => break,
                Ok(read) => self.buffer.extend_from_slice(&scratch[..read]),
                Err(_) => break, // timeout or would-block: nothing more for now
            }
        }

        let mut events = Vec::new();
        loop {
            const PREFIX: usize = size_of::<usize>();
            if self.buffer.len() < PREFIX {
                break;
            }
            let total = usize::from_le_bytes(
                self.buffer[..PREFIX]
                    .try_into()
                    .expect("the prefix is exactly usize-sized"),
            );
            assert!(
                total >= PREFIX,
                "a frame's declared size counts the prefix, got {total}"
            );
            let payload_len = total - PREFIX;
            if self.buffer.len() < PREFIX + payload_len {
                break; // partial frame, wait for the rest
            }
            let payload = &self.buffer[PREFIX..PREFIX + payload_len];
            let response = Response::decode(payload).expect("a Response frame");
            match response.content {
                Some(ResponseContent {
                    content_type: Some(ContentType::BackendEvent(event)),
                }) => events.push(event),
                other => panic!("the events socket must carry only BackendEvent, got {other:?}"),
            }
            self.buffer.drain(..PREFIX + payload_len);
        }
        events
    }

    /// Subscribe on the *command* socket instead, and decode the plain
    /// `Event`s the unchanged `SubscribeEvents` bus delivers.
    fn subscribe_on_command_socket(path: &Path) -> Self {
        use sozu_command_lib::proto::command::{Request, SubscribeEvents, request::RequestType};

        let mut stream = UnixStream::connect(path).expect("connect to the command socket");
        let request: Request = RequestType::SubscribeEvents(SubscribeEvents {}).into();
        let payload = request.encode_to_vec();
        let total = payload.len() + size_of::<usize>();
        let mut frame = total.to_le_bytes().to_vec();
        frame.extend_from_slice(&payload);
        std::io::Write::write_all(&mut stream, &frame).expect("send SubscribeEvents");
        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .expect("set a read timeout");
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    /// Decode whatever the command socket has delivered as plain `Event`s,
    /// ignoring the `Ok`/`Failure` envelopes that are not events.
    fn drain_plain_events(&mut self) -> Vec<sozu_command_lib::proto::command::Event> {
        let mut scratch = [0u8; 8192];
        loop {
            match self.stream.read(&mut scratch) {
                Ok(0) => break,
                Ok(read) => self.buffer.extend_from_slice(&scratch[..read]),
                Err(_) => break,
            }
        }

        let mut events = Vec::new();
        loop {
            const PREFIX: usize = size_of::<usize>();
            if self.buffer.len() < PREFIX {
                break;
            }
            let total = usize::from_le_bytes(
                self.buffer[..PREFIX]
                    .try_into()
                    .expect("the prefix is exactly usize-sized"),
            );
            if total < PREFIX || self.buffer.len() < total {
                break;
            }
            let payload = &self.buffer[PREFIX..total];
            if let Ok(response) = Response::decode(payload)
                && let Some(ResponseContent {
                    content_type: Some(ContentType::Event(event)),
                }) = response.content
            {
                events.push(event);
            }
            self.buffer.drain(..total);
        }
        events
    }

    /// Collect frames until `wanted` kinds have all been seen, or time out.
    fn collect_until(&mut self, wanted: &[EventKind]) -> Vec<BackendEvent> {
        let deadline = Instant::now() + TRANSITION_TIMEOUT;
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            seen.extend(self.drain());
            if wanted
                .iter()
                .all(|kind| seen.iter().any(|event| event.kind == *kind as i32))
            {
                return seen;
            }
            thread::sleep(Duration::from_millis(100));
        }
        panic!(
            "timed out waiting for {wanted:?}; saw {:?}",
            seen.iter().map(|event| event.kind).collect::<Vec<_>>()
        );
    }
}

#[test]
#[ignore = "process-level: spawns a real master and worker; run from the dedicated CI step or with --ignored (see module docs)"]
fn the_events_socket_publishes_backend_transitions_with_cluster_tags() {
    // The socket path must stay under SUN_LEN (~108 bytes) once the temp
    // directory is prepended, so the file names here are deliberately short.
    let temp = tempfile::tempdir().expect("tempdir");
    let command_socket = temp.path().join("c.sock");
    let events_socket = temp.path().join("e.sock");
    let config_path = temp.path().join("config.toml");

    // Owned by the test: dropping it takes the backend down, re-binding brings
    // it back. Bound before sozu starts so the first probe succeeds.
    let backend_port = provide_port();
    let backend = TcpListener::bind(("127.0.0.1", backend_port)).expect("bind the backend");
    let proxy_port = provide_port();

    let config = format!(
        r#"
command_socket = "{command}"
events_socket = "{events}"
events_socket_mode = "0600"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 1
worker_automatic_restart = false
handle_process_affinity = false
log_level = "info"
log_target = "stderr"
max_connections = 100
activate_listeners = true
buffer_size = 16393

[[listeners]]
protocol = "http"
address = "127.0.0.1:{proxy_port}"

[clusters.testapp]
protocol = "http"
load_balancing = "ROUND_ROBIN"

[clusters.testapp.health_check]
# A connect-only probe: this test's backend is a bare `TcpListener`, which
# accepts (the kernel backlog answers) but never speaks HTTP, so an HTTP probe
# would connect and then time out and the cluster would never recover.
mode = "TCP"
uri = "/"
interval = 1
timeout = 1
healthy_threshold = 1
unhealthy_threshold = 1

[[clusters.testapp.frontends]]
address = "127.0.0.1:{proxy_port}"
hostname = "test.local"
path = "/"
position = "TREE"
tags = {{ owner = "team-a", env = "prod" }}

[[clusters.testapp.backends]]
address = "127.0.0.1:{backend_port}"
backend_id = "b1"
"#,
        command = command_socket.display(),
        events = events_socket.display(),
    );
    std::fs::write(&config_path, &config).expect("write config");

    let start = || {
        let master = Command::new(env!("CARGO_BIN_EXE_sozu"))
            .env_remove("RUST_LOG")
            .args(["start", "-c", config_path.to_str().unwrap()])
            .spawn()
            .expect("spawn sozu start");

        let ready_by = Instant::now() + Duration::from_secs(20);
        while !master_answers(&config_path) {
            if Instant::now() > ready_by {
                stop(master);
                panic!("the master never answered on {}", command_socket.display());
            }
            thread::sleep(Duration::from_millis(100));
        }
        master
    };
    let master = start();

    // The mode is applied right after `bind(2)`, before anything accepts.
    let mode = std::fs::metadata(&events_socket)
        .expect("stat the events socket")
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(
        mode, 0o600,
        "the events socket must carry its configured mode"
    );

    let mut reader = EventReader::connect(&events_socket);
    // #2001 requires the existing bus to keep working unchanged, so a
    // subscriber on the command socket must still see the same transitions as
    // plain, tagless `Event`s.
    let mut subscriber = EventReader::subscribe_on_command_socket(&command_socket);

    // A control-plane verb, run while the reader is attached: its audit event
    // goes to `SubscribeEvents` and must never reach this socket.
    let noise = Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args([
            "-c",
            config_path.to_str().unwrap(),
            "cluster",
            "add",
            "--id",
            "noise",
            "--load-balancing-policy",
            "round_robin",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    assert!(noise.is_ok_and(|status| status.success()), "cluster add");

    // --- down -------------------------------------------------------------
    drop(backend);
    let down = reader.collect_until(&[
        EventKind::HealthCheckUnhealthy,
        EventKind::NoAvailableBackends,
    ]);

    // --- up ---------------------------------------------------------------
    let backend = TcpListener::bind(("127.0.0.1", backend_port)).expect("re-bind the backend");
    let up = reader.collect_until(&[EventKind::HealthCheckHealthy, EventKind::ClusterRecovered]);
    drop(backend);

    let all: Vec<BackendEvent> = down.into_iter().chain(up).collect();
    let mut plain = subscriber.drain_plain_events();

    // --- down again, and nobody reads --------------------------------------
    drop(reader);
    let unhealthy = EventKind::HealthCheckUnhealthy as i32;
    let heard_by = Instant::now() + TRANSITION_TIMEOUT;
    while plain.iter().filter(|event| event.kind == unhealthy).count() < 2 {
        assert!(Instant::now() < heard_by, "the backend never went down");
        plain.extend(subscriber.drain_plain_events());
    }

    // --- up, and somebody reads again --------------------------------------
    let mut reader = EventReader::connect(&events_socket);
    let backend = TcpListener::bind(("127.0.0.1", backend_port)).expect("re-bind the backend");
    let mut again = reader.collect_until(&[EventKind::HealthCheckHealthy]);
    stop(master);
    again.extend(reader.drain());
    plain.extend(subscriber.drain_plain_events());

    // --- Sōzu starts again --------------------------------------------------
    let master = start();
    let mut reader = EventReader::connect(&events_socket);
    drop(backend);
    let anew = reader.collect_until(&[EventKind::HealthCheckUnhealthy]);
    stop(master);

    // The unchanged bus: same transitions, as `Event`, which has no tags at
    // all — proving the richer payload is confined to the dedicated socket.
    assert!(
        plain
            .iter()
            .any(|event| event.kind == EventKind::HealthCheckUnhealthy as i32),
        "the SubscribeEvents bus must still deliver backend transitions, saw {:?}",
        plain.iter().map(|event| event.kind).collect::<Vec<_>>()
    );

    // Only the six health kinds, and in particular nothing from the audit
    // trail the `cluster add` above raised.
    for event in &all {
        let kind = EventKind::try_from(event.kind).expect("a known EventKind");
        assert!(
            matches!(
                kind,
                EventKind::BackendDown
                    | EventKind::BackendUp
                    | EventKind::HealthCheckHealthy
                    | EventKind::HealthCheckUnhealthy
                    | EventKind::NoAvailableBackends
                    | EventKind::ClusterRecovered
            ),
            "{kind:?} must not reach the events socket"
        );
        assert_ne!(
            kind,
            EventKind::ClusterAdded,
            "a control-plane audit event reached the events socket"
        );
    }

    // Every frame names the reporting worker and carries the folded tags of
    // the one frontend routing to the cluster.
    for event in all.iter().filter(|e| e.cluster_id.is_some()) {
        assert_eq!(event.cluster_id.as_deref(), Some("testapp"));
        assert_eq!(event.worker_id, 0, "one worker was configured");
        assert_eq!(
            event.frontend_count, 1,
            "exactly one frontend routes to the cluster"
        );
        let owner = event.tags.get("owner").expect("the owner tag");
        assert_eq!(owner.values, vec!["team-a".to_string()]);
        let env = event.tags.get("env").expect("the env tag");
        assert_eq!(env.values, vec!["prod".to_string()]);
        assert!(event.timestamp > 0, "the publisher stamps a timestamp");
    }

    // Strictly increasing, so a reader can distinguish a gap (events it
    // missed) from a restart (the counter going backwards).
    let sequences: Vec<u64> = all.iter().map(|event| event.sequence).collect();
    assert!(
        sequences.windows(2).all(|pair| pair[0] < pair[1]),
        "sequence must increase strictly, got {sequences:?}"
    );

    // The subscriber heard of every transition since the start, so their number
    // is the one of the last. TO SEE THIS RED: in
    // `CommandHub::publish_backend_event`, count only what a reader is told.
    let transitions = plain
        .iter()
        .filter(|event| {
            matches!(
                event.kind(),
                EventKind::BackendDown
                    | EventKind::BackendUp
                    | EventKind::HealthCheckHealthy
                    | EventKind::HealthCheckUnhealthy
                    | EventKind::NoAvailableBackends
                    | EventKind::ClusterRecovered
            )
        })
        .count();
    let (last, next) = (all.last().expect("an event"), &again[0]);
    assert!(
        next.sequence > last.sequence + 1,
        "the events that nobody read are missing between {} and {}",
        last.sequence,
        next.sequence
    );
    assert_eq!(
        again.last().map(|event| event.sequence),
        Some(transitions as u64)
    );
    assert!(next.counted_since.is_some());
    assert_eq!(next.counted_since, last.counted_since, "Sōzu ran on");
    // TO SEE THIS RED: in `Server::with_system`, give `events_counted_since` a constant.
    assert!(anew[0].counted_since.is_some());
    assert_ne!(anew[0].counted_since, next.counted_since, "another Sōzu");
}
