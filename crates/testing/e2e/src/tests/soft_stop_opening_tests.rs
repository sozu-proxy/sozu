//! What a soft stop owes to a client whose connection is opening: an answer to its
//! first request.
//!
//! This client connected before the order, so no other worker can serve it. The one that
//! stops waits for its request, for two seconds at most (`Worker::first_request_by`,
//! `crates/proto/src/server.rs`). An HTTP/2 client has its test in `h2_drain_tests`.

use std::{
    io::Write,
    net::{SocketAddr, TcpStream},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use rustls::{
    ClientConfig, ClientConnection, StreamOwned, SupportedProtocolVersion,
    pki_types::ServerName,
    version::{TLS12, TLS13},
};

use super::{
    h1_unsolicited_upgrade_tests::read_to_eof,
    interim_response_tests::{
        BUDGET, TlsStream, accept, finish_stopped, receive, send, setup, setup_http,
    },
};
use crate::{
    mock::{https_client::Verifier, sync_backend::Backend as SyncBackend},
    tests::{State, repeat_until_error_or},
};

/// How long the worker waits for a first request (`FIRST_REQUEST_GRACE`,
/// `crates/proto/src/server.rs`).
const GRACE: Duration = Duration::from_secs(2);
/// Some passes of a soft stop, one every 100 ms, and well within [`GRACE`].
const SOME_PASSES: Duration = Duration::from_millis(250);

const REQUEST: &str = "GET /first HTTP/1.1\r\nHost: localhost\r\n\r\n";

/// A client of `address` that has read the first answer of the worker to its TLS
/// handshake, and that has not sent the rest yet.
fn in_mid_handshake(address: SocketAddr, version: &'static SupportedProtocolVersion) -> TlsStream {
    let mut config = ClientConfig::builder_with_provider(crate::crypto::provider())
        .with_protocol_versions(&[version])
        .expect("the provider speaks this version")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let name = ServerName::try_from("localhost").expect("a valid name");
    let mut tls = ClientConnection::new(Arc::new(config), name).expect("a TLS client");

    let mut tcp = TcpStream::connect(address).expect("sozu must accept the client");
    tcp.set_read_timeout(Some(BUDGET)).expect("a timeout");
    tls.write_tls(&mut tcp).expect("sozu must take the hello");
    while !tls.wants_write() {
        tls.read_tls(&mut tcp).expect("sozu must answer the hello");
        tls.process_new_packets().expect("a valid answer");
    }
    StreamOwned::new(tls, tcp)
}

/// Whether `backend` gets the first request that sozu sends it, and answers.
fn serves(backend: &mut SyncBackend) -> bool {
    let asked = accept(backend, 0) && receive(backend, 0, "GET /first ", BUDGET);
    if asked {
        send(
            backend,
            0,
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong",
        );
    }
    asked
}

fn try_a_handshake_ends_during_a_soft_stop(version: &'static SupportedProtocolVersion) -> State {
    let (mut worker, mut backend, address) = setup("SOFT-STOP-HANDSHAKE");
    let mut client = in_mid_handshake(address, version);

    worker.soft_stop();
    thread::sleep(SOME_PASSES);
    let asked = client.write_all(REQUEST.as_bytes()).is_ok() && client.flush().is_ok();
    let served = asked && serves(&mut backend);
    let (answer, ended) = read_to_eof(&mut client, BUDGET);
    let answer = String::from_utf8_lossy(&answer).into_owned();
    println!("{version:?}: the client received {answer:?}");
    finish_stopped(
        worker,
        "a handshake under way at a soft stop",
        &[
            ("the client sends its request", asked),
            ("the backend serves it", served),
            ("the client has the answer", answer.ends_with("pong")),
            ("the connection ends behind it", ended),
        ],
    )
}

/// To SEE THIS RED: in `HttpsSession::awaits_first_request`
/// (`crates/proto/src/https.rs`), answer `false` for a handshake.
#[test]
fn test_a_soft_stop_lets_a_tls_client_ask_its_first_request() {
    for version in [&TLS13, &TLS12] {
        assert_eq!(
            repeat_until_error_or(3, "a soft stop in the middle of a handshake", || {
                try_a_handshake_ends_during_a_soft_stop(version)
            }),
            State::Success
        );
    }
}

fn try_half_a_request_at_a_soft_stop() -> State {
    let (mut worker, mut backend, address) = setup_http("SOFT-STOP-HALF-REQUEST");
    let mut client = TcpStream::connect(address).expect("sozu must accept the client");
    client.set_read_timeout(Some(BUDGET)).expect("a timeout");
    let (begin, rest) = REQUEST.as_bytes().split_at(REQUEST.len() / 2);
    client.write_all(begin).expect("sozu must take the bytes");
    // The worker has read them: it does not take this client for a silent one.
    thread::sleep(SOME_PASSES);

    worker.soft_stop();
    thread::sleep(SOME_PASSES);
    let served = client.write_all(rest).is_ok() && serves(&mut backend);
    let (answer, ended) = read_to_eof(&mut client, BUDGET);
    let answer = String::from_utf8_lossy(&answer).into_owned();
    println!("the client received {answer:?}");
    finish_stopped(
        worker,
        "half a request at a soft stop",
        &[
            ("the backend serves it", served),
            ("the client has the answer", answer.ends_with("pong")),
            ("the connection ends behind it", ended),
        ],
    )
}

/// To SEE THIS RED: in `Mux::awaits_first_request`
/// (`crates/proto/src/protocol/mux/mod.rs`), answer `false` for an HTTP/1.1 client.
#[test]
fn test_a_soft_stop_lets_an_http1_client_end_its_first_request() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "a soft stop in the middle of a first request",
            try_half_a_request_at_a_soft_stop
        ),
        State::Success
    );
}

fn try_a_client_that_stalls_in_its_handshake() -> State {
    let (mut worker, _backend, address) = setup("SOFT-STOP-STALLED");
    let connected_at = Instant::now();
    let mut client = in_mid_handshake(address, &TLS13);

    worker.soft_stop();
    let (_, ended) = read_to_eof(&mut client.sock, GRACE + BUDGET);
    let waited = connected_at.elapsed();
    println!("the worker waited for {waited:?}");
    finish_stopped(
        worker,
        "a client that stalls in its handshake at a soft stop",
        &[
            ("the worker waits for it", waited >= GRACE),
            ("and for no longer", waited < GRACE + BUDGET),
            ("the worker ends its connection", ended),
        ],
    )
}

/// A client that never ends its handshake does not hold the worker for longer than the
/// two seconds. In a worker that serves, it would have the ten seconds of
/// `request_timeout`.
///
/// To SEE THIS RED: in `Worker::first_request_by` (`crates/proto/src/server.rs`), leave both
/// dates that `FIRST_REQUEST_GRACE` gives out.
#[test]
fn test_a_soft_stop_does_not_wait_for_a_stalled_handshake() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "a soft stop while a client stalls in its handshake",
            try_a_client_that_stalls_in_its_handshake
        ),
        State::Success
    );
}
