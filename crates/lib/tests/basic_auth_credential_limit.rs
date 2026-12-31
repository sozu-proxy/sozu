//! `basic_auth_max_credential_bytes` is the size of the largest `username:password` that a
//! worker takes from an `Authorization` header.
//!
//! A worker sets it once, for its whole process: nothing else may run in this one.

use std::os::{fd::IntoRawFd, unix::net::UnixStream};

use base64::{Engine, engine::general_purpose::STANDARD};
use sozu_command_lib::{
    channel::Channel,
    proto::command::{InitialState, ServerConfig},
    scm_socket::{Listeners, ScmSocket},
};
use sozu_lib::{protocol::mux::auth::decode_basic_credentials, server::Server};

/// Whether a worker takes a `username:password` of `size` bytes.
fn is_taken(size: usize) -> bool {
    let credentials = format!("{:p<size$}", "admin:");
    let header = format!("Basic {}", STANDARD.encode(credentials));
    decode_basic_credentials(header.as_bytes()).is_some()
}

/// TO SEE THIS RED: drop the call to `set_max_decoded_credential_bytes` from
/// `Server::try_new_from_config` (`crates/proto/src/server.rs`).
#[test]
fn the_largest_credentials_are_those_of_the_configuration() {
    assert_eq!([41, 4096, 4097].map(is_taken), [true, true, false]);

    let config = ServerConfig {
        basic_auth_max_credential_bytes: Some(40),
        ..Default::default()
    };
    let (main_scm, worker_scm) = UnixStream::pair().expect("a pair of sockets");
    let [main_scm, worker_scm] = [main_scm, worker_scm]
        .map(|socket| ScmSocket::new(socket.into_raw_fd()).expect("an SCM socket"));
    main_scm
        .send_listeners(&Listeners::default())
        .expect("the worker must be given its listeners");
    let (_main_channel, worker_channel) =
        Channel::generate(1_000_000, 1_000_000).expect("a command channel");
    let _worker = Server::try_new_from_config(
        worker_channel,
        worker_scm,
        config,
        InitialState::default(),
        false,
    )
    .expect("the worker must start");
    assert_eq!([40, 41].map(is_taken), [true, false]);
}
