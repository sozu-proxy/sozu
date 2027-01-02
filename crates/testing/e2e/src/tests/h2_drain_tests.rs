//! What a soft stop owes to an HTTP/2 client whose connection is not at rest:
//! the SETTINGS that open the connection, a page of Sōzu that a closed window
//! holds back, the end of a request that is answered already, the rest of a
//! frame that is dropped, the rest of a download.
//!
//! The worker announces its stop with GOAWAY(2^31-1), and sends the final
//! GOAWAY, which names the last request it took, once those requests are over
//! (RFC 9113 §6.8). Each test reads its connection to the end.

use std::{
    io::Write,
    net::SocketAddr,
    os::fd::AsRawFd,
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::proto::command::{
    PathRule, RequestHttpFrontend, UpdateHttpsListenerConfig, request::RequestType,
};
use sozu_lib::metrics::names::backend::BYTES_IN;

use super::{
    h1_unsolicited_upgrade_tests::read_to_eof,
    h2_utils::{
        H2_CLIENT_PREFACE, H2_FLAG_END_STREAM, H2_FRAME_GOAWAY, H2_FRAME_SETTINGS, H2Frame,
        contains_goaway, drain_h2_stream_streaming, extract_rst_streams, h2_handshake,
        h2_handshake_with_initial_window, parse_h2_frames, raw_h2_connection, set_socket_buffer,
        setup_h2_listener_only, setup_h2_listener_with, stream_status_matches,
    },
    interim_response_tests::{
        BUDGET, GET, POST, RawFrame, TlsStream, accept, body_of, finish_stopped, frames_until,
        receive, request, send, setup,
    },
    silent_connection_tests::{await_metric, query_metric},
    tests::create_local_address,
};
use crate::{
    mock::chunked_flush_h1_backend::{ChunkedFlushConfig, ChunkedFlushH1Backend, TransferEncoding},
    port_registry::bind_std_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

/// The GOAWAY that announces a soft stop: any request may still come.
const ANNOUNCED: (u32, u32) = (0x7FFF_FFFF, 0);
/// `STREAM_CLOSED` (RFC 9113 §7).
const STREAM_CLOSED: u32 = 5;
/// Several passes of the drain, one every 100 ms.
const SEVERAL_PASSES: Duration = Duration::from_millis(400);
/// A connection that has nothing to wait for ends well before the deadline of
/// a drain (`h2_graceful_shutdown_deadline_seconds`, 5 s).
const AT_ONCE: Duration = Duration::from_secs(3);

fn write(tls: &mut TlsStream, bytes: &[u8]) {
    tls.write_all(bytes).expect("sozu must take these bytes");
    tls.flush().expect("sozu must take these bytes");
}

/// The last stream and the error code of each GOAWAY.
fn goaways(frames: &[RawFrame]) -> Vec<(u32, u32)> {
    let word = |bytes: &[u8]| u32::from_be_bytes(bytes.try_into().expect("four octets"));
    frames
        .iter()
        .filter(|(kind, ..)| *kind == H2_FRAME_GOAWAY)
        .map(|(_, _, _, payload)| (word(&payload[..4]), word(&payload[4..8])))
        .collect()
}

fn is_ended(frames: &[RawFrame], stream: u32) -> bool {
    // HEADERS and DATA have the same flag for the end of the stream.
    frames
        .iter()
        .any(|(kind, flags, id, _)| *kind <= 1 && *id == stream && flags & H2_FLAG_END_STREAM != 0)
}

/// Send `bytes` and wait until the worker has read them.
fn write_and_wait(worker: &mut Worker, tls: &mut TlsStream, bytes: &[u8]) -> bool {
    let before = query_metric(worker, BYTES_IN).unwrap_or(0);
    write(tls, bytes);
    let is_read = |count| count >= before + bytes.len() as u64;
    await_metric(worker, BYTES_IN, BUDGET, is_read).is_some_and(is_read)
}

/// The rest of the connection, with how long it took to end.
fn read_the_end(tls: &mut TlsStream) -> (Vec<RawFrame>, Option<Duration>) {
    let started = Instant::now();
    let (data, ended) = read_to_eof(tls, 2 * BUDGET);
    (parse_h2_frames(&data), ended.then(|| started.elapsed()))
}

/// SETTINGS is the first frame of a server (RFC 9113 §3.4), also of one that
/// stops before it has read the SETTINGS of its client. The GOAWAY came alone,
/// which a client reports as an error of the protocol.
///
/// TO SEE THIS RED: in `ConnectionH2::graceful_goaway`
/// (`crates/proto/src/protocol/mux/h2.rs`), drop the arm that calls
/// `queue_settings`.
fn try_a_drain_greets_a_client_before_it_says_goodbye() -> State {
    let (mut worker, port, _) = setup_h2_listener_only("H2-DRAIN-GREETING");
    worker.read_to_last();
    let mut tls = raw_h2_connection(SocketAddr::from(([127, 0, 0, 1], port)));
    let begun = write_and_wait(&mut worker, &mut tls, H2_CLIENT_PREFACE);

    worker.soft_stop();
    let (frames, ended) = read_the_end(&mut tls);
    println!("the client received {frames:?}, end: {ended:?}");
    drop(tls);
    finish_stopped(
        worker,
        "a drain between the preface of a client and its SETTINGS",
        &[
            ("sozu read the preface", begun),
            (
                "SETTINGS is the first frame",
                frames
                    .first()
                    .is_some_and(|(kind, flags, ..)| (*kind, *flags) == (H2_FRAME_SETTINGS, 0)),
            ),
            ("the final GOAWAY", goaways(&frames) == [(0, 0)]),
            ("the end", ended.is_some_and(|after| after < AT_ONCE)),
        ],
    )
}

#[test]
fn test_a_drain_greets_a_client_before_it_says_goodbye() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2: a soft stop before the SETTINGS of the client",
            try_a_drain_greets_a_client_before_it_says_goodbye
        ),
        State::Success
    );
}

/// The connection is open, and its first request on its way: this client gets its
/// answer. It used to be told at once that no request of it was taken, which is right
/// for a client that had one answered before, and leaves this one without a page.
///
/// TO SEE THIS RED: in `ConnectionH2::awaits_first_stream`
/// (`crates/proto/src/protocol/mux/h2.rs`), answer `false`.
fn try_a_drain_waits_for_the_first_request_of_a_client() -> State {
    let (mut worker, mut backend, front) = setup("H2-DRAIN-FIRST-REQUEST");
    let mut tls = raw_h2_connection(front);
    h2_handshake(&mut tls);

    worker.soft_stop();
    thread::sleep(SEVERAL_PASSES);
    write(
        &mut tls,
        &H2Frame::headers(1, request(GET, "/first"), true, true).encode(),
    );
    let asked = accept(&mut backend, 0) && receive(&mut backend, 0, "/first", BUDGET);
    let answer = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong";
    send(&mut backend, 0, answer);
    let (frames, ended) = read_the_end(&mut tls);
    println!("the client received {frames:?}, end: {ended:?}");
    drop(tls);
    finish_stopped(
        worker,
        "a drain before the first request of a client",
        &[
            ("the backend got the request", asked),
            (
                "the client has the answer",
                body_of(&frames, 1) == "pong" && is_ended(&frames, 1),
            ),
            ("both GOAWAY", goaways(&frames) == [ANNOUNCED, (1, 0)]),
            ("the end", ended.is_some_and(|after| after < AT_ONCE)),
        ],
    )
}

#[test]
fn test_a_drain_waits_for_the_first_request_of_a_client() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H1: a soft stop before the first request of a client",
            try_a_drain_waits_for_the_first_request_of_a_client
        ),
        State::Success
    );
}

/// The backend leaves without an answer, and the window of the client is
/// closed: the body of the 502 waits for a WINDOW_UPDATE. The drain waits for
/// it too. It used to end the connection on the head of the page.
///
/// TO SEE THIS RED: in `Stream::is_quiesced`
/// (`crates/proto/src/protocol/mux/stream.rs`), take a response whose storage is
/// empty for one that is sent.
fn try_a_drain_waits_for_the_window_that_a_page_of_sozu_needs() -> State {
    let (mut worker, mut backend, front) = setup("H2-DRAIN-PAGE");
    let mut tls = raw_h2_connection(front);
    h2_handshake_with_initial_window(&mut tls, 0);
    write(
        &mut tls,
        &H2Frame::headers(1, request(GET, "/page"), true, true).encode(),
    );
    let asked = accept(&mut backend, 0) && receive(&mut backend, 0, "/page", BUDGET);
    backend.close(0);
    let is_head = |frames: &[RawFrame]| stream_status_matches(frames, 1, 502);
    let head = frames_until(&mut tls, &is_head);

    worker.soft_stop();
    let announced = frames_until(&mut tls, &contains_goaway);
    thread::sleep(SEVERAL_PASSES);
    write(&mut tls, &H2Frame::window_update(1, 65_535).encode());
    let (frames, ended) = read_the_end(&mut tls);
    println!("the client received {head:?}, {announced:?}, then {frames:?}, end: {ended:?}");
    drop(tls);
    finish_stopped(
        worker,
        "a drain while a page waits for a window",
        &[
            ("the backend got the request", asked),
            (
                "the head of the page came alone",
                is_head(&head) && body_of(&head, 1).is_empty() && !is_ended(&head, 1),
            ),
            ("the drain is announced", goaways(&announced) == [ANNOUNCED]),
            (
                "the page came whole",
                body_of(&frames, 1).contains("502") && is_ended(&frames, 1),
            ),
            ("the final GOAWAY", goaways(&frames) == [(1, 0)]),
            ("the end", ended.is_some_and(|after| after < AT_ONCE)),
        ],
    )
}

#[test]
fn test_a_drain_waits_for_the_window_that_a_page_of_sozu_needs() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H1: a soft stop while a closed window holds a 502",
            try_a_drain_waits_for_the_window_that_a_page_of_sozu_needs
        ),
        State::Success
    );
}

/// Sōzu answered an upload itself, before its end: no backend serves the
/// cluster. The drain tells the client to keep the rest with
/// RST_STREAM(NO_ERROR), as it does when a backend answered, and ends. It used
/// to wait for that rest until its deadline.
///
/// TO SEE THIS RED: in `ConnectionH2::refuse_the_rest_of_answered_requests`
/// (`crates/proto/src/protocol/mux/h2.rs`), leave the `Unlinked` streams out.
fn try_a_drain_refuses_the_rest_of_a_request_that_sozu_answered() -> State {
    let (mut worker, port, _) = setup_h2_listener_only("H2-DRAIN-REFUSAL");
    worker.read_to_last();
    let mut tls = raw_h2_connection(SocketAddr::from(([127, 0, 0, 1], port)));
    h2_handshake(&mut tls);
    write(
        &mut tls,
        &H2Frame::headers(1, request(POST, "/upload"), true, false).encode(),
    );
    let answer = frames_until(&mut tls, &|frames| is_ended(frames, 1));

    worker.soft_stop();
    let (frames, ended) = read_the_end(&mut tls);
    println!("the client received {answer:?}, then {frames:?}, end: {ended:?}");
    drop(tls);
    finish_stopped(
        worker,
        "a drain behind the answer of sozu to an unfinished upload",
        &[
            (
                "the client got the page",
                stream_status_matches(&answer, 1, 503) && is_ended(&answer, 1),
            ),
            (
                "the upload ends without error",
                extract_rst_streams(&frames) == [(1, 0)],
            ),
            ("both GOAWAY", goaways(&frames) == [ANNOUNCED, (1, 0)]),
            ("the end", ended.is_some_and(|after| after < AT_ONCE)),
        ],
    )
}

#[test]
fn test_a_drain_refuses_the_rest_of_a_request_that_sozu_answered() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2: a soft stop behind the 503 of an unfinished upload",
            try_a_drain_refuses_the_rest_of_a_request_that_sozu_answered
        ),
        State::Success
    );
}

/// The client is in the middle of a frame that Sōzu drops, DATA behind the end
/// of its request, when the soft stop comes. The final GOAWAY is sent between
/// two frames, so the drain waits for the rest. It used to close the
/// connection there, without that GOAWAY.
///
/// TO SEE THIS RED: in `Mux::shutting_down_inner`
/// (`crates/proto/src/protocol/mux/mod.rs`), drop
/// `!self.frontend.is_discarding()`.
fn try_a_drain_waits_for_the_rest_of_a_frame_that_is_dropped() -> State {
    let (mut worker, mut backend, front) = setup("H2-DRAIN-DROPPED-FRAME");
    let mut tls = raw_h2_connection(front);
    h2_handshake(&mut tls);
    write(
        &mut tls,
        &H2Frame::headers(1, request(GET, "/over"), true, true).encode(),
    );
    let asked = accept(&mut backend, 0) && receive(&mut backend, 0, "/over", BUDGET);
    let late = H2Frame::data(1, vec![b'd'; 100], false).encode();
    let (first, rest) = late.split_at(late.len() / 2);
    let halfway = write_and_wait(&mut worker, &mut tls, first);

    worker.soft_stop();
    let announced = frames_until(&mut tls, &contains_goaway);
    thread::sleep(SEVERAL_PASSES);
    write(&mut tls, rest);
    let (frames, ended) = read_the_end(&mut tls);
    println!("the client received {announced:?}, then {frames:?}, end: {ended:?}");
    drop(tls);
    let all = [announced, frames].concat();
    finish_stopped(
        worker,
        "a drain in the middle of a frame that is dropped",
        &[
            ("the backend got the request", asked),
            ("sozu read half of the frame", halfway),
            (
                "the stream is refused",
                extract_rst_streams(&all) == [(1, STREAM_CLOSED)],
            ),
            ("both GOAWAY", goaways(&all) == [ANNOUNCED, (1, 0)]),
            ("the end", ended.is_some_and(|after| after < AT_ONCE)),
        ],
    )
}

#[test]
fn test_a_drain_waits_for_the_rest_of_a_frame_that_is_dropped() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2: a soft stop in the middle of a frame that is dropped",
            try_a_drain_waits_for_the_rest_of_a_frame_that_is_dropped
        ),
        State::Success
    );
}

/// A client downloads while its worker stops, beside others whose backend
/// never answers. On each turn of its event loop the worker asks every session
/// how far it is (`Mux::shutting_down`), and for an HTTP/2 client it writes
/// there too: it takes the room that this client has just made in its socket,
/// before the pass that this room brings. Nothing woke the backend behind that
/// write, so the download stood still, and the deadline of the drain cut it.
///
/// Which of the two comes first is a race. The other clients, which the worker
/// asks before this one, give the first more time, and small sockets run the
/// race more often: without the fix, the download was cut in six runs of six.
///
/// TO SEE THIS RED: in `Mux::ready_inner`
/// (`crates/proto/src/protocol/mux/mod.rs`), drop the first call of
/// `Mux::resume_backends`.
fn try_a_download_goes_on_while_its_worker_stops() -> State {
    const BODY: usize = 8 * 1024 * 1024;
    const OTHERS: usize = 20;
    const SOCKET_BUFFER: libc::c_int = 64 * 1024;

    let (mut worker, port, front_address) =
        setup_h2_listener_with("H2-DRAIN-DOWNLOAD", |listener| {
            set_socket_buffer(listener, libc::SO_SNDBUF, SOCKET_BUFFER);
        });
    let front = SocketAddr::from(([127, 0, 0, 1], port));
    let [large, mute] = [(); 2].map(|()| create_local_address());
    // A loaded machine may need more than the 5 s of a drain.
    worker.send_proxy_request_type(RequestType::UpdateHttpsListener(
        UpdateHttpsListenerConfig {
            address: front_address,
            h2_graceful_shutdown_deadline_seconds: Some(60),
            ..Default::default()
        },
    ));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster("mute")));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        path: PathRule::prefix("/mute".to_owned()),
        ..Worker::default_http_frontend("mute", front)
    }));
    for (cluster, address) in [("cluster_0", large), ("mute", mute)] {
        worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
            cluster, cluster, address, None,
        )));
    }
    worker.read_to_last();
    let backend = ChunkedFlushH1Backend::start(
        large,
        ChunkedFlushConfig {
            body_size: BODY,
            chunk_size: 64 * 1024,
            inter_chunk_delay: Duration::ZERO,
            transfer_encoding: TransferEncoding::ContentLength,
            tcp_nodelay: false,
            truncate_at_byte: None,
            body: None,
            extra_response_headers: Vec::new(),
            content_type: None,
        },
    );
    // The kernel accepts the connections of the worker, and nobody reads them.
    let _mute = bind_std_listener(mute, "a backend that never answers");
    let ask = [
        H2_CLIENT_PREFACE,
        &H2Frame::settings(&[]).encode(),
        &H2Frame::headers(1, request(GET, "/mute"), true, true).encode(),
    ]
    .concat();
    let others = [(); OTHERS].map(|()| {
        let mut other = raw_h2_connection(front);
        write(&mut other, &ask);
        other
    });

    let mut tls = raw_h2_connection(front);
    set_socket_buffer(tls.sock.as_raw_fd(), libc::SO_RCVBUF, SOCKET_BUFFER);
    h2_handshake_with_initial_window(&mut tls, 0);
    let get = H2Frame::headers(1, request(GET, "/large"), true, true);
    write(&mut tls, &get.encode());
    let head = frames_until(&mut tls, &|frames| stream_status_matches(frames, 1, 200));

    worker.soft_stop();
    let announced = frames_until(&mut tls, &contains_goaway);
    // Room for the whole body: only the socket holds it back.
    for stream in [0, 1] {
        let window = H2Frame::window_update(stream, BODY as u32);
        write(&mut tls, &window.encode());
    }
    let download = drain_h2_stream_streaming(&mut tls, 1, 4 * BUDGET, u32::MAX);
    println!(
        "the client got {} octets of {BODY}, end: {}, in {:?}",
        download.body_bytes, download.end_stream_seen, download.elapsed
    );
    drop((tls, others, backend));
    finish_stopped(
        worker,
        "a download while its worker stops",
        &[
            (
                "the head came alone",
                stream_status_matches(&head, 1, 200) && body_of(&head, 1).is_empty(),
            ),
            ("the drain is announced", goaways(&announced) == [ANNOUNCED]),
            ("the whole body", download.body_bytes == BODY),
            ("its end", download.end_stream_seen),
        ],
    )
}

#[test]
fn test_a_download_goes_on_while_its_worker_stops() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H1: a soft stop during a download",
            try_a_download_goes_on_while_its_worker_stops
        ),
        State::Success
    );
}
