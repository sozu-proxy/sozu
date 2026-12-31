//! HTTP/1.1 as the peers of a simulated proxy speak it.
//!
//! [`Reader`] takes the bytes of one side of a connection and gives the messages
//! back, as RFC 9112 delimits them. [`Http1`] is the whole [`Endpoint`].
//!
//! [`crate::http1`] reads HTTP/1.1 too, for another question: does a parser find in
//! any bytes what they say? So it names every mistake that a message can hold, and
//! makes the exceptions that kawa makes. Here the question is whether Sōzu keeps the
//! messages of its peers apart: the bytes come one piece after another, each part is
//! given as soon as it is there, and what is not plain HTTP/1.1 is refused, whatever
//! kawa thinks of it.

use std::collections::VecDeque;

use crate::{
    http1::Kind,
    peer::{Endpoint, Event, Head, Malformed, Part},
};

/// How the body of the message that is being read ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Between two messages, or in a head.
    Head,
    Length(usize),
    ChunkSize,
    Chunk(usize),
    ChunkEnd,
    Trailers,
    /// With the connection.
    Close,
    /// Now.
    End,
}

/// Write a head: its first line, its fields and the empty line.
pub fn head(start: &str, fields: &[(&str, String)]) -> Vec<u8> {
    let mut head = format!("{start}\r\n");
    for (name, value) in fields {
        head += &format!("{name}: {value}\r\n");
    }
    head += "\r\n";
    head.into_bytes()
}

/// Write `body` as chunks of `size` bytes, the one that ends it included, with the
/// trailers.
pub fn chunked(body: &[u8], size: usize, trailers: &[(&str, String)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for chunk in body.chunks(size) {
        bytes.extend(format!("{:x}\r\n", chunk.len()).into_bytes());
        bytes.extend(chunk);
        bytes.extend(b"\r\n");
    }
    bytes.extend(head("0", trailers));
    bytes
}

/// Reads the messages of one side of a connection.
pub struct Reader {
    /// What it reads.
    kind: Kind,
    /// How many bytes came before `bytes`.
    read: usize,
    bytes: Vec<u8>,
    state: State,
    trailers: Vec<(String, String)>,
}

impl Reader {
    pub fn new(kind: Kind) -> Self {
        Reader {
            kind,
            read: 0,
            bytes: Vec::new(),
            state: State::Head,
            trailers: Vec::new(),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    /// The next part, or `None` until more bytes come. `bodiless` says of a head
    /// whether its message ends there whatever its fields say: only the client knows
    /// that a response answers a HEAD request.
    pub fn next(&mut self, bodiless: impl Fn(&Head) -> bool) -> Result<Option<Part>, Malformed> {
        loop {
            return match self.state {
                State::Head => {
                    let Some(head) = self.head()? else {
                        return Ok(None);
                    };
                    self.state = match bodiless(&head) {
                        true => State::End,
                        false => self.framing(&head)?,
                    };
                    Ok(Some(Part::Head(head)))
                }
                State::Length(0) => {
                    self.state = State::End;
                    continue;
                }
                State::Length(left) => {
                    let body = self.body(left);
                    self.state = State::Length(left - body.as_ref().map_or(0, Vec::len));
                    Ok(body.map(Part::Body))
                }
                State::Close => Ok(self.body(usize::MAX).map(Part::Body)),
                State::ChunkSize => {
                    let Some(line) = self.line()? else {
                        return Ok(None);
                    };
                    let digits = !line.is_empty() && line.bytes().all(|b| b.is_ascii_hexdigit());
                    let size = usize::from_str_radix(&line, 16);
                    self.state = match size {
                        Ok(0) if digits => State::Trailers,
                        Ok(size) if digits => State::Chunk(size),
                        _ => return Err(Malformed(format!("chunk size {line:?}"))),
                    };
                    continue;
                }
                State::Chunk(0) => {
                    self.state = State::ChunkEnd;
                    continue;
                }
                State::Chunk(left) => {
                    let body = self.body(left);
                    self.state = State::Chunk(left - body.as_ref().map_or(0, Vec::len));
                    Ok(body.map(Part::Body))
                }
                State::ChunkEnd => match self.line()?.as_deref() {
                    None => return Ok(None),
                    Some("") => {
                        self.state = State::ChunkSize;
                        continue;
                    }
                    Some(line) => Err(Malformed(format!("{line:?} behind a chunk"))),
                },
                State::Trailers => match self.line()?.as_deref() {
                    None => return Ok(None),
                    Some("") => {
                        self.state = State::End;
                        continue;
                    }
                    Some(line) => {
                        self.trailers.push(field(line)?);
                        continue;
                    }
                },
                State::End => {
                    self.state = State::Head;
                    Ok(Some(Part::End(std::mem::take(&mut self.trailers))))
                }
            };
        }
    }

    /// The bytes behind the last part, when they are no HTTP: the connection switched to
    /// another protocol.
    pub fn into_rest(self) -> Vec<u8> {
        self.bytes
    }

    /// The other side closed its stream. The answer says whether every message it
    /// started is whole: a body that nothing else delimits ends here.
    pub fn close(&mut self) -> bool {
        let whole = match self.state {
            State::Head => self.bytes.is_empty(),
            State::Close => true,
            _ => false,
        };
        self.state = State::Head;
        self.bytes.clear();
        self.trailers.clear();
        whole
    }

    /// Up to `max` of the bytes that wait, when there are some.
    fn body(&mut self, max: usize) -> Option<Vec<u8>> {
        let size = max.min(self.bytes.len());
        self.read += size;
        (size > 0).then(|| self.bytes.drain(..size).collect())
    }

    /// A line without its end, once it is whole.
    fn line(&mut self) -> Result<Option<String>, Malformed> {
        let Some(end) = self.bytes.windows(2).position(|pair| pair == b"\r\n") else {
            return Ok(None);
        };
        self.read += end + 2;
        let line = self.bytes.drain(..end + 2).take(end).collect();
        let line = String::from_utf8(line).map_err(|line| Malformed(format!("{line:?}")))?;
        match line.contains(['\r', '\n', '\0']) {
            true => Err(Malformed(format!("control characters in {line:?}"))),
            false => Ok(Some(line)),
        }
    }

    fn head(&mut self) -> Result<Option<Head>, Malformed> {
        if !self.bytes.windows(4).any(|end| end == b"\r\n\r\n") {
            // What starts wrong never becomes a head, however long one waits.
            let start: &[u8] = match self.kind {
                Kind::Request => return Ok(None),
                Kind::Response => b"HTTP/1.1 ",
            };
            let wrong = start
                .iter()
                .zip(&self.bytes)
                .any(|(want, byte)| want != byte);
            return match wrong {
                true => Err(self.not_a_head()),
                false => Ok(None),
            };
        }
        let at = self.read;
        let line = self.line()?.unwrap_or_default();
        let mut words = line.splitn(3, ' ').map(ToOwned::to_owned);
        let (Some(first), Some(second), Some(third)) = (words.next(), words.next(), words.next())
        else {
            return Err(Malformed(format!("first line {line:?}")));
        };
        let version = match self.kind {
            Kind::Request => &third,
            Kind::Response => &first,
        };
        if version != "HTTP/1.1" {
            return Err(Malformed(format!("first line {line:?}")));
        }
        let mut fields = Vec::new();
        while let Some(line) = self.line()?.filter(|line| !line.is_empty()) {
            fields.push(field(&line)?);
        }
        Ok(Some(Head {
            start: [first, second, third],
            fields,
            at,
        }))
    }

    fn not_a_head(&self) -> Malformed {
        let start = &self.bytes[..self.bytes.len().min(80)];
        Malformed(format!("{:?} is no head", String::from_utf8_lossy(start)))
    }

    /// How the body behind `head` ends (RFC 9112 §6.3).
    fn framing(&self, head: &Head) -> Result<State, Malformed> {
        let lengths: Vec<&str> = head.fields("content-length").collect();
        let codings: Vec<&str> = head.fields("transfer-encoding").collect();
        match (&lengths[..], &codings[..], self.kind) {
            ([], [], Kind::Request) => Ok(State::End),
            ([], [], Kind::Response) => Ok(State::Close),
            ([length], [], _) if length.bytes().all(|b| b.is_ascii_digit()) => {
                let length = length.parse().map_err(|_| Malformed(format!("{head:?}")))?;
                Ok(State::Length(length))
            }
            ([], ["chunked"], _) => Ok(State::ChunkSize),
            _ => Err(Malformed(format!("ambiguous length in {head:?}"))),
        }
    }
}

/// A field, its name in lower case.
fn field(line: &str) -> Result<(String, String), Malformed> {
    match line.split_once(':') {
        Some((name, value)) if !name.is_empty() && !name.contains([' ', '\t']) => {
            let value = value.trim_matches([' ', '\t']);
            Ok((name.to_ascii_lowercase(), value.to_owned()))
        }
        _ => Err(Malformed(format!("field {line:?}"))),
    }
}

/// One side of a connection that speaks HTTP/1.1.
pub struct Http1 {
    reader: Reader,
    out: VecDeque<u8>,
    written: usize,
    /// Where each message ends in what it wrote.
    ends: Vec<usize>,
    /// The message that comes now, and whether it is an interim response.
    stream: u32,
    interim: bool,
}

impl Http1 {
    pub fn new(kind: Kind) -> Self {
        Http1 {
            reader: Reader::new(kind),
            out: VecDeque::new(),
            written: 0,
            ends: Vec::new(),
            stream: 0,
            interim: false,
        }
    }
}

impl Endpoint for Http1 {
    fn head(
        &mut self,
        stream: u32,
        start: [&str; 3],
        fields: &[(&str, String)],
        end: bool,
    ) -> usize {
        let end = end.then_some(&[][..]);
        self.body(stream, &head(&start.join(" "), fields), end);
        self.written
    }

    fn body(&mut self, stream: u32, bytes: &[u8], end: Option<&[(&str, String)]>) {
        assert_eq!(stream as usize, self.ends.len(), "messages go one by one");
        self.babble(bytes);
        if end.is_some() {
            self.ends.push(self.written);
        }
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
        self.ends.get(stream as usize).copied()
    }

    fn babble(&mut self, bytes: &[u8]) -> bool {
        self.out.extend(bytes);
        self.written += bytes.len();
        true
    }

    fn receive(&mut self, bytes: &[u8]) {
        self.reader.push(bytes);
    }

    fn next(&mut self, bodiless: &dyn Fn(u32, &Head) -> bool) -> Result<Option<Event>, Malformed> {
        let (stream, kind) = (self.stream, self.reader.kind);
        let is_interim = |head: &Head| kind == Kind::Response && head.status() < 200;
        let part = self
            .reader
            .next(|head| is_interim(head) || (kind == Kind::Response && bodiless(stream, head)))?;
        match &part {
            None => return Ok(None),
            Some(Part::Head(head)) => self.interim = is_interim(head),
            Some(Part::Body(_)) => {}
            // An interim response is a head alone.
            Some(Part::End(_)) if self.interim => return self.next(bodiless),
            Some(Part::End(_)) => self.stream += 1,
        }
        Ok(part.map(|part| Event::Part(stream, part)))
    }

    fn is_inside_a_message(&self) -> bool {
        self.reader.state != State::Head || !self.reader.bytes.is_empty()
    }

    fn close(&mut self) -> bool {
        self.reader.close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything that `bytes` hold when they come `size` at a time.
    fn read(kind: Kind, bytes: &str, size: usize) -> Result<Vec<Part>, Malformed> {
        let mut reader = Reader::new(kind);
        let mut parts: Vec<Part> = Vec::new();
        for piece in bytes.as_bytes().chunks(size) {
            reader.push(piece);
            while let Some(part) = reader.next(|head| head.start[1] == "204")? {
                match (parts.last_mut(), part) {
                    (Some(Part::Body(body)), Part::Body(more)) => body.extend(more),
                    (_, part) => parts.push(part),
                }
            }
        }
        Ok(parts)
    }

    fn body(bytes: &str) -> Part {
        Part::Body(bytes.into())
    }

    #[test]
    fn messages_are_the_same_wherever_the_bytes_are_cut() {
        let bytes = "HTTP/1.1 200 All fine\r\nContent-Length: 5\r\n\r\nhello\
                     HTTP/1.1 204 No Content\r\n\r\n\
                     HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n\
                     3\r\nabc\r\nA\r\n0123456789\r\n0\r\nx-sum: 1\r\n\r\n\
                     HTTP/1.1 200 OK\r\nX: a : b \r\n\r\nto the end";
        for size in 1..bytes.len() {
            let parts = read(Kind::Response, bytes, size).expect("valid responses");
            let [
                Part::Head(first),
                one,
                Part::End(_),
                Part::Head(_),
                Part::End(_),
                rest @ ..,
            ] = &parts[..]
            else {
                panic!("{parts:?}");
            };
            assert_eq!(first.start, ["HTTP/1.1", "200", "All fine"]);
            assert_eq!(*one, body("hello"));
            let [
                Part::Head(_),
                two,
                Part::End(trailers),
                Part::Head(last),
                three,
            ] = rest
            else {
                panic!("{rest:?}");
            };
            assert_eq!((two, three), (&body("abc0123456789"), &body("to the end")));
            assert_eq!(*trailers, [("x-sum".to_owned(), "1".to_owned())]);
            assert_eq!(last.field("x"), Some("a : b"));
        }
    }

    #[test]
    fn a_message_is_whole_or_it_is_not() {
        for (bytes, whole) in [
            ("", true),
            ("HTTP/1.1 200 OK\r\n\r\nhello", true),
            ("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi", true),
            ("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nh", false),
            (
                "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n0\r\n",
                false,
            ),
            ("HTTP/1.1 200", false),
        ] {
            let mut reader = Reader::new(Kind::Response);
            reader.push(bytes.as_bytes());
            while reader.next(|_| false).expect("valid").is_some() {}
            assert_eq!(reader.close(), whole, "{bytes:?}");
        }
    }

    #[test]
    fn what_is_not_http_is_refused() {
        for (kind, bytes) in [
            (Kind::Response, "XTTP"),
            (Kind::Response, "HTTP/1.1 200\r\n\r\n"),
            (Kind::Request, "GET / HTTP/1.0\r\n\r\n"),
            (Kind::Request, "GET / HTTP/1.1\r\n x: folded\r\n\r\n"),
            (
                Kind::Request,
                "GET / HTTP/1.1\r\ncontent-length: +1\r\n\r\n",
            ),
            (
                Kind::Request,
                "GET / HTTP/1.1\r\ncontent-length: 1\r\ntransfer-encoding: chunked\r\n\r\n",
            ),
            (
                Kind::Request,
                "GET / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n0x1\r\n",
            ),
            (
                Kind::Request,
                "GET / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n1\r\nab\r\n",
            ),
        ] {
            assert!(read(kind, bytes, bytes.len()).is_err(), "{bytes:?}");
        }
    }
}
