//! The H2 frame parser of `kawa` ([`kawa::h2::parser`]), with Sōzu's logs.
//!
//! `kawa` decodes and refuses frames without a word. What an operator reads
//! about them under the `MUX-PARSER` tag is written here.

use nom::{Err, IResult};
use sozu_command::logging::ansi_palette;

pub use kawa::h2::parser::*;

/// Module-level prefix for nom-based H2 frame parser diagnostics. The parser
/// has no session in scope, so a single `MUX-PARSER` label is used, colored
/// bold bright-white (uniform across every protocol) when the logger supports
/// ANSI.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}MUX-PARSER{reset}\t >>>", open = open, reset = reset)
    }};
}

/// [`kawa::h2::parser::frame_header`], which logs the type of every frame of
/// an acceptable length, and the stream identifier its type refuses.
///
/// A connection (`crates/proto/src/protocol/mux/h2.rs`) passes the
/// `settings_max_frame_size` of its own `local_settings`, never the RFC
/// default: that one is only right until the connection has announced its
/// own. The h2c health probe (`try_parse_h2c_status`,
/// `crates/proto/src/health_check.rs`) announces no limit and passes the
/// largest length a frame can have.
pub fn frame_header(
    input: &[u8],
    max_frame_size: u32,
) -> IResult<&[u8], FrameHeader, ParserError<'_>> {
    let parsed = kawa::h2::parser::frame_header(input, max_frame_size);
    let refused = match &parsed {
        Ok(_) => false,
        Err(Err::Failure(error)) => error.kind == ParserErrorKind::H2(H2Error::ProtocolError),
        Err(_) => return parsed,
    };
    if let &[_, _, _, frame_type, _, a, b, c, d, ..] = input
        && (parsed.is_ok() || refused)
    {
        trace!("{} got frame type: {}", log_module_context!(), frame_type);
        if refused {
            let stream_id = u32::from_be_bytes([a, b, c, d]) & STREAM_ID_MASK;
            error!("{} invalid stream_id: {}", log_module_context!(), stream_id);
        }
    }
    parsed
}
