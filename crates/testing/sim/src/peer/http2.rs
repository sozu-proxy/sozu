//! HTTP/2 as the peers of a simulated proxy speak it.
//!
//! [`Http2`] is the whole [`Endpoint`]: it writes the frames of RFC 9113, keeps to the
//! windows and the limits that the proxy gives, and refuses whatever the proxy sends
//! outside the ones it gave. A setting counts from the byte where the proxy
//! acknowledges it. It answers SETTINGS and PING by itself; the harness decides when a
//! window opens again.

use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
};

use sozu_proto::protocol::mux::hpack;

use crate::{
    Text,
    http1::Kind,
    http2::{
        ACK, CONTINUATION, Content, DATA, END_HEADERS, END_STREAM, Frame, GOAWAY, HEADERS, PADDED,
        PING, RST_STREAM, SETTINGS, WINDOW_UPDATE,
    },
    peer::{Chat, Endpoint, Event, Head, Malformed, Part},
};

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// The settings that one side gives to the other (RFC 9113 §6.5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub header_table_size: u32,
    pub max_concurrent_streams: u32,
    pub initial_window: u32,
    pub max_frame_size: u32,
}

impl Default for Settings {
    /// What holds until the first SETTINGS frame.
    fn default() -> Self {
        Settings {
            header_table_size: 4096,
            max_concurrent_streams: u32::MAX,
            initial_window: 65_535,
            max_frame_size: 16_384,
        }
    }
}

/// How one side cuts what it says into frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    /// How much a frame holds at most.
    pub piece: usize,
    /// Whether a message ends with a DATA frame that holds nothing: many a server
    /// learns that a body is over once it has sent all of it.
    pub ends_alone: bool,
    /// Whether a DATA frame that holds nothing comes before a body.
    pub starts_alone: bool,
    /// Whether one comes behind its first piece.
    pub pauses: bool,
    /// How much padding a DATA frame carries.
    pub padding: Option<u8>,
}

impl Default for Style {
    /// As few frames as every peer takes.
    fn default() -> Self {
        Style {
            piece: 16_384,
            ends_alone: false,
            starts_alone: false,
            pauses: false,
            padding: None,
        }
    }
}

/// How far the message that comes on a stream is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Coming {
    /// No final head.
    Head,
    /// Its body, and how much is left when a field says it.
    Body(Option<usize>),
    /// Nothing more.
    Ended,
}

#[derive(Debug)]
struct Stream {
    /// The part of its body that the windows hold back, and whether it is the last one.
    waiting: VecDeque<u8>,
    ends: bool,
    /// What comes behind the last one.
    trailers: Vec<(String, String)>,
    /// How many DATA frames left.
    frames: usize,
    /// Its last frame left.
    done: bool,
    send_window: i64,
    receive_window: i64,
    coming: Coming,
    /// One side gave up on it.
    reset: bool,
}

impl Stream {
    fn is_closed(&self) -> bool {
        self.reset || (self.done && self.coming == Coming::Ended)
    }
}

/// A header block until its last frame.
struct Block {
    stream: u32,
    bytes: Vec<u8>,
    end_stream: bool,
    at: usize,
}

/// One side of a connection that speaks HTTP/2.
pub struct Http2 {
    /// What it receives.
    kind: Kind,
    /// What its requests say of the connection.
    scheme: &'static str,
    /// How many bytes came before `bytes`.
    read: usize,
    bytes: Vec<u8>,
    /// Whether the preface of a client is still to come.
    preface: bool,
    /// Whether the first frame, which is a SETTINGS one, came.
    settled: bool,
    block: Option<Block>,
    events: VecDeque<Event>,
    /// The streams that both sides reset, this one first.
    crossed: VecDeque<u32>,

    out: VecDeque<u8>,
    written: usize,
    /// What that was behind the first acknowledgement.
    settled_at: Option<usize>,
    style: Style,
    ends: BTreeMap<u32, usize>,
    /// Where each frame ends in what this side wrote, its stream, and how many of its last
    /// bytes move a message on.
    frames: Vec<(usize, u32, usize)>,
    /// The same for those that open a window, and by how much.
    openings: Vec<(usize, u32, i64)>,

    encoder: hpack::Encoder,
    /// Its next block tells the size of its table.
    table_changed: bool,
    decoder: hpack::Decoder,
    /// What the proxy allows.
    theirs: Settings,
    /// What the proxy knows that this side allows, and what it was told since.
    ours: Settings,
    announced: VecDeque<Settings>,
    send_window: i64,
    receive_window: i64,
    /// How many of its PING frames have no answer.
    pings: usize,
    streams: BTreeMap<u32, Stream>,
}

macro_rules! ensure {
    ($condition:expr, $($why:tt)*) => {
        if !$condition {
            return Err(Malformed(format!($($why)*)));
        }
    };
}

impl Http2 {
    /// It starts the connection.
    pub fn new(kind: Kind, settings: Settings, style: Style) -> Self {
        let mut decoder = hpack::Decoder::new();
        decoder.set_max_allowed_table_size(4096);
        let mut endpoint = Http2 {
            kind,
            scheme: "http",
            read: 0,
            bytes: Vec::new(),
            preface: kind == Kind::Request,
            settled: false,
            block: None,
            events: VecDeque::new(),
            crossed: VecDeque::new(),
            out: VecDeque::new(),
            written: 0,
            settled_at: None,
            style,
            ends: BTreeMap::new(),
            frames: Vec::new(),
            openings: Vec::new(),
            encoder: hpack::Encoder::new(),
            table_changed: false,
            decoder,
            theirs: Settings::default(),
            ours: Settings::default(),
            announced: VecDeque::new(),
            send_window: 65_535,
            receive_window: 65_535,
            pings: 0,
            streams: BTreeMap::new(),
        };
        if kind == Kind::Response {
            endpoint.out.extend(PREFACE);
            endpoint.written = PREFACE.len();
            endpoint.frames.push((endpoint.written, 0, 0));
        }
        endpoint.announce(settings);
        endpoint
    }

    /// It asks for `https` targets.
    pub fn over_tls(mut self) -> Self {
        self.scheme = "https";
        self
    }

    /// Whether a window holds back some of what it says on `stream`.
    pub fn is_held_back(&self, stream: u32) -> bool {
        let stream = self.streams.get(&stream);
        stream.is_some_and(|it| !it.reset && (!it.waiting.is_empty() || (it.ends && !it.done)))
    }

    fn announce(&mut self, settings: Settings) {
        let mut payload = Vec::new();
        for (name, value) in [
            (1u16, settings.header_table_size),
            (3, settings.max_concurrent_streams),
            (4, settings.initial_window),
            (5, settings.max_frame_size),
        ] {
            payload.extend(name.to_be_bytes());
            payload.extend(value.to_be_bytes());
        }
        self.announced.push_back(settings);
        self.frame(SETTINGS, 0, 0, &payload);
    }

    fn frame(&mut self, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
        let mut wire = Vec::new();
        let frame = Frame {
            kind,
            flags,
            stream,
            payload: Text::from(payload),
        };
        frame.write(&mut wire);
        self.written += wire.len();
        let moving = match kind {
            DATA => payload.len(),
            HEADERS | CONTINUATION => 1,
            _ => 0,
        };
        self.frames.push((self.written, stream, moving));
        self.out.extend(wire);
    }

    fn stream(&mut self, stream: u32) -> &mut Stream {
        let window = |settings: &Settings| i64::from(settings.initial_window);
        let (send_window, receive_window) = (window(&self.theirs), window(&self.ours));
        self.streams.entry(stream).or_insert_with(|| Stream {
            waiting: VecDeque::new(),
            ends: false,
            trailers: Vec::new(),
            frames: 0,
            done: false,
            send_window,
            receive_window,
            coming: Coming::Head,
            reset: false,
        })
    }

    /// Send what the windows allow, one frame of each stream after another.
    fn pump(&mut self) {
        loop {
            let before = self.written;
            let ids: Vec<u32> = self.streams.keys().copied().collect();
            for id in ids {
                self.send_data(id);
            }
            if self.written == before {
                return;
            }
        }
    }

    /// Send one DATA frame, when there is something to say, or the trailers behind the last
    /// one.
    fn send_data(&mut self, id: u32) {
        let style = self.style;
        let stream = self.streams.get_mut(&id).expect("one of them");
        if stream.done || stream.reset {
            return;
        }
        if stream.waiting.is_empty() && !stream.trailers.is_empty() {
            let trailers = std::mem::take(&mut stream.trailers);
            let trailers = trailers.iter().map(|(name, value)| (&**name, &**value));
            return self.block(id, &trailers.collect::<Vec<_>>(), true);
        }
        // The windows hold the padding too (RFC 9113 §6.9.1), and so does the largest frame.
        let window = self.send_window.min(stream.send_window).max(0);
        let window = usize::try_from(window).expect("a positive window");
        let padding = style.padding.map(usize::from);
        let padding = padding.filter(|padding| padding + 1 < window);
        let frill = padding.map_or(0, |padding| padding + 1);
        let largest = self.theirs.max_frame_size as usize - frill;

        let pause = 1 + usize::from(style.starts_alone);
        let alone = match stream.frames {
            0 => style.starts_alone,
            frames => style.pauses && frames == pause,
        };
        let alone = alone && !stream.waiting.is_empty();
        let size = style.piece.min(largest).min(window - frill);
        let size = if alone {
            0
        } else {
            size.min(stream.waiting.len())
        };
        let last = size == stream.waiting.len() && !(style.ends_alone && size > 0);
        let end = stream.ends && last && stream.trailers.is_empty();
        if size == 0 && !end && !alone {
            return;
        }
        let mut flags = if end { END_STREAM } else { 0 };
        let mut payload: Vec<u8> = stream.waiting.drain(..size).collect();
        if let Some(padding) = padding {
            flags |= PADDED;
            payload.insert(0, padding as u8);
            payload.resize(size + frill, 0);
        }
        let sent = i64::try_from(payload.len()).expect("a small frame");
        self.send_window -= sent;
        stream.send_window -= sent;
        stream.frames += 1;
        stream.done = end;
        self.frame(DATA, flags, id, &payload);
        if end {
            self.ends.insert(id, self.written);
        }
    }

    /// Write a header block. `end` says that it is the last of its message.
    fn block(&mut self, stream: u32, fields: &[(&str, &str)], end: bool) {
        let mut block = Vec::new();
        if std::mem::take(&mut self.table_changed) {
            let size = self.theirs.header_table_size.min(4096) as usize;
            self.encoder.encode_size_updates_into(size, &mut block);
        }
        for (name, value) in fields {
            let (name, value) = (name.as_bytes(), value.as_bytes());
            let indexed = hpack::Representation::IncrementalIndexing;
            self.encoder
                .encode_field(name, value, indexed, true, &mut block);
        }

        // One in too many frames passes for a flood (CVE-2024-27316).
        let size = self.style.piece.max(block.len().div_ceil(10));
        let pieces = block.chunks(size).count();
        for (number, piece) in block.chunks(size).enumerate() {
            let kind = if number == 0 { HEADERS } else { CONTINUATION };
            let end_stream = if end && number == 0 { END_STREAM } else { 0 };
            let end_headers = if number + 1 == pieces { END_HEADERS } else { 0 };
            self.frame(kind, end_stream | end_headers, stream, piece);
        }
        if end {
            self.stream(stream).done = true;
            self.ends.insert(stream, self.written);
        }
    }

    /// The next frame, once it is whole, and where it starts.
    fn take_frame(&mut self) -> Result<Option<(Frame, usize)>, Malformed> {
        if self.preface {
            let size = self.bytes.len().min(PREFACE.len());
            ensure!(self.bytes[..size] == PREFACE[..size], "another preface");
            if size < PREFACE.len() {
                return Ok(None);
            }
            self.bytes.drain(..size);
            self.read += size;
            self.preface = false;
        }
        let Some((frame, size)) = Frame::read(&self.bytes) else {
            return Ok(None);
        };
        ensure!(
            frame.payload.len() <= self.ours.max_frame_size as usize,
            "a frame of {} bytes",
            frame.payload.len()
        );
        self.bytes.drain(..size);
        self.read += size;
        Ok(Some((frame, self.read - size)))
    }

    fn read_frame(
        &mut self,
        frame: &Frame,
        at: usize,
        bodiless: &dyn Fn(u32, &Head) -> bool,
    ) -> Result<(), Malformed> {
        let stream = frame.stream;
        ensure!(
            self.settled || frame.kind == SETTINGS,
            "it starts with {frame:?}"
        );
        self.settled = true;
        if let Some(block) = &self.block {
            ensure!(
                frame.kind == CONTINUATION && stream == block.stream,
                "{frame:?} inside a header block of {}",
                block.stream
            );
        }
        let content = frame.content();
        let content = content.map_err(|error| Malformed(format!("{error:?}, {frame:?}")))?;
        match content {
            Content::Data(data) => self.read_data(frame, data)?,
            Content::Headers { fragment, .. } => {
                self.block = Some(Block {
                    stream,
                    bytes: frame.payload[fragment].to_vec(),
                    end_stream: frame.has(END_STREAM),
                    at,
                });
            }
            Content::Continuation => {
                let block = self.block.as_mut();
                let block = block.ok_or(Malformed(String::from("CONTINUATION of nothing")))?;
                block.bytes.extend(&frame.payload[..]);
            }
            Content::Reset(code) => {
                let known = self.streams.get_mut(&stream);
                let known = known.ok_or(Malformed(format!("RST_STREAM on idle {stream}")))?;
                match std::mem::replace(&mut known.reset, true) {
                    false => self.events.push_back(Event::Reset(stream, code)),
                    true => self.crossed.push_back(stream),
                }
            }
            Content::Settings(_) if frame.has(ACK) => self.read_acknowledgement()?,
            Content::Settings(settings) => self.read_settings(&settings)?,
            Content::Ping(_) if frame.has(ACK) => {
                ensure!(self.pings > 0, "an answer to no PING");
                self.pings -= 1;
            }
            Content::Ping(data) => self.frame(PING, ACK, 0, &frame.payload[data]),
            Content::GoAway { last, code, .. } => {
                self.events.push_back(Event::GoAway(last, code));
            }
            Content::WindowUpdate(more) => {
                let more = i64::from(more);
                ensure!(more > 0, "WINDOW_UPDATE of 0 on {stream}");
                let window = match stream {
                    0 => &mut self.send_window,
                    _ => match self.streams.get_mut(&stream) {
                        Some(stream) => &mut stream.send_window,
                        None => return Err(Malformed(format!("a window for idle {stream}"))),
                    },
                };
                *window += more;
                ensure!(
                    *window <= i64::from(i32::MAX),
                    "too large a window: {window}"
                );
                self.pump();
            }
            Content::Priority(_) | Content::PriorityUpdate { .. } | Content::Unknown => {}
        }
        if let Some(block) = self.block.take_if(|_| frame.has(END_HEADERS)) {
            self.read_block(block, bodiless)?;
        }
        Ok(())
    }

    /// The windows hold the padding of a frame too, and `data` does not.
    fn read_data(&mut self, frame: &Frame, data: Range<usize>) -> Result<(), Malformed> {
        let id = frame.stream;
        let size = u32::try_from(frame.payload.len()).expect("a small frame");
        self.receive_window -= i64::from(size);
        ensure!(self.receive_window >= 0, "DATA past the connection window");
        let Some(stream) = self.streams.get_mut(&id) else {
            return Err(Malformed(format!("DATA on idle {id}")));
        };
        if stream.reset {
            return Ok(());
        }
        stream.receive_window -= i64::from(size);
        ensure!(
            size == 0 || stream.receive_window >= 0,
            "DATA past the window of {id}"
        );
        let bytes = frame.payload[data].to_vec();
        match &mut stream.coming {
            Coming::Body(None) => {}
            Coming::Body(Some(left)) if *left >= bytes.len() => *left -= bytes.len(),
            coming => return Err(Malformed(format!("DATA on {id}, {coming:?}"))),
        }
        if !bytes.is_empty() {
            self.events.push_back(Event::Part(id, Part::Body(bytes)));
        }
        if frame.has(END_STREAM) {
            self.end_message(id, Vec::new())?;
        }
        Ok(())
    }

    fn end_message(&mut self, id: u32, trailers: Vec<(String, String)>) -> Result<(), Malformed> {
        let coming = std::mem::replace(&mut self.stream(id).coming, Coming::Ended);
        ensure!(
            matches!(coming, Coming::Body(None | Some(0))),
            "{id} ends too early: {coming:?}"
        );
        self.events.push_back(Event::Part(id, Part::End(trailers)));
        Ok(())
    }

    fn read_acknowledgement(&mut self) -> Result<(), Malformed> {
        let Some(settings) = self.announced.pop_front() else {
            return Err(Malformed(String::from("an ACK of no SETTINGS")));
        };
        let change = i64::from(settings.initial_window) - i64::from(self.ours.initial_window);
        for stream in self.streams.values_mut() {
            stream.receive_window += change;
        }
        self.ours = settings;
        let table_size = settings.header_table_size as usize;
        self.decoder.set_max_allowed_table_size(table_size);
        Ok(())
    }

    fn read_settings(&mut self, settings: &[(u16, u32)]) -> Result<(), Malformed> {
        for (name, value) in settings.iter().copied() {
            match name {
                1 => {
                    self.theirs.header_table_size = value;
                    self.encoder.change_max_table_size(value.min(4096) as usize);
                    self.table_changed = true;
                }
                3 => self.theirs.max_concurrent_streams = value,
                4 => {
                    ensure!(value <= i32::MAX as u32, "a first window of {value}");
                    let change = i64::from(value) - i64::from(self.theirs.initial_window);
                    for stream in self.streams.values_mut() {
                        stream.send_window += change;
                    }
                    self.theirs.initial_window = value;
                }
                5 => {
                    ensure!((16_384..1 << 24).contains(&value), "frames of {value}");
                    self.theirs.max_frame_size = value;
                }
                _ => {}
            }
        }
        self.frame(SETTINGS, ACK, 0, &[]);
        self.settled_at.get_or_insert(self.written);
        self.pump();
        Ok(())
    }

    fn read_block(
        &mut self,
        block: Block,
        bodiless: &dyn Fn(u32, &Head) -> bool,
    ) -> Result<(), Malformed> {
        let id = block.stream;
        let mut fields = Vec::new();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        self.decoder
            .decode_with_cb(&block.bytes, |name, value| {
                fields.push((text(&name), text(&value)));
            })
            .map_err(|error| Malformed(format!("the header block of {id}: {error:?}")))?;

        if !self.streams.contains_key(&id) {
            let last = self.streams.keys().next_back().copied().unwrap_or(0);
            ensure!(
                self.kind == Kind::Request && id % 2 == 1 && id > last,
                "HEADERS on {id}, idle"
            );
            let open = self.streams.values().filter(|stream| !stream.is_closed());
            let (open, limit) = (open.count(), self.ours.max_concurrent_streams);
            ensure!(
                open < limit as usize,
                "HEADERS on {id}, {open} streams are open and {limit} may be"
            );
        }
        let kind = self.kind;
        let stream = self.stream(id);
        if stream.reset {
            return Ok(());
        }
        let is_trailers = match stream.coming {
            Coming::Head => false,
            Coming::Body(_) => true,
            Coming::Ended => return Err(Malformed(format!("HEADERS on {id}, which ended"))),
        };
        if is_trailers {
            let pseudo = fields.iter().any(|(name, _)| name.starts_with(':'));
            ensure!(block.end_stream && !pseudo, "trailers {fields:?}");
            return self.end_message(id, fields);
        }
        let head = to_head(kind, fields, block.at)?;
        if kind == Kind::Response && head.status() < 200 {
            ensure!(!block.end_stream && head.status() != 101, "{head:?} alone");
            self.events.push_back(Event::Part(id, Part::Head(head)));
            return Ok(());
        }
        let length = head.field("content-length").map(str::parse);
        let length = length.transpose();
        let length = length.map_err(|_| Malformed(format!("the length in {head:?}")))?;
        stream.coming = match kind == Kind::Response && bodiless(id, &head) {
            true => Coming::Body(Some(0)),
            false => Coming::Body(length),
        };
        self.events.push_back(Event::Part(id, Part::Head(head)));
        if block.end_stream {
            self.end_message(id, Vec::new())?;
        }
        Ok(())
    }
}

/// The fields of a header block, as the ones of HTTP/1.1 (RFC 9113 §8.2 and §8.3).
fn to_head(kind: Kind, fields: Vec<(String, String)>, at: usize) -> Result<Head, Malformed> {
    let mut pseudo = BTreeMap::new();
    let mut regular: Vec<(String, String)> = Vec::new();
    for (name, value) in fields {
        let connection_specific = matches!(
            &*name,
            "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "upgrade"
        );
        ensure!(
            !connection_specific && !name.bytes().any(|byte| byte.is_ascii_uppercase()),
            "field {name:?}"
        );
        match name.strip_prefix(':') {
            Some(name) => {
                ensure!(regular.is_empty(), "{name:?} behind the other fields");
                let twice = pseudo.insert(name.to_owned(), value).is_some();
                ensure!(!twice, "{name:?} is there twice");
            }
            None => regular.push((name, value)),
        }
    }
    let mut take = |name: &str| {
        let value = pseudo.remove(name);
        value.ok_or(Malformed(format!("no {name:?}, only {regular:?}")))
    };
    let start = match kind {
        Kind::Request => {
            take("scheme")?;
            [take("method")?, take("path")?, String::from("HTTP/2")]
        }
        Kind::Response => [String::from("HTTP/2"), take("status")?, String::new()],
    };
    if kind == Kind::Request {
        let authority = take("authority")?;
        let mut hosts = regular.iter().filter(|(name, _)| name == "host");
        ensure!(
            hosts.all(|(_, host)| *host == authority),
            "{authority} is not the host of {regular:?}"
        );
        regular.retain(|(name, _)| name != "host");
        regular.push((String::from("host"), authority));
    }
    ensure!(pseudo.is_empty(), "{pseudo:?} in a {kind:?} head");
    Ok(Head {
        start,
        fields: regular,
        at,
    })
}

impl Endpoint for Http2 {
    fn head(
        &mut self,
        stream: u32,
        start: [&str; 3],
        fields: &[(&str, String)],
        end: bool,
    ) -> usize {
        if end && self.style.ends_alone {
            let written = self.head(stream, start, fields, false);
            self.body(stream, &[], Some(&[]));
            return written;
        }
        let mut head: Vec<(&str, &str)> = match self.kind {
            Kind::Request => vec![(":status", start[1])],
            Kind::Response => vec![
                (":method", start[0]),
                (":scheme", self.scheme),
                (":path", start[1]),
            ],
        };
        for (name, value) in fields {
            head.push(match *name {
                "host" => (":authority", value),
                name => (name, value),
            });
        }
        // The pseudo-header fields come first.
        head.sort_by_key(|(name, _)| !name.starts_with(':'));
        self.stream(stream);
        self.block(stream, &head, end);
        self.written
    }

    fn body(&mut self, stream: u32, bytes: &[u8], end: Option<&[(&str, String)]>) {
        let stream = self.stream(stream);
        stream.waiting.extend(bytes);
        stream.ends = end.is_some();
        let trailers = end.into_iter().flatten();
        let trailers = trailers.map(|(name, value)| ((*name).to_owned(), value.to_owned()));
        stream.trailers = trailers.collect();
        self.pump();
    }

    fn out(&mut self) -> &mut VecDeque<u8> {
        &mut self.out
    }

    fn has_words(&self) -> bool {
        !self.out.is_empty()
    }

    fn written(&self) -> usize {
        self.written
    }

    fn end_of(&self, stream: u32) -> Option<usize> {
        self.ends.get(&stream).copied()
    }

    fn receive(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    fn next(&mut self, bodiless: &dyn Fn(u32, &Head) -> bool) -> Result<Option<Event>, Malformed> {
        while self.events.is_empty() {
            match self.take_frame()? {
                Some((frame, at)) => self.read_frame(&frame, at, bodiless)?,
                None => return Ok(None),
            }
        }
        Ok(self.events.pop_front())
    }

    fn is_inside_a_message(&self) -> bool {
        let mut streams = self.streams.values();
        let cut = |stream: &Stream| !stream.reset && stream.coming != Coming::Ended;
        !self.bytes.is_empty() || self.block.is_some() || streams.any(cut)
    }

    fn close(&mut self) -> bool {
        !self.is_inside_a_message()
    }

    fn reset(&mut self, id: u32, code: u32) -> bool {
        self.stream(id).reset = true;
        self.frame(RST_STREAM, 0, id, &code.to_be_bytes());
        true
    }

    fn go_away(&mut self, last: u32, code: u32) {
        let payload = [last.to_be_bytes(), code.to_be_bytes()].concat();
        self.frame(GOAWAY, 0, 0, &payload);
    }

    /// A window that opens by nothing (RFC 9113 §6.9).
    fn misbehave(&mut self, stream: u32) -> bool {
        self.frame(WINDOW_UPDATE, 0, stream, &0u32.to_be_bytes());
        true
    }

    fn open_window(&mut self, id: u32, size: u32) {
        let window = match id {
            0 => &mut self.receive_window,
            _ => match self.streams.get_mut(&id) {
                Some(stream) if !stream.reset && stream.coming != Coming::Ended => {
                    &mut stream.receive_window
                }
                _ => return,
            },
        };
        let more = i64::from(size) - *window;
        if more > 0 {
            *window += more;
            let more = u32::try_from(more).expect("a small window");
            self.frame(WINDOW_UPDATE, 0, id, &more.to_be_bytes());
            self.openings.push((self.written, id, more.into()));
        }
    }

    fn is_acknowledged(&self) -> bool {
        self.pings == 0 && self.announced.is_empty()
    }

    fn crossed_reset(&mut self) -> Option<u32> {
        self.crossed.pop_front()
    }

    fn takes_requests(&self) -> bool {
        self.ours.max_concurrent_streams > 0
    }

    fn frame_at(&self, at: usize) -> Option<(u32, usize)> {
        let next = self.frames.partition_point(|(end, ..)| *end <= at);
        let start = next.checked_sub(1).map_or(0, |it| self.frames[it].0);
        let frame = self.frames.get(next).filter(|_| at > start);
        frame.map(|(end, stream, _)| (*stream, end - at))
    }

    fn moves(&self, stream: u32, read: Range<usize>) -> bool {
        let next = self.frames.partition_point(|(end, ..)| *end <= read.start);
        let mut frames = self.frames[next..].iter();
        frames.any(|(end, it, moving)| *it == stream && *moving > 0 && end - moving < read.end)
    }

    fn window(&self, id: u32, read: usize) -> usize {
        let unread = self.openings.iter().rev();
        let unread = unread.take_while(|(end, ..)| *end > read);
        let to_come: i64 = unread
            .filter(|(_, stream, _)| *stream == id)
            .map(|(.., more)| more)
            .sum();
        let stream = self.streams.get(&id);
        let window = stream.map_or(self.receive_window, |it| it.receive_window);
        usize::try_from(window - to_come).unwrap_or(0)
    }

    fn settled_at(&self) -> Option<usize> {
        self.settled_at
    }

    fn chat(&mut self, words: Chat) {
        let last = self.announced.back().unwrap_or(&self.ours);
        let settings = match words {
            Chat::Ping => {
                self.pings += 1;
                self.frame(PING, 0, 0, b"are you?");
                return;
            }
            Chat::Window(initial_window) => Settings {
                initial_window,
                ..*last
            },
            Chat::TableSize(header_table_size) => Settings {
                header_table_size,
                ..*last
            },
            Chat::Streams(max_concurrent_streams) => Settings {
                max_concurrent_streams,
                ..*last
            },
        };
        self.announce(settings);
    }
}
