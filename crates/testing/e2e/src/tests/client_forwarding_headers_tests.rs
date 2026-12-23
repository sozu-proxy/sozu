//! End-to-end tests for the `elide_client_forwarding_headers` listener key.
//!
//! A client that reaches Sōzu directly can send the headers an earlier
//! proxy would set: `X-Forwarded-Proto`, `X-Forwarded-Port`,
//! `X-Forwarded-Host`, `X-Real-IP`, the correlation header (`Sozu-Id`), and
//! the same names written with `_`, which CGI and WSGI servers read as the
//! same fields. The key is off by default: Sōzu forwards them as it always
//! did, and keeps a client `X-Forwarded-Proto` or `-Port` instead of writing
//! its own, which is right behind a load balancer that sets them. Set to
//! `true`, for a listener that clients reach directly,
//! `HttpContext::on_request_headers` (`crates/lib/src/protocol/kawa_h1/editor.rs`)
//! removes them and Sōzu writes its own values; the `X-Forwarded-For` and
//! `Forwarded` chains are still extended.
//!
//! Each test sends the same claims through listeners that differ only by the
//! key, and reads what the backend received:
//!
//! 1. [`test_h1_elide_client_forwarding_headers`] — an HTTP/1.1 client on a
//!    plain HTTP listener whose configuration leaves the key out, sets it to
//!    `true`, or sets it to `false`.
//! 2. [`test_h2_elide_client_forwarding_headers_default_and_hot_patch`] — an
//!    HTTP/2 client on an HTTPS listener built without the key, then on one
//!    that an `UpdateHttpsListener` patch sets to `true` before the
//!    connection is opened.

use std::{io::Write, net::SocketAddr, thread, time::Duration};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, ListenerType, UpdateHttpsListenerConfig, request::RequestType,
    },
};

use super::h2_utils::{H2Frame, h2_handshake, raw_h2_connection, setup_h2_listener_only};
use crate::{
    http_utils::http_ok_response,
    mock::{client::Client, sync_backend::Backend as SyncBackend},
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or, tests::create_local_address},
};

/// The client's claims, as `(name, value)`, with the names lower-cased as
/// HTTP/2 requires. `X-Forwarded-For` comes first so Sōzu extends it.
const CLAIMS: [(&str, &str); 8] = [
    ("x-forwarded-for", "192.0.2.7"),
    ("x-forwarded-proto", "ftp"),
    ("x-forwarded-port", "1"),
    ("x-forwarded-host", "evil.test"),
    ("x-real-ip", "192.0.2.66"),
    ("sozu-id", "attacker-chosen"),
    ("x_forwarded_proto", "ftp"),
    ("x_forwarded_for", "192.0.2.99"),
];

/// Lines (lower-cased, `name: value`) that only the client could have
/// written: none of them may reach the backend while the key is on.
const CLIENT_ONLY: [&str; 7] = [
    "x-forwarded-proto: ftp",
    "x-forwarded-port: 1",
    "x-forwarded-host: evil.test",
    "x-real-ip: 192.0.2.66",
    "sozu-id: attacker-chosen",
    "x_forwarded_proto: ftp",
    "x_forwarded_for: 192.0.2.99",
];

/// Check the request the backend received (`received`, lower-cased).
///
/// With `elided`, no [`CLIENT_ONLY`] line is there, Sōzu's own
/// `X-Forwarded-Proto: <proto>` and `X-Forwarded-Port: <port>` are, the
/// `X-Forwarded-For` chain is extended, and exactly one `Sozu-Id` is left.
/// Without it, every client line is there, as Sōzu always forwarded them.
fn check_received(received: &str, elided: bool, proto: &str, port: u16) -> bool {
    let lines: Vec<&str> = received.split("\r\n").collect();
    let has = |line: &str| lines.contains(&line);
    let mut ok = true;
    for line in CLIENT_ONLY {
        if has(line) == elided {
            println!(
                "{line:?} {} the backend (elided: {elided})",
                if elided { "reached" } else { "did not reach" }
            );
            ok = false;
        }
    }
    if elided {
        let own_proto = format!("x-forwarded-proto: {proto}");
        let own_port = format!("x-forwarded-port: {port}");
        for line in [own_proto.as_str(), own_port.as_str()] {
            if !has(line) {
                println!("Sōzu's own {line:?} is missing");
                ok = false;
            }
        }
        let chain = lines
            .iter()
            .any(|line| line.starts_with("x-forwarded-for: 192.0.2.7, 127.0.0.1"));
        if !chain {
            println!("the client X-Forwarded-For chain was not extended");
            ok = false;
        }
        let ids = lines
            .iter()
            .filter(|line| line.starts_with("sozu-id:"))
            .count();
        if ids != 1 {
            println!("expected Sōzu's Sozu-Id alone, found {ids} Sozu-Id lines");
            ok = false;
        }
    }
    if !ok {
        println!("backend received:\n{received}");
    }
    ok
}

/// Send [`CLAIMS`] over HTTP/1.1 through a plain HTTP listener built with
/// `elide_client_forwarding_headers = key`, or without the key when `key` is
/// `None`, and return what the backend received, lower-cased, with the
/// listener's port.
fn h1_round_trip(name: &str, key: Option<bool>) -> Option<(String, u16)> {
    let front_address = create_local_address();
    let back_address = create_local_address();

    let (config, mut listeners, state) = Worker::empty_config();
    crate::port_registry::attach_reserved_http_listener(&mut listeners, front_address);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    let mut builder = ListenerBuilder::new_http(front_address.into());
    if let Some(key) = key {
        builder.with_elide_client_forwarding_headers(key);
    }
    let http_listener = builder
        .to_http(None)
        .expect("could not build HTTP listener");
    worker.send_proxy_request_type(RequestType::AddHttpListener(http_listener));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(Worker::default_http_frontend(
        "cluster_0",
        front_address,
    )));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = SyncBackend::new("BACKEND_0", back_address, http_ok_response("pong"));
    backend.connect();

    let mut request = String::from("GET /api HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (key, value) in CLAIMS {
        request.push_str(&format!("{key}: {value}\r\n"));
    }
    request.push_str("\r\n");
    let mut client = Client::new("client", front_address, request);
    client.connect();
    client.send();

    backend.accept(0);
    let received = backend.receive(0);
    backend.send(0);
    let _ = client.receive();

    worker.soft_stop();
    worker.wait_for_server_stop();

    received.map(|received| (received.to_lowercase(), front_address.port()))
}

fn try_h1_elide_client_forwarding_headers() -> State {
    // The key absent is the default, off.
    for (key, elide) in [(None, false), (Some(true), true), (Some(false), false)] {
        let Some((received, port)) = h1_round_trip("CLIENT-FORWARDING-H1", key) else {
            println!("the backend received no request (key: {key:?})");
            return State::Fail;
        };
        if !check_received(&received, elide, "http", port) {
            return State::Fail;
        }
    }
    State::Success
}

/// TO SEE THIS RED: in `HttpContext::on_request_headers`, drop the
/// `elide_client_forwarding_headers` branch at the top of the header walk.
/// Every [`CLIENT_ONLY`] line reaches the backend from the listener with the
/// key set to `true`, and Sōzu's own `X-Forwarded-Proto` and `-Port` are
/// missing because it trusts the client's. For the default alone, read the
/// absent key as `true` in `HttpListener::get_elide_client_forwarding_headers`
/// (`crates/lib/src/http.rs`): the first case turns red, the other two stay green.
#[test]
fn test_h1_elide_client_forwarding_headers() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H1: elide_client_forwarding_headers, off by default, removes what the client claims when set",
            try_h1_elide_client_forwarding_headers,
        ),
        State::Success
    );
}

/// An HPACK literal header field without indexing, new name, no Huffman.
fn push_literal(block: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    assert!(
        name.len() < 0x7f && value.len() < 0x7f,
        "one-byte lengths only"
    );
    block.push(0x00);
    block.push(name.len() as u8);
    block.extend_from_slice(name);
    block.push(value.len() as u8);
    block.extend_from_slice(value);
}

/// Send [`CLAIMS`] over HTTP/2 through an HTTPS listener built without the
/// key, after patching `elide_client_forwarding_headers` to `patch` when it
/// is set, and return what the backend received, lower-cased, with the
/// listener's port.
fn h2_round_trip(name: &str, patch: Option<bool>) -> Option<(String, u16)> {
    let (mut worker, front_port, front_address) = setup_h2_listener_only(name);
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    if patch.is_some() {
        worker.send_proxy_request_type(RequestType::UpdateHttpsListener(
            UpdateHttpsListenerConfig {
                address: front_address,
                elide_client_forwarding_headers: patch,
                ..Default::default()
            },
        ));
    }
    worker.read_to_last();

    let mut backend = SyncBackend::new(
        format!("{name}-BACK"),
        back_address,
        http_ok_response("pong"),
    );
    backend.connect();

    let front: SocketAddr = format!("127.0.0.1:{front_port}")
        .parse()
        .expect("a loopback address");
    let mut tls = raw_h2_connection(front);
    h2_handshake(&mut tls);
    // GET / with :scheme https and :authority localhost.
    let mut block = vec![
        0x82, 0x84, 0x87, 0x41, 0x09, b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    for (key, value) in CLAIMS {
        push_literal(&mut block, key.as_bytes(), value.as_bytes());
    }
    tls.write_all(&H2Frame::headers(1, block, true, true).encode())
        .expect("the request HEADERS must be written");
    tls.flush().expect("the request HEADERS must be flushed");

    // Sōzu connects to the backend a few event-loop passes later.
    let accepted = (0..200).any(|_| {
        if backend.accept(0) {
            true
        } else {
            thread::sleep(Duration::from_millis(10));
            false
        }
    });
    let received = if accepted { backend.receive(0) } else { None };
    backend.disconnect();
    drop(tls);

    worker.soft_stop();
    worker.wait_for_server_stop();

    received.map(|received| (received.to_lowercase(), front_port))
}

fn try_h2_elide_client_forwarding_headers_default_and_hot_patch() -> State {
    // No patch leaves the default, off; a patch to `true` turns it on.
    for (patch, elide) in [(None, false), (Some(true), true)] {
        let Some((received, port)) = h2_round_trip("CLIENT-FORWARDING-H2", patch) else {
            println!("the backend received no request (patch: {patch:?})");
            return State::Fail;
        };
        if !check_received(&received, elide, "https", port) {
            return State::Fail;
        }
    }
    State::Success
}

/// TO SEE THIS RED: drop the `patch.elide_client_forwarding_headers` arm
/// from `HttpsListener::update_config` (`crates/lib/src/https.rs`). The patch is
/// accepted but changes nothing: every [`CLIENT_ONLY`] line still reaches
/// the backend after the patch to `true`, and Sōzu's own `X-Forwarded-Proto`
/// and `-Port` are missing. For the default, read the absent key as `true`
/// in `HttpsListener::get_elide_client_forwarding_headers`: the client lines
/// are removed on the unpatched listener.
#[test]
fn test_h2_elide_client_forwarding_headers_default_and_hot_patch() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2: client forwarding headers kept by default, removed after a hot patch to true",
            try_h2_elide_client_forwarding_headers_default_and_hot_patch,
        ),
        State::Success
    );
}
