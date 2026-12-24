//! A backend that agrees to an upgrade before it took the whole request.
//!
//! A server may answer its `101` once it has the head of a request, and a client
//! may use the new protocol once its request is sent (RFC 9110 §7.8): the end of the
//! request goes through the tunnel first. Here the backend stops reading behind the
//! head, so that the body fills every socket and the buffer of Sōzu, then agrees, and
//! reads the rest. `Pipe::from_mux` (`crates/lib/src/protocol/pipe.rs`) has to give
//! the tunnel what the mux had parsed and not sent.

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
