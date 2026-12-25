//! What HTTP/1.1 writes after a header section, when the message does not end
//! there on its own terms.
//!
//! The blocks of a message say what the peer sent. HTTP/1.1 cannot always carry
//! it: a message framed by its length has no trailers, and a response without
//! content ends with its head (RFC 9112 §6.3). [`drop_length_framed_trailers`]
//! and [`drop_bodiless_response_framing`] take out the blocks that
//! [`crate::h1::BlockConverter`] would write all the same, and
//! [`drop_bodiless_transfer_encoding`] the field that announces them: call the
//! three just before [`Kawa::prepare`]. [`drop_chunked_framing`] does it for a
//! client that speaks HTTP/1.0, which knows of no chunk. The other way around,
//! [`end_at_close`] tells whether the close of a connection ends the message that
//! was read from it.

use crate::{
    field::{compare_no_case, list_elements},
    response::status_has_no_content,
    AsBuffer, Block, BodySize, Flags, Kawa, Pair, ParsingErrorKind, ParsingPhase, StatusLine,
    Store,
};

/// Drop the trailer block of a message framed by `Content-Length`, before it is
/// written over HTTP/1.1, and return whether one was dropped.
///
/// HTTP/1.1 carries a trailer section only with chunked coding (RFC 9112 §7.1)
/// and a message framed by its length ends with the last byte of its body
/// (§6.3), while one read over HTTP/2 can have both. A trailer block is the run
/// of [`Block::Header`] before a closing [`Flags`] with `end_header` and
/// `end_stream` that does not follow the [`Block::StatusLine`] or
/// [`Block::Cookies`] of a header section. Its fields are removed and its
/// closing flags lose `end_header`, so that nothing is written after the body
/// (RFC 9110 §6.5.1 lets a recipient discard trailers). An HTTP/2 trailer block
/// is queued whole, and the converter drains every queued block in one
/// `prepare`, so the block is never split across passes.
pub fn drop_length_framed_trailers<T: AsBuffer>(kawa: &mut Kawa<T>) -> bool {
    if !matches!(kawa.body_size, BodySize::Length(_)) {
        return false;
    }
    let Some(Block::Flags(Flags {
        end_header: true,
        end_stream: true,
        ..
    })) = kawa.blocks.back()
    else {
        return false;
    };
    let closing = kawa.blocks.len() - 1;
    let first_field = kawa
        .blocks
        .range(..closing)
        .rposition(|block| !matches!(block, Block::Header(_)))
        .map_or(0, |before| before + 1);
    if first_field > 0
        && matches!(
            kawa.blocks[first_field - 1],
            Block::StatusLine | Block::Cookies
        )
    {
        return false;
    }
    kawa.blocks.drain(first_field..closing);
    if let Some(Block::Flags(flags)) = kawa.blocks.back_mut() {
        flags.end_header = false;
    }
    debug_assert!(
        !matches!(kawa.blocks.back(), Some(Block::Header(_))),
        "a dropped trailer block leaves none of its fields"
    );
    true
}

/// Take out what follows the head of a response that has no content by
/// definition, before it is written over HTTP/1.1, and return whether a trailer
/// block was dropped. The caller knows that the response has none: its status
/// ([`crate::response::status_has_no_content`]) or the request says so.
///
/// An HTTP/1.1 client reads such a response as ending with its header section
/// (RFC 9112 §6.3 rule 1), so it carries neither a last chunk nor a trailer
/// section, and any byte written after the head is read as the start of the next
/// response on a persistent connection. The end of an HTTP/2 stream, an empty
/// DATA frame or a trailer HEADERS frame, queues [`Flags`] that the converter
/// writes as `0\r\n` under chunked framing, and as the trailer fields and an
/// empty line.
///
/// Every block after the header section is cleared: its trailer fields are
/// removed (RFC 9110 §6.5.1 lets a recipient discard trailers) and its `Flags`
/// lose `end_body`, `end_chunk` and `end_header`, so that nothing is written for
/// them. A payload is not looked for: refuse or discard it where it is read. The
/// header section is the last queued [`Block::StatusLine`] (an interim head
/// queued before it is left whole) up to its first closing `Flags` with
/// `end_header`; when it is no longer queued, it was already written whole, since
/// the converter drains every queued block in one `prepare`.
/// [`drop_length_framed_trailers`] goes first, or it finds no trailers left.
pub fn drop_bodiless_response_framing<T: AsBuffer>(kawa: &mut Kawa<T>) -> bool {
    let after_head = match kawa
        .blocks
        .iter()
        .rposition(|block| matches!(block, Block::StatusLine))
    {
        Some(status_line) => match kawa.blocks.range(status_line..).position(|block| {
            matches!(
                block,
                Block::Flags(Flags {
                    end_header: true,
                    ..
                })
            )
        }) {
            Some(closing) => status_line + closing + 1,
            // The header section is not complete yet.
            None => return false,
        },
        None => 0,
    };
    let mut dropped_trailers = false;
    let mut index = after_head;
    while index < kawa.blocks.len() {
        match &mut kawa.blocks[index] {
            Block::Header(_) => {
                kawa.blocks.remove(index);
                continue;
            }
            Block::Flags(flags) => {
                dropped_trailers |= flags.end_header && flags.end_stream;
                flags.end_body = false;
                flags.end_chunk = false;
                flags.end_header = false;
            }
            _ => {}
        }
        index += 1;
    }
    dropped_trailers
}

/// Take the `Transfer-Encoding` out of the head of a response whose status says
/// that it has no content ([`status_has_no_content`]), before it is written over
/// HTTP/1.1.
///
/// Such a response ends with its head whatever the field says (RFC 9112 §6.3
/// rule 1), and nothing is written behind it. Yet some clients that read
/// `chunked` there wait for a last chunk until they give up. A server MUST NOT
/// send the field in a 1xx or a 204 (§6.1). A 304 may have it, to say how a 200
/// would have come, and whoever forwards the response may take it out.
///
/// A response to HEAD keeps it, as §6.1 allows, unless its status is one of
/// these: the field says what a GET would get.
pub fn drop_bodiless_transfer_encoding<T: AsBuffer>(kawa: &mut Kawa<T>) {
    if let StatusLine::Response { code, .. } = kawa.detached.status_line {
        if status_has_no_content(code) {
            for_each_transfer_encoding(kawa, |field, _| field.elide());
        }
    }
}

/// Take the chunked coding out of a response, before it is written to a client
/// that speaks HTTP/1.0.
///
/// Such a client takes the size of a chunk for content, and a server MUST NOT send
/// it a `Transfer-Encoding` (RFC 9112 §6.1). What is left is the content alone,
/// which ends where the connection does (§6.3 rule 8): the caller closes it behind
/// the response, and says so in its head.
///
/// Behind the head, the sizes and the ends of the chunks go, and so does the
/// trailer section, which §7.1.2 lets whoever takes the coding out discard. In a
/// head that is still queued, `chunked` leaves the `Transfer-Encoding`, and the
/// field goes with it unless it names another coding, which the content still has.
/// To call before each [`Kawa::prepare`], for as long as the response is written. A
/// response that is not chunked is left alone.
pub fn drop_chunked_framing<T: AsBuffer>(kawa: &mut Kawa<T>) {
    if kawa.body_size != BodySize::Chunked {
        return;
    }
    drop_bodiless_response_framing(kawa);
    kawa.blocks
        .retain(|block| !matches!(block, Block::ChunkHeader(_)));
    for_each_transfer_encoding(kawa, |field, buf| {
        let others: Vec<&[u8]> = list_elements(field.val.data(buf))
            .filter(|coding| !compare_no_case(coding, b"chunked"))
            .collect();
        if others.is_empty() {
            field.elide();
        } else {
            field.val = Store::from_vec(others.join(&b", "[..]));
        }
    });
}

/// Call `edit` with each `Transfer-Encoding` that is still queued, and with the
/// storage it names.
fn for_each_transfer_encoding<T: AsBuffer>(kawa: &mut Kawa<T>, edit: impl Fn(&mut Pair, &[u8])) {
    let buf = kawa.storage.buffer();
    for block in &mut kawa.blocks {
        if let Block::Header(field) = block {
            if !field.is_elided() && compare_no_case(field.key.data(buf), b"transfer-encoding") {
                edit(field, buf);
            }
        }
    }
}

/// End the message in `kawa` where its peer ended the connection, and return
/// whether that is where it ends.
///
/// Only a body with neither `Content-Length` nor chunked coding
/// ([`BodySize::Empty`]) is delimited by the close (RFC 9112 §6.3 rule 8): the
/// message is terminated. Any other is truncated, a length still short of bytes
/// or a chunked body without its last chunk and the empty line after it (§6.3
/// rule 5, §7.1), and [`cut`]. A connection that broke delimits nothing: call
/// [`cut`] then.
///
/// Only for a message whose head was read and whose end was not: ending one
/// twice would write its end twice.
pub fn end_at_close<T: AsBuffer>(kawa: &mut Kawa<T>) -> bool {
    debug_assert!(
        kawa.is_main_phase() && !kawa.is_terminated(),
        "a close only ends a message in its body phase"
    );
    if kawa.body_size != BodySize::Empty {
        cut(kawa);
        return false;
    }
    kawa.push_block(Block::Flags(Flags {
        end_body: true,
        end_chunk: false,
        end_header: false,
        end_stream: true,
    }));
    kawa.parsing_phase = ParsingPhase::Terminated;
    true
}

/// The rest of the message in `kawa` will not come: it goes to
/// [`ParsingPhase::Error`], never to a silent end. What was read of it stays
/// queued.
pub fn cut<T: AsBuffer>(kawa: &mut Kawa<T>) {
    debug_assert!(!kawa.is_terminated(), "a whole message cannot be cut");
    kawa.parsing_phase.error(ParsingErrorKind::Processing {
        message: "INTERNAL_ERROR",
    });
    debug_assert!(kawa.is_error(), "a message that was cut ends in error");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{h1, repr::Slice, Buffer, Chunk, Kind, Pair, SliceBuffer};

    type Message<'a> = Kawa<SliceBuffer<'a>>;

    fn make_kawa(kind: Kind, buf: &mut [u8]) -> Message<'_> {
        Kawa::new(kind, Buffer::new(SliceBuffer(buf)))
    }

    /// Parse `wire` behind what `kawa` already holds.
    fn parse_into(kawa: &mut Message, wire: &str) {
        kawa.storage.space()[..wire.len()].copy_from_slice(wire.as_bytes());
        kawa.storage.fill(wire.len());
        h1::parse(kawa, &mut h1::NoCallbacks);
        assert!(!kawa.is_error(), "{wire}");
    }

    /// What is written for `kawa`.
    fn written(kawa: &mut Message) -> String {
        kawa.prepare(&mut h1::BlockConverter);
        let bytes: Vec<u8> = kawa
            .as_io_slice()
            .iter()
            .flat_map(|slice| slice.to_vec())
            .collect();
        String::from_utf8(bytes).unwrap()
    }

    /// The trailer section that ends an HTTP/2 stream, as
    /// [`crate::h2::headers::decode_trailers`] queues it.
    fn push_trailers(kawa: &mut Message, fields: usize) {
        for _ in 0..fields {
            kawa.push_block(Block::Header(Pair {
                key: Store::Static(b"x-sum"),
                val: Store::Static(b"1"),
            }));
        }
        kawa.push_block(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: true,
        }));
    }

    const BODY: Block = Block::Chunk(Chunk {
        data: Store::Static(b"hello"),
    });

    /// A trailer section goes, whatever its size, and whether or not the body
    /// before it is still queued. Nothing is written in its place.
    #[test]
    fn a_length_framed_message_is_written_without_trailers() {
        for kind in [Kind::Request, Kind::Response] {
            for fields in [0, 1, 3] {
                for body in ["hello", ""] {
                    let mut buf = [0; 16];
                    let mut kawa = make_kawa(kind, &mut buf);
                    kawa.body_size = BodySize::Length(5);
                    if !body.is_empty() {
                        kawa.push_block(BODY);
                    }
                    push_trailers(&mut kawa, fields);
                    assert!(drop_length_framed_trailers(&mut kawa));
                    assert!(!drop_length_framed_trailers(&mut kawa), "once");
                    assert_eq!(written(&mut kawa), body, "{kind:?} {fields}");
                }
            }
        }
    }

    /// The fields that end a header section are not trailers, and trailers are
    /// kept where chunked coding carries them.
    #[test]
    fn a_header_section_and_a_chunked_trailer_section_are_left_alone() {
        for wire in [
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 304 Not Modified\r\nETag: \"a\"\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\nX-Sum: 1\r\n\r\n",
        ] {
            let mut buf = [0; 256];
            let mut kawa = make_kawa(Kind::Response, &mut buf);
            parse_into(&mut kawa, wire);
            assert!(kawa.is_terminated(), "{wire}");
            assert!(!drop_length_framed_trailers(&mut kawa), "{wire}");
            assert_eq!(written(&mut kawa), wire);
        }
        // A request whose last header line is its cookies, which are written
        // where the parser put their block.
        let wire = "GET / HTTP/1.1\r\nHost: a\r\nContent-Length: 0\r\nCookie: a=1\r\n\r\n";
        let mut buf = [0; 256];
        let mut kawa = make_kawa(Kind::Request, &mut buf);
        parse_into(&mut kawa, wire);
        assert!(!drop_length_framed_trailers(&mut kawa));
        assert_eq!(written(&mut kawa).len(), wire.len());
        // An unfinished message has no trailer section yet.
        let wire = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhel";
        let mut buf = [0; 256];
        let mut kawa = make_kawa(Kind::Response, &mut buf);
        parse_into(&mut kawa, wire);
        assert!(!drop_length_framed_trailers(&mut kawa));
        assert_eq!(written(&mut kawa), wire);
    }

    /// Whatever ends the stream of a response without content, its head is all
    /// that is written, and only trailers are reported.
    #[test]
    fn a_response_without_content_is_written_as_its_head() {
        const HEAD: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        const EARLY_HINTS: &str = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\n";
        for interim in ["", EARLY_HINTS] {
            // The head is still queued, or it has left.
            for sent in [false, true] {
                for trailers in [None, Some(0), Some(2)] {
                    let mut buf = [0; 256];
                    let mut kawa = make_kawa(Kind::Response, &mut buf);
                    if !interim.is_empty() {
                        parse_into(&mut kawa, interim);
                        kawa.parsing_phase = ParsingPhase::StatusLine;
                    }
                    parse_into(&mut kawa, HEAD);
                    let mut expected = kawa.blocks.len();
                    if sent {
                        kawa.blocks.clear();
                        expected = 0;
                    }
                    match trailers {
                        Some(fields) => push_trailers(&mut kawa, fields),
                        None => crate::h2::body::end_body(&mut kawa),
                    }
                    assert_eq!(
                        drop_bodiless_response_framing(&mut kawa),
                        trailers.is_some()
                    );
                    assert!(!drop_bodiless_response_framing(&mut kawa), "once");
                    assert_eq!(kawa.blocks.len(), expected + 1, "the end of the stream");
                    if sent {
                        assert_eq!(written(&mut kawa), "");
                    } else if interim.is_empty() {
                        assert_eq!(written(&mut kawa), HEAD);
                    } else {
                        // Not written: a message holds one status line.
                        let heads = kawa.blocks.iter().filter(|block| {
                            matches!(
                                block,
                                Block::Flags(Flags {
                                    end_header: true,
                                    ..
                                })
                            )
                        });
                        assert_eq!(heads.count(), 2, "both heads are left whole");
                    }
                }
            }
        }
    }

    /// The status decides: the field stays with a response that may have
    /// content, whether or not this one has, and with a request.
    #[test]
    fn a_response_without_content_says_no_transfer_encoding() {
        for (start_line, is_dropped) in [
            ("HTTP/1.1 100 Continue", true),
            ("HTTP/1.1 101 Switching Protocols", true),
            ("HTTP/1.1 199 ", true),
            ("HTTP/1.1 200 OK", false),
            ("HTTP/1.1 204 No Content", true),
            ("HTTP/1.1 205 Reset Content", false),
            ("HTTP/1.1 304 Not Modified", true),
            ("PUT / HTTP/1.1", false),
        ] {
            let head = |codings: &str| {
                format!("{start_line}\r\nX-A: 1\r\n{codings}Transfer-Encodings: 2\r\n\r\n")
            };
            let wire = head("Transfer-Encoding: gzip\r\ntransfer-ENCODING: chunked\r\n");
            let kind = match is_dropped || start_line.starts_with("HTTP") {
                true => Kind::Response,
                false => Kind::Request,
            };
            let mut buf = [0; 256];
            let mut kawa = make_kawa(kind, &mut buf);
            parse_into(&mut kawa, &wire);
            drop_bodiless_transfer_encoding(&mut kawa);
            let expected = if is_dropped { head("") } else { wire };
            assert_eq!(written(&mut kawa), expected);
        }
    }

    /// A head received in part is not cut.
    #[test]
    fn an_unfinished_head_is_left_alone() {
        let mut buf = [0; 256];
        let mut kawa = make_kawa(Kind::Response, &mut buf);
        parse_into(&mut kawa, "HTTP/1.1 200 OK\r\nX-A: 1\r\nX-B");
        let queued = kawa.blocks.len();
        assert!(!drop_bodiless_response_framing(&mut kawa));
        assert_eq!(kawa.blocks.len(), queued);
    }

    /// Wherever the response is cut in two reads, and so in two writes, the client
    /// is sent the head without `chunked` and the content without its chunks. One
    /// that lists `chunked` twice was only cut in chunks once: nothing says so any
    /// more either.
    #[test]
    fn a_chunked_response_is_written_without_its_chunks() {
        const BODY: &str = "5\r\nhello\r\n6\r\n world\r\n0\r\nX-Sum: 1\r\n\r\n";
        for (codings, left) in [
            ("Transfer-Encoding: chunked\r\n", ""),
            ("transfer-encoding: CHUNKED , \r\n", ""),
            (
                "Transfer-Encoding: x;a=b , gzip, chunked\r\n",
                "Transfer-Encoding: x;a=b, gzip\r\n",
            ),
            (
                "Transfer-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n",
                "Transfer-Encoding: gzip\r\n",
            ),
            (
                "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
                "",
            ),
        ] {
            let wire = format!("HTTP/1.1 200 OK\r\nX-A: 1\r\n{codings}X-B: 2\r\n\r\n{BODY}");
            let expected = format!("HTTP/1.1 200 OK\r\nX-A: 1\r\n{left}X-B: 2\r\n\r\nhello world");
            for cut in 0..=wire.len() {
                let mut buf = [0; 256];
                let mut kawa = make_kawa(Kind::Response, &mut buf);
                let mut sent = String::new();
                for part in [&wire[..cut], &wire[cut..]] {
                    parse_into(&mut kawa, part);
                    // Nothing is written of a head that is not whole.
                    if kawa.is_main_phase() {
                        drop_chunked_framing(&mut kawa);
                        let piece = written(&mut kawa);
                        kawa.consume(piece.len());
                        assert!(kawa.is_completed(), "{wire:?} cut at {cut}");
                        sent += &piece;
                    }
                }
                assert!(kawa.is_terminated());
                assert_eq!(sent, expected, "{wire:?} cut at {cut}");
            }
        }
    }

    /// The same for one read over HTTP/2, whose chunks `kawa` makes up. A response
    /// that ends another way is not touched.
    #[test]
    fn only_the_chunks_of_a_response_are_dropped() {
        const HEAD: &str = "HTTP/1.1 200 OK\r\n";
        for (framing, body_size, expected) in [
            (
                "Transfer-Encoding: chunked\r\n",
                BodySize::Chunked,
                "\r\nhello",
            ),
            (
                "Content-Length: 5\r\n",
                BodySize::Length(5),
                "Content-Length: 5\r\n\r\nhello",
            ),
            ("", BodySize::Empty, "\r\nhello"),
        ] {
            let mut buf = [0; 128];
            let mut kawa = make_kawa(Kind::Response, &mut buf);
            parse_into(&mut kawa, &format!("{HEAD}{framing}\r\n"));
            assert_eq!(kawa.body_size, body_size);
            kawa.storage.space()[..5].copy_from_slice(b"hello");
            kawa.storage.fill(5);
            let content = Slice { start: 0, len: 5 };
            crate::h2::body::push_data(&mut kawa, content, 5);
            crate::h2::body::end_body(&mut kawa);
            let queued = kawa.blocks.len();
            drop_chunked_framing(&mut kawa);
            let is_chunked = body_size == BodySize::Chunked;
            assert_eq!(kawa.blocks.len(), queued - usize::from(is_chunked));
            assert_eq!(written(&mut kawa), format!("{HEAD}{expected}"));
        }
    }

    /// A response whose last coding is another one ends where the connection does
    /// (RFC 9112 §6.3 rule 4), and its content is still cut in the chunks that
    /// `Transfer-Encoding` names first: neither goes.
    #[test]
    fn chunks_under_another_coding_are_left_alone() {
        const WIRE: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, x\r\n\r\n0\r\n\r\n";
        let mut buf = [0; 128];
        let mut kawa = make_kawa(Kind::Response, &mut buf);
        parse_into(&mut kawa, WIRE);
        assert_eq!(kawa.body_size, BodySize::Empty);
        drop_chunked_framing(&mut kawa);
        assert_eq!(written(&mut kawa), WIRE);
    }

    /// Only a body without framing ends with the connection. What was read of
    /// another stays queued, for a caller that wants to forward it.
    #[test]
    fn a_close_ends_a_body_without_framing_and_truncates_any_other() {
        for (framing, body, whole) in [
            ("", "", true),
            ("", "hello", true),
            ("Content-Length: 5\r\n", "", false),
            ("Content-Length: 5\r\n", "hell", false),
            ("Transfer-Encoding: chunked\r\n", "", false),
            ("Transfer-Encoding: chunked\r\n", "5\r\nhello\r\n", false),
            ("Transfer-Encoding: chunked\r\n", "0\r\nX-A: 1\r\n", false),
        ] {
            let mut buf = [0; 256];
            let mut kawa = make_kawa(Kind::Response, &mut buf);
            let wire = format!("HTTP/1.1 200 OK\r\n{framing}\r\n{body}");
            parse_into(&mut kawa, &wire);
            let queued = kawa.blocks.len();
            assert_eq!(end_at_close(&mut kawa), whole, "{wire}");
            assert_eq!(kawa.is_terminated(), whole, "{wire}");
            assert_eq!(kawa.is_error(), !whole, "{wire}");
            assert_eq!(kawa.blocks.len(), queued + usize::from(whole), "{wire}");
            if whole {
                // The end that a DATA frame with END_STREAM queues as well.
                assert!(matches!(
                    kawa.blocks.back(),
                    Some(Block::Flags(Flags {
                        end_body: true,
                        end_chunk: false,
                        end_header: false,
                        end_stream: true,
                    }))
                ));
            }
            assert_eq!(written(&mut kawa), wire);
        }
    }

    /// A connection that breaks ends no message, even one without framing. What
    /// was read of it stays queued.
    #[test]
    fn a_cut_ends_no_message_whatever_its_framing() {
        for (framing, body) in [
            ("", ""),
            ("", "hello"),
            ("Content-Length: 5\r\n", "hell"),
            ("Transfer-Encoding: chunked\r\n", "5\r\nhello\r\n"),
        ] {
            let mut buf = [0; 256];
            let mut kawa = make_kawa(Kind::Response, &mut buf);
            let wire = format!("HTTP/1.1 200 OK\r\n{framing}\r\n{body}");
            parse_into(&mut kawa, &wire);
            let queued = kawa.blocks.len();
            cut(&mut kawa);
            assert!(kawa.is_error() && !kawa.is_terminated(), "{wire}");
            assert_eq!(kawa.blocks.len(), queued, "{wire}");
            assert_eq!(written(&mut kawa), wire);
        }
    }
}
