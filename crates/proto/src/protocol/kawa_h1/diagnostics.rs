//! What the 400 and 502 pages say of a message that Sōzu could not parse: the
//! `%PHASE`, `%MESSAGE`, `%SUCCESSFULLY_PARSED`, `%PARTIALLY_PARSED` and
//! `%INVALID` of their templates.
//!
//! The excerpts show a client what it sent, so that a refused request can be
//! debugged without a packet capture: the request line, and the one line that was
//! refused. What is around that line may not be its own. A proxy in front of Sōzu
//! adds headers, a secret among them at times, and can send the requests of its
//! clients one behind the other. Nor is anything of a backend shown, for what it
//! sent wrong can hold what the client must not see.

use std::fmt::Write;

use kawa::{Kind, ParsingErrorKind, ParsingPhase, ParsingPhaseMarker};

use super::GenericHttpStream;
use crate::protocol::mux::H2Error;

/// The octets one excerpt shows at most. A longer part shows its first and its
/// last ones.
const WINDOW: usize = 32;

/// The placeholder of an excerpt that is not written, a literal of the script
/// and of the JSON it is used in.
const NO_EXCERPT: &str = "null";

/// The character set of a head, in the words of a page.
#[cfg(not(feature = "tolerant-http1-parser"))]
const CHARSET: &str = "make sure that it is well formed and holds US-ASCII characters only";
#[cfg(feature = "tolerant-http1-parser")]
const CHARSET: &str = "make sure that it is well formed and holds ISO-8859-1 characters only";

/// The header fields whose value an excerpt hides when their line is refused.
///
/// A browser sends them without showing them to the scripts of the page: a
/// script that had its own request refused would read them in the answer.
const CREDENTIALS: [&[u8]; 3] = [b"cookie", b"authorization", b"proxy-authorization"];

/// Where and why the parser stopped on a message.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParseDetail {
    /// The phase the parser was in, when it failed or now.
    pub phase: ParsingPhaseMarker,
    /// One sentence on the error.
    pub message: String,
    /// `null`, or the request line, empty when the refused octet is in it.
    pub successfully_parsed: String,
    /// `null`, or the octets of the element that the parser refused, before the
    /// one at fault.
    pub partially_parsed: String,
    /// `null`, or the octet at fault and the rest of its line.
    pub invalid: String,
}

impl ParseDetail {
    /// The detail of `kawa`, whose message is `no_error` when the parser found
    /// nothing wrong in it.
    pub(crate) fn of(kawa: &GenericHttpStream, no_error: &str) -> Self {
        let mut detail = ParseDetail {
            phase: kawa.parsing_phase.marker(),
            message: no_error.to_owned(),
            successfully_parsed: NO_EXCERPT.to_owned(),
            partially_parsed: NO_EXCERPT.to_owned(),
            invalid: NO_EXCERPT.to_owned(),
        };
        let ParsingPhase::Error { marker, kind } = kawa.parsing_phase else {
            return detail;
        };
        detail.phase = marker;
        let subject = match kawa.kind {
            Kind::Request => "request",
            Kind::Response => "response",
        };
        match kind {
            ParsingErrorKind::Consuming { index } => {
                let element = match (marker, kawa.kind) {
                    (ParsingPhaseMarker::StatusLine, Kind::Request) => "request line",
                    (ParsingPhaseMarker::StatusLine, Kind::Response) => "status line",
                    (ParsingPhaseMarker::Headers, _) => "header",
                    (ParsingPhaseMarker::Cookies, _) => "cookie",
                    (ParsingPhaseMarker::Chunks, _) => "chunk",
                    (ParsingPhaseMarker::Trailers, _) => "trailer",
                    // The parser refuses no octet in the other phases.
                    _ => "part",
                };
                detail.message = format!("One {element} of the {subject} is invalid: {CHARSET}.");
                let in_head = matches!(
                    marker,
                    ParsingPhaseMarker::StatusLine
                        | ParsingPhaseMarker::Headers
                        | ParsingPhaseMarker::Cookies
                );
                if kawa.kind == Kind::Request
                    && in_head
                    && let Some(excerpts) = excerpts(&kawa.storage, index as usize)
                {
                    [
                        detail.successfully_parsed,
                        detail.partially_parsed,
                        detail.invalid,
                    ] = excerpts;
                }
            }
            // What ends a message that was cut, or a stream that was reset: the
            // name of an HTTP/2 error code tells a client nothing.
            ParsingErrorKind::Processing { message } if message.parse::<H2Error>().is_ok() => {
                detail.message = format!("The {subject} stopped before its end.");
            }
            ParsingErrorKind::Processing { message } => {
                detail.message = format!(
                    "The {subject} is well formed but holds inconsistent or invalid values: {message}."
                );
            }
        }
        debug_assert!(
            kawa.kind == Kind::Request || detail.invalid == NO_EXCERPT,
            "a page never shows an octet of a backend"
        );
        detail
    }
}

/// The three excerpts of a request refused at the octet `index` of `storage`, in
/// its head, or none when that octet is not among the ones left to parse.
fn excerpts<T: kawa::AsBuffer>(storage: &kawa::Buffer<T>, index: usize) -> Option<[String; 3]> {
    let parsed = storage.head.checked_sub(storage.start)?;
    let faulty = index.checked_sub(storage.start)?;
    let head = storage.data();
    if faulty < parsed || faulty > head.len() {
        return None;
    }
    let is_line_end = |octet: &u8| *octet == b'\n';
    let start = head[..faulty].iter().rposition(is_line_end);
    let start = start.map_or(0, |at| at + 1);
    let end = head[faulty..].iter().position(is_line_end);
    let end = end.map_or(head.len(), |at| faulty + at + 1);
    debug_assert!(
        start <= faulty && faulty <= end && end <= head.len(),
        "the refused octet is in the line that is shown"
    );
    let mut line = head[start..end].to_vec();
    hide_credentials(&mut line, faulty - start);

    let request_line = head[..parsed].split_inclusive(is_line_end).next();
    let (before, invalid) = line.split_at(faulty - start);
    Some([
        hex_dump(request_line.unwrap_or_default()),
        // A cookie is refused alone, behind others of its line.
        hex_dump(before.get(parsed.saturating_sub(start)..)?),
        hex_dump(invalid),
    ])
}

/// Writes `*` over the value of `line` when its field is one of [`CREDENTIALS`],
/// but for the octet at `faulty`, which is what the excerpts are for.
fn hide_credentials(line: &mut [u8], faulty: usize) {
    let name = line.iter().position(|&octet| octet == b':').unwrap_or(0);
    let value = if matches!(line.first(), Some(b' ' | b'\t')) {
        // It continues the line before it, whose field may be one of them.
        0
    } else if CREDENTIALS
        .iter()
        .any(|field| line[..name].trim_ascii().eq_ignore_ascii_case(field))
    {
        name + 1
    } else {
        return;
    };
    for (at, octet) in line.iter_mut().enumerate().skip(value) {
        if at != faulty && !matches!(octet, b'\r' | b'\n') {
            *octet = b'*';
        }
    }
}

/// `octets` as a quoted string of hexadecimal digits, a space between two
/// octets, and ` … ` in place of the ones past [`WINDOW`].
fn hex_dump(octets: &[u8]) -> String {
    let (first, last) = if octets.len() <= WINDOW {
        (octets, None)
    } else {
        let (first, rest) = octets.split_at(WINDOW / 2);
        (first, Some(&rest[rest.len() - WINDOW / 2..]))
    };
    let mut dump = String::with_capacity(WINDOW * 3 + 8);
    dump.push('"');
    for part in [Some(first), last].into_iter().flatten() {
        if dump.len() > 1 {
            dump.push_str(" … ");
        }
        for (at, octet) in part.iter().enumerate() {
            let separator = if at == 0 { "" } else { " " };
            let _ = write!(dump, "{separator}{octet:02x}");
        }
    }
    dump.push('"');
    dump
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::Pool;

    /// `octets` given to the parser of a message of `kind`, behind `before`
    /// octets of an earlier message on the same connection.
    fn parse(kind: Kind, before: usize, octets: &[u8]) -> (Pool, GenericHttpStream) {
        let mut pool = Pool::with_capacity(1, 1, 16_384);
        let checkout = pool.checkout().expect("the pool has one buffer");
        let mut message = kawa::Kawa::new(kind, kawa::Buffer::new(checkout));
        let storage = &mut message.storage;
        let end = before + octets.len();
        storage.space()[..before].fill(b'#');
        storage.space()[before..end].copy_from_slice(octets);
        storage.fill(end);
        storage.consume(before);
        kawa::h1::parse(&mut message, &mut kawa::h1::NoCallbacks);
        (pool, message)
    }

    /// The text of an excerpt, whose first part and last part are joined by
    /// `…`.
    fn text(excerpt: &str) -> String {
        if excerpt == NO_EXCERPT {
            return excerpt.to_owned();
        }
        excerpt
            .trim_matches('"')
            .split(" … ")
            .map(|part| {
                part.split(' ')
                    .filter(|digits| !digits.is_empty())
                    .map(|digits| char::from(u8::from_str_radix(digits, 16).expect("two digits")))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("…")
    }

    /// A refused request shows its first line and the line that the parser
    /// refused, wherever the request starts in the buffer.
    ///
    /// TO SEE THIS RED: in `excerpts`, forget that `Buffer::data` starts at
    /// `Buffer::start`: the second half of the loop then shows other octets.
    #[test]
    fn a_refused_request_shows_the_octets_around_its_fault() {
        for before in [0, 40] {
            let (_pool, request) = parse(
                Kind::Request,
                before,
                b"GET /a HTTP/1.1\r\nHost: example.com\r\nX-Na\x01me: value\r\n\r\n",
            );
            let detail = ParseDetail::of(&request, "no error");

            assert_eq!(detail.phase, ParsingPhaseMarker::Headers);
            assert!(
                detail
                    .message
                    .starts_with("One header of the request is invalid: "),
                "{}",
                detail.message
            );
            assert_eq!(text(&detail.successfully_parsed), "GET /a HTTP/1.1\r\n");
            assert_eq!(detail.partially_parsed, "\"58 2d 4e 61\"");
            assert_eq!(text(&detail.invalid), "\u{1}me: value\r\n");
        }
    }

    /// The page of a refused request goes to one client. Through a proxy, what is
    /// around the refused line may be of somebody else: a header with which the
    /// proxy proves who it is, or the request of another client behind this one.
    /// Neither is shown, nor is any octet of a body.
    ///
    /// TO SEE THIS RED: in `excerpts`, let `request_line` be all of the parsed
    /// octets, or let `end` be the end of the buffer. In `ParseDetail::of`, forget
    /// `in_head`.
    #[test]
    fn the_excerpts_show_nothing_around_the_refused_line() {
        let next = "\r\nPOST /login HTTP/1.1\r\nHost: a\r\n\r\npassword=secret";
        for (head, expected) in [
            (
                "GET / HTTP/1.1\r\nX-Proxy-Key: secret\r\nX: a\u{1}b\r\nX-Real-Key: secret\r\n",
                "GET / HTTP/1.1\r\n|X: a|\u{1}b\r\n",
            ),
            (
                "GET /\u{1} HTTP/1.1\r\nX-Proxy-Key: secret\r\n",
                "|GET /|\u{1} HTTP/1.1\r\n",
            ),
            (
                "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\nsecret",
                "null|null|null",
            ),
        ] {
            let (_pool, request) = parse(Kind::Request, 0, format!("{head}{next}").as_bytes());
            assert!(request.is_error(), "premise: {head:?} is refused");
            let detail = ParseDetail::of(&request, "no error");
            let shown = [
                detail.successfully_parsed,
                detail.partially_parsed,
                detail.invalid,
            ]
            .map(|excerpt| text(&excerpt))
            .join("|");
            assert_eq!(shown, expected, "{head:?}");
        }
    }

    /// The page of a refused response names the phase and the error, and shows
    /// no octet of the backend.
    ///
    /// TO SEE THIS RED: drop the test of `Kind::Request` in `ParseDetail::of`.
    #[test]
    fn a_refused_response_shows_no_octet_of_the_backend() {
        let (_pool, response) = parse(
            Kind::Response,
            0,
            b"HTTP/1.1 200 OK\r\nX-Internal\x01: secret\r\n\r\n",
        );
        let detail = ParseDetail::of(&response, "no error");

        assert_eq!(detail.phase, ParsingPhaseMarker::Headers);
        assert!(
            detail
                .message
                .starts_with("One header of the response is invalid: "),
            "{}",
            detail.message
        );
        assert_eq!(
            [
                detail.successfully_parsed,
                detail.partially_parsed,
                detail.invalid
            ],
            ["null"; 3]
        );
    }

    /// A message with no octet to blame gives the reason of its refusal, and a
    /// message that is not refused gives its phase alone.
    #[test]
    fn a_message_without_a_faulty_octet_has_no_excerpt() {
        for (kind, octets, phase, message) in [
            (
                Kind::Request,
                &b"GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n"[..],
                ParsingPhaseMarker::Headers,
                "The request is well formed but holds inconsistent or invalid values: More than one Host header field.",
            ),
            (
                Kind::Request,
                b"GET / HTTP/1.1\r\nHo",
                ParsingPhaseMarker::Headers,
                "no error",
            ),
            (
                Kind::Response,
                b"",
                ParsingPhaseMarker::StatusLine,
                "no error",
            ),
        ] {
            let (_pool, message_parsed) = parse(kind, 0, octets);
            assert_eq!(
                ParseDetail::of(&message_parsed, "no error"),
                ParseDetail {
                    phase,
                    message: message.to_owned(),
                    successfully_parsed: "null".to_owned(),
                    partially_parsed: "null".to_owned(),
                    invalid: "null".to_owned(),
                }
            );
        }

        let (_pool, mut cut) = parse(Kind::Response, 0, b"HTTP/1.1 200 OK\r\n");
        cut.parsing_phase
            .error(H2Error::InternalError.as_str().into());
        assert_eq!(
            ParseDetail::of(&cut, "no error").message,
            "The response stopped before its end."
        );
    }

    /// The cookies and the authorizations of a request are hidden when their own
    /// line is refused, before the octet at fault and after it: a script reads the
    /// answer to its own request, and a browser hides both from it.
    ///
    /// TO SEE THIS RED: drop the call of `hide_credentials` in `excerpts`.
    #[test]
    fn the_excerpts_hide_the_credentials_of_the_request() {
        let whole = |head: &str| {
            let (_pool, request) = parse(Kind::Request, 0, head.as_bytes());
            let detail = ParseDetail::of(&request, "no error");
            assert_ne!(detail.invalid, NO_EXCERPT, "premise: {head:?} is refused");
            [
                detail.successfully_parsed,
                detail.partially_parsed,
                detail.invalid,
            ]
            .map(|excerpt| text(&excerpt))
            .join("|")
        };
        for (head, expected) in [
            ("Cookie: id=secret; b=sec\u{1}ret\r\n", "|\u{1}***\r\n"),
            (
                "aUTHORIZATION: Basic c2VjcmV0\u{1}c2VjcmV0\r\n",
                "aUTHORIZATION:***************|\u{1}********\r\n",
            ),
            (
                "Proxy-Authorization : secret\r\n",
                "Proxy-Authorization| :*******\r\n",
            ),
            ("X: a\r\n secret\r\n", "| ******\r\n"),
        ] {
            assert_eq!(
                whole(&format!("GET / HTTP/1.1\r\n{head}\r\n")),
                format!("GET / HTTP/1.1\r\n|{expected}")
            );
        }
    }

    /// An index the buffer does not hold, or no longer does, writes no excerpt
    /// and stops nothing.
    #[test]
    fn an_index_outside_of_the_unparsed_octets_writes_no_excerpt() {
        let (_pool, mut request) = parse(Kind::Request, 8, b"GET / HTTP/1.1\r\nHost: a\r\n");
        let storage = &request.storage;
        assert!(storage.start < storage.head, "premise: a part is parsed");
        let end = storage.end;
        for (index, shown) in [
            (0, false),
            (storage.start, false),
            (storage.head - 1, false),
            (storage.head, true),
            (end, true),
            (end + 1, false),
            (u32::MAX as usize, false),
        ] {
            assert_eq!(excerpts(storage, index).is_some(), shown, "index {index}");
        }

        request.storage.clear();
        request.parsing_phase = ParsingPhase::Error {
            marker: ParsingPhaseMarker::StatusLine,
            kind: 12.into(),
        };
        assert_eq!(ParseDetail::of(&request, "no error").invalid, NO_EXCERPT);
    }

    /// A part longer than the window shows its first and its last octets.
    #[test]
    fn an_excerpt_shows_the_two_ends_of_a_long_part() {
        assert_eq!(hex_dump(b""), "\"\"");
        assert_eq!(hex_dump(b"GET"), "\"47 45 54\"");
        let whole = [b'a'; WINDOW];
        assert_eq!(text(&hex_dump(&whole)), "a".repeat(WINDOW));
        let long = [&[b'a'; WINDOW][..], &[b'b'; WINDOW]].concat();
        assert_eq!(
            text(&hex_dump(&long)),
            format!("{}…{}", "a".repeat(WINDOW / 2), "b".repeat(WINDOW / 2))
        );
    }
}
