//! H2 frame-header and control-frame serializer.
//!
//! Encoders for the wire format defined in RFC 9113 §4 and §6 (frame header,
//! SETTINGS, PING, GOAWAY, RST_STREAM, WINDOW_UPDATE), into a buffer of the
//! caller. The bodies of HEADERS and DATA are the caller's; this module owns
//! only the structural framing and the reserved-bit masking guard against
//! malformed stream identifiers.

use super::{
    parser::{self, FrameHeader, FrameType, H2Error},
    settings::H2Settings,
};

/// A frame that was not written whole. The buffer may already hold its header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenError {
    /// The part being written, header or payload, needs this many bytes more
    /// than the buffer has left. The whole frame may need more.
    BufferTooSmall(usize),
}

impl std::fmt::Display for GenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for GenError {}

/// Copies `bytes` to the start of `buf`, whole or not at all, and returns the
/// rest of `buf` with the number of bytes written.
fn put<'a>(buf: &'a mut [u8], bytes: &[u8]) -> Result<(&'a mut [u8], usize), GenError> {
    if buf.len() < bytes.len() {
        return Err(GenError::BufferTooSmall(bytes.len() - buf.len()));
    }
    let (written, rest) = buf.split_at_mut(bytes.len());
    written.copy_from_slice(bytes);
    Ok((rest, bytes.len()))
}

pub const H2_PRI: &str = "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
pub const SETTINGS_ACKNOWLEDGEMENT: [u8; 9] = [0, 0, 0, 4, 1, 0, 0, 0, 0];
pub const PING_ACKNOWLEDGEMENT_HEADER: [u8; 9] = [0, 0, 8, 6, 1, 0, 0, 0, 0];

pub fn gen_frame_header<'a>(
    buf: &'a mut [u8],
    frame: &FrameHeader,
) -> Result<(&'a mut [u8], usize), GenError> {
    // RFC 9113 §4.1: the high-order bit of any stream identifier on the
    // wire is reserved and MUST be zero. Masking with
    // `parser::STREAM_ID_MASK` defends against a rogue caller handing us
    // a `StreamId`-typed `u32` with the reserved R-bit set, which would
    // otherwise leak verbatim into the frame header and risk peer rejection
    // or misrouting.
    let [_, length @ ..] = frame.payload_len.to_be_bytes();
    let stream_id = (frame.stream_id & parser::STREAM_ID_MASK).to_be_bytes();
    let mut header = [0; parser::FRAME_HEADER_SIZE];
    header[..3].copy_from_slice(&length);
    header[3] = serialize_frame_type(&frame.frame_type);
    header[4] = frame.flags;
    header[5..].copy_from_slice(&stream_id);

    put(buf, &header).map(|(buf, size)| {
        // The header is the RFC 9113 §4.1 fixed-size envelope: on success it is
        // always exactly 9 bytes, never more.
        debug_assert_eq!(
            size,
            parser::FRAME_HEADER_SIZE,
            "a serialized H2 frame header is always exactly 9 bytes"
        );
        (buf, size)
    })
}

pub fn serialize_frame_type(f: &FrameType) -> u8 {
    match *f {
        FrameType::Data => 0,
        FrameType::Headers => 1,
        FrameType::Priority => 2,
        FrameType::RstStream => 3,
        FrameType::Settings => 4,
        FrameType::PushPromise => 5,
        FrameType::Ping => 6,
        FrameType::GoAway => 7,
        FrameType::WindowUpdate => 8,
        FrameType::Continuation => 9,
        // RFC 9218 §7.1 PRIORITY_UPDATE. Only a client sends this frame: the
        // arm keeps the type-byte map round-trippable.
        FrameType::PriorityUpdate => 0x10,
        // FrameType::Unknown is a parser-only variant used to ignore
        // extension frames per RFC 9113 §5.5.
        FrameType::Unknown(t) => t,
    }
}

pub fn gen_ping_acknowledgement<'a>(
    buf: &'a mut [u8],
    payload: &[u8],
) -> Result<(&'a mut [u8], usize), GenError> {
    let payload_len = payload.len();
    put(buf, &PING_ACKNOWLEDGEMENT_HEADER)
        .and_then(|(buf, header)| put(buf, payload).map(|(buf, size)| (buf, header + size)))
        .map(|(buf, size)| {
            // A PING ACK is the 9-byte canned header (whose length field encodes 8)
            // followed by the opaque 8-byte payload echoed back verbatim. On success
            // the emitted byte count is exactly header + payload.
            debug_assert_eq!(
                size,
                PING_ACKNOWLEDGEMENT_HEADER.len() + payload_len,
                "PING ACK emits the 9-byte header plus the echoed payload"
            );
            (buf, size)
        })
}

pub fn gen_settings<'a>(
    buf: &'a mut [u8],
    settings: &H2Settings,
) -> Result<(&'a mut [u8], usize), GenError> {
    let payload_len = parser::SETTINGS_ENTRY_SIZE * parser::SETTINGS_COUNT;
    gen_frame_header(
        buf,
        &FrameHeader {
            payload_len,
            frame_type: FrameType::Settings,
            flags: 0,
            stream_id: 0,
        },
    )
    .and_then(|(buf, old_size)| {
        let entries: [(u16, u32); parser::SETTINGS_COUNT as usize] = [
            (
                parser::SETTINGS_HEADER_TABLE_SIZE,
                settings.settings_header_table_size,
            ),
            (
                parser::SETTINGS_ENABLE_PUSH,
                settings.settings_enable_push as u32,
            ),
            (
                parser::SETTINGS_MAX_CONCURRENT_STREAMS,
                settings.settings_max_concurrent_streams,
            ),
            (
                parser::SETTINGS_INITIAL_WINDOW_SIZE,
                settings.settings_initial_window_size,
            ),
            (
                parser::SETTINGS_MAX_FRAME_SIZE,
                settings.settings_max_frame_size,
            ),
            (
                parser::SETTINGS_MAX_HEADER_LIST_SIZE,
                settings.settings_max_header_list_size,
            ),
            (
                parser::SETTINGS_ENABLE_CONNECT_PROTOCOL,
                settings.settings_enable_connect_protocol as u32,
            ),
            (
                parser::SETTINGS_NO_RFC7540_PRIORITIES,
                settings.settings_no_rfc7540_priorities as u32,
            ),
        ];
        const ENTRY: usize = parser::SETTINGS_ENTRY_SIZE as usize;
        let mut body = [0; ENTRY * parser::SETTINGS_COUNT as usize];
        for (bytes, (identifier, value)) in body.chunks_exact_mut(ENTRY).zip(entries) {
            bytes[..2].copy_from_slice(&identifier.to_be_bytes());
            bytes[2..].copy_from_slice(&value.to_be_bytes());
        }
        put(buf, &body).map(|(buf, size)| {
            // The body we just emitted must be exactly the `payload_len` the
            // header advertised — SETTINGS_COUNT (8) entries × 6 bytes each.
            // A mismatch here would put a length on the wire that disagrees
            // with the bytes that follow it, desynchronizing the peer parser.
            debug_assert_eq!(old_size, parser::FRAME_HEADER_SIZE, "header is 9 bytes");
            debug_assert_eq!(
                size, payload_len as usize,
                "SETTINGS body length must match the advertised payload_len"
            );
            (buf, old_size + size)
        })
    })
}

/// Serialize a fixed-payload control frame: write the 9-byte FrameHeader, then
/// invoke `payload` to write the body, then return the combined byte count.
///
/// The caller is responsible for ensuring `header.payload_len` matches
/// the bytes that `payload` will emit.
fn gen_control_frame<F>(
    buf: &mut [u8],
    header: FrameHeader,
    payload: F,
) -> Result<(&mut [u8], usize), GenError>
where
    F: FnOnce(&mut [u8]) -> Result<(&mut [u8], usize), GenError>,
{
    let declared_payload_len = header.payload_len as usize;
    gen_frame_header(buf, &header).and_then(|(buf, old_size)| {
        // The header is the fixed 9-byte envelope; the body the closure writes
        // must be exactly the `payload_len` that header advertised. This is the
        // load-bearing serializer invariant: the length field on the wire and
        // the bytes that follow it must agree, or the peer desyncs.
        debug_assert_eq!(
            old_size,
            parser::FRAME_HEADER_SIZE,
            "control frame header is always 9 bytes"
        );
        payload(buf).map(|(buf, size)| {
            debug_assert_eq!(
                size, declared_payload_len,
                "emitted control-frame body must match the header's payload_len"
            );
            (buf, old_size + size)
        })
    })
}

pub fn gen_rst_stream(
    buf: &mut [u8],
    stream_id: u32,
    error_code: H2Error,
) -> Result<(&mut [u8], usize), GenError> {
    gen_control_frame(
        buf,
        FrameHeader {
            payload_len: parser::RST_STREAM_PAYLOAD_SIZE,
            frame_type: FrameType::RstStream,
            flags: 0,
            stream_id,
        },
        |buf| put(buf, &(error_code as u32).to_be_bytes()),
    )
}

/// Serialize a WINDOW_UPDATE frame (RFC 9113 §6.9).
/// Payload is 4 bytes: 1 reserved bit + 31-bit window size increment.
pub fn gen_window_update(
    buf: &mut [u8],
    stream_id: u32,
    increment: u32,
) -> Result<(&mut [u8], usize), GenError> {
    gen_control_frame(
        buf,
        FrameHeader {
            payload_len: parser::WINDOW_UPDATE_PAYLOAD_SIZE,
            frame_type: FrameType::WindowUpdate,
            flags: 0,
            stream_id,
        },
        |buf| put(buf, &(increment & parser::STREAM_ID_MASK).to_be_bytes()),
    )
}

pub fn gen_goaway(
    buf: &mut [u8],
    last_stream_id: u32,
    error_code: H2Error,
) -> Result<(&mut [u8], usize), GenError> {
    gen_control_frame(
        buf,
        FrameHeader {
            payload_len: parser::GOAWAY_PAYLOAD_SIZE,
            frame_type: FrameType::GoAway,
            flags: 0,
            stream_id: 0,
        },
        |buf| {
            let mut body = [0; parser::GOAWAY_PAYLOAD_SIZE as usize];
            // RFC 9113 §6.8: Last-Stream-ID is a 31-bit field; mask the
            // reserved R-bit defensively to mirror the frame-header masking
            // in `gen_frame_header`.
            body[..4].copy_from_slice(&(last_stream_id & parser::STREAM_ID_MASK).to_be_bytes());
            body[4..].copy_from_slice(&(error_code as u32).to_be_bytes());
            put(buf, &body)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h2::parser;

    /// Helper: serialize a FrameHeader into a fresh 9-byte buffer and return the bytes written.
    fn serialize_header(header: &parser::FrameHeader) -> ([u8; 9], usize) {
        let mut buf = [0u8; 9];
        let (_, sz) = gen_frame_header(&mut buf[..], header).expect("serialization should succeed");
        (buf, sz)
    }

    /// Helper: parse a FrameHeader from a byte slice.
    fn parse_header(buf: &[u8]) -> parser::FrameHeader {
        let (remaining, header) =
            parser::frame_header(buf, 16_777_215).expect("parsing should succeed");
        assert!(remaining.is_empty(), "all bytes should be consumed");
        header
    }

    #[test]
    fn roundtrip_data_frame_header() {
        let original = parser::FrameHeader {
            payload_len: 100,
            frame_type: parser::FrameType::Data,
            flags: 0x1, // END_STREAM
            stream_id: 1,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9, "frame header is always 9 bytes");

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_headers_frame_header() {
        let original = parser::FrameHeader {
            payload_len: 256,
            frame_type: parser::FrameType::Headers,
            flags: 0x25, // END_STREAM | END_HEADERS | PRIORITY
            stream_id: 3,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_settings_frame_header() {
        let original = parser::FrameHeader {
            payload_len: 36,
            frame_type: parser::FrameType::Settings,
            flags: 0x0,
            stream_id: 0,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_settings_ack_header() {
        let original = parser::FrameHeader {
            payload_len: 0,
            frame_type: parser::FrameType::Settings,
            flags: 0x1, // ACK
            stream_id: 0,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_rst_stream_header() {
        let original = parser::FrameHeader {
            payload_len: 4,
            frame_type: parser::FrameType::RstStream,
            flags: 0x0,
            stream_id: 7,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_window_update_header() {
        let original = parser::FrameHeader {
            payload_len: 4,
            frame_type: parser::FrameType::WindowUpdate,
            flags: 0x0,
            stream_id: 0,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_window_update_stream_level() {
        let original = parser::FrameHeader {
            payload_len: 4,
            frame_type: parser::FrameType::WindowUpdate,
            flags: 0x0,
            stream_id: 5,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_ping_header() {
        let original = parser::FrameHeader {
            payload_len: 8,
            frame_type: parser::FrameType::Ping,
            flags: 0x1, // ACK
            stream_id: 0,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_goaway_header() {
        let original = parser::FrameHeader {
            payload_len: 8,
            frame_type: parser::FrameType::GoAway,
            flags: 0x0,
            stream_id: 0,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_continuation_header() {
        let original = parser::FrameHeader {
            payload_len: 128,
            frame_type: parser::FrameType::Continuation,
            flags: 0x4, // END_HEADERS
            stream_id: 9,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_all_frame_types() {
        let frame_types = [
            (parser::FrameType::Data, 0u8),
            (parser::FrameType::Headers, 1),
            (parser::FrameType::Priority, 2),
            (parser::FrameType::RstStream, 3),
            (parser::FrameType::Settings, 4),
            (parser::FrameType::PushPromise, 5),
            (parser::FrameType::Ping, 6),
            (parser::FrameType::GoAway, 7),
            (parser::FrameType::WindowUpdate, 8),
            (parser::FrameType::Continuation, 9),
        ];

        for (ft, expected_byte) in &frame_types {
            assert_eq!(
                serialize_frame_type(ft),
                *expected_byte,
                "serialize_frame_type mismatch for {ft:?}"
            );

            // Use stream_id that is valid for the frame type
            let stream_id = match ft {
                parser::FrameType::Settings
                | parser::FrameType::Ping
                | parser::FrameType::GoAway => 0,
                _ => 1,
            };

            let header = parser::FrameHeader {
                payload_len: 0,
                frame_type: ft.to_owned(),
                flags: 0,
                stream_id,
            };

            let (buf, sz) = serialize_header(&header);
            assert_eq!(sz, 9);

            let parsed = parse_header(&buf);
            assert_eq!(parsed.frame_type, *ft, "round-trip failed for {ft:?}");
        }
    }

    #[test]
    fn roundtrip_large_payload_len() {
        // payload_len is a u24 (max 16_777_215)
        // Use a large value that is still within u24 but also within the max_frame_size
        // we pass to parse_header (16_777_215).
        let original = parser::FrameHeader {
            payload_len: 16_777_215,
            frame_type: parser::FrameType::Data,
            flags: 0x0,
            stream_id: 1,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_zero_payload_len() {
        let original = parser::FrameHeader {
            payload_len: 0,
            frame_type: parser::FrameType::Data,
            flags: 0x0,
            stream_id: 1,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_max_stream_id() {
        let original = parser::FrameHeader {
            payload_len: 4,
            frame_type: parser::FrameType::WindowUpdate,
            flags: 0x0,
            stream_id: 0x7FFF_FFFF,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn roundtrip_all_flags_set() {
        let original = parser::FrameHeader {
            payload_len: 50,
            frame_type: parser::FrameType::Headers,
            flags: 0xFF,
            stream_id: 1,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);

        let parsed = parse_header(&buf);
        assert_eq!(parsed, original);
    }

    #[test]
    fn buffer_too_small_for_frame_header() {
        let header = parser::FrameHeader {
            payload_len: 10,
            frame_type: parser::FrameType::Data,
            flags: 0,
            stream_id: 1,
        };

        let mut buf = [0u8; 8]; // 8 bytes, need 9
        let result = gen_frame_header(&mut buf[..], &header);
        assert!(result.is_err(), "should fail with buffer too small");
    }

    /// Nothing is written of a part that does not fit, and the error says how
    /// many bytes are missing.
    #[test]
    fn a_frame_without_room_says_how_much_is_missing() {
        let mut buf = [0xff; 5];
        let error = gen_rst_stream(&mut buf, 1, H2Error::Cancel).unwrap_err();
        assert_eq!(error, GenError::BufferTooSmall(4));
        assert_eq!(buf, [0xff; 5]);
    }

    #[test]
    fn serialized_bytes_match_expected_layout() {
        // Verify the exact byte layout matches RFC 7540 section 4.1
        let header = parser::FrameHeader {
            payload_len: 0x000102,                   // 258
            frame_type: parser::FrameType::Settings, // type = 4
            flags: 0xAB,
            stream_id: 0x0304_0506,
        };

        let (buf, _) = serialize_header(&header);
        // Length: 3 bytes big-endian
        assert_eq!(buf[0], 0x00);
        assert_eq!(buf[1], 0x01);
        assert_eq!(buf[2], 0x02);
        // Type: 1 byte
        assert_eq!(buf[3], 0x04); // Settings
                                  // Flags: 1 byte
        assert_eq!(buf[4], 0xAB);
        // Stream ID: 4 bytes big-endian
        assert_eq!(buf[5], 0x03);
        assert_eq!(buf[6], 0x04);
        assert_eq!(buf[7], 0x05);
        assert_eq!(buf[8], 0x06);
    }

    #[test]
    fn gen_frame_header_masks_reserved_bit() {
        // Simulate a rogue caller passing a stream ID with the reserved
        // R-bit set. It must not leak onto the wire.
        let original = parser::FrameHeader {
            payload_len: 0,
            frame_type: parser::FrameType::Ping,
            flags: 0,
            stream_id: 0xFFFF_FFFF,
        };

        let (buf, sz) = serialize_header(&original);
        assert_eq!(sz, 9);
        // R-bit MUST be zero — top byte's high bit is 0.
        assert_eq!(buf[5] & 0x80, 0);
        // Remaining 31 bits preserved.
        let stream_id = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]);
        assert_eq!(stream_id, 0x7FFF_FFFF);
    }

    #[test]
    fn gen_goaway_masks_reserved_bit_in_last_stream_id() {
        let mut buf = [0u8; 17]; // 9-byte header + 8-byte payload
        let (_, sz) = gen_goaway(&mut buf[..], 0xFFFF_FFFF, H2Error::ProtocolError)
            .expect("serialization should succeed");
        assert_eq!(sz, 17);
        // last_stream_id occupies bytes 9..13; high bit must be zero.
        assert_eq!(buf[9] & 0x80, 0);
        let last_stream_id = u32::from_be_bytes([buf[9], buf[10], buf[11], buf[12]]);
        assert_eq!(last_stream_id, 0x7FFF_FFFF);
    }

    /// What `generate` writes in a large enough buffer.
    fn written(
        generate: impl FnOnce(&mut [u8]) -> Result<(&mut [u8], usize), GenError>,
    ) -> Vec<u8> {
        let mut buf = [0xff; 64];
        let (rest, size) = generate(&mut buf).expect("the buffer is large enough");
        assert_eq!(
            rest.len(),
            64 - size,
            "the rest of the buffer is given back"
        );
        buf[..size].to_vec()
    }

    /// Every octet of the control frames, as RFC 9113 §6 lays them out. The reserved bit of a
    /// window increment and of a last stream is not written.
    #[test]
    fn control_frames_follow_the_layout_of_the_rfc() {
        assert_eq!(
            written(|buf| gen_ping_acknowledgement(buf, b"12345678")),
            [0, 0, 8, 6, 1, 0, 0, 0, 0, b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8']
        );
        assert_eq!(
            written(|buf| gen_rst_stream(buf, 5, H2Error::Cancel)),
            [0, 0, 4, 3, 0, 0, 0, 0, 5, 0, 0, 0, 8]
        );
        assert_eq!(
            written(|buf| gen_window_update(buf, 5, 0x8001_0203)),
            [0, 0, 4, 8, 0, 0, 0, 0, 5, 0, 1, 2, 3]
        );
        assert_eq!(
            written(|buf| gen_goaway(buf, 0x8000_0007, H2Error::EnhanceYourCalm)),
            [0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 11]
        );
    }

    /// Each setting goes out under its own identifier (RFC 9113 §6.5.2, RFC 8441 §3, RFC 9218 §2.1).
    #[test]
    fn a_settings_frame_names_each_setting() {
        let settings = H2Settings {
            settings_header_table_size: 0x01_02_03_04,
            settings_enable_push: false,
            settings_max_concurrent_streams: 300,
            settings_initial_window_size: 400_000,
            settings_max_frame_size: 500_000,
            settings_max_header_list_size: 600_000,
            settings_enable_connect_protocol: true,
            settings_no_rfc7540_priorities: true,
        };
        let entries: [(u16, u32); 8] = [
            (1, 0x01_02_03_04),
            (2, 0),
            (3, 300),
            (4, 400_000),
            (5, 500_000),
            (6, 600_000),
            (8, 1),
            (9, 1),
        ];
        let mut expected = vec![0, 0, 48, 4, 0, 0, 0, 0, 0];
        for (identifier, value) in entries {
            expected.extend_from_slice(&identifier.to_be_bytes());
            expected.extend_from_slice(&value.to_be_bytes());
        }
        let mut buf = [0xff; 57];
        let (rest, size) = gen_settings(&mut buf, &settings).expect("the buffer is large enough");
        assert_eq!((rest.len(), size), (0, 57));
        assert_eq!(buf[..], expected);
    }
}
