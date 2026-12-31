//! A backend's `101 Switching Protocols` that switches to no protocol the
//! client offered.
//!
//! RFC 9110 §7.8 has a server that sends 101 send an `Upgrade` field naming
//! the protocol(s) it switches to, and forbids it to switch to a protocol
//! the client did not indicate. `HttpContext::on_response_headers`
//! (`crates/proto/src/protocol/kawa_h1/editor.rs`) therefore honours a 101 to a
//! request that asked for an upgrade only when its `Upgrade` names at least
//! one protocol, and only protocols the forwarded request offered
//! (`HttpContext::upgrade_offer`). Before, any 101 to such a request opened
//! the tunnel: a backend route that answers a client-chosen status (an
//! httpbin-style `/status/101`) on an open path is enough, the backend keeps
//! speaking HTTP/1.1 on the connection, and the client's next requests reach
//! the paths a `required_auth` or deny frontend protects on the same
//! backend, unrouted and unauthenticated.
//!
//! Every test here runs one cluster with three frontends on one listener,
//! each with an explicit `RulePosition::Tree`: `/` open, `/admin`
//! `required_auth`, `/internal` `redirect = unauthorized`. The client sends
//! a WebSocket upgrade request for the open `/status/101`, and in the same
//! write `GET /admin/users` and `GET /internal/x`. The backend answers the
//! probe's 101 and then, like a stdlib HTTP server that switched nothing,
//! answers any request it reads on that connection with a protected body.
//! The correct behaviour is a 502 to the client and no protected request at
//! the backend. The controls show that a 101 naming the offered protocol
//! still tunnels and echoes, and that the protected paths still answer 401.

use std::{io::Write, net::SocketAddr};

use sozu_command_lib::{
    basic_auth::hash_password,
    proto::command::{
        Cluster, PathRule, RedirectPolicy, RequestHttpFrontend, RulePosition, request::RequestType,
    },
};
use sozu_lib::metrics::names;

use super::{
    h1_unsolicited_upgrade_tests::{
        ARRIVAL, BARE_101, Front, TUNNEL_PAYLOAD, WEBSOCKET_101, WINDOW, accept_within,
        backend_stream, connect_client, read_to_eof, read_until, spawn_worker, text,
    },
    h2_tests::query_proxy_count,
    h2_utils::{read_all_available, read_until_header_end},
    tests::create_local_address,
};
use crate::{mock::sync_backend::Backend as SyncBackend, sozu::worker::Worker};

const CLUSTER: &str = "app";

/// The body the backend serves for a protected path. It must never reach a
/// client that did not authenticate.
const PROTECTED_BODY: &str = "ADMIN SECRET";

/// The backend's answer to a request it reads after its 101: the protected
/// body, as an application with no upgrade support serves `/admin/users`.
const PROTECTED_RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\nADMIN SECRET";

/// The requests the client pipelines behind its upgrade request, for the
/// two paths the cluster protects.
const PROTECTED_REQUESTS: &str = "GET /admin/users HTTP/1.1\r\nHost: localhost\r\n\r\n\
     GET /internal/x HTTP/1.1\r\nHost: localhost\r\n\r\n";

/// An upgrade request for the open `/status/101`, offering `upgrade`.
fn upgrade_request(path: &str, upgrade: &str) -> String {
    format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: {upgrade}\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
}

/// A worker with one `front` listener on `front_address` and the cluster
/// described in the module documentation, its backend on `back`.
fn spawn_auth_worker(
    label: &str,
    front: Front,
    front_address: SocketAddr,
    back: SocketAddr,
) -> Worker {
    let mut worker = spawn_worker(label, front, front_address, &[]);
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        authorized_hashes: vec![hash_password("admin", b"secret").expect("a salted entry")],
        www_authenticate: Some("Basic realm=\"app\"".to_owned()),
        ..Worker::default_cluster(CLUSTER)
    }));
    for (path, required_auth, redirect) in [
        ("/", None, None),
        ("/admin", Some(true), None),
        ("/internal", None, Some(RedirectPolicy::Unauthorized as i32)),
    ] {
        let frontend = RequestHttpFrontend {
            path: PathRule::prefix(path.to_owned()),
            position: RulePosition::Tree.into(),
            required_auth,
            redirect,
            ..Worker::default_http_frontend(CLUSTER, front_address)
        };
        worker.send_proxy_request_type(match front {
            Front::Http => RequestType::AddHttpFrontend(frontend),
            Front::Https => RequestType::AddHttpsFrontend(frontend),
        });
    }
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back,
        None,
    )));
    worker.read_to_last();
    worker
}

/// What one refused-101 probe saw, gathered before any assertion so a red
/// test reports every fact, and the worker is always stopped.
#[derive(Debug)]
struct Observation {
    /// The head of the upgrade request as the backend received it.
    backend_first: String,
    /// Everything the backend received on that connection after its 101.
    backend_after: String,
    /// Whether the backend read the end of that connection.
    backend_closed: bool,
    /// What the backend received on any further connection.
    backend_other: String,
    /// Everything the client read.
    client: String,
    /// `http.backend.unsolicited_upgrade` once the client read its answers.
    refusals: i64,
    stopped: bool,
}

/// The client sends an upgrade request for `/status/101` offering
/// `upgrade`, with the protected requests in the same write; the backend
/// answers `answer`, then answers any request it reads on that connection
/// with the protected body.
fn probe(label: &str, front: Front, upgrade: &str, answer: &str) -> Observation {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = spawn_auth_worker(label, front, front_address, back_address);
    let mut backend = SyncBackend::new(format!("{label}-app"), back_address, answer);
    backend.connect();

    let mut client = connect_client(front, front_address);
    let first = upgrade_request("/status/101", upgrade);
    client
        .write_all(format!("{first}{PROTECTED_REQUESTS}").as_bytes())
        .and_then(|()| client.flush())
        .expect("write the upgrade request and the protected requests");

    assert!(
        accept_within(&mut backend, 0, ARRIVAL),
        "{label}: premise failed — the backend never received the upgrade request"
    );
    let backend_first = text(&read_until_header_end(
        backend_stream(&mut backend, 0),
        ARRIVAL,
    ));
    assert!(
        backend_first.starts_with("GET /status/101 HTTP/1.1\r\n"),
        "{label}: premise failed — the backend did not receive the upgrade request: \
         {backend_first:?}"
    );
    backend_stream(&mut backend, 0)
        .write_all(answer.as_bytes())
        .expect("the backend answers 101");

    // A backend that switched nothing reads the next request as HTTP/1.1 and
    // serves it.
    let (after, backend_closed) = read_to_eof(backend_stream(&mut backend, 0), WINDOW);
    let backend_after = text(&after);
    if backend_after.contains("\r\n\r\n") && !backend_closed {
        let served = backend_stream(&mut backend, 0).write_all(PROTECTED_RESPONSE.as_bytes());
        println!("{label}: the backend served a request it read after its 101: {served:?}");
    }
    let backend_other = if backend.accept(1) {
        text(&read_all_available(backend_stream(&mut backend, 1), WINDOW))
    } else {
        String::new()
    };
    let (client_bytes, _) = read_to_eof(&mut client, WINDOW);
    let refusals = query_proxy_count(&mut worker, names::http::BACKEND_UNSOLICITED_UPGRADE);

    // Close every socket before stopping, so a live tunnel cannot hold the
    // soft stop.
    drop(client);
    drop(backend);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let observation = Observation {
        backend_first,
        backend_after,
        backend_closed,
        backend_other,
        client: text(&client_bytes),
        refusals,
        stopped,
    };
    println!("{label}: {observation:#?}");
    observation
}

/// A 101 that switches to no protocol the client offered never opens a
/// tunnel: the client gets a 502, the protected requests never reach the
/// backend, the refusal is counted once, and the backend connection, whose
/// protocol state is unknown, is closed.
fn assert_refused(label: &str, observation: &Observation) {
    let backend_all = format!("{}{}", observation.backend_after, observation.backend_other);
    assert!(
        !backend_all.contains("/admin/users") && !backend_all.contains("/internal/x"),
        "{label}: BYPASS — a protected request reached the backend that answered the 101, \
         unrouted and unauthenticated: {backend_all:?}"
    );
    assert!(
        !observation.client.contains(PROTECTED_BODY),
        "{label}: BYPASS — the client read the protected body: {:?}",
        observation.client
    );
    assert!(
        observation.client.starts_with("HTTP/1.1 502 "),
        "{label}: a 101 switching to no offered protocol is an invalid response, expected a \
         502, got {:?}",
        observation.client
    );
    assert_eq!(
        observation.refusals,
        1,
        "{label}: the refusal must be counted once in {}",
        names::http::BACKEND_UNSOLICITED_UPGRADE
    );
    assert!(
        observation.backend_closed,
        "{label}: the backend connection that answered the 101 must be closed, not pooled"
    );
    assert!(
        observation.stopped,
        "{label}: the worker did not stop cleanly"
    );
}

/// A bare 101, with no `Upgrade` field, to a WebSocket upgrade request for
/// an open path, over the plain and the TLS listener: the client must not
/// reach `/admin` or `/internal` through it.
///
/// TO SEE THIS RED: drop the offered-protocol clause of the 101 check of
/// `HttpContext::on_response_headers` (`crates/proto/src/protocol/kawa_h1/editor.rs`);
/// the client reads the 101 and then the protected body.
#[test]
fn test_a_bare_101_to_an_upgrade_request_cannot_reach_protected_paths() {
    for (label, front) in [
        ("BARE-101-PROTECTED-PATHS", Front::Http),
        ("BARE-101-PROTECTED-PATHS-TLS", Front::Https),
    ] {
        let observation = probe(label, front, "websocket", BARE_101);
        assert!(
            observation
                .backend_first
                .to_ascii_lowercase()
                .contains("upgrade: websocket"),
            "{label}: premise failed — the upgrade was not forwarded: {:?}",
            observation.backend_first
        );
        assert_refused(label, &observation);
    }
}

/// A 101 naming a protocol the client never offered, alone or beside the
/// offered one: RFC 9110 §7.8 forbids the switch, and the tunnel would
/// carry the client's next requests to a backend that switched to nothing
/// it asked for.
#[test]
fn test_a_101_naming_a_protocol_not_offered_cannot_reach_protected_paths() {
    for (label, front, answer) in [
        (
            "UNOFFERED-101-PROTECTED-PATHS",
            Front::Http,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: bar\r\nConnection: Upgrade\r\n\r\n",
        ),
        (
            "UNOFFERED-101-PROTECTED-PATHS-TLS",
            Front::Https,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: bar\r\nConnection: Upgrade\r\n\r\n",
        ),
        (
            "PARTLY-OFFERED-101-PROTECTED-PATHS",
            Front::Http,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket, bar\r\n\
             Connection: Upgrade\r\n\r\n",
        ),
    ] {
        let observation = probe(label, front, "websocket", answer);
        assert_refused(label, &observation);
    }
}

// =========================================================================
// Controls: legitimate requests are unchanged
// =========================================================================

/// A WebSocket upgrade for `/ws` that the backend answers with a 101 naming
/// the offered protocol, whatever its case, still tunnels: the client reads
/// the 101, and its next bytes reach the backend and come back echoed.
#[test]
fn test_a_101_naming_the_offered_protocol_still_tunnels_and_echoes() {
    for (label, front, offer) in [
        ("OFFERED-101-TUNNELS", Front::Http, "websocket"),
        ("OFFERED-101-TUNNELS-TLS", Front::Https, "websocket"),
        ("OFFERED-101-TUNNELS-OTHER-CASE", Front::Http, "WebSocket"),
    ] {
        let front_address = create_local_address();
        let back_address = create_local_address();
        let mut worker = spawn_auth_worker(label, front, front_address, back_address);
        let mut backend = SyncBackend::new(format!("{label}-app"), back_address, WEBSOCKET_101);
        backend.connect();

        let mut client = connect_client(front, front_address);
        client
            .write_all(upgrade_request("/ws", offer).as_bytes())
            .and_then(|()| client.flush())
            .expect("write the upgrade request");
        assert!(
            accept_within(&mut backend, 0, ARRIVAL),
            "{label}: premise failed — the backend never received the upgrade request"
        );
        let backend_first = text(&read_until_header_end(
            backend_stream(&mut backend, 0),
            ARRIVAL,
        ));
        backend_stream(&mut backend, 0)
            .write_all(WEBSOCKET_101.as_bytes())
            .expect("the backend answers 101");
        let client_first = read_until(&mut client, ARRIVAL, |t| t.contains("\r\n\r\n"));
        let written = client
            .write_all(TUNNEL_PAYLOAD.as_bytes())
            .and_then(|()| client.flush());
        println!("{label}: tunnel payload written: {written:?}");
        let tunnelled = read_until(backend_stream(&mut backend, 0), ARRIVAL, |t| {
            t.contains(TUNNEL_PAYLOAD)
        });
        if tunnelled.contains(TUNNEL_PAYLOAD) {
            backend_stream(&mut backend, 0)
                .write_all(tunnelled.as_bytes())
                .expect("the backend echoes the tunnel payload");
        }
        let echoed = read_until(&mut client, ARRIVAL, |t| t.contains(TUNNEL_PAYLOAD));
        let refusals = query_proxy_count(&mut worker, names::http::BACKEND_UNSOLICITED_UPGRADE);

        drop(client);
        drop(backend);
        worker.soft_stop();
        let stopped = worker.wait_for_server_stop();
        println!(
            "{label}: backend_first={backend_first:?} client_first={client_first:?} \
             tunnelled={tunnelled:?} echoed={echoed:?} refusals={refusals}"
        );

        assert!(
            backend_first
                .to_ascii_lowercase()
                .contains(&format!("upgrade: {}", offer.to_ascii_lowercase())),
            "{label}: premise failed — the upgrade was not forwarded: {backend_first:?}"
        );
        assert!(
            client_first.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
            "{label}: a 101 naming the offered protocol must reach the client, got \
             {client_first:?}"
        );
        assert!(
            tunnelled.contains(TUNNEL_PAYLOAD),
            "{label}: the tunnel must carry the client's bytes to the backend, got {tunnelled:?}"
        );
        assert!(
            echoed.contains(TUNNEL_PAYLOAD),
            "{label}: the tunnel must carry the backend's echo to the client, got {echoed:?}"
        );
        assert_eq!(refusals, 0, "{label}: nothing is refused");
        assert!(stopped, "{label}: the worker did not stop cleanly");
    }
}

/// The protected paths themselves are unchanged: without credentials,
/// `/admin` answers 401 from Sōzu and `/internal` its deny 401, and the
/// backend is never contacted.
#[test]
fn test_protected_paths_still_refuse_an_unauthenticated_request() {
    for (label, front, path) in [
        ("PROTECTED-ADMIN-401", Front::Http, "/admin/users"),
        ("PROTECTED-INTERNAL-401", Front::Http, "/internal/x"),
        ("PROTECTED-ADMIN-401-TLS", Front::Https, "/admin/users"),
    ] {
        let front_address = create_local_address();
        let back_address = create_local_address();
        let mut worker = spawn_auth_worker(label, front, front_address, back_address);
        let mut backend =
            SyncBackend::new(format!("{label}-app"), back_address, PROTECTED_RESPONSE);
        backend.connect();

        let mut client = connect_client(front, front_address);
        client
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .and_then(|()| client.flush())
            .expect("write the request");
        let answer = read_until(&mut client, ARRIVAL, |t| t.contains("\r\n\r\n"));
        let contacted = accept_within(&mut backend, 0, WINDOW);

        drop(client);
        drop(backend);
        worker.soft_stop();
        let stopped = worker.wait_for_server_stop();
        println!("{label}: answer={answer:?} contacted={contacted}");

        assert!(
            answer.starts_with("HTTP/1.1 401 "),
            "{label}: a protected path without credentials answers 401, got {answer:?}"
        );
        assert!(
            !contacted,
            "{label}: the backend must not be contacted for a refused request"
        );
        assert!(stopped, "{label}: the worker did not stop cleanly");
    }
}
