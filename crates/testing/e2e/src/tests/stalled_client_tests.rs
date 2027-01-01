//! A client that stops reading, its connection still open, keeps nothing of
//! Sōzu past `front_timeout`.
//!
//! Each expiry used to re-arm the timeout for as long as Sōzu held output for
//! the client. That client then kept its connection, its buffers and its slot
//! under `max_connections` until the zombie check, half an hour later by
//! default, and a soft-stopped worker waited for it. A few small pages were
//! enough, asked for one after the other and never read.
//!
//! How much of a response leaves before the client blocks Sōzu is the
//! kernel's to say, and it matters: over plain HTTP/1.1, `front_timeout`
//! already closed a client whose current page had not started to leave, or was
//! too long for Sōzu to hold whole. So the socket buffers are small, and
//! several clients ask for pages of different sizes.
//!
//! `Mux::client_stopped_reading` (`crates/proto/src/protocol/mux/mod.rs`) says
//! which client that is. That a client which still reads is kept, however
//! slowly it does, is shown by the unit tests next to it: here it would depend
//! on the load of the host. The last test shows what a soft stop owes to a
//! client that reads late: its whole page.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, ListenerType, UpdateHttpsListenerConfig, request::RequestType,
    },
};
use sozu_lib::metrics::names;

use super::{
    drain_tests::{reap, stops_within},
    h1_unsolicited_upgrade_tests::accept_within,
    h2_utils::{
        H2_CLIENT_PREFACE, H2Frame, connect_with_small_receive_buffer, setup_h2_listener_with,
    },
    interim_response_tests::shrink_send_buffer,
    silent_connection_tests::await_metric,
    tests::create_local_address,
};
use crate::{
    http_utils::http_ok_response,
    mock::{https_client::Verifier, sync_backend::Backend as SyncBackend},
    port_registry::bind_std_listener,
    sozu::worker::Worker,
    tests::{State, close_idle_connections_at_once, repeat_until_error_or, setup_test},
};

/// `front_timeout` of the listeners, in seconds.
const FRONT_TIMEOUT: u32 = 1;
/// How long Sōzu gets to let go of a client that stopped reading: well past
/// the few `front_timeout` it takes, and short of every other bound on the
/// session, of which the nearest are 30 s away (`back_timeout` and
/// `h2_stream_idle_timeout_seconds`).
const BUDGET: Duration = Duration::from_secs(10);
/// What an HTTP/1.1 client asks for in one write: far more than the socket
/// buffers hold, whatever its pages.
const REQUESTS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Protocol {
    H1,
    H1Tls,
    H2Tls,
}

impl Protocol {
    /// The page each client asks for, in bytes: over HTTP/1.1 all of them fit
    /// in one buffer of Sōzu, and over HTTP/2 the only one fills every buffer
    /// on its way.
    fn pages(self) -> Vec<usize> {
        match self {
            Protocol::H1 | Protocol::H1Tls => (7..=16).map(|page| page * 1_000).collect(),
            Protocol::H2Tls => vec![1 << 25],
        }
    }
}

pub(super) trait Connection: Read + Write + Send {}
impl<T: Read + Write + Send> Connection for T {}

/// Serve the connections Sōzu opens to `address`, one for each page and only
/// that page, and count the requests they carry.
fn spawn_backend(address: SocketAddr, pages: &[usize]) -> Arc<AtomicUsize> {
    let listener = Arc::new(bind_std_listener(address, "stalled client backend"));
    let asked = Arc::new(AtomicUsize::new(0));
    for _ in pages {
        let (listener, asked) = (listener.clone(), asked.clone());
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut requests = String::new();
            let mut buffer = [0; 4096];
            while let Ok(read @ 1..) = stream.read(&mut buffer) {
                requests.push_str(&String::from_utf8_lossy(&buffer[..read]));
                while let Some((request, rest)) = requests.split_once("\r\n\r\n") {
                    let page = request
                        .split_once(" /")
                        .and_then(|(_method, path)| path.split(' ').next()?.parse().ok())
                        .expect("the path of each request is the size of its page");
                    requests = rest.to_owned();
                    asked.fetch_add(1, Ordering::SeqCst);
                    let response = http_ok_response("x".repeat(page));
                    if stream.write_all(response.as_bytes()).is_err() {
                        return;
                    }
                }
            }
        });
    }
    asked
}

/// A worker whose listener gives a client these timeouts, in seconds, and its
/// socket a small send buffer. Returns the requests its backend gets, too.
pub(super) fn setup(
    name: &str,
    protocol: Protocol,
    front_timeout: Option<u32>,
    request_timeout: Option<u32>,
) -> (Worker, SocketAddr, Arc<AtomicUsize>) {
    let (mut worker, front) = if protocol == Protocol::H1 {
        let front = create_local_address();
        let (config, listeners, state) = Worker::empty_http_config(front);
        shrink_send_buffer(listeners.http[0].1);
        let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);
        worker.send_proxy_request_type(RequestType::AddHttpListener(
            ListenerBuilder::new_http(front.into())
                .with_front_timeout(front_timeout)
                .with_request_timeout(request_timeout)
                .to_http(None)
                .unwrap(),
        ));
        worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: front.into(),
            proxy: ListenerType::Http.into(),
            from_scm: false,
        }));
        worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
            "cluster_0",
        )));
        worker.send_proxy_request_type(RequestType::AddHttpFrontend(
            Worker::default_http_frontend("cluster_0", front),
        ));
        (worker, front)
    } else {
        let (mut worker, _, address) = setup_h2_listener_with(name, shrink_send_buffer);
        worker.send_proxy_request_type(RequestType::UpdateHttpsListener(
            UpdateHttpsListenerConfig {
                address: address.clone(),
                front_timeout,
                request_timeout,
                ..Default::default()
            },
        ));
        (worker, address.into())
    };
    let back = create_local_address();
    let asked = spawn_backend(back, &protocol.pages());
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back,
        None,
    )));
    worker.read_to_last();
    (worker, front, asked)
}

/// The client end of `socket`, a connection to a listener of `protocol`.
pub(super) fn client_of(protocol: Protocol, socket: TcpStream) -> Box<dyn Connection> {
    if protocol == Protocol::H1 {
        return Box::new(socket);
    }
    let mut config = crate::crypto::client_config_builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier))
        .with_no_client_auth();
    config.alpn_protocols = match protocol {
        Protocol::H2Tls => vec![b"h2".to_vec()],
        _ => vec![b"http/1.1".to_vec()],
    };
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let connection = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
    let mut tls = rustls::StreamOwned::new(connection, socket);
    super::h2_utils::finish_tls_handshake(&mut tls).expect("the TLS handshake with sozu completes");
    Box::new(tls)
}

/// Connect to `front`, ask for `page`, again and again over HTTP/1.1, and read
/// none of it. The connection lasts as long as what is returned.
fn ask_and_stop_reading(
    protocol: Protocol,
    front: SocketAddr,
    page: usize,
) -> std::io::Result<Box<dyn Connection>> {
    let socket = connect_with_small_receive_buffer(front);
    socket.set_read_timeout(Some(BUDGET))?;
    socket.set_write_timeout(Some(BUDGET))?;
    let mut client = client_of(protocol, socket);

    if protocol != Protocol::H2Tls {
        let get = format!("GET /{page} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        client.write_all(get.repeat(REQUESTS).as_bytes())?;
        client.flush()?;
        return Ok(client);
    }

    // The windows are wide open: only the socket holds Sōzu back.
    const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 0x4;
    const MAX_WINDOW: u32 = (1 << 31) - 1;
    let mut opening = H2_CLIENT_PREFACE.to_vec();
    opening.extend(H2Frame::settings(&[(SETTINGS_INITIAL_WINDOW_SIZE, MAX_WINDOW)]).encode());
    opening.extend(H2Frame::window_update(0, MAX_WINDOW - 65_535).encode());
    let path = format!("/{page}");
    let mut get = vec![0x82, 0x87, 0x04, path.len() as u8];
    get.extend_from_slice(path.as_bytes());
    get.extend_from_slice(b"\x01\x09localhost");
    opening.extend(H2Frame::headers(1, get, true, true).encode());
    client.write_all(&opening)?;
    client.flush()?;
    // Sōzu closes a connection that does not acknowledge its SETTINGS, the
    // first frame it sends (RFC 9113 §3.4). Nothing past it is read.
    let mut head = [0; 9];
    client.read_exact(&mut head)?;
    let length = u32::from_be_bytes([0, head[0], head[1], head[2]]);
    client.read_exact(&mut vec![0; length as usize])?;
    client.write_all(&H2Frame::settings_ack().encode())?;
    client.flush()?;
    Ok(client)
}

/// Wait until no other request reaches the backend: Sōzu has stopped serving
/// the clients. `true` when it still owes them responses.
fn stalls(protocol: Protocol, asked: &AtomicUsize) -> bool {
    let deadline = Instant::now() + BUDGET;
    let mut before = 0;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(300));
        let now = asked.load(Ordering::SeqCst);
        if now > 0 && now == before {
            println!("{protocol:?}: stalled after {now} requests");
            return protocol == Protocol::H2Tls || now < REQUESTS * protocol.pages().len();
        }
        before = now;
    }
    println!("{protocol:?}: {before} requests, and still asking after {BUDGET:?}");
    false
}

/// Send a byte on half of the connections, five times a second, until `done`:
/// the start of a request nobody will answer. Sōzu closes them meanwhile, so
/// what a write returns says nothing.
fn keep_sending(clients: &mut [Box<dyn Connection>], done: &AtomicBool) {
    while !done.load(Ordering::SeqCst) {
        for client in clients.iter_mut().step_by(2) {
            let _ = client.write_all(b"G").and_then(|()| client.flush());
        }
        thread::sleep(Duration::from_millis(200));
    }
}

/// Have clients stop reading, then see whether `released` says that Sōzu let
/// go of them all. They stay connected all along, and over HTTP/1.1 half of
/// them go on sending: that alone must not keep a connection.
fn try_clients_that_stopped_reading(
    name: &str,
    protocol: Protocol,
    released: impl Fn(&mut Worker) -> bool,
) -> State {
    let (mut worker, front, asked) = setup(name, protocol, Some(FRONT_TIMEOUT), None);
    let mut clients: std::io::Result<Vec<_>> = protocol
        .pages()
        .into_iter()
        .map(|page| ask_and_stop_reading(protocol, front, page))
        .collect();
    if let Err(error) = &clients {
        println!("{protocol:?}: a client could not ask: {error}");
    }
    let state = match &mut clients {
        Ok(clients) if stalls(protocol, &asked) => {
            let done = AtomicBool::new(protocol == Protocol::H2Tls);
            let released = thread::scope(|scope| {
                scope.spawn(|| keep_sending(clients, &done));
                let released = released(&mut worker);
                done.store(true, Ordering::SeqCst);
                released
            });
            if released {
                State::Success
            } else {
                State::Fail
            }
        }
        _ => State::Undecided,
    };
    drop(clients);
    if reap(worker) { state } else { State::Fail }
}

/// `front_timeout` closes the connection of a client that stopped reading.
///
/// TO SEE THIS RED: drop the `client_stopped_reading` close from the
/// `should_write` tail of `Mux::timeout_inner`
/// (`crates/proto/src/protocol/mux/mod.rs`), or, over HTTP/1.1, make
/// `ConnectionH1::reads_ahead` (`crates/proto/src/protocol/mux/h1.rs`) answer
/// `false`.
fn front_timeout_closes_a_client_that_stopped_reading(protocol: Protocol) {
    let state = repeat_until_error_or(3, "front_timeout: a client that stopped reading", || {
        try_clients_that_stopped_reading("STALLED-TIMEOUT", protocol, |worker| {
            let held = await_metric(worker, names::client::CONNECTIONS, BUDGET, |held| held == 0);
            println!("{protocol:?}: client.connections reads {held:?}");
            held == Some(0)
        })
    });
    assert_eq!(state, State::Success, "{protocol:?}");
}

#[test]
fn test_front_timeout_closes_a_plain_h1_client_that_stopped_reading() {
    front_timeout_closes_a_client_that_stopped_reading(Protocol::H1);
}

#[test]
fn test_front_timeout_closes_a_tls_h1_client_that_stopped_reading() {
    front_timeout_closes_a_client_that_stopped_reading(Protocol::H1Tls);
}

#[test]
fn test_front_timeout_closes_an_h2_client_that_stopped_reading() {
    front_timeout_closes_a_client_that_stopped_reading(Protocol::H2Tls);
}

/// Have clients hold back the last byte of a request until its response blocks
/// Sōzu, then see whether Sōzu lets go of them. They read nothing, and stay
/// connected all along.
fn try_requests_that_end_behind_their_response(protocol: Protocol) -> State {
    let (mut worker, front, asked) = setup("STALLED-LATE-END", protocol, Some(FRONT_TIMEOUT), None);
    let clients: std::io::Result<Vec<_>> = protocol
        .pages()
        .into_iter()
        .map(|page| {
            let socket = connect_with_small_receive_buffer(front);
            socket.set_read_timeout(Some(BUDGET))?;
            socket.set_write_timeout(Some(BUDGET))?;
            let mut client = client_of(protocol, socket);
            // More than the socket buffers hold.
            let page = page * 20;
            let request =
                format!("POST /{page} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n1");
            client.write_all(request.as_bytes())?;
            client.flush()?;
            Ok(client)
        })
        .collect();
    if let Err(error) = &clients {
        println!("{protocol:?}: a client could not ask: {error}");
    }
    let state = match clients {
        Ok(mut clients) if stalls(protocol, &asked) => {
            for client in &mut clients {
                // On a slow machine, Sōzu may have closed it already.
                let _ = client.write_all(b"2").and_then(|()| client.flush());
            }
            let connections = names::client::CONNECTIONS;
            let held = await_metric(&mut worker, connections, BUDGET, |held| held == 0);
            println!("{protocol:?}: client.connections reads {held:?}");
            if held == Some(0) {
                State::Success
            } else {
                State::Fail
            }
        }
        _ => State::Undecided,
    };
    if reap(worker) { state } else { State::Fail }
}

/// `front_timeout` closes such a client too when its request ends after its
/// response has started. That end used to clear its deadline, and nothing
/// armed another one.
///
/// TO SEE THIS RED: drop the `bound_client_that_holds_output` call from
/// `Mux::ready` (`crates/proto/src/protocol/mux/mod.rs`).
fn front_timeout_closes_a_client_whose_request_ends_late(protocol: Protocol) {
    let state = repeat_until_error_or(3, "front_timeout: a request that ends late", || {
        try_requests_that_end_behind_their_response(protocol)
    });
    assert_eq!(state, State::Success, "{protocol:?}");
}

#[test]
fn test_front_timeout_closes_a_plain_h1_client_whose_request_ends_late() {
    front_timeout_closes_a_client_whose_request_ends_late(Protocol::H1);
}

#[test]
fn test_front_timeout_closes_a_tls_h1_client_whose_request_ends_late() {
    front_timeout_closes_a_client_whose_request_ends_late(Protocol::H1Tls);
}

/// A soft stop waits for a client that stopped reading no longer than
/// `front_timeout` does. Over HTTP/2, `h2_graceful_shutdown_deadline_seconds`
/// always bounded it.
///
/// TO SEE THIS RED: as above, or, for the TLS client, drop the deadline
/// restored at the end of `Mux::drive_frontend_shutdown_io`.
fn a_soft_stop_ends_despite_a_client_that_stopped_reading(protocol: Protocol) {
    let state = repeat_until_error_or(3, "soft stop: a client that stopped reading", || {
        try_clients_that_stopped_reading("STALLED-SOFT-STOP", protocol, |worker| {
            worker.soft_stop();
            stops_within(worker, BUDGET)
        })
    });
    assert_eq!(state, State::Success, "{protocol:?}");
}

#[test]
fn test_a_soft_stop_ends_despite_a_plain_h1_client_that_stopped_reading() {
    a_soft_stop_ends_despite_a_client_that_stopped_reading(Protocol::H1);
}

#[test]
fn test_a_soft_stop_ends_despite_a_tls_h1_client_that_stopped_reading() {
    a_soft_stop_ends_despite_a_client_that_stopped_reading(Protocol::H1Tls);
}

/// Have a client ask for a page, then for the next one before the first has
/// ended, and soft-stop the worker in between. The client reads nothing until
/// the worker has exited.
fn try_a_soft_stop_ends_the_page_in_flight() -> State {
    /// Far more than the client's socket takes, far less than Sōzu's does.
    const PAGE: usize = 100_000;
    const GET: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";

    let front = create_local_address();
    let (config, listeners, state) = Worker::empty_http_config(front);
    let (mut worker, backends) = setup_test(
        "PIPELINED-SOFT-STOP",
        config,
        listeners,
        state,
        front,
        1,
        false,
    );
    // With time left, the next request is served: see `try_a_soft_stop_ends_both_pages`.
    if !close_idle_connections_at_once(&mut worker, front) {
        return State::Undecided;
    }
    let page = "x".repeat(PAGE);
    let response = http_ok_response(page.as_str());
    let (start, end) = response.split_at(response.len() - 10);
    let mut backend = SyncBackend::new("PIPELINED-SOFT-STOP", backends[0], start);
    backend.connect();

    let mut client = connect_with_small_receive_buffer(front);
    client.set_read_timeout(Some(BUDGET)).unwrap();
    client.write_all(GET).unwrap();
    assert!(accept_within(&mut backend, 0, BUDGET), "no request came");
    backend.receive(0);
    let sent = backend.send(0);
    client.write_all(GET).unwrap();

    worker.soft_stop();
    // The gauge falls right before the first pass of the stop over the
    // sessions, so an answer that reads 0 comes after a pass.
    let live = await_metric(&mut worker, names::server::LIVE, BUDGET, |live| live == 0);
    backend.set_response(end);
    backend.send(0);
    let stopped = stops_within(&worker, BUDGET);
    let mut received = Vec::new();
    let read = client.read_to_end(&mut received);
    println!("sent {sent:?} then the end, live: {live:?}, stopped: {stopped}, read: {read:?}");

    let whole = read.is_ok() && received.ends_with(page.as_bytes());
    if reap(worker) && stopped && whole {
        State::Success
    } else {
        State::Fail
    }
}

/// A soft stop delivers the whole page of a client that has already sent its
/// next request. Nobody will serve that request, but Sōzu reads it: a socket
/// closed with input left unread resets its connection, and the client loses
/// what it had not received yet.
///
/// TO SEE THIS RED: in `Mux::drive_frontend_shutdown_io`, read an HTTP/1.1
/// frontend only when its interest asks for it.
#[test]
fn test_a_soft_stop_ends_the_page_of_a_client_that_sent_its_next_request() {
    let state = repeat_until_error_or(
        3,
        "soft stop: a client that sent its next request",
        try_a_soft_stop_ends_the_page_in_flight,
    );
    assert_eq!(state, State::Success);
}

/// The same client, whose worker leaves its idle connections time for one more request.
/// Its page began before the stop, so it could not say that the connection closes.
fn try_a_soft_stop_ends_both_pages() -> State {
    const PAGE: usize = 100_000;
    const GET: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";

    let front = create_local_address();
    let (config, listeners, state) = Worker::empty_http_config(front);
    let (mut worker, backends) =
        setup_test("PIPELINED-DRAIN", config, listeners, state, front, 1, false);
    let page = "x".repeat(PAGE);
    let response = http_ok_response(page.as_str());
    let (start, end) = response.split_at(response.len() - 10);
    let mut backend = SyncBackend::new("PIPELINED-DRAIN", backends[0], start);
    backend.connect();

    let mut client = connect_with_small_receive_buffer(front);
    client.set_read_timeout(Some(BUDGET)).unwrap();
    client.write_all(GET).unwrap();
    assert!(accept_within(&mut backend, 0, BUDGET), "no request came");
    backend.receive(0);
    backend.send(0);
    client.write_all(GET).unwrap();

    worker.soft_stop();
    let live = await_metric(&mut worker, names::server::LIVE, BUDGET, |live| live == 0);
    backend.set_response(end);
    backend.send(0);
    // The client reads nothing of the first page before the worker has the second.
    let asked = backend.receive(0);
    backend.set_response(http_ok_response("the second page"));
    backend.send(0);
    let stopped = stops_within(&worker, BUDGET);
    let mut received = Vec::new();
    let read = client.read_to_end(&mut received);
    let received = String::from_utf8_lossy(&received);
    let second = received.split_once(page.as_str()).map(|(_, second)| second);
    println!("live: {live:?}, asked: {asked:?}, stopped: {stopped}, read: {read:?}, {second:?}");

    let is_told = second.is_some_and(|second| {
        second.contains("\r\nConnection: close\r\n") && second.ends_with("the second page")
    });
    if reap(worker) && stopped && read.is_ok() && is_told {
        State::Success
    } else {
        State::Fail
    }
}

/// A client that sent its next request during a page gets both, and the second says that
/// the connection closes.
///
/// TO SEE THIS RED: in `Mux::announce_last_exchange`
/// (`crates/proto/src/protocol/mux/mod.rs`), set neither `closes_after_next` nor
/// `HttpContext::closing`.
#[test]
fn test_a_soft_stop_serves_the_request_that_a_client_sent_during_its_page() {
    let state = repeat_until_error_or(
        3,
        "soft stop: a client that sent its next request, and has time for it",
        try_a_soft_stop_ends_both_pages,
    );
    assert_eq!(state, State::Success);
}
