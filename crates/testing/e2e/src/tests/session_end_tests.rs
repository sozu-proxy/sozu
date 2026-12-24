//! How an HTTP session ends when its client has said its last word: a client
//! that half-closed waits for one answer more.

use std::{io::Write, net::Shutdown, time::Instant};

use sozu_command_lib::proto::command::{Cluster, UpdateHttpsListenerConfig, request::RequestType};

use super::{
    h1_unsolicited_upgrade_tests::read_to_eof,
    h2_utils::{
        H2Frame, h2_handshake, parse_h2_frames, raw_h2_connection, setup_h2_listener_only,
        stream_status_matches,
    },
    interim_response_tests::{BUDGET, GET, finish, request},
    tests::create_local_address,
};
use crate::{
    mock::raw_h2_response_backend::RawH2ResponseBackend,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

/// The client asks, then ends its stream, and its backend never answers. The
/// 504 that `back_timeout` brings is the last thing it can get: the connection
/// ends behind it. It used to stay for one `front_timeout`, 60 s here, since no
/// socket had anything to say any more.
///
/// The backend speaks HTTP/2: the connection of an HTTP/1.1 one ends with the
/// request, and that event closed the session.
///
/// TO SEE THIS RED: in `Mux::needs_ready_pass`
/// (`crates/lib/src/protocol/mux/mod.rs`), drop the clause on
/// `frontend_exchange_in_flight`.
fn try_a_504_ends_the_connection_of_a_half_closed_client() -> State {
    let (mut worker, port, front_address) = setup_h2_listener_only("HALF-CLOSED-504");
    let back = create_local_address();
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        http2: Some(true),
        ..Worker::default_cluster("cluster_0")
    }));
    worker.send_proxy_request_type(RequestType::UpdateHttpsListener(
        UpdateHttpsListenerConfig {
            address: front_address,
            back_timeout: Some(1),
            ..Default::default()
        },
    ));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back,
        None,
    )));
    worker.read_to_last();
    let backend = RawH2ResponseBackend::new(back);
    backend.set_no_head(true);
    backend.set_hold(4 * BUDGET);

    let mut tls = raw_h2_connection(([127, 0, 0, 1], port).into());
    h2_handshake(&mut tls);
    let get = H2Frame::headers(1, request(GET, "/mute"), true, true);
    tls.write_all(&get.encode()).expect("the client must ask");
    tls.flush().expect("the client must ask");
    let asked_at = Instant::now();
    tls.sock
        .shutdown(Shutdown::Write)
        .expect("the client must be able to half-close");
    let (data, ended) = read_to_eof(&mut tls, 2 * BUDGET);
    let kept_for = asked_at.elapsed();
    let frames = parse_h2_frames(&data);
    println!("the client received {frames:?}, ended: {ended} after {kept_for:?}");
    finish(
        worker,
        "the last answer to a half-closed client",
        &[
            ("the backend was asked", backend.connections_received() == 1),
            ("the answer", stream_status_matches(&frames, 1, 504)),
            ("the end", ended && kept_for < BUDGET),
        ],
    )
}

#[test]
fn test_a_504_ends_the_connection_of_a_half_closed_client() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H2: a client that half-closed, and a backend that never answers",
            try_a_504_ends_the_connection_of_a_half_closed_client
        ),
        State::Success
    );
}
