//! A client has `request_timeout` to send the head of an HTTP/1.1 request,
//! however it spaces its bytes.
//!
//! Each of them used to move the deadline. A client that sent one every few
//! seconds, and never the end of its head, kept its connection, its buffers
//! and its slot under `max_connections` for as long as it liked (Slowloris).
//!
//! The deadline is that of the head alone. The last test shows a body that takes
//! longer to come.

use std::{
    io::{ErrorKind, Read, Write},
    iter,
    net::{SocketAddr, TcpStream},
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::proto::command::{UpdateHttpListenerConfig, request::RequestType};

use super::{
    drain_tests::reap,
    h1_unsolicited_upgrade_tests::{accept_within, backend_stream},
    stalled_client_tests::{Protocol, client_of, setup},
    tests::create_local_address,
};
use crate::{
    http_utils::http_ok_response,
    mock::sync_backend::Backend as SyncBackend,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or, setup_test},
};

/// `request_timeout` of the listeners, in seconds.
const REQUEST_TIMEOUT: u32 = 1;
/// [`REQUEST_TIMEOUT`] for the clients over TLS. It covers their handshake too:
/// Sōzu closes a connection whose handshake outlasts it, without a 408, as
/// there is no request to answer. Three handshakes at once can take over a
/// second on a loaded host.
const TLS_REQUEST_TIMEOUT: u32 = 3;
/// How long Sōzu gets to answer a client whose head never ends: well past
/// `request_timeout`, and short of the default `front_timeout`, 60 s.
const BUDGET: Duration = Duration::from_secs(10);
/// The time between two pieces of a request: no silence comes near
/// `request_timeout`.
const PACE: Duration = Duration::from_millis(100);

/// Where on its connection a request comes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rank {
    First,
    /// After the client has read the response to another one.
    Later,
    /// Right behind another one, its first byte in the same write.
    Pipelined,
}

/// Send the head of a request piece by piece and never its end, until Sōzu
/// ends the connection. Returns the statuses it answered.
fn trickle_a_head(
    protocol: Protocol,
    front: SocketAddr,
    rank: Rank,
) -> std::io::Result<Vec<String>> {
    const PAGE: usize = 1_000;
    let whole = format!("GET /{PAGE} HTTP/1.1\r\nHost: localhost\r\n\r\n");

    let socket = TcpStream::connect(front)?;
    // A read waits for as long as two pieces are apart.
    socket.set_read_timeout(Some(PACE))?;
    let mut client = client_of(protocol, socket);
    let mut received = String::new();
    let mut pieces = ["G", "ET / HTTP/1.1\r\n", "Host: localhost\r\n", "X-Slow: "]
        .into_iter()
        .chain(iter::repeat("x"));
    if rank != Rank::First {
        client.write_all(whole.as_bytes())?;
    }

    let started = Instant::now();
    while started.elapsed() < BUDGET {
        if rank != Rank::Later || received.ends_with(&"x".repeat(PAGE)) {
            // Sōzu may have closed already: what it answered says more.
            let piece = pieces.next().expect("the pieces never end");
            let _ = client.write_all(piece.as_bytes());
        }
        client.flush()?;
        let mut buffer = [0; 4096];
        match client.read(&mut buffer) {
            Ok(0) => {
                return Ok(received
                    .split("HTTP/1.1 ")
                    .skip(1)
                    .map(|response| response.chars().take(3).collect())
                    .collect());
            }
            Ok(read) => received.push_str(&String::from_utf8_lossy(&buffer[..read])),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e),
        }
    }
    Err(ErrorKind::TimedOut.into())
}

/// Have three clients trickle a head that never ends, one of each [`Rank`].
fn try_heads_that_never_end(protocol: Protocol) -> State {
    let request_timeout = match protocol {
        Protocol::H1 => REQUEST_TIMEOUT,
        _ => TLS_REQUEST_TIMEOUT,
    };
    let (worker, front, _) = setup("SLOW-HEAD", protocol, None, Some(request_timeout));
    let answered = thread::scope(|scope| {
        [Rank::First, Rank::Later, Rank::Pipelined]
            .map(|rank| scope.spawn(move || (rank, trickle_a_head(protocol, front, rank))))
            .map(|client| {
                let (rank, statuses) = client.join().expect("the client must not panic");
                println!("{protocol:?}, {rank:?}: {statuses:?}");
                let expected: &[&str] = match rank {
                    Rank::First => &["408"],
                    Rank::Later | Rank::Pipelined => &["200", "408"],
                };
                statuses.is_ok_and(|statuses| statuses == expected)
            })
    });
    if reap(worker) && answered == [true; 3] {
        State::Success
    } else {
        State::Fail
    }
}

/// A head that does not come whole within `request_timeout` is answered 408,
/// and its connection closed.
///
/// TO SEE THIS RED: make `ConnectionH1::awaits_head`
/// (`crates/proto/src/protocol/mux/h1.rs`) answer false. For [`Rank::Later`]
/// alone, make `between_requests` false in `ConnectionH1::handle_read`; for
/// [`Rank::Pipelined`] alone, arm the timeout for an `Idle` stream too in
/// `ConnectionH1::poll_write_target`.
fn a_head_that_never_ends_is_answered_408(protocol: Protocol) {
    let state = repeat_until_error_or(3, "request_timeout: heads that never end", || {
        try_heads_that_never_end(protocol)
    });
    assert_eq!(state, State::Success);
}

#[test]
fn test_a_plain_h1_request_head_that_never_ends_is_answered_408() {
    a_head_that_never_ends_is_answered_408(Protocol::H1);
}

#[test]
fn test_a_tls_h1_request_head_that_never_ends_is_answered_408() {
    a_head_that_never_ends_is_answered_408(Protocol::H1Tls);
}

/// `front_timeout` bounds each pause of a body, and nothing bounds the whole:
/// a body may pause for longer than `request_timeout`, and take longer than
/// both to come.
///
/// TO SEE THIS RED: give the frontend `request_timeout` instead of
/// `configured_frontend_timeout` on the first link of a request, in
/// `Mux::ready_inner` (`crates/proto/src/protocol/mux/mod.rs`), or drop
/// `!stream.front.is_main_phase()` from `ConnectionH1::awaits_head`
/// (`crates/proto/src/protocol/mux/h1.rs`).
#[test]
fn test_a_request_body_may_take_longer_than_both_timeouts() {
    const FRONT_TIMEOUT: u32 = 3;
    /// Comes before each byte of a body. Two of them outlast
    /// [`FRONT_TIMEOUT`].
    const PAUSE: Duration = Duration::from_millis(1_600);

    let front = create_local_address();
    let (config, listeners, state) = Worker::empty_http_config(front);
    let (mut worker, backends) = setup_test("SLOW-BODY", config, listeners, state, front, 1, false);
    worker.send_proxy_request_type(RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
        address: front.into(),
        front_timeout: Some(FRONT_TIMEOUT),
        request_timeout: Some(REQUEST_TIMEOUT),
        ..Default::default()
    }));
    worker.read_to_last();
    let mut backend = SyncBackend::new("SLOW-BODY", backends[0], http_ok_response("pong"));
    backend.connect();

    let mut client = TcpStream::connect(front).expect("Sōzu must accept");
    client.set_read_timeout(Some(BUDGET)).unwrap();
    for (rank, body) in [(Rank::First, "xy"), (Rank::Later, "z")] {
        let length = body.len();
        let head =
            format!("POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\n\r\n");
        client.write_all(head.as_bytes()).unwrap();
        if rank == Rank::First {
            assert!(accept_within(&mut backend, 0, BUDGET), "no request came");
            let upstream = backend_stream(&mut backend, 0);
            upstream.set_read_timeout(Some(BUDGET)).unwrap();
        }
        for byte in body.as_bytes().chunks(1) {
            thread::sleep(PAUSE);
            client.write_all(byte).unwrap();
        }
        let mut request = String::new();
        while !request.ends_with(&format!("\r\n\r\n{body}")) {
            request += &backend.receive(0).expect("the request must come whole");
        }
        backend.send(0);

        let mut response = String::new();
        while !response.ends_with("pong") {
            let mut buffer = [0; 4096];
            let read = client.read(&mut buffer).expect("the response must come");
            assert_ne!(read, 0, "{rank:?}: closed after {response:?}");
            response += &String::from_utf8_lossy(&buffer[..read]);
        }
        assert!(
            response.starts_with("HTTP/1.1 200 "),
            "{rank:?}: {response:?}"
        );
    }
    drop(client);
    assert!(reap(worker), "the worker must stop");
}
