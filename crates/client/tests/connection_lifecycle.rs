//! When a connection to Sōzu is opened, kept and thrown away.
//!
//! `transport_deadline.rs` covers the requests that are interrupted. Here the
//! requests end, and the tests look at what becomes of their connection.

use std::{
    fs,
    future::{Future, poll_fn},
    io::{ErrorKind, Read, Write},
    os::unix::net::{UnixListener, UnixStream as StdUnixStream},
    path::{Path, PathBuf},
    pin::pin,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use bb8::Pool;
use mio::net::UnixStream;
use sozu_client::{
    Client, Error, Sender,
    channel::{ConnectionManager, ConnectionProperties},
    socket,
};
use sozu_command_lib::{
    channel::{Channel, ChannelError},
    proto::command::{
        Request, Response, ResponseStatus, Status, WorkerRequest, request::RequestType,
    },
};
use tempfile::TempDir;

const BUFFER_SIZE: u64 = 16_384;
const MAX_BUFFER_SIZE: u64 = 163_840;
/// Bounds a test that would hang. No test needs it to pass.
const PATIENCE: Duration = Duration::from_secs(5);

fn properties(path: &Path) -> ConnectionProperties {
    ConnectionProperties {
        socket: path.to_owned(),
        buffer_size: BUFFER_SIZE,
        max_buffer_size: MAX_BUFFER_SIZE,
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .expect("test runtime must build")
}

fn status() -> RequestType {
    RequestType::Status(Status {})
}

fn response(status: i32, message: &str) -> Response {
    Response {
        status,
        message: message.to_owned(),
        ..Response::default()
    }
}

fn ok(message: &str) -> Response {
    response(ResponseStatus::Ok as i32, message)
}

fn failure(message: &str) -> Response {
    response(ResponseStatus::Failure as i32, message)
}

fn processing() -> Response {
    response(ResponseStatus::Processing as i32, "")
}

/// Wait for `event` and let the runtime work meanwhile.
async fn seen(event: mpsc::Receiver<()>) {
    tokio::task::spawn_blocking(move || event.recv_timeout(PATIENCE))
        .await
        .expect("observer must run")
        .expect("server must get that far");
}

/// Let the server go on, and stop the runtime, which has one thread, until `done`.
/// So the client finds at once all that the server did in between.
fn stop_the_client_until(go: mpsc::Sender<()>, done: mpsc::Receiver<()>) {
    go.send(()).expect("server must wait for the test");
    done.recv_timeout(PATIENCE)
        .expect("server must do its part");
}

/// Run `serve` as Sōzu, on a socket in a directory of its own.
fn sozu(serve: impl FnOnce(UnixListener) + Send + 'static) -> (TempDir, PathBuf, JoinHandle<()>) {
    let directory = tempfile::tempdir().expect("temporary directory must be created");
    let path = directory.path().join("sozu.sock");
    let listener = UnixListener::bind(&path).expect("server socket must bind");
    listener
        .set_nonblocking(true)
        .expect("listener must become non-blocking");
    let server = thread::spawn(move || serve(listener));
    (directory, path, server)
}

fn accept(listener: &UnixListener) -> StdUnixStream {
    let deadline = Instant::now() + PATIENCE;
    loop {
        match listener.accept() {
            Ok((stream, _)) => return stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("client must open a connection: {error}"),
        }
    }
}

fn channel(stream: StdUnixStream) -> Channel<Response, Request> {
    stream
        .set_nonblocking(true)
        .expect("accepted socket must become non-blocking");
    let mut channel = Channel::new(UnixStream::from_std(stream), BUFFER_SIZE, MAX_BUFFER_SIZE);
    channel
        .blocking()
        .expect("server channel must become blocking");
    channel
}

/// Read one request, then write `responses` at once: the client may leave after the
/// first one, and a later write would then fail.
fn answer(channel: &mut Channel<Response, Request>, responses: &[Response]) -> RequestType {
    let request = channel
        .read_message_blocking_timeout(Some(PATIENCE))
        .expect("client request must decode");
    let frames: Vec<u8> = responses.iter().flat_map(frame).collect();
    channel
        .sock
        .write_all(&frames)
        .expect("responses must be sent");
    request.request_type.expect("a request must have a type")
}

/// The frame of `response`, as the channel of Sōzu writes it.
fn frame(response: &Response) -> Vec<u8> {
    let (stream, _peer) = StdUnixStream::pair().expect("socket pair must open");
    let mut channel = Channel::<Response, Request>::new(
        UnixStream::from_std(stream),
        BUFFER_SIZE,
        MAX_BUFFER_SIZE,
    );
    channel
        .write_delimited_message(response)
        .expect("response must be framed");
    channel.back_buf.data().to_owned()
}

/// A connection serves the request that follows a refusal, and the server sees
/// both on the same one: it accepts no other.
#[test]
fn test_a_failure_leaves_the_connection_in_service() {
    let (_directory, path, server) = sozu(|listener| {
        let mut channel = channel(accept(&listener));
        answer(&mut channel, &[processing(), failure("refused")]);
        answer(&mut channel, &[ok("accepted")]);
    });

    runtime().block_on(async {
        let client = Client::try_new(properties(&path))
            .await
            .expect("client must be created");
        let error = client.send(status()).await.expect_err("first is refused");
        assert!(matches!(error, Error::Failure(..)), "got {error:?}");
        let response = client.send(status()).await.expect("second is accepted");
        assert_eq!(response.message, "accepted");
    });
    server.join().expect("server must exit cleanly");
}

#[cfg(feature = "unpooled")]
#[test]
fn test_unpooled_client_keeps_its_connection_after_each_answer() {
    let (_directory, path, server) = sozu(|listener| {
        let mut channel = channel(accept(&listener));
        answer(&mut channel, &[ok("first")]);
        answer(&mut channel, &[processing(), failure("refused")]);
        answer(&mut channel, &[ok("third")]);
    });

    runtime().block_on(async {
        let client = sozu_client::unpooled::Client::connect(properties(&path))
            .await
            .expect("unpooled client must connect");
        let first = client.send(status()).await.expect("first is accepted");
        assert_eq!(first.message, "first");
        let error = client.send(status()).await.expect_err("second is refused");
        assert!(
            matches!(error, sozu_client::unpooled::Error::Failure(_)),
            "got {error:?}"
        );
        let third = client.send(status()).await.expect("third is accepted");
        assert_eq!(third.message, "third");
    });
    server.join().expect("server must exit cleanly");
}

/// Sōzu answers a stop, then closes: the client finds the answer and the end of
/// the stream together. It gives the answer, and never uses the connection again.
#[test]
fn test_an_answer_is_given_when_sozu_closes_behind_it() {
    let (received_tx, received_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let (_directory, path, server) = sozu(move |listener| {
        let mut first = channel(accept(&listener));
        answer(&mut first, &[]);
        received_tx.send(()).expect("test must see the request");
        go_rx.recv_timeout(PATIENCE).expect("test must let go");
        for response in [processing(), ok("stopping")] {
            first
                .write_message(&response)
                .expect("response must be sent");
        }
        drop(first);
        closed_tx.send(()).expect("test must wait for the close");
        answer(&mut channel(accept(&listener)), &[ok("fresh")]);
    });

    runtime().block_on(async {
        let client = Client::try_new(properties(&path))
            .await
            .expect("client must be created");
        let request = {
            let client = client.clone();
            tokio::spawn(async move { client.send(status()).await })
        };
        seen(received_rx).await;
        stop_the_client_until(go_tx, closed_rx);
        let response = request
            .await
            .expect("request task must finish")
            .expect("the last answer must be given");
        assert_eq!(response.message, "stopping");

        let response = client.send(status()).await.expect("a fresh connection");
        assert_eq!(response.message, "fresh");
    });
    server.join().expect("server must exit cleanly");
}

#[test]
fn test_a_connection_closed_before_its_answer_is_an_error() {
    let (_directory, path, server) = sozu(|listener| {
        answer(&mut channel(accept(&listener)), &[processing()]);
    });

    let error = runtime().block_on(async {
        Client::try_new(properties(&path))
            .await
            .expect("client must be created")
            .send(status())
            .await
            .expect_err("no final answer came")
    });
    server.join().expect("server must exit cleanly");

    assert!(
        matches!(error, Error::Receive(ChannelError::NoByteToRead)),
        "got {error:?}"
    );
    assert!(!error.is_recoverable(), "the outcome is unknown");
}

/// What a status of a later Sōzu means is unknown, so another answer may follow it.
#[test]
fn test_an_unknown_status_ends_the_connection() {
    let (_directory, path, server) = sozu(|listener| {
        let mut first = channel(accept(&listener));
        answer(&mut first, &[response(42, "unknown")]);
        answer(&mut channel(accept(&listener)), &[ok("fresh")]);
    });

    runtime().block_on(async {
        let client = Client::try_new(properties(&path))
            .await
            .expect("client must be created");
        let error = client.send(status()).await.expect_err("42 is no status");
        assert!(
            matches!(error, Error::InvalidStatusCode(42)),
            "got {error:?}"
        );
        let response = client.send(status()).await.expect("a fresh connection");
        assert_eq!(response.message, "fresh");
    });
    server.join().expect("server must exit cleanly");
}

/// Sōzu closes the connection while no request uses it, as it does when it stops.
/// No request is lost for it: the next one goes to a fresh connection.
#[test]
fn test_a_connection_closed_while_idle_is_not_given_out_again() {
    let (go_tx, go_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let (_directory, path, server) = sozu(move |listener| {
        let mut first = channel(accept(&listener));
        answer(&mut first, &[ok("first")]);
        go_rx.recv_timeout(PATIENCE).expect("test must let go");
        drop(first);
        closed_tx.send(()).expect("test must wait for the close");
        answer(&mut channel(accept(&listener)), &[ok("fresh")]);
    });

    runtime().block_on(async {
        let client = Client::try_new(properties(&path))
            .await
            .expect("client must be created");
        let first = client.send(status()).await.expect("first is accepted");
        assert_eq!(first.message, "first");

        stop_the_client_until(go_tx, closed_rx);
        let second = client.send(status()).await.expect("a fresh connection");
        assert_eq!(second.message, "fresh");
    });
    server.join().expect("server must exit cleanly");
}

/// An answer names no request, so one message too many would pass for the answer to
/// the next request, and each answer after it for that of the request after its own.
#[test]
fn test_a_message_that_answers_no_request_is_never_an_answer() {
    let (go_tx, go_rx) = mpsc::channel();
    let (written_tx, written_rx) = mpsc::channel();
    let (_directory, path, server) = sozu(move |listener| {
        // Behind the answer: the client reads both at once.
        let mut first = channel(accept(&listener));
        answer(&mut first, &[ok("first"), ok("not an answer")]);
        // Later, on a connection that waits in the pool.
        let mut second = channel(accept(&listener));
        answer(&mut second, &[ok("second")]);
        go_rx.recv_timeout(PATIENCE).expect("test must let go");
        second
            .write_message(&ok("not an answer"))
            .expect("message must be sent");
        written_tx.send(()).expect("test must wait for the message");
        answer(&mut channel(accept(&listener)), &[ok("third")]);
    });

    runtime().block_on(async {
        let client = Client::try_new(properties(&path))
            .await
            .expect("client must be created");
        for message in ["first", "second"] {
            let response = client.send(status()).await.expect("request is accepted");
            assert_eq!(response.message, message);
        }
        stop_the_client_until(go_tx, written_rx);
        let third = client.send(status()).await.expect("a fresh connection");
        assert_eq!(third.message, "third");
    });
    server.join().expect("server must exit cleanly");
}

/// The simple client has one connection: once it is spoiled, the client says so
/// before it sends anything.
#[cfg(feature = "unpooled")]
#[test]
fn test_unpooled_client_does_not_use_a_connection_spoiled_while_idle() {
    for spoil in [
        |_: Channel<Response, Request>| None,
        |mut channel: Channel<Response, Request>| {
            channel
                .write_message(&ok("not an answer"))
                .expect("message must be sent");
            Some(channel)
        },
    ] {
        let (go_tx, go_rx) = mpsc::channel();
        let (spoiled_tx, spoiled_rx) = mpsc::channel();
        let (ended_tx, ended_rx) = mpsc::channel::<()>();
        let (_directory, path, server) = sozu(move |listener| {
            let mut channel = channel(accept(&listener));
            answer(&mut channel, &[ok("first")]);
            go_rx.recv_timeout(PATIENCE).expect("test must let go");
            let channel = spoil(channel);
            spoiled_tx.send(()).expect("test must wait for it");
            ended_rx.recv_timeout(PATIENCE).expect("test must end");
            if let Some(mut channel) = channel {
                let read = channel.sock.read(&mut [0]);
                assert!(!matches!(read, Ok(1)), "no request may be sent");
            }
        });

        runtime().block_on(async {
            let client = sozu_client::unpooled::Client::connect(properties(&path))
                .await
                .expect("unpooled client must connect");
            let first = client.send(status()).await.expect("first is accepted");
            assert_eq!(first.message, "first");

            stop_the_client_until(go_tx, spoiled_rx);
            for _ in 0..2 {
                let error = client.send(status()).await.expect_err("spoiled connection");
                assert!(
                    matches!(error, sozu_client::unpooled::Error::Unavailable),
                    "got {error:?}"
                );
            }
        });
        ended_tx.send(()).expect("server must wait for the end");
        server.join().expect("server must exit cleanly");
    }
}

/// Read one byte of the request. Closing the stream while the rest waits in it
/// leaves an error on the socket of the client.
fn receive_one_byte(stream: &mut StdUnixStream) {
    stream
        .set_nonblocking(false)
        .expect("accepted socket must become blocking");
    stream
        .read_exact(&mut [0])
        .expect("client must send its request");
}

#[test]
fn test_a_connection_in_error_is_not_given_out_again() {
    let (go_tx, go_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let (_directory, path, server) = sozu(move |listener| {
        let mut first = accept(&listener);
        receive_one_byte(&mut first);
        first
            .write_all(&frame(&ok("first")))
            .expect("response must be sent");
        go_rx.recv_timeout(PATIENCE).expect("test must let go");
        drop(first);
        closed_tx.send(()).expect("test must wait for the close");
        answer(&mut channel(accept(&listener)), &[ok("fresh")]);
    });

    runtime().block_on(async {
        let client = Client::try_new(properties(&path))
            .await
            .expect("client must be created");
        let first = client.send(status()).await.expect("first is accepted");
        assert_eq!(first.message, "first");

        stop_the_client_until(go_tx, closed_rx);
        let second = client.send(status()).await.expect("a fresh connection");
        assert_eq!(second.message, "fresh");
    });
    server.join().expect("server must exit cleanly");
}

/// The answer fills the read buffer, so the client stops there and does not see
/// the error that waits behind it.
#[test]
fn test_a_connection_in_error_does_not_return_to_the_pool() {
    let last = frame(&ok("the answer that fills the read buffer"));
    let size = u64::try_from(last.len()).expect("a frame length fits in u64");
    let (received_tx, received_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let (_directory, path, server) = sozu(move |listener| {
        let mut stream = accept(&listener);
        receive_one_byte(&mut stream);
        received_tx.send(()).expect("test must see the request");
        go_rx.recv_timeout(PATIENCE).expect("test must let go");
        stream.write_all(&last).expect("response must be sent");
        drop(stream);
        closed_tx.send(()).expect("test must wait for the close");
    });
    let mut properties = properties(&path);
    properties.buffer_size = size;
    properties.max_buffer_size = size;

    runtime().block_on(async {
        let pool = Pool::builder()
            .build(ConnectionManager::new(properties))
            .await
            .expect("pool must build");
        let client = Client::from(pool.clone());
        let request = tokio::spawn(async move { client.send(status()).await });
        seen(received_rx).await;
        stop_the_client_until(go_tx, closed_rx);
        let response = request
            .await
            .expect("request task must finish")
            .expect("the answer must be given");
        assert_eq!(response.message, "the answer that fills the read buffer");
        assert_eq!(
            pool.state().connections,
            0,
            "the connection must be thrown away, not kept idle"
        );
    });
    server.join().expect("server must exit cleanly");
}

/// A reset says that Sōzu closed before it had read the whole request, and it answers
/// none before that. So a message that comes with the reset answers something else.
#[test]
fn test_a_message_that_comes_with_a_reset_is_not_the_answer() {
    let (received_tx, received_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let (_directory, path, server) = sozu(move |listener| {
        let mut stream = accept(&listener);
        receive_one_byte(&mut stream);
        received_tx.send(()).expect("test must see the request");
        go_rx.recv_timeout(PATIENCE).expect("test must let go");
        stream
            .write_all(&frame(&ok("not an answer")))
            .expect("message must be sent");
        drop(stream);
        closed_tx.send(()).expect("test must wait for the close");
    });

    let error = runtime().block_on(async {
        let client = Client::try_new(properties(&path))
            .await
            .expect("client must be created");
        let request = tokio::spawn(async move { client.send(status()).await });
        seen(received_rx).await;
        stop_the_client_until(go_tx, closed_rx);
        request
            .await
            .expect("request task must finish")
            .expect_err("Sōzu has not read the request")
    });
    server.join().expect("server must exit cleanly");

    assert!(
        matches!(&error, Error::Receive(ChannelError::Read(error))
            if error.kind() == ErrorKind::ConnectionReset),
        "got {error:?}"
    );
}

/// How many times the runtime polls the call that sends `request`, until it ends at
/// its deadline. Sōzu does `serve` with the connection, then nothing more.
fn polls_before_the_deadline(
    request: RequestType,
    serve: impl FnOnce(&mut Channel<Response, Request>) + Send + 'static,
) -> u32 {
    let (ended_tx, ended_rx) = mpsc::channel();
    let (_directory, path, server) = sozu(move |listener| {
        let mut channel = channel(accept(&listener));
        serve(&mut channel);
        ended_rx
            .recv_timeout(PATIENCE)
            .expect("the call must end at its deadline");
    });
    let mut properties = properties(&path);
    properties.max_buffer_size = 8 * 1024 * 1024;

    let polls = runtime().block_on(async {
        let client = Client::try_new(properties)
            .await
            .expect("client must be created")
            .with_request_timeout(Duration::from_millis(100));
        let mut call = pin!(client.send(request));
        let mut polls = 0;
        let error = poll_fn(|context| {
            polls += 1;
            call.as_mut().poll(context)
        })
        .await
        .expect_err("no final answer came");
        assert!(matches!(error, Error::Timeout(_)), "got {error:?}");
        polls
    });
    ended_tx.send(()).expect("server must wait for the end");
    server.join().expect("server must exit cleanly");
    polls
}

/// A client that asks its socket again and again also ends at its deadline, but it
/// keeps a core busy until then: thousands of polls, where a few are enough.
#[test]
fn test_waiting_for_sozu_does_not_spin() {
    let answer = polls_before_the_deadline(status(), |channel| {
        answer(channel, &[processing()]);
    });
    assert!(answer < 50, "{answer} polls to wait for an answer");

    let request = RequestType::LoadState("x".repeat(4 * 1024 * 1024));
    let room = polls_before_the_deadline(request, |_| {});
    assert!(room < 50, "{room} polls to wait for room to write");
}

/// Sōzu may start after its client, or restart: nothing at the path, then a socket
/// file that nobody listens to.
#[test]
fn test_connect_waits_until_sozu_listens() {
    let directory = tempfile::tempdir().expect("temporary directory must be created");
    let path = directory.path().join("sozu.sock");

    runtime().block_on(async {
        let connecting = {
            let path = path.clone();
            tokio::spawn(async move { socket::connect(&path).await })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!connecting.is_finished(), "there is no socket yet");

        drop(UnixListener::bind(&path).expect("server socket must bind"));
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!connecting.is_finished(), "nobody listens to the socket");

        fs::remove_file(&path).expect("old socket must be removed");
        let _listener = UnixListener::bind(&path).expect("server socket must bind again");
        tokio::time::timeout(PATIENCE, connecting)
            .await
            .expect("client must connect once Sōzu listens")
            .expect("connecting task must finish")
            .expect("client must connect");
    });
}

#[test]
fn test_connect_gives_up_when_waiting_cannot_help() {
    let directory = tempfile::tempdir().expect("temporary directory must be created");
    let file = directory.path().join("not-a-directory");
    fs::write(&file, "").expect("file must be written");

    let error = runtime().block_on(async {
        tokio::time::timeout(PATIENCE, socket::connect(&file.join("sozu.sock")))
            .await
            .expect("connect must not wait")
            .expect_err("a file holds no socket")
    });

    let socket::Error::Wait(cause) = error;
    assert_eq!(cause.kind(), ErrorKind::NotADirectory);
}

/// Serve one batch: the file that the request names holds `expected`, and is still
/// there until the answer. Returns its path.
fn load_batch(listener: &UnixListener, expected: &[RequestType]) -> PathBuf {
    let mut channel = channel(accept(listener));
    let request = channel
        .read_message_blocking_timeout(Some(PATIENCE))
        .expect("client request must decode");
    let Some(RequestType::LoadState(path)) = request.request_type else {
        panic!("a batch must be a LoadState, got {request:?}");
    };
    let content = fs::read_to_string(&path).expect("batch file must be readable");
    let loaded: Vec<RequestType> = content
        .split_terminator("\n\0")
        .map(|line| serde_json::from_str::<WorkerRequest>(line).expect("request must parse"))
        .map(|request| request.content.request_type.expect("request has a type"))
        .collect();
    assert_eq!(loaded, expected);
    channel
        .write_message(&ok("loaded"))
        .expect("response must be sent");
    PathBuf::from(path)
}

#[test]
fn test_a_batch_reaches_sozu_as_one_file_that_does_not_outlive_it() {
    let requests = vec![status(), RequestType::SaveState("state.json".to_owned())];
    let expected = requests.clone();
    let (file_tx, file_rx) = mpsc::channel();
    let (_directory, path, server) = sozu(move |listener| {
        for _ in 0..if cfg!(feature = "unpooled") { 2 } else { 1 } {
            file_tx
                .send(load_batch(&listener, &expected))
                .expect("test must check the file");
        }
    });

    runtime().block_on(async {
        let client = Client::try_new(properties(&path))
            .await
            .expect("client must be created");
        let response = client.send_all(&requests).await.expect("batch is accepted");
        assert_eq!(response.message, "loaded");

        #[cfg(feature = "unpooled")]
        {
            let client = sozu_client::unpooled::Client::connect(properties(&path))
                .await
                .expect("unpooled client must connect");
            let response = client.send_all(&requests).await.expect("batch is accepted");
            assert_eq!(response.message, "loaded");
        }
    });
    server.join().expect("server must exit cleanly");

    for file in file_rx.iter() {
        assert!(!file.exists(), "{} must be removed", file.display());
    }
}
