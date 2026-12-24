//! A reader of HTTP/2 messages (RFC 9113), to hold a codec to.
//!
//! [`Frame`] is one frame and [`Content`] what its payload says. A [`Reader`]
//! is given the frames that one end of a connection wrote, in order, and makes
//! messages of them. Whether a stream may be open, and what a window lets
//! through, is for its caller.
//!
//! # Where it follows `kawa` rather than the RFC
//!
//! So that a simulation of `kawa` fails on any other difference.
//!
//! `kawa` refuses what the RFC lets through:
//!
//! - a SETTINGS frame of more than 64 settings, and a PRIORITY_UPDATE frame whose
//!   value takes more than 1024 octets;
//! - a request with neither an `:authority` nor a `Host`, and one of CONNECT,
//!   whose method is in any case;
//! - two `Host` fields, even when they agree;
//! - the name of a field that is not a token, and a control character in a value
//!   or in a pseudo-header;
//! - whitespace around a `Host` or a `Content-Length`.
//!
//! `kawa` lets through what the RFC refuses:
//!
//! - whitespace around the value of any other field, which it removes (§8.2.1);
//! - `"` and `/` in the name of a field and in a method;
//! - any other character in an `:authority`, or in a `Host` that takes its place,
//!   and in a `:path` but `#` and a space.
//!
//! What a message may not have is counted on the block as it is read: a cookie
//! counts for each of its pairs.

use std::{collections::BTreeMap, ops::Range};

use crate::{
    Text, hpack,
    http1::Kind,
    message::{Field, Head, Message, Start, cookies},
};

pub const DATA: u8 = 0x0;
pub const HEADERS: u8 = 0x1;
pub const PRIORITY: u8 = 0x2;
pub const RST_STREAM: u8 = 0x3;
pub const SETTINGS: u8 = 0x4;
pub const PUSH_PROMISE: u8 = 0x5;
pub const PING: u8 = 0x6;
pub const GOAWAY: u8 = 0x7;
pub const WINDOW_UPDATE: u8 = 0x8;
pub const CONTINUATION: u8 = 0x9;
/// RFC 9218 §7.1.
pub const PRIORITY_UPDATE: u8 = 0x10;

pub const END_STREAM: u8 = 0x1;
pub const ACK: u8 = 0x1;
pub const END_HEADERS: u8 = 0x4;
pub const PADDED: u8 = 0x8;
/// The PRIORITY flag of a HEADERS frame.
pub const PRIORITIZED: u8 = 0x20;

/// §4.1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub flags: u8,
    pub stream: u32,
    pub payload: Text,
}

/// What a payload says. A range is a part of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    /// Without its padding, like the next one.
    Data(Range<usize>),
    Headers {
        priority: Option<Priority>,
        fragment: Range<usize>,
    },
    Priority(Priority),
    Reset(u32),
    Settings(Vec<(u16, u32)>),
    Ping(Range<usize>),
    GoAway {
        last: u32,
        code: u32,
        debug: Range<usize>,
    },
    WindowUpdate(u32),
    Continuation,
    PriorityUpdate {
        stream: u32,
        value: Range<usize>,
    },
    /// Of a kind that this reader does not know, which it ignores (§5.5).
    Unknown,
}

/// §5.3.2 of RFC 7540, which RFC 9113 deprecates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Priority {
    pub is_exclusive: bool,
    pub parent: u32,
    pub weight: u8,
}

/// Why a connection ends (§5.4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Protocol,
    FrameSize,
    /// A frame that comes behind the end of its stream (§5.1).
    StreamClosed,
    Compression,
}

impl Frame {
    /// The frame at the start of `wire`, once it is whole, and its length.
    pub fn read(wire: &[u8]) -> Option<(Frame, usize)> {
        let head = wire.get(..9)?;
        let end = 9 + usize::try_from(number(&head[..3])).expect("24 bits");
        let frame = Frame {
            kind: head[3],
            flags: head[4],
            // The first bit is reserved.
            stream: number(&head[5..]) & !(1 << 31),
            payload: Text::from(wire.get(9..end)?),
        };
        Some((frame, end))
    }

    pub fn write(&self, wire: &mut Vec<u8>) {
        let length = u32::try_from(self.payload.len()).expect("24 bits");
        wire.extend(&length.to_be_bytes()[1..]);
        wire.extend([self.kind, self.flags]);
        wire.extend(self.stream.to_be_bytes());
        wire.extend(&self.payload[..]);
    }

    pub fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    /// §6, and §7.1 of RFC 9218.
    pub fn content(&self) -> Result<Content, Error> {
        let payload = &self.payload;
        let length = payload.len();
        match self.kind {
            DATA | HEADERS | PRIORITY | RST_STREAM | PUSH_PROMISE | CONTINUATION
                if self.stream == 0 =>
            {
                return Err(Error::Protocol);
            }
            SETTINGS | PING | GOAWAY | PRIORITY_UPDATE if self.stream != 0 => {
                return Err(Error::Protocol);
            }
            _ => {}
        }
        let has_right_length = match self.kind {
            PRIORITY => length == 5,
            RST_STREAM | WINDOW_UPDATE => length == 4,
            SETTINGS if self.has(ACK) => length == 0,
            SETTINGS => length.is_multiple_of(6) && length <= 64 * 6,
            PING => length == 8,
            GOAWAY => length >= 8,
            PRIORITY_UPDATE => length >= 4,
            _ => true,
        };
        if !has_right_length {
            return Err(Error::FrameSize);
        }
        Ok(match self.kind {
            DATA => Content::Data(self.unpadded(0)?),
            HEADERS if self.has(PRIORITIZED) => {
                let fragment = self.unpadded(5)?;
                let priority = &payload[fragment.start - 5..fragment.start];
                Content::Headers {
                    priority: Some(Priority::read(priority)),
                    fragment,
                }
            }
            HEADERS => Content::Headers {
                priority: None,
                fragment: self.unpadded(0)?,
            },
            PRIORITY => Content::Priority(Priority::read(payload)),
            RST_STREAM => Content::Reset(number(payload)),
            SETTINGS => {
                let setting = |octets: &[u8]| {
                    let name = u16::from_be_bytes([octets[0], octets[1]]);
                    (name, number(&octets[2..]))
                };
                Content::Settings(payload.chunks(6).map(setting).collect())
            }
            // Nobody asked for one (§8.4).
            PUSH_PROMISE => return Err(Error::Protocol),
            PING => Content::Ping(0..8),
            GOAWAY => Content::GoAway {
                last: number(&payload[..4]) & !(1 << 31),
                code: number(&payload[4..8]),
                debug: 8..length,
            },
            WINDOW_UPDATE => Content::WindowUpdate(number(payload) & !(1 << 31)),
            CONTINUATION => Content::Continuation,
            PRIORITY_UPDATE if length > 4 + 1024 => return Err(Error::Protocol),
            PRIORITY_UPDATE => Content::PriorityUpdate {
                stream: number(&payload[..4]) & !(1 << 31),
                value: 4..length,
            },
            _ => Content::Unknown,
        })
    }

    /// What is behind the first `fixed` octets, without the padding that §6.1
    /// puts around them all.
    fn unpadded(&self, fixed: usize) -> Result<Range<usize>, Error> {
        let (start, end) = if self.has(PADDED) {
            let padding = usize::from(*self.payload.first().ok_or(Error::FrameSize)?);
            let end = self.payload.len().checked_sub(padding);
            (1, end.filter(|end| *end > 0).ok_or(Error::Protocol)?)
        } else {
            (0, self.payload.len())
        };
        if start + fixed > self.payload.len() {
            Err(Error::FrameSize)
        } else if start + fixed > end {
            Err(Error::Protocol)
        } else {
            Ok(start + fixed..end)
        }
    }
}

impl Priority {
    fn read(octets: &[u8]) -> Self {
        let parent = number(&octets[..4]);
        Priority {
            is_exclusive: parent >= 1 << 31,
            parent: parent & !(1 << 31),
            weight: octets[4],
        }
    }
}

fn number(octets: &[u8]) -> u32 {
    let next = |number: u32, octet: &u8| number << 8 | u32::from(*octet);
    octets.iter().fold(0, next)
}

/// How a stream ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// With its message.
    Whole,
    /// With a RST_STREAM of this code.
    Reset(u32),
    /// Its message is malformed (§8.1.1).
    Refused(Why),
}

/// What is wrong in a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// A pseudo-header is unknown, repeated, empty or missing.
    Pseudo,
    Method,
    Scheme,
    Path,
    Status,
    /// The name of a field. A pseudo-header behind a field is one.
    Name,
    Value,
    /// A field is for the connection of another version (§8.2.2).
    Connection,
    /// `Host` comes twice, names another host than `:authority`, or cannot take
    /// its place.
    Host,
    /// A `Content-Length` is not a number, or not that of the body.
    Length,
    /// The head of an interim response ends its stream.
    Interim,
    /// There is a body where there is none: before the head, or behind one that
    /// ends alone.
    Body,
    /// Trailers do not end their stream.
    Trailers,
    TooLarge,
    TooMany,
}

/// The largest field block that a reader takes.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// How many octets it may take, with 32 more a field (§6.5.2).
    pub size: usize,
    pub fields: usize,
}

/// One stream, in one direction.
#[derive(Clone, Debug, Default)]
pub struct Stream {
    pub answers_head: bool,
    /// Whether the reader left it with a RST_STREAM (§5.4.2). It reads the rest
    /// for the connection only.
    pub is_left: bool,
    pub message: Message,
    /// Whether its last head was the end of it.
    pub is_only_a_head: bool,
    pub end: Option<End>,
}

/// What one end of a connection knows of the other one.
#[derive(Clone, Debug)]
pub struct Reader {
    kind: Kind,
    limits: Limits,
    pub table: hpack::Reader,
    pub streams: BTreeMap<u32, Stream>,
    /// The block that CONTINUATION frames will end: its stream, whether it ends
    /// it, and what came.
    block: Option<(u32, bool, Vec<u8>)>,
}

impl Reader {
    pub fn new(kind: Kind, limits: Limits) -> Self {
        Reader {
            kind,
            limits,
            table: hpack::Reader::default(),
            streams: BTreeMap::new(),
            block: None,
        }
    }

    /// Whether the next frame has to be a CONTINUATION.
    pub fn is_in_block(&self) -> bool {
        self.block.is_some()
    }

    pub fn take(&mut self, frame: &Frame) -> Result<(), Error> {
        let content = frame.content()?;
        // §6.10.
        let continues = content == Content::Continuation;
        let expected = self.block.as_ref().map(|(stream, ..)| *stream);
        if expected != continues.then_some(frame.stream) {
            return Err(Error::Protocol);
        }
        if matches!(frame.kind, DATA | HEADERS | RST_STREAM) {
            let stream = self.streams.entry(frame.stream).or_default();
            // §5.1: its sender may still give up a stream that it ended.
            let is_closed = match stream.end {
                Some(End::Whole) => frame.kind != RST_STREAM,
                Some(End::Reset(_)) => true,
                Some(End::Refused(_)) | None => false,
            };
            if is_closed && !stream.is_left {
                return Err(Error::StreamClosed);
            }
        }
        match content {
            Content::Data(data) => {
                let ends = frame.has(END_STREAM);
                self.on(frame.stream, |stream, _, _| {
                    stream.data(&frame.payload[data], ends)
                });
                return Ok(());
            }
            Content::Reset(code) => {
                let stream = self.streams.entry(frame.stream).or_default();
                stream.end.get_or_insert(End::Reset(code));
                return Ok(());
            }
            Content::Headers { fragment, .. } => {
                let block = frame.payload[fragment].to_vec();
                self.block = Some((frame.stream, frame.has(END_STREAM), block));
            }
            Content::Continuation => {
                let (_, _, block) = self.block.as_mut().expect("checked above");
                block.extend(&frame.payload[..]);
            }
            _ => return Ok(()),
        }
        if frame.has(END_HEADERS) {
            let (stream, ends, block) = self.block.take().expect("just set");
            let (fields, is_right) = self.table.read(&block);
            if !is_right {
                return Err(Error::Compression);
            }
            self.on(stream, |stream, kind, limits| {
                stream.block(kind, limits, fields, ends)
            });
        }
        Ok(())
    }

    /// Let a stream read, unless nothing can change it any more. What it refuses
    /// adds nothing to its message.
    fn on(&mut self, id: u32, read: impl FnOnce(&mut Stream, Kind, Limits) -> Result<bool, Why>) {
        let stream = self.streams.entry(id).or_default();
        if stream.is_left || stream.end.is_some() {
            return;
        }
        let mut next = stream.clone();
        match read(&mut next, self.kind, self.limits) {
            Err(why) => stream.end = Some(End::Refused(why)),
            Ok(ends) => {
                next.end = ends.then_some(End::Whole);
                next.message.is_whole = ends;
                *stream = next;
            }
        }
    }
}

/// Each answers whether the stream ends there.
impl Stream {
    /// Whether the body is always empty (RFC 9110 §6.4.1).
    fn has_no_body(&self) -> bool {
        self.answers_head || self.message.heads.last().is_some_and(Head::ends_alone)
    }

    fn block(
        &mut self,
        kind: Kind,
        limits: Limits,
        fields: Vec<Field>,
        ends: bool,
    ) -> Result<bool, Why> {
        let size = |(name, value): &Field| name.len() + value.len() + 32;
        if fields.iter().map(size).sum::<usize>() > limits.size {
            return Err(Why::TooLarge);
        }
        let is_head = self.message.awaits_head();
        let more = |(name, value): &Field| {
            let is_cookie = is_head && kind == Kind::Request && name.is("cookie");
            let pairs = if is_cookie { cookies(value).count() } else { 1 };
            pairs.max(1)
        };
        if fields.iter().map(more).sum::<usize>() > limits.fields {
            return Err(Why::TooMany);
        }
        if !is_head {
            // §8.1.
            if !ends {
                return Err(Why::Trailers);
            }
            self.message.trailers = fields.into_iter().map(field).collect::<Result<_, _>>()?;
        } else {
            let head = head(kind, fields)?;
            if head.is_interim() && ends {
                return Err(Why::Interim);
            }
            self.message.heads.push(head);
            self.is_only_a_head = ends;
        }
        self.check_length(ends)?;
        Ok(ends)
    }

    fn data(&mut self, data: &[u8], ends: bool) -> Result<bool, Why> {
        if self.message.awaits_head() {
            return Err(Why::Body);
        }
        if !self.has_no_body() {
            self.message.body.0.extend(data);
        } else if !data.is_empty() && !self.answers_head {
            return Err(Why::Body);
        }
        self.check_length(ends)?;
        Ok(ends)
    }

    /// §8.1.1.
    fn check_length(&self, ends: bool) -> Result<(), Why> {
        let length = self.message.heads.last().and_then(|head| head.length);
        let came = self.message.body.len();
        match length {
            _ if self.has_no_body() => Ok(()),
            Some(length) if came > length || (ends && came < length) => Err(Why::Length),
            _ => Ok(()),
        }
    }
}

/// §8.3.
fn head(kind: Kind, mut fields: Vec<Field>) -> Result<Head, Why> {
    let is_pseudo = |(name, _): &&Field| name.starts_with(b":");
    let others = fields.split_off(fields.iter().take_while(is_pseudo).count());
    let mut pseudo = BTreeMap::new();
    for (name, value) in fields {
        if !is_pseudo_value(&value) {
            return Err(Why::Pseudo);
        }
        if pseudo.insert(name, value).is_some() {
            return Err(Why::Pseudo);
        }
    }
    let mut take = |name: &[u8]| pseudo.remove(&name.into()).ok_or(Why::Pseudo);
    let start = match kind {
        Kind::Request => {
            let (method, scheme) = (take(b":method")?, take(b":scheme")?);
            let (authority, path) = (take(b":authority").ok(), take(b":path")?);
            if !method.iter().all(is_tchar) || method.is("CONNECT") {
                return Err(Why::Method);
            }
            if !matches!(&scheme[..], b"http" | b"https") {
                return Err(Why::Scheme);
            }
            let is_star = &path[..] == b"*" && &method[..] == b"OPTIONS";
            if !(path.starts_with(b"/") || is_star)
                || path.iter().any(|octet| b"# ".contains(octet))
            {
                return Err(Why::Path);
            }
            Start::Request {
                method,
                authority: Some(authority_of(authority, &others)?),
                path,
            }
        }
        Kind::Response => match take(b":status")?[..] {
            // §8.6.
            [b'1', b'0', b'1'] => return Err(Why::Status),
            [a @ b'0'..=b'9', b @ b'0'..=b'9', c @ b'0'..=b'9'] => {
                let digits = [a, b, c].map(|digit| u16::from(digit - b'0'));
                Start::Response(digits[0] * 100 + digits[1] * 10 + digits[2])
            }
            _ => return Err(Why::Status),
        },
    };
    if !pseudo.is_empty() {
        return Err(Why::Pseudo);
    }

    let mut lengths = others
        .iter()
        .filter(|(name, _)| name.is("content-length"))
        .map(|(_, value)| value);
    if let Some(first) = lengths.next() {
        let is_number = first.iter().all(u8::is_ascii_digit) && !first.is_empty();
        let is_small = first.len() < 19;
        if !is_number || !is_small || lengths.any(|other| other != first) {
            return Err(Why::Length);
        }
    }
    let others = others.into_iter().map(field);
    Ok(Head::new(start, others.collect::<Result<_, _>>()?))
}

/// §8.3.1: where a request goes. It is for `Host` to say in one without an
/// `:authority`, as those are that an intermediary makes from HTTP/1.1 by the
/// rules of RFC 7540 (§8.1.2.3).
fn authority_of(pseudo: Option<Text>, others: &[Field]) -> Result<Text, Why> {
    let mut hosts = others.iter().filter(|(name, _)| name.is("host"));
    let host = hosts.next().map(|(_, host)| host);
    if hosts.next().is_some() {
        return Err(Why::Host);
    }
    match (pseudo, host) {
        (None, None) => Err(Why::Pseudo),
        (Some(authority), None) => Ok(authority),
        (Some(authority), Some(host)) if is_same_host(host, &authority) => Ok(authority),
        (None, Some(host)) if is_pseudo_value(host) && host.trim_ascii() == &host[..] => {
            Ok(host.clone())
        }
        (_, Some(_)) => Err(Why::Host),
    }
}

/// The octets that `kawa` takes in the value of a pseudo-header.
fn is_pseudo_value(value: &[u8]) -> bool {
    !value.is_empty() && !value.iter().any(u8::is_ascii_control)
}

/// §8.2.1 and §8.2.2.
fn field((name, value): Field) -> Result<Field, Why> {
    const OF_A_CONNECTION: [&[u8]; 5] = [
        b"connection",
        b"proxy-connection",
        b"keep-alive",
        b"transfer-encoding",
        b"upgrade",
    ];
    let is_lower = |octet: &u8| is_tchar(octet) && !octet.is_ascii_uppercase();
    if name.is_empty() || !name.iter().all(is_lower) {
        return Err(Why::Name);
    }
    if OF_A_CONNECTION.contains(&&name[..]) || (name.is("te") && !value.is("trailers")) {
        return Err(Why::Connection);
    }
    let is_wrong = |octet: &u8| octet.is_ascii_control() && *octet != b'\t';
    if value.iter().any(is_wrong) {
        return Err(Why::Value);
    }
    let value = Text::from(value.trim_ascii());
    Ok((name, value))
}

/// RFC 9110 §5.6.2: `token = 1*tchar`. Two of these are not in it.
fn is_tchar(octet: &u8) -> bool {
    octet.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~\"/".contains(octet)
}

/// §8.3.1: whether they name the same host. A port that only one of them has is
/// the default one.
fn is_same_host(one: &[u8], other: &[u8]) -> bool {
    let halves = |text: &[u8]| {
        let digits = text.iter().rev().take_while(|octet| octet.is_ascii_digit());
        let colon = text.len() - digits.count();
        match text[..colon].strip_suffix(b":") {
            Some(name) if colon < text.len() => (name.to_vec(), Some(text[colon..].to_vec())),
            _ => (text.to_vec(), None),
        }
    };
    let ((one, port), (other, other_port)) = (halves(one), halves(other));
    one.eq_ignore_ascii_case(&other)
        && (port.is_none() || other_port.is_none() || port == other_port)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A field block without a table (§6.2.2 of RFC 7541).
    fn block(fields: &[(&str, &str)]) -> Vec<u8> {
        let mut block = Vec::new();
        for (name, value) in fields {
            block.push(0);
            for text in [name, value] {
                block.push(u8::try_from(text.len()).expect("a short text"));
                block.extend(text.as_bytes());
            }
        }
        block
    }

    fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Frame {
        let payload = payload.into();
        Frame {
            kind,
            flags,
            stream,
            payload,
        }
    }

    fn reader(kind: Kind) -> Reader {
        let limits = Limits {
            size: 450,
            fields: 9,
        };
        Reader::new(kind, limits)
    }

    fn fields(fields: &[(&str, &str)]) -> Vec<Field> {
        let field = |(name, value): &(&str, &str)| (Text::from(*name), Text::from(*value));
        fields.iter().map(field).collect()
    }

    #[test]
    fn a_frame_is_read_once_it_is_whole() {
        let sent = frame(DATA, END_STREAM, 5, b"hello");
        let mut wire = Vec::new();
        sent.write(&mut wire);
        assert_eq!(wire, b"\0\0\x05\0\x01\0\0\0\x05hello");
        assert_eq!(Frame::read(&wire[..13]), None);
        assert_eq!(Frame::read(&wire[..8]), None);
        // The first bit of a stream says nothing (§4.1).
        wire[5] = 0x80;
        wire.extend(b"behind");
        assert_eq!(Frame::read(&wire), Some((sent, 14)));
    }

    #[test]
    fn what_a_payload_says() {
        let priority = Priority {
            is_exclusive: true,
            parent: 3,
            weight: 16,
        };
        for (kind, flags, stream, payload, content) in [
            (DATA, END_STREAM, 1, &b"ab"[..], Ok(Content::Data(0..2))),
            (DATA, PADDED, 1, b"\x02ab\0\0", Ok(Content::Data(1..3))),
            (DATA, PADDED, 1, b"\0", Ok(Content::Data(1..1))),
            (DATA, PADDED, 1, b"\x01", Err(Error::Protocol)),
            (DATA, PADDED, 1, b"", Err(Error::FrameSize)),
            (DATA, 0, 0, b"", Err(Error::Protocol)),
            (
                HEADERS,
                PADDED | PRIORITIZED,
                1,
                b"\x01\x80\0\0\x03\x10x\0",
                Ok(Content::Headers {
                    priority: Some(priority),
                    fragment: 6..7,
                }),
            ),
            (HEADERS, PRIORITIZED, 1, b"\0\0\0\0", Err(Error::FrameSize)),
            (
                HEADERS,
                PADDED | PRIORITIZED,
                1,
                b"\x02\0\0\0\0\0\0",
                Err(Error::Protocol),
            ),
            (
                PRIORITY,
                0,
                1,
                b"\x80\0\0\x03\x10",
                Ok(Content::Priority(priority)),
            ),
            (PRIORITY, 0, 1, b"\0\0\0\0", Err(Error::FrameSize)),
            (RST_STREAM, 0, 1, b"\0\0\x01\x08", Ok(Content::Reset(264))),
            (RST_STREAM, 0, 1, b"\0\0\0\0\0", Err(Error::FrameSize)),
            (
                SETTINGS,
                0,
                0,
                b"\0\x04\0\x01\0\0\x12\x34\x80\0\0\0",
                Ok(Content::Settings(vec![(4, 65536), (0x1234, 1 << 31)])),
            ),
            (SETTINGS, ACK, 0, b"", Ok(Content::Settings(Vec::new()))),
            (SETTINGS, ACK, 0, &[0; 6], Err(Error::FrameSize)),
            (SETTINGS, 0, 0, &[0; 7], Err(Error::FrameSize)),
            (SETTINGS, 0, 1, b"", Err(Error::Protocol)),
            (PUSH_PROMISE, END_HEADERS, 1, &[0; 4], Err(Error::Protocol)),
            (PING, ACK, 0, b"01234567", Ok(Content::Ping(0..8))),
            (PING, 0, 0, b"0123456", Err(Error::FrameSize)),
            (
                GOAWAY,
                0,
                0,
                b"\x80\0\0\x07\0\0\0\x02why",
                Ok(Content::GoAway {
                    last: 7,
                    code: 2,
                    debug: 8..11,
                }),
            ),
            (GOAWAY, 0, 0, &[0; 7], Err(Error::FrameSize)),
            (
                WINDOW_UPDATE,
                0,
                0,
                b"\x80\0\0\x01",
                Ok(Content::WindowUpdate(1)),
            ),
            (WINDOW_UPDATE, 0, 1, b"", Err(Error::FrameSize)),
            (CONTINUATION, 0, 0, b"", Err(Error::Protocol)),
            (
                PRIORITY_UPDATE,
                0,
                0,
                b"\0\0\0\x05u=1",
                Ok(Content::PriorityUpdate {
                    stream: 5,
                    value: 4..7,
                }),
            ),
            (PRIORITY_UPDATE, 0, 0, b"\0\0\0", Err(Error::FrameSize)),
            (0xFF, 0xFF, 0, b"?", Ok(Content::Unknown)),
        ] {
            let frame = frame(kind, flags, stream, payload);
            assert_eq!(frame.content(), content, "{frame:?}");
        }
    }

    /// Two messages, one inside the other, and a block in three frames.
    #[test]
    fn a_connection_carries_messages() {
        let head = block(&[
            (":method", "POST"),
            (":scheme", "https"),
            (":authority", "a:443"),
            (":path", "/?b"),
            ("cookie", "a=1; b"),
            ("host", "A"),
            ("content-length", "5"),
            ("x-a", "\tb "),
        ]);
        let other = block(&[
            (":method", "OPTIONS"),
            (":path", "*"),
            (":authority", "b"),
            (":scheme", "http"),
            ("cookie", "c=\"d=e\""),
            ("cookie", "a=2"),
        ]);
        let trailers = block(&[("cookie", "f")]);
        let whole = END_HEADERS | END_STREAM;
        let mut reader = reader(Kind::Request);
        for (frame, is_in_block) in [
            (frame(SETTINGS, 0, 0, b""), false),
            (frame(HEADERS, 0, 1, &head[..20]), true),
            (frame(CONTINUATION, 0, 1, &head[20..30]), true),
            (frame(CONTINUATION, END_HEADERS, 1, &head[30..]), false),
            (frame(DATA, 0, 1, b"he"), false),
            (frame(HEADERS, whole, 3, &other), false),
            (frame(DATA, PADDED, 1, b"\x01llo\0"), false),
            (frame(PRIORITY, 0, 3, &[0; 5]), false),
            (frame(HEADERS, whole, 1, &trailers), false),
        ] {
            assert_eq!(reader.take(&frame), Ok(()), "{frame:?}");
            assert_eq!(reader.is_in_block(), is_in_block, "{frame:?}");
        }
        let post = Head {
            start: Start::Request {
                method: Text::from("POST"),
                authority: Some(Text::from("a:443")),
                path: Text::from("/?b"),
            },
            fields: fields(&[("x-a", "b")]),
            cookies: fields(&[("a", "1"), ("b", "")]),
            length: Some(5),
        };
        let options = Head {
            start: Start::Request {
                method: Text::from("OPTIONS"),
                authority: Some(Text::from("b")),
                path: Text::from("*"),
            },
            fields: Vec::new(),
            cookies: fields(&[("c", "\"d=e\""), ("a", "2")]),
            length: None,
        };
        let ends: Vec<_> = reader.streams.values().map(|stream| stream.end).collect();
        assert_eq!(ends, [Some(End::Whole); 2]);
        assert_eq!(
            reader.streams[&1].message,
            Message {
                heads: vec![post],
                body: Text::from("hello"),
                trailers: fields(&[("cookie", "f")]),
                is_whole: true,
            }
        );
        assert_eq!(
            reader.streams[&3].message,
            Message {
                heads: vec![options],
                is_whole: true,
                ..Message::default()
            }
        );
    }

    #[test]
    fn what_is_wrong_in_the_head_of_a_request() {
        let right = [
            (":method", "GET"),
            (":scheme", "http"),
            (":authority", "a"),
            (":path", "/"),
        ];
        let with = |name: &'static str, value: &'static str| {
            let mut head = right.to_vec();
            match head.iter_mut().find(|(other, _)| *other == name) {
                Some(field) => field.1 = value,
                None => head.push((name, value)),
            }
            head
        };
        let twice = |field: (&'static str, &'static str)| [&right[..], &[field]].concat();
        let without_authority = |hosts: &[&'static str]| {
            let hosts = hosts.iter().map(|host| ("host", *host));
            [right[0], right[1], right[3]]
                .into_iter()
                .chain(hosts)
                .collect()
        };
        for (head, end) in [
            (right.to_vec(), End::Whole),
            (right[1..].to_vec(), End::Refused(Why::Pseudo)),
            (right[..3].to_vec(), End::Refused(Why::Pseudo)),
            (twice((":path", "/")), End::Refused(Why::Pseudo)),
            (with(":status", "200"), End::Refused(Why::Pseudo)),
            (with(":authority", ""), End::Refused(Why::Pseudo)),
            (with(":authority", "a\tb"), End::Refused(Why::Pseudo)),
            (with(":method", "G(T"), End::Refused(Why::Method)),
            (with(":method", "Connect"), End::Refused(Why::Method)),
            (with(":scheme", "HTTP"), End::Refused(Why::Scheme)),
            (with(":path", "*"), End::Refused(Why::Path)),
            (with(":path", "a"), End::Refused(Why::Path)),
            (with(":path", "/#a"), End::Refused(Why::Path)),
            (with(":path", "/ a"), End::Refused(Why::Path)),
            (with("x-a", ""), End::Whole),
            (with("", "a"), End::Refused(Why::Name)),
            (with("X-A", "a"), End::Refused(Why::Name)),
            (with("x a", "a"), End::Refused(Why::Name)),
            (with("x-a", "a\r\nb: c"), End::Refused(Why::Value)),
            (with("x-a", "a\tb"), End::Whole),
            (with("connection", "close"), End::Refused(Why::Connection)),
            (with("transfer-encoding", ""), End::Refused(Why::Connection)),
            (with("te", "Trailers"), End::Whole),
            (with("te", "trailers, a"), End::Refused(Why::Connection)),
            (with("host", "A:80"), End::Whole),
            (with("host", "b"), End::Refused(Why::Host)),
            (with("host", "a "), End::Refused(Why::Host)),
            (without_authority(&[]), End::Refused(Why::Pseudo)),
            (without_authority(&["b"]), End::Whole),
            (without_authority(&["b", "b"]), End::Refused(Why::Host)),
            (without_authority(&[""]), End::Refused(Why::Host)),
            (without_authority(&["b "]), End::Refused(Why::Host)),
            (without_authority(&["b\tc"]), End::Refused(Why::Host)),
            (with("content-length", "0"), End::Whole),
            (with("content-length", "1"), End::Refused(Why::Length)),
            (with("content-length", "+0"), End::Refused(Why::Length)),
            (with("content-length", ""), End::Refused(Why::Length)),
            (with("content-length", " 0"), End::Refused(Why::Length)),
            (with("cookie", "a;b;c;d;e;"), End::Whole),
            (with("cookie", "a;b;c;d;e;f"), End::Refused(Why::TooMany)),
        ] {
            let mut reader = reader(Kind::Request);
            let frame = frame(HEADERS, END_HEADERS | END_STREAM, 1, &block(&head));
            assert_eq!(reader.take(&frame), Ok(()));
            assert_eq!(reader.streams[&1].end, Some(end), "{head:?}");
            let message = &reader.streams[&1].message;
            assert_eq!(message.is_whole, end == End::Whole, "{head:?}");
        }
        let long = "-".repeat(120);
        let head = [&right[..], &[("x-a", &long), ("x-b", &long)]].concat();
        let mut reader = reader(Kind::Request);
        let frame = frame(HEADERS, END_HEADERS, 1, &block(&head));
        assert_eq!(reader.take(&frame), Ok(()));
        let end = reader.streams[&1].end;
        assert_eq!(end, Some(End::Refused(Why::TooLarge)));
    }

    /// `H` is a HEADERS frame, `D` a DATA frame, and `!` ends the stream.
    #[test]
    fn what_a_response_is_made_of() {
        let refused = |why| Some(End::Refused(why));
        for (answers_head, frames, end) in [
            (false, "H100 H103 H200 Dab !", Some(End::Whole)),
            (false, "H100", None),
            (false, "H200 Dab", None),
            (false, "H100 !", refused(Why::Interim)),
            (false, "H101", refused(Why::Status)),
            (false, "H20", refused(Why::Status)),
            (false, "H+20", refused(Why::Status)),
            (false, "Dab", refused(Why::Body)),
            (false, "H100 Dab", refused(Why::Body)),
            (false, "H204 !", Some(End::Whole)),
            (false, "H204 Dab", refused(Why::Body)),
            (false, "H204 D !", Some(End::Whole)),
            (true, "H200 Dab !", Some(End::Whole)),
            (false, "H200 Dab Tx-a !", Some(End::Whole)),
            (false, "H200 Tx-a", refused(Why::Trailers)),
            (false, "H200 T:status !", refused(Why::Name)),
            (false, "H200 L2 Dab !", Some(End::Whole)),
            (false, "H200 L2 Dabc", refused(Why::Length)),
            (false, "H200 L2 Da !", refused(Why::Length)),
            (false, "H200 L2 Da Tx-a !", refused(Why::Length)),
            (true, "H200 L2 !", Some(End::Whole)),
            (false, "H304 L2 !", Some(End::Whole)),
        ] {
            let mut reader = reader(Kind::Response);
            let stream = reader.streams.entry(1).or_default();
            stream.answers_head = answers_head;
            let mut words = frames.split(' ').peekable();
            while let Some(word) = words.next() {
                let (kind, text) = word.split_at(1);
                let length = words.next_if(|next| next.starts_with('L'));
                let ends = words.next_if_eq(&"!").map_or(0, |_| END_STREAM);
                let mut head = match kind {
                    "H" => vec![(":status", text)],
                    "T" => vec![(text, "")],
                    _ => Vec::new(),
                };
                head.extend(length.map(|length| ("content-length", &length[1..])));
                let frame = match kind {
                    "D" => frame(DATA, ends, 1, text.as_bytes()),
                    _ => frame(HEADERS, END_HEADERS | ends, 1, &block(&head)),
                };
                assert_eq!(reader.take(&frame), Ok(()), "{frames}");
            }
            assert_eq!(reader.streams[&1].end, end, "{frames}");
        }
    }

    #[test]
    fn what_ends_the_connection() {
        let head = block(&[(":status", "200")]);
        let whole = frame(HEADERS, END_HEADERS | END_STREAM, 1, &head);
        let open = frame(HEADERS, 0, 1, &head);
        let reset = frame(RST_STREAM, 0, 1, &[0; 4]);
        let empty = |kind, stream| frame(kind, 0, stream, b"");
        for (before, last, error) in [
            (None, empty(CONTINUATION, 1), Error::Protocol),
            (Some(&open), empty(DATA, 1), Error::Protocol),
            (Some(&open), empty(SETTINGS, 0), Error::Protocol),
            (Some(&open), empty(CONTINUATION, 3), Error::Protocol),
            (Some(&whole), empty(DATA, 1), Error::StreamClosed),
            (Some(&whole), whole.clone(), Error::StreamClosed),
            (Some(&reset), reset.clone(), Error::StreamClosed),
            (
                None,
                frame(HEADERS, END_HEADERS, 1, b"\x80"),
                Error::Compression,
            ),
            (None, empty(PING, 0), Error::FrameSize),
        ] {
            let mut reader = reader(Kind::Response);
            assert!(before.is_none_or(|frame| reader.take(frame) == Ok(())));
            assert_eq!(reader.take(&last), Err(error), "{before:?} {last:?}");
        }
        // Its sender gives it up too late to take anything back.
        let mut one = reader(Kind::Response);
        assert_eq!([one.take(&whole), one.take(&reset)], [Ok(()); 2]);
        assert_eq!(one.streams[&1].end, Some(End::Whole));
        // One that the reader left goes on for a while.
        let mut reader = reader(Kind::Response);
        assert_eq!(reader.take(&reset), Ok(()));
        let stream = reader.streams.get_mut(&1).expect("just made");
        assert_eq!(stream.end, Some(End::Reset(0)));
        stream.is_left = true;
        assert_eq!(reader.take(&whole), Ok(()));
        assert_eq!(reader.streams[&1].message, Message::default());
    }
}
