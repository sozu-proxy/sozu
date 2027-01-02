//! # Events module
//!
//! This module reads the events socket of Sōzu (`events_socket`), a read-only
//! socket on which Sōzu writes a [`BackendEvent`] each time that a backend
//! changes state.
//!
//! What a reader of this socket has to deal with:
//!
//! - **An event comes at most once.** Sōzu drops events rather than wait for a
//!   reader that does not keep up, and [`Position::note`] says how many.
//! - **A connection ends, and that is not an error.** An upgrade of the main
//!   process closes them all, sometimes in the middle of a frame. The new process
//!   listens on the same socket, so [`connect`] succeeds at once; it only waits
//!   for a Sōzu that is not up, or that has no `events_socket`.
//! - **What came between two connections is lost**, and the first event of the
//!   next one says how much it was: Sōzu numbers its events even when nobody reads
//!   them. So the [`Position`] outlives the connection. After a restart of Sōzu,
//!   what was lost before it is unknown.
//! - **Nothing says that events were lost before the next one comes**, which can
//!   take hours: Sōzu writes nothing to a reader that connects, and the last events
//!   dropped for a slow reader show in the same way. A program that keeps a copy of
//!   the state of the backends reads the whole state again on the command socket
//!   each time that it is connected, without waiting for an event.
//!
//! Nothing is logged here. A failure, an end or a loss is given to the caller,
//! which knows what it is worth:
//!
//! ```no_run
//! use std::{path::Path, time::Duration};
//!
//! use sozu_client::events::{self, Continuity, Position};
//!
//! # async fn follow(socket: &Path) {
//! let min_backoff = Duration::from_millis(100);
//! let max_backoff = Duration::from_secs(5);
//! let mut position = Position::default();
//!
//! loop {
//!     let mut stream = events::connect(socket, min_backoff, max_backoff, |error| {
//!         eprintln!("waiting for the events socket, {error}");
//!     })
//!     .await;
//!     let mut buffer = Vec::new();
//!
//!     let end = loop {
//!         let read = events::read_frames(&mut stream, &mut buffer).await;
//!         for event in read.payloads.iter().filter_map(|payload| events::decode(payload)) {
//!             match position.note(&event) {
//!                 Continuity::Next => {}
//!                 loss => eprintln!("events were lost: {loss:?}"),
//!             }
//!             println!("{event:?}");
//!         }
//!         if let Some(end) = read.end {
//!             break end;
//!         }
//!     };
//!
//!     eprintln!("connecting again, {end}");
//!     // Sōzu accepts a reader that it refuses, then closes its connection: without
//!     // a pause, this loop would do nothing else.
//!     tokio::time::sleep(min_backoff).await;
//! }
//! # }
//! ```

use std::{io, mem, ops::RangeInclusive, path::Path, time::Duration};

use prost::Message as _;
use sozu_command_lib::proto::command::{
    BackendEvent, Response, ResponseContent, response_content::ContentType,
};
use tokio::{io::AsyncReadExt, net::UnixStream, time::sleep};

/// A frame starts with its size, on 8 little-endian bytes that count
/// themselves, and the protobuf payload follows. It is the framing of the
/// command socket (`sozu_command_lib::channel`).
pub const LENGTH_PREFIX: usize = size_of::<u64>();

/// The largest frame that is read. Sōzu has its own limit,
/// `max_command_buffer_size`; this one keeps a corrupted size from becoming an
/// allocation.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// The sizes that a frame can declare.
const FRAME_BYTES: RangeInclusive<u64> = LENGTH_PREFIX as u64..=MAX_FRAME_BYTES as u64;

/// How much is read from the socket at a time.
const READ_BYTES: usize = 16 * 1024;

// -----------------------------------------------------------------------------
// End

/// Why a connection to the events socket is over.
///
/// In every case, a reader that wants the next events connects again.
#[derive(thiserror::Error, Debug)]
pub enum End {
    /// Sōzu closed the connection: it stopped, its main process was upgraded, or
    /// it refuses this reader, which is one too many (`events_socket_max_readers`)
    /// or runs as a user or a group that is not allowed
    /// (`events_socket_allowed_uids`, `events_socket_allowed_gids`). That can cut a
    /// frame short, of which `partial` bytes came.
    #[error("Sōzu closed the events socket, {partial} bytes into a frame")]
    Closed { partial: usize },
    #[error("failed to read the events socket, {0}")]
    Read(io::Error),
    /// Where the next frame starts is unknown after this one, so nothing that
    /// follows can be read.
    #[error("the events socket declared an impossible frame size, {declared} bytes")]
    ImpossibleFrame { declared: u64 },
}

// -----------------------------------------------------------------------------
// Connection

/// Connect to the events socket, however long Sōzu takes to open it.
///
/// The wait between two attempts starts at `min_backoff` and doubles up to
/// `max_backoff`. `on_failure` gets the error of the first attempt, if it fails,
/// and hears nothing of the next ones.
pub async fn connect(
    socket: &Path,
    min_backoff: Duration,
    max_backoff: Duration,
    on_failure: impl FnOnce(io::Error),
) -> UnixStream {
    let mut backoff = min_backoff;
    let mut on_failure = Some(on_failure);

    loop {
        match UnixStream::connect(socket).await {
            Ok(stream) => return stream,
            Err(error) => {
                if let Some(on_failure) = on_failure.take() {
                    on_failure(error);
                }
            }
        }

        sleep(backoff).await;
        backoff = backoff.saturating_mul(2).min(max_backoff);
    }
}

// -----------------------------------------------------------------------------
// Frames

/// What one read of the events socket gave.
#[derive(Debug, Default)]
pub struct Frames {
    /// The payloads of the frames that are now complete, in order.
    pub payloads: Vec<Vec<u8>>,
    /// Why nothing more can be read from this connection, once it is over.
    pub end: Option<End>,
}

/// Wait for bytes on `stream` and split the frames they complete off `buffer`,
/// where the start of the next one stays.
///
/// A new connection takes an empty buffer. Nothing is lost when the future is
/// dropped before its end, as in a `select!`.
pub async fn read_frames(stream: &mut UnixStream, buffer: &mut Vec<u8>) -> Frames {
    let mut frames = Frames::default();

    buffer.reserve(READ_BYTES);
    match stream.read_buf(buffer).await {
        Ok(0) => {
            frames.end = Some(End::Closed {
                partial: buffer.len(),
            });
            return frames;
        }
        Ok(_) => {}
        Err(error) => {
            frames.end = Some(End::Read(error));
            return frames;
        }
    }

    loop {
        match next_frame(buffer) {
            Ok(Some(payload)) => frames.payloads.push(payload),
            Ok(None) => {
                debug_assert!(
                    buffer.len() < MAX_FRAME_BYTES,
                    "an incomplete frame is smaller than the largest one"
                );
                return frames;
            }
            Err(end) => {
                debug_assert!(buffer.is_empty(), "nothing follows a refused frame");
                frames.end = Some(end);
                return frames;
            }
        }
    }
}

/// Split the payload of one whole frame off the front of `buffer`, if there is
/// one.
///
/// The bytes of an incomplete frame stay there. After a size that no frame can
/// have, which is the only error, `buffer` is empty.
pub fn next_frame(buffer: &mut Vec<u8>) -> Result<Option<Vec<u8>>, End> {
    let Some(prefix) = buffer.first_chunk::<LENGTH_PREFIX>() else {
        return Ok(None);
    };

    // Never allocate on a declared size without checking it first.
    let declared = u64::from_le_bytes(*prefix);
    if !FRAME_BYTES.contains(&declared) {
        buffer.clear();
        return Err(End::ImpossibleFrame { declared });
    }

    // It is at most `MAX_FRAME_BYTES`, which is a `usize`.
    let total = declared as usize;
    if buffer.len() < total {
        return Ok(None);
    }

    let pending = buffer.len();
    let payload = buffer[LENGTH_PREFIX..total].to_vec();
    buffer.drain(..total);
    debug_assert_eq!(
        LENGTH_PREFIX + payload.len() + buffer.len(),
        pending,
        "a byte is in the prefix, in the payload or still to read"
    );
    Ok(Some(payload))
}

/// The event that the payload of a frame holds.
///
/// Sōzu writes nothing else on this socket, so `None` means that this program and
/// Sōzu are of different versions.
pub fn decode(payload: &[u8]) -> Option<BackendEvent> {
    match Response::decode(payload).ok()?.content {
        Some(ResponseContent {
            content_type: Some(ContentType::BackendEvent(event)),
        }) => Some(event),
        _ => None,
    }
}

// -----------------------------------------------------------------------------
// Sequence

/// What the number of an event says of the events before it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Continuity {
    /// It follows the last one, or there was none.
    Next,
    /// This many events were numbered and never read.
    Missed(u64),
    /// Sōzu started again, and counts from 1 again. It is not known how many
    /// events came after the last one read, whose number was `previous`, and before
    /// the restart. Those that came since are the numbers below this one, and they
    /// were missed too.
    Restarted { previous: u64 },
}

/// How far a program has read the events of Sōzu. It outlives the connection.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Position {
    /// The `sequence` of the last event.
    pub sequence: Option<u64>,
    /// Its `counted_since`: which count this number belongs to.
    pub counted_since: Option<u64>,
}

impl Position {
    /// Compare an event with the last one read, which it becomes.
    pub fn note(&mut self, event: &BackendEvent) -> Continuity {
        let counted_since = mem::replace(&mut self.counted_since, event.counted_since);
        let is_another_count = counted_since != event.counted_since;

        match self.sequence {
            Some(previous) if is_another_count => {
                self.sequence = Some(event.sequence);
                Continuity::Restarted { previous }
            }
            _ => note_sequence(event.sequence, &mut self.sequence),
        }
    }
}

/// Compare the `sequence` of an event with the `last` one read, which it
/// becomes.
///
/// A number lower than the last one tells a restart of Sōzu, but a Sōzu that has
/// already counted further gives the same as a gap: [`Position::note`] tells these
/// apart.
pub fn note_sequence(sequence: u64, last: &mut Option<u64>) -> Continuity {
    let Some(previous) = last.replace(sequence) else {
        return Continuity::Next;
    };

    if sequence < previous {
        return Continuity::Restarted { previous };
    }
    // The same number twice is not a loss.
    match (sequence - previous).saturating_sub(1) {
        0 => Continuity::Next,
        missed => Continuity::Missed(missed),
    }
}
