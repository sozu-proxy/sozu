//! What Sōzu sends a client that speaks HTTP/1.0.
//!
//! The connection of such a client closes behind the response, unless the
//! client asks for `keep-alive` (RFC 9112 §9.3) and can tell where the response
//! ends. It waits for that close, which may be the only end it knows. It is sent
//! neither interim responses (RFC 9110 §15.2) nor chunks (RFC 9112 §6.1).
//!
//! A backend that speaks HTTP/1.1 reads the version of the client in the
//! request, and most of them settle all of this by themselves. The one here does
//! not, and one that speaks HTTP/2 never can.
//!
//! TO SEE THESE RED, leave `HttpContext::client_is_http10`
//! (`crates/proto/src/protocol/kawa_h1/editor.rs`) `false`: a connection that has to
//! close stays open, and the client reads chunks in the content.
//!
//! ## Test list
//! 1. [`test_an_http10_client_of_an_h1_backend`]
//! 2. [`test_an_http10_client_of_an_h2_backend`]

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    thread,
    time::Duration,
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{ActivateListener, Cluster, ListenerType, request::RequestType},
};

use super::{
    interim_response_tests::{BUDGET, accept, receive, send},
    tests::create_local_address,
};
use crate::{
    mock::{
        h2_backend::H2Backend, raw_h2_response_backend::RawH2ResponseBackend,
        sync_backend::Backend as SyncBackend,
    },
    sozu::worker::Worker,
};

const KEEP_ALIVE: &str = "Connection: Keep-Alive\r\n";

/// Long enough for Sōzu to act on what its peers just sent.
const SETTLE: Duration = Duration::from_millis(200);

/// A worker with one cluster, served by `backend` over HTTP/2 or HTTP/1.1.
fn start(name: &str, backend: SocketAddr, http2: bool) -> (Worker, SocketAddr) {
    let front = create_local_address();
    let (config, listeners, state) = Worker::empty_http_config(front);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);
    let listener = ListenerBuilder::new_http(front.into()).to_http(None);
    for order in [
        RequestType::AddHttpListener(listener.expect("an HTTP listener")),
        RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: front.into(),
            proxy: ListenerType::Http.into(),
            from_scm: false,
        }),
        RequestType::AddCluster(Cluster {
            http2: Some(http2),
            ..Worker::default_cluster("cluster_0")
        }),
        RequestType::AddHttpFrontend(Worker::default_http_frontend("cluster_0", front)),
        RequestType::AddBackend(Worker::default_backend(
            "cluster_0",
            "cluster_0-0",
            backend,
            None,
        )),
    ] {
        worker.send_proxy_request_type(order);
    }
    worker.read_to_last();
    (worker, front)
}

struct Client(TcpStream);

impl Client {
    fn connect(front: SocketAddr) -> Self {
        let client = TcpStream::connect(front).expect("connect to the worker");
        client.set_read_timeout(Some(BUDGET)).unwrap();
        Client(client)
    }

    /// Ask for `/` in HTTP/1.0, with the header line `option`.
    fn ask(&mut self, option: &str) {
        let request = format!("GET / HTTP/1.0\r\nHost: localhost\r\n{option}\r\n");
        self.0.write_all(request.as_bytes()).unwrap();
    }

    /// What comes before the connection closes, which it must do within
    /// [`BUDGET`]. Of a connection that `is_kept`, what comes up to the end of
    /// the content, `ok`. The lines that change with every response are left out.
    fn read(&mut self, is_kept: bool) -> String {
        let mut answer = Vec::new();
        let mut buffer = [0; 1024];
        while !(is_kept && answer.ends_with(b"\r\n\r\nok")) {
            match self.0.read(&mut buffer) {
                Ok(0) => break,
                Ok(size) => answer.extend_from_slice(&buffer[..size]),
                Err(error) => panic!("{error} behind {:?}", String::from_utf8_lossy(&answer)),
            }
        }
        let answer = String::from_utf8(answer).expect("an answer in UTF-8");
        let is_steady = |line: &&str| !line.starts_with("Sozu-Id:") && !line.starts_with("date:");
        answer.split_inclusive("\r\n").filter(is_steady).collect()
    }
}

/// The backend keeps its connection whatever the version of the request, so
/// that nothing but Sōzu closes the connection of the client.
#[test]
fn test_an_http10_client_of_an_h1_backend() {
    const SIZED: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    const SAYS_SO: &str =
        "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 2\r\n\r\nok";
    const CHUNKED: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                           1\r\no\r\n1\r\nk\r\n0\r\nX-Sum: 1\r\n\r\n";
    const EARLY_HINTS: &str = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\n";
    const KEPT: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok";

    let address = create_local_address();
    let mut backend = SyncBackend::new("HTTP10-H1-BACK", address, SIZED);
    backend.connect();
    let (mut worker, front) = start("HTTP10-H1", address, false);
    // (what the client asks, what the backend writes, what the client gets, and
    // whether its connection stays open)
    let cases: [(&str, &[&str], &str, bool); 7] = [
        (
            "",
            &[SIZED],
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            false,
        ),
        (
            "",
            &[CHUNKED],
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nok",
            false,
        ),
        (KEEP_ALIVE, &[SIZED], KEPT, true),
        (KEEP_ALIVE, &[SAYS_SO], SAYS_SO, true),
        // Nothing but the close tells this client where the content ends.
        (
            KEEP_ALIVE,
            &[CHUNKED],
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nok",
            false,
        ),
        (KEEP_ALIVE, &[EARLY_HINTS, SIZED], KEPT, true),
        (
            KEEP_ALIVE,
            &[&CHUNKED[..60], &CHUNKED[60..]],
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nok",
            false,
        ),
    ];
    for (connection, (option, writes, expected, is_kept)) in cases.into_iter().enumerate() {
        let mut client = Client::connect(front);
        for exchange in 0..1 + usize::from(is_kept) {
            let case = format!("{option:?}, {writes:?}, exchange {exchange}");
            client.ask(option);
            assert!(exchange > 0 || accept(&mut backend, connection), "{case}");
            let is_asked = receive(&mut backend, connection, "GET / HTTP/1.0", BUDGET);
            assert!(is_asked, "{case}: the backend is asked on its connection");
            for bytes in writes {
                send(&mut backend, connection, *bytes);
                thread::sleep(SETTLE);
            }
            assert_eq!(client.read(is_kept), expected, "{case}");
        }
    }
    worker.soft_stop();
    assert!(worker.wait_for_server_stop());
}

/// `kawa` makes chunks of a response whose length the backend does not state,
/// for an HTTP/1.1 client.
#[test]
fn test_an_http10_client_of_an_h2_backend() {
    const HEAD: &str = "HTTP/1.1 200 FromH2\r\ncontent-type: text/plain\r\ncontent-length: 2\r\n";
    let address = create_local_address();
    let mut backend = H2Backend::start("HTTP10-H2-BACK", address, "ok");
    let (mut worker, front) = start("HTTP10-H2", address, true);
    for (option, connection) in [("", "close"), (KEEP_ALIVE, "keep-alive")] {
        let is_kept = connection == "keep-alive";
        let mut client = Client::connect(front);
        for exchange in 0..1 + usize::from(is_kept) {
            client.ask(option);
            assert_eq!(
                client.read(is_kept),
                format!("{HEAD}Connection: {connection}\r\n\r\nok"),
                "{option:?}, exchange {exchange}"
            );
        }
    }
    worker.soft_stop();
    assert!(worker.wait_for_server_stop());
    backend.stop();

    // This backend answers one request per connection, and the worker would give the
    // connection of a client to the next one: each has a worker of its own.
    for option in ["", KEEP_ALIVE] {
        let address = create_local_address();
        let backend = RawH2ResponseBackend::new(address);
        backend.push_interim("103");
        backend.set_body_with_delay("ok", SETTLE);
        backend.set_trailers(Some(vec![(b"x-sum".to_vec(), b"1".to_vec())]));
        // Its close must not be what the client gets.
        backend.set_hold(Duration::from_secs(1));
        let (mut worker, front) = start("HTTP10-H2-UNSIZED", address, true);
        let mut client = Client::connect(front);
        client.ask(option);
        assert_eq!(
            client.read(false),
            "HTTP/1.1 200 FromH2\r\nConnection: close\r\n\r\nok",
            "{option:?}"
        );
        worker.soft_stop();
        assert!(worker.wait_for_server_stop());
    }
}
