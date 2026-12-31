//! HPACK-owned state for [`super::h2::ConnectionH2`].
//!
//! Groups the connection-level HPACK codec pair (RFC 7541) and their
//! reusable scratch buffers behind a narrow, closed API. `ConnectionH2`
//! still owns a single [`HpackState`] field, so ownership does not split —
//! but every field here is private to this module, so nothing outside
//! `hpack_state.rs` can reach the raw [`super::hpack::Decoder`]/`Encoder` or
//! the scratch `Vec`s directly; every access goes through an accessor
//! declared here.
//!
//! This is a pure relocation of fields that previously lived directly on
//! `ConnectionH2` (`decoder`, `encoder`, `converter_buf`, `lowercase_buf`,
//! `cookie_buf`) — no behaviour change. See `h2.rs`'s call sites
//! (constructor, the two SETTINGS table-size-adjustment paths, the
//! `write_streams` converter borrow, and the scratch-buffer reclaim logic)
//! for how they're used.
//!
//! The three scratch buffers and the codec pair are acquired from the
//! connection's [`super::buffer_source::BufferSource`] rather than allocated
//! here, which is what puts this module's state under the same ownership
//! contract as the wire buffers instead of leaving it to the global
//! allocator. [`HpackState::new`] is fallible for that reason: a source that
//! refuses refuses the whole connection, on the same path as a refused
//! stream-0 buffer. What the source does *not* reach is documented on the
//! trait — the codec's own tables and Huffman scratch buffer, and growth of a
//! buffer already handed over.
//!
//! The pass-ordering buffer `priorities_buf` arrived here with that
//! relocation and left again with the scheduler extraction: it holds
//! priority-sorted stream ids, never HPACK bytes, and now lives on
//! [`super::h2_scheduler::H2Scheduler`] with the decision that fills it.

/// The connection-level HPACK decoder/encoder pair plus their reusable
/// scratch buffers.
pub(super) struct HpackState {
    decoder: crate::protocol::mux::hpack::Decoder,
    encoder: crate::protocol::mux::hpack::Encoder,
    /// Reusable buffer for HPACK-encoded headers in the H2 block converter.
    converter_buf: Vec<u8>,
    /// Reusable buffer for lowercasing header keys in the H2 block converter.
    lowercase_buf: Vec<u8>,
    /// Reusable buffer for assembling cookie values in the H2 block converter.
    cookie_buf: Vec<u8>,
}

impl HpackState {
    /// Builds the decoder/encoder pair and the scratch buffers for a new
    /// connection, drawing all three buffers from `buffers`.
    ///
    /// `header_table_size` is `local_settings.settings_header_table_size` —
    /// RFC 7541 §4.2 requires the decoder enforce it as the upper bound for
    /// dynamic table size updates from the peer.
    ///
    /// Returns `None` when the source refuses a scratch buffer. The codec
    /// pair allocates nothing when built — its tables and scratch buffer grow
    /// on first use — so a refusal costs no codec allocation either.
    pub(super) fn new(
        buffers: &mut dyn super::buffer_source::BufferSource,
        header_table_size: usize,
    ) -> Option<Self> {
        let converter_buf = buffers.scratch()?;
        let lowercase_buf = buffers.scratch()?;
        let cookie_buf = buffers.scratch()?;
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        decoder.set_max_allowed_table_size(header_table_size);
        Some(HpackState {
            decoder,
            encoder: crate::protocol::mux::hpack::Encoder::new(),
            converter_buf,
            lowercase_buf,
            cookie_buf,
        })
    }

    pub(super) fn decoder_mut(&mut self) -> &mut crate::protocol::mux::hpack::Decoder {
        &mut self.decoder
    }

    pub(super) fn encoder_mut(&mut self) -> &mut crate::protocol::mux::hpack::Encoder {
        &mut self.encoder
    }

    /// RFC 7541 §4.2: sync the decoder's max allowed table size with what we
    /// advertised.
    pub(super) fn set_decoder_max_allowed_table_size(&mut self, size: usize) {
        self.decoder.set_max_allowed_table_size(size);
    }

    /// RFC 7541 §4.2: cap the encoder's dynamic table to the peer-advertised
    /// (and locally capped) `SETTINGS_HEADER_TABLE_SIZE`, and record the change
    /// so the next header block opens with the smallest size reached since the
    /// previous block, then this one — see
    /// `Encoder::encode_size_updates_into`
    /// (`crates/kawa/src/protocol/h2/hpack/encoder.rs`).
    pub(super) fn set_encoder_max_table_size(&mut self, size: usize) {
        self.encoder.change_max_table_size(size);
    }

    /// Empty the encoder's dynamic table after a block it encoded was
    /// dropped unsent, and answer the maximum size the next block must
    /// signal after a `0` — see `Encoder::reset_table`
    /// (`crates/kawa/src/protocol/h2/hpack/encoder.rs`).
    pub(super) fn reset_encoder_table(&mut self) -> usize {
        self.encoder.reset_table()
    }

    /// Takes ownership of the converter scratch buffer, leaving an empty
    /// `Vec` in its place — mirrors the pre-move `std::mem::take(&mut
    /// self.converter_buf)` call sites.
    pub(super) fn take_converter_buf(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.converter_buf)
    }

    pub(super) fn take_lowercase_buf(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.lowercase_buf)
    }

    pub(super) fn take_cookie_buf(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.cookie_buf)
    }

    /// Returns a buffer taken via [`Self::take_converter_buf`] once the
    /// borrow that needed it (the `H2BlockConverter`) is done with it.
    pub(super) fn put_converter_buf(&mut self, buf: Vec<u8>) {
        self.converter_buf = buf;
    }

    pub(super) fn put_lowercase_buf(&mut self, buf: Vec<u8>) {
        self.lowercase_buf = buf;
    }

    pub(super) fn put_cookie_buf(&mut self, buf: Vec<u8>) {
        self.cookie_buf = buf;
    }

    /// Shrink reusable converter buffers when they grow beyond 16 KB to avoid
    /// holding memory after a burst of large headers.
    pub(super) fn shrink_converter_buffers(&mut self) {
        if self.converter_buf.capacity() > 16_384 {
            self.converter_buf.shrink_to(4096);
        }
        if self.lowercase_buf.capacity() > 16_384 {
            self.lowercase_buf.shrink_to(4096);
        }
        if self.cookie_buf.capacity() > 16_384 {
            self.cookie_buf.shrink_to(4096);
        }
    }

    /// Quiet-time reclaim of every scratch buffer, the HPACK decoder's
    /// Huffman scratch included, once it holds 4x
    /// `retain_size`. Called from `cancel_timed_out_streams`, which only runs
    /// on a session idle long enough to risk timing out a stream — see that
    /// call site for why this is the right place to reclaim a high-water-mark
    /// buffer. The scheduler's own order buffer is reclaimed beside this call
    /// by [`super::h2_scheduler::H2Scheduler::reclaim_idle_buffer`].
    pub(super) fn reclaim_idle_buffers(&mut self, retain_size: usize) {
        if self.converter_buf.capacity() > retain_size * 4 {
            self.converter_buf.shrink_to(retain_size);
        }
        if self.lowercase_buf.capacity() > retain_size * 4 {
            self.lowercase_buf.shrink_to(retain_size);
        }
        if self.cookie_buf.capacity() > retain_size * 4 {
            self.cookie_buf.shrink_to(retain_size);
        }
        self.decoder.shrink_scratch(retain_size * 4);
    }
}

#[cfg(test)]
mod tests {
    use kawa::{
        Block, BlockConverter, Buffer, Kawa, Kind, Pair, SliceBuffer, StatusLine, Store,
        h2::hpack::{Decoder, DecoderError, DynamicTable, encode_integer},
    };

    use super::HpackState;
    use crate::protocol::mux::{buffer_source::PoolBufferSource, converter::H2ConverterPass};

    type Field = (Vec<u8>, Vec<u8>);

    fn decode(decoder: &mut Decoder, block: &[u8]) -> Result<Vec<Field>, DecoderError> {
        let mut fields = Vec::new();
        decoder.decode_with_cb(block, |name, value| {
            fields.push((name.into_owned(), value.into_owned()));
        })?;
        Ok(fields)
    }

    fn entries(table: &DynamicTable) -> Vec<Field> {
        table
            .iter()
            .map(|(name, value)| (name.to_vec(), value.to_vec()))
            .collect()
    }

    fn size_updates(sizes: &[usize]) -> Vec<u8> {
        let mut expected = Vec::new();
        for &size in sizes {
            encode_integer(size, 5, 0x20, &mut expected);
        }
        expected
    }

    /// Issue #1622 on the path the H2 connection takes, with only the calls
    /// `ConnectionH2::handle_settings_frame` and `ConnectionH2::write_streams`
    /// (`crates/proto/src/protocol/mux/h2.rs`) make: `HpackState::set_encoder_max_table_size`
    /// per SETTINGS, the last size mirrored into an `H2ConverterPass`, and one
    /// `H2BlockConverter` encoding the next response block.
    ///
    /// To SEE THIS RED: restore `HpackState::set_encoder_max_table_size` to
    /// `Encoder::set_max_table_size` and `emit_pending_size_update_if_new_block`
    /// to the single `encode_integer` it made. The block opens with 4096 alone
    /// and the decoder keeps the first response's entry.
    #[test]
    fn the_h2_converter_signals_the_smallest_table_size_first() {
        let mut source = PoolBufferSource::new(std::rc::Weak::new());
        let mut hpack = HpackState::new(&mut source, 4096).expect("scratch buffers");
        let mut decoder = Decoder::new();
        decoder.set_max_allowed_table_size(4096);

        let mut respond = |hpack: &mut HpackState, pending: Option<u32>, name: &'static [u8]| {
            let mut pass = H2ConverterPass::new(
                16384,
                b"https",
                false,
                hpack.take_converter_buf(),
                hpack.take_lowercase_buf(),
                hpack.take_cookie_buf(),
                pending,
            );
            let mut storage = vec![0u8; 1024];
            let mut kawa = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut storage)));
            kawa.detached.status_line = StatusLine::Response {
                version: kawa::Version::V20,
                code: 200,
                status: Store::Static(b"200"),
                reason: Store::Static(b"OK"),
            };
            // The closing flags are queued, as the converter requires before it
            // encodes a field block; the block is read from `out` before them.
            kawa.blocks.push_back(Block::Flags(kawa::Flags {
                end_body: false,
                end_chunk: false,
                end_header: true,
                end_stream: true,
            }));
            let mut converter = pass.converter(hpack.encoder_mut(), 1, 65535, false, 0);
            assert!(converter.call(Block::StatusLine, &mut kawa));
            assert!(converter.call(
                Block::Header(Pair {
                    key: Store::Static(name),
                    val: Store::Static(b"sozu"),
                }),
                &mut kawa,
            ));
            let block = converter.out.clone();
            pass.reclaim(converter, &mut Vec::new());
            assert_eq!(pass.size_update_emitted(), pending.is_some());
            let (out, lowercase, cookie) = pass.into_buffers();
            hpack.put_converter_buf(out);
            hpack.put_lowercase_buf(lowercase);
            hpack.put_cookie_buf(cookie);
            let decoded = decode(&mut decoder, &block).expect("the response block decodes");
            assert_eq!(decoded[1], (name.to_vec(), b"sozu".to_vec()));
            (block, entries(decoder.table()))
        };

        let (_, peer_table) = respond(&mut hpack, None, b"x-first");
        assert_eq!(peer_table.len(), 1, "the first response fills the table");

        // Two SETTINGS before the next block, as `handle_settings_frame` applies
        // them: the connection's mirror ends up holding the last size only.
        hpack.set_encoder_max_table_size(0);
        hpack.set_encoder_max_table_size(4096);
        let (block, peer_table) = respond(&mut hpack, Some(4096), b"x-second");
        assert!(
            block.starts_with(&size_updates(&[0, 4096])),
            "the block opens with 0, then 4096: {block:02x?}"
        );
        assert_eq!(
            peer_table,
            entries(hpack.encoder_mut().table()),
            "the peer's decoder holds what our encoder holds"
        );
        assert_eq!(peer_table.len(), 1);
    }
}
