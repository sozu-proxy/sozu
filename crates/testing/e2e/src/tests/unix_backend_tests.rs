//! End-to-end tests for backends reached over UNIX domain sockets
//! (`AddBackend::unix_path`, sozu-proxy/sozu#152).
//!
//! Each backend's identity `address` is a reserved loopback port nobody
//! listens on: a proxy that dialed it over TCP would be refused, so a
//! response proves the bytes went through the UNIX socket.
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    thread::{self, JoinHandle},
    time::Duration,
};

use sozu_command_lib::{
    config::Config,
    proto::command::{AddBackend, request::RequestType},
};

use crate::{
    http_utils::{http_ok_response, http_request},
    mock::client::Client,
    sozu::worker::Worker,
    tests::{
        State,
        passive_detection_tests::metric,
        repeat_until_error_or, setup_test,
        tcp_tests::setup_tcp_test,
        tests::{create_local_address, create_unbound_local_address},
    },
};

const DEADLINE: Duration = Duration::from_secs(5);

/// A filesystem socket path no other test uses, removed when dropped.
struct SocketPath(PathBuf);

impl SocketPath {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "sozu-e2e-{tag}-{}-{}.sock",
            std::process::id(),
            create_unbound_local_address().port()
        ));
        let _ = std::fs::remove_file(&path);
        SocketPath(path)
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
/// An abstract-namespace name no other test uses.
fn abstract_name(tag: &str) -> String {
    format!(
        "sozu-e2e-{tag}-{}-{}",
        std::process::id(),
        create_unbound_local_address().port()
    )
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn bind_abstract(name: &str) -> UnixListener {
    #[cfg(target_os = "android")]
    use std::os::android::net::SocketAddrExt;
    #[cfg(target_os = "linux")]
    use std::os::linux::net::SocketAddrExt;
    let address = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())
        .expect("a short abstract name fits a sockaddr_un");
    UnixListener::bind_addr(&address).expect("bind the abstract backend socket")
}

/// Accept one connection on `listener`, read one HTTP/1 request head, answer
/// `response`, and hand back what was read.
fn serve_one_http(listener: UnixListener, response: String) -> JoinHandle<String> {
    thread::spawn(move || {
        let (mut stream, _) = listener
            .accept()
            .expect("sozu connects to the unix backend");
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => request.extend_from_slice(&buf[..n]),
            }
        }
        stream.write_all(response.as_bytes()).unwrap();
        String::from_utf8_lossy(&request).into_owned()
    })
}

/// Accept one connection on `listener` and echo `len` bytes back.
fn echo_one(listener: UnixListener, len: usize) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let (mut stream, _) = listener
            .accept()
            .expect("sozu connects to the unix backend");
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        let mut received = vec![0u8; len];
        stream
            .read_exact(&mut received)
            .expect("read the relayed bytes");
        stream.write_all(&received).unwrap();
        received
    })
}

fn unix_backend(address: SocketAddr, unix_path: String) -> AddBackend {
    AddBackend {
        unix_path: Some(unix_path),
        ..Worker::default_backend("cluster_0", "cluster_0-unix", address, None)
    }
}

/// Give `cluster_0` two backends, which it calls in turn. The first one is a path that
/// no service listens on, so `connect(2)` fails at once. The second one is `ready`,
/// served by the listener.
fn add_backend_behind_a_stopped_one(worker: &mut Worker, tag: &str) -> (UnixListener, SocketPath) {
    let [stopped, ready] =
        ["stopped", "ready"].map(|service| SocketPath::new(&format!("{tag}-{service}")));
    let listener = UnixListener::bind(&ready.0).expect("bind the backend socket");
    for (id, path) in [("cluster_0-stopped", &stopped), ("cluster_0-ready", &ready)] {
        worker.send_proxy_request_type(RequestType::add_backend(AddBackend {
            backend_id: id.to_owned(),
            ..unix_backend(
                create_unbound_local_address(),
                path.0.to_str().unwrap().to_owned(),
            )
        }));
    }
    worker.read_to_last();
    (listener, ready)
}

/// How many connects of `cluster_0` failed, by both counters that say so.
fn failed_connects(worker: &mut Worker) -> [Option<i64>; 2] {
    [
        "backend.connections.error",
        "backend.passive.errors.connect",
    ]
    .map(|name| metric(worker, name))
}

/// An HTTP request reaches the backend listening on `listener`, dialed
/// through `unix_path`, and its response comes back to the client.
fn try_http_unix_backend(name: &str, listener: UnixListener, unix_path: String) -> State {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_config();
    let (mut worker, _) = setup_test(name, config, listeners, state, front_address, 0, false);
    worker.send_proxy_request_type(RequestType::add_backend(unix_backend(
        create_unbound_local_address(),
        unix_path,
    )));
    worker.read_to_last();

    let backend = serve_one_http(listener, http_ok_response("pong-unix"));
    let mut client = Client::new(
        "client",
        front_address,
        http_request("GET", "/api", "ping", "localhost"),
    );
    client.connect();
    client.send();
    let response = client.receive_response(DEADLINE);
    let request = backend.join().expect("the backend thread completes");

    worker.soft_stop();
    worker.wait_for_server_stop();

    println!("backend read: {request:?}, client read: {response:?}");
    match response {
        Some(response) if response.contains("pong-unix") && request.starts_with("GET /api") => {
            State::Success
        }
        _ => State::Fail,
    }
}

#[test]
fn test_http_unix_path_backend() {
    assert_eq!(
        repeat_until_error_or(3, "HTTP over a filesystem UNIX backend", || {
            let path = SocketPath::new("http");
            let listener = UnixListener::bind(&path.0).expect("bind the backend socket");
            try_http_unix_backend("UNIX-HTTP", listener, path.0.to_str().unwrap().to_owned())
        }),
        State::Success
    );
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn test_http_abstract_unix_backend() {
    assert_eq!(
        repeat_until_error_or(3, "HTTP over an abstract UNIX backend", || {
            let name = abstract_name("http");
            let listener = bind_abstract(&name);
            try_http_unix_backend("UNIX-HTTP-ABSTRACT", listener, format!("@{name}"))
        }),
        State::Success
    );
}

/// The first backend of an HTTP cluster is a path that no service listens on. The request
/// goes to the second one, and the failed connect is counted.
fn try_http_unix_backend_behind_a_stopped_one() -> State {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_config();
    let (mut worker, _) = setup_test(
        "UNIX-HTTP-STOPPED",
        config,
        listeners,
        state,
        front_address,
        0,
        false,
    );
    let (listener, ready) = add_backend_behind_a_stopped_one(&mut worker, "http");

    let backend = serve_one_http(listener, http_ok_response("pong-unix"));
    let mut client = Client::new(
        "client",
        front_address,
        http_request("GET", "/api", "ping", "localhost"),
    );
    client.connect();
    client.send();
    let response = client.receive_response(DEADLINE);
    // A proxy that never dials the socket leaves the backend in `accept`:
    // wake it so the failure is reported instead of hanging the join.
    let _ = UnixStream::connect(&ready.0);
    let request = backend.join().unwrap_or_default();
    let failures = failed_connects(&mut worker);

    worker.soft_stop();
    worker.wait_for_server_stop();

    println!("backend read: {request:?}, client read: {response:?}, failed connects: {failures:?}");
    match response {
        Some(response)
            if response.contains("pong-unix")
                && request.starts_with("GET /api")
                && failures == [Some(1), Some(1)] =>
        {
            State::Success
        }
        _ => State::Fail,
    }
}

#[test]
fn test_http_unix_path_without_a_service_fails_over() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "HTTP past a UNIX backend without a service",
            try_http_unix_backend_behind_a_stopped_one
        ),
        State::Success
    );
}

/// TCP passthrough relays both directions through a UNIX backend.
fn try_tcp_unix_backend() -> State {
    let path = SocketPath::new("tcp");
    let listener = UnixListener::bind(&path.0).expect("bind the backend socket");
    let (mut worker, _, front_address) = setup_tcp_test("UNIX-TCP", 0);
    worker.send_proxy_request_type(RequestType::add_backend(unix_backend(
        create_unbound_local_address(),
        path.0.to_str().unwrap().to_owned(),
    )));
    worker.read_to_last();

    let payload = b"raw bytes through a unix socket".to_vec();
    let backend = echo_one(listener, payload.len());
    let mut client = TcpStream::connect(front_address).expect("connect to sozu");
    client.set_read_timeout(Some(DEADLINE)).unwrap();
    client.write_all(&payload).unwrap();
    let mut echoed = vec![0u8; payload.len()];
    let read = client.read_exact(&mut echoed);
    let received = backend.join().expect("the backend thread completes");

    worker.soft_stop();
    worker.wait_for_server_stop();

    if read.is_ok() && echoed == payload && received == payload {
        State::Success
    } else {
        println!("read: {read:?}, echoed: {echoed:?}, backend received: {received:?}");
        State::Fail
    }
}

#[test]
fn test_tcp_unix_path_backend() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "TCP over a filesystem UNIX backend",
            try_tcp_unix_backend
        ),
        State::Success
    );
}

/// The first backend of a TCP cluster is a path that no service listens on. The session
/// goes to the second one, its client never knows, and the failed connect is counted.
fn try_tcp_unix_backend_behind_a_stopped_one() -> State {
    let (mut worker, _, front_address) = setup_tcp_test("UNIX-TCP-STOPPED", 0);
    let (listener, ready) = add_backend_behind_a_stopped_one(&mut worker, "tcp");

    let payload = b"raw bytes for the second backend".to_vec();
    let backend = echo_one(listener, payload.len());
    let mut client = TcpStream::connect(front_address).expect("connect to sozu");
    client.set_read_timeout(Some(DEADLINE)).unwrap();
    let mut echoed = vec![0u8; payload.len()];
    let answer = client
        .write_all(&payload)
        .and_then(|()| client.read_exact(&mut echoed));
    // A proxy that never dials the socket leaves the backend in `accept`:
    // wake it so the failure is reported instead of hanging the join.
    let _ = UnixStream::connect(&ready.0);
    let received = backend.join().unwrap_or_default();
    let failures = failed_connects(&mut worker);

    worker.soft_stop();
    worker.wait_for_server_stop();

    println!(
        "answer: {answer:?}, echoed: {echoed:?}, backend received: {received:?}, \
         failed connects: {failures:?}"
    );
    let counted = failures == [Some(1), Some(1)];
    if answer.is_ok() && echoed == payload && received == payload && counted {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_tcp_unix_path_without_a_service_fails_over() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "TCP past a UNIX backend without a service",
            try_tcp_unix_backend_behind_a_stopped_one
        ),
        State::Success
    );
}

/// A `host:port` backend with a `unix_path`, loaded through the real file
/// configuration path, keeps its `unix_path` on the resolved backend the
/// worker selects and dials the UNIX socket, never the TCP identity. That
/// every expanded address keeps `unix_path` is covered by the focused unit
/// tests in `crates/command/src/config.rs`, not by this test.
fn try_file_config_dns_unix_backend() -> State {
    let path = SocketPath::new("dns");
    let listener = UnixListener::bind(&path.0).expect("bind the backend socket");
    let front_address = create_unbound_local_address();
    let identity_port = create_unbound_local_address().port();

    let directory = tempfile::tempdir().expect("create the configuration directory");
    let config_path = directory.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
[[listeners]]
protocol = "http"
address = "{front_address}"

[clusters.cluster_0]
protocol = "http"
frontends = [{{ address = "{front_address}", hostname = "localhost" }}]
backends = [{{ address = "localhost:{identity_port}", unix_path = {unix_path:?} }}]
"#,
            unix_path = path.0.to_str().unwrap()
        ),
    )
    .expect("write the configuration file");

    let config = Config::load_from_path(config_path.to_str().unwrap())
        .expect("the file configuration loads");
    let messages = config
        .generate_config_messages()
        .expect("the configuration yields worker requests");

    let (server_config, listeners, state) = Worker::empty_config();
    let mut worker =
        Worker::start_new_worker_owned("UNIX-DNS-FILE-CONFIG", server_config, listeners, state);
    for message in messages {
        worker.send_proxy_request(message.content);
    }
    worker.read_to_last();

    let backend = serve_one_http(listener, http_ok_response("pong-unix-dns"));
    let mut client = Client::new(
        "client",
        front_address,
        http_request("GET", "/api", "ping", "localhost"),
    );
    client.connect();
    client.send();
    let response = client.receive_response(DEADLINE);
    // A proxy that never dials the socket leaves the backend in `accept`:
    // wake it so the failure is reported instead of hanging the join.
    let _ = UnixStream::connect(&path.0);
    let request = backend.join().unwrap_or_default();

    worker.soft_stop();
    worker.wait_for_server_stop();

    println!("backend read: {request:?}, client read: {response:?}");
    match response {
        Some(response) if response.contains("pong-unix-dns") && request.starts_with("GET /api") => {
            State::Success
        }
        _ => State::Fail,
    }
}

#[test]
fn test_file_config_dns_expanded_unix_path_backend() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "file-configured DNS backend over a filesystem UNIX socket",
            try_file_config_dns_unix_backend
        ),
        State::Success
    );
}
