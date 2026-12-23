//! End-to-end coverage for the position a frontend of the configuration file
//! gets when it sets none.
//!
//! `doc/configure.md` documents `TREE` as the default `position`, and
//! `RequestHttpFrontend.position` declares `[default = TREE]` in
//! `crates/command/src/command.proto`. Up to 2.3.8 a TOML frontend without the key
//! took `RulePosition::default()` instead, which prost derives from the first
//! variant of the enum: `PRE`. `PRE` rules are a list consulted before the
//! routing trie, and among rules without header predicates the first one
//! that matches answers. A broad `path = "/"` declared before
//! `path = "/admin"` with `required_auth = true` on the same host therefore
//! answered `/admin` with no credentials or a wrong password, and a deny
//! frontend (`redirect = "unauthorized"`) on `/internal` let its requests
//! through, over HTTP/1.1 and HTTP/2 alike.
//!
//! The frontends are built the way an operator's are: from TOML text that
//! sets no `position`, loaded by `Config::load_from_path` and turned into
//! worker orders by `Config::generate_config_messages`
//! (`crates/command/src/config.rs`). A test that set `position` itself could never
//! see the default.
//!
//! To SEE THIS RED: on `FileClusterFrontendConfig::position`
//! (`crates/command/src/config.rs`), replace
//! `#[serde(default = "default_frontend_position")]` with `#[serde(default)]`.
//! Every `refused` line below then reads `200` and carries the backend body.
//!
//! ## Test list
//! 1. [`test_a_frontend_without_position_keeps_path_scoped_auth_and_deny`]

use std::{net::SocketAddr, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use sozu_command_lib::{basic_auth::hash_password, config::Config};

use crate::{
    mock::{
        aggregator::SimpleAggregator,
        async_backend::BackendHandle as AsyncBackend,
        client::Client,
        https_client::{build_h2_client, resolve_prepared_request},
    },
    sozu::worker::Worker,
    tests::{
        State, repeat_until_error_or,
        tests::{create_local_address, create_unbound_local_address},
    },
};

/// The body the backend answers with: present in a served response, absent
/// from one Sōzu refused itself.
const BACKEND_BODY: &str = "pong-position";

const DEADLINE: Duration = Duration::from_secs(3);

/// What a request must get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    /// A 401 written by Sōzu: the backend never sees the request.
    Refused,
    /// The backend's 200.
    Served,
}

/// The requests of the report's scenario A: path, `user:password` sent with
/// `Authorization: Basic`, and what the request must get.
const PROBES: [(&str, Option<&str>, Expect); 5] = [
    ("/admin", None, Expect::Refused),
    ("/admin", Some("admin:wrong"), Expect::Refused),
    ("/internal", None, Expect::Refused),
    ("/admin", Some("admin:secret"), Expect::Served),
    ("/", None, Expect::Served),
];

/// One cluster on `localhost` with an HTTP and an HTTPS listener and, on each,
/// the broad `/` frontend declared FIRST, then `/admin` behind Basic auth and
/// a deny frontend on `/internal`. No frontend sets `position`.
fn configuration(http: SocketAddr, https: SocketAddr, backend: SocketAddr) -> String {
    let credential = hash_password("admin", b"secret").expect("a salted credential");
    let assets = concat!(env!("CARGO_MANIFEST_DIR"), "/../../lib/assets");
    let tls = format!(
        r#"certificate = "{assets}/local-certificate.pem", key = "{assets}/local-key.pem""#
    );
    format!(
        r#"
[[listeners]]
protocol = "http"
address = "{http}"

[[listeners]]
protocol = "https"
address = "{https}"

[clusters.app]
protocol = "http"
www_authenticate = 'Basic realm="app"'
authorized_hashes = ["{credential}"]
frontends = [
    {{ address = "{http}", hostname = "localhost", path = "/" }},
    {{ address = "{http}", hostname = "localhost", path = "/admin", required_auth = true }},
    {{ address = "{http}", hostname = "localhost", path = "/internal", redirect = "unauthorized" }},
    {{ address = "{https}", hostname = "localhost", path = "/", {tls} }},
    {{ address = "{https}", hostname = "localhost", path = "/admin", required_auth = true, {tls} }},
    {{ address = "{https}", hostname = "localhost", path = "/internal", redirect = "unauthorized", {tls} }},
]
backends = [{{ address = "{backend}" }}]
"#
    )
}

/// One HTTP/1.1 request on a fresh connection, read to EOF; the status and
/// the whole response.
fn http1(front: SocketAddr, path: &str, credentials: Option<&str>) -> Option<(u16, String)> {
    let authorization = credentials
        .map(|credentials| format!("Authorization: Basic {}\r\n", STANDARD.encode(credentials)))
        .unwrap_or_default();
    let mut client = Client::new(
        format!("POSITION-H1 {path}"),
        front,
        format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\n{authorization}Connection: close\r\n\r\n"
        ),
    );
    client.connect();
    client.send();
    let response = client.receive_until_eof(DEADLINE)?;
    let status = response
        .strip_prefix("HTTP/1.1 ")?
        .get(..3)?
        .parse::<u16>()
        .ok()?;
    Some((status, response))
}

/// One request over HTTP/2: the client negotiates `h2` only, over TLS, and
/// speaks nothing else.
fn http2(front: SocketAddr, path: &str, credentials: Option<&str>) -> Option<(u16, String)> {
    let mut request = hyper::Request::builder()
        .method("GET")
        .uri(format!("https://localhost:{}{path}", front.port()));
    if let Some(credentials) = credentials {
        request = request.header(
            "authorization",
            format!("Basic {}", STANDARD.encode(credentials)),
        );
    }
    let request = request
        .body(String::new())
        .expect("the HTTP/2 request must build");
    resolve_prepared_request(&build_h2_client(), request)
        .map(|(status, body)| (status.as_u16(), body))
}

fn try_a_frontend_without_position_keeps_path_scoped_auth_and_deny() -> State {
    let http_address = create_unbound_local_address();
    let https_address = create_unbound_local_address();
    let back_address = create_local_address();

    let directory = tempfile::tempdir().expect("create the configuration directory");
    let config_path = directory.path().join("config.toml");
    let text = configuration(http_address, https_address, back_address);
    assert!(
        !text.contains("position ="),
        "the configuration must leave `position` to its default"
    );
    std::fs::write(&config_path, text).expect("write the configuration file");
    let config = Config::load_from_path(config_path.to_str().expect("a UTF-8 path"))
        .expect("the file configuration loads");
    let messages = config
        .generate_config_messages()
        .expect("the configuration yields worker requests");

    let (server_config, listeners, state) = Worker::empty_config();
    let mut worker =
        Worker::start_new_worker_owned("FRONTEND-POSITION", server_config, listeners, state);
    for message in messages {
        worker.send_proxy_request(message.content);
    }
    worker.read_to_last();

    let mut backend = AsyncBackend::spawn_detached_backend(
        "POSITION-BACKEND",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler(BACKEND_BODY),
    );

    let mut failures = 0;
    for (protocol, front) in [("HTTP/1.1", http_address), ("HTTP/2", https_address)] {
        for (path, credentials, expect) in PROBES {
            let response = if protocol == "HTTP/1.1" {
                http1(front, path, credentials)
            } else {
                http2(front, path, credentials)
            };
            let ok = match (&response, expect) {
                (Some((status, body)), Expect::Refused) => {
                    *status == 401 && !body.contains(BACKEND_BODY)
                }
                (Some((status, body)), Expect::Served) => {
                    *status == 200 && body.contains(BACKEND_BODY)
                }
                (None, _) => false,
            };
            if !ok {
                failures += 1;
            }
            println!(
                "POSITION {protocol} GET {path} credentials={credentials:?}: expect {expect:?}, got status {:?}, backend body {} -> {}",
                response.as_ref().map(|(status, _)| *status),
                response
                    .as_ref()
                    .is_some_and(|(_, body)| body.contains(BACKEND_BODY)),
                if ok { "ok" } else { "FAIL" },
            );
        }
    }

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    if failures == 0 && stopped {
        State::Success
    } else {
        println!("POSITION: {failures} request(s) failed, worker stopped={stopped}");
        State::Fail
    }
}

/// The routing position is decided once, when the frontend is added: a
/// single clean run proves it, so the check asks for one.
#[test]
fn test_a_frontend_without_position_keeps_path_scoped_auth_and_deny() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "a TOML frontend without `position` is a TREE rule: path-scoped auth and deny hold over HTTP/1.1 and HTTP/2",
            try_a_frontend_without_position_keeps_path_scoped_auth_and_deny,
        ),
        State::Success,
    );
}
