//! How many streams an HTTP/2 backend takes at once on one connection
//! (`SETTINGS_MAX_CONCURRENT_STREAMS`, RFC 9113 §5.1.2). Sōzu gives a new
//! connection its first requests before the backend has said that number.

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::proto::command::{Cluster, request::RequestType};

use super::{
    h2_utils::{
        H2_CLIENT_PREFACE, H2_ERROR_REFUSED_STREAM, H2_FRAME_HEADERS, H2_FRAME_SETTINGS, H2Frame,
        advance_one_frame, h2_handshake, raw_h2_connection, setup_h2_listener_only,
        stream_status_matches,
    },
    interim_response_tests::{GET, finish, frames_until, request},
    tests::create_local_address,
};
use crate::{
    port_registry::bind_std_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

const SETTINGS_MAX_CONCURRENT_STREAMS: u16 = 3;
/// `:status: 200`, from the static table (RFC 7541, appendix A).
const STATUS_200: u8 = 0x88;
/// How long the backend works on a request: long enough for the others to be
/// there at the same time.
const WORK: Duration = Duration::from_millis(300);

/// A backend that serves one stream at a time on each of its connections, and
/// refuses the others.
struct Backend {
    connections: Arc<AtomicUsize>,
    refused: Arc<AtomicUsize>,
}

impl Backend {
    /// Takes `connections` of them at most.
    fn start(address: SocketAddr, connections: usize) -> Self {
        let listener = bind_std_listener(address, "one stream at a time");
        let backend = Self {
            connections: Arc::default(),
            refused: Arc::default(),
        };
        let (accepted, refused) = (backend.connections.clone(), backend.refused.clone());
        thread::spawn(move || {
            for connection in listener.incoming().take(connections) {
                accepted.fetch_add(1, Ordering::SeqCst);
                let refused = refused.clone();
                thread::spawn(move || {
                    // The end of the connection, or of the worker.
                    let _ = connection.and_then(|stream| serve(stream, &refused));
                });
            }
        });
        backend
    }
}

fn serve(mut stream: TcpStream, refused: &AtomicUsize) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(10)))?;
    stream.write_all(&H2Frame::settings(&[(SETTINGS_MAX_CONCURRENT_STREAMS, 1)]).encode())?;
    let (mut received, mut buffer) = (Vec::new(), [0; 4096]);
    let mut has_preface = false;
    let mut open: Option<(u32, Instant)> = None;
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(size) => received.extend_from_slice(&buffer[..size]),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(error) => return Err(error),
        }
        if !has_preface && received.len() >= H2_CLIENT_PREFACE.len() {
            received.drain(..H2_CLIENT_PREFACE.len());
            has_preface = true;
        }
        while has_preface && let Some((kind, flags, id, _)) = advance_one_frame(&mut received) {
            if (kind, flags) == (H2_FRAME_SETTINGS, 0) {
                stream.write_all(&H2Frame::settings_ack().encode())?;
            } else if kind == H2_FRAME_HEADERS && open.is_some() {
                refused.fetch_add(1, Ordering::SeqCst);
                stream.write_all(&H2Frame::rst_stream(id, H2_ERROR_REFUSED_STREAM).encode())?;
            } else if kind == H2_FRAME_HEADERS {
                open = Some((id, Instant::now()));
            }
        }
        if let Some((id, since)) = open
            && since.elapsed() >= WORK
        {
            stream.write_all(&H2Frame::headers(id, vec![STATUS_200], true, true).encode())?;
            open = None;
        }
    }
}

/// Three requests at once for a backend that takes one stream on each
/// connection: each gets its response, on a connection of its own. Sōzu used to
/// send all three on the first one, and to answer 502 for the two that the
/// backend refused.
///
/// TO SEE THIS RED: in `ConnectionH2::handle_settings_frame`
/// (`crates/proto/src/protocol/mux/h2.rs`), drop the call to
/// `relink_excess_streams`.
fn try_requests_past_the_stream_limit_of_a_backend_go_elsewhere() -> State {
    const STREAMS: [u32; 3] = [1, 3, 5];

    let (mut worker, port, _) = setup_h2_listener_only("H2-BACKEND-STREAM-LIMIT");
    let address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        http2: Some(true),
        ..Worker::default_cluster("cluster_0")
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        address,
        None,
    )));
    worker.read_to_last();
    let backend = Backend::start(address, 2 * STREAMS.len());

    let mut tls = raw_h2_connection(([127, 0, 0, 1], port).into());
    h2_handshake(&mut tls);
    let requests: Vec<u8> = STREAMS
        .iter()
        .flat_map(|&id| H2Frame::headers(id, request(GET, "/one"), true, true).encode())
        .collect();
    tls.write_all(&requests).expect("the client must ask");
    tls.flush().expect("the client must ask");
    let has_head = |frames: &[(u8, u8, u32, Vec<u8>)], id: u32| {
        frames
            .iter()
            .any(|(kind, _, stream, _)| (*kind, *stream) == (H2_FRAME_HEADERS, id))
    };
    let frames = frames_until(&mut tls, &|frames| {
        STREAMS.iter().all(|&id| has_head(frames, id))
    });
    let served = STREAMS.map(|id| stream_status_matches(&frames, id, 200));
    let connections = backend.connections.load(Ordering::SeqCst);
    let refused = backend.refused.load(Ordering::SeqCst);
    println!("served: {served:?}, connections: {connections}, refused: {refused}");
    finish(
        worker,
        "three requests for a backend that takes one stream at a time",
        &[
            ("each request got its response", served == [true; 3]),
            ("the backend refused nothing", refused == 0),
            (
                "one connection for each request",
                connections == STREAMS.len(),
            ),
        ],
    )
}

#[test]
fn test_requests_past_the_stream_limit_of_a_backend_go_elsewhere() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2->H2: more requests than the backend takes on one connection",
            try_requests_past_the_stream_limit_of_a_backend_go_elsewhere
        ),
        State::Success
    );
}
