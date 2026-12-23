//! What the `magnetar` client puts on the wire, checked against a fake broker.
//!
//! The connector's real end-to-end coverage needs an Apache Pulsar broker, which
//! `crates/testing/e2e/src/tests/real_services_tcp/pulsar.rs` drives in a container behind the
//! `service-pulsar` feature. That leaves the part of the port most worth
//! guarding — that the `[pulsar] token` still reaches the broker as Pulsar token
//! auth — untested wherever Docker is absent.
//!
//! These tests need no broker. They accept one TCP connection, read the first
//! frame the client sends, and decode it: the client's `CONNECT` is produced
//! before any server reply, so a listener that answers nothing is enough. The
//! connection attempt then fails, which is expected and ignored.
//!
//! Pulsar frames a command as `[total_size u32][cmd_size u32][BaseCommand]`,
//! big-endian, with `total_size == 4 + cmd_size`.

use std::time::Duration;

use magnetar::{PulsarClient, proto::TokenAuth, proto::pb};
use prost::Message;
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
};

/// Read one Pulsar frame and decode its `BaseCommand`.
async fn read_base_command(stream: &mut TcpStream) -> pb::BaseCommand {
    let total_size = stream
        .read_u32()
        .await
        .expect("the client to send a frame length");
    let cmd_size = stream
        .read_u32()
        .await
        .expect("the client to send a command length");

    assert_eq!(
        total_size as usize,
        4 + cmd_size as usize,
        "Pulsar's total_size counts the cmd_size field plus the command"
    );

    let mut command = vec![0u8; cmd_size as usize];
    stream
        .read_exact(&mut command)
        .await
        .expect("the client to send a whole BaseCommand");

    pb::BaseCommand::decode(command.as_slice()).expect("the first frame to be a BaseCommand")
}

/// Accept one connection on `listener` and return the first command sent on it.
async fn first_command(listener: TcpListener) -> pb::BaseCommand {
    let (mut stream, _) = listener.accept().await.expect("the client to connect");
    read_base_command(&mut stream).await
}

/// Point a client at `port` and let it fail; we only want its first frame.
async fn provoke_connect(port: u16, token: &str) {
    let _ = PulsarClient::builder()
        .service_url(format!("pulsar://127.0.0.1:{port}"))
        .auth(std::sync::Arc::new(TokenAuth::from_string(
            token.to_owned(),
        )))
        // The fake broker never answers, so bound the attempt rather than
        // leaving the test to the default timeout.
        .operation_timeout(Duration::from_secs(2))
        .build()
        .await;
}

// Current-thread: the connector does not enable tokio's `rt-multi-thread`,
// and this test needs no parallelism — the accept task and the client
// interleave at their await points.
#[tokio::test]
async fn the_configured_token_reaches_the_broker_as_pulsar_token_auth() {
    const TOKEN: &str = "a-biscuit-standing-in-for-the-real-one";

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("to bind a fake broker");
    let port = listener.local_addr().expect("the bound address").port();

    let broker = tokio::spawn(first_command(listener));
    provoke_connect(port, TOKEN).await;

    let command = tokio::time::timeout(Duration::from_secs(10), broker)
        .await
        .expect("the fake broker not to hang")
        .expect("the fake broker task to finish");

    assert_eq!(
        command.r#type,
        pb::base_command::Type::Connect as i32,
        "a client's first frame is CONNECT"
    );

    let connect = command.connect.expect("CONNECT to carry its payload");

    assert_eq!(
        connect.auth_method_name.as_deref(),
        Some("token"),
        "the `[pulsar] token` setting must be sent as Pulsar token auth"
    );
    assert_eq!(
        connect.auth_data.as_deref(),
        Some(TOKEN.as_bytes()),
        "the token must reach the broker verbatim"
    );
}

// Current-thread: the connector does not enable tokio's `rt-multi-thread`,
// and this test needs no parallelism — the accept task and the client
// interleave at their await points.
#[tokio::test]
async fn an_empty_token_is_still_sent_as_token_auth_rather_than_omitted() {
    // The configuration makes `token` mandatory but cannot stop it being empty.
    // An empty value must not silently downgrade the connection to no auth: the
    // broker has to see token auth and reject it itself.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("to bind a fake broker");
    let port = listener.local_addr().expect("the bound address").port();

    let broker = tokio::spawn(first_command(listener));
    provoke_connect(port, "").await;

    let command = tokio::time::timeout(Duration::from_secs(10), broker)
        .await
        .expect("the fake broker not to hang")
        .expect("the fake broker task to finish");

    let connect = command.connect.expect("CONNECT to carry its payload");

    assert_eq!(connect.auth_method_name.as_deref(), Some("token"));
    assert_eq!(connect.auth_data.as_deref(), Some(b"".as_slice()));
}
