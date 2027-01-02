//! # Events exporter
//!
//! Reads Sōzu's dedicated events socket (`events_socket`, #2001) and publishes
//! every `BackendEvent` to a Pulsar topic (#2004). The opposite direction to
//! [`crate::svc::messaging`], which consumes a topic to reconfigure Sōzu.
//!
//! [`sozu_client::events`] reads the socket, and says what its readers have to
//! deal with: lost events, connections that end, a publisher that restarts.
//! This module says each of them in the log, rather than hide it:
//!
//! - **A gap in `sequence` is a warning**: events were lost.
//! - **The end of a connection is not an error**, even in the middle of a frame.
//!   A main upgrade causes it routinely, and the exporter connects again.
//! - **A socket that is not there is logged once**, until it is.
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
use sozu_client::events::{self, Continuity, End, Position, decode};
use sozu_command_lib::proto::command::BackendEvent;
use tokio::{
    net::UnixStream,
    time::{Instant, sleep},
};
use tracing::{debug, error, info, warn};
#[cfg(test)]
use {
    sozu_client::events::{LENGTH_PREFIX, MAX_FRAME_BYTES},
    sozu_command_lib::proto::command::{Response, response_content::ContentType},
};

use crate::svc::{
    config::Pulsar,
    logging::{self, Output, SentryContext},
    messaging::connector::{client_retry_tuning, configure_tls},
};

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

    let mut position = Position::default();

    // A Pulsar failure is returned to the caller: losing the broker is not
    // something this process can paper over, and a supervisor restart is the
    // honest response. The events socket is waited for.
    loop {
        let stream = connect(&config.events_socket, min_backoff, max_backoff).await;
        // Returns on EOF, which a main upgrade causes routinely.
        pump(stream, &producer, &mut position).await?;
        info!("The connection to the events socket is over, reconnecting");
        sleep(min_backoff).await;
    }
}

/// Connect to the events socket, however long Sōzu takes to open it.
async fn connect(socket: &Path, min_backoff: Duration, max_backoff: Duration) -> UnixStream {
    let mut absent = false;

    let stream = events::connect(socket, min_backoff, max_backoff, |error| {
        absent = true;
        // Once, not at each attempt: the line says why nothing is exported,
        // and stays true until the one below.
        warn!(
            error = error.to_string(),
            socket = socket.display().to_string(),
            "Could not connect to the events socket, trying again until it is there"
        );
    })
    .await;

    if absent {
        info!("Connected to the events socket");
    }
    stream
}

/// Read frames off one connection and publish each, until it is over.
async fn pump(
    mut stream: UnixStream,
    producer: &Producer,
    position: &mut Position,
) -> Result<(), Error> {
    let mut buffer = Vec::new();

    loop {
        let read = read_frames(&mut stream, &mut buffer).await?;
        for payload in read.frames {
            match decode(&payload) {
                Some(event) => {
                    note(&event, position);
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

/// Read the frames that are now complete, and log why the connection is over when
/// it is.
async fn read_frames(stream: &mut UnixStream, buffer: &mut Vec<u8>) -> Result<Read, Error> {
    let events::Frames { payloads, end } = events::read_frames(stream, buffer).await;

    match &end {
        None | Some(End::Closed { partial: 0 }) => {}
        // A short write at the upgrade COMMIT can truncate the last frame. This is
        // a reconnect signal, not corruption: logging it as an error on every
        // `sozu upgrade` would train operators to ignore it.
        Some(End::Closed { partial }) => debug!(
            bytes = partial,
            "events socket closed mid-frame, discarding the partial frame"
        ),
        Some(End::Read(error)) => {
            warn!(error = error.to_string(), "events socket read failed")
        }
        Some(End::ImpossibleFrame { declared }) => error!(
            declared,
            "the events socket declared an impossible frame size, dropping the connection"
        ),
    }

    Ok(Read {
        frames: payloads,
        over: end.is_some(),
    })
}

/// Report a gap or a restart, so loss is visible rather than silent.
fn note(event: &BackendEvent, position: &mut Position) {
    match position.note(event) {
        Continuity::Next => {}
        Continuity::Restarted { previous } => {
            info!(
                previous,
                current = event.sequence,
                "the events publisher restarted"
            );
            // The new count began at 1, and nobody exported what came before this event.
            let missed = event.sequence.saturating_sub(1);
            if missed > 0 {
                warn!(missed, "events were lost since the publisher restarted");
            }
        }
        Continuity::Missed(missed) => {
            warn!(missed, "the events socket dropped events for this reader")
        }
    }
}

/// [`note`] as the tests below call it: with the number of the last event alone.
#[cfg(test)]
fn note_sequence(event: &BackendEvent, last_sequence: &mut Option<u64>) {
    let mut position = Position {
        sequence: *last_sequence,
        ..Position::default()
    };
    note(event, &mut position);
    *last_sequence = position.sequence;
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

/// [`events::next_frame`] as the tests below call it: a refused size gives no
/// frame, and [`read_frames`] says so from [`End::ImpossibleFrame`].
#[cfg(test)]
fn next_frame(buffer: &mut Vec<u8>) -> Result<Option<Vec<u8>>, Error> {
    Ok(events::next_frame(buffer).unwrap_or_default())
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

    /// Sōzu started again and is already further than before: this is a restart, and what
    /// came since is lost all the same.
    ///
    /// TO SEE THIS RED: in `note`, compare the numbers alone (`events::note_sequence`), or
    /// leave out the second line.
    #[test]
    fn a_restart_is_logged_even_when_the_new_count_is_ahead() {
        capture::start();
        let mut position = Position::default();
        for (counted_since, sequence) in [(1_000, 4), (2_000, 9), (2_000, 10)] {
            let event = BackendEvent {
                sequence,
                counted_since: Some(counted_since),
                ..Default::default()
            };
            note(&event, &mut position);
        }
        let log = capture::logged();
        let lines: Vec<_> = log.lines().collect();
        let [restarted, lost] = lines[..] else {
            panic!("two lines, got {lines:?}");
        };
        let text = "INFO sozu_pulsar_connector::exporter: \
                    the events publisher restarted previous=4 current=9";
        assert!(restarted.contains(text), "{restarted}");
        let text = "WARN sozu_pulsar_connector::exporter: \
                    events were lost since the publisher restarted missed=8";
        assert!(lost.contains(text), "{lost}");
    }

    /// The reader of the socket logs nothing itself: these lines are all that
    /// tells an operator why events are missing from the topic.
    ///
    /// TO SEE THIS RED: in `read_frames` or `note`, leave out a line, or
    /// change its level.
    #[tokio::test]
    async fn each_end_and_each_loss_is_logged_for_what_it_is() {
        capture::start();
        let mut said = 0;
        let mut logged = || {
            let log = capture::logged();
            let new = log.lines().skip(said).map(str::to_owned).collect();
            said = log.lines().count();
            new
        };
        let check = |lines: Vec<String>, level: &str, text: &str| {
            assert_eq!(lines.len(), 1, "one line for {text:?}, got {lines:?}");
            let line = format!("{level} sozu_pulsar_connector::exporter: {text}");
            assert!(lines[0].contains(&line), "{line:?} in {lines:?}");
        };

        for (bytes, line) in [
            (Vec::new(), None),
            (
                frame(b"cut short")[..12].to_vec(),
                Some((
                    "DEBUG",
                    "events socket closed mid-frame, discarding the partial frame bytes=12",
                )),
            ),
            (
                u64::MAX.to_le_bytes().to_vec(),
                Some((
                    "ERROR",
                    "the events socket declared an impossible frame size, \
                     dropping the connection declared=18446744073709551615",
                )),
            ),
        ] {
            let (mut reader, mut writer) = UnixStream::pair().expect("a pair of sockets");
            let mut buffer = Vec::new();
            writer.write_all(&bytes).await.expect("to write");
            drop(writer);
            while !read_frames(&mut reader, &mut buffer)
                .await
                .expect("bytes, or an end")
                .over
            {}
            match line {
                Some((level, text)) => check(logged(), level, text),
                None => assert_eq!(logged(), Vec::<String>::new(), "an end is routine"),
            }
        }

        // Linux resets a connection whose other end is closed with bytes left to
        // read.
        #[cfg(target_os = "linux")]
        {
            let (mut reader, writer) = UnixStream::pair().expect("a pair of sockets");
            reader.write_all(b"?").await.expect("to write");
            drop(writer);
            let read = read_frames(&mut reader, &mut Vec::new()).await;
            assert!(read.expect("an end").over);
            check(logged(), "WARN", "events socket read failed error=");
        }

        let mut last = None;
        for (sequence, line) in [
            (1, None),
            (2, None),
            (
                9,
                Some((
                    "WARN",
                    "the events socket dropped events for this reader missed=6",
                )),
            ),
            (
                1,
                Some((
                    "INFO",
                    "the events publisher restarted previous=9 current=1",
                )),
            ),
        ] {
            let event = BackendEvent {
                sequence,
                ..Default::default()
            };
            note_sequence(&event, &mut last);
            match line {
                Some((level, text)) => check(logged(), level, text),
                None => assert_eq!(logged(), Vec::<String>::new(), "nothing is missing"),
            }
        }
    }
}
