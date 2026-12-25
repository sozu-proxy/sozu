//! A random walk ([`moonpool_walk`]) over the HTTP/2 of `kawa` ([`kawa::h2`]):
//! its frames, the messages it reads from them and those it writes as them,
//! against a reader of whole connections ([`sozu_sim::http2`]).
//!
//! A proxy forwards the messages of a few streams. They come on one HTTP/2
//! connection, or each on an HTTP/1.1 one, and leave on one or the other. It
//! reads, converts and writes in pieces of any size, now for one stream and now
//! for another, while the end that receives opens its windows, changes its
//! settings and gives up on some.
//!
//! # What must hold
//!
//! 1. `kawa` finds in a frame what the reader does, and writes the frames it is
//!    asked for.
//! 2. What the receiver has of a message is the start of what was sent. It never
//!    takes for whole one that was cut, refused or given up.
//! 3. The receiver has nothing to refuse: neither the size of a frame, nor its
//!    place, nor a field block that its table does not read.
//! 4. No data goes past a window, and both ends count the same. `kawa` makes no
//!    empty DATA frame but the one that ends a message.
//! 5. A message that came whole arrives whole, but for two: its head is larger
//!    than the room that the buffer has, or than a field block may be once the
//!    proxy added a field.
//! 6. A client that waits for a 100 gets the one that the server sent.
//! 7. The heads of a message are what the edits of an operator make of them,
//!    whatever came of its body and its trailers. A trailer of a name that an
//!    edit removes goes with the fields or stays, by the moment it came.
//! 8. A client that speaks HTTP/1.0 gets the final head and the content, and
//!    nothing that is not in that version: no interim head and no chunk.
//! 9. No trailer that goes to a server makes a request line, for one that does
//!    not read trailers takes them for its next request. The others arrive.
//!
//! # How it is driven
//!
//! As `sozu-lib` drives it, whose connections are copied here without their
//! sockets, their timers and their limits. A frame is read alone, but the payload
//! of a DATA frame, which lands in the buffer of its message once there is room
//! for all of it. A pass of writes gives each message one [`Kawa::prepare`] and
//! ends when the socket takes no more: what is left of the frame it cut goes out
//! ahead of anything else, and so does what is left of its field block.

use std::{
    collections::{BTreeMap, VecDeque},
    convert::Infallible,
    io::IoSlice,
    mem,
    sync::LazyLock,
};

use kawa::{
    AsBuffer, Block, Buffer, Kawa, OutBlock, Pair, ParsingErrorKind, ParsingPhase, StatusLine,
    Store,
    edit::{HeaderEdit, HeaderEditMode, edit_response_head, insert_headers, remove_headers},
    field::is_trailer_forbidden_field,
    h1::{
        self, ParserCallbacks,
        connection::{keeps_connection_line, lists_field, strip_connection_nominated_fields},
        framing::{
            drop_bodiless_response_framing, drop_bodiless_transfer_encoding, drop_chunked_framing,
            drop_length_framed_trailers, end_at_close,
        },
        trailers::{filter_new_trailers, reads_as_request_line},
    },
    h2::{
        body::{broken_content_length, discard_data, end_body, push_data},
        converter::{ConverterEvent, H2ConverterPass},
        header_block::HeaderBlockAccumulator,
        headers::{
            FieldBlockError, FieldBlockLimits, FieldBlockReport, RejectReason, decode_head,
            decode_trailers,
        },
        hpack::{Decoder, Encoder},
        parser::{self, H2Error, ParserErrorKind, PriorityPart},
        serializer,
        settings::{H2Settings, MAX_HEADER_LIST_SIZE},
        transmit,
    },
    repr::Slice,
    response,
};
use moonpool_walk::{Cx, Model, Phase, Rng, Walk, sometimes};
use sozu_sim::{
    Campaign, Text,
    draft::{self, Draft, place_of, stream_id},
    http1::{self, Kind},
    http2::{self, Content, End, Error, Frame, Limits, Priority, Reader, Why},
    message::{self, Field, Message, Start},
};

/// `SOZU_KAWA_H2_SIM_SEED`, `SOZU_KAWA_H2_SIM_SEEDS` and
/// `SOZU_KAWA_H2_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "KAWA_H2",
    seeds: 1024,
    steps: 400,
};

/// Whether the HTTP/1.1 parser takes the bytes 0xA0 to 0xFF, as
/// `crates/testing/sim/tests/kawa_h1_walk.rs` asks it.
static TOLERANT: LazyLock<bool> = LazyLock::new(|| {
    let mut kawa = empty(Kind::Request, 32);
    fill(&mut kawa, b"GET /\xFF HTTP/1.1\r\n\r\n");
    h1::parse(&mut kawa, &mut h1::NoCallbacks);
    kawa.is_terminated()
});

const TABLE_SIZE: u16 = 1;
const INITIAL_WINDOW: u16 = 4;
const FRAME_SIZE: u16 = 5;

const LONG_BLOCK: &str = "kawa writes a field block in several frames";
const CUT_BLOCK: &str = "a write stops between two frames of a field block";
const CUT_FRAME: &str = "a write stops inside a frame";
const LOST_BLOCK: &str = "a field block is dropped before it leaves";
const LOST_DATA: &str = "data is dropped before it leaves";
const TOO_LONG: &str = "a field block is too long to be written";
const NO_WINDOW: &str = "data waits for a window";
const BELOW_ZERO: &str = "a setting takes a window below zero";
const YIELDS: &str = "a message lets another one go after a frame of data";
const TWO_UPDATES: &str = "a field block opens with two size updates";
const NEVER_OPENED: &str = "a request is given up before any of it left";
const RESET: &str = "a message that started to leave ends with RST_STREAM";
const TOO_LATE: &str = "a message is given up once its end left";
const TRAILERS_WAIT: &str = "the trailers of HTTP/1.1 wait for their end";
const FULL: &str = "trailers come behind a full buffer";
const NO_TRAILER: &str = "a message ends with trailers of which none is left";
const HIDDEN_REQUEST: &str = "a trailer that makes a request line is taken out";
const MANY_TRAILERS: &str = "trailers go over a limit";
const REPLACED: &str = "an interim head takes the place of another";
const BEHIND: &str = "a response comes behind an interim head that is leaving";
const CONTINUE: &str = "a 100 comes back in place of another interim head";
const CLOSED_BEHIND: &str = "a server closes while an interim head hides its response";
const EMPTY_LENGTH: &str = "kawa says that a message has no body";
const CHUNKED: &str = "kawa frames a body in chunks";
const LOST_TRAILERS: &str = "HTTP/1.1 has no place for trailers";
const LOST_CHUNKS: &str = "HTTP/1.0 has no place for chunks";
const LOST_INTERIM: &str = "HTTP/1.0 has no place for an interim head";
const DISCARDED: &str = "a response to HEAD has a body, which is discarded";
const NO_LENGTH: &str = "a Content-Length is removed from a head that has none";
const HOST_ALONE: &str = "a Host says where a request goes";
const TWO_HOSTS: &str = "a request with two Host is refused";
const EDITS_WAIT: &str = "edits wait behind an interim head";
const TRAILERS_THERE: &str = "a head is edited in front of its trailers";
const NO_ROOM: &str = "a head is larger than the room there is";
const WAITS_FOR_ROOM: &str = "a DATA frame waits for room";
const LAST_CHUNK_IN_FRONT: &str = "the last chunk takes the room of trailers";
const DAMAGED: &str = "a field block does not read";
const LEFT: &str = "the field block of a message given up is read";
const REFUSALS: [(Why, &str); 15] = [
    (Why::Pseudo, "a pseudo-header is refused"),
    (Why::Method, "a method is refused"),
    (Why::Scheme, "a scheme is refused"),
    (Why::Path, "a path is refused"),
    (Why::Status, "a status is refused"),
    (Why::Name, "the name of a field is refused"),
    (Why::Value, "the value of a field is refused"),
    (Why::Connection, "a field of the connection is refused"),
    (Why::Host, "a Host is refused"),
    (Why::Length, "a Content-Length is refused"),
    (
        Why::Interim,
        "an interim head that ends its stream is refused",
    ),
    (Why::Body, "data that has no place is refused"),
    (
        Why::Trailers,
        "trailers that do not end their stream are refused",
    ),
    (Why::TooLarge, "a field block is too large"),
    (Why::TooMany, "a field block has too many fields"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// Read a frame that belongs to no connection, and write another one.
    Frame,
    /// Read one octet, a few, or all that there is room for.
    ReadOne,
    ReadSome,
    ReadAll,
    /// Write one octet, a few, or all that can leave.
    WriteOne,
    WriteSome,
    WriteAll,
    /// The receiver opens a window.
    Credit,
    /// It changes its settings.
    Settings,
    /// It asks whether the proxy is still there, whose answer may go out between
    /// two frames of a message.
    Ping,
    /// It gives up a message.
    Cancel,
    /// The proxy gives one up, as when a timer fires.
    Abandon,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Connected {
        kind: Kind,
        source: &'static str,
        sink: &'static str,
        capacities: Vec<usize>,
        /// Which clients speak HTTP/1.0.
        http10: Vec<bool>,
    },
    /// What an HTTP/1.1 connection will carry.
    Sends(u32, Text),
    /// What the HTTP/2 connection will.
    Frames(Vec<Frame>),
    /// What the operator changes in the heads of a message.
    Edits(u32, Vec<(HeaderEditMode, Text, Text)>),
    Read(usize),
    Wrote(usize),
    Credit(u32, u32),
    Settings(Vec<(u16, u32)>),
    Refused(u32, H2Error, Vec<RejectReason>),
    GivenUp(u32, H2Error),
    Cancelled(u32),
    SourceClosed,
}

/// Read a frame with `kawa`, and say what it found there as the reader would.
fn read_frame(frame: &Frame, limit: usize) -> Result<(parser::Frame, Content), Error> {
    let mut wire = Vec::new();
    frame.write(&mut wire);
    let limit = u32::try_from(limit).expect("24 bits");
    let (payload, header) = parser::frame_header(&wire, limit).map_err(error_of)?;
    assert_eq!(header.payload_len as usize, payload.len());
    assert_eq!(
        (header.flags, header.stream_id),
        (frame.flags, frame.stream)
    );
    let (rest, read) = parser::frame_body(payload, &header).map_err(error_of)?;
    assert!(rest.is_empty(), "{read:?} leaves {rest:?}");
    let content = content_of(&read, frame);
    Ok((read, content))
}

fn error_of(error: nom::Err<parser::ParserError<'_>>) -> Error {
    let kind = match error {
        nom::Err::Error(error) | nom::Err::Failure(error) => error.kind,
        nom::Err::Incomplete(needed) => panic!("a whole frame came, and {needed:?} is needed"),
    };
    match kind {
        ParserErrorKind::H2(H2Error::ProtocolError) => Error::Protocol,
        ParserErrorKind::H2(H2Error::FrameSizeError) | ParserErrorKind::Nom(_) => Error::FrameSize,
        kind => panic!("a frame is refused with {kind:?}"),
    }
}

/// What `kawa` read in `frame`, as the reader says it.
fn content_of(read: &parser::Frame, frame: &Frame) -> Content {
    let place = |slice: &Slice| {
        let start = usize::try_from(slice.start).expect("32 bits");
        start..start + slice.len()
    };
    let on_stream = |stream: u32| assert_eq!(stream, frame.stream, "the stream of {read:?}");
    let has = |flag: u8, is_set: bool| assert_eq!(is_set, frame.has(flag), "a flag of {read:?}");
    match read {
        parser::Frame::Data(data) => {
            on_stream(data.stream_id);
            has(http2::END_STREAM, data.end_stream);
            Content::Data(place(&data.payload))
        }
        parser::Frame::Headers(headers) => {
            on_stream(headers.stream_id);
            has(http2::END_STREAM, headers.end_stream);
            has(http2::END_HEADERS, headers.end_headers);
            Content::Headers {
                priority: headers.priority.as_ref().map(priority_of),
                fragment: place(&headers.header_block_fragment),
            }
        }
        parser::Frame::Priority(priority) => {
            on_stream(priority.stream_id);
            Content::Priority(priority_of(&priority.inner))
        }
        parser::Frame::RstStream(reset) => {
            on_stream(reset.stream_id);
            Content::Reset(reset.error_code)
        }
        parser::Frame::Settings(settings) => {
            has(http2::ACK, settings.ack);
            let settings = settings.settings.iter();
            Content::Settings(settings.map(|one| (one.identifier, one.value)).collect())
        }
        parser::Frame::PushPromise(_) => panic!("nobody asked for a PUSH_PROMISE"),
        parser::Frame::Ping(ping) => {
            has(http2::ACK, ping.ack);
            assert_eq!(ping.payload, frame.payload[..], "the payload of a PING");
            Content::Ping(0..8)
        }
        parser::Frame::GoAway(goaway) => Content::GoAway {
            last: goaway.last_stream_id,
            code: goaway.error_code,
            debug: place(&goaway.additional_debug_data),
        },
        parser::Frame::WindowUpdate(update) => {
            on_stream(update.stream_id);
            Content::WindowUpdate(update.increment)
        }
        parser::Frame::Continuation(_) => Content::Continuation,
        parser::Frame::PriorityUpdate(update) => {
            let value = 4..frame.payload.len();
            assert_eq!(update.priority_field_value, frame.payload[value.clone()]);
            Content::PriorityUpdate {
                stream: update.prioritized_stream_id,
                value,
            }
        }
        parser::Frame::Unknown(kind) => {
            assert_eq!(*kind, frame.kind);
            Content::Unknown
        }
    }
}

fn priority_of(part: &PriorityPart) -> Priority {
    match part {
        PriorityPart::Rfc7540 {
            stream_dependency,
            weight,
        } => Priority {
            is_exclusive: stream_dependency.exclusive,
            parent: stream_dependency.stream_id,
            weight: *weight,
        },
        part => panic!("a frame says {part:?}"),
    }
}

/// Read a frame of any kind, then write one.
fn check_frame(rng: &mut Rng) {
    let frame = draft::draw_frame(rng);
    let length = frame.payload.len();
    let limit = length.saturating_sub(usize::from(rng.chance(1, 8)));
    let expected = match length > limit {
        true => Err(Error::FrameSize),
        false => frame.content(),
    };
    let read = read_frame(&frame, limit).map(|(_, content)| content);
    assert_eq!(read, expected, "{frame:?}");

    let mut number = || u32::try_from(rng.below(1 << 32)).expect("32 bits");
    let (stream, number) = (number(), number());
    let low = |number: u32| number & !(1 << 31);
    let error = H2Error::try_from(number % 14).expect("RFC 9113 §7 has 14 of them");
    let ping = draft::draw_octets(8, rng);
    let settings = H2Settings {
        settings_header_table_size: number,
        settings_enable_push: number % 2 == 1,
        settings_initial_window_size: low(number),
        settings_no_rfc7540_priorities: number % 3 == 1,
        ..H2Settings::default()
    };
    let mut buffer = [0; 80];
    let room = rng.index(buffer.len() + 1).unwrap_or_default();
    let space = &mut buffer[..room];
    let (written, expected) = match rng.below(5) {
        0 => {
            let content = Content::Reset(number % 14);
            let frame = (http2::RST_STREAM, 0, low(stream), content);
            (serializer::gen_rst_stream(space, stream, error), frame)
        }
        1 => {
            let content = Content::WindowUpdate(low(number));
            let frame = (http2::WINDOW_UPDATE, 0, low(stream), content);
            (serializer::gen_window_update(space, stream, number), frame)
        }
        2 => {
            let content = Content::GoAway {
                last: low(stream),
                code: number % 14,
                debug: 8..8,
            };
            let frame = (http2::GOAWAY, 0, 0, content);
            (serializer::gen_goaway(space, stream, error), frame)
        }
        3 => {
            let frame = (http2::PING, http2::ACK, 0, Content::Ping(0..8));
            (serializer::gen_ping_acknowledgement(space, &ping), frame)
        }
        _ => {
            let content = Content::Settings(vec![
                (1, settings.settings_header_table_size),
                (2, u32::from(settings.settings_enable_push)),
                (3, settings.settings_max_concurrent_streams),
                (4, settings.settings_initial_window_size),
                (5, settings.settings_max_frame_size),
                (6, settings.settings_max_header_list_size),
                (8, u32::from(settings.settings_enable_connect_protocol)),
                (9, u32::from(settings.settings_no_rfc7540_priorities)),
            ]);
            let frame = (http2::SETTINGS, 0, 0, content);
            (serializer::gen_settings(space, &settings), frame)
        }
    };
    let needed = match expected.0 {
        http2::RST_STREAM | http2::WINDOW_UPDATE => 9 + 4,
        http2::SETTINGS => 9 + 8 * 6,
        _ => 9 + 8,
    };
    let size = written.map(|(rest, size)| (rest.len(), size)).ok();
    let is_there = room >= needed;
    assert_eq!(size, is_there.then(|| (room - needed, needed)), "in {room}");
    if is_there {
        let (frame, length) = Frame::read(&buffer[..needed]).expect("a whole frame");
        let content = frame.content().expect("a frame that is right");
        let is_ping = content == Content::Ping(0..8);
        assert_eq!((frame.kind, frame.flags, frame.stream, content), expected);
        assert_eq!(length, needed);
        assert!(!is_ping || frame.payload[..] == ping[..], "another PING");
    }
}

/// A buffer that can be looked at without borrowing its message.
#[derive(Clone)]
struct Memory(Vec<u8>);

impl AsBuffer for Memory {
    fn as_buffer(&self) -> &[u8] {
        &self.0
    }
    fn as_mut_buffer(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

fn empty(kind: Kind, capacity: usize) -> Kawa<Memory> {
    let kind = match kind {
        Kind::Request => kawa::Kind::Request,
        Kind::Response => kawa::Kind::Response,
    };
    Kawa::new(kind, Buffer::new(Memory(vec![b'~'; capacity])))
}

fn fill(kawa: &mut Kawa<Memory>, octets: &[u8]) {
    kawa.storage.space()[..octets.len()].copy_from_slice(octets);
    kawa.storage.fill(octets.len());
}

/// What `kawa` converted, and has yet to write.
fn converted(kawa: &Kawa<Memory>) -> Vec<u8> {
    let mut converted = Vec::new();
    for block in &kawa.out {
        if let OutBlock::Store(store) = block {
            converted.extend_from_slice(store.data(kawa.storage.buffer()));
        }
    }
    converted
}

/// What the proxy does to a head before it forwards it (RFC 9110 §7.6.1), and
/// what only it knows: whether the message answers a HEAD.
struct OnHead {
    answers_head: bool,
}

impl ParserCallbacks<Memory> for OnHead {
    fn on_headers(&mut self, kawa: &mut Kawa<Memory>) {
        let is_own = |option: &[u8]| {
            let own: [&[u8]; 3] = [b"close", b"keep-alive", b"upgrade"];
            own.iter().any(|own| own.eq_ignore_ascii_case(option))
        };
        if lists_field(kawa, b"connection", |options| {
            !keeps_connection_line(options, is_own)
        }) {
            strip_connection_nominated_fields(kawa, is_own);
        }
        if self.answers_head {
            kawa.parsing_phase = ParsingPhase::Terminated;
        }
    }
}

/// Whether the proxy takes this trailer out of a request, as
/// `HttpContext::filter_request_trailers` does
/// (`crates/lib/src/protocol/kawa_h1/editor.rs`).
fn is_kept_out(name: &[u8], value: &[u8]) -> bool {
    is_trailer_forbidden_field(name) || reads_as_request_line(value)
}

/// One message, on its way through the proxy.
struct Stream {
    id: u32,
    answers_head: bool,
    kawa: Kawa<Memory>,
    /// What its own HTTP/1.1 connection carries, how much of that was read, and
    /// whether the end that sends closed it.
    wire: Vec<u8>,
    read: usize,
    is_closed: bool,
    /// How many octets of content its DATA frames brought, and how many of them
    /// brought none and did not leave again.
    received: usize,
    empty_frames: usize,
    /// How many octets of body the receiver takes.
    window: i32,
    /// What left on its own HTTP/1.1 connection, and whether the client there
    /// speaks HTTP/1.0.
    written: Vec<u8>,
    is_http10: bool,
    /// Whether nothing more leaves of it.
    is_over: bool,
    /// Whether the receiver gave it up.
    is_cancelled: bool,
    /// Why the proxy did, and whether it wrote so.
    failure: Option<H2Error>,
    is_reset: bool,
    /// Whether it may fail though nothing is wrong in it.
    is_excused: bool,
    /// What the operator changes in its heads, and what of it is still to be
    /// done.
    edits: Vec<HeaderEdit>,
    edits_left: Vec<HeaderEdit>,
    /// Whether its END_STREAM came, on HTTP/2.
    has_ended: bool,
    /// How many trailer sections were taken out of it.
    lost_trailers: usize,
    /// Whether something happened to it since it was checked.
    is_touched: bool,
}

impl Stream {
    fn new(draft: &Draft, at: usize, kawa: Kawa<Memory>, wire: Vec<u8>, window: i32) -> Self {
        Stream {
            id: stream_id(at),
            answers_head: draft.answers_head,
            kawa,
            wire,
            read: 0,
            is_closed: false,
            received: 0,
            empty_frames: 0,
            window,
            written: Vec::new(),
            is_http10: false,
            is_over: false,
            is_cancelled: false,
            failure: None,
            is_reset: false,
            is_excused: false,
            edits: Vec::new(),
            edits_left: Vec::new(),
            has_ended: false,
            lost_trailers: 0,
            is_touched: true,
        }
    }

    fn is_open(&self) -> bool {
        !self.is_over && self.failure.is_none()
    }

    /// Whether `kawa` could not read its HTTP/1.1, which nobody knows yet.
    fn is_broken(&self) -> bool {
        self.kawa.is_error() && self.failure.is_none()
    }

    /// Whether its response has no body, whatever its head says.
    fn has_no_body(&self) -> bool {
        let code = match self.kawa.detached.status_line {
            StatusLine::Response { code, .. } => code,
            _ => 0,
        };
        self.answers_head || response::status_has_no_content(code)
    }

    /// Read the storage as HTTP/1.1, as `ConnectionH1::handle_read` does
    /// (`crates/lib/src/protocol/mux/h1.rs`).
    fn parse(&mut self) {
        let kawa = &mut self.kawa;
        let blocks = kawa.blocks.len();
        let answers_head = self.answers_head;
        h1::parse(kawa, &mut OnHead { answers_head });
        if kawa.kind == kawa::Kind::Request {
            filter_new_trailers(kawa, blocks, is_kept_out);
        }
        if response::holds_interim_head(kawa) {
            for block in &mut kawa.blocks {
                if let Block::Flags(flags) = block {
                    flags.end_stream = false;
                    flags.end_body = false;
                }
            }
        }
    }

    /// Read a field block, as `ConnectionH2::handle_headers_frame` does
    /// (`crates/lib/src/protocol/mux/h2.rs`).
    fn read_block(
        &mut self,
        decoder: &mut Decoder,
        block: &[u8],
        ends: bool,
        limits: FieldBlockLimits,
    ) -> Verdict {
        let kawa = &mut self.kawa;
        let is_behind = kawa.is_terminated() && response::holds_interim_head(kawa);
        sometimes!(is_behind && !kawa.blocks.is_empty(), REPLACED);
        sometimes!(is_behind && kawa.blocks.is_empty(), BEHIND);
        let held_continue = response::holds_unencoded_continue(kawa);
        let is_alone = is_behind && kawa.out.is_empty();
        let is_head = response::reopen_behind_interim_head(kawa) || kawa.is_initial();
        let room = kawa.storage.available_space();
        assert!(!is_alone || room == kawa.storage.capacity(), "its room");
        let (report, status) = if is_head {
            let answers_head = self.answers_head;
            let mut on_head = OnHead { answers_head };
            decode_head(decoder, kawa, block, ends, limits, &mut on_head)
        } else {
            sometimes!(room == 0, FULL);
            let elide = |kind, name: &[u8], value: &[u8]| {
                kind == kawa::Kind::Request && is_kept_out(name, value)
            };
            decode_trailers(decoder, kawa, block, ends, limits, elide)
        };
        let mut code = status.as_ref().err().map(FieldBlockError::code);
        if status.is_ok() && held_continue && response::holds_interim_head(kawa) {
            sometimes!(true, CONTINUE);
            response::requeue_continue(kawa);
        }
        let length = self.kawa.body_size;
        if status.is_ok()
            && ends
            && !is_head
            && !self.has_no_body()
            && broken_content_length(length, self.received, true).is_some()
        {
            code = Some(H2Error::ProtocolError);
        }
        self.has_ended |= ends;
        Verdict {
            is_head,
            room,
            report,
            is_fatal: status.is_err_and(|error| error.is_connection_error()),
            code,
        }
    }

    /// Change the head that is about to be converted as the operator asks. That
    /// of a request changes once it is routed, as in
    /// `apply_request_rewrites_and_headers`
    /// (`crates/lib/src/protocol/mux/router.rs`).
    fn edit(&mut self) {
        let kawa = &mut self.kawa;
        let edits = &mut self.edits_left;
        if edits.is_empty() {
            return;
        }
        let ends = |block: &&Block| matches!(block, Block::Flags(flags) if flags.end_header);
        let sections = kawa.blocks.iter().filter(ends).count();
        sometimes!(sections > 1, TRAILERS_THERE);
        if kawa.kind == kawa::Kind::Response {
            edit_response_head(kawa, edits);
            sometimes!(sections > 0 && !edits.is_empty(), EDITS_WAIT);
            return;
        }
        let edits = mem::take(edits);
        remove_headers(kawa, |name| {
            let mut removed = edits.iter().filter(|edit| edit.val.is_empty());
            removed.any(|edit| edit.key.eq_ignore_ascii_case(name))
        });
        let added = edits.iter().filter(|edit| !edit.val.is_empty());
        let added = added.map(|edit| Pair {
            key: Store::from_slice(&edit.key),
            val: Store::from_slice(&edit.val),
        });
        insert_headers(kawa, added.collect());
    }

    /// Once all that was prepared left: an interim head makes room for the head
    /// behind it, and anything else that ended is over.
    fn settle(&mut self) {
        let is_http1 = !self.wire.is_empty();
        if self.failure.is_some() {
            self.is_over = self.is_reset;
        } else if !self.kawa.is_terminated() || !self.kawa.is_completed() {
            // More comes, or waits for a window.
        } else if response::holds_interim_head(&self.kawa) {
            self.kawa.clear();
            if is_http1 {
                self.parse();
            }
        } else {
            // A request without a body is terminated at its head, and its stream
            // ends later.
            let is_response = self.kawa.kind == kawa::Kind::Response;
            self.is_over = is_http1 || is_response || self.has_ended;
        }
    }
}

/// What a field block came to.
#[derive(Debug)]
struct Verdict {
    /// Whether it is a head, and the room that this one had.
    is_head: bool,
    room: usize,
    report: FieldBlockReport,
    /// Whether the connection ends there.
    is_fatal: bool,
    /// Why the message does, if so.
    code: Option<H2Error>,
}

impl Verdict {
    /// Hold it to what a reader found in the same block, which took these
    /// `fields` out of it. Answers whether nothing but its size is wrong.
    fn check(&self, fields: &[Field], result: Result<(), Error>, why: Option<Why>) -> bool {
        let is_damaged = result == Err(Error::Compression);
        assert_eq!(self.is_fatal, is_damaged, "{self:?} in {fields:?}");
        if is_damaged {
            assert_eq!(self.code, Some(H2Error::CompressionError));
            return false;
        }
        assert_eq!(result, Ok(()), "{self:?} in {fields:?}");
        let is_refused = self.code.is_some();
        assert!(self.report.rejected.is_empty() || is_refused, "{self:?}");
        let is_large = matches!(why, Some(Why::TooLarge | Why::TooMany));
        let is_calmed = self.code == Some(H2Error::EnhanceYourCalm);
        assert!(is_large || !is_calmed, "{self:?} for {why:?}");
        assert!(is_refused || why.is_none(), "{why:?} in {fields:?}");
        let has = |wanted| fields.iter().any(|(name, _)| name.is(wanted));
        let is_host_alone = has(":method") && has("host") && !has(":authority");
        sometimes!(is_host_alone && !is_refused, HOST_ALONE);
        let hosts = fields.iter().filter(|(name, _)| name.is("host")).count();
        sometimes!(why == Some(Why::Host) && hosts > 1, TWO_HOSTS);

        let is_wrong_alone = is_refused && why.is_none();
        if is_wrong_alone {
            let size: usize = fields
                .iter()
                .map(|(name, value)| name.len() + value.len())
                .sum();
            assert_eq!(self.report.rejected, [RejectReason::OversizedPseudoValue]);
            assert!(self.is_head && size > self.room, "{self:?} in {fields:?}");
            sometimes!(true, NO_ROOM);
        }
        is_wrong_alone
    }
}

/// The HTTP/2 connection that messages come on.
struct Inbound {
    /// All that the other end sends, what was read of it, and where the frame
    /// that is being read starts.
    wire: Vec<u8>,
    read: usize,
    start: usize,
    limits: FieldBlockLimits,
    decoder: Decoder,
    /// The field block that is being read, and whether it ends its stream.
    blocks: HeaderBlockAccumulator,
    block_ends: bool,
    is_closed: bool,
    /// What a reader has of the same frames.
    reader: Reader,
}

impl Inbound {
    fn new(kind: Kind, drafts: &[Draft], frames: &[Frame], rng: &mut Rng) -> Self {
        let mut wire = Vec::new();
        for frame in frames {
            frame.write(&mut wire);
        }
        let limits = match rng.below(4) {
            0 => FieldBlockLimits {
                max_list_size: 200 + rng.index(400).unwrap_or_default(),
                max_fields: 6 + rng.index(10).unwrap_or_default(),
            },
            _ => FieldBlockLimits {
                max_list_size: 65536,
                max_fields: 128,
            },
        };
        Inbound {
            wire,
            read: 0,
            start: 0,
            limits,
            decoder: Decoder::new(),
            blocks: HeaderBlockAccumulator::new(),
            block_ends: false,
            is_closed: false,
            reader: reader(kind, drafts, limits.max_list_size, limits.max_fields),
        }
    }

    /// Whether the message of this stream was given up.
    fn is_left(&self, stream: u32) -> bool {
        let known = self.reader.streams.get(&stream);
        known.is_some_and(|known| known.is_left)
    }

    /// Why a reader refuses the message of this stream, if it does.
    fn refusal(&self, stream: u32) -> Option<Why> {
        let refused = match self.reader.streams[&stream].end {
            Some(End::Refused(why)) => Some(why),
            _ => None,
        };
        for (why, site) in REFUSALS {
            sometimes!(refused == Some(why), site);
        }
        refused
    }
}

/// A reader that expects the messages of `drafts`, and knows which ones answer a
/// HEAD.
fn reader(kind: Kind, drafts: &[Draft], size: usize, fields: usize) -> Reader {
    let mut reader = Reader::new(kind, Limits { size, fields });
    for (at, draft) in drafts.iter().enumerate() {
        let stream = reader.streams.entry(stream_id(at)).or_default();
        stream.answers_head = draft.answers_head;
    }
    reader
}

/// The HTTP/2 connection that messages leave on.
struct Outbound {
    encoder: Encoder,
    /// What one pass leaves to the next one, to allocate less.
    buffers: (Vec<u8>, Vec<u8>, Vec<u8>),
    /// The size of the table that the next field block has to tell.
    owed: Option<u32>,
    window: i32,
    initial_window: i32,
    frame_size: usize,
    /// What goes out ahead of any message: the frames of the connection, and the
    /// rest of one that a write cut.
    queue: Vec<u8>,
    /// The message whose frames wait for the socket.
    parked: Option<usize>,
    slices: Vec<IoSlice<'static>>,
    /// The settings that came while one was.
    settings: VecDeque<Vec<(u16, u32)>>,
    receiver: Receiver,
}

/// The other end of it.
struct Receiver {
    reader: Reader,
    inbox: Vec<u8>,
    window: i64,
    windows: BTreeMap<u32, i64>,
    initial_window: i64,
    frame_size: usize,
    /// What it asked, until the proxy says that it knows.
    settings: VecDeque<Vec<(u16, u32)>>,
    pings: VecDeque<Vec<u8>>,
}

impl Outbound {
    fn new(kind: Kind, drafts: &[Draft], initial_window: i32, rng: &mut Rng) -> Self {
        let window = draw_window(rng);
        let frame_size = draw_frame_size(rng);
        let windows = (0..drafts.len()).map(|at| (stream_id(at), i64::from(initial_window)));
        let known = match kind {
            // A server knows nothing of a request before its head comes.
            Kind::Request => &[],
            Kind::Response => drafts,
        };
        Outbound {
            encoder: Encoder::new(),
            buffers: Default::default(),
            owed: None,
            window,
            initial_window,
            frame_size,
            queue: Vec::new(),
            parked: None,
            slices: Vec::new(),
            settings: VecDeque::new(),
            receiver: Receiver {
                reader: reader(kind, known, 1 << 20, 1000),
                inbox: Vec::new(),
                window: i64::from(window),
                windows: windows.collect(),
                initial_window: i64::from(initial_window),
                frame_size,
                settings: VecDeque::new(),
                pings: VecDeque::new(),
            },
        }
    }

    /// The settings of the receiver, once nothing that was written under the
    /// ones before them waits: the acknowledgement goes out behind.
    fn apply_settings(&mut self, streams: &mut [Stream]) {
        while let Some(settings) = self.settings.pop_front() {
            for (name, value) in settings {
                match name {
                    TABLE_SIZE => {
                        self.encoder.change_max_table_size(value as usize);
                        self.owed = Some(value);
                    }
                    INITIAL_WINDOW => {
                        let window = i32::try_from(value).expect("31 bits");
                        for stream in &mut *streams {
                            stream.window += window - self.initial_window;
                            sometimes!(stream.window < 0, BELOW_ZERO);
                        }
                        self.initial_window = window;
                    }
                    _ => self.frame_size = value as usize,
                }
            }
            self.queue.extend(serializer::SETTINGS_ACKNOWLEDGEMENT);
        }
    }

    /// Convert what can leave of a message. `peers` is how many others wait for
    /// their turn, if it lets them go between two frames.
    fn prepare(&mut self, pass: &mut H2ConverterPass, stream: &mut Stream, peers: Option<usize>) {
        assert!(stream.kawa.out.is_empty(), "what it had queued left");
        let window = stream.window.min(self.window);
        let mut converter = pass.converter(
            &mut self.encoder,
            stream.id,
            window,
            peers.is_some(),
            peers.unwrap_or(1),
        );
        stream.kawa.prepare(&mut converter);
        let mut events = Vec::new();
        let left = pass.reclaim(converter, &mut events);
        stream.window -= window - left;
        self.window -= window - left;
        let yields = peers.is_some_and(|peers| peers > 1);
        let frames = check_converted(&stream.kawa, &events, window - left, yields);
        // A receiver may take many of these for an attack (RFC 9113 §10.5).
        let is_useless = |frame: &&Frame| {
            frame.kind == http2::DATA && frame.payload.is_empty() && !frame.has(http2::END_STREAM)
        };
        let useless = frames.iter().filter(is_useless).count();
        let came = stream.empty_frames;
        assert!(useless <= came, "{useless} empty DATA frames, for {came}");
        stream.empty_frames -= useless;
        // Nothing waits that could leave, but for trailers without their end.
        let next = stream.kawa.blocks.front();
        let can_leave = left > 0 && !matches!(next, None | Some(Block::Header(_)));
        assert!(
            !can_leave || yields,
            "{next:?} waits with a window of {left}"
        );
    }

    /// Write what the connection has queued, then `stream`, while the socket has
    /// room, as `H2Shell::flush_stream_out` does
    /// (`crates/lib/src/protocol/mux/h2.rs`). Returns whether nothing is left.
    fn flush(&mut self, stream: &mut Stream, room: &mut usize) -> bool {
        loop {
            // SAFETY: neither the queue nor the message changes before
            // `confirm`, or the `clear` below, empties `slices`.
            let (prefix, offered) =
                unsafe { transmit::gather_after(&self.queue, &stream.kawa, &mut self.slices) };
            if offered == 0 {
                self.slices.clear();
                return true;
            }
            let taken = offered.min(*room);
            *room -= taken;
            let octets = self.slices.iter().flat_map(|slice| slice.iter());
            self.receiver.inbox.extend(octets.take(taken));
            let of_stream = taken.saturating_sub(prefix);
            let tail = match taken < offered {
                true => transmit::frame_tail(&self.slices[usize::from(prefix > 0)..], of_stream),
                false => 0,
            };
            transmit::confirm(&mut stream.kawa, &mut self.slices, of_stream);
            self.queue.drain(..taken.min(prefix));
            if tail > 0 {
                assert!(self.queue.is_empty(), "a cut frame comes behind the queue");
                let rest = converted(&stream.kawa);
                let is_between = tail >= 9 && rest[3] == http2::CONTINUATION;
                sometimes!(is_between, CUT_BLOCK);
                sometimes!(!is_between, CUT_FRAME);
                self.queue.extend(&rest[..tail]);
                stream.kawa.consume(tail);
            }
            if taken < offered {
                return false;
            }
        }
    }

    /// Drop what `stream` has queued, as `ConnectionH2::remove_dead_stream` does
    /// (`crates/lib/src/protocol/mux/h2.rs`).
    fn forget(&mut self, at: usize, stream: &mut Stream) {
        if self.parked == Some(at) {
            self.parked = None;
            if transmit::holds_header_frame(&stream.kawa) {
                sometimes!(true, LOST_BLOCK);
                let size = self.encoder.reset_table();
                self.owed = Some(u32::try_from(size).expect("32 bits"));
            }
            let octets = transmit::queued_data_payload(&stream.kawa);
            sometimes!(octets > 0, LOST_DATA);
            self.window += i32::try_from(octets).expect("within a window");
        }
        stream.kawa.out.clear();
        stream.kawa.blocks.clear();
    }
}

/// Hold what `kawa` has just converted, for which it took `credit` octets of the
/// window, to what the converter says of it. Returns the frames.
fn check_converted(
    kawa: &Kawa<Memory>,
    events: &[ConverterEvent],
    credit: i32,
    yields: bool,
) -> Vec<Frame> {
    let queued = converted(kawa);
    let mut frames = Vec::new();
    let mut from = 0;
    while let Some((frame, length)) = Frame::read(&queued[from..]) {
        from += length;
        frames.push(frame);
    }
    assert_eq!(from, queued.len(), "whole frames are queued");

    let of_kind = |kind: u8| frames.iter().filter(move |frame| frame.kind == kind);
    for (kind, event) in [
        (http2::DATA, ConverterEvent::DataFrame),
        (http2::HEADERS, ConverterEvent::HeadersFrame),
        (http2::CONTINUATION, ConverterEvent::ContinuationFrame),
    ] {
        let told = events.iter().filter(|told| **told == event).count();
        assert_eq!(told, of_kind(kind).count(), "{event:?}");
    }
    let octets: usize = of_kind(http2::DATA).map(|frame| frame.payload.len()).sum();
    assert_eq!(usize::try_from(credit), Ok(octets), "the window");
    assert_eq!(transmit::queued_data_payload(kawa), octets);
    let has_block = of_kind(http2::HEADERS).next().is_some();
    assert_eq!(transmit::holds_header_frame(kawa), has_block);
    sometimes!(of_kind(http2::CONTINUATION).next().is_some(), LONG_BLOCK);
    let waits = |event: &ConverterEvent| match event {
        ConverterEvent::WindowExhausted { window, pending } => {
            assert!(*window <= 0, "{window} octets could leave, of {pending}");
            true
        }
        _ => false,
    };
    sometimes!(events.iter().any(waits), NO_WINDOW);
    let ends = |block: &Block| matches!(block, Block::Flags(flags) if flags.end_stream);
    let is_left = kawa.blocks.front().is_some_and(ends);
    assert!(!is_left, "the end of a message takes no window, and waits");
    let is_wrong = |event: &ConverterEvent| {
        matches!(
            event,
            ConverterEvent::FieldBlockUnfinished { .. }
                | ConverterEvent::FrameNotWritten(_)
                | ConverterEvent::UnknownStatusLine
        )
    };
    assert!(!events.iter().any(is_wrong), "{events:?}");
    if yields {
        let last = of_kind(http2::DATA).next_back();
        let ends = last.is_some_and(|frame| frame.has(http2::END_STREAM));
        let count = of_kind(http2::DATA).count();
        assert!(count <= 1 + usize::from(ends), "{count} before it yields");
        sometimes!(!ends && !kawa.blocks.is_empty(), YIELDS);
    }
    frames
}

impl Receiver {
    fn read(&mut self) {
        while let Some((frame, length)) = Frame::read(&self.inbox) {
            self.inbox.drain(..length);
            let size = frame.payload.len();
            // A frame of any other kind is as long as its kind says.
            let is_cut = [http2::DATA, http2::HEADERS, http2::CONTINUATION].contains(&frame.kind);
            assert!(!is_cut || size <= self.frame_size, "{size} in {frame:?}");
            let is_known = frame.stream == 0 || self.reader.streams.contains_key(&frame.stream);
            assert!(is_known || frame.kind == http2::HEADERS, "{frame:?} opens");
            match frame.content().expect("a frame that is right") {
                Content::Data(_) if size > 0 => {
                    let size = i64::try_from(size).expect("24 bits");
                    let window = self.windows.get_mut(&frame.stream).expect("a stream");
                    let least = self.window.min(*window);
                    assert!(size <= least, "{size} octets in a window of {least}");
                    *window -= size;
                    self.window -= size;
                }
                Content::Settings(_) => {
                    let settings = self.settings.pop_front().expect("it asked for them");
                    self.apply(&settings);
                }
                Content::Ping(_) => {
                    let ping = self.pings.pop_front().expect("it sent one");
                    assert_eq!(frame.payload[..], ping[..], "the payload of a PING");
                }
                _ => {}
            }
            assert_eq!(self.reader.take(&frame), Ok(()), "for {frame:?}");
        }
    }

    fn apply(&mut self, settings: &[(u16, u32)]) {
        for (name, value) in settings {
            match *name {
                TABLE_SIZE => self.reader.table.demand(*value as usize),
                INITIAL_WINDOW => {
                    let window = i64::from(*value);
                    for left in self.windows.values_mut() {
                        *left += window - self.initial_window;
                    }
                    self.initial_window = window;
                }
                _ => self.frame_size = *value as usize,
            }
        }
    }
}

enum Source {
    Http1,
    Http2(Box<Inbound>),
}

impl Source {
    /// What comes next of a message is not kept.
    fn leave(&mut self, stream: u32) {
        if let Source::Http2(inbound) = self {
            inbound.reader.streams.entry(stream).or_default().is_left = true;
        }
    }

    fn http2(&self) -> &Inbound {
        match self {
            Source::Http2(inbound) => inbound,
            Source::Http1 => panic!("messages come on HTTP/1.1"),
        }
    }

    fn http2_mut(&mut self) -> &mut Inbound {
        match self {
            Source::Http2(inbound) => inbound,
            Source::Http1 => panic!("messages come on HTTP/1.1"),
        }
    }
}

enum Sink {
    Http1,
    Http2(Box<Outbound>),
}

impl Sink {
    fn http2_mut(&mut self) -> &mut Outbound {
        match self {
            Sink::Http2(outbound) => outbound,
            Sink::Http1 => panic!("messages leave on HTTP/1.1"),
        }
    }
}

struct Proxy {
    kind: Kind,
    source: Source,
    sink: Sink,
    streams: Vec<Stream>,
}

impl Proxy {
    fn connect(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        let kind = *rng
            .pick(&[Kind::Request, Kind::Response])
            .expect("not empty");
        let (from_http2, to_http2) = (rng.chance(1, 2), rng.chance(1, 2));
        let capacity = 60 + rng.index(700).unwrap_or_default();
        let count = 1 + rng.index(4).unwrap_or_default();
        let draft = |_| Draft::draw(kind, capacity, rng);
        let drafts: Vec<_> = (0..count).map(draft).collect();

        let rng = cx.rng();
        let mut wires = vec![Vec::new(); count];
        let mut capacities = vec![capacity; count];
        let mut frames = Vec::new();
        let source = if from_http2 {
            frames = draft::to_frames(&drafts, capacity, rng);
            Source::Http2(Box::new(Inbound::new(kind, &drafts, &frames, rng)))
        } else {
            let is_tight = rng.chance(1, 2);
            for (at, draft) in drafts.iter().enumerate() {
                let largest;
                (wires[at], largest) = draft.to_http1(rng);
                // `tests/kawa_h1_walk.rs` has some that are larger than that.
                capacities[at] = match is_tight {
                    true => largest,
                    false => largest.max(capacity),
                };
            }
            Source::Http1
        };
        let window = draw_window(rng);
        let sink = if to_http2 {
            Sink::Http2(Box::new(Outbound::new(kind, &drafts, window, rng)))
        } else {
            Sink::Http1
        };

        let mut is_http10 = |_| kind == Kind::Response && !to_http2 && rng.chance(1, 3);
        let http10: Vec<_> = (0..count).map(&mut is_http10).collect();

        let name = |is_http2| if is_http2 { "HTTP/2" } else { "HTTP/1.1" };
        cx.record(Event::Connected {
            kind,
            source: name(from_http2),
            sink: name(to_http2),
            capacities: capacities.clone(),
            http10: http10.clone(),
        });
        if from_http2 {
            cx.record(Event::Frames(frames));
        }
        let mut streams = Vec::new();
        for (at, (draft, wire)) in drafts.iter().zip(wires).enumerate() {
            if !from_http2 {
                cx.record(Event::Sends(stream_id(at), (&wire).into()));
            }
            let mut stream = Stream::new(draft, at, empty(kind, capacities[at]), wire, window);
            stream.is_http10 = http10[at];
            stream.edits = draw_edits(kind, cx.rng());
            let edits = stream.edits.iter();
            let edits = edits.map(|edit| (edit.mode, (&edit.key).into(), (&edit.val).into()));
            cx.record(Event::Edits(stream.id, edits.collect()));
            if to_http2 && cx.rng().chance(1, 32) {
                stream.edits.push(HeaderEdit {
                    key: b"x-large".to_vec(),
                    val: vec![b'~'; MAX_HEADER_LIST_SIZE],
                    mode: HeaderEditMode::Append,
                });
            }
            stream.edits_left = stream.edits.clone();
            streams.push(stream);
        }
        Proxy {
            kind,
            source,
            sink,
            streams,
        }
    }

    /// One of the messages that `can` accepts. All of them once the walk
    /// settles.
    fn choose(&self, cx: &mut Cx<'_, Self>, can: impl Fn(&Stream) -> bool) -> Vec<usize> {
        let all: Vec<_> = (0..self.streams.len())
            .filter(|at| can(&self.streams[*at]))
            .collect();
        match cx.phase() {
            Phase::Settle => all,
            _ => cx.rng().pick(&all).copied().into_iter().collect(),
        }
    }

    fn read(&mut self, limit: usize, cx: &mut Cx<'_, Self>) {
        if let Source::Http2(_) = self.source {
            self.read_http2(limit, cx);
            return;
        }
        for at in self.choose(cx, |stream| stream.is_open() && !stream.is_closed) {
            self.read_http1(at, limit, cx);
        }
    }

    fn read_http1(&mut self, at: usize, limit: usize, cx: &mut Cx<'_, Self>) {
        let stream = &mut self.streams[at];
        stream.is_touched = true;
        let kawa = &mut stream.kawa;
        let left = stream.wire.len() - stream.read;
        if left == 0 {
            self.close_http1(at, cx);
        } else if !kawa.is_terminated() {
            let is_stuck = kawa.out.is_empty() && kawa.storage.is_full();
            let in_trailers = kawa.parsing_phase == ParsingPhase::Trailers;
            let (start, first_of_use) = (kawa.storage.start, kawa.leftmost_ref());
            sometimes!(
                is_stuck && in_trailers && start == 0 && first_of_use > 0,
                LAST_CHUNK_IN_FRONT
            );
            kawa.make_room();
            let room = kawa.storage.available_space();
            assert!(
                !is_stuck || room == first_of_use,
                "no write makes more room"
            );
            let size = limit.min(left).min(kawa.storage.available_space());
            fill(kawa, &stream.wire[stream.read..stream.read + size]);
            stream.read += size;
            cx.record(Event::Read(size));
            stream.parse();
            if stream.is_broken() {
                self.give_up(at, H2Error::InternalError, cx);
            }
        }
        // What comes next is behind an interim head that has yet to leave.
    }

    /// The end that sends closed an HTTP/1.1 connection.
    fn close_http1(&mut self, at: usize, cx: &mut Cx<'_, Self>) {
        let stream = &mut self.streams[at];
        let kawa = &mut stream.kawa;
        if response::holds_bytes_behind_interim_head(kawa) {
            sometimes!(true, CLOSED_BEHIND);
            return;
        }
        stream.is_closed = true;
        cx.record(Event::SourceClosed);
        if response::holds_whole_response(kawa) {
            // It has nothing more to say.
        } else if response::awaits_final_head(kawa) || !kawa.is_main_phase() {
            self.give_up(at, H2Error::InternalError, cx);
        } else if !end_at_close(kawa) {
            // Only what is not converted goes, as `ConnectionH2::end_stream`
            // does (`crates/lib/src/protocol/mux/h2.rs`).
            kawa.blocks.clear();
            self.fail(at, H2Error::InternalError, cx);
        }
    }

    /// Read `limit` octets of the connection, or fewer: the payload of a DATA
    /// frame waits for room in the buffer of its message.
    fn read_http2(&mut self, limit: usize, cx: &mut Cx<'_, Self>) {
        let mut left = limit;
        while left > 0 && !self.source.http2().is_closed {
            let inbound = self.source.http2_mut();
            let (start, read) = (inbound.start, inbound.read);
            let Some((frame, length)) = Frame::read(&inbound.wire[start..]) else {
                self.close_http2(cx);
                return;
            };
            let (body, end) = (start + 9, start + length);
            let lands = frame.kind == http2::DATA && !inbound.is_left(frame.stream);
            let missing = if read < body { body - read } else { end - read };
            let size = left.min(missing);
            if lands && read >= body {
                let kawa = &mut self.streams[place_of(frame.stream)].kawa;
                let room = kawa.storage.available_space();
                sometimes!(room < missing, WAITS_FOR_ROOM);
                if room < missing {
                    return;
                }
                fill(kawa, &inbound.wire[read..read + size]);
            }
            inbound.read += size;
            left -= size;
            if inbound.read == end {
                inbound.start = end;
                cx.record(Event::Read(length));
                self.take_frame(&frame, lands, cx);
            }
        }
    }

    /// The end that sends closed the HTTP/2 connection, or broke it.
    fn close_http2(&mut self, cx: &mut Cx<'_, Self>) {
        cx.record(Event::SourceClosed);
        self.source.http2_mut().is_closed = true;
        for at in 0..self.streams.len() {
            let stream = &self.streams[at];
            let read = &self.source.http2().reader.streams[&stream.id];
            if stream.is_open() && !read.message.is_whole {
                self.give_up(at, H2Error::InternalError, cx);
            }
        }
    }

    /// Read a frame that came whole, as `ConnectionH2::handle_frame` does
    /// (`crates/lib/src/protocol/mux/h2.rs`).
    fn take_frame(&mut self, frame: &Frame, lands: bool, cx: &mut Cx<'_, Self>) {
        let (read, content) = read_frame(frame, 16384).expect("a frame that is right");
        assert_eq!(Ok(content), frame.content(), "{frame:?}");
        let inbound = self.source.http2_mut();
        match &read {
            parser::Frame::Headers(headers) => {
                let fragment = &headers.header_block_fragment;
                inbound.blocks.begin(fragment.data(&frame.payload));
                inbound.block_ends = headers.end_stream;
                if headers.end_headers {
                    return self.take_block(frame, cx);
                }
            }
            parser::Frame::Continuation(_) => {
                inbound.blocks.append(&frame.payload);
                if frame.has(http2::END_HEADERS) {
                    return self.take_block(frame, cx);
                }
            }
            _ => {}
        }
        assert_eq!(inbound.reader.take(frame), Ok(()), "for {frame:?}");
        match read {
            parser::Frame::Data(data) if lands => self.take_data(&data, frame.payload.len(), cx),
            parser::Frame::RstStream(reset) => {
                let at = place_of(reset.stream_id);
                if self.streams[at].is_open() {
                    self.give_up(at, H2Error::Cancel, cx);
                }
            }
            _ => {}
        }
    }

    /// A head or trailers, whose last frame is `frame`.
    fn take_block(&mut self, frame: &Frame, cx: &mut Cx<'_, Self>) {
        let id = frame.stream;
        let at = place_of(id);
        let inbound = self.source.http2_mut();
        let block = inbound.blocks.finish();
        let (fields, _) = inbound.reader.table.clone().read(&block);
        let is_left = inbound.is_left(id);
        let result = inbound.reader.take(frame);
        if is_left {
            // RFC 9113 §4.3: it changes the table all the same.
            sometimes!(true, LEFT);
            let decoded = inbound.decoder.decode_with_cb(&block, |_, _| {});
            assert_eq!(decoded.is_ok(), result.is_ok(), "{decoded:?} in {fields:?}");
        } else {
            let why = inbound.refusal(id);
            let Inbound {
                decoder,
                limits,
                block_ends,
                reader,
                ..
            } = inbound;
            let stream = &mut self.streams[at];
            stream.is_touched = true;
            let verdict = stream.read_block(decoder, &block, *block_ends, *limits);
            let is_over = matches!(why, Some(Why::TooLarge | Why::TooMany));
            sometimes!(is_over && !verdict.is_head, MANY_TRAILERS);
            stream.is_excused = verdict.check(&fields, result, why);
            if verdict.is_head && verdict.code.is_none() {
                let head = reader.streams[&id].message.heads.last().expect("just read");
                check_head(head, &fields, &verdict.report, &stream.kawa);
            }
            if let (false, Some(code)) = (verdict.is_fatal, verdict.code) {
                cx.record(Event::Refused(id, code, verdict.report.rejected));
                self.give_up(at, code, cx);
            }
        }
        if result.is_err() {
            sometimes!(true, DAMAGED);
            self.close_http2(cx);
        }
    }

    /// The payload of a DATA frame, `length` octets that its message holds behind
    /// what it parsed, as `ConnectionH2::handle_data_frame` reads it
    /// (`crates/lib/src/protocol/mux/h2.rs`).
    fn take_data(&mut self, data: &parser::Data, length: usize, cx: &mut Cx<'_, Self>) {
        let at = place_of(data.stream_id);
        let stream = &mut self.streams[at];
        stream.is_touched = true;
        let size = data.payload.len();
        stream.received += size;
        stream.empty_frames += usize::from(size == 0);
        let has_no_body = stream.has_no_body();
        let kawa = &mut stream.kawa;
        let is_refused = if response::awaits_final_head(kawa) {
            true
        } else if has_no_body {
            size > 0 && !stream.answers_head
        } else {
            broken_content_length(kawa.body_size, stream.received, data.end_stream).is_some()
        };
        let why = self.source.http2().refusal(data.stream_id);
        assert_eq!(is_refused, why.is_some(), "{why:?}");
        if is_refused {
            self.give_up(at, H2Error::ProtocolError, cx);
            return;
        }
        let room = kawa.storage.available_space();
        if stream.answers_head && size > 0 {
            sometimes!(true, DISCARDED);
            discard_data(kawa, length);
        } else {
            push_data(kawa, data.payload.clone(), length);
        }
        if stream.answers_head || size == 0 {
            // Nothing of it is kept. An empty buffer has all its room, and one
            // that was full may give back that of what left before, too.
            let least = match kawa.storage.is_empty() {
                true => kawa.storage.capacity(),
                false => room + length,
            };
            let room = kawa.storage.available_space();
            assert!(room >= least, "its room: {room}, and not {least}");
        }
        if data.end_stream {
            end_body(kawa);
            stream.has_ended = true;
        }
    }

    /// The proxy ends a message that did not end by itself, as
    /// `forcefully_terminate_answer` does
    /// (`crates/lib/src/protocol/mux/answers.rs`).
    fn give_up(&mut self, at: usize, code: H2Error, cx: &mut Cx<'_, Self>) {
        let stream = &mut self.streams[at];
        if let Sink::Http2(outbound) = &mut self.sink {
            outbound.forget(at, stream);
        }
        // The converter ends by itself what the parser refused.
        let is_refused = matches!(
            stream.kawa.parsing_phase,
            ParsingPhase::Error {
                kind: ParsingErrorKind::Consuming { .. },
                ..
            }
        );
        if !is_refused || cx.rng().chance(1, 2) {
            stream.kawa.parsing_phase.error(code.as_str().into());
        }
        self.fail(at, code, cx);
    }

    fn fail(&mut self, at: usize, code: H2Error, cx: &mut Cx<'_, Self>) {
        let stream = &mut self.streams[at];
        cx.record(Event::GivenUp(stream.id, code));
        stream.is_touched = true;
        stream.failure = Some(code);
        self.source.leave(stream.id);
        // The other version has nothing to say it with but the end of its
        // connection.
        stream.is_over = matches!(self.sink, Sink::Http1);
    }

    /// The receiver gives up a message, and says so with a RST_STREAM or by
    /// closing its connection.
    fn cancel(&mut self, cx: &mut Cx<'_, Self>) {
        for at in self.choose(cx, |stream| !stream.is_over) {
            let stream = &mut self.streams[at];
            if let Sink::Http2(outbound) = &mut self.sink {
                let Some(known) = outbound.receiver.reader.streams.get_mut(&stream.id) else {
                    // It has yet to hear of that request.
                    continue;
                };
                known.is_left = true;
                outbound.forget(at, stream);
            }
            cx.record(Event::Cancelled(stream.id));
            stream.is_touched = true;
            stream.is_over = true;
            stream.is_cancelled = true;
            self.source.leave(stream.id);
        }
    }

    fn write(&mut self, limit: usize, cx: &mut Cx<'_, Self>) {
        if let Sink::Http2(_) = self.sink {
            self.write_http2(limit, cx);
            return;
        }
        for at in self.choose(cx, |stream| !stream.is_over) {
            while self.write_http1(at, limit, cx) && limit == usize::MAX {}
        }
    }

    /// Write some of a message, as `ConnectionH1::poll_write_target` and
    /// `ConnectionH1::handle_write` do (`crates/lib/src/protocol/mux/h1.rs`).
    /// Returns whether something left, or was dropped in place of leaving.
    fn write_http1(&mut self, at: usize, limit: usize, cx: &mut Cx<'_, Self>) -> bool {
        let stream = &mut self.streams[at];
        if stream.is_over || !stream.kawa.is_main_phase() {
            return false;
        }
        stream.is_touched = true;
        let has_no_body = stream.has_no_body();
        stream.edit();
        let kawa = &mut stream.kawa;
        drop_bodiless_transfer_encoding(kawa);
        let mut lost = drop_length_framed_trailers(kawa);
        if has_no_body {
            lost |= drop_bodiless_response_framing(kawa);
        }
        sometimes!(lost, LOST_TRAILERS);
        stream.lost_trailers += usize::from(lost);
        let is_dropped = stream.is_http10 && response::holds_interim_head(kawa);
        sometimes!(is_dropped, LOST_INTERIM);
        if is_dropped {
            assert!(kawa.out.is_empty(), "some of it left");
            kawa.blocks.clear();
            kawa.detached.status_line.pop();
        } else if stream.is_http10 {
            let is_chunk = |block: &Block| matches!(block, Block::ChunkHeader(_));
            sometimes!(kawa.blocks.iter().any(is_chunk), LOST_CHUNKS);
            drop_chunked_framing(kawa);
        }
        kawa.prepare(&mut h1::BlockConverter);
        let mut slices = Vec::new();
        // SAFETY: the message does not change before `confirm` empties `slices`.
        let offered = unsafe { transmit::gather(kawa, &mut slices) };
        let size = offered.min(limit);
        let octets = slices.iter().flat_map(|slice| slice.iter());
        stream.written.extend(octets.take(size));
        transmit::confirm(kawa, &mut slices, size);
        cx.record(Event::Wrote(size));
        stream.settle();
        if stream.is_broken() {
            self.give_up(at, H2Error::InternalError, cx);
        }
        is_dropped || size > 0
    }

    /// One pass over the messages, as `H2Shell::write_streams` does
    /// (`crates/lib/src/protocol/mux/h2.rs`), or as many as something leaves in.
    fn write_http2(&mut self, limit: usize, cx: &mut Cx<'_, Self>) {
        let mut room = limit;
        loop {
            let before = room;
            for at in self.write_pass(&mut room, cx) {
                self.give_up(at, H2Error::InternalError, cx);
            }
            if room == before || limit != usize::MAX {
                break;
            }
        }
        cx.record(Event::Wrote(limit - room));
        self.sink.http2_mut().receiver.read();
    }

    /// Returns the messages whose HTTP/1.1 does not read, which showed once the
    /// head in front of it left.
    fn write_pass(&mut self, room: &mut usize, cx: &mut Cx<'_, Self>) -> Vec<usize> {
        let mut broken = Vec::new();
        let outbound = self.sink.http2_mut();
        if let Some(at) = outbound.parked {
            let stream = &mut self.streams[at];
            stream.is_touched = true;
            if !outbound.flush(stream, room) {
                return broken;
            }
            outbound.parked = None;
            stream.settle();
            broken.extend(stream.is_broken().then_some(at));
        }
        outbound.apply_settings(&mut self.streams);

        let (out, lowercase, cookie) = mem::take(&mut outbound.buffers);
        let (size, owed) = (outbound.frame_size, outbound.owed.take());
        let mut pass = H2ConverterPass::new(size, b"https", out, lowercase, cookie, owed);
        let mut order: Vec<_> = (0..self.streams.len()).collect();
        while outbound.parked.is_none()
            && let Some(place) = cx.rng().index(order.len())
        {
            let at = order.swap_remove(place);
            let stream = &mut self.streams[at];
            let is_failed = stream.failure.is_some();
            let is_ready = stream.kawa.is_main_phase() || is_failed;
            if stream.is_over || !is_ready || broken.contains(&at) {
                continue;
            }
            stream.is_touched = true;
            if is_failed && self.kind == Kind::Request && !stream.kawa.consumed {
                // No frame may come on a stream that nothing opened.
                sometimes!(true, NEVER_OPENED);
                stream.kawa.out.clear();
                stream.is_over = true;
                continue;
            }
            stream.edit();
            let peers = cx.rng().index(3).filter(|_| cx.rng().chance(1, 4));
            outbound.prepare(&mut pass, stream, peers);
            if stream.kawa.is_error() && !is_failed {
                // The converter gave it up, and said so of a response. Nothing of
                // a request left: its head is what is too long.
                sometimes!(true, TOO_LONG);
                assert!(self.kind == Kind::Response || !stream.kawa.consumed);
                cx.record(Event::GivenUp(stream.id, H2Error::InternalError));
                stream.failure = Some(H2Error::InternalError);
                stream.is_excused = true;
                self.source.leave(stream.id);
            }
            sometimes!(opens_with_two_updates(&stream.kawa), TWO_UPDATES);
            if let (Source::Http1, Some(Block::Header(_))) =
                (&self.source, stream.kawa.blocks.front())
            {
                sometimes!(stream.kawa.out.is_empty() && !is_failed, TRAILERS_WAIT);
            }
            stream.is_reset = stream.failure.is_some();
            if outbound.flush(stream, room) {
                stream.settle();
                broken.extend(stream.is_broken().then_some(at));
            } else {
                outbound.parked = Some(at);
            }
        }
        outbound.owed = pass.pending_table_size_update();
        outbound.buffers = pass.into_buffers();
        if outbound.parked.is_none() {
            // What the connection has to say when no message does.
            let size = outbound.queue.len().min(*room);
            *room -= size;
            let octets = outbound.queue.drain(..size);
            outbound.receiver.inbox.extend(octets);
        }
        broken
    }

    /// The receiver lets more octets through, of the connection or of a stream.
    fn credit(&mut self, cx: &mut Cx<'_, Self>) {
        let Sink::Http2(outbound) = &mut self.sink else {
            return;
        };
        let receiver = &mut outbound.receiver;
        let mut windows = vec![(0, &mut outbound.window, &mut receiver.window)];
        for (stream, window) in self.streams.iter_mut().zip(receiver.windows.values_mut()) {
            windows.push((stream.id, &mut stream.window, window));
        }
        if cx.phase() != Phase::Settle {
            let at = cx.rng().index(windows.len()).expect("not empty");
            windows = vec![windows.swap_remove(at)];
        }
        for (id, ours, theirs) in windows {
            let more = match cx.phase() {
                Phase::Settle => (4096 - *ours).max(0),
                _ => 1 + i32::try_from(draft::draw_length(cx.rng())).expect("a short length"),
            };
            *ours += more;
            *theirs += i64::from(more);
            cx.record(Event::Credit(id, more.unsigned_abs()));
        }
    }

    fn change_settings(&mut self, cx: &mut Cx<'_, Self>) {
        let Sink::Http2(outbound) = &mut self.sink else {
            return;
        };
        let mut settings = Vec::new();
        for _ in 0..1 + cx.rng().below(3) {
            let rng = cx.rng();
            let table = *rng.pick(&[0, 40, 100, 4096, 65536]).expect("not empty");
            let window = draw_window(rng).unsigned_abs();
            let frame = u32::try_from(draw_frame_size(rng)).expect("24 bits");
            let all = [
                (TABLE_SIZE, table),
                (INITIAL_WINDOW, window),
                (FRAME_SIZE, frame),
            ];
            settings.extend(rng.pick(&all));
        }
        cx.record(Event::Settings(settings.clone()));
        outbound.receiver.settings.push_back(settings.clone());
        outbound.settings.push_back(settings);
    }

    fn ping(&mut self, cx: &mut Cx<'_, Self>) {
        let Sink::Http2(outbound) = &mut self.sink else {
            return;
        };
        let ping = draft::draw_octets(8, cx.rng());
        let mut answer = [0; 17];
        serializer::gen_ping_acknowledgement(&mut answer, &ping).expect("it fits");
        outbound.queue.extend(answer);
        outbound.receiver.pings.push_back(ping);
    }

    /// What the end that sends said of a message so far, without what a proxy may
    /// not forward (RFC 9110 §7.6.1).
    fn sent(&self, stream: &Stream) -> Message {
        let mut message;
        match &self.source {
            Source::Http1 => {
                let came = &stream.wire[..stream.read];
                let end;
                let answers_head = stream.answers_head;
                (message, end) = Message::of_http1(self.kind, came, answers_head, *TOLERANT);
                message.is_whole &= end != http1::End::Close || stream.is_closed;
                for head in &mut message.heads {
                    head.fields.retain(|(name, _)| !name.is("host"));
                }
            }
            Source::Http2(inbound) => {
                let read = &inbound.reader.streams[&stream.id];
                message = read.message.clone();
                for head in &mut message.heads {
                    // RFC 9110 §8.6.
                    if matches!(head.start, Start::Response(100..=199 | 204)) {
                        head.length = None;
                    }
                }
                if let Some(head) = message.heads.last_mut()
                    && read.is_only_a_head
                    && !head.ends_alone()
                    && !stream.answers_head
                {
                    head.length.get_or_insert(0);
                }
            }
        }
        message
    }

    /// What the receiver should have of it, once the proxy did what it has to.
    fn expected(&self, stream: &Stream, mut message: Message) -> Message {
        for head in &mut message.heads {
            edit(head, &stream.edits);
        }
        if self.kind == Kind::Request {
            let trailers = &mut message.trailers;
            trailers.retain(|(name, _)| !is_trailer_forbidden_field(name));
            let before = trailers.len();
            trailers.retain(|trailer| !makes_a_request_line(trailer));
            sometimes!(trailers.len() < before, HIDDEN_REQUEST);
        }
        if stream.is_http10 {
            message.heads.retain(|head| !head.is_interim());
            message.trailers.clear();
        }
        if let Sink::Http2(_) = self.sink {
            // RFC 9113 §8.2.2, and what else has no use behind the proxy.
            let is_kept = |(name, value): &Field| match &name[..] {
                b"host" | b"trailer" | b"http2-settings" => false,
                b"te" => value.is("trailers"),
                _ => true,
            };
            for head in &mut message.heads {
                head.fields.retain(is_kept);
            }
            message.trailers.retain(is_kept);
        }
        if !self.takes_trailers(stream, message.heads.last()) {
            message.trailers.clear();
        }
        message
    }

    /// Whether the message has a place for trailers where it goes: HTTP/1.1 only
    /// has one behind chunks (RFC 9112 §7.1.2).
    fn takes_trailers(&self, stream: &Stream, head: Option<&message::Head>) -> bool {
        let is_chunked = |head: &message::Head| head.length.is_none() && !head.ends_alone();
        matches!(self.sink, Sink::Http2(_)) || !stream.answers_head && head.is_some_and(is_chunked)
    }

    /// What the receiver has of it.
    fn received(&self, stream: &Stream) -> Message {
        if let Sink::Http2(outbound) = &self.sink {
            let Some(read) = outbound.receiver.reader.streams.get(&stream.id) else {
                return Message::default();
            };
            assert!(!matches!(read.end, Some(End::Refused(_))), "{read:?}");
            return read.message.clone();
        }
        let wire = &stream.written;
        let (mut message, end) = Message::of_http1(self.kind, wire, stream.answers_head, true);
        if stream.is_http10 {
            let has_coding = String::from_utf8_lossy(&wire.to_ascii_lowercase())
                .contains("\r\ntransfer-encoding:");
            assert!(
                !has_coding,
                "HTTP/1.0 has no chunks: {:?}",
                Text::from(wire)
            );
        }
        match end {
            http1::End::At(end) => assert_eq!(end, wire.len(), "what is behind a message"),
            http1::End::Later { .. } => {}
            http1::End::Close => {
                message.is_whole =
                    stream.is_over && !stream.is_cancelled && stream.failure.is_none();
            }
            http1::End::Refused { why, .. } => panic!("{why:?} in {:?}", Text::from(wire)),
        }
        message
    }

    /// Once its head came, `kawa` finds there the fields that were sent, and
    /// takes no trailer for one, be it there already.
    fn check_lookups(&self, stream: &Stream, sent: &Message) {
        let kawa = &stream.kawa;
        let is_queued = matches!(kawa.blocks.front(), Some(Block::StatusLine));
        if !is_queued || !kawa.is_main_phase() || response::holds_interim_head(kawa) {
            return;
        }
        let head = sent.heads.last().expect("kawa has one");
        for name in ["x-a", "x-b", "server", "x-t"] {
            let field = head.fields.iter().find(|(key, _)| key.is(name));
            let found = kawa.header(name.as_bytes());
            assert_eq!(found, field.map(|(_, value)| &value[..]), "{name}");
        }
    }

    fn check_stream(&self, stream: &Stream) {
        let id = stream.id;
        let sent = self.sent(stream);
        self.check_lookups(stream, &sent);
        let mut expected = self.expected(stream, sent);
        let mut received = self.received(stream);
        let has_no_trailer = expected.trailers.is_empty();
        for message in [&mut expected, &mut received] {
            let trailers = &mut message.trailers;
            trailers.retain(|(name, _)| !removes(&stream.edits, name));
        }
        if let Source::Http1 = self.source {
            let is_there = expected.heads.starts_with(&received.heads);
            assert!(
                is_there,
                "stream {id} lost a head: {received:#?} {expected:#?}"
            );
        } else {
            // One that `requeue_continue` puts back has lost its fields, which
            // nobody reads.
            let heads = expected.heads.iter_mut().chain(&mut received.heads);
            for head in heads.filter(|head| head.start == Start::Response(100)) {
                head.fields.clear();
                head.cookies.clear();
            }
        }
        let is_start = received.is_start_of(&expected);
        assert!(
            is_start,
            "stream {id}: {received:#?} is not the start of {expected:#?}"
        );

        if received.is_whole {
            // HTTP/1.1 may know that a message ends before its sender says so.
            let head = expected.heads.last().expect("it has one");
            let ends_early = matches!(self.sink, Sink::Http1)
                && (stream.answers_head
                    || head.ends_alone()
                    || head.length == Some(expected.body.len()));
            assert!(expected.is_whole || ends_early, "stream {id} is not whole");
            assert_eq!(received.heads.last(), expected.heads.last(), "stream {id}");
            assert_eq!(received.body, expected.body, "stream {id}");
            assert_eq!(received.trailers, expected.trailers, "stream {id}");
        }
        if stream.is_cancelled {
            return;
        }
        match stream.failure {
            Some(code) => {
                assert!(
                    stream.is_excused || !expected.is_whole,
                    "stream {id} was right"
                );
                if let Sink::Http2(outbound) = &self.sink
                    && stream.is_over
                    && let Some(read) = outbound.receiver.reader.streams.get(&id)
                {
                    let is_reset = read.end == Some(End::Reset(code as u32));
                    sometimes!(is_reset, RESET);
                    sometimes!(received.is_whole, TOO_LATE);
                    assert!(is_reset || received.is_whole, "{code:?} and {:?}", read.end);
                }
            }
            None if stream.is_over => {
                assert!(
                    received.is_whole && expected.is_whole,
                    "stream {id} is over"
                );
                let mut lost = 0..=0;
                if let Source::Http2(inbound) = &self.source {
                    let has_some = !inbound.reader.streams[&id].message.trailers.is_empty();
                    if self.takes_trailers(stream, expected.heads.last()) {
                        let is_filtered = has_some && has_no_trailer && !stream.is_http10;
                        sometimes!(is_filtered, NO_TRAILER);
                    } else {
                        // Their section may be empty.
                        lost = usize::from(has_some)..=1;
                    }
                }
                let is_told = lost.contains(&stream.lost_trailers);
                assert!(is_told, "stream {id} lost {}", stream.lost_trailers);
            }
            None => {
                let is_idle = match &self.sink {
                    Sink::Http1 => true,
                    Sink::Http2(outbound) => outbound.queue.is_empty(),
                };
                let continues = |message: &Message| {
                    let mut heads = message.heads.iter();
                    heads.any(|head| head.start == Start::Response(100))
                };
                if is_idle && stream.kawa.is_completed() && expected.awaits_head() {
                    let is_lost = continues(&expected) && !continues(&received);
                    assert!(!is_lost, "stream {id} lost a 100");
                }
            }
        }
    }

    /// Both ends of the HTTP/2 connection that messages leave on know the same,
    /// once everything that was written arrived.
    fn check_windows(&self) {
        let Sink::Http2(outbound) = &self.sink else {
            return;
        };
        let receiver = &outbound.receiver;
        let is_idle = outbound.parked.is_none() && outbound.queue.is_empty();
        if !is_idle || !outbound.settings.is_empty() {
            return;
        }
        assert!(receiver.inbox.is_empty(), "a frame is cut");
        assert!(receiver.settings.is_empty() && receiver.pings.is_empty());
        assert_eq!(
            i64::from(outbound.window),
            receiver.window,
            "the connection"
        );
        for stream in &self.streams {
            if stream.failure.is_none() && !stream.is_cancelled {
                let window = receiver.windows[&stream.id];
                assert_eq!(i64::from(stream.window), window, "stream {}", stream.id);
            }
        }
        assert_eq!(outbound.frame_size, receiver.frame_size);
        let table = outbound.encoder.table().iter();
        let is_same = table.eq(receiver.reader.table.fields());
        assert!(outbound.owed.is_some() || is_same, "the tables differ");
    }
}

/// What `kawa` says of a head beside the message, and does to it.
fn check_head(
    head: &message::Head,
    fields: &[Field],
    report: &FieldBlockReport,
    kawa: &Kawa<Memory>,
) {
    let has_none = matches!(head.start, Start::Response(100..=199 | 204));
    let is_elided = has_none && head.length.is_some();
    sometimes!(is_elided, NO_LENGTH);
    assert_eq!(report.content_length_elided, is_elided, "{fields:?}");

    let is_request = matches!(head.start, Start::Request { .. });
    let last = fields.iter().rfind(|(name, _)| name.is("priority"));
    let priority = last
        .filter(|_| is_request)
        .map(|(_, value)| match &value[..] {
            b"u=1, i" => (1, true),
            b"u=5" => (5, false),
            // The last member of a name counts (RFC 8941 §3.2).
            b"i, i=?0" => (3, false),
            b"i=?1" => (3, true),
            // RFC 9218 §4 wants 3 there, as if it said nothing.
            b"u=9, i=?0" => (7, false),
            value => panic!("no draft has the priority {:?}", Text::from(value)),
        });
    assert_eq!(report.priority, priority, "{fields:?}");

    let has = |name: &[u8], value: &[u8]| {
        let is = |line: (&[u8], &[u8])| line.0.eq_ignore_ascii_case(name) && line.1 == value;
        kawa.header_lines().any(is)
    };
    let had_length = head.length.is_some();
    sometimes!(!had_length && has(b"content-length", b"0"), EMPTY_LENGTH);
    sometimes!(has(b"transfer-encoding", b"chunked"), CHUNKED);
}

/// Whether a server that takes this line of a trailer section for the start of
/// a request finds one there: a method, a target and a version (RFC 9112 §3),
/// which it tells apart by whatever is not a visible character.
fn makes_a_request_line((name, value): &Field) -> bool {
    let line = [&name[..], &value[..]]
        .join(&b": "[..])
        .to_ascii_uppercase();
    let words = line.split(|octet| !(b'!'..=b'~').contains(octet));
    let mut words = words.filter(|word| !word.is_empty());
    words.nth(1).is_some() && words.any(|word| word.starts_with(b"HTTP/"))
}

/// Whether what `kawa` converted opens with a field block, and this one with two
/// size updates (RFC 7541 §6.3).
fn opens_with_two_updates(kawa: &Kawa<Memory>) -> bool {
    let is_update = |octet: &u8| octet & 0xE0 == 0x20;
    Frame::read(&converted(kawa)).is_some_and(|(frame, _)| {
        let start = frame.payload.iter().take(2);
        frame.kind == http2::HEADERS && start.filter(|octet| is_update(octet)).count() == 2
    })
}

/// What an operator may ask of the heads of a message.
fn draw_edits(kind: Kind, rng: &mut Rng) -> Vec<HeaderEdit> {
    let modes: &[_] = match kind {
        Kind::Request => &[HeaderEditMode::Append],
        Kind::Response => &[
            HeaderEditMode::Append,
            HeaderEditMode::SetIfAbsent,
            HeaderEditMode::Set,
        ],
    };
    let count = rng.below(6).saturating_sub(2);
    let mut edits = Vec::new();
    for _ in 0..count {
        // `x-t` is the name of a trailer field.
        let key = *rng
            .pick(&["X-A", "x-b", "Server", "x-t"])
            .expect("not empty");
        let value = *rng.pick(&["", "2", "a, b"]).expect("not empty");
        edits.push(HeaderEdit {
            key: key.into(),
            val: value.into(),
            mode: *rng.pick(modes).expect("not empty"),
        });
    }
    edits
}

/// What these `edits` make of a head: [`HeaderEditMode`] says it.
fn edit(head: &mut message::Head, edits: &[HeaderEdit]) {
    let before = head.fields.clone();
    head.fields.retain(|(name, _)| !removes(edits, name));
    if head.is_interim() {
        // What they add is for the response.
        return;
    }
    for edit in edits {
        let is_added = match edit.mode {
            HeaderEditMode::Append => !edit.val.is_empty(),
            HeaderEditMode::SetIfAbsent => {
                let mut names = before.iter().map(|(name, _)| name);
                !names.any(|name| edit.key.eq_ignore_ascii_case(name))
            }
            HeaderEditMode::Set => true,
        };
        if is_added {
            let name = Text(edit.key.to_ascii_lowercase());
            head.fields.push((name, (&edit.val).into()));
        }
    }
}

/// Whether one of these `edits` removes the fields of this `name`.
fn removes(edits: &[HeaderEdit], name: &Text) -> bool {
    edits.iter().any(|edit| {
        let is_removal = match edit.mode {
            HeaderEditMode::Append => edit.val.is_empty(),
            HeaderEditMode::SetIfAbsent => false,
            HeaderEditMode::Set => true,
        };
        is_removal && edit.key.eq_ignore_ascii_case(name)
    })
}

fn draw_window(rng: &mut Rng) -> i32 {
    match rng.below(8) {
        0 => 0,
        1 | 2 => i32::try_from(draft::draw_length(rng)).expect("a short length"),
        _ => 65535,
    }
}

/// RFC 9113 §6.5.2 allows none below 16384, but `kawa` takes any.
fn draw_frame_size(rng: &mut Rng) -> usize {
    match rng.below(3) {
        0 => 16384,
        1 => 1 + rng.index(20).unwrap_or_default(),
        _ => 1 + rng.index(200).unwrap_or_default(),
    }
}

impl Model for Proxy {
    type Msg = Infallible;
    type Node = Infallible;
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        Self::connect(cx)
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Credit,
            Action::ReadAll,
            Action::WriteAll,
            Action::ReadOne,
            Action::ReadSome,
            Action::WriteOne,
            Action::WriteSome,
            Action::Settings,
            Action::Ping,
            Action::Cancel,
            Action::Abandon,
            Action::Frame,
        ]
    }

    fn weight(action: Action, phase: Phase) -> u32 {
        let settles = matches!(action, Action::Credit | Action::ReadAll | Action::WriteAll);
        match action {
            _ if phase == Phase::Settle => u32::from(settles),
            Action::ReadSome | Action::WriteSome => 24,
            Action::ReadAll | Action::WriteAll | Action::Credit => 12,
            Action::ReadOne | Action::WriteOne => 8,
            Action::Settings | Action::Ping | Action::Frame => 4,
            Action::Cancel | Action::Abandon => 1,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        if cx.phase() != Phase::Settle && self.streams.iter().all(|stream| stream.is_over) {
            // Start again on other connections.
            *self = Self::connect(cx);
        }
        // A socket may take nothing.
        let some = draft::draw_length(cx.rng());
        match action {
            Action::Frame => check_frame(cx.rng()),
            Action::ReadOne => self.read(1, cx),
            Action::ReadSome => self.read(1 + some, cx),
            Action::ReadAll => self.read(usize::MAX, cx),
            Action::WriteOne => self.write(1, cx),
            Action::WriteSome => self.write(some, cx),
            Action::WriteAll => self.write(usize::MAX, cx),
            Action::Credit => self.credit(cx),
            Action::Settings => self.change_settings(cx),
            Action::Ping => self.ping(cx),
            Action::Cancel => self.cancel(cx),
            Action::Abandon => {
                for at in self.choose(cx, Stream::is_open) {
                    self.streams[at].is_excused = true;
                    self.give_up(at, H2Error::InternalError, cx);
                }
            }
        }
    }

    fn deliver(&mut self, message: Infallible, _: &mut Cx<'_, Self>) {
        match message {}
    }

    fn check(&mut self) {
        for at in 0..self.streams.len() {
            if mem::take(&mut self.streams[at].is_touched) {
                self.check_stream(&self.streams[at]);
            }
        }
        self.check_windows();
    }

    fn converged(&self) -> Result<(), String> {
        match self.streams.iter().find(|stream| !stream.is_over) {
            Some(stream) => Err(format!("stream {} is stuck", stream.id)),
            None => Ok(()),
        }
    }

    fn sometimes_sites() -> &'static [&'static str] {
        static SITES: LazyLock<Vec<&str>> = LazyLock::new(|| {
            let mut sites = vec![
                LONG_BLOCK,
                CUT_BLOCK,
                CUT_FRAME,
                LOST_BLOCK,
                LOST_DATA,
                TOO_LONG,
                NO_WINDOW,
                BELOW_ZERO,
                YIELDS,
                TWO_UPDATES,
                NEVER_OPENED,
                RESET,
                TOO_LATE,
                TRAILERS_WAIT,
                FULL,
                NO_TRAILER,
                HIDDEN_REQUEST,
                MANY_TRAILERS,
                REPLACED,
                BEHIND,
                CONTINUE,
                CLOSED_BEHIND,
                EMPTY_LENGTH,
                CHUNKED,
                LOST_TRAILERS,
                LOST_CHUNKS,
                LOST_INTERIM,
                DISCARDED,
                NO_LENGTH,
                HOST_ALONE,
                TWO_HOSTS,
                EDITS_WAIT,
                TRAILERS_THERE,
                NO_ROOM,
                WAITS_FOR_ROOM,
                LAST_CHUNK_IN_FRONT,
                DAMAGED,
                LEFT,
            ];
            sites.extend(REFUSALS.map(|(_, site)| site));
            sites
        });
        &SITES
    }

    fn describe(&self) -> String {
        let mode = match *TOLERANT {
            true => "tolerant: replay it with `--features tolerant-http1-parser`",
            false => "strict",
        };
        let mut text = format!("the HTTP/1.1 parser is {mode}\n");
        for stream in &self.streams {
            let kawa = &stream.kawa;
            text += &format!(
                "stream {}: over {}, cancelled {}, failure {:?}, window {}, {:?}, {} blocks, \
                 out {:?}\n",
                stream.id,
                stream.is_over,
                stream.is_cancelled,
                stream.failure,
                stream.window,
                kawa.parsing_phase,
                kawa.blocks.len(),
                Text(converted(kawa)),
            );
        }
        text
    }
}

fn walk() -> Walk<Proxy> {
    // No message and nothing to crash: every step is one of the actions.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        .settle_rounds(200)
}

#[test]
fn kawa_h2_walk_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn kawa_h2_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
