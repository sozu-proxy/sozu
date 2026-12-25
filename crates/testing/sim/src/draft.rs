//! Messages to send, drawn at random.
//!
//! A [`Draft`] is a message before a version of HTTP carries it:
//! [`Draft::to_http1`] writes it as HTTP/1.1, and [`to_frames`] a few of them as
//! the frames of an HTTP/2 connection. Now and then one is cut, or something is
//! wrong in it. What is left to read then is for [`crate::message`] to say.

use std::collections::VecDeque;

use moonpool_walk::Rng;

use crate::{
    Text, hpack,
    http1::Kind,
    http2::{self, Frame},
    message::{Field, Start},
};

/// The stream of the message at this place.
pub fn stream_id(at: usize) -> u32 {
    2 * u32::try_from(at).expect("a few streams") + 1
}

pub fn place_of(stream: u32) -> usize {
    usize::try_from(stream / 2).expect("32 bits")
}

#[derive(Clone, Debug)]
pub struct Draft {
    /// Whether it answers a HEAD.
    pub answers_head: bool,
    /// The interim heads of a response, then the final one.
    heads: Vec<(Start, Vec<Field>)>,
    body: Vec<Text>,
    /// Whether its head says the length of its body.
    is_sized: bool,
    trailers: Vec<Field>,
}

/// Fields for either version.
const FIELDS: [(&str, &str); 8] = [
    ("x-a", "1"),
    ("x-a", ""),
    ("x-b", "a, b"),
    ("x-c", "\tc "),
    ("accept", "*/*"),
    ("te", "trailers"),
    ("trailer", "x-t"),
    ("http2-settings", "AAMAAABkAAQAAP__"),
];
const OF_A_REQUEST: [(&str, &str); 7] = [
    ("cookie", "a=1; b=2"),
    ("cookie", "c=d=e"),
    ("priority", "u=1, i"),
    ("priority", "u=5"),
    ("priority", "i, i=?0"),
    ("priority", "i=?1"),
    ("priority", "u=9, i=?0"),
];
const OF_A_RESPONSE: [(&str, &str); 6] = [
    ("set-cookie", "a=1; path=/"),
    ("set-cookie", "b=2"),
    ("cookie", "a=1"),
    ("host", "b"),
    ("server", "s"),
    ("priority", "u=1"),
];
/// Fields for HTTP/1.1 only.
const OF_A_CONNECTION: [(&str, &str); 6] = [
    ("Connection", "X-A"),
    ("Connection", "keep-alive, x-b"),
    ("Keep-Alive", "1"),
    ("Proxy-Connection", "close"),
    ("Upgrade", "h3"),
    ("TE", "gzip"),
];
/// The lines of the last two read as request lines.
const TRAILERS: [(&str, &str); 9] = [
    ("x-t", "1"),
    ("x-t", ""),
    ("grpc-status", "0"),
    ("trailer", "x"),
    ("te", "trailers"),
    ("host", "b"),
    ("content-type", "text/plain"),
    ("x-t", "/ HTTP/1.1"),
    ("get", "/a\thttp/1.0"),
];
/// What HTTP/2 refuses, most of the time: in the head of a request, in that of a
/// response, and in any field block.
const WRONG_IN_A_REQUEST: [(&str, &str); 20] = [
    (":method", "G(T"),
    (":method", "GET "),
    (":method", "connect"),
    (":method", "CONNECT"),
    (":method", ""),
    (":Method", "GET"),
    (":scheme", "ftp"),
    (":scheme", "HTTP"),
    (":scheme", "h2c"),
    (":scheme", ""),
    (":authority", "a\tb"),
    (":path", "a"),
    (":path", "/ a"),
    (":path", "/#a"),
    (":path", "*"),
    (":status", "200"),
    ("host", "other"),
    ("host", "a:81"),
    ("host", "a\x01"),
    ("cookie", "a=\x01"),
];
const WRONG_IN_A_RESPONSE: [(&str, &str); 7] = [
    (":status", "101"),
    (":status", "20"),
    (":status", "+20"),
    (":status", ""),
    (":Status", "200"),
    (":path", "/"),
    ("content-length", "7"),
];
const WRONG: [(&str, &str); 15] = [
    (":other", "a"),
    ("", "a"),
    ("X-A", "a"),
    ("x a", "a"),
    ("x-a:", "a"),
    ("x-a", "a\r\nb: c"),
    ("x-a", "\0"),
    ("connection", "close"),
    ("transfer-encoding", "chunked"),
    ("te", "gzip"),
    ("content-length", "1"),
    ("content-length", "+1"),
    ("content-length", ""),
    ("content-length", "1 "),
    ("content-length", "18446744073709551616"),
];

/// Most of the time a short one.
pub fn draw_length(rng: &mut Rng) -> usize {
    let most = match rng.below(8) {
        0 => 600,
        1..=3 => 60,
        _ => 6,
    };
    rng.index(most).unwrap_or_default()
}

pub fn draw_octets(length: usize, rng: &mut Rng) -> Vec<u8> {
    let octet = |_| u8::try_from(rng.below(256)).expect("eight bits");
    (0..length).map(octet).collect()
}

/// The value of a field, or a part of a body.
fn draw_text(most: usize, rng: &mut Rng) -> Text {
    let length = draw_length(rng).min(most);
    let octet = |_| *rng.pick(b"abc=;, \xE9").expect("not empty");
    let text: Vec<_> = (0..length).map(octet).collect();
    text.trim_ascii().into()
}

fn draw_fields(names: &[(&str, &str)], most: usize, rng: &mut Rng) -> Vec<Field> {
    let count = rng.index(most + 1).unwrap_or_default();
    let field = |_| {
        let (name, value) = *rng.pick(names).expect("not empty");
        let value = match rng.below(8) {
            0 if name.starts_with("x-") => draw_text(usize::MAX, rng),
            _ => value.into(),
        };
        (name.into(), value)
    };
    (0..count).map(field).collect()
}

impl Draft {
    /// No part of its body takes more than `most` octets.
    pub fn draw(kind: Kind, most: usize, rng: &mut Rng) -> Self {
        let mut heads = Vec::new();
        let (start, own) = match kind {
            Kind::Request => (Self::draw_request(rng), &OF_A_REQUEST[..]),
            Kind::Response => {
                while rng.chance(1, 4) {
                    let code = *rng.pick(&[100, 100, 103, 199]).expect("not empty");
                    let fields = draw_fields(&OF_A_RESPONSE, 2, rng);
                    heads.push((Start::Response(code), fields));
                }
                let codes = [200, 200, 214, 404, 204, 304];
                let code = *rng.pick(&codes).expect("not empty");
                (Start::Response(code), &OF_A_RESPONSE[..])
            }
        };
        heads.push((start, draw_fields(&[&FIELDS[..], own].concat(), 6, rng)));
        let mut draft = Draft {
            answers_head: kind == Kind::Response && rng.chance(1, 8),
            heads,
            body: Vec::new(),
            is_sized: rng.chance(1, 2),
            trailers: Vec::new(),
        };
        if !draft.has_no_body() {
            draft.body = (0..rng.below(6)).map(|_| draw_text(most, rng)).collect();
        }
        if rng.chance(1, 2) {
            let most = if rng.chance(1, 2) { 16 } else { 3 };
            draft.trailers = draw_fields(&TRAILERS, most, rng);
        }
        draft
    }

    fn draw_request(rng: &mut Rng) -> Start {
        let targets = [
            ("GET", "/"),
            ("GET", "/a?b=c"),
            ("POST", "/"),
            ("OPTIONS", "*"),
        ];
        let (method, path) = *rng.pick(&targets).expect("not empty");
        let authorities = ["a", "a:80", "b.c", "[::1]", "[::1]:80"];
        let authority = *rng.pick(&authorities).expect("not empty");
        Start::Request {
            method: method.into(),
            authority: Some(authority.into()),
            path: path.into(),
        }
    }

    fn has_no_body(&self) -> bool {
        let last = self.heads.last().map(|(start, _)| start);
        self.answers_head || matches!(last, Some(Start::Response(204 | 304)))
    }

    /// The length that a head gives. One without a body may give any.
    fn draw_content_length(&self, is_last: bool, rng: &mut Rng) -> Text {
        let length = match is_last && !self.has_no_body() {
            true => self.body.iter().map(|part| part.len()).sum(),
            false => rng.index(9).unwrap_or_default(),
        };
        (&length.to_string()).into()
    }

    /// What an HTTP/1.1 connection carries, and the size of the largest part of
    /// it that has to be in a buffer at once: a head, the size of the last
    /// chunk, or the trailers.
    pub fn to_http1(&self, rng: &mut Rng) -> (Vec<u8>, usize) {
        let mut wire = Vec::new();
        let mut largest = 0;
        let mut is_chunked = false;
        for (at, (start, fields)) in self.heads.iter().enumerate() {
            let head = wire.len();
            match start {
                Start::Request { method, path, .. } => {
                    wire.extend_from_slice(method);
                    wire.push(b' ');
                    let authority = authority(start);
                    if path.starts_with(b"/") && rng.chance(1, 8) {
                        wire.extend(b"http://");
                        wire.extend_from_slice(authority);
                    }
                    wire.extend_from_slice(path);
                    wire.extend(b" HTTP/1.1\r\n");
                    push_line(&mut wire, b"Host", authority, rng);
                }
                Start::Response(code) => {
                    wire.extend(format!("HTTP/1.1 {code} -\r\n").into_bytes());
                }
            }
            for (name, value) in fields {
                // A strict parser wants no octet above 0x7E there.
                let value: Vec<_> = value.iter().map(|octet| octet & 0x7F).collect();
                push_line(&mut wire, name, &value, rng);
            }
            for (name, value) in draw_fields(&OF_A_CONNECTION, 1, rng) {
                push_line(&mut wire, &name, &value, rng);
            }
            // Without either of these two, a request has no body, and a response
            // ends with its connection.
            let may_say_nothing = self.body.is_empty() || matches!(start, Start::Response(_));
            if at + 1 < self.heads.len() || *start == Start::Response(204) {
                // RFC 9110 §8.6, and RFC 9112 §6.1.
            } else if self.is_sized {
                let length = self.draw_content_length(true, rng);
                push_line(&mut wire, b"Content-Length", &length, rng);
            } else if !may_say_nothing || rng.chance(1, 2) {
                push_line(&mut wire, b"Transfer-Encoding", b"chunked", rng);
                is_chunked = !self.has_no_body();
            }
            wire.extend(b"\r\n");
            largest = largest.max(wire.len() - head);
        }
        for part in &self.body {
            if !is_chunked {
                wire.extend_from_slice(part);
            } else if !part.is_empty() {
                wire.extend(format!("{:x}\r\n", part.len()).into_bytes());
                wire.extend_from_slice(part);
                wire.extend(b"\r\n");
            }
        }
        if is_chunked {
            let digits = 1 + rng.index(20).unwrap_or_default();
            wire.extend(format!("{:0digits$}\r\n", 0).into_bytes());
            largest = largest.max(digits + 2);
            let trailers = wire.len();
            for (name, value) in &self.trailers {
                push_line(&mut wire, name, value, rng);
            }
            if rng.chance(1, 16) {
                wire.push(b'\0');
            }
            wire.extend(b"\r\n");
            largest = largest.max(wire.len() - trailers);
        }
        if rng.chance(1, 8) {
            wire.truncate(rng.index(wire.len()).unwrap_or_default());
        }
        (wire, largest)
    }

    /// What the frames of one stream say.
    fn to_units(&self, most: usize, rng: &mut Rng) -> VecDeque<Unit> {
        let mut units = Vec::new();
        for (at, (start, fields)) in self.heads.iter().enumerate() {
            let is_last = at + 1 == self.heads.len();
            let mut block = pseudo_headers(start, rng);
            block.extend(fields.iter().cloned());
            if matches!(start, Start::Request { .. }) && rng.chance(1, 4) {
                if rng.chance(1, 2) {
                    // As in a request made from HTTP/1.1 (RFC 7540 §8.1.2.3).
                    block.retain(|(name, _)| !name.is(":authority"));
                }
                // RFC 9112 §3.2: a second one is wrong, be it the same or not.
                for _ in 0..=usize::from(rng.chance(1, 8)) {
                    block.push(("host".into(), draw_host(authority(start), rng)));
                }
            }
            let is_sized = match start {
                Start::Response(100..=199 | 204) => rng.chance(1, 8),
                _ => is_last && self.is_sized,
            };
            if is_sized {
                let length = self.draw_content_length(is_last, rng);
                let times = if rng.chance(1, 8) { 2 } else { 1 };
                block.extend(vec![("content-length".into(), length); times]);
            }
            units.push(Unit::Block(block, false));
        }
        units.extend(self.body.iter().map(|part| Unit::Data(part.clone(), false)));
        if self.answers_head && rng.chance(1, 2) {
            units.push(Unit::Data(draw_text(most, rng), false));
        }
        if !self.trailers.is_empty() {
            units.push(Unit::Block(self.trailers.clone(), true));
        } else if let Some(Unit::Block(_, ends) | Unit::Data(_, ends)) = units.last_mut()
            && rng.chance(2, 3)
        {
            *ends = true;
        } else {
            units.push(Unit::Data(Text::default(), true));
        }
        if rng.chance(1, 4) {
            let own: &[_] = match self.heads[0].0 {
                Start::Request { .. } => &WRONG_IN_A_REQUEST,
                Start::Response(_) => &WRONG_IN_A_RESPONSE,
            };
            spoil(&mut units, own, rng);
        }
        // What comes behind the end of a stream is a matter for its connection.
        let end = units.iter().position(Unit::ends);
        units.truncate(end.map_or(units.len(), |end| end + 1));
        units.into()
    }
}

fn authority(start: &Start) -> &Text {
    match start {
        Start::Request { authority, .. } => authority.as_ref().expect("a draft has one"),
        Start::Response(_) => panic!("a response has no authority"),
    }
}

/// The same host in capitals. The port may be on either side alone (RFC 9113
/// §8.3.1 leaves it to the receiver to know the default one).
fn draw_host(authority: &Text, rng: &mut Rng) -> Text {
    let mut host = authority.to_ascii_uppercase();
    match host.strip_suffix(b":80") {
        Some(name) if rng.chance(1, 2) => host = name.to_vec(),
        None if rng.chance(1, 2) => host.extend(b":80"),
        _ => {}
    }
    Text(host)
}

fn push_line(wire: &mut Vec<u8>, name: &[u8], value: &[u8], rng: &mut Rng) {
    if rng.chance(1, 4) {
        wire.extend(name.to_ascii_uppercase());
    } else {
        wire.extend(name);
    }
    wire.extend(b": ");
    wire.extend(value);
    wire.extend(b"\r\n");
}

/// RFC 9113 §8.3, in any order.
fn pseudo_headers(start: &Start, rng: &mut Rng) -> Vec<Field> {
    let mut left: Vec<Field> = match start {
        Start::Request { method, path, .. } => {
            let scheme = *rng.pick(&["http", "https"]).expect("not empty");
            vec![
                (":method".into(), method.clone()),
                (":scheme".into(), scheme.into()),
                (":authority".into(), authority(start).clone()),
                (":path".into(), path.clone()),
            ]
        }
        Start::Response(code) => vec![(":status".into(), (&code.to_string()).into())],
    };
    let mut fields = Vec::new();
    while let Some(at) = rng.index(left.len()) {
        fields.push(left.swap_remove(at));
    }
    fields
}

/// What one or several frames say of a stream, and whether they end it.
#[derive(Clone, Debug)]
enum Unit {
    Block(Vec<Field>, bool),
    Data(Text, bool),
    Reset(u32),
}

impl Unit {
    fn ends(&self) -> bool {
        match self {
            Unit::Block(_, ends) | Unit::Data(_, ends) => *ends,
            Unit::Reset(_) => true,
        }
    }
}

/// Make something wrong in what a stream says, most of the time. `own` are some
/// fields that a message of its kind may not have.
fn spoil(units: &mut Vec<Unit>, own: &[(&str, &str)], rng: &mut Rng) {
    let at = rng.index(units.len()).unwrap_or_default();
    match rng.below(12) {
        // It never ends, or its sender gives it up.
        0 => units.truncate(at),
        1 => {
            let code = *rng.pick(&[0, 2, 8, 99]).expect("not empty");
            units.insert(at, Unit::Reset(code));
        }
        // A part is lost, comes twice, or comes too soon.
        2 => {
            units.remove(at);
        }
        3 => {
            let to = rng.index(units.len()).unwrap_or_default();
            units.insert(to, units[at].clone());
        }
        4 => {
            // The first one may be an interim head, which never ends a stream.
            let at = if rng.chance(1, 2) { 0 } else { at };
            if let Unit::Block(_, ends) = &mut units[at] {
                *ends = !*ends;
                units.push(Unit::Data(Text::default(), true));
            }
        }
        _ => {
            let blocks = units.iter_mut().filter_map(|unit| match unit {
                Unit::Block(fields, _) => Some(fields),
                _ => None,
            });
            let mut blocks: Vec<_> = blocks.collect();
            let at = rng.index(blocks.len()).expect("there is a head");
            let wrong = *rng.pick(&[own, &WRONG]).expect("not empty");
            let (name, value) = *rng.pick(wrong).expect("not empty");
            spoil_fields(blocks[at], (name.into(), value.into()), rng);
        }
    }
}

/// Lose a field, repeat one, add too many, or add this `wrong` one.
fn spoil_fields(fields: &mut Vec<Field>, wrong: Field, rng: &mut Rng) {
    // The pseudo-headers come first.
    let one = rng.index(fields.len().min(4));
    let anywhere = rng.index(fields.len() + 1).unwrap_or_default();
    let many = rng.index(12).unwrap_or_default();
    match (rng.below(12), one) {
        (0, Some(one)) => {
            fields.remove(one);
        }
        (1, Some(one)) => fields.insert(anywhere, fields[one].clone()),
        (2, _) => fields.push(("x-a".into(), Text(vec![b'a'; 32 * many]))),
        (3, _) => fields.extend(vec![("x-a".into(), Text::default()); many]),
        (4, _) => fields.push(("cookie".into(), (&";a".repeat(many)).into())),
        _ => {
            let is_same = |(name, _): &&mut Field| name.eq_ignore_ascii_case(&wrong.0);
            let right = fields.iter_mut().find(is_same);
            let is_pseudo = wrong.0.starts_with(b":");
            match (right, rng.below(4)) {
                (_, 0) => fields.insert(anywhere, wrong),
                (Some(right), _) => *right = wrong,
                (None, _) if is_pseudo => fields.insert(0, wrong),
                (None, _) => fields.push(wrong),
            }
        }
    }
}

/// The frames of a connection that carries `drafts`, each on the stream that
/// [`stream_id`] gives it, among others that say nothing of them. A DATA frame
/// takes `most` octets. Now and then one field block does not read, which is the
/// end of the connection.
pub fn to_frames(drafts: &[Draft], most: usize, rng: &mut Rng) -> Vec<Frame> {
    let mut streams: Vec<_> = drafts
        .iter()
        .map(|draft| draft.to_units(most, rng))
        .collect();
    let count = streams.iter().map(VecDeque::len).sum();
    let damaged = rng.index(count).filter(|_| rng.chance(1, 12));
    let mut table = hpack::Reader::default();
    let mut frames = Vec::new();
    for at in 0..count {
        if rng.chance(1, 6) {
            frames.push(draw_control_frame(rng));
        }
        let left: Vec<_> = (0..streams.len())
            .filter(|at| !streams[*at].is_empty())
            .collect();
        let place = *rng.pick(&left).expect("one is left");
        let stream = stream_id(place);
        if damaged == Some(at) {
            let mut block = table.write(&draw_fields(&FIELDS, 3, rng), rng);
            // The index 0, a string without its length, and a table too large.
            let ends = [&b"\x80"[..], b"\x40", b"\x3F\xFF\xFF\x7F"];
            block.extend(*rng.pick(&ends).expect("not empty"));
            push_block(&mut frames, stream, false, &block, rng);
            break;
        }
        match streams[place].pop_front().expect("one is left") {
            Unit::Block(fields, ends) => {
                let block = table.write(&fields, rng);
                assert_eq!(
                    table.read(&block),
                    (fields, true),
                    "it reads what it writes"
                );
                push_block(&mut frames, stream, ends, &block, rng);
            }
            Unit::Data(data, ends) => {
                // Its length takes an octet.
                let padding = rng.index((most - data.len()).min(256));
                let padding = padding.filter(|_| rng.chance(1, 4));
                let flags = if ends { http2::END_STREAM } else { 0 };
                frames.push(padded(http2::DATA, flags, stream, &data, padding));
            }
            Unit::Reset(code) => {
                frames.push(padded(
                    http2::RST_STREAM,
                    0,
                    stream,
                    &code.to_be_bytes(),
                    None,
                ));
            }
        }
    }
    frames
}

/// A frame with this many octets of padding, if it has some.
fn padded(kind: u8, flags: u8, stream: u32, data: &[u8], padding: Option<usize>) -> Frame {
    let mut payload = data.to_owned();
    let mut flags = flags;
    if let Some(padding) = padding {
        flags |= http2::PADDED;
        payload.insert(0, u8::try_from(padding).expect("one octet"));
        payload.resize(payload.len() + padding, 0);
    }
    Frame {
        kind,
        flags,
        stream,
        payload: Text(payload),
    }
}

/// The frames of a field block, cut anywhere.
fn push_block(frames: &mut Vec<Frame>, stream: u32, ends: bool, block: &[u8], rng: &mut Rng) {
    let mut left = block;
    let mut kind = http2::HEADERS;
    let mut flags = if ends { http2::END_STREAM } else { 0 };
    loop {
        let is_last = rng.chance(3, 4);
        let cut = match rng.index(left.len() + 1) {
            Some(cut) if !is_last => cut,
            _ => left.len(),
        };
        let mut fragment;
        (fragment, left) = (left[..cut].to_owned(), &left[cut..]);
        if is_last {
            flags |= http2::END_HEADERS;
        }
        let mut padding = None;
        if kind == http2::HEADERS {
            padding = rng.index(20).filter(|_| rng.chance(1, 4));
            if rng.chance(1, 4) {
                flags |= http2::PRIORITIZED;
                fragment.splice(..0, draw_octets(5, rng));
            }
        }
        frames.push(padded(kind, flags, stream, &fragment, padding));
        if is_last {
            return;
        }
        (kind, flags) = (http2::CONTINUATION, 0);
    }
}

/// A frame that says nothing of the messages.
fn draw_control_frame(rng: &mut Rng) -> Frame {
    let stream = stream_id(rng.index(4).unwrap_or_default());
    let kinds = [
        (http2::PRIORITY, stream, 5),
        (http2::SETTINGS, 0, 6),
        (http2::PING, 0, 8),
        (http2::WINDOW_UPDATE, 0, 4),
        (http2::WINDOW_UPDATE, stream, 4),
        (http2::PRIORITY_UPDATE, 0, 7),
        (0x42, stream, 3),
    ];
    let (kind, stream, length) = *rng.pick(&kinds).expect("not empty");
    padded(kind, 0, stream, &draw_octets(length, rng), None)
}

/// Any frame, most of the time close to what its kind allows.
pub fn draw_frame(rng: &mut Rng) -> Frame {
    let mut octet = |most| u8::try_from(rng.below(most)).expect("eight bits");
    let kind = match octet(8) {
        0 => octet(256),
        1 => http2::PRIORITY_UPDATE,
        _ => octet(10),
    };
    let flags = match octet(4) {
        0 => octet(256),
        1 => http2::PADDED | http2::PRIORITIZED,
        _ => 1 << octet(6),
    };
    let length = match rng.below(12) {
        // 64 settings, and the value of a priority of 1024 octets.
        0 => 6 * 64 + rng.index(8).unwrap_or_default(),
        1 => 4 + 1024 + rng.index(3).unwrap_or_default(),
        2 | 3 => 6 * rng.index(5).unwrap_or_default(),
        _ => rng.index(12).unwrap_or_default(),
    };
    let mut payload = draw_octets(length, rng);
    // The length of its padding.
    let padding = rng.index(length + 2).map(u8::try_from);
    if let (Some(first), Some(Ok(padding))) = (payload.first_mut(), padding) {
        *first = padding;
    }
    let stream = match rng.below(8) {
        0..=2 => 0,
        3 => u32::try_from(rng.below(1 << 31)).expect("31 bits"),
        _ => 1,
    };
    padded(kind, flags, stream, &payload, None)
}
