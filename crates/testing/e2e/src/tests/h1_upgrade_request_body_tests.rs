//! A backend that agrees to an upgrade before it took the whole request.
//!
//! A server may answer its `101` once it has the head of a request, and a client
//! may use the new protocol once its request is sent (RFC 9110 §7.8): the end of the
//! request goes through the tunnel first.
//!
//! - The backend stops reading behind the head, so that the body fills every socket and
//!   the buffer of Sōzu, then agrees, and reads the rest. `Pipe::from_mux`
//!   (`crates/proto/src/protocol/pipe.rs`) has to give the tunnel what the mux had parsed
//!   and not sent.
//! - The client pauses in a chunked body, and the backend agrees meanwhile. `kawa` must
//!   not have written more of the body than what came: the tunnel forwards the rest as
//!   it is.
//!
//! A backend may also stay in HTTP/1.1, and some then read the body of the request as
//! another request, which Sōzu never routed nor checked. It tells them that the connection
//! closes behind such a request (`HttpContext::record_upgrade_request`,
//! `crates/proto/src/protocol/kawa_h1/editor.rs`), and sends nothing more there.

use std::{
    io::{Read, Write},
    net::TcpStream,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use super::{
    h1_unsolicited_upgrade_tests::{
        ARRIVAL, Front, Route, WEBSOCKET_101, accept_within, backend_stream, connect_client,
        read_until, spawn_worker, text,
    },
    tests::create_local_address,
};
use crate::mock::sync_backend::Backend as SyncBackend;

/// More than what the sockets between Sōzu and a backend that does not read hold.
const BODY: u32 = 16 << 20;

/// How long nothing must move before every socket is said to be full.
const STILL: Duration = Duration::from_millis(200);

const CLIENT_SPEAKS: &[u8] = b"the client speaks the new protocol";
const BACKEND_SPEAKS: &str = "the backend speaks the new protocol";

/// Read `stream` into `got` until `is_over`, its end, or nothing more comes.
fn read_on(stream: &mut TcpStream, got: &mut Vec<u8>, is_over: impl Fn(&[u8]) -> bool) {
    let mut piece = vec![0; 1 << 16];
    let mut last = Instant::now();
    while !is_over(got) && last.elapsed() < ARRIVAL {
        match stream.read(&mut piece) {
            Ok(0) => break,
            Ok(size) => {
                got.extend_from_slice(&piece[..size]);
                last = Instant::now();
            }
            // Its read timeout, which paces this loop.
            Err(_) => {}
        }
    }
}

/// A client uploads a body behind an upgrade request, and speaks the new protocol
/// right behind it. The backend must get each byte once and in order.
fn upload_behind_an_upgrade(label: &str, front: Front, is_chunked: bool) {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let route = Route {
        cluster: "app",
        hostname: "localhost",
        path: "/",
        back: back_address,
        request_edits: &[],
    };
    let mut worker = spawn_worker(label, front, front_address, &[route]);
    let mut backend = SyncBackend::new(label, back_address, WEBSOCKET_101);
    backend.connect();

    let body: Vec<u8> = (0..BODY / 4).flat_map(u32::to_be_bytes).collect();
    let (framing, body) = match is_chunked {
        true => (
            "Transfer-Encoding: chunked".to_owned(),
            [format!("{BODY:x}\r\n").as_bytes(), &body, b"\r\n0\r\n\r\n"].concat(),
        ),
        false => (format!("Content-Length: {BODY}"), body),
    };
    let head = format!(
        "POST /upload HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\n{framing}\r\n\r\n"
    );
    let upload = Arc::new([&body, CLIENT_SPEAKS].concat());
    let uploaded = Arc::new(AtomicUsize::new(0));
    let client = thread::spawn({
        let (upload, uploaded) = (Arc::clone(&upload), Arc::clone(&uploaded));
        move || {
            let mut client = connect_client(front, front_address);
            client.write_all(head.as_bytes()).expect("send the head");
            for piece in upload.chunks(1 << 16) {
                if client.write_all(piece).is_err() {
                    break;
                }
                uploaded.fetch_add(piece.len(), Ordering::Relaxed);
            }
            read_until(&mut client, ARRIVAL, |got| got.contains(BACKEND_SPEAKS))
        }
    });

    let mut got = Vec::new();
    if accept_within(&mut backend, 0, ARRIVAL) {
        let stream = backend_stream(&mut backend, 0);
        let end = |got: &[u8]| got.windows(4).position(|end| end == b"\r\n\r\n");
        read_on(stream, &mut got, |got| end(got).is_some());
        got.drain(..end(&got).expect("the head of the request") + 4);

        // A client whose connection closed uploads nothing more: it ends.
        let mut before = 0;
        while !client.is_finished() && (before == 0 || uploaded.load(Ordering::Relaxed) > before) {
            before = uploaded.load(Ordering::Relaxed);
            thread::sleep(STILL);
        }
        let answer = format!("{WEBSOCKET_101}{BACKEND_SPEAKS}");
        stream
            .write_all(answer.as_bytes())
            .expect("the backend agrees");
        read_on(stream, &mut got, |got| got.len() >= upload.len());
    }

    let client = client.join().expect("the client ends");
    backend.disconnect();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let same = got.iter().zip(upload.iter()).take_while(|(a, b)| a == b);
    assert_eq!(
        (same.count(), got.len()),
        (upload.len(), upload.len()),
        "{label}: the bytes that came in order, and all that came"
    );
    assert!(
        client.starts_with("HTTP/1.1 101 ") && client.ends_with(BACKEND_SPEAKS),
        "{label}: {}",
        text(client.as_bytes())
    );
    assert!(stopped, "{label}: the worker stops");
}

#[test]
fn test_upgrade_agreed_before_the_end_of_the_request_body() {
    upload_behind_an_upgrade("UPGRADE-BODY-LENGTH", Front::Http, false);
    upload_behind_an_upgrade("UPGRADE-BODY-CHUNKED", Front::Http, true);
}

#[test]
fn test_upgrade_agreed_before_the_end_of_the_request_body_over_tls() {
    upload_behind_an_upgrade("UPGRADE-BODY-LENGTH-TLS", Front::Https, false);
    upload_behind_an_upgrade("UPGRADE-BODY-CHUNKED-TLS", Front::Https, true);
}

/// A client sends a chunk behind an upgrade request, and waits for the `101` before it
/// sends the others. The backend must get the body as the client wrote it, wherever the
/// client paused: an empty line too many between two chunks, and it reads no further.
///
/// TO SEE THIS RED: in `h1::parse` (`crates/kawa/src/protocol/h1/parser/mod.rs`), write
/// the line end of a chunk once its data is complete, and read it with the header of the
/// next chunk.
#[test]
fn test_upgrade_agreed_between_two_chunks_of_the_request_body() {
    const LABEL: &str = "UPGRADE-BETWEEN-CHUNKS";
    const BODY: &str = "5\r\nhello\r\n3\r\nabc\r\n0\r\n\r\n";

    let front_address = create_local_address();
    let back_address = create_local_address();
    let route = Route {
        cluster: "app",
        hostname: "localhost",
        path: "/",
        back: back_address,
        request_edits: &[],
    };
    let mut worker = spawn_worker(LABEL, Front::Http, front_address, &[route]);
    let mut backend = SyncBackend::new(LABEL, back_address, WEBSOCKET_101);
    backend.connect();

    let sent = [BODY.as_bytes(), CLIENT_SPEAKS].concat();
    let mut received = Vec::new();
    // In the first chunk, before its line end, in it, behind it, and in the next header.
    for (id, paused) in [6, 8, 9, 10, 11].into_iter().enumerate() {
        let mut client = connect_client(Front::Http, front_address);
        let head = "POST /upload HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n\
                    Connection: Upgrade\r\nTransfer-Encoding: chunked\r\n\r\n";
        let first = [head.as_bytes(), &sent[..paused]].concat();
        client.write_all(&first).expect("send a part of the body");

        assert!(accept_within(&mut backend, id, ARRIVAL), "{LABEL}: {id}");
        let stream = backend_stream(&mut backend, id);
        let mut got = Vec::new();
        let is_first = |line: &[u8]| line == &sent[..paused.min(8)];
        read_on(stream, &mut got, |got| {
            got.windows(paused.min(8)).any(is_first)
        });
        let answer = format!("{WEBSOCKET_101}{BACKEND_SPEAKS}");
        stream
            .write_all(answer.as_bytes())
            .expect("the backend agrees");
        let agreed = read_until(&mut client, ARRIVAL, |got| got.contains(BACKEND_SPEAKS));

        client.write_all(&sent[paused..]).expect("send the rest");
        read_on(stream, &mut got, |got| got.ends_with(CLIENT_SPEAKS));
        let body = text(&got)
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_owned());
        received.push((paused, agreed.starts_with("HTTP/1.1 101 "), body));
    }

    backend.disconnect();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    for (paused, agreed, body) in received {
        assert!(
            agreed,
            "{LABEL}: no 101 for a client that paused at {paused}"
        );
        assert_eq!(body, Some(text(&sent)), "{LABEL}: paused at {paused}");
    }
    assert!(stopped, "{LABEL}: the worker stops");
}

/// A client hides a request in the body of an upgrade request, and the backend answers in
/// HTTP/1.1 without closing. The request must say `close`, and the next one of the client
/// must come on another backend connection, while the client keeps its own.
///
/// Without `Upgrade`, or without its option in `Connection`, the backend connection is kept,
/// and `Proxy-Connection`, which some servers read as `Connection`, does not get through.
///
/// TO SEE THIS RED: in `HttpContext::record_upgrade_request`, skip the merge of the close,
/// or forward `Proxy-Connection`. Drop `upgrade_closes_backend` from
/// `ConnectionH1::end_stream` (`crates/proto/src/protocol/mux/h1.rs`), and the next request
/// comes behind the first one.
#[test]
fn test_a_refused_upgrade_with_a_body_closes_the_backend_connection() {
    const LABEL: &str = "UPGRADE-REFUSED";
    const HIDDEN: &str = "GET /hidden HTTP/1.1\r\nHost: localhost\r\n\r\n";
    const ANSWER: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

    let front_address = create_local_address();
    let back_address = create_local_address();
    let route = Route {
        cluster: "app",
        hostname: "localhost",
        path: "/",
        back: back_address,
        request_edits: &[],
    };
    let mut worker = spawn_worker(LABEL, Front::Http, front_address, &[route]);
    let mut backend = SyncBackend::new(LABEL, back_address, ANSWER);
    backend.connect();

    let size = HIDDEN.len();
    let by_length = format!("Content-Length: {size}\r\n\r\n{HIDDEN}");
    let by_chunks = format!("Transfer-Encoding: chunked\r\n\r\n{size:x}\r\n{HIDDEN}\r\n0\r\n\r\n");
    let mut seen = Vec::new();
    let mut accepted = 0;
    // The fields of the request, its framing and body, the options that the backend reads.
    for (fields, body, expected) in [
        (
            "Upgrade: a\r\nConnection: Upgrade",
            &by_length,
            "Upgrade, close",
        ),
        (
            "Upgrade: a\r\nConnection: Upgrade",
            &by_chunks,
            "Upgrade, close",
        ),
        ("Connection: Upgrade", &by_length, "Upgrade"),
        ("Upgrade: a\r\nProxy-Connection: Upgrade", &by_length, ""),
    ] {
        let mut client = connect_client(Front::Http, front_address);
        let first = format!("POST /first HTTP/1.1\r\nHost: localhost\r\n{fields}\r\n{body}");
        client.write_all(first.as_bytes()).expect("send the first");
        assert!(accept_within(&mut backend, accepted, ARRIVAL), "{fields}");
        let stream = backend_stream(&mut backend, accepted);
        let got = read_until(stream, ARRIVAL, |got| got.ends_with(body.as_str()));
        accepted += 1;
        stream.write_all(ANSWER.as_bytes()).expect("answer it");
        let answered = read_until(&mut client, ARRIVAL, |got| got.ends_with("ok"));

        client
            .write_all(b"GET /second HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("send the second");
        let is_head = |got: &str| got.contains("\r\n\r\n");
        let mut next = read_until(stream, ARRIVAL, is_head);
        let is_kept = !next.is_empty();
        if !is_kept && accept_within(&mut backend, accepted, ARRIVAL) {
            next = read_until(backend_stream(&mut backend, accepted), ARRIVAL, is_head);
            accepted += 1;
        }
        let options: Vec<_> = got
            .lines()
            .filter_map(|line| line.split_once(": "))
            .filter(|(name, _)| name.to_ascii_lowercase().ends_with("connection"))
            .map(|(_, options)| options.to_owned())
            .collect();
        seen.push((
            first,
            expected,
            options.join(" | "),
            answered,
            is_kept,
            next,
        ));
    }

    backend.disconnect();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    for (first, expected, options, answered, is_kept, next) in seen {
        assert_eq!(options, expected, "what the backend reads of {first:?}");
        assert!(
            answered.starts_with("HTTP/1.1 200 ") && !answered.contains("close"),
            "the answer to {first:?}: {answered:?}"
        );
        assert_eq!(is_kept, !expected.contains("close"), "behind {first:?}");
        assert!(
            next.starts_with("GET /second "),
            "behind {first:?}: {next:?}"
        );
    }
    assert!(stopped, "{LABEL}: the worker stops");
}
