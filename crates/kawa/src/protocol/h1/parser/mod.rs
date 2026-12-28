use log::warn;
use nom::{error::Error as NomError, Err as NomErr, Offset, ParseTo};
use std::cmp::min;
use std::mem;

/// Primitives used to parse http using nom and simd optimization when applicable
pub mod primitives;
mod scanner;

pub use scanner::selected_scanner;
#[cfg(any(test, fuzzing))]
pub use scanner::vector_blocks;

use crate::{
    protocol::{
        field::{compare_no_case, trim_ows},
        h1::parser::{
            primitives::{
                crlf, parse_chunk_header, parse_header_in, parse_header_or_cookie_in,
                parse_request_line_in, parse_response_line_in, parse_single_crumb_in, parse_url,
            },
            scanner::{Baseline, Scanner},
        },
        response::status_has_no_content,
    },
    storage::{
        AsBuffer, Block, BodySize, Chunk, ChunkHeader, Flags, Kawa, Kind, Pair, ParsingPhase,
        StatusLine, Store,
    },
};

#[inline]
fn handle_error<T: AsBuffer>(kawa: &Kawa<T>, error: NomErr<NomError<&[u8]>>) -> ParsingPhase {
    match error {
        NomErr::Error(error) | NomErr::Failure(error) => {
            let index = kawa.storage.buffer().offset(error.input) as u32;
            ParsingPhase::Error {
                marker: kawa.parsing_phase.marker(),
                kind: index.into(),
            }
        }
        NomErr::Incomplete(_) => kawa.parsing_phase,
    }
}

#[inline]
fn handle_recovery_error<T: AsBuffer>(
    kawa: &Kawa<T>,
    primary_error: NomError<&[u8]>,
    recovery_error: NomErr<NomError<&[u8]>>,
) -> ParsingPhase {
    match recovery_error {
        NomErr::Error(_) | NomErr::Failure(_) => {
            let index = kawa.storage.buffer().offset(primary_error.input) as u32;
            ParsingPhase::Error {
                marker: kawa.parsing_phase.marker(),
                kind: index.into(),
            }
        }
        NomErr::Incomplete(_) => kawa.parsing_phase,
    }
}

/// Returns true if the FINAL comma-separated transfer-coding token of a
/// Transfer-Encoding header value is `chunked`, case-insensitively, once
/// OWS has been trimmed from around the token (RFC 9112 §6.1).
#[inline]
fn ends_with_chunked_coding(val: &[u8]) -> bool {
    const CHUNKED: &[u8] = b"chunked";
    let last_token = val.rsplit(|&b| b == b',').next().unwrap_or(val);
    compare_no_case(trim_ows(last_token), CHUNKED)
}

/// A list without the empty elements that follow its last one. A recipient ignores them, and a
/// sender writes none (RFC 9110 §5.6.1).
#[inline]
fn trim_empty_elements(mut list: &[u8]) -> &[u8] {
    while let [rest @ .., b',' | b' ' | b'\t'] = list {
        list = rest;
    }
    list
}

/// Find the authority of the message and the framing of its body, and take out the fields that
/// say it another way. Returns whether a `Transfer-Encoding` overrode a `Content-Length`.
fn process_headers<T: AsBuffer>(kawa: &mut Kawa<T>) -> bool {
    let buf = kawa.storage.buffer();

    let (mut authority, path) = match &kawa.detached.status_line {
        StatusLine::Request {
            uri: Store::Slice(uri),
            method: Store::Slice(method),
            ..
        } => {
            let uri = uri.data(buf);
            let method = method.data(buf);
            match parse_url(buf, method, uri) {
                Some((authority, path)) => (authority, path),
                _ => {
                    kawa.parsing_phase.error("Invalid URI".into());
                    return false;
                }
            }
        }
        _ => (Store::Empty, Store::Empty),
    };

    // Transfer-Encoding is resolved up front, before Content-Length, because
    // repeated Transfer-Encoding field lines combine (RFC 9110 §5.3) and the
    // combined final transfer-coding is the final coding of the LAST line: a
    // split "gzip" then "chunked" frames as chunked, while "chunked" then a
    // later non-chunked line (e.g. "identity") does NOT -- the combined final
    // coding wins, so an earlier "chunked" line must never latch chunked
    // framing on its own. Knowing Transfer-Encoding presence up front also lets
    // Content-Length processing honor RFC 9110 §6.3 (a present Transfer-Encoding
    // overrides Content-Length) regardless of header order.
    let mut transfer_encoding_present = false;
    let mut transfer_encoding_final_chunked = false;
    for block in &kawa.blocks {
        if let Block::Header(header) = block {
            if let Store::Slice(key) = &header.key {
                if compare_no_case(key.data(buf), b"transfer-encoding") {
                    transfer_encoding_present = true;
                    let mut codings = header.val.data(buf);
                    // The final coding of a response is its last element that
                    // is not empty: "chunked," is chunked, and so is "chunked"
                    // before an empty line. A request spelled that way is
                    // refused below, as one whose final coding is not chunked:
                    // its next reader may not find the same coding.
                    if kawa.kind == Kind::Response {
                        codings = trim_empty_elements(codings);
                        if codings.is_empty() {
                            continue;
                        }
                    }
                    transfer_encoding_final_chunked = ends_with_chunked_coding(codings);
                }
            }
        }
    }

    let mut host_seen = false;
    let mut overrides_content_length = false;
    for block in &mut kawa.blocks {
        if let Block::Header(header) = block {
            let Store::Slice(key) = &header.key else {
                unreachable!()
            };
            let key = key.data(buf);
            if compare_no_case(key, b"host") {
                // RFC 9112 §3.2: a request with more than one Host field line
                // is answered 400. Every Host line is elided below and only
                // the first one could name the authority, so a second line was
                // dropped without a trace: the request was routed and
                // forwarded as if its sender had not said two things about
                // where it was going. The count is of lines, whatever their
                // values, and whether or not the request line names the
                // authority itself.
                if host_seen && kawa.kind == Kind::Request {
                    kawa.parsing_phase
                        .error("More than one Host header field".into());
                    return false;
                }
                host_seen = true;
                // request line has higher priority than Host header
                if let Store::Empty = authority {
                    mem::swap(&mut authority, &mut header.val);
                }
                header.elide(); // Host header is elided
            } else if compare_no_case(key, b"content-length") {
                if transfer_encoding_present {
                    // RFC 9110 §6.3: when both Transfer-Encoding and
                    // Content-Length are present, the Transfer-Encoding
                    // overrides the Content-Length. Drop every Content-Length
                    // so a single, unambiguous framing reaches downstream
                    // (anti-smuggling), and do not length-reconcile a value
                    // that no longer frames the body.
                    warn!(
                        "Found both a Transfer-Encoding and a Content-Length, ignoring the latter"
                    );
                    header.elide();
                    overrides_content_length = true;
                    continue;
                }
                // RFC 9110 §8.6: Content-Length = 1*DIGIT. Check the bytes
                // before parsing: `usize::from_str` also accepts a leading
                // '+', and the value is forwarded with its original spelling.
                // The parse still refuses the empty value and an overflow.
                let val = header.val.data(buf);
                let length = match val.iter().all(u8::is_ascii_digit).then(|| val.parse_to()) {
                    Some(Some(length)) => length,
                    _ => {
                        kawa.parsing_phase
                            .error("Invalid Content-Length field value".into());
                        return false;
                    }
                };
                match kawa.body_size {
                    BodySize::Empty => {
                        kawa.body_size = BodySize::Length(length);
                    }
                    BodySize::Length(previous_length) => {
                        if previous_length != length {
                            kawa.parsing_phase
                                .error("Inconsistent Content-Length information".into());
                            return false;
                        } else {
                            header.elide();
                        }
                    }
                    // Unreachable while `transfer_encoding_present` is false
                    // (chunked framing is only selected after this loop); elide
                    // defensively rather than panic on network-controlled input.
                    BodySize::Chunked => header.elide(),
                }
            } else if kawa.kind == Kind::Response && compare_no_case(key, b"transfer-encoding") {
                // Written without the empty elements that the pre-scan skipped,
                // and a line of nothing else is not written.
                let codings = trim_empty_elements(header.val.data(buf));
                if codings.is_empty() {
                    header.elide();
                } else {
                    header.val = Store::new_slice(buf, codings);
                }
            }
            // Transfer-Encoding header lines are otherwise left in place; their
            // combined framing was resolved by the pre-scan above. Their
            // values carry no leading/trailing OWS (RFC 9112 §5 -- stripped at
            // parse time), so what is forwarded is the coding we framed on,
            // never an obfuscated spelling of it.
        }
    }
    if transfer_encoding_present {
        if transfer_encoding_final_chunked {
            // The combined Transfer-Encoding ends in chunked -> chunked
            // framing. Any Content-Length was already elided above.
            kawa.body_size = BodySize::Chunked;
        } else if kawa.kind == Kind::Request {
            // RFC 9112 §6.3: a REQUEST whose combined Transfer-Encoding does
            // not end in chunked has no reliably determinable body length, so
            // reject rather than forward ambiguous framing.
            kawa.parsing_phase
                .error("Transfer-Encoding present without chunked as the final coding".into());
            return false;
        }
        // else: a RESPONSE with a non-chunked-final Transfer-Encoding is
        // spec-valid and close-delimited (read until connection close). The
        // Content-Length was removed above, so body_size stays Empty; a leading
        // `chunked` line does NOT force chunked framing here, because the
        // combined final coding is what determines message framing.
    }
    match &mut kawa.detached.status_line {
        StatusLine::Request {
            authority: old_authority,
            path: old_path,
            ..
        } => {
            *old_authority = authority;
            *old_path = path;
        }
        // RFC 2616, 10.2.5:
        // The 204 response MUST NOT include a message-body, and thus is always
        // terminated by the first empty line after the header fields.
        // RFC 2616, 10.3.5:
        // The 304 response MUST NOT contain a message-body, and thus is always
        // terminated by the first empty line after the header fields.
        // RFC 2616, 10.1:
        // This class of status code indicates a provisional response,
        // consisting only of the Status-Line and optional headers, and is
        // terminated by an empty line.
        StatusLine::Response { code, .. } if status_has_no_content(*code) => {
            kawa.body_size = BodySize::Length(0);
        }
        _ => {}
    };
    overrides_content_length
}

/// What the reader of a head tells its caller: [`parse`] for HTTP/1.1, and
/// [`crate::h2::headers::decode_head`] for HTTP/2.
pub trait ParserCallbacks<T: AsBuffer> {
    /// The head was read whole: it can be read and edited.
    fn on_headers(&mut self, _kawa: &mut Kawa<T>) {}

    /// The head carries both `Transfer-Encoding` and `Content-Length`. Called just before
    /// [`Self::on_headers`]. The `Transfer-Encoding` gives the body its end, and every
    /// `Content-Length` was taken out (RFC 9112 §6.3 rule 3).
    ///
    /// **Close the connection behind the response to such a request**, and send no other request
    /// on the connection that such a response came from. Another reader on the way may have ended
    /// the message by its `Content-Length`: to that reader, the next bytes of the connection are
    /// still this message, and here they would be a message that it never checked. That is request
    /// smuggling (CWE-444), and §6.1 makes the close a MUST for a server. `kawa` reads messages: it
    /// cannot do it for its caller.
    ///
    /// HTTP/2 never calls it, as it has no `Transfer-Encoding` (RFC 9113 §8.2.2).
    fn on_content_length_overridden(&mut self, _kawa: &Kawa<T>) {}
}

pub struct NoCallbacks;
impl<T: AsBuffer> ParserCallbacks<T> for NoCallbacks {}

pub fn parse<T: AsBuffer, C: ParserCallbacks<T>>(kawa: &mut Kawa<T>, callbacks: &mut C) {
    #[cfg(all(feature = "simd", target_arch = "x86_64"))]
    if let Some(scanner) = scanner::Sse42::detect() {
        // SAFETY: the processor has SSE4.2, as `scanner` proves.
        return unsafe { parse_sse42(scanner, kawa, callbacks) };
    }
    parse_in(Baseline, kawa, callbacks)
}

/// [`parse`] with the scans byte by byte, to compare the two.
#[cfg(any(test, fuzzing))]
pub fn parse_scalar<T: AsBuffer, C: ParserCallbacks<T>>(kawa: &mut Kawa<T>, callbacks: &mut C) {
    parse_in(scanner::Table, kawa, callbacks)
}

/// The copy of [`parse_in`] whose scans are inlined: only a function that enables
/// SSE4.2 takes them in.
///
/// # Safety
///
/// The processor has SSE4.2.
#[cfg(all(feature = "simd", target_arch = "x86_64"))]
#[target_feature(enable = "sse4.2")]
unsafe fn parse_sse42<T: AsBuffer, C: ParserCallbacks<T>>(
    scanner: scanner::Sse42,
    kawa: &mut Kawa<T>,
    callbacks: &mut C,
) {
    parse_in(scanner, kawa, callbacks)
}

#[inline(always)]
fn parse_in<S: Scanner, T: AsBuffer, C: ParserCallbacks<T>>(
    scanner: S,
    kawa: &mut Kawa<T>,
    callbacks: &mut C,
) {
    let mut need_processing = false;
    loop {
        let buf = kawa.storage.buffer();
        let mut unparsed_buf = kawa.storage.unparsed_data();
        while !unparsed_buf.is_empty() {
            match kawa.parsing_phase {
                ParsingPhase::StatusLine => {
                    match kawa.kind {
                        Kind::Request => match parse_request_line_in(scanner, unparsed_buf) {
                            Ok((i, (method, uri, version))) => {
                                kawa.detached.status_line = StatusLine::Request {
                                    version,
                                    method: Store::new_slice(buf, method),
                                    uri: Store::new_slice(buf, uri),
                                    authority: Store::Empty,
                                    path: Store::Empty,
                                };
                                unparsed_buf = i;
                            }
                            Err(error) => {
                                kawa.parsing_phase = handle_error(kawa, error);
                                break;
                            }
                        },
                        Kind::Response => match parse_response_line_in(scanner, unparsed_buf) {
                            Ok((i, (version, status, code, reason))) => {
                                kawa.detached.status_line = StatusLine::Response {
                                    version,
                                    code,
                                    status: Store::new_slice(buf, status),
                                    reason: Store::new_slice(buf, reason),
                                };
                                unparsed_buf = i;
                            }
                            Err(error) => {
                                kawa.parsing_phase = handle_error(kawa, error);
                                break;
                            }
                        },
                    };
                    kawa.blocks.push_back(Block::StatusLine);
                    kawa.parsing_phase = ParsingPhase::Headers;
                }
                ParsingPhase::Headers => match parse_header_or_cookie_in(scanner, unparsed_buf) {
                    Ok((i, Some((key, val)))) => {
                        kawa.blocks.push_back(Block::Header(Pair {
                            key: Store::new_slice(buf, key),
                            val: Store::new_slice(buf, val),
                        }));
                        unparsed_buf = i;
                    }
                    Ok((i, None)) => {
                        kawa.blocks.push_back(Block::Cookies);
                        kawa.parsing_phase = ParsingPhase::Cookies { first: true };
                        unparsed_buf = i;
                    }
                    Err(NomErr::Incomplete(_)) => {
                        break;
                    }
                    Err(NomErr::Error(error)) | Err(NomErr::Failure(error)) => {
                        match crlf(unparsed_buf) {
                            Ok((i, _)) => {
                                need_processing = true;
                                unparsed_buf = i;
                                break;
                            }
                            Err(recovery_error) => {
                                kawa.parsing_phase =
                                    handle_recovery_error(kawa, error, recovery_error);
                                break;
                            }
                        }
                    }
                },
                ParsingPhase::Cookies { ref mut first } => {
                    match parse_single_crumb_in(scanner, unparsed_buf, *first) {
                        Ok((i, (key, val))) => {
                            *first = false;
                            kawa.detached.jar.push_back(Pair {
                                key: Store::new_slice(buf, key),
                                val: Store::new_slice(buf, val),
                            });
                            unparsed_buf = i;
                        }
                        Err(NomErr::Incomplete(_)) => {
                            break;
                        }
                        Err(NomErr::Error(error)) | Err(NomErr::Failure(error)) => {
                            match crlf(unparsed_buf) {
                                Ok((i, _)) => {
                                    kawa.parsing_phase = ParsingPhase::Headers;
                                    unparsed_buf = i;
                                }
                                Err(recovery_error) => {
                                    kawa.parsing_phase =
                                        handle_recovery_error(kawa, error, recovery_error);
                                    break;
                                }
                            }
                        }
                    }
                }
                ParsingPhase::Body => {
                    let len = unparsed_buf.len();
                    let taken = if kawa.body_size == BodySize::Empty {
                        len
                    } else {
                        let taken = min(len, kawa.expects);
                        kawa.expects -= taken;
                        taken
                    };
                    kawa.blocks.push_back(Block::Chunk(Chunk {
                        data: Store::new_slice(buf, &unparsed_buf[..taken]),
                    }));
                    if kawa.expects == 0 {
                        kawa.parsing_phase = ParsingPhase::Terminated;
                        kawa.blocks.push_back(Block::Flags(Flags {
                            end_body: true,
                            end_chunk: false,
                            end_header: false,
                            end_stream: true,
                        }));
                    }
                    unparsed_buf = &unparsed_buf[taken..];
                }
                ParsingPhase::Chunks { ref mut first } => {
                    if kawa.expects == 0 && !*first {
                        // Its line end belongs to the chunk, not to the one behind it: it is
                        // written once it came, and it leaves the buffer with the chunk.
                        // Whoever forwards what follows without parsing it, as a tunnel does,
                        // goes on from the right byte.
                        match crlf(unparsed_buf) {
                            Ok((i, _)) => {
                                *first = true;
                                unparsed_buf = i;
                            }
                            Err(error) => {
                                kawa.parsing_phase = handle_error(kawa, error);
                                break;
                            }
                        }
                        kawa.blocks.push_back(Block::Flags(Flags {
                            end_body: false,
                            end_chunk: true,
                            end_header: false,
                            end_stream: false,
                        }));
                    } else if kawa.expects == 0 {
                        let (i, (size_hexa, size)) = match parse_chunk_header(true, unparsed_buf) {
                            Ok(ok) => {
                                *first = false;
                                ok
                            }
                            Err(error) => {
                                kawa.parsing_phase = handle_error(kawa, error);
                                break;
                            }
                        };
                        kawa.expects = size;
                        if size == 0 {
                            kawa.blocks.push_back(Block::Flags(Flags {
                                end_body: true,
                                end_chunk: false,
                                end_header: false,
                                end_stream: false,
                            }));
                            kawa.parsing_phase = ParsingPhase::Trailers;
                        } else {
                            kawa.blocks.push_back(Block::ChunkHeader(ChunkHeader {
                                length: Store::new_slice(buf, size_hexa),
                            }));
                        }
                        unparsed_buf = i;
                    } else {
                        let len = unparsed_buf.len();
                        let taken = min(len, kawa.expects);
                        kawa.expects -= taken;
                        kawa.blocks.push_back(Block::Chunk(Chunk {
                            data: Store::new_slice(buf, &unparsed_buf[..taken]),
                        }));
                        unparsed_buf = &unparsed_buf[taken..];
                    }
                }
                ParsingPhase::Trailers => match parse_header_in(scanner, unparsed_buf) {
                    Ok((i, (key, val))) => {
                        kawa.blocks.push_back(Block::Header(Pair {
                            key: Store::new_slice(buf, key),
                            val: Store::new_slice(buf, val),
                        }));
                        unparsed_buf = i;
                    }
                    Err(NomErr::Incomplete(_)) => {
                        break;
                    }
                    Err(NomErr::Error(error)) | Err(NomErr::Failure(error)) => {
                        match crlf(unparsed_buf) {
                            Ok((i, _)) => {
                                kawa.parsing_phase = ParsingPhase::Terminated;
                                kawa.blocks.push_back(Block::Flags(Flags {
                                    end_body: false,
                                    end_chunk: false,
                                    end_header: true,
                                    end_stream: true,
                                }));
                                unparsed_buf = i;
                                break;
                            }
                            Err(recovery_error) => {
                                kawa.parsing_phase =
                                    handle_recovery_error(kawa, error, recovery_error);
                                break;
                            }
                        }
                    }
                },
                ParsingPhase::Terminated | ParsingPhase::Error { .. } => break,
            };
        }
        // it is absolutely essential that this line is called at the end of a parsing phase
        // do not for any reason short circuit this line
        let parsed = buf.offset(unparsed_buf);
        debug_assert!(
            kawa.storage.head <= parsed && parsed <= kawa.storage.end,
            "the parser stops outside of what it was given"
        );
        kawa.storage.head = parsed;
        #[cfg(debug_assertions)]
        kawa.check_invariants();
        if need_processing {
            let overrides_content_length = process_headers(kawa);
            if kawa.is_error() {
                return;
            }
            need_processing = false;
            kawa.parsing_phase = match kawa.body_size {
                BodySize::Chunked => ParsingPhase::Chunks { first: true },
                BodySize::Length(0) => ParsingPhase::Terminated,
                BodySize::Length(length) => {
                    kawa.expects = length;
                    ParsingPhase::Body
                }
                // RFC 9112 §6.3 rule 7: a request with neither Content-Length
                // nor Transfer-Encoding has no body. Ending it here leaves a
                // pipelined request unparsed instead of taking it as a body.
                BodySize::Empty if kawa.kind == Kind::Request => ParsingPhase::Terminated,
                // RFC 9112 §6.3 rule 8: such a response is read until the
                // connection closes.
                BodySize::Empty => {
                    kawa.expects = 1;
                    ParsingPhase::Body
                }
            };
            if overrides_content_length {
                callbacks.on_content_length_overridden(kawa);
            }
            callbacks.on_headers(kawa);
            kawa.blocks.push_back(Block::Flags(Flags {
                end_body: false,
                end_chunk: false,
                end_header: true,
                end_stream: kawa.is_terminated(),
            }));
        } else {
            return;
        }
    }
}
