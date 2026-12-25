//! Writes a message as HTTP/2 frames: HEADERS, CONTINUATION, DATA, and
//! RST_STREAM for a message in error.
//!
//! [`H2BlockConverter`] is the [`BlockConverter`] to hand to
//! [`Kawa::prepare`]. It borrows the HPACK encoder of the connection for one
//! message, and [`H2ConverterPass`] keeps what crosses from one message to the
//! next: the scratch buffers and the size update owed to the peer (RFC 7541
//! §6.3). A body is never copied: its frames point into the storage of the
//! message.
//!
//! The caller chooses the message to send and gives its window. The converter
//! logs nothing and counts nothing: a [`ConverterEvent`] tells what it wrote,
//! refused or left behind.

use std::{cmp::min, collections::VecDeque};

use super::{
    hpack::Encoder,
    parser::{self, FrameHeader, FrameType, H2Error},
    serializer::{gen_frame_header, gen_rst_stream, GenError},
    settings::MAX_HEADER_LIST_SIZE,
};
use crate::{
    field::compare_no_case, AsBuffer, Block, BlockConverter, Chunk, Flags, Kawa, Kind, Pair,
    ParsingErrorKind, ParsingPhase, StatusLine, Store,
};

/// The largest payload the 24-bit length of a frame header can tell, which is
/// the largest `SETTINGS_MAX_FRAME_SIZE` too (RFC 9113 §4.1, §6.5.2).
const LARGEST_FRAME_SIZE: usize = (1 << 24) - 1;

/// Whether `name` is a field of the connection, which HTTP/2 has no use for
/// and must not carry (RFC 9113 §8.2.2).
pub fn is_connection_specific_header(name: &[u8]) -> bool {
    match name.first() {
        Some(b'c' | b'C') => compare_no_case(name, b"connection"),
        Some(b'p' | b'P') => compare_no_case(name, b"proxy-connection"),
        Some(b't' | b'T') => compare_no_case(name, b"transfer-encoding"),
        Some(b'u' | b'U') => compare_no_case(name, b"upgrade"),
        Some(b'k' | b'K') => compare_no_case(name, b"keep-alive"),
        _ => false,
    }
}

/// What a conversion did that its caller may count or log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConverterEvent {
    /// A DATA frame was queued.
    DataFrame,
    /// A HEADERS frame was queued.
    HeadersFrame,
    /// A CONTINUATION frame was queued: the field block is larger than a frame
    /// (RFC 9113 §6.10).
    ContinuationFrame,
    /// The window takes no more: `pending` bytes of body wait for it.
    WindowExhausted { window: i32, pending: usize },
    /// The field block reached `len` bytes, more than [`MAX_HEADER_LIST_SIZE`].
    /// It is dropped with the rest of the message, which is then in error. A
    /// response ends with RST_STREAM; the caller ends the stream of a request.
    FieldBlockTooLarge { len: usize },
    /// The message was cut inside a field block, whose fields are dropped.
    FieldBlockCutShort,
    /// `len` bytes of a field block were encoded, but not its end. They are
    /// dropped.
    FieldBlockUnfinished { len: usize },
    /// The start line of the message is neither a request nor a response.
    UnknownStatusLine,
    /// A field was skipped: HTTP/2 cannot carry its name (RFC 9113 §8.2).
    InvalidFieldName,
    /// A field was skipped: its value holds a control character (RFC 9113
    /// §8.2.1).
    InvalidFieldValue,
    /// A frame was not written. It cannot happen: its buffer has its size.
    FrameNotWritten(GenError),
}

/// The [`BlockConverter`] of HTTP/2, for one call of [`Kawa::prepare`].
/// [`H2ConverterPass::converter`] builds it.
pub struct H2BlockConverter<'a> {
    /// `SETTINGS_MAX_FRAME_SIZE` of the peer, see [`H2ConverterPass::new`].
    pub max_frame_size: usize,
    /// The bytes of body the peer takes on this stream now. Each DATA frame
    /// lowers it.
    pub window: i32,
    pub stream_id: u32,
    pub encoder: &'a mut Encoder,
    /// The field block being encoded, empty between two blocks.
    pub out: Vec<u8>,
    /// What this converter did. Reused across messages exactly as `out`,
    /// `lowercase_buf` and `cookie_buf` are: the pass moves its `Vec` in here
    /// and [`H2ConverterPass::reclaim`] takes the allocation back, so a message
    /// that emits costs no allocation after the first.
    pub events: Vec<ConverterEvent>,
    /// The `:scheme` of a request.
    pub scheme: &'static [u8],
    /// Reusable buffer for lowercasing header keys, avoiding per-header allocation.
    pub lowercase_buf: Vec<u8>,
    /// Reusable buffer for assembling cookie values, avoiding per-cookie allocation.
    pub cookie_buf: Vec<u8>,
    /// RFC 9218 §4 round-robin: when `true`, the converter emits at most one
    /// DATA frame per [`Kawa::prepare`], so that a caller serving several
    /// streams with the `incremental` hint and the same urgency can interleave
    /// their frames rather than draining one stream before the next.
    pub incremental_mode: bool,
    /// How many incremental streams of that urgency are ready, this one
    /// included. When `<= 1` there is no peer to interleave with, and the
    /// converter goes on after a DATA frame whatever `incremental_mode` says.
    pub incremental_peer_count: usize,
    /// Pending HPACK dynamic table-size update signal (RFC 7541 §4.2, §6.3).
    ///
    /// `Some(new_size)` when the peer's latest SETTINGS frame adjusted
    /// `SETTINGS_HEADER_TABLE_SIZE` and no field block has yet signalled the
    /// new capacity to its decoder. The first `Block::StatusLine` or
    /// `Block::Header` to be encoded takes it and writes it, and a block dropped
    /// after it was encoded sets it again. What a pass has left of it is
    /// [`H2ConverterPass::pending_table_size_update`].
    pub pending_table_size_update: Option<u32>,
    /// `true` once this converter has actually written a size update, and
    /// `false` again if the block that carried it was dropped.
    pub size_update_emitted: bool,
    /// `true` when a field block passed [`MAX_HEADER_LIST_SIZE`]
    /// mid-encoding. Set during `call()`,
    /// committed in `finalize()` which flips `kawa.parsing_phase`
    /// to `Error{Processing(InternalError)}`, queues the RST_STREAM of a
    /// response and drains
    /// any remaining `kawa.blocks` so we do not emit HEADERS/DATA frames
    /// after the RST. Defer-then-commit is required: `call()` borrows
    /// `kawa.storage.buffer()` for the whole body, which forecloses the
    /// `&mut kawa.parsing_phase` write that the abort needs.
    pub pending_oversized_abort: bool,
}

impl H2BlockConverter<'_> {
    /// RFC 7541 §4.2 / §6.3: emit a dynamic-table-size-update HPACK field at
    /// the start of the next header block whenever the peer adjusted
    /// `SETTINGS_HEADER_TABLE_SIZE`. Called before a status line or a field is
    /// encoded, never for a field that is left out: a block with an update and
    /// no field behind it is an error for some decoders, ours included
    /// (`DecoderError::SizeUpdateAtEnd`,
    /// `crates/kawa/src/protocol/h2/hpack/mod.rs`). Only fires once per block
    /// (guarded by `self.out.is_empty()`) and only when
    /// [`Self::pending_table_size_update`] is `Some(_)`.
    ///
    /// Encoding per RFC 7541 §5.1 + §6.3: prefix bits `001`, 5-bit prefix
    /// integer carrying the new maximum table size. When the peer lowered the
    /// size further in between (two SETTINGS before this block, e.g. 0 then
    /// 4096), the encoder first emits that smallest size (§4.2), so the peer's
    /// decoder evicts what our encoder evicted — see
    /// `Encoder::encode_size_updates_into`
    /// (`crates/kawa/src/protocol/h2/hpack/encoder.rs`).
    fn emit_pending_size_update_if_new_block(&mut self) {
        if !self.out.is_empty() {
            return;
        }
        if let Some(new_size) = self.pending_table_size_update.take() {
            let updates = self
                .encoder
                .encode_size_updates_into(new_size as usize, &mut self.out);
            debug_assert!(
                (1..=2).contains(&updates) && !self.out.is_empty(),
                "a pending signal opens the block with one or two size updates"
            );
            self.size_update_emitted = true;
        }
        debug_assert!(
            self.pending_table_size_update.is_none(),
            "an empty block consumes the pending signal"
        );
    }

    /// Guard the HPACK output buffer against [`MAX_HEADER_LIST_SIZE`] and
    /// flag the converter for an over-budget abort if the limit is
    /// reached.
    ///
    /// Returning `false` from a `BlockConverter::call` only breaks the
    /// `kawa.prepare` loop — by itself it does NOT signal any error to
    /// the peer, and a partial header block left in `self.out` would
    /// emit as a truncated HEADERS frame on the next flush, wedging the
    /// stream. To turn over-budget injection into a clean failure we
    /// (1) clear the partial block and (2) raise `pending_oversized_abort`,
    /// which `finalize` commits by flipping `kawa.parsing_phase`
    /// to `Error{Processing(InternalError)}` and draining any remaining
    /// blocks, after queuing the `RST_STREAM(InternalError)` of a response.
    ///
    /// Defer-then-commit is necessary because `call` already holds an
    /// immutable borrow of `kawa.storage.buffer()` for the duration of
    /// the body; `finalize` runs after that borrow is released.
    ///
    /// The cleared block was already encoded, so it goes through
    /// [`Self::discard_encoded_block`].
    fn check_header_capacity(&mut self) -> bool {
        if self.out.len() > MAX_HEADER_LIST_SIZE {
            self.events.push(ConverterEvent::FieldBlockTooLarge {
                len: self.out.len(),
            });
            self.discard_encoded_block();
            self.pending_oversized_abort = true;
            return false;
        }
        true
    }

    /// Drop the field block encoded so far in `self.out`, which will never
    /// reach the peer. Every path that throws encoded bytes away goes
    /// through here (sozu-proxy/sozu#1627).
    ///
    /// Those bytes were already encoded: their incremental-indexing
    /// insertions are in the connection's encoder table, and a size update
    /// they opened with was taken from the pending signal. The peer sees
    /// none of it, so the encoder's table is emptied and the next block opens
    /// with `0`, then the maximum size, which empties the peer's table too
    /// and re-signals whatever size update the dropped bytes carried
    /// (`Encoder::reset_table`, `crates/kawa/src/protocol/h2/hpack/encoder.rs`).
    /// No block encoded before this one may reach the wire after that next
    /// block: the caller sends what a message has queued before it prepares
    /// another one of the same connection.
    fn discard_encoded_block(&mut self) {
        if self.out.is_empty() {
            return;
        }
        self.out.clear();
        self.reset_encoder_table();
        debug_assert!(
            self.out.is_empty() && self.pending_table_size_update.is_some(),
            "the dropped block leaves nothing queued and re-arms the table reset"
        );
    }

    /// Empty the encoder's table and re-arm the signal that makes the next
    /// block open with `0`, then the maximum size — the second half of
    /// [`Self::discard_encoded_block`], for a block already moved out of
    /// `self.out`.
    fn reset_encoder_table(&mut self) {
        let max_size = self.encoder.reset_table();
        self.pending_table_size_update = Some(u32::try_from(max_size).unwrap_or(u32::MAX));
        // The prefix this converter wrote, if any, went with the block.
        self.size_update_emitted = false;
        debug_assert!(
            self.pending_table_size_update.is_some() && !self.size_update_emitted,
            "the next block owes the reset"
        );
    }

    /// A frame header failed to serialise after its block was encoded. It
    /// cannot: the buffer is exactly [`parser::FRAME_HEADER_SIZE`] bytes and
    /// every length is at most `max_frame_size` (< 2^24). If it ever does,
    /// the block does not reach the peer whole, so the encoder's table is
    /// reset like for any dropped block (sozu-proxy/sozu#1627).
    fn header_frame_failed(&mut self, error: GenError) {
        debug_assert!(
            false,
            "a 9-byte buffer always holds a frame header: {error:?}"
        );
        self.events.push(ConverterEvent::FrameNotWritten(error));
        self.reset_encoder_table();
    }
}

/// Whether the field block that starts at the front of `kawa.blocks` is
/// queued up to its closing `Flags { end_header }`.
///
/// kawa's H1 parser pushes one `Block::Header` per trailer line as it reads
/// it, and the closing flags only with the final CRLF, while
/// `ParsingPhase::Trailers` already counts as a main phase: a write pass can
/// reach a trailer block that is still arriving. A field block is only ever
/// encoded whole, because encoding it changes the connection's HPACK table
/// and a block cut in two cannot be sent (sozu-proxy/sozu#1627). The first
/// `Block::Flags` of the queue closes the block the fields belong to.
///
/// `None` while the block is still arriving (no flags queued yet), `Some(true)`
/// when its closing flags are queued, `Some(false)` when the next flags do not
/// close it: the block was cut short and can never be completed.
fn header_block_closing<T: AsBuffer>(kawa: &Kawa<T>) -> Option<bool> {
    kawa.blocks.iter().find_map(|block| match block {
        Block::Flags(flags) => Some(flags.end_header),
        _ => None,
    })
}

/// Take the `Content-Length` out of the field block at the front of `blocks`,
/// that of a 1xx or a 204 whose status line was just taken.
///
/// A server MUST NOT send the field in these (RFC 9110 §8.6), but some HTTP/1.1
/// backends do. Over HTTP/1.1 no client needs it to end the response, and it is
/// forwarded. Over HTTP/2 a client may refuse the whole response for it: nghttp2,
/// which curl reads HTTP/2 with, refuses any length in a 1xx, and any but 0 in a
/// 204.
fn drop_content_length(blocks: &mut VecDeque<Block>, buffer: &[u8]) {
    for block in blocks {
        match block {
            Block::Header(field)
                if !field.is_elided()
                    && compare_no_case(field.key.data(buffer), b"content-length") =>
            {
                field.elide();
            }
            // The head ends here.
            Block::Flags(_) => return,
            _ => {}
        }
    }
}

/// Everything an [`H2BlockConverter`] must carry from one message's
/// [`Kawa::prepare`] to the next message's, while a connection writes its
/// streams one after the other.
///
/// The converter borrows the HPACK encoder of the connection. Living for the
/// whole loop, it would hold that borrow for the whole loop, so it is built
/// for exactly ONE `prepare`, and this value holds what must cross from one
/// call to the next:
///
/// - the three reusable scratch buffers, **moved** (pointer, length,
///   capacity) and never copied, so scoping the converter costs no memcpy;
/// - the RFC 7541 §6.3 dynamic-table-size-update signal, which must be
///   emitted on the FIRST header block of the pass and on no other. Threading
///   it through [`Self::reclaim`] rather than by hand at each `prepare` site
///   is what keeps a second stream in the same pass from re-emitting the
///   prefix (or from losing it).
///
/// The encoder itself is not here: it stays with the connection, and each
/// [`Self::converter`] call re-borrows it for the length of one `prepare`.
/// That is what keeps the HPACK dynamic table continuous across the streams
/// of a pass.
pub struct H2ConverterPass {
    /// Peer `SETTINGS_MAX_FRAME_SIZE`, constant for the pass.
    max_frame_size: usize,
    /// `b"https"` or `b"http"`, constant for the pass.
    scheme: &'static [u8],
    out: Vec<u8>,
    lowercase_buf: Vec<u8>,
    cookie_buf: Vec<u8>,
    pending_table_size_update: Option<u32>,
    size_update_emitted: bool,
    /// The reusable event buffer [`Self::converter`] lends out and
    /// [`Self::reclaim`] takes back. Always empty between streams.
    events: Vec<ConverterEvent>,
}

impl H2ConverterPass {
    /// Start a write pass. The three buffers are scratch, which
    /// [`Self::into_buffers`] gives back to keep for the next pass.
    /// `pending_table_size_update` is what the previous pass left of it, or
    /// the size the peer's last SETTINGS frame announced.
    ///
    /// `max_frame_size` is the largest payload the peer takes. The caller
    /// checks that it is one a peer may announce, from 16384 to 16777215 (RFC
    /// 9113 §6.5.2): `settings_frame` (`crates/kawa/src/protocol/h2/parser.rs`)
    /// gives the settings as the peer sent them, and refusing a bad one is up
    /// to the connection. A size of 0 would cut a body into empty frames
    /// without end, so it is raised to 1, and a size over 16777215 is lowered
    /// to it, the most the header of a frame can tell.
    pub fn new(
        max_frame_size: usize,
        scheme: &'static [u8],
        mut out: Vec<u8>,
        lowercase_buf: Vec<u8>,
        cookie_buf: Vec<u8>,
        pending_table_size_update: Option<u32>,
    ) -> Self {
        out.clear();
        Self {
            max_frame_size: max_frame_size.clamp(1, LARGEST_FRAME_SIZE),
            scheme,
            out,
            lowercase_buf,
            cookie_buf,
            pending_table_size_update,
            size_update_emitted: false,
            events: Vec::new(),
        }
    }

    /// Build the converter for ONE `kawa.prepare` call, borrowing `encoder`
    /// and moving this pass's scratch into it. Pair every call with
    /// [`Self::reclaim`]: the pass is left holding empty buffers until then.
    pub fn converter<'a>(
        &mut self,
        encoder: &'a mut Encoder,
        stream_id: u32,
        window: i32,
        incremental_mode: bool,
        incremental_peer_count: usize,
    ) -> H2BlockConverter<'a> {
        H2BlockConverter {
            max_frame_size: self.max_frame_size,
            window,
            stream_id,
            encoder,
            out: std::mem::take(&mut self.out),
            events: std::mem::take(&mut self.events),
            scheme: self.scheme,
            lowercase_buf: std::mem::take(&mut self.lowercase_buf),
            cookie_buf: std::mem::take(&mut self.cookie_buf),
            incremental_mode,
            incremental_peer_count,
            pending_table_size_update: self.pending_table_size_update,
            size_update_emitted: false,
            // `finalize` resets this itself at the end of every `prepare`,
            // so a per-call `false` is what the shared converter also saw.
            pending_oversized_abort: false,
        }
    }

    /// Take the scratch and the RFC 7541 §6.3 signal back out of a converter
    /// built by [`Self::converter`], releasing its encoder borrow, append its
    /// events to `events`, and return the window the converter has left. The caller's
    /// `consumed = window - remaining` is the flow-control debit for the
    /// stream it just prepared.
    pub fn reclaim(
        &mut self,
        mut converter: H2BlockConverter<'_>,
        events: &mut Vec<ConverterEvent>,
    ) -> i32 {
        // Move the elements out, keep the allocation: `append` drains the
        // source and leaves its capacity, which the `mem::take` below then
        // returns to the pass for the next stream.
        events.append(&mut converter.events);
        self.events = std::mem::take(&mut converter.events);
        self.out = std::mem::take(&mut converter.out);
        self.lowercase_buf = std::mem::take(&mut converter.lowercase_buf);
        self.cookie_buf = std::mem::take(&mut converter.cookie_buf);
        // `emit_pending_size_update_if_new_block` `take()`s the signal the
        // moment it writes the prefix, so carrying the converter's value
        // back is what makes "first header block of the pass, and only
        // that one" hold across streams.
        self.pending_table_size_update = converter.pending_table_size_update;
        self.size_update_emitted |= converter.size_update_emitted;
        converter.window
    }

    /// The RFC 7541 §6.3 signal the pass has not written into a header block
    /// yet: the one it started with when no block carried it, `None` once
    /// one did, or the table reset a dropped block re-armed. The connection
    /// takes it back as its pending signal when the pass ends.
    pub fn pending_table_size_update(&self) -> Option<u32> {
        self.pending_table_size_update
    }

    /// `true` once some message of this pass actually wrote a size update. To
    /// know what the peer is still owed, read
    /// [`Self::pending_table_size_update`] instead, which also carries a reset
    /// re-armed after the size update was written.
    pub fn size_update_emitted(&self) -> bool {
        self.size_update_emitted
    }

    /// End the pass, handing the three reusable buffers back in
    /// `(out, lowercase, cookie)` order.
    pub fn into_buffers(self) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        (self.out, self.lowercase_buf, self.cookie_buf)
    }
}

impl<T: AsBuffer> BlockConverter<T> for H2BlockConverter<'_> {
    fn initialize(&mut self, kawa: &mut Kawa<T>) {
        // The code of the RST_STREAM travels as the text of the parsing error.
        match kawa.parsing_phase {
            ParsingPhase::Error {
                kind: ParsingErrorKind::Processing { message },
                ..
            } => {
                let error = message.parse::<H2Error>().unwrap_or(H2Error::InternalError);
                let mut frame =
                    [0; parser::FRAME_HEADER_SIZE + parser::RST_STREAM_PAYLOAD_SIZE as usize];
                if let Err(e) = gen_rst_stream(&mut frame, self.stream_id, error) {
                    self.events.push(ConverterEvent::FrameNotWritten(e));
                    return;
                }
                kawa.push_out(Store::from_slice(&frame));
            }
            ParsingPhase::Error { .. } => {
                let mut frame =
                    [0; parser::FRAME_HEADER_SIZE + parser::RST_STREAM_PAYLOAD_SIZE as usize];
                if let Err(e) = gen_rst_stream(&mut frame, self.stream_id, H2Error::InternalError) {
                    self.events.push(ConverterEvent::FrameNotWritten(e));
                    return;
                }
                kawa.push_out(Store::from_slice(&frame));
            }
            _ => {}
        }
    }
    fn call(&mut self, block: Block, kawa: &mut Kawa<T>) -> bool {
        // Once `kawa.parsing_phase` is `Error`, `initialize` has already
        // synthesised a RST_STREAM frame for this prepare cycle. Drop any
        // remaining blocks instead of trying to encode HEADERS/DATA frames
        // that would land on the wire after the RST and break the stream
        // post-condition.
        if matches!(kawa.parsing_phase, ParsingPhase::Error { .. }) {
            return false;
        }
        // A field block is encoded whole or not at all: when its closing
        // flags are not queued yet (H1 trailers still arriving), put its
        // first field back and wait for the rest (sozu-proxy/sozu#1627).
        // `self.out` is empty exactly when no field of the block was encoded.
        if self.out.is_empty()
            && matches!(block, Block::StatusLine | Block::Cookies | Block::Header(_))
        {
            match header_block_closing(kawa) {
                Some(true) => {}
                None => {
                    kawa.blocks.push_front(block);
                    debug_assert!(
                        self.out.is_empty() && !kawa.blocks.is_empty(),
                        "a deferred field block encodes nothing and stays queued"
                    );
                    return false;
                }
                // The flags that follow do not close the block: it was cut
                // short and never completes. Waiting for it would stall the
                // stream forever, so its fields are dropped unencoded — the
                // table is untouched — and the stream goes on to those flags.
                Some(false) => {
                    self.events.push(ConverterEvent::FieldBlockCutShort);
                    debug_assert!(self.out.is_empty(), "nothing of the block was encoded");
                    return true;
                }
            }
        }
        let buffer = kawa.storage.buffer();
        // RFC 7541 §6.3: when the peer reduced SETTINGS_HEADER_TABLE_SIZE
        // (or changed it in any direction), the very first header block we
        // emit afterwards MUST begin with a dynamic-table-size-update
        // signal. `emit_pending_size_update_if_new_block` no-ops on every
        // block past the first of a header group (guard: `self.out.is_empty`).
        // A field asks for it below, once it is known to be written: a trailer
        // section of which no field is left has no block to carry the signal.
        if matches!(block, Block::StatusLine) {
            self.emit_pending_size_update_if_new_block();
        }
        match block {
            Block::StatusLine => match kawa.detached.status_line.pop() {
                StatusLine::Request {
                    method,
                    authority,
                    path,
                    ..
                } => {
                    self.encoder
                        .encode_header_into((b":method", method.data(buffer)), &mut self.out);
                    if !self.check_header_capacity() {
                        return false;
                    }
                    // An HTTP/1.1 request without `Host` has none, and gives
                    // none (RFC 9113 §8.3.1).
                    if let Some(authority) = authority.data_opt(buffer) {
                        self.encoder
                            .encode_header_into((b":authority", authority), &mut self.out);
                        if !self.check_header_capacity() {
                            return false;
                        }
                    }
                    self.encoder
                        .encode_header_into((b":path", path.data(buffer)), &mut self.out);
                    if !self.check_header_capacity() {
                        return false;
                    }
                    self.encoder
                        .encode_header_into((b":scheme", self.scheme), &mut self.out);
                    if !self.check_header_capacity() {
                        return false;
                    }
                }
                StatusLine::Response { code, status, .. } => {
                    if matches!(code, 100..=199 | 204) {
                        drop_content_length(&mut kawa.blocks, buffer);
                    }
                    self.encoder
                        .encode_header_into((b":status", status.data(buffer)), &mut self.out);
                    if !self.check_header_capacity() {
                        return false;
                    }
                }
                StatusLine::Unknown => {
                    self.events.push(ConverterEvent::UnknownStatusLine);
                    // A size update may already open `self.out`: `finalize`
                    // drops it through `discard_encoded_block`.
                    return false;
                }
            },
            Block::Cookies => {
                if kawa.detached.jar.is_empty() {
                    return true;
                }
                for cookie in kawa
                    .detached
                    .jar
                    .drain(..)
                    .filter(|cookie| !cookie.is_elided())
                {
                    self.cookie_buf.clear();
                    self.cookie_buf.extend_from_slice(cookie.key.data(buffer));
                    self.cookie_buf.push(b'=');
                    self.cookie_buf.extend_from_slice(cookie.val.data(buffer));
                    self.encoder
                        .encode_header_into((b"cookie", &self.cookie_buf), &mut self.out);
                    if !self.check_header_capacity() {
                        return false;
                    }
                }
            }
            Block::Header(Pair {
                key: Store::Empty, ..
            }) => {
                // elided header
            }
            Block::Header(Pair { key, val }) => {
                let val = val.data_opt(buffer).unwrap_or_default();
                {
                    let key = key.data(buffer);
                    let skip = match key.first() {
                        Some(b'c' | b'C' | b'p' | b'P' | b'u' | b'U' | b'k' | b'K') => {
                            is_connection_specific_header(key)
                        }
                        Some(b'h' | b'H') => {
                            compare_no_case(key, b"host") || compare_no_case(key, b"http2-settings")
                        }
                        Some(b't' | b'T') => {
                            is_connection_specific_header(key)
                                || compare_no_case(key, b"trailer")
                                || (compare_no_case(key, b"te")
                                    && !compare_no_case(val, b"trailers"))
                        }
                        _ => false,
                    };
                    if skip {
                        return true;
                    }
                }
                self.lowercase_buf.clear();
                self.lowercase_buf.extend_from_slice(key.data(buffer));
                self.lowercase_buf.make_ascii_lowercase();
                // RFC 9113 §8.2: reject header names with control chars or high bytes
                if self.lowercase_buf.iter().any(|&b| b <= 0x20 || b >= 0x7f) {
                    self.events.push(ConverterEvent::InvalidFieldName);
                    return true; // skip this header, continue with next
                }
                // RFC 9113 §8.2.1 / RFC 9110 §5.5: reject header values with
                // NUL, CR, LF, or other C0 controls. Without this, a compromised
                // backend can inject bytes that poison the HPACK dynamic table.
                if val
                    .iter()
                    .any(|&b| matches!(b, 0x00..=0x08 | 0x0A..=0x1F | 0x7F))
                {
                    self.events.push(ConverterEvent::InvalidFieldValue);
                    return true;
                }
                self.emit_pending_size_update_if_new_block();
                self.encoder
                    .encode_header_into((&self.lowercase_buf, val), &mut self.out);
                if !self.check_header_capacity() {
                    return false;
                }
            }
            Block::ChunkHeader(_) => {
                // this converter doesn't align H1 chunks on H2 data frames
            }
            Block::Chunk(Chunk { data }) => {
                let mut header = [0; parser::FRAME_HEADER_SIZE];
                let payload_len = data.len();
                let payload_fits_window =
                    i32::try_from(payload_len).is_ok_and(|pl| self.window >= pl);
                let (data, payload_len, can_continue) =
                    if payload_fits_window && self.max_frame_size >= payload_len {
                        // the window is wide enough to send the entire chunk
                        (data, payload_len as u32, true)
                    } else if self.window > 0 {
                        // we split the chunk to fit in the window
                        let payload_len = min(self.max_frame_size, self.window.max(0) as usize);
                        let (before, after) = data.split(payload_len);
                        if !after.is_empty() {
                            kawa.blocks.push_front(Block::Chunk(Chunk { data: after }));
                        }
                        (
                            before,
                            payload_len as u32,
                            self.max_frame_size < self.window.max(0) as usize,
                        )
                    } else {
                        // the window can't take any more bytes, return the chunk to the blocks
                        self.events.push(ConverterEvent::WindowExhausted {
                            window: self.window,
                            pending: data.len(),
                        });
                        kawa.blocks.push_front(Block::Chunk(Chunk { data }));
                        return false;
                    };
                self.window -= i32::try_from(payload_len).unwrap_or(i32::MAX);
                if let Err(e) = gen_frame_header(
                    &mut header,
                    &FrameHeader {
                        payload_len,
                        frame_type: FrameType::Data,
                        flags: 0,
                        stream_id: self.stream_id,
                    },
                ) {
                    self.events.push(ConverterEvent::FrameNotWritten(e));
                    return false;
                }
                kawa.push_out(Store::from_slice(&header));
                kawa.push_out(data);
                self.events.push(ConverterEvent::DataFrame);
                // kawa.push_delimiter();
                // RFC 9218 §4: incremental streams yield to the caller
                // after every DATA frame so same-urgency incremental peers
                // can interleave. Non-incremental streams drain sequentially
                // (current behaviour) by honouring `can_continue`.
                //
                // The yield only matters when there is at least one other
                // incremental peer in the same urgency bucket. With <= 1, it
                // would leave body behind with nobody to serve in between,
                // and a caller that waits for its socket to become writable
                // again could wait forever.
                //
                // If the next block is the closing `Block::Flags` with
                // `end_stream=true`, go on unconditionally: a yield would
                // leave the END_STREAM marker in `kawa.blocks` for the next
                // turn, a frame of 9 bytes most often.
                let next_closes_stream = matches!(
                    kawa.blocks.front(),
                    Some(Block::Flags(Flags {
                        end_stream: true,
                        ..
                    }))
                );
                let yield_after_data =
                    self.incremental_mode && self.incremental_peer_count > 1 && !next_closes_stream;
                return can_continue && !yield_after_data;
            }
            Block::Flags(Flags {
                end_header,
                end_stream,
                ..
            }) => {
                let sent_end_stream = if end_header {
                    let payload = std::mem::take(&mut self.out);
                    let mut header = [0; parser::FRAME_HEADER_SIZE];
                    if payload.is_empty() {
                        false
                    } else if payload.len() <= self.max_frame_size {
                        let mut flags = parser::FLAG_END_HEADERS;
                        if end_stream {
                            flags |= parser::FLAG_END_STREAM;
                        }
                        if let Err(e) = gen_frame_header(
                            &mut header,
                            &FrameHeader {
                                payload_len: payload.len() as u32,
                                frame_type: FrameType::Headers,
                                flags,
                                stream_id: self.stream_id,
                            },
                        ) {
                            self.header_frame_failed(e);
                            return false;
                        }
                        kawa.push_out(Store::from_slice(&header));
                        kawa.push_out(Store::from_vec(payload));
                        self.events.push(ConverterEvent::HeadersFrame);
                        true
                    } else {
                        let chunks = payload.chunks(self.max_frame_size);
                        let n_chunks = chunks.len();
                        for (i, chunk) in chunks.enumerate() {
                            let mut flags = 0u8;
                            if i == 0 && end_stream {
                                flags |= parser::FLAG_END_STREAM;
                            }
                            if i + 1 == n_chunks {
                                flags |= parser::FLAG_END_HEADERS;
                            }
                            if i == 0 {
                                if let Err(e) = gen_frame_header(
                                    &mut header,
                                    &FrameHeader {
                                        payload_len: chunk.len() as u32,
                                        frame_type: FrameType::Headers,
                                        flags,
                                        stream_id: self.stream_id,
                                    },
                                ) {
                                    self.header_frame_failed(e);
                                    return false;
                                }
                                self.events.push(ConverterEvent::HeadersFrame);
                            } else if let Err(e) = gen_frame_header(
                                &mut header,
                                &FrameHeader {
                                    payload_len: chunk.len() as u32,
                                    frame_type: FrameType::Continuation,
                                    flags,
                                    stream_id: self.stream_id,
                                },
                            ) {
                                self.header_frame_failed(e);
                                return false;
                            } else {
                                self.events.push(ConverterEvent::ContinuationFrame);
                            }
                            kawa.push_out(Store::from_slice(&header));
                            kawa.push_out(Store::from_slice(chunk));
                        }
                        true
                    }
                } else {
                    false
                };
                if end_stream && !sent_end_stream {
                    let mut header = [0; parser::FRAME_HEADER_SIZE];
                    if let Err(e) = gen_frame_header(
                        &mut header,
                        &FrameHeader {
                            payload_len: 0,
                            frame_type: FrameType::Data,
                            flags: parser::FLAG_END_STREAM,
                            stream_id: self.stream_id,
                        },
                    ) {
                        self.events.push(ConverterEvent::FrameNotWritten(e));
                        return false;
                    }
                    kawa.push_out(Store::from_slice(&header));
                    self.events.push(ConverterEvent::DataFrame);
                }
            }
        }
        true
    }
    fn finalize(&mut self, kawa: &mut Kawa<T>) {
        if self.pending_oversized_abort {
            self.pending_oversized_abort = false;
            // Push the RST_STREAM frame to `kawa.out` IN THIS PASS so the
            // very next transmit of this stream drains it onto the wire.
            //
            // Why we cannot rely on the next prepare cycle's `initialize`:
            // clearing `kawa.blocks` (required to suppress post-RST
            // HEADERS/DATA frames) makes `kawa.is_completed()` true at once,
            // and a caller retires a message that is in error and completed.
            // The stream would end with no RST on the wire, and its peer
            // would hang.
            //
            // Only for a response, whose stream the peer opened. That of a
            // request is opened by its HEADERS, which may be the block that is
            // dropped here: the peer has then never seen it, and a RST_STREAM
            // would be a connection error (RFC 9113 §5.1, §6.4). The caller
            // knows what left, and ends that stream itself.
            if kawa.kind == Kind::Response {
                let mut frame =
                    [0u8; parser::FRAME_HEADER_SIZE + parser::RST_STREAM_PAYLOAD_SIZE as usize];
                match gen_rst_stream(&mut frame, self.stream_id, H2Error::InternalError) {
                    Err(e) => self.events.push(ConverterEvent::FrameNotWritten(e)),
                    Ok(_) => kawa.push_out(Store::from_slice(&frame)),
                }
            }
            // Preserve the original parsing_phase marker (e.g. Headers vs
            // Body) instead of clobbering it to a synthetic value.
            let marker = kawa.parsing_phase.marker();
            kawa.parsing_phase = ParsingPhase::Error {
                marker,
                kind: ParsingErrorKind::Processing {
                    message: H2Error::InternalError.as_str(),
                },
            };
            // Drop any remaining blocks — the stream is dead. Without this
            // a follow-on prepare pass (e.g. on the back-pressure return
            // path) would still try to encode headers/data after our RST.
            kawa.blocks.clear();
            self.discard_encoded_block();
            return;
        }
        if !self.out.is_empty() {
            self.events.push(ConverterEvent::FieldBlockUnfinished {
                len: self.out.len(),
            });
            self.discard_encoded_block();
        }
        debug_assert!(self.out.is_empty(), "no encoded byte outlives its prepare");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        h1, h2::hpack::Decoder, Buffer, ChunkHeader, OutBlock, ParsingPhaseMarker, SliceBuffer,
        Version,
    };

    /// Create a fresh H2BlockConverter with default settings for testing.
    fn test_converter<'a>(encoder: &'a mut Encoder) -> H2BlockConverter<'a> {
        H2BlockConverter {
            events: Vec::new(),
            max_frame_size: 16384,
            window: 65535,
            stream_id: 1,
            encoder,
            out: Vec::new(),
            scheme: b"https",
            lowercase_buf: Vec::new(),
            cookie_buf: Vec::new(),
            // The RFC 9218 round-robin is the caller's; unit tests that
            // exercise single-stream conversions leave it off.
            incremental_mode: false,
            // Default 0 means "no other stream"; unit tests that do
            // not exercise the solo-bucket guard get the safe default.
            incremental_peer_count: 0,
            // RFC 7541 §6.3: no pending SETTINGS_HEADER_TABLE_SIZE change
            // in the default test converter. Tests that exercise the
            // dynamic-table-size-update path set this explicitly.
            pending_table_size_update: None,
            size_update_emitted: false,
            pending_oversized_abort: false,
        }
    }

    /// Queue the `Flags { end_header }` that closes a field block, as every
    /// producer does before a write pass may encode the block: the converter
    /// defers a block whose closing flags are not queued yet.
    fn queue_header_end<T: AsBuffer>(kawa: &mut Kawa<T>) {
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));
    }

    /// Create a Kawa response stream with a buffer for testing.
    fn make_kawa(buf: &mut [u8], kind: Kind) -> Kawa<SliceBuffer<'_>> {
        Kawa::new(kind, Buffer::new(SliceBuffer(buf)))
    }

    // ── Header filtering ─────────────────────────────────────────────────

    #[test]
    fn test_converter_filters_connection_header() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        // "connection: close" should be filtered (return true = continue, no output)
        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"connection"),
                val: Store::Static(b"close"),
            }),
            &mut kawa,
        );
        assert!(result);
        assert!(conv.out.is_empty(), "connection header should be filtered");
    }

    #[test]
    fn test_converter_filters_upgrade_header() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"upgrade"),
                val: Store::Static(b"h2c"),
            }),
            &mut kawa,
        );
        assert!(result);
        assert!(conv.out.is_empty(), "upgrade header should be filtered");
    }

    #[test]
    fn test_converter_filters_transfer_encoding_header() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"transfer-encoding"),
                val: Store::Static(b"chunked"),
            }),
            &mut kawa,
        );
        assert!(result);
        assert!(
            conv.out.is_empty(),
            "transfer-encoding header should be filtered"
        );
    }

    #[test]
    fn test_converter_filters_keep_alive_header() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"keep-alive"),
                val: Store::Static(b"timeout=5"),
            }),
            &mut kawa,
        );
        assert!(result);
        assert!(conv.out.is_empty(), "keep-alive header should be filtered");
    }

    #[test]
    fn test_converter_filters_host_header() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"host"),
                val: Store::Static(b"example.com"),
            }),
            &mut kawa,
        );
        assert!(result);
        assert!(conv.out.is_empty(), "host header should be filtered");
    }

    #[test]
    fn test_converter_filters_http2_settings_header() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"http2-settings"),
                val: Store::Static(b"some-settings"),
            }),
            &mut kawa,
        );
        assert!(result);
        assert!(
            conv.out.is_empty(),
            "http2-settings header should be filtered"
        );
    }

    #[test]
    fn test_converter_filters_te_non_trailers() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        // TE: gzip should be filtered
        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"te"),
                val: Store::Static(b"gzip"),
            }),
            &mut kawa,
        );
        assert!(result);
        assert!(
            conv.out.is_empty(),
            "te: gzip header should be filtered in H2"
        );
    }

    #[test]
    fn test_converter_keeps_te_trailers() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        // TE: trailers should be kept
        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"te"),
                val: Store::Static(b"trailers"),
            }),
            &mut kawa,
        );
        assert!(result);
        assert!(
            !conv.out.is_empty(),
            "te: trailers header should NOT be filtered"
        );
    }

    #[test]
    fn test_converter_filters_trailer_header() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"trailer"),
                val: Store::Static(b"grpc-status"),
            }),
            &mut kawa,
        );
        assert!(result);
        assert!(conv.out.is_empty(), "trailer header should be filtered");
    }

    #[test]
    fn test_converter_keeps_valid_header() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"content-type"),
                val: Store::Static(b"text/html"),
            }),
            &mut kawa,
        );
        assert!(result);
        assert!(!conv.out.is_empty(), "valid header should be HPACK encoded");
    }

    // ── Header lowercasing ───────────────────────────────────────────────

    #[test]
    fn test_converter_lowercases_header_name() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        // Write the key/val into the kawa buffer so Store::Slice works
        std::io::Write::write_all(&mut kawa.storage, b"Content-Type").unwrap();
        std::io::Write::write_all(&mut kawa.storage, b"text/html").unwrap();

        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"Content-Type"),
                val: Store::Static(b"text/html"),
            }),
            &mut kawa,
        );
        assert!(result);
        // The lowercase_buf should contain the lowercased name
        assert_eq!(&conv.lowercase_buf, b"content-type");
    }

    // ── HPACK dynamic-table-size-update (RFC 7541 §4.2 / §6.3) ────────────

    #[test]
    fn test_converter_emits_pending_size_update_on_first_header_block() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.pending_table_size_update = Some(256);

        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);
        kawa.detached.status_line = StatusLine::Response {
            version: Version::V20,
            code: 200,
            status: Store::Static(b"200"),
            reason: Store::Static(b"OK"),
        };

        let result = conv.call(Block::StatusLine, &mut kawa);
        assert!(result, "StatusLine encoding must succeed");
        assert!(
            conv.size_update_emitted,
            "emit flag must flip once the signal bytes are written"
        );
        assert!(
            conv.pending_table_size_update.is_none(),
            "pending value must be cleared after emission"
        );
        // First byte of out MUST be an HPACK dynamic-table-size-update
        // directive: prefix bits `001` (0x20..0x3F range). 256 > 30 so the
        // encoding uses the multi-byte form: `00111111` = 0x3F then a
        // varint-continued encoding of (256 - 31) = 225. 225 = 0xE1 in one
        // byte since 225 < 128 is false → 0xE1 has high bit set, encoded
        // as 0xE1 - 128 = 0x61 continuation then 0x01 final. Rather than
        // spell the exact bytes, assert only the prefix pattern.
        assert!(!conv.out.is_empty(), "out must contain the prefix bytes");
        assert_eq!(
            conv.out[0] & 0b1110_0000,
            0b0010_0000,
            "first byte must have HPACK size-update prefix `001xxxxx`, got {:#010b}",
            conv.out[0]
        );
    }

    #[test]
    fn test_converter_skips_size_update_when_no_pending() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        // pending_table_size_update is None by default.

        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);
        kawa.detached.status_line = StatusLine::Response {
            version: Version::V20,
            code: 200,
            status: Store::Static(b"200"),
            reason: Store::Static(b"OK"),
        };

        let result = conv.call(Block::StatusLine, &mut kawa);
        assert!(result);
        assert!(
            !conv.size_update_emitted,
            "emit flag must stay false when nothing was pending"
        );
        // Without a size-update, the first byte should be a literal/indexed
        // header directive (0x00..=0x1F, 0x40..=0x7F, or 0x80..=0xFF),
        // NEVER the 0b001xxxxx size-update pattern.
        assert!(
            !conv.out.is_empty(),
            "out must contain the :status encoding"
        );
        assert_ne!(
            conv.out[0] & 0b1110_0000,
            0b0010_0000,
            "first byte MUST NOT be a size-update directive when nothing pending"
        );
    }

    #[test]
    fn test_converter_emits_size_update_only_once_per_block() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.pending_table_size_update = Some(128);

        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);
        kawa.detached.status_line = StatusLine::Response {
            version: Version::V20,
            code: 200,
            status: Store::Static(b"200"),
            reason: Store::Static(b"OK"),
        };

        // First block: StatusLine — emits the size update.
        let r1 = conv.call(Block::StatusLine, &mut kawa);
        assert!(r1);
        let size_after_status_line = conv.out.len();
        assert!(conv.size_update_emitted);

        // Second block: a regular header in the SAME block — must NOT
        // re-emit the size-update (guard: `self.out.is_empty()` is now
        // false). The output buffer should grow by the header's encoded
        // length, not by the size-update length.
        let r2 = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"content-type"),
                val: Store::Static(b"text/plain"),
            }),
            &mut kawa,
        );
        assert!(r2);
        assert!(
            conv.out.len() > size_after_status_line,
            "second header must have been appended"
        );
        // `size_update_emitted` stays true (we fired once); pending stays
        // cleared.
        assert!(conv.size_update_emitted);
        assert!(conv.pending_table_size_update.is_none());
    }

    /// Trailers of which no field is left end the stream with an empty DATA
    /// frame, and the size update waits for a block that has one. A field block
    /// with nothing but the update in it is a COMPRESSION_ERROR for our own
    /// decoder: a Sōzu on the other end closed the connection.
    ///
    /// REVERT: in `H2BlockConverter::call`, call
    /// `emit_pending_size_update_if_new_block` for any `Block::Header(_)` again,
    /// before `match block`. `left: ([(1, 5, [32])], None)`.
    #[test]
    fn a_size_update_waits_for_a_field() {
        let mut encoder = Encoder::new();
        encoder.change_max_table_size(0);
        let mut conv = test_converter(&mut encoder);
        conv.pending_table_size_update = Some(0);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        let mut send = |trailers: Vec<Block>| {
            kawa.parsing_phase = ParsingPhase::Terminated;
            kawa.blocks.extend(trailers);
            kawa.push_block(Block::Flags(Flags {
                end_body: true,
                end_chunk: false,
                end_header: true,
                end_stream: true,
            }));
            kawa.prepare(&mut conv);
            let frames = take_out_frames(&mut kawa);
            (frames, conv.pending_table_size_update)
        };
        let elided = Block::Header(Pair {
            key: Store::Empty,
            val: Store::Static(b"1"),
        });
        let left_out = vec![
            elided,
            header(b"te", b"gzip"),
            header(b"x a", b"1"),
            header(b"x-a", b"\0"),
        ];
        let end = (0, parser::FLAG_END_STREAM, Vec::new());
        assert_eq!(send(left_out), (vec![end], Some(0)));

        let (frames, pending) = send(vec![header(b"te", b"gzip"), header(b"x-a", b"1")]);
        assert_eq!(pending, None);
        let [(1, 5, block)] = &frames[..] else {
            panic!("one HEADERS frame that ends the stream: {frames:?}");
        };
        let mut fields = Vec::new();
        let read = Decoder::new().decode_with_cb(block, |name, value| {
            fields.push((name.into_owned(), value.into_owned()));
        });
        assert_eq!(read, Ok(()));
        assert_eq!(fields, [(b"x-a".to_vec(), b"1".to_vec())]);
    }

    // ── Elided headers ──────────────────────────────────────────────────

    #[test]
    fn test_converter_skips_elided_header() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        let result = conv.call(
            Block::Header(Pair {
                key: Store::Empty,
                val: Store::Static(b"some-value"),
            }),
            &mut kawa,
        );
        assert!(result);
        assert!(
            conv.out.is_empty(),
            "elided header should produce no output"
        );
    }

    // ── Invalid header name characters ──────────────────────────────────

    #[test]
    fn test_converter_skips_header_with_control_chars() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        // Header name with a null byte (control char <= 0x20)
        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"bad\x00header"),
                val: Store::Static(b"value"),
            }),
            &mut kawa,
        );
        assert!(result, "should return true (skip and continue)");
        assert!(
            conv.out.is_empty(),
            "header with control chars should be skipped"
        );
    }

    #[test]
    fn test_converter_skips_header_with_high_bytes() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        // Header name with byte >= 0x7f
        let result = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"bad\x80header"),
                val: Store::Static(b"value"),
            }),
            &mut kawa,
        );
        assert!(result, "should return true (skip and continue)");
        assert!(
            conv.out.is_empty(),
            "header with high bytes should be skipped"
        );
    }

    // ── Flow control during DATA emission ────────────────────────────────

    #[test]
    fn test_converter_data_within_window() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.window = 1000;
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        let data = Store::Static(b"hello world");
        let result = conv.call(Block::Chunk(Chunk { data }), &mut kawa);
        assert!(result, "data within window should succeed");
        // Window should be decremented by data length
        assert_eq!(conv.window, 1000 - 11); // "hello world" = 11 bytes
                                            // kawa.out should contain a DATA frame header + data
        assert!(!kawa.out.is_empty());
    }

    #[test]
    fn test_converter_data_stalls_on_zero_window() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.window = 0;
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        let data = Store::Static(b"hello");
        let result = conv.call(Block::Chunk(Chunk { data }), &mut kawa);
        assert!(!result, "should stall when window is zero");
        // Data should be pushed back to blocks
        assert!(!kawa.blocks.is_empty());
    }

    #[test]
    fn test_converter_data_stalls_on_negative_window() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.window = -100;
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        let data = Store::Static(b"hello");
        let result = conv.call(Block::Chunk(Chunk { data }), &mut kawa);
        assert!(!result, "should stall when window is negative");
        assert!(!kawa.blocks.is_empty());
    }

    #[test]
    fn test_converter_data_splits_for_small_window() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.window = 3; // smaller than data
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        let data = Store::Static(b"hello world");
        let _sent = conv.call(Block::Chunk(Chunk { data }), &mut kawa);
        // Should have sent 3 bytes (or returned false) with remainder in blocks
        assert!(conv.window <= 0);
        // The remaining bytes should be pushed back to kawa.blocks
        assert!(!kawa.blocks.is_empty());
    }

    /// A stall is a pass that finds the window empty. A frame that takes the last octets of the
    /// window ends the pass without one, also when no larger frame was allowed.
    #[test]
    fn a_frame_that_takes_the_whole_window_is_no_stall() {
        for max_frame_size in [16_384, 5] {
            let mut encoder = Encoder::new();
            let mut conv = test_converter(&mut encoder);
            (conv.max_frame_size, conv.window) = (max_frame_size, 5);
            let mut buf = vec![0u8; 4096];
            let mut kawa = make_kawa(&mut buf, Kind::Response);

            let data = Store::Static(b"hello world");
            assert!(!conv.call(Block::Chunk(Chunk { data }), &mut kawa));
            assert_eq!(conv.window, 0);
            assert_eq!(conv.events, [ConverterEvent::DataFrame]);
        }
    }

    /// The buffers that a stream grew serve the next stream of the pass, and then the next pass.
    #[test]
    fn a_pass_gives_back_the_buffers_it_grew() {
        let mut encoder = Encoder::new();
        let mut pass =
            H2ConverterPass::new(16_384, b"https", Vec::new(), Vec::new(), Vec::new(), None);
        let mut converter = pass.converter(&mut encoder, 1, 65_535, false, 0);
        converter.out.reserve(1_000);
        converter.lowercase_buf.reserve(2_000);
        converter.cookie_buf.reserve(3_000);
        pass.reclaim(converter, &mut Vec::new());

        let converter = pass.converter(&mut encoder, 3, 65_535, false, 0);
        assert!(converter.out.capacity() >= 1_000);
        assert!(converter.lowercase_buf.capacity() >= 2_000);
        assert!(converter.cookie_buf.capacity() >= 3_000);
        pass.reclaim(converter, &mut Vec::new());

        let (out, lowercase_buf, cookie_buf) = pass.into_buffers();
        assert!(out.capacity() >= 1_000);
        assert!(lowercase_buf.capacity() >= 2_000);
        assert!(cookie_buf.capacity() >= 3_000);
    }

    // ── A body held back by the window, across a buffer shift ───────────

    /// A body that spells its own offsets: bytes `4k` to `4k + 3` are `k`,
    /// big-endian. A run read from the wrong place differs from what belongs
    /// there and tells where it was read from.
    fn self_describing_body(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| ((i / 4) as u32).to_be_bytes()[i % 4])
            .collect()
    }

    /// Copy as much of `message[*fed..]` as `limit` and the buffer allow into
    /// `kawa`, and parse it as a backend response.
    fn feed_response(
        kawa: &mut Kawa<SliceBuffer<'_>>,
        message: &[u8],
        fed: &mut usize,
        limit: usize,
    ) {
        let size = limit
            .min(message.len() - *fed)
            .min(kawa.storage.available_space());
        kawa.storage.space()[..size].copy_from_slice(&message[*fed..*fed + size]);
        kawa.storage.fill(size);
        *fed += size;
        h1::parse(kawa, &mut h1::NoCallbacks);
        assert!(!kawa.is_error(), "the response parses");
    }

    /// One `prepare` of `kawa` through a converter that may write `window`
    /// bytes of body, built and reclaimed as a connection does it for every
    /// stream it serves.
    fn prepare_with_window(
        kawa: &mut Kawa<SliceBuffer<'_>>,
        pass: &mut H2ConverterPass,
        encoder: &mut Encoder,
        window: i32,
    ) {
        let mut converter = pass.converter(encoder, 1, window, false, 0);
        kawa.prepare(&mut converter);
        pass.reclaim(converter, &mut Vec::new());
    }

    /// Hand the socket the stream's queued output through the write path's
    /// own pair, `gather` then `confirm` (`crates/kawa/src/protocol/h2/transmit.rs`),
    /// with a socket that accepts at most `limit` bytes. Returns what it took.
    fn write_at_most(kawa: &mut Kawa<SliceBuffer<'_>>, limit: usize) -> Vec<u8> {
        let mut io_slices: Vec<std::io::IoSlice<'static>> = Vec::new();
        // SAFETY: the descriptors are read here, and `confirm` clears them
        // before it consumes; nothing touches `kawa` in between.
        let offered = unsafe { crate::h2::transmit::gather(kawa, &mut io_slices) };
        let accepted = offered.min(limit);
        let mut taken = Vec::with_capacity(accepted);
        for slice in &io_slices {
            if taken.len() == accepted {
                break;
            }
            let size = (accepted - taken.len()).min(slice.len());
            taken.extend_from_slice(&slice[..size]);
        }
        crate::h2::transmit::confirm(kawa, &mut io_slices, accepted);
        taken
    }

    /// The DATA payloads of `wire`, in order, and whether a DATA frame
    /// carried END_STREAM.
    fn data_payloads(wire: &[u8]) -> (Vec<u8>, bool) {
        let mut body = Vec::new();
        let mut end_stream = false;
        let mut rest = wire;
        while !rest.is_empty() {
            assert!(
                rest.len() >= parser::FRAME_HEADER_SIZE,
                "the output ends inside a frame header"
            );
            let len =
                (usize::from(rest[0]) << 16) | (usize::from(rest[1]) << 8) | usize::from(rest[2]);
            let (kind, flags) = (rest[3], rest[4]);
            let frame_end = parser::FRAME_HEADER_SIZE + len;
            assert!(rest.len() >= frame_end, "the output ends inside a frame");
            if kind == 0 {
                body.extend_from_slice(&rest[parser::FRAME_HEADER_SIZE..frame_end]);
                end_stream |= flags & parser::FLAG_END_STREAM != 0;
            }
            rest = &rest[frame_end..];
        }
        (body, end_stream)
    }

    /// A backend response relayed to an HTTP/2 client whose flow-control
    /// window closes in the middle of the body. The converter writes what
    /// the window allows and leaves the rest of the chunk in `kawa.blocks`;
    /// the socket then takes most of what was written, which releases more
    /// than half of the buffer, and `Kawa::consume` shifts it. The chunk the
    /// window held back must still read the bytes it was parsed from once
    /// the window reopens.
    ///
    /// kawa 0.7.3 (CleverCloud/kawa#30, #32) rebases the blocks a converter
    /// left, not only `kawa.out`. Before it, the held-back chunk pointed as
    /// many bytes too far as the buffer had moved: the client received a
    /// body of the right length in which a run of bytes had been replaced by
    /// later bytes of the same response.
    ///
    /// TO SEE THIS RED: build against kawa 0.7.2 from crates.io (`kawa = {
    /// version = "=0.7.2", default-features = false }` in the root
    /// `Cargo.toml`, in place of the path dependency). The body then differs from offset 9 000 on.
    #[test]
    fn a_body_held_back_by_the_window_follows_a_buffer_shift() {
        const BODY: usize = 30_000;
        const WINDOW: usize = 9_000;
        const UNSENT: usize = 500;
        let expected = self_describing_body(BODY);
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {BODY}\r\n\r\n");
        let mut message = head.as_bytes().to_vec();
        message.extend_from_slice(&expected);

        // The smallest buffer an HTTP/2 listener accepts.
        let mut backing = vec![0u8; 16_393];
        let mut kawa = make_kawa(&mut backing, Kind::Response);
        let mut encoder = Encoder::new();
        let mut pass =
            H2ConverterPass::new(16_384, b"https", Vec::new(), Vec::new(), Vec::new(), None);
        let mut fed = 0;
        feed_response(&mut kawa, &message, &mut fed, head.len() + 12_000);

        // The window takes the head and 9 000 bytes of body; the other
        // 3 000 bytes of the chunk go back to the blocks.
        prepare_with_window(&mut kawa, &mut pass, &mut encoder, WINDOW as i32);
        assert!(
            matches!(kawa.blocks.front(), Some(Block::Chunk(Chunk { data })) if data.len() == 3_000),
            "the window holds the rest of the chunk back"
        );

        // The socket takes all but the last 500 bytes of what was written:
        // past half the buffer, so it shifts under the held-back chunk.
        let offered: usize = kawa
            .out
            .iter()
            .map(|block| match block {
                OutBlock::Store(store) => store.len(),
                OutBlock::Delimiter => 0,
            })
            .sum();
        let end_before = kawa.storage.end;
        let mut wire = write_at_most(&mut kawa, offered - UNSENT);
        assert_eq!(
            end_before - kawa.storage.end,
            head.len() + WINDOW - UNSENT,
            "the buffer shifted by what the socket took of it"
        );
        wire.extend_from_slice(&write_at_most(&mut kawa, usize::MAX));

        // More of the response arrives, in the room the shift made, and the
        // window reopens.
        let mut rounds = 0;
        while fed < message.len() || !kawa.is_terminated() || !kawa.is_completed() {
            rounds += 1;
            assert!(rounds < 100, "the response makes no progress");
            feed_response(&mut kawa, &message, &mut fed, usize::MAX);
            prepare_with_window(&mut kawa, &mut pass, &mut encoder, i32::MAX);
            wire.extend_from_slice(&write_at_most(&mut kawa, usize::MAX));
        }

        let (body, end_stream) = data_payloads(&wire);
        assert!(end_stream, "the stream was ended");
        assert_eq!(body.len(), BODY, "the body has its length");
        assert_eq!(
            body.iter()
                .zip(&expected)
                .position(|(sent, wanted)| sent != wanted),
            None,
            "the body differs from the backend's from this offset on"
        );
    }

    // ── END_STREAM flag management ──────────────────────────────────────

    #[test]
    fn test_converter_end_stream_on_headers() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        // First encode a header to populate the out buffer
        conv.call(
            Block::Header(Pair {
                key: Store::Static(b"content-type"),
                val: Store::Static(b"text/html"),
            }),
            &mut kawa,
        );

        // Now emit Flags with end_header=true and end_stream=true
        let result = conv.call(
            Block::Flags(Flags {
                end_body: true,
                end_chunk: false,
                end_header: true,
                end_stream: true,
            }),
            &mut kawa,
        );
        assert!(result);
        // Should have produced a HEADERS frame with END_STREAM flag
        assert!(!kawa.out.is_empty());
    }

    #[test]
    fn test_converter_end_stream_without_headers_emits_empty_data() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        // end_stream=true but end_header=false and no header data
        let result = conv.call(
            Block::Flags(Flags {
                end_body: true,
                end_chunk: false,
                end_header: false,
                end_stream: true,
            }),
            &mut kawa,
        );
        assert!(result);
        // Should emit an empty DATA frame with END_STREAM flag
        assert!(!kawa.out.is_empty());
    }

    // ── Finalize ────────────────────────────────────────────────────────

    #[test]
    fn test_converter_finalize_clears_remaining_buffer() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);

        // Encode a header and stop before its queued closing Flags, as a
        // prepare cut short would (so the out buffer is non-empty)
        conv.call(
            Block::Header(Pair {
                key: Store::Static(b"x-test"),
                val: Store::Static(b"value"),
            }),
            &mut kawa,
        );
        assert!(!conv.out.is_empty());

        conv.finalize(&mut kawa);
        assert!(conv.out.is_empty(), "finalize should clear the out buffer");
        // The cleared field was encoded with incremental indexing: the table
        // is reset and the next block must say so (sozu-proxy/sozu#1627).
        // TO SEE THIS RED: in `H2BlockConverter::finalize`, replace the
        // non-abort branch's `self.discard_encoded_block()` with
        // `self.out.clear()`. Verified 2026-09-27.
        assert_eq!(
            conv.pending_table_size_update,
            Some(4096),
            "dropping encoded bytes re-arms a table reset"
        );
    }

    /// A `Block::StatusLine` whose detached status line is `Unknown` aborts
    /// the block after the pending size update was written into `out`. No
    /// producer queues that shape — kawa's H1 parser sets the status line
    /// before pushing its block, as Sōzu's HTTP/2 decoder and default answers
    /// do, and
    /// `StatusLine::pop` leaves an empty `Request`/`Response`, never
    /// `Unknown` — but the size update must not be lost if one does: the
    /// bytes `finalize` drops go through `discard_encoded_block`
    /// (sozu-proxy/sozu#1627).
    ///
    /// TO SEE THIS RED: in `H2BlockConverter::finalize`, replace the
    /// non-abort branch's `self.discard_encoded_block()` with
    /// `self.out.clear()`. The signal is then gone: `left: None, right:
    /// Some(256)`. Verified 2026-09-27.
    #[test]
    fn an_unknown_status_line_keeps_the_size_update_signal() {
        let mut encoder = Encoder::new();
        encoder.change_max_table_size(256);
        let mut conv = test_converter(&mut encoder);
        conv.pending_table_size_update = Some(256);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);
        assert!(!conv.call(Block::StatusLine, &mut kawa), "the block aborts");
        conv.finalize(&mut kawa);
        assert!(conv.out.is_empty(), "nothing of the block is left");
        assert_eq!(
            conv.pending_table_size_update,
            Some(256),
            "the next block still carries the size update"
        );
        assert!(!conv.size_update_emitted, "no emitted prefix survived");
    }

    #[test]
    fn test_converter_finalize_noop_when_empty() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        // Nothing in out buffer
        conv.finalize(&mut kawa);
        assert!(conv.out.is_empty());
    }

    // ── ChunkHeader ─────────────────────────────────────────────────────

    #[test]
    fn test_converter_chunk_header_noop() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        let result = conv.call(
            Block::ChunkHeader(ChunkHeader {
                length: Store::Static(b"a"),
            }),
            &mut kawa,
        );
        assert!(result, "ChunkHeader should be a no-op and return true");
        assert!(kawa.out.is_empty());
    }

    // ── RFC 9218 incremental yield: solo-bucket guard ───────────────────
    //
    // The converter yields after every DATA frame when
    // `incremental_mode == true`, so same-urgency incremental peers can
    // interleave. But when there is <= 1 incremental peer in the bucket
    // (`incremental_peer_count <= 1`), a yield would leave body behind with
    // nobody to serve: in Sōzu, an edge-triggered event loop that saw the
    // socket take everything would not come back to it. These tests exercise
    // the three boundary transitions.

    #[test]
    fn test_converter_incremental_solo_does_not_yield() {
        // peer_count = 1 means this stream is alone in the incremental
        // bucket. The yield MUST be skipped so the stream drains in the
        // same pass. Returning `true` signals `kawa.prepare` to continue.
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.incremental_mode = true;
        conv.incremental_peer_count = 1;
        conv.window = 4096;
        let mut buf = vec![0u8; 8192];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        let data = Store::Static(b"hello world");
        let cont = conv.call(Block::Chunk(Chunk { data }), &mut kawa);
        assert!(
            cont,
            "solo incremental stream must not yield after a DATA frame \
             (would strand the stream under finalize_write WRITABLE withdrawal)"
        );
    }

    #[test]
    fn test_converter_incremental_pair_yields() {
        // peer_count = 2 is the smallest bucket where interleaving has any
        // effect. Must yield to allow the peer to run.
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.incremental_mode = true;
        conv.incremental_peer_count = 2;
        conv.window = 4096;
        let mut buf = vec![0u8; 8192];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        let data = Store::Static(b"hello world");
        let cont = conv.call(Block::Chunk(Chunk { data }), &mut kawa);
        assert!(
            !cont,
            "incremental stream with a peer must yield after a DATA frame \
             so the peer can interleave (RFC 9218 §4)"
        );
    }

    #[test]
    fn test_converter_incremental_trio_yields() {
        // peer_count = 3 is the canonical multi-peer case. Yield is
        // required so the caller's rotation advances.
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.incremental_mode = true;
        conv.incremental_peer_count = 3;
        conv.window = 4096;
        let mut buf = vec![0u8; 8192];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        let data = Store::Static(b"hello world");
        let cont = conv.call(Block::Chunk(Chunk { data }), &mut kawa);
        assert!(
            !cont,
            "incremental stream with two peers must yield after a DATA frame"
        );
    }

    #[test]
    fn test_converter_non_incremental_never_yields_regardless_of_peer_count() {
        // When `incremental_mode == false`, the guard is skipped entirely:
        // draining is sequential regardless of what `incremental_peer_count`
        // says. The caller is responsible for setting the pair
        // consistently, but the converter must not misbehave if they
        // disagree (defence-in-depth).
        for peers in [0usize, 1, 2, 5] {
            let mut encoder = Encoder::new();
            let mut conv = test_converter(&mut encoder);
            conv.incremental_mode = false;
            conv.incremental_peer_count = peers;
            conv.window = 4096;
            let mut buf = vec![0u8; 8192];
            let mut kawa = make_kawa(&mut buf, Kind::Response);

            let data = Store::Static(b"hello world");
            let cont = conv.call(Block::Chunk(Chunk { data }), &mut kawa);
            assert!(
                cont,
                "non-incremental stream must drain sequentially regardless \
                 of incremental_peer_count (= {peers})"
            );
        }
    }

    // ── No yield between the last DATA and the end of the stream ─────────

    #[test]
    fn test_converter_suppresses_yield_before_closing_end_stream_flags() {
        // Two incremental peers normally trigger a yield after DATA. But
        // if the next queued block is a closing `Block::Flags` (end_stream
        // = true), yielding would strand END_STREAM: the converter must
        // drain the closing Flags in the same pass.
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.incremental_mode = true;
        conv.incremental_peer_count = 3;
        conv.window = 4096;
        let mut buf = vec![0u8; 8192];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        // Pre-queue the closing Flags so the converter sees it when
        // peeking `kawa.blocks.front()` inside the DATA arm.
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: true,
            end_chunk: false,
            end_header: false,
            end_stream: true,
        }));

        let data = Store::Static(b"hello world");
        let cont = conv.call(Block::Chunk(Chunk { data }), &mut kawa);
        assert!(
            cont,
            "yield must be suppressed when the next block is a closing Flags \
             (end_stream = true) — otherwise END_STREAM strands in kawa.blocks"
        );
    }

    #[test]
    fn test_converter_yields_before_trailing_flags_without_end_stream() {
        // Flags blocks without `end_stream=true` (e.g. inter-chunk
        // `end_chunk` markers the H1 parser emits mid-body) must NOT
        // suppress the yield — they do not terminate the stream.
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.incremental_mode = true;
        conv.incremental_peer_count = 3;
        conv.window = 4096;
        let mut buf = vec![0u8; 8192];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: true,
            end_header: false,
            end_stream: false,
        }));

        let data = Store::Static(b"chunked body");
        let cont = conv.call(Block::Chunk(Chunk { data }), &mut kawa);
        assert!(
            !cont,
            "yield still applies when next Flags is a non-terminal marker \
             (end_chunk without end_stream)"
        );
    }

    #[test]
    fn test_converter_yields_before_chunk_block() {
        // Sanity: the close-race guard only triggers on Block::Flags —
        // a trailing Block::Chunk does NOT suppress the yield.
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.incremental_mode = true;
        conv.incremental_peer_count = 3;
        conv.window = 4096;
        let mut buf = vec![0u8; 8192];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        kawa.blocks.push_back(Block::Chunk(Chunk {
            data: Store::Static(b"next chunk"),
        }));

        let data = Store::Static(b"hello world");
        let cont = conv.call(Block::Chunk(Chunk { data }), &mut kawa);
        assert!(
            !cont,
            "back-to-back DATA must still yield — incremental rotation depends \
             on the converter deferring the next DATA"
        );
    }

    // ── HPACK budget over-run ────────────────────────────────────────────

    /// `check_header_capacity` setting `pending_oversized_abort` should
    /// stop the encoding pass cleanly: `self.out` is dropped (no truncated
    /// HEADERS frame escapes), the converter raises the abort flag, and
    /// `finalize` commits by flipping `kawa.parsing_phase` to
    /// `Error{Processing(InternalError)}` so the next prepare cycle's
    /// `initialize` synthesises a typed RST_STREAM frame.
    #[test]
    fn test_converter_aborts_on_header_budget_overrun() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        // Pre-populate `self.out` past `MAX_HEADER_LIST_SIZE` so that the
        // very next capacity check trips the abort. We use a Status:200
        // pseudo-header to drive the encode path through the Response arm
        // of `Block::StatusLine`.
        conv.out = vec![0u8; super::MAX_HEADER_LIST_SIZE + 1];
        kawa.detached.status_line = StatusLine::Response {
            version: Version::V20,
            code: 200,
            status: Store::Static(b"200"),
            reason: Store::Empty,
        };
        let cont = conv.call(Block::StatusLine, &mut kawa);
        assert!(!cont, "overflow must break the prepare loop");
        assert!(
            conv.pending_oversized_abort,
            "abort flag must be raised when MAX_HEADER_LIST_SIZE is exceeded"
        );
        assert!(
            conv.out.is_empty(),
            "the partial HPACK block must not escape as a truncated HEADERS frame"
        );

        // Subsequent calls within the SAME prepare cycle should be no-ops
        // (the prepare loop already broke; we only assert the early-out
        // works in case a caller ever invokes call() manually after a
        // false return).
        kawa.parsing_phase = ParsingPhase::Error {
            marker: ParsingPhaseMarker::Headers,
            kind: ParsingErrorKind::Processing { message: "test" },
        };
        let cont = conv.call(
            Block::Header(Pair {
                key: Store::Static(b"x-after-rst"),
                val: Store::Static(b"1"),
            }),
            &mut kawa,
        );
        assert!(
            !cont,
            "post-error call() must short-circuit so we do not append frames after RST_STREAM"
        );
    }

    /// A block dropped for its size was already encoded, and the peer must
    /// not fall behind for it (sozu-proxy/sozu#1627, path 2).
    ///
    /// Two responses go through one write pass and one encoder, as two
    /// streams of a connection do, after the peer lowered its table to 256:
    /// the pass must open its first header block with that size. Stream 1's
    /// block inserts `x-a: 1`, then an `etag` value overflows
    /// `MAX_HEADER_LIST_SIZE`, so the block is replaced by a RST_STREAM —
    /// after it took the size update and inserted `x-a`. Stream 3's block encodes `x-a: 1` again. A peer decoder
    /// fed only the HEADERS that reach the wire must read it, and must learn
    /// the 256.
    ///
    /// TO SEE THIS RED: in `H2BlockConverter::check_header_capacity`, delete
    /// the three statements from `let max_size = self.encoder.reset_table();`
    /// to `self.size_update_emitted = false;`. Stream 3's block is then the
    /// octets `:status: 200` (static) then `Indexed(62)`, with no size update,
    /// and the peer cannot resolve 62: `left: Err(InvalidIndex), right:
    /// Ok([..])`. Verified 2026-09-27 (red on `58550dd4`).
    #[test]
    fn an_oversized_block_dropped_after_encoding_keeps_the_peer_table_in_sync() {
        let mut encoder = Encoder::new();
        encoder.change_max_table_size(256);
        let mut pass = H2ConverterPass::new(
            16384,
            b"https",
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(256),
        );
        let mut events = Vec::new();
        let mut peer = Decoder::new();
        peer.set_max_allowed_table_size(4096);
        let oversized = vec![b'v'; super::MAX_HEADER_LIST_SIZE + 1];
        let mut frames = Vec::new();
        for (stream_id, overflow) in [(1, true), (3, false)] {
            let mut buf = vec![0u8; 64];
            let mut kawa = make_kawa(&mut buf, Kind::Response);
            kawa.detached.status_line = StatusLine::Response {
                version: Version::V20,
                code: 200,
                status: Store::Static(b"200"),
                reason: Store::Empty,
            };
            kawa.blocks.push_back(Block::StatusLine);
            kawa.blocks.push_back(Block::Header(Pair {
                key: Store::Static(b"x-a"),
                val: Store::Static(b"1"),
            }));
            if overflow {
                // A name of the static table: the proxy policy sends it
                // without indexing, so the overflow itself inserts nothing
                // and `x-a` stays in the encoder's table.
                kawa.blocks.push_back(Block::Header(Pair {
                    key: Store::Static(b"etag"),
                    val: Store::from_slice(&oversized),
                }));
            }
            kawa.blocks.push_back(Block::Flags(Flags {
                end_body: false,
                end_chunk: false,
                end_header: true,
                end_stream: true,
            }));
            let mut converter = pass.converter(&mut encoder, stream_id, 65535, false, 0);
            kawa.prepare(&mut converter);
            pass.reclaim(converter, &mut events);

            let mut wire = Vec::new();
            for block in &kawa.out {
                if let OutBlock::Store(store) = block {
                    wire.extend_from_slice(store.data(kawa.storage.buffer()));
                }
            }
            let mut rest = &wire[..];
            while rest.len() >= parser::FRAME_HEADER_SIZE {
                let len =
                    usize::from(rest[0]) << 16 | usize::from(rest[1]) << 8 | usize::from(rest[2]);
                let payload = &rest[parser::FRAME_HEADER_SIZE..parser::FRAME_HEADER_SIZE + len];
                frames.push((stream_id, rest[3], payload.to_vec()));
                rest = &rest[parser::FRAME_HEADER_SIZE + len..];
            }
        }
        let kinds: Vec<(u32, u8)> = frames.iter().map(|(id, kind, _)| (*id, *kind)).collect();
        assert_eq!(
            kinds,
            vec![(1, 0x3), (3, 0x1)],
            "premise: stream 1 is reset without HEADERS, stream 3 answers"
        );
        let mut decoded = Vec::new();
        let status = peer.decode_with_cb(&frames[1].2, |name, value| {
            decoded.push((name.into_owned(), value.into_owned()));
        });
        assert_eq!(
            status.map(|()| decoded),
            Ok(vec![
                (b":status".to_vec(), b"200".to_vec()),
                (b"x-a".to_vec(), b"1".to_vec()),
            ]),
            "the peer must read stream 3's block with its own table"
        );
        assert!(
            frames[1].2.starts_with(&[0x20, 0x3f, 0xe1, 0x01]),
            "the block opens with 0, then 256: {:02x?}",
            frames[1].2
        );
        assert_eq!(
            pass.pending_table_size_update(),
            None,
            "stream 3's block carried the signal"
        );
    }

    /// Every frame `kawa.out` holds, as `(type, flags, payload)`, then the
    /// queue consumed as if the socket took it all.
    fn take_out_frames<T: AsBuffer>(kawa: &mut Kawa<T>) -> Vec<(u8, u8, Vec<u8>)> {
        let mut wire = Vec::new();
        for block in &kawa.out {
            if let OutBlock::Store(store) = block {
                wire.extend_from_slice(store.data(kawa.storage.buffer()));
            }
        }
        kawa.consume(wire.len());
        let mut frames = Vec::new();
        let mut rest = &wire[..];
        while rest.len() >= parser::FRAME_HEADER_SIZE {
            let len = usize::from(rest[0]) << 16 | usize::from(rest[1]) << 8 | usize::from(rest[2]);
            let end = parser::FRAME_HEADER_SIZE + len;
            frames.push((
                rest[3],
                rest[4],
                rest[parser::FRAME_HEADER_SIZE..end].to_vec(),
            ));
            rest = &rest[end..];
        }
        assert!(rest.is_empty(), "kawa.out holds whole frames");
        frames
    }

    /// H1 trailers that arrive in two reads must not be encoded before their
    /// last line (sozu-proxy/sozu#1627). kawa pushes one `Block::Header` per
    /// trailer line as it parses it, and the closing `Flags { end_header }`
    /// only with the final CRLF, while `ParsingPhase::Trailers` already
    /// counts as a main phase, so a write pass prepares the stream between
    /// the two reads. The converter used to encode `x-checksum: abc` then
    /// (inserting it in the encoder's table) and `finalize` dropped the
    /// unfinished block: the trailer was lost and the next block naming
    /// `x-checksum` sent an index the peer never had.
    ///
    /// Driven through the real H1 parser and the real converter, one encoder
    /// and one peer decoder, as a backend response relayed to an H2 client.
    ///
    /// TO SEE THIS RED: in `H2BlockConverter::call`, delete the early return
    /// that defers a field block whose `Flags { end_header }` is not queued.
    /// The trailers never reach the wire: `left: [(1, 1, [..])]`, the second
    /// response fails with `Err(InvalidIndex)`. Verified 2026-09-27.
    #[test]
    fn h1_trailers_split_across_reads_are_encoded_whole() {
        let mut encoder = Encoder::new();
        let mut peer = Decoder::new();
        peer.set_max_allowed_table_size(4096);
        let mut events = Vec::new();
        type Fields = Vec<(Vec<u8>, Vec<u8>)>;
        let mut decoded: Vec<(u32, Fields)> = Vec::new();
        let mut kinds = Vec::new();
        let mut drive =
            |kawa: &mut Kawa<SliceBuffer<'_>>, encoder: &mut Encoder, stream_id: u32| {
                let mut pass =
                    H2ConverterPass::new(16384, b"https", Vec::new(), Vec::new(), Vec::new(), None);
                let mut converter = pass.converter(encoder, stream_id, 65535, false, 0);
                kawa.prepare(&mut converter);
                pass.reclaim(converter, &mut events);
                for (kind, flags, payload) in take_out_frames(kawa) {
                    kinds.push((stream_id, kind, flags & parser::FLAG_END_STREAM));
                    if kind == 0x1 {
                        let mut fields = Vec::new();
                        let status = peer.decode_with_cb(&payload, |name, value| {
                            fields.push((name.into_owned(), value.into_owned()));
                        });
                        decoded.push((stream_id, status.map(|()| fields).unwrap_or_default()));
                    }
                }
            };
        let feed = |kawa: &mut Kawa<SliceBuffer<'_>>, bytes: &[u8]| {
            kawa.storage.space()[..bytes.len()].copy_from_slice(bytes);
            kawa.storage.fill(bytes.len());
            h1::parse(kawa, &mut h1::NoCallbacks);
        };

        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        feed(
            &mut kawa,
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nx-checksum: abc\r\n",
        );
        assert_eq!(
            kawa.parsing_phase,
            ParsingPhase::Trailers,
            "premise: the trailer line is parsed, the block is not closed"
        );
        drive(&mut kawa, &mut encoder, 1);
        feed(&mut kawa, b"\r\n");
        assert!(
            kawa.is_terminated(),
            "premise: the final CRLF closes the trailers"
        );
        drive(&mut kawa, &mut encoder, 1);

        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        feed(
            &mut kawa,
            b"HTTP/1.1 200 OK\r\nx-checksum: abc\r\nContent-Length: 0\r\n\r\n",
        );
        drive(&mut kawa, &mut encoder, 3);

        let field = |name: &[u8], value: &[u8]| (name.to_vec(), value.to_vec());
        assert_eq!(
            decoded,
            vec![
                (1, vec![field(b":status", b"200")]),
                (1, vec![field(b"x-checksum", b"abc")]),
                (
                    3,
                    vec![
                        field(b":status", b"200"),
                        field(b"x-checksum", b"abc"),
                        field(b"content-length", b"0"),
                    ]
                ),
            ],
            "the trailer reaches the peer whole, and the next block decodes (frames {kinds:?})"
        );
    }

    /// A field block followed by flags that do not close it was cut short
    /// and never completes. The converter must not wait on it — the stream
    /// would never end — nor encode it: its fields are dropped unencoded and
    /// the stream goes on to its flags (sozu-proxy/sozu#1627).
    ///
    /// TO SEE THIS RED: in `H2BlockConverter::call`, make the `Some(false)`
    /// arm of `header_block_closing` defer like `None`. The prepare then emits
    /// nothing and keeps both blocks queued: `left: [], right: [(0, 1)]`.
    /// Verified 2026-09-27.
    #[test]
    fn a_field_block_cut_short_never_stalls_its_stream() {
        let mut encoder = Encoder::new();
        let mut buf = vec![0u8; 256];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        kawa.parsing_phase = ParsingPhase::Terminated;
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"x-cut"),
            val: Store::Static(b"1"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: true,
            end_chunk: false,
            end_header: false,
            end_stream: true,
        }));
        let mut conv = test_converter(&mut encoder);
        kawa.prepare(&mut conv);
        drop(conv);
        let frames: Vec<(u8, u8)> = take_out_frames(&mut kawa)
            .into_iter()
            .map(|(kind, flags, _)| (kind, flags & parser::FLAG_END_STREAM))
            .collect();
        assert_eq!(frames, vec![(0x0, 1)], "the stream ends with an empty DATA");
        assert!(kawa.blocks.is_empty(), "nothing stays queued");
        let mut out = Vec::new();
        encoder.encode_header_into((b"x-cut", b"1"), &mut out);
        assert_eq!(out[0], 0x40, "the dropped field never entered the table");
    }

    /// `finalize` commits the abort in the SAME prepare pass:
    /// - `kawa.out` carries one RST_STREAM(InternalError) frame so the
    ///   following flush ships it before the retirement
    ///   gate retires the stream;
    /// - `kawa.parsing_phase` becomes `Error{Processing(InternalError)}`;
    /// - `kawa.blocks` is cleared so no follow-on HEADERS/DATA leak;
    /// - the abort flag is reset so the converter is reusable.
    #[test]
    fn test_converter_finalize_commits_oversized_abort() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.stream_id = 7;
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);

        conv.pending_oversized_abort = true;
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"x-leftover"),
            val: Store::Static(b"1"),
        }));
        kawa.parsing_phase = ParsingPhase::Headers;

        BlockConverter::finalize(&mut conv, &mut kawa);

        // RST_STREAM frame shape: 9-byte header + 4-byte payload = 13 bytes.
        let mut bytes = Vec::new();
        for store in &kawa.out {
            if let OutBlock::Store(s) = store {
                bytes.extend_from_slice(s.data(kawa.storage.buffer()));
            }
        }
        assert_eq!(
            bytes.len(),
            parser::FRAME_HEADER_SIZE + parser::RST_STREAM_PAYLOAD_SIZE as usize,
            "finalize must push the RST_STREAM frame to kawa.out in the same pass"
        );
        assert_eq!(bytes[3], 0x03, "frame type byte must be RST_STREAM");
        assert_eq!(
            u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]) & 0x7fff_ffff,
            7,
            "stream_id must match converter.stream_id"
        );
        assert_eq!(
            u32::from_be_bytes([bytes[9], bytes[10], bytes[11], bytes[12]]),
            H2Error::InternalError as u32,
            "error code must be InternalError"
        );
        match kawa.parsing_phase {
            ParsingPhase::Error {
                marker,
                kind: ParsingErrorKind::Processing { message },
            } => {
                assert_eq!(marker, ParsingPhaseMarker::Headers);
                assert_eq!(message, H2Error::InternalError.as_str());
            }
            other => panic!("expected Error{{Processing(InternalError)}}, got {other:?}"),
        }
        assert!(
            kawa.blocks.is_empty(),
            "remaining blocks must be drained so they do not emit after RST_STREAM"
        );
        assert!(!conv.pending_oversized_abort, "abort flag must reset");
    }

    /// The HEADERS of a request open its stream. If they are the block that is
    /// dropped, the peer never sees that stream, and a RST_STREAM on it is a
    /// connection error (RFC 9113 §5.1, §6.4). The caller ends it, and that of a
    /// request whose head is on its way too: it knows what left.
    ///
    /// REVERT: in `H2BlockConverter::finalize`, queue the RST_STREAM whatever the
    /// kind of the message. `left: [3], right: []`.
    #[test]
    fn a_request_too_large_leaves_its_stream_to_the_caller() {
        let mut encoder = Encoder::new();
        let mut pass = new_pass(16384);
        for has_head in [false, true] {
            let mut buf = vec![0u8; 64];
            let mut kawa = make_kawa(&mut buf, Kind::Request);
            kawa.detached.status_line = StatusLine::Request {
                version: Version::V20,
                method: Store::Static(b"GET"),
                uri: Store::Static(b"/"),
                authority: Store::Static(b"a"),
                path: Store::Static(b"/"),
            };
            kawa.blocks.push_back(Block::StatusLine);
            if has_head {
                queue_header_end(&mut kawa);
            }
            kawa.blocks.push_back(Block::Header(Pair {
                key: Store::Static(b"etag"),
                val: Store::from_vec(vec![b'v'; MAX_HEADER_LIST_SIZE + 1]),
            }));
            queue_header_end(&mut kawa);

            let events = events_of(&mut pass, &mut encoder, &mut kawa, 65535);
            assert!(
                matches!(
                    events.last(),
                    Some(ConverterEvent::FieldBlockTooLarge { .. })
                ),
                "{events:?}"
            );
            assert!(kawa.is_error() && kawa.blocks.is_empty());
            let frames = take_out_frames(&mut kawa);
            let kinds: Vec<_> = frames.iter().map(|(kind, ..)| *kind).collect();
            let expected = if has_head { vec![1] } else { vec![] };
            assert_eq!(kinds, expected, "has_head={has_head}");
        }
    }

    /// After `finalize` flipped `kawa.parsing_phase` to `Error{Processing}`,
    /// the next prepare cycle's `initialize` must synthesise a single
    /// RST_STREAM(InternalError) frame and push it onto `kawa.out`.
    #[test]
    fn test_converter_initialize_emits_rst_stream_on_error_phase() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        conv.stream_id = 5;
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        kawa.parsing_phase = ParsingPhase::Error {
            marker: ParsingPhaseMarker::Headers,
            kind: ParsingErrorKind::Processing {
                message: H2Error::InternalError.as_str(),
            },
        };

        BlockConverter::initialize(&mut conv, &mut kawa);

        // RST_STREAM frame: 9-byte header + 4-byte payload (error code).
        let mut bytes = Vec::new();
        for store in &kawa.out {
            if let OutBlock::Store(s) = store {
                bytes.extend_from_slice(s.data(kawa.storage.buffer()));
            }
        }
        assert_eq!(
            bytes.len(),
            parser::FRAME_HEADER_SIZE + parser::RST_STREAM_PAYLOAD_SIZE as usize,
            "exactly one RST_STREAM frame must be emitted"
        );
        // Payload type = 0x03 (RST_STREAM), stream_id = 5, error code = 2 (InternalError).
        assert_eq!(bytes[3], 0x03, "frame type must be RST_STREAM");
        assert_eq!(
            u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]) & 0x7fff_ffff,
            5,
            "stream id must match"
        );
        assert_eq!(
            u32::from_be_bytes([bytes[9], bytes[10], bytes[11], bytes[12]]),
            H2Error::InternalError as u32,
            "error code must be InternalError"
        );
    }

    // ── Events ──────────────────────────────────────────────────────────

    /// The events of one `prepare` over `kawa`, through `pass`.
    fn events_of<T: AsBuffer>(
        pass: &mut H2ConverterPass,
        encoder: &mut Encoder,
        kawa: &mut Kawa<T>,
        window: i32,
    ) -> Vec<ConverterEvent> {
        let mut events = Vec::new();
        let mut converter = pass.converter(encoder, 1, window, false, 0);
        kawa.prepare(&mut converter);
        pass.reclaim(converter, &mut events);
        events
    }

    fn new_pass(max_frame_size: usize) -> H2ConverterPass {
        H2ConverterPass::new(
            max_frame_size,
            b"https",
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        )
    }

    fn header(key: &'static [u8], val: &'static [u8]) -> Block {
        Block::Header(Pair {
            key: Store::Static(key),
            val: Store::Static(val),
        })
    }

    /// One event per frame queued, in the order of the wire, then the stall
    /// with what is left. The numbers a caller counts frames with come from
    /// here.
    #[test]
    fn a_response_tells_each_frame_it_queues_then_what_waits() {
        let mut encoder = Encoder::new();
        let mut pass = new_pass(16);
        let mut buf = vec![0u8; 64];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        kawa.detached.status_line = StatusLine::Response {
            version: Version::V20,
            code: 200,
            status: Store::Static(b"200"),
            reason: Store::Empty,
        };
        kawa.blocks.push_back(Block::StatusLine);
        kawa.blocks
            .push_back(header(b"x-long-enough", b"0123456789abcdef0123456789"));
        queue_header_end(&mut kawa);
        kawa.blocks.push_back(Block::Chunk(Chunk {
            data: Store::Static(b"0123456789"),
        }));

        let events = events_of(&mut pass, &mut encoder, &mut kawa, 4);
        assert_eq!(events.first(), Some(&ConverterEvent::HeadersFrame));
        let continuations = events
            .iter()
            .filter(|event| **event == ConverterEvent::ContinuationFrame)
            .count();
        assert!(continuations >= 1, "premise: the block spans frames");
        assert_eq!(
            events[1 + continuations..],
            [ConverterEvent::DataFrame],
            "4 bytes of body, then the window is closed"
        );
        assert_eq!(
            take_out_frames(&mut kawa)
                .iter()
                .map(|(kind, _, _)| *kind)
                .collect::<Vec<_>>(),
            [vec![0x1], vec![0x9; continuations], vec![0x0]].concat(),
            "the events name the frames of the wire"
        );
        assert_eq!(
            events_of(&mut pass, &mut encoder, &mut kawa, 0),
            [ConverterEvent::WindowExhausted {
                window: 0,
                pending: 6
            }]
        );
    }

    /// A field HTTP/2 cannot carry is skipped and told, by its name or by its
    /// value, and the others go out.
    #[test]
    fn a_skipped_field_is_told() {
        let mut encoder = Encoder::new();
        let mut pass = new_pass(16384);
        let mut buf = vec![0u8; 64];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        kawa.blocks.push_back(header(b"x bad", b"1"));
        kawa.blocks
            .push_back(header(b"x-bad", b"1\r\nx-injected: 1"));
        kawa.blocks.push_back(header(b"x-good", b"1"));
        queue_header_end(&mut kawa);

        assert_eq!(
            events_of(&mut pass, &mut encoder, &mut kawa, 65535),
            [
                ConverterEvent::InvalidFieldName,
                ConverterEvent::InvalidFieldValue,
                ConverterEvent::HeadersFrame,
            ]
        );
        let frames = take_out_frames(&mut kawa);
        let mut fields = Vec::new();
        Decoder::new()
            .decode_with_cb(&frames[0].2, |name, value| {
                fields.push((name.into_owned(), value.into_owned()));
            })
            .expect("the block decodes");
        assert_eq!(fields, [(b"x-good".to_vec(), b"1".to_vec())]);
    }

    /// The peer refuses the whole message for a control character in a value,
    /// the tab excepted (RFC 9113 §8.2.1, RFC 9110 §5.5). The field that holds
    /// one is left out, and those around it are written.
    ///
    /// TO SEE THIS RED: in [`H2BlockConverter::call`], take any of the bytes out
    /// of the pattern in front of `InvalidFieldValue`.
    #[test]
    fn a_value_with_a_control_character_is_left_out() {
        for byte in 0..=u8::MAX {
            let mut encoder = Encoder::new();
            let mut buf = vec![0u8; 64];
            let mut kawa = make_kawa(&mut buf, Kind::Response);
            kawa.blocks.push_back(header(b"x-before", b"1"));
            kawa.blocks.push_back(Block::Header(Pair {
                key: Store::Static(b"x-value"),
                val: Store::from_slice(&[b'a', byte, b'b']),
            }));
            kawa.blocks.push_back(header(b"x-after", b"2"));
            queue_header_end(&mut kawa);
            let events = events_of(&mut new_pass(16384), &mut encoder, &mut kawa, 65535);

            let is_text = byte == b'\t' || !byte.is_ascii_control();
            let mut expected = vec![(b"x-before".to_vec(), b"1".to_vec())];
            if is_text {
                expected.push((b"x-value".to_vec(), vec![b'a', byte, b'b']));
            }
            expected.push((b"x-after".to_vec(), b"2".to_vec()));
            assert_eq!(
                decoded(&take_out_frames(&mut kawa)),
                expected,
                "{byte:#04x}"
            );
            assert_eq!(
                events.contains(&ConverterEvent::InvalidFieldValue),
                !is_text,
                "{byte:#04x}"
            );
        }
    }

    /// The fields that `frames`, those of one block, hold for the peer.
    fn decoded(frames: &[(u8, u8, Vec<u8>)]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let block: Vec<u8> = frames.iter().flat_map(|(.., part)| part).copied().collect();
        let mut fields = Vec::new();
        Decoder::new()
            .decode_with_cb(&block, |name, value| {
                fields.push((name.to_vec(), value.to_vec()));
            })
            .expect("the block decodes");
        fields
    }

    /// A field block larger than the frames of the peer goes on in CONTINUATION
    /// frames (RFC 9113 §6.10). END_STREAM is on the first frame, END_HEADERS on
    /// the last one.
    ///
    /// TO SEE THIS RED: in [`H2BlockConverter::call`], write one HEADERS frame
    /// whatever the size of the block; or swap the two flags.
    #[test]
    fn a_field_block_larger_than_a_frame_goes_on_in_continuation_frames() {
        const FRAME: usize = 16384;
        const HEADERS: u8 = 0x1;
        const CONTINUATION: u8 = 0x9;
        let frames_of = |value: &[u8], end_stream: bool| {
            let mut encoder = Encoder::new();
            let mut buf = vec![0u8; 64];
            let mut kawa = make_kawa(&mut buf, Kind::Response);
            kawa.blocks.push_back(Block::Header(Pair {
                key: Store::Static(b"etag"),
                val: Store::from_slice(value),
            }));
            kawa.blocks.push_back(Block::Flags(Flags {
                end_body: end_stream,
                end_chunk: false,
                end_header: true,
                end_stream,
            }));
            let events = events_of(&mut new_pass(FRAME), &mut encoder, &mut kawa, 65535);
            let frames = take_out_frames(&mut kawa);
            assert_eq!(
                decoded(&frames),
                [(b"etag".to_vec(), value.to_vec())],
                "the peer joins the frames again"
            );
            let shape: Vec<_> = frames
                .iter()
                .map(|(kind, flags, part)| (*kind, *flags, part.len()))
                .collect();
            (shape, events)
        };
        // How many bytes of a block the name and the length of the value take.
        let (shape, _) = frames_of(&[b'v'; 1000], false);
        let around = shape[0].2 - 1000;
        let end_headers = parser::FLAG_END_HEADERS;
        for end_stream in [false, true] {
            let first = if end_stream {
                parser::FLAG_END_STREAM
            } else {
                0
            };
            let whole = vec![b'v'; FRAME - around];
            let (shape, events) = frames_of(&whole, end_stream);
            assert_eq!(shape, [(HEADERS, first | end_headers, FRAME)]);
            assert_eq!(events, [ConverterEvent::HeadersFrame]);

            let one_more = vec![b'v'; FRAME - around + 1];
            let (shape, events) = frames_of(&one_more, end_stream);
            assert_eq!(
                shape,
                [(HEADERS, first, FRAME), (CONTINUATION, end_headers, 1)]
            );
            assert_eq!(
                events,
                [
                    ConverterEvent::HeadersFrame,
                    ConverterEvent::ContinuationFrame
                ]
            );

            let (shape, _) = frames_of(&[b'v'; 2 * FRAME], end_stream);
            assert_eq!(
                shape[..2],
                [(HEADERS, first, FRAME), (CONTINUATION, 0, FRAME)]
            );
            assert!(
                matches!(shape[2..], [(CONTINUATION, flags, _)] if flags == end_headers),
                "{shape:?}"
            );
        }
    }

    /// A field block may be as long as [`MAX_HEADER_LIST_SIZE`], and no longer.
    #[test]
    fn the_longest_field_block_is_sent() {
        let sent = |value_len| {
            let mut buf = vec![0u8; 64];
            let mut kawa = make_kawa(&mut buf, Kind::Response);
            kawa.blocks.push_back(Block::Header(Pair {
                key: Store::Static(b"etag"),
                val: Store::from_vec(vec![b'v'; value_len]),
            }));
            queue_header_end(&mut kawa);
            events_of(&mut new_pass(16384), &mut Encoder::new(), &mut kawa, 65535);
            let frames = take_out_frames(&mut kawa);
            let len = frames.iter().map(|(.., payload)| payload.len()).sum();
            (frames[0].0, len)
        };
        // The name and the length of the value take the same place in all three.
        let shorter = MAX_HEADER_LIST_SIZE - 100;
        let longest = MAX_HEADER_LIST_SIZE - (sent(shorter).1 - shorter);
        assert_eq!(sent(longest), (0x1, MAX_HEADER_LIST_SIZE));
        assert_eq!(sent(longest + 1), (0x3, 4), "RST_STREAM instead");
    }

    fn value_of(len: usize) -> Store {
        Store::from_vec(vec![b'v'; len])
    }

    /// The start line of a request, of values of these lengths.
    fn request_line(method: usize, authority: usize, path: usize) -> StatusLine {
        StatusLine::Request {
            version: Version::V20,
            method: value_of(method),
            uri: Store::Empty,
            authority: value_of(authority),
            path: value_of(path),
        }
    }

    /// A head that grows too large at any of its fields is dropped whole, and it is
    /// told once: whatever stands behind that field opens no other block.
    #[test]
    fn a_head_too_large_at_any_field_is_dropped_whole() {
        const TOO_LONG: usize = MAX_HEADER_LIST_SIZE + 1;
        let response_line = StatusLine::Response {
            version: Version::V20,
            code: 200,
            status: value_of(TOO_LONG),
            reason: Store::Empty,
        };
        let cases: [(&str, StatusLine, &[usize], bool); 6] = [
            (":method", request_line(TOO_LONG, 1, 1), &[1], true),
            (":authority", request_line(1, TOO_LONG, 1), &[1], true),
            (":path", request_line(1, 1, TOO_LONG), &[1], true),
            (":status", response_line, &[1], true),
            ("cookie", request_line(1, 1, 1), &[TOO_LONG, 1], true),
            ("last cookie", request_line(1, 1, 1), &[TOO_LONG], false),
        ];
        for (field, status_line, cookies, has_header) in cases {
            let (kind, reset): (_, &[u8]) = match status_line {
                StatusLine::Request { .. } => (Kind::Request, &[]),
                _ => (Kind::Response, &[0x3]),
            };
            let mut buf = vec![0u8; 64];
            let mut kawa = make_kawa(&mut buf, kind);
            kawa.detached.status_line = status_line;
            kawa.detached.jar.extend(cookies.iter().map(|len| Pair {
                key: Store::Static(b"a"),
                val: value_of(*len),
            }));
            kawa.blocks.push_back(Block::StatusLine);
            kawa.blocks.push_back(Block::Cookies);
            if has_header {
                kawa.blocks.push_back(header(b"x-a", b"1"));
            }
            queue_header_end(&mut kawa);

            let events = events_of(&mut new_pass(16384), &mut Encoder::new(), &mut kawa, 65535);
            assert!(
                matches!(events[..], [ConverterEvent::FieldBlockTooLarge { .. }]),
                "{field}: {events:?}"
            );
            assert!(kawa.is_error() && kawa.blocks.is_empty(), "{field}");
            let frames = take_out_frames(&mut kawa);
            let kinds: Vec<_> = frames.iter().map(|(kind, ..)| *kind).collect();
            assert_eq!(kinds, reset, "{field}");
        }
    }

    /// `:scheme` is the last field of the start line, and one octet. It counts as
    /// the others do: near the limit a head goes out whole, or not at all.
    #[test]
    fn a_scheme_may_be_the_octet_too_many() {
        for has_header in [false, true] {
            let mut longest = 0;
            for path in MAX_HEADER_LIST_SIZE - 32..=MAX_HEADER_LIST_SIZE {
                let mut buf = vec![0u8; 64];
                let mut kawa = make_kawa(&mut buf, Kind::Request);
                kawa.detached.status_line = request_line(1, 1, path);
                kawa.blocks.push_back(Block::StatusLine);
                if has_header {
                    kawa.blocks.push_back(header(b"x-a", b"1"));
                }
                queue_header_end(&mut kawa);
                events_of(&mut new_pass(16384), &mut Encoder::new(), &mut kawa, 65535);
                let frames = take_out_frames(&mut kawa);
                let sent = frames.iter().map(|(.., payload)| payload.len()).sum();
                assert!(sent == 0 || sent > path, "{sent} octets for {path}");
                longest = longest.max(sent);
            }
            assert_eq!(longest, MAX_HEADER_LIST_SIZE);
        }
    }

    /// The first and the last visible characters of ASCII may be in the name of a
    /// field, `!` and `~`, but neither of the octets next to them.
    #[test]
    fn a_name_is_made_of_visible_characters() {
        for (name, is_written) in [
            (&b"x!"[..], true),
            (b"x~", true),
            (b"x ", false),
            (b"x\x7f", false),
        ] {
            let mut buf = vec![0u8; 64];
            let mut kawa = make_kawa(&mut buf, Kind::Response);
            kawa.blocks.push_back(header(name, b"1"));
            queue_header_end(&mut kawa);
            let events = events_of(&mut new_pass(16384), &mut Encoder::new(), &mut kawa, 65535);
            let expected = if is_written {
                ConverterEvent::HeadersFrame
            } else {
                ConverterEvent::InvalidFieldName
            };
            assert_eq!(events, [expected], "{name:?}");
        }
    }

    /// A message in error writes its RST_STREAM and nothing behind it, whatever
    /// is still queued.
    #[test]
    fn a_message_in_error_writes_its_reset_only() {
        for (kind, code) in [
            (H2Error::Cancel.as_str().into(), H2Error::Cancel),
            // What the parser of `h1` could not read has no code of its own.
            (0.into(), H2Error::InternalError),
        ] {
            let mut buf = vec![0u8; 64];
            let mut kawa = make_kawa(&mut buf, Kind::Response);
            kawa.blocks.push_back(header(b"x-a", b"1"));
            queue_header_end(&mut kawa);
            kawa.blocks.push_back(Block::Chunk(Chunk {
                data: Store::Static(b"body"),
            }));
            kawa.parsing_phase = ParsingPhase::Error {
                marker: ParsingPhaseMarker::Body,
                kind,
            };
            let events = events_of(&mut new_pass(16384), &mut Encoder::new(), &mut kawa, 65535);
            assert_eq!(events, []);
            let code = (code as u32).to_be_bytes().to_vec();
            assert_eq!(take_out_frames(&mut kawa), [(0x3, 0, code)]);
        }
    }

    /// A pass says that it wrote a size update once a field block carries it, not
    /// when it starts, nor for a message that writes no field.
    #[test]
    fn a_pass_tells_when_it_wrote_a_size_update() {
        let mut encoder = Encoder::new();
        encoder.change_max_table_size(256);
        let mut pass = H2ConverterPass {
            pending_table_size_update: Some(256),
            ..new_pass(16384)
        };
        let owed =
            |pass: &H2ConverterPass| (pass.size_update_emitted(), pass.pending_table_size_update());
        assert_eq!(owed(&pass), (false, Some(256)));

        let mut buf = vec![0u8; 64];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        kawa.blocks.push_back(Block::Chunk(Chunk {
            data: Store::Static(b"body"),
        }));
        events_of(&mut pass, &mut encoder, &mut kawa, 65535);
        assert_eq!(owed(&pass), (false, Some(256)));

        for _ in 0..2 {
            kawa.blocks.push_back(header(b"x-a", b"1"));
            queue_header_end(&mut kawa);
            events_of(&mut pass, &mut encoder, &mut kawa, 65535);
            assert_eq!(owed(&pass), (true, None));
        }
    }

    /// Every way a field block is lost has its own event: too large, cut
    /// before its end, left unfinished, or opened by no start line.
    #[test]
    fn a_lost_field_block_is_told() {
        let mut encoder = Encoder::new();
        let mut pass = new_pass(16384);
        let mut buf = vec![0u8; 64];

        let mut kawa = make_kawa(&mut buf, Kind::Response);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"etag"),
            val: Store::from_vec(vec![b'v'; MAX_HEADER_LIST_SIZE + 1]),
        }));
        queue_header_end(&mut kawa);
        let events = events_of(&mut pass, &mut encoder, &mut kawa, 65535);
        assert!(
            matches!(events[..], [ConverterEvent::FieldBlockTooLarge { len }] if len > MAX_HEADER_LIST_SIZE),
            "{events:?}"
        );
        assert_eq!(take_out_frames(&mut kawa)[0].0, 0x3, "RST_STREAM instead");

        let mut kawa = make_kawa(&mut buf, Kind::Response);
        kawa.blocks.push_back(header(b"x-cut", b"1"));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: true,
            end_chunk: false,
            end_header: false,
            end_stream: true,
        }));
        assert_eq!(
            events_of(&mut pass, &mut encoder, &mut kawa, 65535),
            [
                ConverterEvent::FieldBlockCutShort,
                ConverterEvent::DataFrame
            ]
        );

        let mut kawa = make_kawa(&mut buf, Kind::Response);
        kawa.blocks.push_back(Block::StatusLine);
        queue_header_end(&mut kawa);
        assert_eq!(
            events_of(&mut pass, &mut encoder, &mut kawa, 65535)[0],
            ConverterEvent::UnknownStatusLine
        );

        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);
        let mut converter = pass.converter(&mut encoder, 1, 65535, false, 0);
        assert!(converter.call(header(b"x-alone", b"1"), &mut kawa));
        let len = converter.out.len();
        converter.finalize(&mut kawa);
        assert_eq!(
            converter.events,
            [ConverterEvent::FieldBlockUnfinished { len }]
        );
    }

    /// The head of `message`, parsed by `h1`, as the peer decodes it.
    fn converted_head(message: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut buf = vec![0u8; 256];
        let mut kawa = make_kawa(&mut buf, Kind::Request);
        kawa.storage.space()[..message.len()].copy_from_slice(message.as_bytes());
        kawa.storage.fill(message.len());
        h1::parse(&mut kawa, &mut h1::NoCallbacks);
        assert!(!kawa.is_error(), "{message}");

        let mut encoder = Encoder::new();
        events_of(&mut new_pass(16384), &mut encoder, &mut kawa, 65535);
        let frames = take_out_frames(&mut kawa);
        let mut fields = Vec::new();
        Decoder::new()
            .decode_with_cb(&frames[0].2, |name, value| {
                fields.push((name.to_vec(), value.to_vec()));
            })
            .expect("the block decodes");
        fields
    }

    /// `h1` parses a request without `Host`, which the caller may let through:
    /// it is written without `:authority` (RFC 9113 §8.3.1).
    #[test]
    fn a_request_without_an_authority_is_written_without_one() {
        let names = |message: &str| -> Vec<String> {
            let fields = converted_head(message);
            let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
            fields.iter().map(|(name, _)| text(name)).collect()
        };
        assert_eq!(
            names("GET / HTTP/1.1\r\nHost: a\r\n\r\n"),
            [":method", ":authority", ":path", ":scheme"]
        );
        assert_eq!(
            names("GET / HTTP/1.1\r\nX-A: 1\r\n\r\n"),
            [":method", ":path", ":scheme", "x-a"]
        );
    }

    /// Each pair of a `Cookie` has a field of its own (RFC 9113 §8.2.3), so that
    /// those that do not change are found in the table of HPACK. A pair that was
    /// taken out has none.
    ///
    /// TO SEE THIS RED: in [`H2BlockConverter::call`], join the pairs with `; ` in
    /// one field.
    #[test]
    fn each_cookie_has_a_field_of_its_own() {
        let cookies = |message: &str| -> Vec<String> {
            let fields = converted_head(message).into_iter();
            fields
                .filter(|(name, _)| name == b"cookie")
                .map(|(_, value)| String::from_utf8(value).unwrap())
                .collect()
        };
        assert_eq!(
            cookies(
                "GET / HTTP/1.1\r\nHost: a\r\nCookie: a=1; b=2; c=x=y\r\nX-A: 1\r\nCookie: d=\r\n\r\n"
            ),
            ["a=1", "b=2", "c=x=y", "d="]
        );
        assert_eq!(cookies("GET / HTTP/1.1\r\nHost: a\r\n\r\n"), [""; 0]);

        let mut encoder = Encoder::new();
        let mut buf = vec![0u8; 64];
        let mut kawa = make_kawa(&mut buf, Kind::Request);
        for (key, val) in [(b"a", b"1"), (b"b", b"2"), (b"c", b"3")] {
            kawa.detached.jar.push_back(Pair {
                key: Store::Static(key),
                val: Store::Static(val),
            });
        }
        kawa.detached.jar[1].elide();
        kawa.blocks.push_back(Block::Cookies);
        queue_header_end(&mut kawa);
        events_of(&mut new_pass(16384), &mut encoder, &mut kawa, 65535);
        let cookie = |value: &[u8]| (b"cookie".to_vec(), value.to_vec());
        assert_eq!(
            decoded(&take_out_frames(&mut kawa)),
            [cookie(b"a=1"), cookie(b"c=3")]
        );
    }

    /// `Store::Empty` as the value of a field is an empty value.
    #[test]
    fn a_field_without_a_value_is_written_empty() {
        let mut encoder = Encoder::new();
        let mut conv = test_converter(&mut encoder);
        let mut buf = vec![0u8; 64];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        queue_header_end(&mut kawa);
        let pair = Pair {
            key: Store::Static(b"x-a"),
            val: Store::Empty,
        };
        assert!(conv.call(Block::Header(pair), &mut kawa));
        let mut fields = Vec::new();
        Decoder::new()
            .decode_with_cb(&conv.out, |name, value| {
                fields.push((name.to_vec(), value.to_vec()));
            })
            .expect("the block decodes");
        assert_eq!(fields, [(b"x-a".to_vec(), Vec::new())]);
    }

    /// The length that an HTTP/1.1 backend puts in a 1xx or a 204 is not written
    /// (RFC 9110 §8.6). A 304 keeps its own, which is that of a 200 (§15.4.5).
    ///
    /// curl refused the whole response for the length of a 1xx before it:
    /// `Invalid HTTP header field was received: [...] name: [content-length]`.
    ///
    /// TO SEE THIS RED: in `H2BlockConverter::call`, delete the call to
    /// `drop_content_length`, or make it for a 304 too.
    #[test]
    fn a_1xx_and_a_204_are_written_without_a_length() {
        let mut encoder = Encoder::new();
        let mut decoder = Decoder::new();
        for (status, keeps_length) in [
            ("100", false),
            ("103", false),
            ("199", false),
            ("200", true),
            ("204", false),
            ("205", true),
            ("304", true),
        ] {
            let head =
                format!("HTTP/1.1 {status} X\r\nX-A: 1\r\nCONTENT-length: 0\r\nX-B: 2\r\n\r\n");
            let mut buf = vec![0u8; 256];
            let mut kawa = make_kawa(&mut buf, Kind::Response);
            kawa.storage.space()[..head.len()].copy_from_slice(head.as_bytes());
            kawa.storage.fill(head.len());
            h1::parse(&mut kawa, &mut h1::NoCallbacks);
            assert!(kawa.is_terminated(), "{head}");
            events_of(&mut new_pass(16384), &mut encoder, &mut kawa, 65535);

            let mut read = Vec::new();
            decoder
                .decode_with_cb(&take_out_frames(&mut kawa)[0].2, |name, value| {
                    read.push((name.to_vec(), value.to_vec()));
                })
                .expect("the block decodes");
            let mut fields = vec![
                (":status", status),
                ("x-a", "1"),
                ("content-length", "0"),
                ("x-b", "2"),
            ];
            fields.retain(|(name, _)| keeps_length || *name != "content-length");
            let bytes = |text: &str| text.as_bytes().to_vec();
            let expected: Vec<_> = fields
                .iter()
                .map(|(name, value)| (bytes(name), bytes(value)))
                .collect();
            assert_eq!(read, expected, "{status}");
        }
    }

    /// A frame size no peer may announce must not reach the converter. If one
    /// does, a message still ends: cut to 0 byte, it never would.
    #[test]
    fn a_frame_size_out_of_range_still_ends_a_message() {
        let mut encoder = Encoder::new();
        let mut pass = new_pass(0);
        let mut buf = vec![0u8; 64];
        let mut kawa = make_kawa(&mut buf, Kind::Response);
        kawa.blocks.push_back(header(b"x-a", b"1"));
        queue_header_end(&mut kawa);
        kawa.blocks.push_back(Block::Chunk(Chunk {
            data: Store::Static(b"abc"),
        }));
        let events = events_of(&mut pass, &mut encoder, &mut kawa, 10);
        let count = |wanted| events.iter().filter(|event| **event == wanted).count();
        assert_eq!(count(ConverterEvent::HeadersFrame), 1);
        assert_eq!(count(ConverterEvent::DataFrame), 3);
        assert!(kawa.blocks.is_empty(), "nothing is left to send");
        assert!(
            take_out_frames(&mut kawa)
                .iter()
                .all(|(_, _, payload)| payload.len() == 1),
            "a frame carries one byte at least"
        );

        // The length of a frame has 24 bits.
        let converter = new_pass(usize::MAX).converter(&mut encoder, 1, 0, false, 0);
        assert_eq!(converter.max_frame_size, 16_777_215);
        let mut header = [0; parser::FRAME_HEADER_SIZE];
        let frame = FrameHeader {
            payload_len: converter.max_frame_size as u32,
            frame_type: FrameType::Data,
            flags: 0,
            stream_id: 1,
        };
        assert!(gen_frame_header(&mut header, &frame).is_ok());
        assert_eq!(header[..3], [0xff; 3]);
    }

    /// [`H2ConverterPass::reclaim`] appends the events of a message to those
    /// of the ones before it, and takes their allocation back for the next.
    #[test]
    fn reclaim_appends_the_events_and_keeps_their_allocation() {
        let mut encoder = Encoder::new();
        let mut pass = new_pass(16384);
        let mut events = vec![ConverterEvent::InvalidFieldName];

        let mut converter = pass.converter(&mut encoder, 1, 100, false, 0);
        converter.events.push(ConverterEvent::HeadersFrame);
        converter.events.push(ConverterEvent::DataFrame);
        converter.window = 60;
        let capacity = converter.events.capacity();
        assert_eq!(pass.reclaim(converter, &mut events), 60);

        assert_eq!(
            events,
            [
                ConverterEvent::InvalidFieldName,
                ConverterEvent::HeadersFrame,
                ConverterEvent::DataFrame,
            ]
        );
        assert!(pass.events.is_empty(), "nothing is told twice");
        assert_eq!(pass.events.capacity(), capacity);
    }
}
