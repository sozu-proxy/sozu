//! The HTTP/2 converter of `kawa` ([`kawa::h2::converter`]), with Sōzu's
//! metrics and logs.
//!
//! `kawa` writes a message as frames without a word, and tells what it did as
//! [`ConverterEvent`]s. What an operator counts, and what an operator reads
//! under the `MUX-CONV` tag, is written here.

#[cfg(doc)]
use kawa::h2::converter::H2BlockConverter;
use kawa::h2::{
    converter::{self, ConverterEvent},
    hpack::Encoder,
    settings::MAX_HEADER_LIST_SIZE,
};
use sozu_command::logging::ansi_palette;

use crate::protocol::mux::{StreamId, h2::MetricEvent};

/// Module-level prefix used on every log line emitted from the H2 kawa
/// converter. Free-standing converter functions have no session in scope so
/// the single `MUX-CONV` label is used, colored bold bright-white (uniform
/// across every protocol) when the logger supports ANSI.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}MUX-CONV{reset}\t >>>", open = open, reset = reset)
    }};
}

/// [`converter::H2ConverterPass`] for one
/// [`super::h2::ConnectionH2::write_streams`] pass, which turns the events of
/// each stream into metric events and log lines.
///
/// [`H2BlockConverter`] borrows the HPACK encoder out of `HpackState`, and an
/// outstanding `&mut self.hpack` forecloses every `&self` / `&mut self` method
/// in the per-stream loop. So the converter is built for exactly ONE `prepare`
/// call, and this value holds what crosses from one call to the next.
pub struct H2ConverterPass {
    pass: converter::H2ConverterPass,
    /// `true` when the owning connection is a backend client
    /// (`Position::Client`), writing toward the upstream backend. Scopes the
    /// `backend.flow_control.paused` metric to that direction.
    position_is_client: bool,
    /// The events the pass of `kawa` gives back. [`Self::reclaim`] reads them
    /// in the converter first, so that their buffer goes from one stream to
    /// the next: this one stays empty and never allocates.
    metric_events: Vec<ConverterEvent>,
}

impl H2ConverterPass {
    /// Start a write pass. The three buffers come from the connection's
    /// `HpackState` pool and go back to it via [`Self::into_buffers`].
    pub fn new(
        max_frame_size: usize,
        scheme: &'static [u8],
        position_is_client: bool,
        out: Vec<u8>,
        lowercase_buf: Vec<u8>,
        cookie_buf: Vec<u8>,
        pending_table_size_update: Option<u32>,
    ) -> Self {
        Self {
            pass: converter::H2ConverterPass::new(
                max_frame_size,
                scheme,
                out,
                lowercase_buf,
                cookie_buf,
                pending_table_size_update,
            ),
            position_is_client,
            metric_events: Vec::new(),
        }
    }

    /// Build the converter for ONE `kawa.prepare` call. Pair every call with
    /// [`Self::reclaim`]: the pass is left holding empty buffers until then.
    pub fn converter<'a>(
        &mut self,
        encoder: &'a mut Encoder,
        stream_id: StreamId,
        window: i32,
        incremental_mode: bool,
        incremental_peer_count: usize,
    ) -> converter::H2BlockConverter<'a> {
        self.pass.converter(
            encoder,
            stream_id,
            window,
            incremental_mode,
            incremental_peer_count,
        )
    }

    /// Take the scratch and the RFC 7541 §6.3 signal back out of a converter
    /// built by [`Self::converter`], releasing its encoder borrow, log and
    /// count what it did, and return the window it has left. The caller's
    /// `consumed = window - remaining` is the flow-control debit for the
    /// stream it just prepared.
    pub fn reclaim(
        &mut self,
        mut converter: converter::H2BlockConverter<'_>,
        events: &mut Vec<MetricEvent>,
    ) -> i32 {
        let stream_id = converter.stream_id;
        for event in converter.events.drain(..) {
            log_event(&event, stream_id);
            count_event(&event, self.position_is_client, events);
        }
        let remaining = self.pass.reclaim(converter, &mut self.metric_events);
        debug_assert!(
            self.metric_events.is_empty(),
            "an event is counted once, for the stream it belongs to"
        );
        remaining
    }

    /// The RFC 7541 §6.3 signal the pass has not written into a header block
    /// yet: the one it started with when no block carried it, `None` once
    /// one did, or the table reset a dropped block re-armed. The connection
    /// takes it back as its pending signal when the pass ends.
    pub fn pending_table_size_update(&self) -> Option<u32> {
        self.pass.pending_table_size_update()
    }

    /// `true` once some stream in this pass actually wrote the
    /// dynamic-table-size-update prefix. Tests read it; the connection reads
    /// [`Self::pending_table_size_update`] instead, which also carries a
    /// reset re-armed after the prefix was written.
    #[cfg(test)]
    pub fn size_update_emitted(&self) -> bool {
        self.pass.size_update_emitted()
    }

    /// End the pass, handing the three reusable buffers back to the
    /// connection's `HpackState` pool in `(out, lowercase, cookie)` order.
    pub fn into_buffers(self) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        self.pass.into_buffers()
    }
}

/// Push the metric events `event` stands for.
fn count_event(event: &ConverterEvent, position_is_client: bool, events: &mut Vec<MetricEvent>) {
    match event {
        ConverterEvent::DataFrame => events.push(MetricEvent::DataFrameSent),
        ConverterEvent::HeadersFrame => events.push(MetricEvent::HeadersFrameSent),
        ConverterEvent::ContinuationFrame => events.push(MetricEvent::ContinuationFrameSent),
        ConverterEvent::WindowExhausted { .. } => {
            events.push(MetricEvent::FlowControlStall);
            if position_is_client {
                // Direction-scoped counterpart: the proxy → backend write was
                // paused because the backend's HTTP/2 receive window is empty.
                // There is no symmetric "resumed" emission — the next writable
                // cycle just succeeds when the backend acknowledges window
                // updates, so the stall metric is the only signal available
                // without plumbing an explicit boundary through the write
                // pass's flush.
                events.push(MetricEvent::BackendFlowControlPaused);
            }
        }
        ConverterEvent::FieldBlockTooLarge { .. } => {
            events.push(MetricEvent::HeadersRejectedBudgetOverrun);
        }
        ConverterEvent::FieldBlockCutShort
        | ConverterEvent::FieldBlockUnfinished { .. }
        | ConverterEvent::UnknownStatusLine
        | ConverterEvent::InvalidFieldName
        | ConverterEvent::InvalidFieldValue
        | ConverterEvent::FrameNotWritten(_) => {}
    }
}

/// Write the log line of `event`, if it has one.
fn log_event(event: &ConverterEvent, stream_id: StreamId) {
    match event {
        ConverterEvent::DataFrame
        | ConverterEvent::HeadersFrame
        | ConverterEvent::ContinuationFrame => {}
        ConverterEvent::WindowExhausted { window, pending } => trace!(
            "{} H2 flow control stall: stream={} connection_window={} pending_bytes={}",
            log_module_context!(),
            stream_id,
            window,
            pending
        ),
        ConverterEvent::FieldBlockTooLarge { len } => error!(
            "{} HPACK output buffer ({} bytes) exceeds MAX_HEADER_LIST_SIZE ({}), aborting header block",
            log_module_context!(),
            len,
            MAX_HEADER_LIST_SIZE
        ),
        ConverterEvent::FieldBlockCutShort => warn!(
            "{} H2BlockConverter: dropping a field block cut short before its end",
            log_module_context!()
        ),
        ConverterEvent::FieldBlockUnfinished { len } => error!(
            "{} H2BlockConverter finalize: out buffer not empty ({} bytes remaining), clearing",
            log_module_context!(),
            len
        ),
        ConverterEvent::UnknownStatusLine => error!(
            "{} status line must be Request or Response before H2 conversion",
            log_module_context!()
        ),
        ConverterEvent::InvalidFieldName => error!(
            "{} H1->H2 header name contains invalid characters, skipping",
            log_module_context!()
        ),
        ConverterEvent::InvalidFieldValue => error!(
            "{} H1->H2 header value contains invalid characters, skipping",
            log_module_context!()
        ),
        ConverterEvent::FrameNotWritten(error) => error!(
            "{} failed to serialize a frame of stream {}: {:?}",
            log_module_context!(),
            stream_id,
            error
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kawa::{
        AsBuffer, Block, Buffer, Chunk, Kawa, Kind, Store,
        h2::{hpack::Decoder, parser},
    };

    /// [`H2ConverterPass::reclaim`] hands the converter's metric events to the
    /// caller's outbox, and hands the emptied allocation back to the pass.
    ///
    /// Both halves matter and they fail differently. Losing the first loses
    /// every `h2.frames.tx.*` a write pass produced — silently, because a
    /// converter that emitted nothing and a drain that dropped everything are
    /// indistinguishable downstream. Losing the second turns a reusable buffer
    /// into a per-stream allocation on the write hot path, which nothing would
    /// report at all. The three scratch buffers beside it are reclaimed for
    /// exactly that reason; the events follow the same contract.
    ///
    /// To SEE THIS RED: delete the call to `count_event` from
    /// [`H2ConverterPass::reclaim`]. The first assertion fails with
    /// `left: 0, right: 2` — the pass swallowing what the converter produced.
    #[test]
    fn reclaim_hands_the_converter_events_out_and_the_allocation_back() {
        let mut encoder = Encoder::new();
        let mut pass = H2ConverterPass::new(
            16384,
            b"https",
            false,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        );

        let mut converter = pass.converter(&mut encoder, 1, 65535, false, 0);
        converter.events.push(ConverterEvent::DataFrame);
        converter.events.push(ConverterEvent::HeadersFrame);

        let mut events = Vec::new();
        pass.reclaim(converter, &mut events);

        assert_eq!(
            events.len(),
            2,
            "reclaim must move the converter's events into the caller's outbox"
        );
        assert_eq!(
            events,
            vec![MetricEvent::DataFrameSent, MetricEvent::HeadersFrameSent],
            "in order, and unchanged"
        );
        assert!(
            pass.metric_events.is_empty(),
            "the pass keeps the buffer empty between streams, exactly as it \
             keeps `out`, `lowercase_buf` and `cookie_buf`"
        );
        assert_eq!(
            pass.metric_events.capacity(),
            0,
            "one buffer per pass: the converter's own, which `kawa` lends again"
        );
    }

    /// Every converter event reaches its counter, and a stall counts as a
    /// paused backend only toward a backend.
    #[test]
    fn each_converter_event_has_its_metric() {
        let count = |event, position_is_client| {
            let mut events = Vec::new();
            count_event(&event, position_is_client, &mut events);
            events
        };
        for position_is_client in [false, true] {
            assert_eq!(
                count(ConverterEvent::ContinuationFrame, position_is_client),
                [MetricEvent::ContinuationFrameSent]
            );
            assert_eq!(
                count(
                    ConverterEvent::FieldBlockTooLarge { len: 1 },
                    position_is_client
                ),
                [MetricEvent::HeadersRejectedBudgetOverrun]
            );
            assert_eq!(
                count(ConverterEvent::InvalidFieldName, position_is_client),
                []
            );
        }
        let stall = ConverterEvent::WindowExhausted {
            window: 0,
            pending: 1,
        };
        assert_eq!(count(stall, false), [MetricEvent::FlowControlStall]);
        assert_eq!(
            count(stall, true),
            [
                MetricEvent::FlowControlStall,
                MetricEvent::BackendFlowControlPaused
            ]
        );
    }

    /// Every frame `kawa.out` holds, as `(type, flags, payload)`, then the
    /// queue consumed as if the socket took it all.
    fn take_out_frames<T: AsBuffer>(kawa: &mut Kawa<T>) -> Vec<(u8, u8, Vec<u8>)> {
        let mut wire = Vec::new();
        for block in &kawa.out {
            if let kawa::OutBlock::Store(store) = block {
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

    /// An H2 trailer block on a Content-Length-framed message still reaches an
    /// H2 peer: HEADERS with END_STREAM holding the fields, after the DATA.
    /// Only the H1 write path drops such a block
    /// (`ConnectionH1::drop_length_framed_trailers`, `h1.rs`), since HTTP/1.1
    /// carries trailers only with chunked coding; H2 frames them on their own.
    ///
    /// TO SEE THIS RED: drop the trailer fields of a length-framed message in
    /// `pkawa::handle_trailer`, or clear `end_header` on its closing flags.
    #[test]
    fn a_length_framed_trailer_block_reaches_an_h2_peer() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let checkout = pool
            .checkout()
            .expect("the test pool must hand out a buffer");
        let mut kawa: crate::protocol::mux::GenericHttpStream =
            Kawa::new(Kind::Request, Buffer::new(checkout));
        kawa.body_size = kawa::BodySize::Length(5);
        kawa.push_block(Block::Chunk(Chunk {
            data: Store::Static(b"hello"),
        }));
        let mut trailer = Vec::new();
        Encoder::new().encode_header_into((b"grpc-status", b"0"), &mut trailer);
        let result = crate::protocol::mux::pkawa::handle_trailer(
            &mut kawa,
            &trailer,
            true,
            &mut Decoder::new(),
            MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
            &mut Vec::new(),
        );
        assert!(result.is_ok(), "handle_trailer failed: {:?}", result.err());

        let mut encoder = Encoder::new();
        let mut pass = H2ConverterPass::new(
            16384,
            b"https",
            false,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        );
        let mut converter = pass.converter(&mut encoder, 1, 65535, false, 0);
        kawa.prepare(&mut converter);
        pass.reclaim(converter, &mut Vec::new());
        let frames = take_out_frames(&mut kawa);

        let mut peer = Decoder::new();
        type Fields = Vec<(Vec<u8>, Vec<u8>)>;
        let decoded: Vec<(u8, u8, Fields)> = frames
            .iter()
            .map(|(kind, flags, payload)| {
                let mut fields = Vec::new();
                if *kind == 0x1 {
                    peer.decode_with_cb(payload, |name, value| {
                        fields.push((name.into_owned(), value.into_owned()));
                    })
                    .expect("the trailer block decodes");
                }
                (*kind, *flags, fields)
            })
            .collect();
        assert_eq!(
            frames
                .first()
                .map(|(kind, flags, payload)| (*kind, *flags, payload.as_slice())),
            Some((0x0, 0, &b"hello"[..])),
            "the body goes first, without END_STREAM"
        );
        assert_eq!(
            decoded.get(1..),
            Some(
                &[(
                    0x1,
                    parser::FLAG_END_HEADERS | parser::FLAG_END_STREAM,
                    vec![(b"grpc-status".to_vec(), b"0".to_vec())],
                )][..]
            ),
            "then one HEADERS frame with END_STREAM holding the trailer field: {frames:?}"
        );
    }
}
