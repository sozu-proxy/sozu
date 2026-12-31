//! What travels on the connection of a probe: its request, as a backend reads
//! it, and the answers that a backend may give, each with what it means.

use std::collections::VecDeque;

use moonpool_walk::Rng;
use sozu_proto::protocol::mux::hpack::Decoder;

/// How much of an answer a probe reads before it gives up on it
/// (`doc/health_checks.md`).
pub const LIMIT: usize = 4096;

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const RST_STREAM: u8 = 3;
const SETTINGS: u8 = 4;
const PING: u8 = 6;
const GOAWAY: u8 = 7;
const WINDOW_UPDATE: u8 = 8;
const CONTINUATION: u8 = 9;
/// A type that no RFC defines, which a peer must ignore.
const EXTENSION: u8 = 0xfa;

const ACK: u8 = 0x1;
const END_STREAM: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY: u8 = 0x20;

/// The request of a probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub http2: bool,
    pub method: String,
    pub uri: String,
    /// `Host`, or `:authority`.
    pub authority: String,
    /// The other headers, in the order they came.
    pub headers: Vec<(String, String)>,
}

impl Request {
    /// Whether `bytes` are the beginning of an HTTP/2 connection.
    pub fn is_http2(bytes: &[u8]) -> bool {
        bytes.starts_with(PREFACE)
    }

    /// Read a whole request, or `None` when some of it is missing. It is `secure` when
    /// it came inside TLS.
    ///
    /// # Panics
    ///
    /// When it can no longer become the request of a probe.
    pub fn read(bytes: &[u8], secure: bool) -> Option<Self> {
        if let Some(frames) = bytes.strip_prefix(PREFACE) {
            Self::read_http2(frames, secure)
        } else if PREFACE.starts_with(bytes) {
            None
        } else {
            Self::read_http1(bytes)
        }
    }

    fn read_http1(bytes: &[u8]) -> Option<Self> {
        let head = bytes.strip_suffix(b"\r\n\r\n")?;
        let head = std::str::from_utf8(head).expect("a request is text");
        let mut lines = head.split("\r\n");
        let target = lines.next().and_then(|line| line.strip_suffix(" HTTP/1.1"));
        let (method, uri) = target
            .and_then(|line| line.split_once(' '))
            .expect("a request line");
        let mut headers = lines.map(|line| {
            let (name, value) = line.split_once(": ").expect("a header line");
            (name.to_owned(), value.to_owned())
        });
        let host = headers.next().expect("a request names its host");
        assert_eq!(host.0, "Host", "the first header of a request");
        Some(Request {
            http2: false,
            method: method.to_owned(),
            uri: uri.to_owned(),
            authority: host.1,
            headers: headers.collect(),
        })
    }

    fn read_http2(mut frames: &[u8], secure: bool) -> Option<Self> {
        let settings = read_frame(&mut frames)?;
        assert_eq!(
            settings,
            (SETTINGS, 0, 0, &[][..]),
            "the SETTINGS of a probe"
        );
        let (kind, flags, stream, block) = read_frame(&mut frames)?;
        let expected = (HEADERS, END_STREAM | END_HEADERS, 1);
        assert_eq!((kind, flags, stream), expected, "the HEADERS of a probe");
        assert!(frames.is_empty(), "a probe sends nothing after its HEADERS");
        let mut fields = VecDeque::new();
        Decoder::new()
            .decode_with_cb(block, |name, value| {
                let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).expect("text");
                fields.push_back((text(&name), text(&value)));
            })
            .expect("the header block of a probe");
        let mut pseudo = |name: &str| {
            let field = fields.pop_front().expect("four pseudo-headers");
            assert_eq!(field.0, name, "the pseudo-headers of a probe");
            field.1
        };
        let method = pseudo(":method");
        if secure {
            assert_eq!(pseudo(":scheme"), "https");
        } else {
            assert_eq!(pseudo(":scheme"), "http");
        }
        Some(Request {
            http2: true,
            method,
            uri: pseudo(":path"),
            authority: pseudo(":authority"),
            headers: fields.into(),
        })
    }
}

/// Take a frame out of `bytes`: its type, its flags, its stream and what it
/// carries. `None` when some of it is missing.
fn read_frame<'a>(bytes: &mut &'a [u8]) -> Option<(u8, u8, u32, &'a [u8])> {
    let (head, rest) = bytes.split_first_chunk::<9>()?;
    let &[a, b, c, kind, flags, ref stream @ ..] = head;
    let length = u32::from_be_bytes([0, a, b, c]) as usize;
    let (payload, rest) = rest.split_at_checked(length)?;
    *bytes = rest;
    Some((kind, flags, u32::from_be_bytes(*stream), payload))
}

/// What an answer lets a probe know, once enough of it has arrived.
#[derive(Clone, Copy, Debug)]
pub enum Truth {
    /// The final status, complete with byte `at`.
    Status { status: u32, at: usize },
    /// The backend ends the connection (`GOAWAY`) with byte `at`.
    GoAway { at: usize },
    /// From byte `at` on, a probe may notice that no response will come.
    Hopeless { at: usize },
    /// Nothing.
    Nothing,
}

/// The status that a backend sends when it means `status`: HTTP/2 has no `101`
/// (RFC 9113 §8.6).
pub fn sent(status: u32, http2: bool) -> u32 {
    if http2 && status == 101 { 426 } else { status }
}

/// What a backend says.
#[derive(Clone, Copy, Debug)]
pub enum Reply {
    /// A response with this status.
    Response(u32),
    /// The same, after more than a probe reads.
    LateResponse(u32),
    /// The beginning of a response.
    Fragment,
    /// Bytes that are not a response.
    Noise,
}

/// The answer to a request: what each packet carries, and what it all means.
#[derive(Clone, Debug)]
pub struct Answer {
    pub packets: VecDeque<Vec<u8>>,
    pub truth: Truth,
}

impl Answer {
    pub fn new(reply: Reply, http2: bool, rng: &mut Rng) -> Self {
        let (mut bytes, mut truth) = match reply {
            Reply::Response(status) => response(status, false, http2, rng),
            Reply::LateResponse(status) => response(status, true, http2, rng),
            Reply::Fragment => response(200, false, http2, rng),
            Reply::Noise => noise(http2, rng),
        };
        if let (Reply::Fragment, Truth::Status { at, .. }) = (reply, truth) {
            let length = number(rng, 0..at);
            bytes.truncate(length);
            truth = Truth::Nothing;
            // The other ways that HTTP/2 has to give up on a request, for a
            // backend that said nothing yet.
            if http2 && rng.chance(2, 3) {
                bytes = frame(SETTINGS, 0, 0, &[]);
                if rng.chance(2, 3) {
                    bytes.extend(frame(GOAWAY, 0, 0, &[0; 8]));
                    truth = Truth::GoAway { at: bytes.len() };
                } else {
                    bytes.extend(frame(RST_STREAM, 0, 1, &[0, 0, 0, 7]));
                    truth = Truth::Hopeless { at: bytes.len() };
                }
            }
        }
        Answer {
            packets: cut(&bytes, truth, rng),
            truth,
        }
    }
}

/// A number of `range`, which is not empty.
fn number(rng: &mut Rng, range: std::ops::Range<usize>) -> usize {
    range.start + rng.index(range.len()).expect("a range that is not empty")
}

/// A response, whose status comes after more bytes than a probe reads when it
/// is `late`.
fn response(status: u32, late: bool, http2: bool, rng: &mut Rng) -> (Vec<u8>, Truth) {
    let status = sent(status, http2);
    let mut bytes = if http2 {
        frame(SETTINGS, 0, 0, &[0, 3, 0, 0, 0, 100])
    } else {
        Vec::new()
    };
    let mut indexed = false;
    for _ in 0..rng.below(3) {
        if http2 {
            indexed |= other_frame(&mut bytes, rng);
        } else if rng.chance(1, 2) {
            bytes.extend(b"HTTP/1.1 100 Continue\r\n\r\n");
        } else {
            bytes.extend(interim(number(rng, 40..120)));
        }
    }
    let head = if http2 {
        final_headers(status, indexed, rng)
    } else {
        let version = rng.pick(&["1.1", "1.1", "1.0"]).expect("not empty");
        let reason = rng.pick(&["", " ", " OK", " As You Like", " Succès"]);
        let reason = reason.expect("not empty");
        format!("HTTP/{version} {status}{reason}\r\n").into_bytes()
    };
    // Move the end of the status to where it is the hardest to get right.
    let end = bytes.len() + head.len();
    let end = if late {
        LIMIT + 1 + number(rng, 0..3) * number(rng, 0..1500)
    } else {
        match rng.below(8) {
            0 => number(rng, end..LIMIT + 1),
            1 => LIMIT - number(rng, 0..SEGMENT),
            2 => 2 * SEGMENT + number(rng, 0..3) - 1,
            _ => end,
        }
    };
    let missing = end.saturating_sub(bytes.len() + head.len());
    if http2 && missing >= 9 {
        bytes.extend(frame(EXTENSION, 0, 0, &vec![0x5a; missing - 9]));
    } else if !http2 && missing >= 40 {
        bytes.extend(interim(missing));
    }
    bytes.extend(head);
    let truth = Truth::Status {
        status,
        at: bytes.len(),
    };
    // Whatever follows changes nothing.
    let length = number(rng, 0..3) * number(rng, 0..2000);
    if http2 {
        bytes.extend(frame(DATA, END_STREAM, 1, &vec![0x20; length]));
        if rng.chance(1, 4) {
            bytes.extend(frame(GOAWAY, 0, 0, &[0; 8]));
        }
    } else {
        bytes.extend(format!("Content-Length: {length}\r\n\r\n").into_bytes());
        bytes.extend(vec![0x20; length]);
    }
    (bytes, truth)
}

/// The probe reads by pieces of this size.
pub const SEGMENT: usize = 256;

/// An interim response of `length` bytes.
fn interim(length: usize) -> Vec<u8> {
    let head = "HTTP/1.1 103 Early Hints\r\nLink: ";
    let value = "x".repeat(length - head.len() - 4);
    format!("{head}{value}\r\n\r\n").into_bytes()
}

/// A frame that a server may send before its final response. Whether it left
/// something in the dynamic table of HPACK.
fn other_frame(bytes: &mut Vec<u8>, rng: &mut Rng) -> bool {
    match rng.below(5) {
        0 => bytes.extend(frame(SETTINGS, ACK, 0, &[])),
        1 => bytes.extend(frame(WINDOW_UPDATE, 0, 0, &[0, 1, 0, 0])),
        2 => bytes.extend(frame(PING, 0, 0, &[7; 8])),
        3 => bytes.extend(frame(EXTENSION, 0xff, 1, b"200")),
        _ => {
            // `:status: 103`, then `x-hint: yes`, which enters the table.
            let block = b"\x08\x03103\x40\x06x-hint\x03yes";
            bytes.extend(frame(HEADERS, END_HEADERS, 1, block));
            return true;
        }
    }
    false
}

/// The frames that carry the header block of a final response, which refers to
/// the dynamic table when it holds something.
fn final_headers(status: u32, indexed: bool, rng: &mut Rng) -> Vec<u8> {
    let mut block = Vec::new();
    let position = [200, 204, 206, 304, 400, 404, 500]
        .iter()
        .position(|known| *known == status);
    match position.and_then(|position| u8::try_from(position).ok()) {
        // The static table has it.
        Some(position) if rng.chance(1, 2) => block.push(0x88 + position),
        // A literal: not indexed, indexed, or never indexed.
        _ => {
            block.push(*rng.pick(&[0x08, 0x48, 0x18]).expect("not empty"));
            block.push(3);
            block.extend(status.to_string().into_bytes());
        }
    }
    if indexed {
        // `x-hint` was the last to enter the table, unless `:status` just did.
        block.push(if block[0] == 0x48 { 0xbf } else { 0xbe });
    }
    block.extend(b"\x00\x06server\x05plain");
    let rest = if rng.chance(1, 3) {
        block.split_off(number(rng, 0..block.len()))
    } else {
        Vec::new()
    };
    let mut flags = 0;
    let mut payload = Vec::new();
    let padding = u8::try_from(rng.below(12)).expect("a small number");
    if rng.chance(1, 4) {
        flags |= PADDED;
        payload.push(padding);
    }
    if rng.chance(1, 4) {
        flags |= PRIORITY;
        payload.extend([0, 0, 0, 0, 15]);
    }
    payload.extend(block);
    if flags & PADDED != 0 {
        payload.extend(vec![0; usize::from(padding)]);
    }
    if rest.is_empty() {
        return frame(HEADERS, flags | END_HEADERS, 1, &payload);
    }
    let mut frames = frame(HEADERS, flags, 1, &payload);
    frames.extend(frame(CONTINUATION, END_HEADERS, 1, &rest));
    frames
}

/// The wrong protocol, or none.
fn noise(http2: bool, rng: &mut Rng) -> (Vec<u8>, Truth) {
    let bytes = match rng.below(5) {
        0 => response(200, false, !http2, rng).0,
        1 => b"SSH-2.0-OpenSSH_9.9 Debian-3\r\n".to_vec(),
        2 => b"HTTP/1.1 OK 200\r\n\r\n".to_vec(),
        // In Latin-1: the proxy refuses it too, with the parser that Sōzu ships.
        3 => b"HTTP/1.1 200 Succ\xe8s\r\n\r\n".to_vec(),
        _ => vec![0; number(rng, 1..2 * LIMIT)],
    };
    (bytes, Truth::Hopeless { at: 1 })
}

fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let length = u32::try_from(payload.len()).expect("a small frame");
    let mut bytes = length.to_be_bytes()[1..].to_vec();
    bytes.extend([kind, flags]);
    bytes.extend(stream.to_be_bytes());
    bytes.extend(payload);
    bytes
}

/// Cut an answer into packets, some of them just before or after the byte that
/// matters.
fn cut(bytes: &[u8], truth: Truth, rng: &mut Rng) -> VecDeque<Vec<u8>> {
    let at = match truth {
        Truth::Status { at, .. } | Truth::GoAway { at } | Truth::Hopeless { at } => at,
        Truth::Nothing => bytes.len(),
    };
    let mut cuts = vec![0, bytes.len()];
    for _ in 0..rng.below(5) {
        let near = [at - at.min(1), at, SEGMENT, 2 * SEGMENT + 1, LIMIT];
        cuts.push(if rng.chance(1, 2) {
            *rng.pick(&near).expect("not empty")
        } else {
            number(rng, 0..bytes.len() + 1)
        });
    }
    cuts.sort_unstable();
    cuts.dedup();
    cuts.windows(2)
        .filter_map(|cut| bytes.get(cut[0]..cut[1]))
        .map(<[u8]>::to_vec)
        .collect()
}
