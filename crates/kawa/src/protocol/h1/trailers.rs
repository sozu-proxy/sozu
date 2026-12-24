//! The trailer section of a chunked message (RFC 9112 §7.1.2), once parsed.

use crate::{AsBuffer, Block, BodySize, Flags, Kawa, ParsingPhase};

/// Elide the trailer fields that `elide` accepts, among those that the last
/// call of [`crate::h1::parse`] added to `message`. Returns how many fields it
/// added, elided or not, so that the caller can bound the section.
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
    mut elide: impl FnMut(&[u8]) -> bool,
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
                if !field.is_elided() && elide(field.key.data(buf)) {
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

    /// Parse `bytes`, then leave out the new trailer fields named `x-out`.
    /// Returns the number of new fields, and the names that were asked about.
    fn read(kawa: &mut Message, bytes: &str) -> (usize, Vec<String>) {
        kawa.storage.write_all(bytes.as_bytes()).unwrap();
        let before = kawa.blocks.len();
        h1::parse(kawa, &mut h1::NoCallbacks);
        assert!(!kawa.is_error());
        let mut asked = Vec::new();
        let fields = filter_new_trailers(kawa, before, |name| {
            asked.push(String::from_utf8(name.to_vec()).unwrap());
            name.eq_ignore_ascii_case(b"x-out")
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

    /// Only the trailer section is asked about, and the framing around it stays
    /// even when no field is left.
    #[test]
    fn a_trailer_left_out_leaves_the_framing() {
        for (trailers, fields, kept) in [
            ("X-Out: 1\r\nX-Sum: 2\r\nx-out: 3\r\n", 3, "X-Sum: 2\r\n"),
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

    /// A message with no trailer section is not walked: the header section of
    /// this one is all that is queued.
    #[test]
    fn a_message_without_chunks_has_no_trailers() {
        let mut kawa = make_kawa();
        let head = "POST / HTTP/1.1\r\nHost: a\r\nX-Out: 1\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(read(&mut kawa, head), (0, vec![]));
        assert!(kawa.is_terminated());
        assert_eq!(written(&mut kawa), head);
    }
}
