//! The body of a message, from the DATA frames that carry it (RFC 9113 §8.1).
//!
//! A DATA payload is read in the storage of the message it belongs to, right
//! after what was parsed there. [`push_data`] turns it into blocks,
//! [`discard_data`] drops it, [`end_body`] marks the end of the message, and
//! [`broken_content_length`] compares the octets received with the
//! `content-length` announced (RFC 9113 §8.1.1).
//!
//! Which frames are refused, and what the windows are credited with, is up to
//! the caller: a refused payload is still counted by flow control.

use std::io::Write as _;

use crate::{
    repr::Slice, AsBuffer, Block, BodySize, Chunk, ChunkHeader, Flags, Kawa, ParsingPhase, Store,
};

/// Add the content of a DATA frame to `kawa`.
///
/// The payload is what `kawa.storage` holds after its parsed part: `wire_len`
/// octets, padding and pad length included (RFC 9113 §6.1). `content` is the
/// part of it that is not padding, as [`super::parser::frame_body`] gives it:
/// relative to the start of the payload.
///
/// The content of a chunked message gets the framing of a chunk too, for
/// [`crate::h1::BlockConverter`]; the HTTP/2 converter leaves it out. An empty
/// content adds no block. As a chunk of length 0 it would end the body (RFC 9112
/// §7.1), and in any message a block without a byte to send is never consumed:
/// the message would not be complete once the rest of it has left.
pub fn push_data<T: AsBuffer>(kawa: &mut Kawa<T>, mut content: Slice, wire_len: usize) {
    debug_assert!(
        content.start as usize + content.len() <= wire_len,
        "the content of a DATA frame is a part of its payload"
    );
    debug_assert!(
        kawa.storage.head + wire_len <= kawa.storage.end,
        "a DATA payload is read whole before it is added to its message"
    );
    let content_len = content.len();
    if content_len == 0 {
        // No block refers to its padding, so nothing would free the room it takes.
        discard_data(kawa, wire_len);
        return;
    }
    // The head moves over the padding as well, or the next frame would read it.
    content.start = content.start.saturating_add(kawa.storage.head as u32);
    kawa.storage.head += wire_len;
    let chunked = kawa.body_size == BodySize::Chunked;
    if chunked {
        let mut length = Vec::with_capacity(16);
        let _ = write!(length, "{content_len:x}");
        kawa.push_block(Block::ChunkHeader(ChunkHeader {
            length: Store::from_vec(length),
        }));
    }
    kawa.push_block(Block::Chunk(Chunk {
        data: Store::Slice(content),
    }));
    if chunked {
        kawa.push_block(Block::Flags(Flags {
            end_body: false,
            end_chunk: true,
            end_header: false,
            end_stream: false,
        }));
    }
}

/// Drop the payload of a DATA frame, `wire_len` octets as for [`push_data`].
///
/// For the content of a response to HEAD, which has none (RFC 9110 §9.3.2), and
/// for the padding of a frame without content. The payload leaves the storage at
/// once: no block refers to it, so nothing would free the room it takes, and a
/// payload larger than the buffer would block the reads of the connection before
/// its END_STREAM. What came before it may have left while it was read, and then
/// the whole buffer is free again.
pub fn discard_data<T: AsBuffer>(kawa: &mut Kawa<T>, wire_len: usize) {
    debug_assert_eq!(
        kawa.storage.end,
        kawa.storage.head + wire_len,
        "a DATA payload being read is the tail of the stream buffer"
    );
    kawa.storage.end = kawa.storage.head;
    kawa.make_room();
}

/// End `kawa` with its body, as the END_STREAM flag of a DATA frame does. No
/// trailer follows.
pub fn end_body<T: AsBuffer>(kawa: &mut Kawa<T>) {
    let end_chunk = kawa.body_size == BodySize::Chunked;
    kawa.push_block(Block::Flags(Flags {
        end_body: true,
        end_chunk,
        end_header: false,
        end_stream: true,
    }));
    kawa.parsing_phase = ParsingPhase::Terminated;
}

/// The `content-length` that `received` octets of content break, if there is
/// one: exceeded at any time, or not reached when the message `ended`
/// (RFC 9113 §8.1.1).
///
/// A response without content by definition (to HEAD, 1xx, 204, 304) may
/// announce a length and carry nothing: the caller does not ask for these.
pub fn broken_content_length(body_size: BodySize, received: usize, ended: bool) -> Option<usize> {
    match body_size {
        BodySize::Length(announced) if received > announced => Some(announced),
        BodySize::Length(announced) if ended && received < announced => Some(announced),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        h1,
        h2::{
            headers::{decode_head, FieldBlockLimits},
            hpack::{Decoder, Encoder},
            parser::{self, Frame, FrameHeader, FrameType},
        },
        Buffer, Kind, OutBlock,
    };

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

    fn make_kawa(body_size: BodySize) -> Message {
        let mut kawa = Kawa::new(Kind::Request, Buffer::new(Storage(vec![0; 1 << 16])));
        kawa.body_size = body_size;
        kawa.parsing_phase = ParsingPhase::Body;
        kawa
    }

    /// Read a DATA frame of `content`, padded with `padding` octets when there
    /// is one, in the storage of `kawa`. Return its content and its wire length.
    fn read_data(kawa: &mut Message, content: &[u8], padding: Option<u8>) -> (Slice, usize) {
        let mut payload = Vec::new();
        payload.extend(padding);
        payload.extend_from_slice(content);
        payload.resize(payload.len() + usize::from(padding.unwrap_or(0)), 0xEE);
        kawa.storage.write_all(&payload).unwrap();
        let header = FrameHeader {
            payload_len: payload.len() as u32,
            frame_type: FrameType::Data,
            flags: if padding.is_some() { 0x8 } else { 0 },
            stream_id: 1,
        };
        let frame = parser::frame_body(kawa.storage.unparsed_data(), &header);
        let Ok((_, Frame::Data(data))) = frame else {
            panic!("a DATA frame must parse, got {frame:?}");
        };
        (data.payload, payload.len())
    }

    /// What the converter of `h1` writes for the blocks of `kawa`.
    fn h1_bytes(kawa: &mut Message) -> Vec<u8> {
        kawa.prepare(&mut h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        kawa.out
            .iter()
            .flat_map(|block| match block {
                OutBlock::Store(store) => store.data(buffer).to_vec(),
                OutBlock::Delimiter => Vec::new(),
            })
            .collect()
    }

    /// The content of the chunks of `kawa`, put end to end.
    fn content(kawa: &Message) -> Vec<u8> {
        let buffer = kawa.storage.buffer();
        kawa.blocks
            .iter()
            .filter_map(|block| match block {
                Block::Chunk(chunk) => Some(chunk.data.data(buffer)),
                _ => None,
            })
            .collect::<Vec<_>>()
            .concat()
    }

    /// Each frame adds its content and nothing of its padding, whichever frame
    /// came before it.
    #[test]
    fn the_padding_of_a_frame_is_left_out() {
        let mut kawa = make_kawa(BodySize::Length(8));
        for (bytes, padding) in [(&b"abc"[..], Some(5)), (b"de", None), (b"fgh", Some(0))] {
            let (slice, wire_len) = read_data(&mut kawa, bytes, padding);
            push_data(&mut kawa, slice, wire_len);
            assert_eq!(kawa.storage.head, kawa.storage.end);
        }
        assert_eq!(kawa.blocks.len(), 3);
        assert_eq!(content(&kawa), b"abcdefgh");
        assert!(!kawa.is_terminated());
        end_body(&mut kawa);
        assert!(kawa.is_terminated());
        assert_eq!(h1_bytes(&mut kawa), b"abcdefgh");
    }

    /// A chunked message gets one chunk per frame, and none for a frame with
    /// no content: written `0`, it would end the body before its time.
    #[test]
    fn an_empty_frame_does_not_end_a_chunked_body() {
        let mut kawa = make_kawa(BodySize::Chunked);
        for bytes in [&b"0123456789abcdefg"[..], b"", b"!"] {
            let (slice, wire_len) = read_data(&mut kawa, bytes, Some(2));
            push_data(&mut kawa, slice, wire_len);
        }
        end_body(&mut kawa);
        assert_eq!(
            h1_bytes(&mut kawa),
            b"11\r\n0123456789abcdefg\r\n1\r\n!\r\n0\r\n\r\n"
        );
    }

    /// A frame without content leaves nothing to send, whatever the framing
    /// and the padding, and takes no room: the message is complete when what came
    /// before has left.
    #[test]
    fn an_empty_frame_adds_no_block() {
        for body_size in [BodySize::Length(4), BodySize::Chunked] {
            let mut kawa = make_kawa(body_size);
            let room = kawa.storage.available_space();
            for padding in [None, Some(3)] {
                let (slice, wire_len) = read_data(&mut kawa, b"", padding);
                push_data(&mut kawa, slice, wire_len);
                assert_eq!(kawa.storage.head, kawa.storage.end);
                assert_eq!(kawa.storage.available_space(), room, "{padding:?}");
            }
            assert!(kawa.is_completed(), "{:?}", kawa.blocks);
        }
    }

    /// What came before a payload may leave while it is read. Once that payload
    /// is dropped the buffer is empty, and has all its room.
    ///
    /// TO SEE THIS RED: leave `Kawa::make_room` out of `discard_data`.
    #[test]
    fn a_payload_dropped_behind_what_has_left_frees_the_whole_buffer() {
        for dropped in [&b""[..], b"dropped"] {
            let mut kawa = make_kawa(BodySize::Length(4));
            let (slice, wire_len) = read_data(&mut kawa, b"sent", None);
            push_data(&mut kawa, slice, wire_len);
            let (slice, wire_len) = read_data(&mut kawa, dropped, Some(9));
            assert_eq!(h1_bytes(&mut kawa), b"sent");
            kawa.consume(4);
            assert!(kawa.is_completed() && kawa.storage.start > 0);
            if dropped.is_empty() {
                push_data(&mut kawa, slice, wire_len);
            } else {
                discard_data(&mut kawa, wire_len);
            }
            assert_eq!(kawa.storage.available_space(), kawa.storage.capacity());
        }
    }

    /// A payload dropped leaves no block and gives its room back.
    #[test]
    fn a_payload_dropped_takes_no_room() {
        let mut kawa = make_kawa(BodySize::Length(100));
        let (slice, wire_len) = read_data(&mut kawa, b"kept", None);
        push_data(&mut kawa, slice, wire_len);
        let (head, room) = (kawa.storage.head, kawa.storage.available_space());
        let (_, wire_len) = read_data(&mut kawa, b"dropped", Some(9));
        assert_eq!(kawa.storage.available_space(), room - wire_len);
        discard_data(&mut kawa, wire_len);
        assert_eq!(kawa.storage.available_space(), room);
        assert_eq!(kawa.storage.head, head);
        assert_eq!(kawa.blocks.len(), 1);
        assert_eq!(content(&kawa), b"kept");
    }

    #[test]
    fn a_length_is_broken_as_soon_as_it_is_exceeded() {
        const LENGTH: BodySize = BodySize::Length(5);
        for ended in [false, true] {
            assert_eq!(broken_content_length(LENGTH, 5, ended), None);
            assert_eq!(broken_content_length(LENGTH, 6, ended), Some(5));
            for body_size in [BodySize::Empty, BodySize::Chunked] {
                assert_eq!(broken_content_length(body_size, usize::MAX, ended), None);
            }
        }
        assert_eq!(broken_content_length(LENGTH, 4, false), None);
        assert_eq!(broken_content_length(LENGTH, 4, true), Some(5));
        assert_eq!(broken_content_length(LENGTH, 0, true), Some(5));
        assert_eq!(broken_content_length(BodySize::Length(0), 0, true), None);
    }

    /// However a body is cut in frames and padded, the request written over
    /// HTTP/1.1 is one request with the same body, and nothing behind it.
    #[test]
    fn a_body_reads_back_over_http1_however_it_is_cut() {
        // A small generator (xorshift), so that each run checks the same bodies.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        for _ in 0..2_000 {
            // What a chunked body is made of, so that a wrong cut reads as one.
            let body: Vec<u8> = (0..next(600)).map(|_| b"0\r\n1a "[next(6)]).collect();
            let length = body.len().to_string();
            let mut fields = vec![
                (&b":method"[..], &b"POST"[..]),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
            ];
            if next(2) == 0 {
                fields.push((b"content-length", length.as_bytes()));
            }
            let mut encoder = Encoder::new();
            let mut block = Vec::new();
            for field in fields {
                encoder.encode_header_into(field, &mut block);
            }
            let mut kawa = make_kawa(BodySize::Empty);
            kawa.parsing_phase = ParsingPhase::StatusLine;
            let limits = FieldBlockLimits {
                max_list_size: 65_536,
                max_fields: 100,
            };
            let callbacks = &mut h1::NoCallbacks;
            let (_, result) = decode_head(
                &mut Decoder::new(),
                &mut kawa,
                &block,
                false,
                limits,
                callbacks,
            );
            assert_eq!(result, Ok(()));

            let mut rest = &body[..];
            while !rest.is_empty() || next(4) == 0 {
                let (frame, after) = rest.split_at(next(rest.len() + 1));
                rest = after;
                let padding = (next(2) == 0).then(|| next(256) as u8);
                let (slice, wire_len) = read_data(&mut kawa, frame, padding);
                push_data(&mut kawa, slice, wire_len);
            }
            assert_eq!(
                broken_content_length(kawa.body_size, body.len(), true),
                None
            );
            end_body(&mut kawa);

            let written = h1_bytes(&mut kawa);
            let mut read = Kawa::new(Kind::Request, Buffer::new(Storage(vec![0; 1 << 16])));
            read.storage.write_all(&written).unwrap();
            h1::parse(&mut read, &mut h1::NoCallbacks);
            assert!(read.is_terminated(), "{}", written.escape_ascii());
            assert!(read.storage.unparsed_data().is_empty());
            assert_eq!(content(&read), body);
        }
    }
}
