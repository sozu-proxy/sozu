//! What a reader of the events socket gets: the frames that Sōzu writes, why a
//! connection is over, and what was lost.

use std::{io, mem, os::unix::net::UnixStream as StdUnixStream, thread, time::Duration};

use prost::Message as _;
use sozu_client::events::{
    self, Continuity, End, LENGTH_PREFIX, MAX_FRAME_BYTES, Position, connect, decode, next_frame,
    note_sequence, read_frames,
};
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        BackendEvent, BackendEventTagValues, Event, EventKind, Request, Response, ResponseStatus,
        response_content::ContentType,
    },
};
use tokio::{
    io::AsyncWriteExt,
    net::{UnixListener, UnixStream},
    time::{Instant, sleep, timeout},
};

const BUFFER_SIZE: u64 = 16_384;
const MAX_BUFFER_SIZE: u64 = 163_840;
/// Bounds a test that would hang. No test needs it to pass.
const PATIENCE: Duration = Duration::from_secs(5);

fn event(sequence: u64) -> BackendEvent {
    BackendEvent {
        kind: EventKind::BackendDown as i32,
        worker_id: 1,
        cluster_id: Some("cluster".to_owned()),
        sequence,
        ..Default::default()
    }
}

fn response(content: ContentType) -> Response {
    Response {
        status: ResponseStatus::Processing as i32,
        message: String::new(),
        content: Some(content.into()),
    }
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let size = (LENGTH_PREFIX + payload.len()) as u64;
    [&size.to_le_bytes(), payload].concat()
}

/// A reader, and Sōzu at the other end: the channel that it writes events with.
fn sozu() -> (UnixStream, Channel<Response, Request>) {
    let (reader, writer) = StdUnixStream::pair().expect("a pair of sockets");
    for stream in [&reader, &writer] {
        stream.set_nonblocking(true).expect("a non-blocking socket");
    }
    let mut channel = Channel::new(
        mio::net::UnixStream::from_std(writer),
        BUFFER_SIZE,
        MAX_BUFFER_SIZE,
    );
    channel.blocking().expect("a blocking channel");
    (
        UnixStream::from_std(reader).expect("a socket for Tokio"),
        channel,
    )
}

/// TO SEE THIS RED: in `next_frame`, take the size of a frame for the one of its
/// payload, without the eight bytes of the size itself.
#[tokio::test]
async fn the_events_that_sozu_writes_are_read_in_order() {
    let (mut reader, mut channel) = sozu();
    let mut buffer = Vec::new();

    // The second one takes several reads, with the end of the first in one of
    // them and the start of the third in another.
    let mut large = event(2);
    large.tags.insert(
        "owner".to_owned(),
        BackendEventTagValues {
            values: vec!["x".repeat(40_000)],
        },
    );
    let published = [event(1), large, event(3)];
    let messages = published
        .clone()
        .map(|event| response(ContentType::BackendEvent(event)));
    // On its own thread: it waits for the reader when the socket is full.
    let writer = thread::spawn(move || {
        for message in &messages {
            channel.write_message(message).expect("to publish an event");
        }
    });

    let mut read = Vec::new();
    while read.len() < published.len() {
        let frames = timeout(PATIENCE, read_frames(&mut reader, &mut buffer))
            .await
            .expect("bytes to read");
        assert!(frames.end.is_none(), "got {:?}", frames.end);
        read.extend(
            frames
                .payloads
                .iter()
                .map(|payload| decode(payload).expect("a backend event")),
        );
    }
    assert_eq!(read, published);
    assert!(buffer.is_empty());

    writer.join().expect("a writer that is done");
    let frames = read_frames(&mut reader, &mut buffer).await;
    assert!(frames.payloads.is_empty());
    assert!(matches!(frames.end, Some(End::Closed { partial: 0 })));
}

/// TO SEE THIS RED: in `read_frames`, give `partial: 0` for every end.
#[tokio::test]
async fn an_end_in_the_middle_of_a_frame_says_how_much_of_it_came() {
    let (mut reader, mut writer) = UnixStream::pair().expect("a pair of sockets");
    let mut buffer = Vec::new();

    let mut bytes = frame(b"whole");
    bytes.extend_from_slice(&frame(b"cut short")[..12]);
    writer.write_all(&bytes).await.expect("to write");
    drop(writer);

    let frames = read_frames(&mut reader, &mut buffer).await;
    assert_eq!(frames.payloads, [b"whole"]);
    assert!(frames.end.is_none(), "the end is not read yet");

    let frames = read_frames(&mut reader, &mut buffer).await;
    assert!(frames.payloads.is_empty());
    assert!(
        matches!(frames.end, Some(End::Closed { partial: 12 })),
        "got {:?}",
        frames.end
    );
}

/// Linux resets a connection whose other end is closed with bytes left to read.
///
/// TO SEE THIS RED: in `read_frames`, give `End::Closed` for an error.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_read_that_fails_ends_the_connection_with_its_error() {
    let (mut reader, writer) = UnixStream::pair().expect("a pair of sockets");
    reader.write_all(b"never read").await.expect("to write");
    drop(writer);

    let frames = read_frames(&mut reader, &mut Vec::new()).await;
    assert!(frames.payloads.is_empty());
    match frames.end {
        Some(End::Read(error)) => assert_eq!(error.kind(), io::ErrorKind::ConnectionReset),
        end => panic!("a connection that was reset, got {end:?}"),
    }
}

/// The bytes that follow are the middle of something: read as frames, they would
/// give events that Sōzu never wrote.
///
/// TO SEE THIS RED: in `next_frame`, keep what follows a size that it refuses.
#[tokio::test]
async fn nothing_is_read_past_an_impossible_frame() {
    let (mut reader, mut writer) = UnixStream::pair().expect("a pair of sockets");
    let mut buffer = Vec::new();

    let declared = MAX_FRAME_BYTES as u64 + 1;
    let bytes = [
        &frame(b"before")[..],
        &declared.to_le_bytes(),
        &frame(b"after"),
    ]
    .concat();
    writer.write_all(&bytes).await.expect("to write");

    let frames = read_frames(&mut reader, &mut buffer).await;
    assert_eq!(frames.payloads, [b"before"]);
    assert!(
        matches!(frames.end, Some(End::ImpossibleFrame { declared: size }) if size == declared),
        "got {:?}",
        frames.end
    );
    assert!(buffer.is_empty());
}

/// TO SEE THIS RED: in `FRAME_BYTES`, move either bound by one.
#[test]
fn a_frame_has_room_for_its_size_and_no_more_than_the_largest() {
    let (smallest, largest) = (LENGTH_PREFIX as u64, MAX_FRAME_BYTES as u64);

    let mut buffer = frame(b"");
    assert_eq!(buffer, smallest.to_le_bytes());
    let payload = next_frame(&mut buffer).expect("a possible size");
    assert_eq!(payload, Some(Vec::new()), "an empty payload is a frame");

    let mut buffer = largest.to_le_bytes().to_vec();
    let payload = next_frame(&mut buffer).expect("a possible size");
    assert_eq!(payload, None, "the payload did not come yet");
    assert_eq!(buffer, largest.to_le_bytes(), "and the size is kept");

    for impossible in [0, smallest - 1, largest + 1, 1 << 32 | smallest, u64::MAX] {
        let mut buffer = frame(b"payload");
        buffer[..LENGTH_PREFIX].copy_from_slice(&impossible.to_le_bytes());
        match next_frame(&mut buffer) {
            Err(End::ImpossibleFrame { declared }) => assert_eq!(declared, impossible),
            other => panic!("no frame has {impossible} bytes, got {other:?}"),
        }
        assert!(buffer.is_empty());
    }
}

/// A program that also waits for something else drops the read each time that the
/// other one comes first.
///
/// TO SEE THIS RED: in `read_frames`, take the bytes out of `buffer` before the
/// read and put them back after it.
#[tokio::test]
async fn a_read_that_is_given_up_loses_nothing() {
    let (mut reader, mut writer) = UnixStream::pair().expect("a pair of sockets");
    let mut buffer = Vec::new();

    let bytes = frame(b"in two parts");
    let (start, rest) = bytes.split_at(10);
    writer.write_all(start).await.expect("to write");
    let frames = read_frames(&mut reader, &mut buffer).await;
    assert!(frames.payloads.is_empty() && frames.end.is_none());

    timeout(
        Duration::from_millis(1),
        read_frames(&mut reader, &mut buffer),
    )
    .await
    .expect_err("there is nothing to read");

    writer.write_all(rest).await.expect("to write");
    let frames = read_frames(&mut reader, &mut buffer).await;
    assert_eq!(frames.payloads, [b"in two parts"]);
}

/// TO SEE THIS RED: in `decode`, give `BackendEvent::default()` for anything else.
#[test]
fn a_payload_that_is_not_a_backend_event_is_none() {
    let encoded = |content| response(content).encode_to_vec();

    assert_eq!(
        decode(&encoded(ContentType::BackendEvent(event(7)))),
        Some(event(7))
    );
    // What `SubscribeEvents` gives on the command socket.
    assert_eq!(decode(&encoded(ContentType::Event(Event::default()))), None);
    assert_eq!(decode(b""), None);
    assert_eq!(decode(b"not a protobuf message"), None);
}

/// TO SEE THIS RED: in `note_sequence`, count the event itself among the missed
/// ones, or leave `last` as it was after a restart.
#[test]
fn a_loss_is_counted_and_a_restart_is_not_a_loss() {
    let mut last = None;

    for (sequence, continuity) in [
        // The first one has nothing to be compared with.
        (41, Continuity::Next),
        (42, Continuity::Next),
        (42, Continuity::Next),
        (44, Continuity::Missed(1)),
        (54, Continuity::Missed(9)),
        (1, Continuity::Restarted { previous: 54 }),
        (2, Continuity::Next),
        // Nothing keeps a corrupted frame from giving this one.
        (u64::MAX, Continuity::Missed(u64::MAX - 3)),
        (u64::MAX, Continuity::Next),
        (0, Continuity::Restarted { previous: u64::MAX }),
    ] {
        assert_eq!(note_sequence(sequence, &mut last), continuity, "{sequence}");
        assert_eq!(last, Some(sequence));
    }
}

/// With a clock that jumps to the next timer: attempts at 0, 0.1, 0.3, 0.7, 1.5,
/// then every second.
///
/// TO SEE THIS RED: in `connect`, never double the wait, never stop doubling it,
/// or call `on_failure` at each attempt (it is then an `FnMut`).
#[tokio::test(start_paused = true)]
async fn a_missing_socket_is_said_once_and_waited_for_longer_and_longer() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let socket = directory.path().join("events.sock");
    let start = Instant::now();
    let mut failures = Vec::new();

    let (_, listener) = tokio::join!(
        connect(
            &socket,
            Duration::from_millis(100),
            Duration::from_secs(1),
            |error| failures.push(error.kind()),
        ),
        async {
            sleep(Duration::from_millis(3600)).await;
            UnixListener::bind(&socket).expect("to open the socket")
        }
    );
    let waited = start.elapsed();
    assert!(
        (Duration::from_millis(4500)..Duration::from_millis(4600)).contains(&waited),
        "got {waited:?}"
    );
    assert_eq!(failures, [io::ErrorKind::NotFound]);

    // Once it is there, nothing is waited for and nothing is said.
    let start = Instant::now();
    connect(&socket, PATIENCE, PATIENCE, |error| {
        failures.push(error.kind())
    })
    .await;
    assert!(start.elapsed() < PATIENCE);
    assert_eq!(failures.len(), 1);
    drop(listener);
}

/// Sōzu counts from 1 again after a restart. When more events came since than the
/// reader had read before, their number alone looks like a gap, or like nothing.
///
/// TO SEE THIS RED: in `Position::note`, look at the `sequence` alone.
#[test]
fn a_restart_is_seen_even_when_the_new_count_is_ahead() {
    let mut position = Position::default();

    for (counted_since, sequence, continuity) in [
        (Some(1_000), 41, Continuity::Next),
        (Some(1_000), 42, Continuity::Next),
        (Some(1_000), 45, Continuity::Missed(2)),
        (Some(2_000), 46, Continuity::Restarted { previous: 45 }),
        (Some(2_000), 47, Continuity::Next),
        (Some(3_000), 60, Continuity::Restarted { previous: 47 }),
        (Some(4_000), 1, Continuity::Restarted { previous: 60 }),
        // The clock of the host went back.
        (Some(2_000), 2, Continuity::Restarted { previous: 1 }),
        // A Sōzu that does not say when it began is another one than the last.
        (None, 3, Continuity::Restarted { previous: 2 }),
        (None, 5, Continuity::Missed(1)),
        (None, 1, Continuity::Restarted { previous: 5 }),
        (Some(5_000), 2, Continuity::Restarted { previous: 1 }),
    ] {
        let event = BackendEvent {
            counted_since,
            ..event(sequence)
        };
        assert_eq!(position.note(&event), continuity, "{event:?}");
        let expected = Position {
            sequence: Some(sequence),
            counted_since,
        };
        assert_eq!(position, expected, "the event becomes the last one read");
    }
}

/// An upgrade of Sōzu: the connection ends, and the socket stays. The events that
/// came in the meantime are missed ones, whether another reader got them or not.
///
/// TO SEE THIS RED: in `note_sequence`, find nothing missing.
#[tokio::test]
async fn what_came_between_two_connections_is_missed() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let socket = directory.path().join("events.sock");
    let listener = UnixListener::bind(&socket).expect("to open the socket");
    let never = |error| panic!("the socket is there, got {error}");
    let mut position = Position::default();
    let mut read = Vec::new();

    for published in [[1, 2], [5, 6]] {
        let mut reader = connect(&socket, PATIENCE, PATIENCE, never).await;
        let (mut writer, _) = listener.accept().await.expect("a reader");
        for sequence in published {
            let payload = response(ContentType::BackendEvent(event(sequence))).encode_to_vec();
            writer.write_all(&frame(&payload)).await.expect("to write");
        }
        drop(writer);

        let mut buffer = Vec::new();
        let end = loop {
            let mut frames = events::read_frames(&mut reader, &mut buffer).await;
            for payload in mem::take(&mut frames.payloads) {
                let event = decode(&payload).expect("a backend event");
                read.push(position.note(&event));
            }
            if let Some(end) = frames.end {
                break end;
            }
        };
        assert!(matches!(end, End::Closed { partial: 0 }), "got {end:?}");
    }

    assert_eq!(
        read,
        [
            Continuity::Next,
            Continuity::Next,
            Continuity::Missed(2),
            Continuity::Next
        ]
    );
}
