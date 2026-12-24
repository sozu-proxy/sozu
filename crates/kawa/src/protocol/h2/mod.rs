//! The wire format of HTTP/2 (RFC 9113) and HPACK (RFC 7541), with no I/O.
//!
//! [`parser`] and [`serializer`] read and write frames, [`hpack`] compresses
//! and decompresses field blocks, [`header_block`] puts back together a block
//! split over CONTINUATION frames, [`headers`] and [`body`] read a field block
//! and a DATA payload into a message, [`converter`] writes a message as frames,
//! and [`transmit`] lends the frames a message has queued to a vectored write.
//! They read their arguments and nothing else: no socket, no clock, no
//! configuration. What a frame means for a connection or a stream (states,
//! windows, limits, the choice between RST_STREAM and GOAWAY) is up to the
//! caller, and so is logging: a refused frame is an error, never a log line.

pub mod body;
pub mod converter;
pub mod header_block;
pub mod headers;
pub mod hpack;
pub mod parser;
pub mod serializer;
pub mod settings;
pub mod transmit;
