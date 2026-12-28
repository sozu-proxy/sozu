//! A reader of HTTP/1.1 messages, to hold a parser to.
//!
//! It follows RFC 9112 and has none of what makes a parser hard: it is given
//! all the bytes there are, keeps nothing from one call to the next, and names
//! what it finds by the place it has in those bytes. A parser that was given
//! the same bytes, in any number of pieces, must have found the same.
//!
//! # Where it follows `kawa` rather than the RFC
//!
//! So that a simulation of `kawa` fails on any other difference.
//!
//! `kawa` refuses what the RFC lets through:
//!
//! - a version other than HTTP/1.0 and HTTP/1.1, where HTTP/1.2 is to be read as
//!   HTTP/1.1 (RFC 9110 §2.5);
//! - an empty line before a message, which a server should skip (§2.2);
//! - a byte above 0x7E in a value or in a reason (obs-text);
//! - whitespace between the name of a field and its colon in a response, which
//!   a proxy removes (§5.1);
//! - a tab in a cookie, unless it follows a `;`;
//! - a `Content-Length` that is not a number in a response without a body, where
//!   it means nothing (§6.3 rule 1);
//! - a request whose last element of `Transfer-Encoding` is empty, where such an
//!   element does not count (RFC 9110 §5.6.1);
//! - an extension of a chunk, which a recipient ignores (§7.1.1).
//!
//! `kawa` lets through what the RFC refuses:
//!
//! - `"` and `/` in a method and in the name of a field;
//! - any visible character in a request-target, and a scheme that is empty or
//!   starts with a digit;
//! - a request without a `Host` (§3.2), a `Transfer-Encoding` in an HTTP/1.0
//!   message and one that lists `chunked` twice (§6.1): these are for its caller
//!   to refuse. It reads the body of the last two as §6.3 says.
//!
//! `kawa` reads two things its own way:
//!
//! - OPTIONS and CONNECT have targets of their own in any case, though a method
//!   is case-sensitive (RFC 9110 §9.1);
//! - with its feature `tolerant-parsing`, the bytes from 0xA0 are text
//!   everywhere but in the name of a field, and one ends the authority of a
//!   target.

use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Request,
    Response,
}

/// What a message says, once its head is complete. A range is a place in the
/// bytes it was read from.
#[derive(Clone, Debug)]
pub struct Message {
    pub start_line: StartLine,
    /// The header fields, in the order they came.
    pub fields: Vec<Field>,
    /// Where the body starts, behind the empty line that ends the head.
    pub body_at: usize,
    pub body: Body,
}

#[derive(Clone, Debug)]
pub enum StartLine {
    Request {
        method: Range<usize>,
        target: Range<usize>,
        /// What the target names of the host and its port.
        authority: Option<Range<usize>>,
        /// What the target names of the path and the query.
        path: Option<Range<usize>>,
        /// 0 or 1, for HTTP/1.0 or HTTP/1.1.
        minor: u8,
    },
    Response {
        minor: u8,
        status: Range<usize>,
        reason: Range<usize>,
    },
}

/// One line of a head or of a trailer section.
#[derive(Clone, Debug)]
pub struct Field {
    pub name: Range<usize>,
    /// Without the whitespace around it. A `Cookie` keeps the one behind it.
    pub value: Range<usize>,
}

#[derive(Clone, Debug)]
pub enum Body {
    /// This many bytes. There may be none.
    Length(usize),
    /// Everything until the connection closes.
    Close,
    Chunked {
        /// All of them but the last one, which is empty.
        chunks: Vec<Chunk>,
        /// Whether the last one came.
        last: bool,
        trailers: Vec<Field>,
    },
}

#[derive(Clone, Debug)]
pub struct Chunk {
    /// Its digits.
    pub size: Range<usize>,
    /// It may end past the bytes that came.
    pub data: Range<usize>,
    /// Whether the line end behind the data came.
    pub is_ended: bool,
}

/// Where a message ends. More bytes only change the answer of `Later`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Here. The next one follows.
    At(usize),
    /// With the connection.
    Close,
    /// In bytes that did not come. The element that misses them starts at
    /// `element`: the head as a whole, the line of a chunk or of a trailer, the
    /// line end behind a chunk. The data of a body is taken as it comes, so
    /// nothing of it waits.
    Later { element: usize },
    /// Nowhere: the element that starts at `element` is wrong.
    Refused { element: usize, why: Why },
}

/// What is wrong in a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Method,
    Target,
    Version,
    Status,
    Reason,
    /// The name of a field, or what separates it from its value.
    Name,
    /// The value of a field, or the end of its line.
    Value,
    Cookie,
    /// Several `Host` lines in a request.
    Hosts,
    /// A `Content-Length` that is not a number, or several that disagree.
    Length,
    /// A request whose final transfer coding is not `chunked`.
    Coding,
    /// The size of a chunk, or the end of its line.
    Size,
    /// What follows the data of a chunk.
    ChunkEnd,
}

/// Read the message at the start of `wire`. `tolerant` says whether `kawa` is
/// built with its feature `tolerant-parsing`.
///
/// There is no message as long as its head is not whole, or when it is refused.
pub fn read(kind: Kind, wire: &[u8], tolerant: bool) -> (Option<Message>, End) {
    let mut reader = Reader {
        wire,
        at: 0,
        tolerant,
    };
    match reader.head(kind) {
        Ok(mut message) => {
            let end = reader.body(&mut message.body);
            (Some(message), end)
        }
        Err(stop) => (None, stop.of(0)),
    }
}

/// Which HTTP/1.1 parser of `kawa` a run had, and how to build it again: for the
/// log of a failed seed. `scanner` is what `kawa::h1::selected_scanner` says.
pub fn parser(tolerant: bool, scanner: &str) -> String {
    let mode = if tolerant { "tolerant" } else { "strict" };
    let features: &[&str] = match (tolerant, scanner) {
        (false, "scalar") => &[],
        (true, "scalar") => &["tolerant-http1-parser"],
        (false, _) => &["simd"],
        (true, _) => &["simd", "tolerant-http1-parser"],
    };
    let hint = match features {
        [] => "without a feature".to_owned(),
        _ => format!("with `--features {}`", features.join(",")),
    };
    format!("the HTTP/1.1 parser is {mode}, its scan is {scanner}: replay it {hint}")
}

/// Why the reading of an element stops before its end.
enum Stop {
    /// The bytes do.
    Short,
    Wrong(Why),
}

impl Stop {
    fn of(self, element: usize) -> End {
        match self {
            Stop::Short => End::Later { element },
            Stop::Wrong(why) => End::Refused { element, why },
        }
    }
}

struct Reader<'a> {
    wire: &'a [u8],
    at: usize,
    tolerant: bool,
}

impl Reader<'_> {
    fn next(&self) -> Result<u8, Stop> {
        self.wire.get(self.at).copied().ok_or(Stop::Short)
    }

    /// These bytes and no others.
    fn exactly(&mut self, bytes: &[u8], why: Why) -> Result<(), Stop> {
        for byte in bytes {
            if self.next()? != *byte {
                return Err(Stop::Wrong(why));
            }
            self.at += 1;
        }
        Ok(())
    }

    /// All the bytes that `allowed` takes. Only the one behind them says that
    /// there are no more.
    fn run(&mut self, allowed: impl Fn(u8) -> bool) -> Result<Range<usize>, Stop> {
        let start = self.at;
        while allowed(self.next()?) {
            self.at += 1;
        }
        Ok(start..self.at)
    }

    /// [`run`](Self::run), for text.
    fn text(&mut self, allowed: impl Fn(u8) -> bool) -> Result<Range<usize>, Stop> {
        let tolerant = self.tolerant;
        self.run(|byte| allowed(byte) || (tolerant && byte >= 0xA0))
    }

    /// The rest of a line.
    fn line(&mut self, why: Why) -> Result<Range<usize>, Stop> {
        let line = self.text(|byte| matches!(byte, b'\t' | b' '..=b'~'))?;
        self.exactly(b"\r\n", why)?;
        Ok(line)
    }

    /// §2.1: `start-line CRLF *( field-line CRLF ) CRLF`.
    fn head(&mut self, kind: Kind) -> Result<Message, Stop> {
        let start_line = match kind {
            Kind::Request => self.request_line()?,
            Kind::Response => self.status_line()?,
        };
        let mut message = Message {
            start_line,
            fields: Vec::new(),
            body_at: 0,
            body: Body::Close,
        };
        while self.next()? != b'\r' {
            let field = self.field(true)?;
            message.fields.push(field);
        }
        self.exactly(b"\r\n", Why::Name)?;
        message.body_at = self.at;
        // What the lines say together is judged once they are all there.
        self.name_target(&mut message).map_err(Stop::Wrong)?;
        message.body = self.framing(kind, &message).map_err(Stop::Wrong)?;
        Ok(message)
    }

    /// §3: `request-line = method SP request-target SP HTTP-version`.
    fn request_line(&mut self) -> Result<StartLine, Stop> {
        let method = not_empty(self.text(is_tchar)?, Why::Method)?;
        self.exactly(b" ", Why::Method)?;
        let target = self.text(|byte| byte.is_ascii_graphic())?;
        let target = not_empty(target, Why::Target)?;
        self.exactly(b" ", Why::Target)?;
        let minor = self.version()?;
        self.exactly(b"\r\n", Why::Version)?;
        Ok(StartLine::Request {
            method,
            target,
            authority: None,
            path: None,
            minor,
        })
    }

    /// §4: `status-line = HTTP-version SP status-code SP [ reason-phrase ]`.
    fn status_line(&mut self) -> Result<StartLine, Stop> {
        let minor = self.version()?;
        self.exactly(b" ", Why::Version)?;
        // `status-code = 3DIGIT`, judged once the three of them are there.
        let status = self.at..self.at + 3;
        let code = self.wire.get(status.clone()).ok_or(Stop::Short)?;
        if !code.iter().all(u8::is_ascii_digit) {
            return Err(Stop::Wrong(Why::Status));
        }
        self.at = status.end;
        self.exactly(b" ", Why::Status)?;
        let reason = self.line(Why::Reason)?;
        Ok(StartLine::Response {
            minor,
            status,
            reason,
        })
    }

    /// §2.3: `HTTP-version = HTTP-name "/" DIGIT "." DIGIT`.
    fn version(&mut self) -> Result<u8, Stop> {
        self.exactly(b"HTTP/1.", Why::Version)?;
        let minor = self.next()?;
        if !matches!(minor, b'0' | b'1') {
            return Err(Stop::Wrong(Why::Version));
        }
        self.at += 1;
        Ok(minor - b'0')
    }

    /// §5: `field-line = field-name ":" OWS field-value OWS`.
    fn field(&mut self, in_head: bool) -> Result<Field, Stop> {
        // Not `text`: a name is ASCII for a tolerant reader too.
        let name = not_empty(self.run(is_tchar)?, Why::Name)?;
        self.exactly(b":", Why::Name)?;
        let value = if in_head && self.wire[name.clone()].eq_ignore_ascii_case(b"cookie") {
            self.cookies()?
        } else {
            let mut line = self.line(Why::Value)?;
            let text = |at: &usize| !is_space(self.wire[*at]);
            let start = line.clone().find(text).unwrap_or(line.end);
            let end = line.rfind(text).map_or(start, |last| last + 1);
            start..end
        };
        Ok(Field { name, value })
    }

    /// RFC 6265 §4.2.1: `cookie-string = cookie-pair *( ";" SP cookie-pair )`.
    fn cookies(&mut self) -> Result<Range<usize>, Stop> {
        let start = self.run(is_space)?.end;
        loop {
            self.text(|byte| matches!(byte, b' '..=b'~') && byte != b';')?;
            if self.next()? != b';' {
                break;
            }
            self.at += 1;
            self.run(is_space)?;
        }
        let value = start..self.at;
        self.exactly(b"\r\n", Why::Cookie)?;
        Ok(value)
    }

    /// §3.2: `request-target = origin-form / absolute-form / authority-form /
    /// asterisk-form`.
    fn name_target(&self, message: &mut Message) -> Result<(), Why> {
        let StartLine::Request {
            method,
            target,
            authority,
            path,
            ..
        } = &mut message.start_line
        else {
            return Ok(());
        };
        let method = &self.wire[method.clone()];
        let bytes = &self.wire[target.clone()];
        if method.eq_ignore_ascii_case(b"CONNECT") {
            *authority = Some(target.clone());
        } else if bytes[0] == b'/' {
            *path = Some(target.clone());
        } else if bytes != b"*" || !method.eq_ignore_ascii_case(b"OPTIONS") {
            // RFC 3986 §3: `scheme "://" [ userinfo "@" ] host [ ":" port ]`.
            let scheme = |byte: &u8| byte.is_ascii_alphanumeric() || b"+-.".contains(byte);
            let scheme = bytes.iter().take_while(|byte| scheme(byte)).count();
            let named = bytes[scheme..].strip_prefix(b"://").ok_or(Why::Target)?;
            let ends = |byte: &u8| matches!(byte, b'/' | b'?' | b'#' | 0x7F..);
            let length = named.iter().position(ends).unwrap_or(named.len());
            let host = match named[..length]
                .iter()
                .position(|byte| b"@\\".contains(byte))
            {
                Some(at) if named[at] == b'@' => at + 1,
                _ => 0,
            };
            let start = target.end - named.len();
            *authority = Some(start + host..start + length);
            *path = (length < named.len()).then_some(start + length..target.end);
        }
        Ok(())
    }

    /// The values of the lines called `name`.
    fn values<'a>(
        &'a self,
        message: &'a Message,
        name: &'a [u8],
    ) -> impl Iterator<Item = &'a [u8]> {
        let fields = message.fields.iter();
        fields
            .filter(move |field| self.wire[field.name.clone()].eq_ignore_ascii_case(name))
            .map(|field| &self.wire[field.value.clone()])
    }

    /// §6.3, rule by rule. Whether a response answers HEAD or CONNECT is not in
    /// its bytes, so that part of rules 1 and 2 is for the caller.
    fn framing(&self, kind: Kind, message: &Message) -> Result<Body, Why> {
        // §3.2: a request with more than one `Host` line is refused.
        if kind == Kind::Request && self.values(message, b"host").count() > 1 {
            return Err(Why::Hosts);
        }
        // Rule 1.
        let no_body = match &message.start_line {
            StartLine::Request { .. } => false,
            StartLine::Response { status, .. } => {
                matches!(&self.wire[status.clone()], [b'1', ..] | b"204" | b"304")
            }
        };
        // Rule 3: `Transfer-Encoding` overrides `Content-Length`.
        let mut codings = self
            .values(message, b"transfer-encoding")
            .flat_map(|line| line.split(|byte| *byte == b','))
            .map(<[u8]>::trim_ascii)
            .peekable();
        if codings.peek().is_some() {
            // Rule 4.
            let last = match kind {
                Kind::Request => codings.last(),
                Kind::Response => codings.filter(|coding| !coding.is_empty()).last(),
            };
            let chunked = last.is_some_and(|coding| coding.eq_ignore_ascii_case(b"chunked"));
            return match kind {
                Kind::Request if !chunked => Err(Why::Coding),
                _ if no_body => Ok(Body::Length(0)),
                _ if !chunked => Ok(Body::Close),
                _ => Ok(Body::Chunked {
                    chunks: Vec::new(),
                    last: false,
                    trailers: Vec::new(),
                }),
            };
        }
        // Rule 5: several lines are fine if they agree.
        let mut length = None;
        for value in self.values(message, b"content-length") {
            // RFC 9110 §8.6: `Content-Length = 1*DIGIT`.
            let value = number(value, 10).ok_or(Why::Length)?;
            if *length.get_or_insert(value) != value {
                return Err(Why::Length);
            }
        }
        Ok(match (length, kind) {
            _ if no_body => Body::Length(0),
            // Rule 6.
            (Some(length), _) => Body::Length(length),
            // Rule 7.
            (None, Kind::Request) => Body::Length(0),
            // Rule 8.
            (None, Kind::Response) => Body::Close,
        })
    }

    fn body(&mut self, body: &mut Body) -> End {
        match body {
            Body::Close => End::Close,
            Body::Length(length) => match self.skip(*length) {
                Ok(_) => End::At(self.at),
                Err(later) => later,
            },
            Body::Chunked {
                chunks,
                last,
                trailers,
            } => match self.chunked(chunks, last, trailers) {
                Ok(()) => End::At(self.at),
                Err(end) => end,
            },
        }
    }

    /// Data, of which some may be missing.
    fn skip(&mut self, length: usize) -> Result<Range<usize>, End> {
        let data = self.at..self.at.saturating_add(length);
        if data.end > self.wire.len() {
            let element = self.wire.len();
            return Err(End::Later { element });
        }
        self.at = data.end;
        Ok(data)
    }

    /// §7.1: `chunked-body = *chunk last-chunk trailer-section CRLF`, where
    /// `chunk = chunk-size [ chunk-ext ] CRLF chunk-data CRLF`.
    fn chunked(
        &mut self,
        chunks: &mut Vec<Chunk>,
        last: &mut bool,
        trailers: &mut Vec<Field>,
    ) -> Result<(), End> {
        while !*last {
            let element = self.at;
            let (size, length) = self.chunk_line().map_err(|stop| stop.of(element))?;
            if length == 0 {
                *last = true;
                break;
            }
            let data = self.at..self.at.saturating_add(length);
            chunks.push(Chunk {
                size,
                data,
                is_ended: false,
            });
            self.skip(length)?;
            let element = self.at;
            let line_end = self.exactly(b"\r\n", Why::ChunkEnd);
            line_end.map_err(|stop| stop.of(element))?;
            chunks.last_mut().expect("the one pushed above").is_ended = true;
        }
        loop {
            let element = self.at;
            match self.trailer().map_err(|stop| stop.of(element))? {
                Some(trailer) => trailers.push(trailer),
                None => return Ok(()),
            }
        }
    }

    /// The line in front of the data of a chunk, or the last chunk.
    fn chunk_line(&mut self) -> Result<(Range<usize>, usize), Stop> {
        let size = self.run(|byte| byte.is_ascii_hexdigit())?;
        let length = number(&self.wire[size.clone()], 16).ok_or(Stop::Wrong(Why::Size))?;
        self.exactly(b"\r\n", Why::Size)?;
        Ok((size, length))
    }

    /// A line of the trailer section, or none at its end.
    fn trailer(&mut self) -> Result<Option<Field>, Stop> {
        if self.next()? != b'\r' {
            return self.field(false).map(Some);
        }
        self.exactly(b"\r\n", Why::Name)?;
        Ok(None)
    }
}

/// RFC 9110 §5.6.2: `token = 1*tchar`. Two of these are not in it.
fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~\"/".contains(&byte)
}

/// RFC 9110 §5.6.3: `OWS = *( SP / HTAB )`.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t')
}

fn not_empty(run: Range<usize>, why: Why) -> Result<Range<usize>, Stop> {
    if run.is_empty() {
        return Err(Stop::Wrong(why));
    }
    Ok(run)
}

/// One digit at least and nothing else, unless it is too large.
fn number(digits: &[u8], radix: u32) -> Option<usize> {
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0usize, |number, digit| {
        let digit = char::from(*digit).to_digit(radix)?;
        let shifted = number.checked_mul(radix as usize)?;
        shifted.checked_add(digit as usize)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text<'a>(wire: &'a [u8], range: &Range<usize>) -> &'a str {
        std::str::from_utf8(&wire[range.clone()]).expect("the samples are ASCII")
    }

    fn lines<'a>(wire: &'a [u8], fields: &[Field]) -> Vec<(&'a str, &'a str)> {
        let line = |field: &Field| (text(wire, &field.name), text(wire, &field.value));
        fields.iter().map(line).collect()
    }

    #[test]
    fn a_chunked_response_and_its_trailers() {
        let wire =
            b"HTTP/1.1 200 All good\r\nTransfer-Encoding: \tgzip, Chunked \t\r\nEmpty:\r\n\r\n\
            005\r\nhello\r\nA\r\n0123456789\r\n000\r\nCookie: a=1 \r\n\r\nHTTP/1.1";
        let (message, end) = read(Kind::Response, wire, false);
        assert_eq!(end, End::At(wire.len() - "HTTP/1.1".len()));
        let message = message.expect("the head is whole");
        let StartLine::Response {
            minor: 1,
            status,
            reason,
        } = &message.start_line
        else {
            panic!("{:?}", message.start_line);
        };
        assert_eq!(
            (text(wire, status), text(wire, reason)),
            ("200", "All good")
        );
        assert_eq!(
            lines(wire, &message.fields),
            [("Transfer-Encoding", "gzip, Chunked"), ("Empty", "")]
        );
        let Body::Chunked {
            chunks,
            last: true,
            trailers,
        } = &message.body
        else {
            panic!("{:?}", message.body);
        };
        let chunk = |chunk: &Chunk| (text(wire, &chunk.size), text(wire, &chunk.data));
        assert_eq!(
            chunks.iter().map(chunk).collect::<Vec<_>>(),
            [("005", "hello"), ("A", "0123456789")]
        );
        assert_eq!(lines(wire, trailers), [("Cookie", "a=1")]);
    }

    #[test]
    fn what_a_target_names() {
        let named = |line: &str| {
            let wire = format!("{line} HTTP/1.0\r\n\r\n").into_bytes();
            let (message, end) = read(Kind::Request, &wire, false);
            assert_eq!(end, End::At(wire.len()), "{line}");
            match message.expect("the head is whole").start_line {
                StartLine::Request {
                    authority,
                    path,
                    minor: 0,
                    ..
                } => (
                    authority.map(|range| text(&wire, &range).to_owned()),
                    path.map(|range| text(&wire, &range).to_owned()),
                ),
                start_line => panic!("{start_line:?}"),
            }
        };
        for (line, authority, path) in [
            ("GET /a?b#c", None, Some("/a?b#c")),
            ("GET http://a", Some("a"), None),
            ("GET http://a:80/b", Some("a:80"), Some("/b")),
            ("GET http://a?b", Some("a"), Some("?b")),
            ("GET http://u:p@a/@b", Some("a"), Some("/@b")),
            ("GET http://u@v@a/", Some("v@a"), Some("/")),
            ("GET http://u\\v@a/", Some("u\\v@a"), Some("/")),
            ("GET http:///a", Some(""), Some("/a")),
            ("GET ://a", Some("a"), None),
            ("OPTIONS *", None, None),
            ("OPTIONS /", None, Some("/")),
            ("OPTIONS http://a", Some("a"), None),
            ("CONNECT a:443", Some("a:443"), None),
            ("CONNECT /", Some("/"), None),
        ] {
            let owned = |name: Option<&str>| name.map(str::to_owned);
            assert_eq!(named(line), (owned(authority), owned(path)), "{line}");
        }
    }

    #[test]
    fn the_rules_of_a_body() {
        let request = "POST / HTTP/1.1\r\n";
        let ok = "HTTP/1.1 200 OK\r\n";
        for (kind, head, expected) in [
            // Rule 1.
            (
                Kind::Response,
                "HTTP/1.1 204 \r\nContent-Length: 5\r\n",
                "0",
            ),
            (Kind::Response, "HTTP/1.1 304 \r\n", "0"),
            (
                Kind::Response,
                "HTTP/1.1 100 \r\nTransfer-Encoding: chunked\r\n",
                "0",
            ),
            // Rule 3.
            (
                Kind::Request,
                &format!("{request}Transfer-Encoding: chunked\r\nContent-Length: x\r\n"),
                "chunked",
            ),
            // Rule 4: the lines are one list, and its last element decides.
            (
                Kind::Request,
                &format!("{request}Transfer-Encoding: gzip\r\nTransfer-Encoding: a,chunked\r\n"),
                "chunked",
            ),
            (
                Kind::Response,
                &format!("{ok}Transfer-Encoding: chunked\r\nTransfer-Encoding: gzip\r\n"),
                "close",
            ),
            (
                Kind::Response,
                &format!("{ok}Transfer-Encoding: chunked, ,\r\nTransfer-Encoding:\r\n"),
                "chunked",
            ),
            (
                Kind::Response,
                &format!("{ok}Transfer-Encoding: ,\r\nContent-Length: 5\r\n"),
                "close",
            ),
            // Rules 5 and 6.
            (
                Kind::Request,
                &format!("{request}Content-Length: 5\r\nContent-Length: 05\r\n"),
                "5",
            ),
            (Kind::Response, &format!("{ok}content-length: 0\r\n"), "0"),
            // Rules 7 and 8.
            (Kind::Request, request, "0"),
            (Kind::Response, ok, "close"),
        ] {
            let wire = format!("{head}\r\n").into_bytes();
            let (message, _) = read(kind, &wire, false);
            let body = match message.expect("the head is whole").body {
                Body::Length(length) => length.to_string(),
                Body::Close => "close".to_owned(),
                Body::Chunked { .. } => "chunked".to_owned(),
            };
            assert_eq!(body, expected, "{head:?}");
        }
    }

    /// Each of these ends with the byte that shows what is wrong.
    #[test]
    fn a_message_is_refused_at_the_first_byte_that_shows_it() {
        let head = "POST / HTTP/1.1\r\n";
        let chunked = "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
        for (wire, element, why) in [
            (" ".to_owned(), 0, Why::Method),
            ("\r".to_owned(), 0, Why::Method),
            ("GE(".to_owned(), 0, Why::Method),
            ("GET  ".to_owned(), 0, Why::Target),
            ("GET /\r".to_owned(), 0, Why::Target),
            ("GET /\x7F".to_owned(), 0, Why::Target),
            ("GET / HTTP/2".to_owned(), 0, Why::Version),
            ("GET / HTTP/1.2".to_owned(), 0, Why::Version),
            ("GET / HTTP/1.1\n".to_owned(), 0, Why::Version),
            (format!("{head}:"), 0, Why::Name),
            (format!("{head}Host "), 0, Why::Name),
            (format!("{head}\r\r"), 0, Why::Name),
            (format!("{head}A: b\n"), 0, Why::Value),
            (format!("{head}A: b\r "), 0, Why::Value),
            (format!("{head}Cookie: a\t"), 0, Why::Cookie),
            (format!("{head}Host: a\r\nHost: a\r\n\r\n"), 0, Why::Hosts),
            (format!("{head}Content-Length: +5\r\n\r\n"), 0, Why::Length),
            (format!("{head}Content-Length:\r\n\r\n"), 0, Why::Length),
            (
                format!("{head}Content-Length: 5\r\nContent-Length: 6\r\n\r\n"),
                0,
                Why::Length,
            ),
            (
                format!("{head}Content-Length: 99999999999999999999\r\n\r\n"),
                0,
                Why::Length,
            ),
            (
                format!("{head}Transfer-Encoding: chunked,\r\n\r\n"),
                0,
                Why::Coding,
            ),
            (
                format!("{head}Transfer-Encoding: chunked\r\nTransfer-Encoding:\r\n\r\n"),
                0,
                Why::Coding,
            ),
            (format!("{chunked}g"), chunked.len(), Why::Size),
            (format!("{chunked}5;"), chunked.len(), Why::Size),
            (
                format!("{chunked}10000000000000000\r"),
                chunked.len(),
                Why::Size,
            ),
            (
                format!("{chunked}1\r\na0"),
                chunked.len() + 4,
                Why::ChunkEnd,
            ),
            (
                format!("{chunked}1\r\na\r0"),
                chunked.len() + 4,
                Why::ChunkEnd,
            ),
            (
                format!("{chunked}1\r\na\r\ng"),
                chunked.len() + 6,
                Why::Size,
            ),
            (
                format!("{chunked}0\r\nA: b\r\n "),
                chunked.len() + 9,
                Why::Name,
            ),
        ] {
            let wire = wire.into_bytes();
            let (message, end) = read(Kind::Request, &wire, false);
            let shown = wire.escape_ascii();
            assert_eq!(end, End::Refused { element, why }, "{shown}");
            assert_eq!(message.is_some(), element > 0, "{shown}");
            let (_, end) = read(Kind::Request, &wire[..wire.len() - 1], false);
            assert_eq!(end, End::Later { element }, "one byte less than {shown}");
        }
        for (wire, why) in [
            ("HTTP/1.1  ", None),
            ("HTTP/1.1 +20", Some(Why::Status)),
            ("HTTP/1.1 2000", Some(Why::Status)),
            ("HTTP/1.1 200 O\x7F", Some(Why::Reason)),
        ] {
            let end = why.map_or(End::Later { element: 0 }, |why| End::Refused {
                element: 0,
                why,
            });
            assert_eq!(read(Kind::Response, wire.as_bytes(), false).1, end);
        }
    }

    #[test]
    fn the_high_bytes_are_text_for_a_tolerant_reader() {
        let wire = b"G\xA0T /\xFF HTTP/1.1\r\nA: \xE9\r\nCookie: \xE9=\xE9\r\n\r\n";
        assert_eq!(read(Kind::Request, wire, true).1, End::At(wire.len()));
        let refused = |wire: &[u8], tolerant, why| {
            let end = read(Kind::Request, wire, tolerant).1;
            assert_eq!(end, End::Refused { element: 0, why }, "{end:?}");
        };
        refused(wire, false, Why::Method);
        refused(b"GET /\x9F", true, Why::Target);
        refused(b"GET / HTTP/1.1\r\nA\xE9", true, Why::Name);
    }

    /// The nightly sweep runs three builds, and a seed fails in one of them.
    #[test]
    fn a_failed_seed_names_the_features_of_its_parser() {
        for (tolerant, scanner, hint) in [
            (false, "scalar", "replay it without a feature"),
            (false, "sse4.2", "replay it with `--features simd`"),
            (
                true,
                "scalar",
                "replay it with `--features tolerant-http1-parser`",
            ),
            (
                true,
                "neon",
                "replay it with `--features simd,tolerant-http1-parser`",
            ),
        ] {
            let text = parser(tolerant, scanner);
            assert!(text.ends_with(hint), "{text}");
            assert!(text.contains(scanner), "{text}");
        }
    }
}
