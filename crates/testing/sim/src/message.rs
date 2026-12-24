//! What a message says, whatever version of HTTP carries it (RFC 9110 §6).
//!
//! [`http1`] and [`http2`](crate::http2) read what a connection carried. A proxy
//! that turns one into the other has to keep what is here: two messages are the
//! same when their [`Message`]s are.

use crate::{
    Text,
    http1::{self, Body, End, Kind, StartLine},
};

/// A name in lower case, and a value.
pub type Field = (Text, Text);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
    /// The interim heads of a response, then the final one. A request has one.
    pub heads: Vec<Head>,
    pub body: Text,
    pub trailers: Vec<Field>,
    /// Whether it came to its end.
    pub is_whole: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub start: Start,
    /// Without the ones below, `Host`, and those of the connection.
    pub fields: Vec<Field>,
    pub cookies: Vec<Field>,
    /// Its `Content-Length`.
    pub length: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Start {
    Request {
        method: Text,
        authority: Option<Text>,
        path: Text,
    },
    Response(u16),
}

impl Head {
    /// Whether the head of the response is still to come (RFC 9110 §15.2).
    pub fn is_interim(&self) -> bool {
        matches!(self.start, Start::Response(100..=199))
    }

    /// Whether there is never a body behind it (RFC 9110 §6.4.1).
    pub fn ends_alone(&self) -> bool {
        matches!(self.start, Start::Response(100..=199 | 204 | 304))
    }
}

impl Message {
    /// Whether its last head is still to come.
    pub fn awaits_head(&self) -> bool {
        self.heads.last().is_none_or(Head::is_interim)
    }

    /// Whether this is what came of `whole` before something cut it. An interim
    /// head may be missing.
    pub fn is_start_of(&self, whole: &Message) -> bool {
        let mut heads = whole.heads.iter();
        self.heads
            .iter()
            .all(|head| heads.any(|other| other == head))
            && whole.body.starts_with(&self.body)
            && whole.trailers.starts_with(&self.trailers)
    }

    /// The message of an HTTP/1.1 connection that carried `wire` and closed, and
    /// where it ends there. `answers_head` says whether it answers a HEAD.
    pub fn of_http1(kind: Kind, wire: &[u8], answers_head: bool, tolerant: bool) -> (Self, End) {
        let mut message = Message::default();
        let mut start = 0;
        loop {
            let from = &wire[start..];
            let (read, end) = http1::read(kind, from, tolerant);
            let end = match end {
                End::At(at) => End::At(start + at),
                End::Later { element } => End::Later {
                    element: start + element,
                },
                End::Refused { element, why } => End::Refused {
                    element: start + element,
                    why,
                },
                End::Close => End::Close,
            };
            let Some(read) = read else {
                return (message, end);
            };
            let head = Head::of_http1(from, &read);
            let (is_interim, ends_alone) = (head.is_interim(), head.ends_alone() || answers_head);
            message.heads.push(head);
            if is_interim {
                start += read.body_at;
                continue;
            }
            if ends_alone {
                message.is_whole = true;
                return (message, End::At(start + read.body_at));
            }
            let there = |from: &[u8], at: usize, end: usize| from[at..end.min(from.len())].to_vec();
            message.body.0 = match &read.body {
                Body::Length(length) => {
                    there(from, read.body_at, read.body_at.saturating_add(*length))
                }
                Body::Close => from[read.body_at..].to_vec(),
                Body::Chunked { chunks, .. } => {
                    let chunks = chunks.iter().map(|chunk| &chunk.data);
                    chunks
                        .flat_map(|data| there(from, data.start, data.end))
                        .collect()
                }
            };
            if let Body::Chunked { trailers, .. } = &read.body {
                let trailers = trailers.iter();
                message.trailers = trailers.map(|field| lower_case(from, field)).collect();
            }
            message.is_whole = matches!(end, End::At(_) | End::Close);
            return (message, end);
        }
    }
}

impl Head {
    fn of_http1(wire: &[u8], read: &http1::Message) -> Self {
        let mut fields: Vec<_> = read
            .fields
            .iter()
            .map(|field| lower_case(wire, field))
            .collect();
        // RFC 9110 §7.6.1: the fields of the connection, and those it names.
        let mut dropped = vec![
            Text::from("connection"),
            Text::from("keep-alive"),
            Text::from("proxy-connection"),
            Text::from("transfer-encoding"),
            Text::from("upgrade"),
        ];
        for (_, options) in fields.iter().filter(|(name, _)| name.is("connection")) {
            let options = options
                .split(|octet| *octet == b',')
                .map(<[u8]>::trim_ascii);
            dropped.extend(options.map(|option| Text(option.to_ascii_lowercase())));
        }
        let kept = |name: &Text| name.is("host") || name.is("content-length");
        fields.retain(|(name, _)| kept(name) || !dropped.contains(name));

        let host = fields.iter().find(|(name, _)| name.is("host"));
        let start = match &read.start_line {
            StartLine::Request {
                method,
                authority,
                path,
                ..
            } => Start::Request {
                method: Text::from(&wire[method.clone()]),
                authority: match authority {
                    Some(authority) => Some(Text::from(&wire[authority.clone()])),
                    None => host.map(|(_, host)| host.clone()),
                },
                path: path
                    .clone()
                    .map_or(Text::from("*"), |path| Text::from(&wire[path])),
            },
            StartLine::Response { status, .. } => Start::Response(
                wire[status.clone()]
                    .iter()
                    .fold(0, |code, digit| code * 10 + u16::from(digit - b'0')),
            ),
        };
        Self::new(start, fields)
    }

    /// Sort out the fields of a head.
    pub(crate) fn new(start: Start, fields: Vec<Field>) -> Self {
        let mut head = Head {
            start,
            fields: Vec::new(),
            cookies: Vec::new(),
            length: None,
        };
        let is_request = matches!(head.start, Start::Request { .. });
        for (name, value) in fields {
            match &name[..] {
                b"cookie" => head.cookies.extend(cookies(&value)),
                b"host" if is_request => {}
                b"content-length" => {
                    let digits = value.escape_ascii().to_string();
                    head.length = Some(digits.parse().expect("the reader wants a number"));
                }
                _ => head.fields.push((name, value)),
            }
        }
        head
    }
}

fn lower_case(wire: &[u8], field: &http1::Field) -> Field {
    (
        Text(wire[field.name.clone()].to_ascii_lowercase()),
        Text::from(&wire[field.value.clone()]),
    )
}

/// RFC 6265 §4.2.1, and RFC 9113 §8.2.3 for one that comes in several fields.
pub(crate) fn cookies(value: &[u8]) -> impl Iterator<Item = Field> {
    let pairs = value.split(|octet| *octet == b';').map(<[u8]>::trim_ascii);
    pairs.filter(|pair| !pair.is_empty()).map(|pair| {
        let mut halves = pair.splitn(2, |octet| *octet == b'=');
        let mut half = || Text::from(halves.next().unwrap_or_default());
        (half(), half())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(fields: &[(&str, &str)]) -> Vec<Field> {
        let field = |(name, value): &(&str, &str)| (Text::from(*name), Text::from(*value));
        fields.iter().map(field).collect()
    }

    fn response(code: u16, own: &[(&str, &str)]) -> Head {
        Head::new(Start::Response(code), fields(own))
    }

    #[test]
    fn a_response_and_all_that_precedes_it() {
        let wire = b"HTTP/1.1 100 \r\n\r\nHTTP/1.1 103 Early\r\nLink: a\r\n\r\n\
            HTTP/1.1 200 OK\r\nConnection: X-A,\tContent-Length\r\nX-A: 1\r\nX-B: 2\r\n\
            Transfer-Encoding: chunked\r\nCookie: a=b\r\n\r\n\
            2\r\nab\r\n1\r\nc\r\n0\r\nX-C: 3\r\nx-d:\r\n\r\n";
        let read = |wire: &[u8]| Message::of_http1(Kind::Response, wire, false, false);
        let whole = Message {
            heads: vec![
                response(100, &[]),
                response(103, &[("link", "a")]),
                response(200, &[("cookie", "a=b"), ("x-b", "2")]),
            ],
            body: Text::from("abc"),
            trailers: fields(&[("x-c", "3"), ("x-d", "")]),
            is_whole: true,
        };
        let behind = [wire, &b"HTTP"[..]].concat();
        assert_eq!(read(&behind), (whole.clone(), End::At(wire.len())));

        for end in 0..wire.len() {
            let (message, came) = read(&wire[..end]);
            assert!(matches!(came, End::Later { .. }), "{came:?} at {end}");
            assert!(!message.is_whole && message.is_start_of(&whole), "{end}");
        }
        let mut other = whole.clone();
        assert!(other.is_start_of(&whole));
        other.heads.remove(0);
        assert!(other.is_start_of(&whole) && !whole.is_start_of(&other));
        other.body = Text::from("ac");
        assert!(!other.is_start_of(&whole));
    }

    #[test]
    fn how_a_response_ends() {
        let head = "HTTP/1.1 200 OK\r\n";
        for (wire, answers_head, body, end) in [
            (format!("{head}\r\nabc"), false, "abc", End::Close),
            (format!("{head}\r\nabc"), true, "", End::At(19)),
            (
                format!("{head}Content-Length: 2\r\n\r\nabc"),
                false,
                "ab",
                End::At(40),
            ),
            (
                format!("{head}Content-Length: 4\r\n\r\nabc"),
                false,
                "abc",
                End::Later { element: 41 },
            ),
            (
                format!("{head}Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n!"),
                false,
                "abc",
                End::Refused {
                    element: 53,
                    why: http1::Why::Size,
                },
            ),
        ] {
            let read = Message::of_http1(Kind::Response, wire.as_bytes(), answers_head, false);
            assert_eq!(read.1, end, "{wire:?}");
            assert_eq!(read.0.body, Text::from(body), "{wire:?}");
            let is_whole = matches!(end, End::At(_) | End::Close);
            assert_eq!(read.0.is_whole, is_whole, "{wire:?}");
        }
    }

    #[test]
    fn a_request_says_where_it_goes() {
        for (line, authority, path) in [
            ("GET http://a/b", Some("a"), "/b"),
            ("GET /b?c", Some("d"), "/b?c"),
            ("OPTIONS *", Some("d"), "*"),
        ] {
            let wire = format!("{line} HTTP/1.1\r\nHost: d\r\nCookie: e=f; g; h=i=j\r\n\r\n");
            let (message, end) = Message::of_http1(Kind::Request, wire.as_bytes(), false, false);
            assert_eq!(end, End::At(wire.len()));
            let method = line.split(' ').next().expect("a method");
            assert_eq!(
                message.heads,
                [Head {
                    start: Start::Request {
                        method: Text::from(method),
                        authority: authority.map(Text::from),
                        path: Text::from(path),
                    },
                    fields: Vec::new(),
                    cookies: fields(&[("e", "f"), ("g", ""), ("h", "i=j")]),
                    length: None,
                }]
            );
        }
    }
}
