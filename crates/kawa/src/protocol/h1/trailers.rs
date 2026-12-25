//! The trailer section of a chunked message (RFC 9112 §7.1.2), once parsed.

use crate::{
    protocol::field::compare_no_case, AsBuffer, Block, BodySize, Flags, Kawa, ParsingPhase,
};

/// Whether the line of a trailer field with this `value` also reads as a
/// request line (RFC 9112 §3): a method, a target and a version, with white
/// space between them.
///
/// Some servers do not read the trailer section of a chunked request. They
/// leave it on the connection, where they look for the next request: there,
/// the trailer `GET: /hidden HTTP/1.1` is a request of the method `GET:`, the
/// trailers behind it are its header fields, and no proxy in front of the
/// server has seen it.
///
/// Such a server takes any name for a method, so the value alone tells. What
/// it takes for white space, and in which case it wants the version, varies:
/// here, every byte that is not a visible ASCII character is white space, and
/// the case does not matter. A value that starts with the version has no
/// target in front of it, and a digest in Base64 may start so by chance: it is
/// no request line.
pub fn reads_as_request_line(value: &[u8]) -> bool {
    const VERSION: &[u8] = b"HTTP/";
    value.windows(1 + VERSION.len()).any(|window| {
        let (space, version) = window.split_at(1);
        !space[0].is_ascii_graphic() && compare_no_case(version, VERSION)
    })
}

/// Elide the trailer fields that `elide` accepts, by their name and their
/// value, among those that the last call of [`crate::h1::parse`] added to
/// `message`. Returns how many fields it added, elided or not, so that the
/// caller can bound the section.
///
/// The parser has no callback for trailers: it stores each field as a
/// [`Block::Header`] after the [`Flags`] block that carries `end_body` (the last
/// chunk), then closes the section with a [`Flags`] block that carries
/// `end_header` and `end_stream`. Call this after each `parse`, with
/// `first_new_block` set to `message.blocks.len()` read just before it. The
/// walk goes back from the end of the queue, over the closing block and the
/// trailer fields, and stops at the first other block (the `end_body` marker) or
/// at `first_new_block`. It never reaches the header section, which ends with
/// its own `end_header` marker before the chunks.
///
/// Stopping at `first_new_block` keeps the total walk linear in the number of
/// trailer fields: the fields queued before were already examined, and counted,
/// by the call that followed the parse which queued them, so a peer that sends
/// one line per segment does not make each call walk the whole section again.
/// Parsing only appends blocks, and `prepare` only takes them from the front, so
/// the fields past `first_new_block` are the new ones even when earlier ones
/// were already forwarded. For the same reason, sum what this returns rather
/// than count the queue.
///
/// Both converters skip an elided field, so the last chunk and the closing empty
/// line are still written: the framing stays valid even when every trailer field
/// is left out. A message that is not chunked, or that has not reached its
/// trailer section, is not walked at all.
pub fn filter_new_trailers<T: AsBuffer>(
    message: &mut Kawa<T>,
    first_new_block: usize,
    mut elide: impl FnMut(&[u8], &[u8]) -> bool,
) -> usize {
    if message.body_size != BodySize::Chunked
        || !matches!(
            message.parsing_phase,
            ParsingPhase::Trailers | ParsingPhase::Terminated
        )
    {
        return 0;
    }
    // Pre: the caller read the length before a parse, which only appends.
    debug_assert!(
        first_new_block <= message.blocks.len(),
        "first_new_block must be a block count read before the parse"
    );
    let first_new_block = first_new_block.min(message.blocks.len());
    let buf = message.storage.buffer();
    let mut fields = 0;
    for block in message.blocks.range_mut(first_new_block..).rev() {
        match block {
            Block::Flags(Flags {
                end_body: false,
                end_chunk: false,
                end_header: true,
                end_stream: true,
            }) => {}
            Block::Header(field) => {
                fields += 1;
                if !field.is_elided() && elide(field.key.data(buf), field.val.data(buf)) {
                    field.elide();
                }
            }
            _ => break,
        }
    }
    // Post: only blocks appended by the last parse are touched.
    debug_assert!(
        fields <= message.blocks.len() - first_new_block,
        "only blocks appended by the last parse are counted"
    );
    fields
}

/// Whether the next [`Kawa::prepare`] writes a trailer field of `message` over
/// HTTP/1.1: one that is still in the queue, and is not elided. Only a chunked
/// message has any (RFC 9112 §7.1), and its head must be whole.
///
/// The trailer section is at the end of the queue, in front of its closing
/// [`Flags`] once it is whole: the body before it is not walked.
pub fn holds_trailers<T: AsBuffer>(message: &Kawa<T>) -> bool {
    let ends_message = |block: &&Block| matches!(block, Block::Flags(flags) if flags.end_stream);
    message.body_size == BodySize::Chunked
        && message
            .blocks
            .iter()
            .rev()
            .skip_while(ends_message)
            .map_while(|block| match block {
                Block::Header(field) => Some(field),
                _ => None,
            })
            .any(|field| !field.is_elided())
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;
    use crate::{h1, Buffer, Kind, OutBlock};

    struct Storage(Vec<u8>);

    impl AsBuffer for Storage {
        fn as_buffer(&self) -> &[u8] {
            &self.0
        }
        fn as_mut_buffer(&mut self) -> &mut [u8] {
            &mut self.0
        }
    }

    type Message = Kawa<Storage>;

    const HEAD: &str =
        "POST / HTTP/1.1\r\nHost: a\r\nX-Out: 1\r\nTransfer-Encoding: chunked\r\n\r\n";

    fn make_kawa() -> Message {
        Kawa::new(Kind::Request, Buffer::new(Storage(vec![0; 1 << 12])))
    }

    /// Parse `bytes`, then leave out the new trailer fields named `x-out`, and
    /// those whose value is `out`. Returns the number of new fields, and the
    /// names that were asked about.
    fn read(kawa: &mut Message, bytes: &str) -> (usize, Vec<String>) {
        kawa.storage.write_all(bytes.as_bytes()).unwrap();
        let before = kawa.blocks.len();
        h1::parse(kawa, &mut h1::NoCallbacks);
        assert!(!kawa.is_error());
        let mut asked = Vec::new();
        let fields = filter_new_trailers(kawa, before, |name, value| {
            asked.push(String::from_utf8(name.to_vec()).unwrap());
            name.eq_ignore_ascii_case(b"x-out") || value == b"out"
        });
        (fields, asked)
    }

    /// What is written for `kawa`, taken out of its queue.
    fn written(kawa: &mut Message) -> String {
        kawa.prepare(&mut h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let bytes: Vec<u8> = kawa
            .out
            .drain(..)
            .flat_map(|block| match block {
                OutBlock::Store(store) => store.data(buffer).to_vec(),
                OutBlock::Delimiter => Vec::new(),
            })
            .collect();
        String::from_utf8(bytes).unwrap()
    }

    /// The version makes a request line where white space comes just before it,
    /// whatever a server takes for white space and in whatever case.
    #[test]
    fn a_value_may_read_as_the_end_of_a_request_line() {
        for value in [
            &b"/ HTTP/1.1"[..],
            b"/hidden HTTP/1.1",
            b"http://a/hidden HTTP/1.0",
            b"* HTTP/2",
            b"/ HTTP/",
            b"/hidden  HTTP/1.1",
            b"/hidden\tHTTP/1.1",
            b"/hidden\x0bHTTP/1.1",
            b"/hidden\x7fHTTP/1.1",
            b"/hidden\x85HTTP/1.1",
            b"/hidden\xa0HTTP/1.1",
            "/hidden\u{2003}HTTP/1.1".as_bytes(),
            b"/hidden http/1.1",
            b"/hidden hTtP/1.1",
            b"/hidden HTTP/ 1.1",
            b"/hidden HTTP/1.1 more",
            b"HTTP/1.1 HTTP/1.1",
            b" HTTP/1.1",
        ] {
            let shown = String::from_utf8_lossy(value);
            assert!(reads_as_request_line(value), "{shown:?}");
        }
        for value in [
            &b""[..],
            b"/hidden",
            b"/ HTTP",
            b"HTTP/1.1",
            b"/hiddenHTTP/1.1",
            b"/hidden,HTTP/1.1",
            b"/hidden~HTTP/1.1",
            b"/hidden!HTTP/1.1",
            b"/hidden XHTTP/1.1",
            b"/hidden HTTPS/1.1",
            b"/hidden HTTP /1.1",
            b"see http over TLS",
            b"HTTP/AbC+dEf/0123456789abcdefghijklmnopqrstu=",
            b"abc HTT",
        ] {
            let shown = String::from_utf8_lossy(value);
            assert!(!reads_as_request_line(value), "{shown:?}");
        }
    }

    /// Only the trailer section is asked about, and the framing around it stays
    /// even when no field is left.
    #[test]
    fn a_trailer_left_out_leaves_the_framing() {
        for (trailers, fields, kept) in [
            ("X-Out: 1\r\nX-Sum: 2\r\nx-out: 3\r\n", 3, "X-Sum: 2\r\n"),
            ("X-Sum: out\r\nX-Sum: 2\r\n", 2, "X-Sum: 2\r\n"),
            ("X-Out: 1\r\n", 1, ""),
            ("", 0, ""),
        ] {
            let mut kawa = make_kawa();
            let (seen, asked) = read(&mut kawa, &format!("{HEAD}2\r\nhi\r\n0\r\n{trailers}\r\n"));
            assert!(kawa.is_terminated());
            assert_eq!((seen, asked.len()), (fields, fields));
            assert_eq!(
                written(&mut kawa),
                format!("{HEAD}2\r\nhi\r\n0\r\n{kept}\r\n")
            );
        }
    }

    /// Each field is seen by one call, however the section is cut and whatever
    /// was already written.
    #[test]
    fn each_field_is_seen_once() {
        let mut kawa = make_kawa();
        assert_eq!(read(&mut kawa, HEAD), (0, vec![]));
        assert_eq!(read(&mut kawa, "2\r\nhi\r\n"), (0, vec![]));
        let (fields, asked) = read(&mut kawa, "0\r\nX-A: 1\r\nX-Out: 2\r\nX-B");
        assert_eq!((fields, asked.join(" ")), (2, "X-Out X-A".to_owned()));
        assert!(written(&mut kawa).ends_with("0\r\nX-A: 1\r\n"));
        assert_eq!(read(&mut kawa, ": 3\r\n"), (1, vec!["X-B".to_owned()]));
        assert_eq!(read(&mut kawa, "X-Out: 4"), (0, vec![]));
        assert_eq!(read(&mut kawa, "\r\n\r\n"), (1, vec!["X-Out".to_owned()]));
        assert!(kawa.is_terminated());
        assert_eq!(written(&mut kawa), "X-B: 3\r\n\r\n");
    }

    /// Trailers are held from the read that brings them until they are written,
    /// whether the head left before them or not. An elided one never is.
    #[test]
    fn trailers_are_held_until_they_are_written() {
        for reads in [
            &[("0\r\nX-A: 1\r\n\r\n", true)][..],
            &[(
                "2\r\nhi\r\n0\r\nX-Out: 1\r\nX-A: 1\r\nX-Out: 1\r\n\r\n",
                true,
            )],
            &[("0\r\nX-Out: 1\r\n\r\n", false)],
            &[("0\r\n\r\n", false)],
            &[
                ("2\r\nhi\r\n", false),
                ("0\r\nX-A: 1\r\nX-B", true),
                (": 2\r\n", true),
                ("X-Out: 1\r\n", false),
                ("\r\n", false),
            ],
        ] {
            for head_left in [false, true] {
                let mut kawa = make_kawa();
                read(&mut kawa, HEAD);
                assert!(!holds_trailers(&kawa), "the head");
                if head_left {
                    written(&mut kawa);
                }
                for &(bytes, held) in reads {
                    read(&mut kawa, bytes);
                    assert_eq!(holds_trailers(&kawa), held, "{bytes:?} of {reads:?}");
                    written(&mut kawa);
                    assert!(!holds_trailers(&kawa), "{bytes:?} once written");
                }
                assert!(kawa.is_terminated(), "{reads:?}");
            }
        }
    }

    /// A message with no trailer section is not walked: the header section of
    /// this one is all that is queued.
    #[test]
    fn a_message_without_chunks_has_no_trailers() {
        let mut kawa = make_kawa();
        let head = "POST / HTTP/1.1\r\nHost: a\r\nX-Out: 1\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(read(&mut kawa, head), (0, vec![]));
        assert!(!holds_trailers(&kawa));
        assert!(kawa.is_terminated());
        assert_eq!(written(&mut kawa), head);
    }
}
