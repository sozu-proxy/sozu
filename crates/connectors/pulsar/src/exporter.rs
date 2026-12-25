//! # Events exporter
//!
//! Reads Sōzu's dedicated events socket (`events_socket`, #2001) and publishes
//! every `BackendEvent` to a Pulsar topic (#2004). The opposite direction to
//! [`crate::svc::messaging`], which consumes a topic to reconfigure Sōzu.
//!
//! The socket's consumer contract, which this module implements:
//!
//! - **At-most-once per reader.** Sōzu drops events rather than stall its
//!   control plane when a reader stops draining, so a gap in `sequence` means
//!   events were lost. This exporter reports a gap rather than hiding it.
//! - **Reconnect on EOF.** A main upgrade drops every reader at COMMIT, so the
//!   reader sees EOF. The listener itself is inherited by the replacement
//!   main, so the path does not disappear and the reconnect succeeds at once;
//!   a `connect(2)` failure only happens against a proxy that is not up, or
//!   that has no `events_socket`, and is logged once until it is over.
//! - **A partial trailing frame followed by EOF is a clean reconnect signal**,
//!   not a protocol error: a short write at handoff can truncate mid-frame.
//! - **A `sequence` that goes backwards means the publisher restarted**, as
//!   opposed to a gap.
//!
//! The Pulsar message key is the cluster id, so every event of one cluster
//! keeps its relative order on the topic.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use magnetar::{
    OutgoingMessage, PulsarClient, proto::TokenAuth, runtime_tokio::Producer,
    send_with_interceptors,
};
use prost::Message as _;
use sozu_command_lib::proto::command::{
    BackendEvent, Response, ResponseContent, response_content::ContentType,
};
use tokio::{
    io::AsyncReadExt,
    net::UnixStream,
    time::{Instant, sleep},
};
use tracing::{debug, error, info, warn};

use crate::svc::{
    config::Pulsar,
    logging::{self, Output, SentryContext},
    messaging::connector::{client_retry_tuning, configure_tls},
};

/// The events socket frames a message as an 8-byte little-endian total size
/// that **includes** the prefix itself, then the protobuf payload. Same framing
/// as the command channel (`sozu_command_lib::channel`).
const LENGTH_PREFIX: usize = size_of::<u64>();

/// Refuse a frame whose declared size is absurd rather than allocating on it.
/// Sōzu's own ceiling is `max_command_buffer_size`; this is a standalone bound
/// so a corrupted prefix cannot make the exporter allocate without limit.
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// How much is read from the events socket at a time.
const READ_BYTES: usize = 16 * 1024;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to create the pulsar client, {0}")]
    CreateClient(magnetar::PulsarError),
    #[error("failed to create the pulsar producer, {0}")]
    CreateProducer(magnetar::PulsarError),
    #[error("failed to initialize the logging system, {0}")]
    Logging(logging::Error),
    #[error("failed to publish an event to pulsar, {0}")]
    Publish(magnetar::PulsarError),
    #[error("failed to build the tokio runtime, {0}")]
    Runtime(std::io::Error),
    #[error("failed to configure TLS for the pulsar connection, {0}")]
    Tls(Box<crate::svc::messaging::connector::ConnectorError>),
}

/// Everything the exporter needs, so the caller owns configuration parsing.
#[derive(Clone, Debug)]
pub struct ExporterConfiguration {
    /// Path of Sōzu's events socket.
    pub events_socket: PathBuf,
    /// Producer name; a hostname makes a restart recognisable broker-side.
    pub producer_name: String,
    /// The whole `[pulsar]` section, so the exporter honours every setting the
    /// connector does — the broker, the token, the retry tuning **and the TLS
    /// policy** (#2008). Carrying the section whole rather than copying fields
    /// out of it is what keeps the two directions from drifting when a key is
    /// added.
    pub pulsar: Pulsar,
    /// Where to report the errors, besides the log.
    pub sentry: Option<SentryContext>,
}

/// Blocking entry point.
///
/// Builds its own current-thread runtime, so the caller — `crates/bin/`, which must
/// stay free of `async fn` — only parses arguments and calls this. It logs
/// through the `log` logger the caller has installed.
pub fn run(config: ExporterConfiguration) -> Result<(), Error> {
    let _guard = logging::start(Output::Host, config.sentry.to_owned()).map_err(Error::Logging)?;

    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Runtime)
        .and_then(|runtime| runtime.block_on(export(config)));
    if let Err(error) = &outcome {
        // The caller prints it on the standard error, where neither the log
        // target nor Sentry gets it.
        error!(
            error = error.to_string(),
            "Could not export the backend events to Pulsar"
        );
    }

    outcome
}

/// Connect to Pulsar once, then read the socket forever, reconnecting to it as
/// needed.
async fn export(config: ExporterConfiguration) -> Result<(), Error> {
    let tuning = client_retry_tuning(&config.pulsar.retry);
    let min_backoff = Duration::from_millis(config.pulsar.retry.min_backoff_duration.max(1));
    let max_backoff = Duration::from_millis(config.pulsar.retry.max_backoff_duration.max(1));

    let builder = PulsarClient::builder()
        .service_url(config.pulsar.url.to_owned())
        .auth(std::sync::Arc::new(TokenAuth::from_string(
            config.pulsar.token.to_owned(),
        )))
        .operation_timeout(tuning.operation_timeout)
        .keepalive(tuning.keep_alive)
        .operation_retry(tuning.operation_retry);

    // The same TLS policy the connector applies (#2008): the broker's
    // certificate is verified unless the operator opts out, against the system
    // store or the configured PEM bundle. This connection carries the token
    // and, in this direction, the cluster ids and access-log tags that Sōzu
    // otherwise redacts from its own logs, so it has at least as much reason to
    // be verified as the consuming one.
    let client = configure_tls(builder, &config.pulsar)
        .await
        .map_err(|error| Error::Tls(Box::new(error)))?
        .build()
        .await
        .map_err(Error::CreateClient)?;

    let producer = client
        .producer(&config.pulsar.topic)
        .name(config.producer_name.to_owned())
        .create()
        .await
        .map_err(Error::CreateProducer)?;

    info!(
        topic = config.pulsar.topic,
        socket = config.events_socket.display().to_string(),
        "Exporting Sōzu backend events to Pulsar"
    );

    let mut last_sequence: Option<u64> = None;

    // A Pulsar failure is returned to the caller: losing the broker is not
    // something this process can paper over, and a supervisor restart is the
    // honest response. The events socket is waited for.
    loop {
        let stream = connect(&config.events_socket, min_backoff, max_backoff).await;
        // Returns on EOF, which a main upgrade causes routinely.
        pump(stream, &producer, &mut last_sequence).await?;
        info!("The connection to the events socket is over, reconnecting");
        sleep(min_backoff).await;
    }
}

/// Connect to the events socket, however long Sōzu takes to open it.
async fn connect(socket: &Path, min_backoff: Duration, max_backoff: Duration) -> UnixStream {
    let mut backoff = min_backoff;
    let mut absent = false;

    loop {
        match UnixStream::connect(socket).await {
            Ok(stream) => {
                if absent {
                    info!("Connected to the events socket");
                }
                return stream;
            }
            // Once, not at each attempt: the line says why nothing is exported,
            // and stays true until the one above.
            Err(error) if !absent => {
                absent = true;
                warn!(
                    error = error.to_string(),
                    socket = socket.display().to_string(),
                    "Could not connect to the events socket, trying again until it is there"
                );
            }
            Err(_) => {}
        }

        sleep(backoff).await;
        backoff = (backoff * 2).min(max_backoff);
    }
}

/// Read frames off one connection and publish each, until it is over.
async fn pump(
    mut stream: UnixStream,
    producer: &Producer,
    last_sequence: &mut Option<u64>,
) -> Result<(), Error> {
    let mut buffer = Vec::new();

    loop {
        let read = read_frames(&mut stream, &mut buffer).await?;
        for payload in read.frames {
            match decode(&payload) {
                Some(event) => {
                    note_sequence(&event, last_sequence);
                    publish(producer, &event).await?;
                }
                None => {
                    // Not a BackendEvent: Sōzu publishes nothing else on this
                    // socket today, so this means a version skew worth seeing.
                    warn!("ignoring a frame on the events socket that is not a BackendEvent");
                }
            }
        }
        if read.over {
            return Ok(());
        }
    }
}

/// What one read of the events socket gave.
#[derive(Debug, Default, PartialEq)]
struct Read {
    /// The payloads of the frames that are now complete, in order.
    frames: Vec<Vec<u8>>,
    /// Nothing more can be read from this connection.
    over: bool,
}

/// Wait for bytes on `stream` and split the frames they complete off `buffer`,
/// where the start of the next one stays.
async fn read_frames(stream: &mut UnixStream, buffer: &mut Vec<u8>) -> Result<Read, Error> {
    let mut read = Read::default();

    buffer.reserve(READ_BYTES);
    match stream.read_buf(buffer).await {
        Ok(0) => {
            if !buffer.is_empty() {
                // A short write at the upgrade COMMIT can truncate the
                // last frame. Per the contract this is a reconnect
                // signal, not corruption — logging it as an error on every
                // `sozu upgrade` would train operators to ignore it.
                debug!(
                    bytes = buffer.len(),
                    "events socket closed mid-frame, discarding the partial frame"
                );
            }
            read.over = true;
            return Ok(read);
        }
        Ok(_) => {}
        Err(error) => {
            warn!(error = error.to_string(), "events socket read failed");
            read.over = true;
            return Ok(read);
        }
    }

    loop {
        let pending = buffer.len();
        match next_frame(buffer)? {
            Some(payload) => read.frames.push(payload),
            None => {
                // `next_frame` keeps the bytes of an incomplete frame and
                // drops those of one it refuses. Where the next frame starts
                // is then unknown, and so is the length of everything after.
                read.over = buffer.len() < pending;
                return Ok(read);
            }
        }
    }
}

/// Split one whole frame off the front of `buffer`, if there is one.
fn next_frame(buffer: &mut Vec<u8>) -> Result<Option<Vec<u8>>, Error> {
    if buffer.len() < LENGTH_PREFIX {
        return Ok(None);
    }
    let total = u64::from_le_bytes(
        buffer[..LENGTH_PREFIX]
            .try_into()
            .expect("the prefix is exactly u64-sized"),
    ) as usize;

    // Never allocate on a declared length without checking it first.
    if !(LENGTH_PREFIX..=MAX_FRAME_BYTES).contains(&total) {
        error!(
            declared = total,
            "the events socket declared an impossible frame size, dropping the connection"
        );
        buffer.clear();
        return Ok(None);
    }
    if buffer.len() < total {
        return Ok(None);
    }

    let payload = buffer[LENGTH_PREFIX..total].to_vec();
    buffer.drain(..total);
    Ok(Some(payload))
}

fn decode(payload: &[u8]) -> Option<BackendEvent> {
    match Response::decode(payload).ok()?.content {
        Some(ResponseContent {
            content_type: Some(ContentType::BackendEvent(event)),
        }) => Some(event),
        _ => None,
    }
}

/// Report a gap or a restart, so loss is visible rather than silent.
fn note_sequence(event: &BackendEvent, last_sequence: &mut Option<u64>) {
    if let Some(previous) = *last_sequence {
        if event.sequence < previous {
            info!(
                previous,
                current = event.sequence,
                "the events publisher restarted"
            );
        } else if event.sequence > previous + 1 {
            warn!(
                missed = event.sequence - previous - 1,
                "the events socket dropped events for this reader"
            );
        }
    }
    *last_sequence = Some(event.sequence);
}

async fn publish(producer: &Producer, event: &BackendEvent) -> Result<(), Error> {
    let started = Instant::now();
    // The cluster id as the key, so Pulsar keeps every event of one cluster in
    // its published order. An event with no cluster — passive detection can
    // raise one for a backend outside any cluster — is keyless.
    let mut message = OutgoingMessage::with_payload(event.encode_to_vec());
    if let Some(cluster_id) = event.cluster_id.as_deref() {
        message = message.key(cluster_id);
    }

    send_with_interceptors(producer, message, &[])
        .await
        .map_err(Error::Publish)?;

    debug!(
        kind = event.kind,
        cluster = event.cluster_id.as_deref().unwrap_or("-"),
        sequence = event.sequence,
        took_ms = started.elapsed().as_millis() as u64,
        "Published a backend event"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::{io::AsyncWriteExt, net::UnixListener, time::timeout};

    use super::*;
    use crate::svc::logging::capture;

    fn frame(payload: &[u8]) -> Vec<u8> {
        let total = (payload.len() + LENGTH_PREFIX) as u64;
        let mut out = total.to_le_bytes().to_vec();
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn a_whole_frame_is_split_off_and_a_partial_one_is_kept() {
        let mut buffer = frame(b"hello");
        assert_eq!(
            next_frame(&mut buffer).expect("a valid frame"),
            Some(b"hello".to_vec())
        );
        assert!(buffer.is_empty());

        // Half a prefix, then half a payload: both wait for more bytes rather
        // than being mistaken for a frame.
        let mut partial = vec![0u8; LENGTH_PREFIX - 1];
        assert_eq!(next_frame(&mut partial).expect("no frame yet"), None);

        let whole = frame(b"hello");
        let mut truncated = whole[..whole.len() - 2].to_vec();
        assert_eq!(next_frame(&mut truncated).expect("no frame yet"), None);
        assert_eq!(truncated.len(), whole.len() - 2, "the bytes are kept");
    }

    #[test]
    fn two_frames_in_one_read_are_both_split_off() {
        let mut buffer = frame(b"one");
        buffer.extend_from_slice(&frame(b"two"));
        assert_eq!(next_frame(&mut buffer).unwrap(), Some(b"one".to_vec()));
        assert_eq!(next_frame(&mut buffer).unwrap(), Some(b"two".to_vec()));
        assert_eq!(next_frame(&mut buffer).unwrap(), None);
    }

    /// A corrupted prefix must not become an allocation.
    #[test]
    fn an_impossible_frame_size_is_refused_without_allocating() {
        for declared in [0u64, 1, (LENGTH_PREFIX - 1) as u64, u64::MAX] {
            let mut buffer = declared.to_le_bytes().to_vec();
            buffer.extend_from_slice(b"payload");
            assert_eq!(
                next_frame(&mut buffer).expect("a refusal, not an error"),
                None
            );
            assert!(buffer.is_empty(), "the connection's buffer is discarded");
        }
    }

    /// It is the first thing to look for when nothing is exported.
    #[tokio::test]
    async fn a_missing_events_socket_is_logged_once_and_waited_for() {
        const ABSENT: &str = "Could not connect to the events socket";
        const FOUND: &str = "Connected to the events socket";
        capture::start();
        let count = |text| capture::logged().matches(text).count();
        let directory = tempfile::tempdir().expect("a directory");
        let socket = directory.path().join("events.sock");
        let backoff = Duration::from_millis(1);

        let (_, listener) = timeout(Duration::from_secs(10), async {
            tokio::join!(connect(&socket, backoff, backoff), async {
                while count(ABSENT) == 0 {
                    sleep(backoff).await;
                }
                // Several other attempts, which say nothing.
                sleep(backoff * 50).await;
                UnixListener::bind(&socket).expect("to open the socket")
            })
        })
        .await
        .expect("to connect once the socket is there");
        assert_eq!((count(ABSENT), count(FOUND)), (1, 1));

        connect(&socket, backoff, backoff).await;
        assert_eq!(
            (count(ABSENT), count(FOUND)),
            (1, 1),
            "a socket that is there is nothing to talk about"
        );
        drop(listener);
    }

    /// The bytes that follow a refused length are the middle of something: read
    /// as frames, they gave one wrong length after the other.
    #[tokio::test]
    async fn a_refused_frame_ends_the_connection() {
        let (mut reader, mut writer) = UnixStream::pair().expect("a pair of sockets");
        let mut buffer = Vec::new();

        let whole = frame(b"first");
        writer.write_all(&whole[..10]).await.expect("to write");
        assert_eq!(
            read_frames(&mut reader, &mut buffer).await.expect("bytes"),
            Read::default(),
            "a frame that is not whole yet is waited for"
        );
        assert_eq!(buffer, whole[..10]);

        let mut rest = whole[10..].to_vec();
        rest.extend_from_slice(&(MAX_FRAME_BYTES as u64 + 1).to_le_bytes());
        rest.extend_from_slice(&frame(b"second"));
        writer.write_all(&rest).await.expect("to write");
        assert_eq!(
            read_frames(&mut reader, &mut buffer).await.expect("bytes"),
            Read {
                frames: vec![b"first".to_vec()],
                over: true,
            },
            "nothing is read past the refused frame"
        );
    }

    #[tokio::test]
    async fn a_closed_socket_ends_the_connection() {
        let (mut reader, mut writer) = UnixStream::pair().expect("a pair of sockets");
        let mut buffer = Vec::new();

        let mut bytes = frame(b"first");
        bytes.extend_from_slice(&frame(b"cut short")[..12]);
        writer.write_all(&bytes).await.expect("to write");
        drop(writer);

        assert_eq!(
            read_frames(&mut reader, &mut buffer).await.expect("bytes"),
            Read {
                frames: vec![b"first".to_vec()],
                over: false,
            }
        );
        assert_eq!(
            read_frames(&mut reader, &mut buffer).await.expect("an end"),
            Read {
                frames: Vec::new(),
                over: true,
            }
        );
    }

    #[test]
    fn a_backend_event_round_trips_through_the_response_envelope() {
        let event = BackendEvent {
            kind: 0,
            worker_id: 3,
            cluster_id: Some("testapp".to_owned()),
            sequence: 7,
            ..Default::default()
        };
        let response = Response {
            status: 1,
            message: String::new(),
            content: Some(ContentType::BackendEvent(event.clone()).into()),
        };

        assert_eq!(decode(&response.encode_to_vec()), Some(event));
    }

    #[test]
    fn a_gap_and_a_restart_are_told_apart() {
        let mut last = None;
        let at = |sequence| BackendEvent {
            sequence,
            ..Default::default()
        };

        note_sequence(&at(1), &mut last);
        assert_eq!(last, Some(1));
        // Consecutive: neither gap nor restart.
        note_sequence(&at(2), &mut last);
        assert_eq!(last, Some(2));
        // A jump forward is a gap; the tracker follows it.
        note_sequence(&at(9), &mut last);
        assert_eq!(last, Some(9));
        // Backwards is a restart; the tracker follows that too, so the next
        // event is judged against the new run rather than the old one.
        note_sequence(&at(1), &mut last);
        assert_eq!(last, Some(1));
    }
}
