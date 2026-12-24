//! Helpers shared between the H1 and H2 multiplexers.
//!
//! Both protocol state machines have converged on a handful of small
//! routines that operate on SocketHandler and StreamState in the same way.
//! Keeping them here prevents drift between the two write paths.
//!
//! That co-location is load-bearing for TLS close_notify ordering.
//! `ConnectionH1::close` and `ConnectionH2::close` both reach
//! `drain_tls_close_notify`, which emits close_notify once and then keeps
//! flushing rustls until the socket stops wanting a write, before the
//! underlying TCP socket is shut down. A per-protocol copy is how one of
//! the two drifts back to a single write attempt, which leaves a partial
//! TLS record in flight whenever the kernel send buffer is full — the
//! client reports that as a TLS decode error or an unexpected eof. The
//! drain loop and its round cap are documented on the helper itself.

use std::time::Instant;

use kawa::AsBuffer;

use crate::{
    protocol::http::editor::{HeaderEditMode, HeaderEditSnapshot},
    socket::{SocketHandler, SocketResult},
};

use super::Stream;

/// Most request bytes a lingering close reads and discards before it closes
/// anyway (RFC 9112 §9.6).
///
/// The drain exists so that the client's in-flight body does not make the
/// kernel answer the close with a reset, which destroys any part of the
/// response the client has not read yet. 4 MiB is the default ceiling of
/// Linux's send-buffer autotuning (`net.ipv4.tcp_wmem`), so it covers what a
/// client can already have queued when it sees the FIN, while bounding the
/// work one connection can make sozu do after its response.
pub(super) const LINGER_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Wall-clock bound of the lingering close that follows a final GOAWAY
/// carrying an error code (a protocol violation, a flood). Never longer than
/// the graceful bound: the deadline is the smaller of this and the listener's
/// `request_timeout`, fixed when the linger is decided and not moved by what
/// the client sends.
///
/// That linger exists only so the GOAWAY reaches the client: a close with the
/// client's frames unread makes the kernel answer with a reset, which drops
/// the GOAWAY still queued in the socket (sozu-proxy/sozu#1861). By the time
/// the drain starts the GOAWAY and `close_notify` are already handed to the
/// kernel and the write side is shut down, so the drain only has to keep the
/// receive queue empty while the client reads them: a few round trips, which
/// one second covers even on an intercontinental path (~300 ms RTT), while
/// costing a misbehaving peer's slot and buffer at most a tenth of the
/// default 10 s `request_timeout`.
pub(super) const ERROR_GOAWAY_LINGER_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(1);

/// Most bytes the lingering close after an error GOAWAY reads and discards
/// before it closes anyway.
///
/// Sōzu sets no `SO_RCVBUF` on a frontend socket, so a connection starts with
/// Linux's default receive buffer, `net.ipv4.tcp_rmem[1]` = 128 KiB, and
/// autotuning only grows it while the reader keeps up — which stops at the
/// final GOAWAY, when reading does. 256 KiB is that default buffer, what
/// can already be queued when the drain starts, plus as much again arriving
/// before the client reads the GOAWAY. A peer that sends more is still
/// sending regardless of the GOAWAY, and the reset it then gets is its own.
pub(super) const ERROR_GOAWAY_LINGER_MAX_BYTES: usize = 256 * 1024;

const _: () = assert!(
    ERROR_GOAWAY_LINGER_MAX_BYTES <= LINGER_MAX_BYTES,
    "the error-GOAWAY linger reads no more than a graceful one"
);

/// Size of one lingering read. A stack buffer: the drain allocates nothing.
pub(super) const LINGER_READ_CHUNK: usize = 16 * 1024;

/// Lingering close of a frontend that closes while its client may still be
/// sending: an H1 connection whose request was not received whole when its
/// response ended (RFC 9112 §9.6), or an H2 connection after its final
/// GOAWAY (RFC 9113 §6.8 leaves the peer free to send until it reads it) —
/// under [`ERROR_GOAWAY_LINGER_TIMEOUT`] and [`ERROR_GOAWAY_LINGER_MAX_BYTES`]
/// when that GOAWAY carries an error code.
///
/// Closing a socket whose receive queue still holds data, or that receives
/// data after the close, makes the kernel send a reset, and a reset discards
/// whatever part of the response is still queued. So the close is staged:
/// the write side is shut down once the response and any TLS `close_notify`
/// are flushed, then the rest of the request is read and dropped until the
/// client closes, [`LINGER_MAX_BYTES`] are read, or the deadline passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Linger {
    /// The connection closes without draining.
    Off,
    /// The close is decided but something is still to flush (the H1
    /// response's TLS `close_notify`, or the H2 final GOAWAY's): once it is
    /// out, shut the write side down and start draining.
    Pending { deadline: Instant },
    /// The write side is shut down; the rest of the request is being read
    /// and dropped.
    Draining { deadline: Instant, remaining: usize },
}

/// What one [`drain_discard`] pass decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LingerRead {
    /// The socket has nothing more for now: wait for the next READABLE.
    Wait,
    /// The client closed, the read failed, or the byte budget is spent.
    Close,
}

/// Read and drop what a lingering frontend's client still sends, from the raw
/// socket — also under TLS: after `close_notify` nothing the client sends is
/// decrypted, only dropped. Reads into a stack buffer until `WouldBlock`
/// ([`LingerRead::Wait`]), the client's EOF, an error, or `remaining` reaches
/// zero ([`LingerRead::Close`]); `remaining` is decremented by every byte
/// read, and `on_read` is told each read's size.
pub(super) fn drain_discard(
    socket: &mio::net::TcpStream,
    remaining: &mut usize,
    mut on_read: impl FnMut(usize),
) -> LingerRead {
    use std::io::{ErrorKind, Read};
    let mut buf = [0u8; LINGER_READ_CHUNK];
    let mut socket = socket;
    loop {
        if *remaining == 0 {
            return LingerRead::Close;
        }
        let len = (*remaining).min(buf.len());
        match socket.read(&mut buf[..len]) {
            Ok(0) => return LingerRead::Close,
            Ok(size) => {
                debug_assert!(size <= *remaining, "a read never exceeds its buffer");
                *remaining -= size;
                on_read(size);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => return LingerRead::Wait,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return LingerRead::Close,
        }
    }
}

/// Decision returned by [`end_stream_decision`] for the server-side end-of-stream path.
///
/// Both H1 and H2 must take the same action when a server-side stream ends, based
/// on whether the request was already partially consumed and whether the backend
/// has produced a forwardable response. Centralising the decision here keeps the
/// two protocols from drifting (e.g. H1 used to send 503 where H2 sent 502 for
/// "backend closed before any response").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EndStreamAction {
    /// Backend already produced a fully terminated response — finish forwarding
    /// it and mark the stream `Unlinked`.
    ForwardTerminated,
    /// Backend produced a partial response that the caller cannot finish (no
    /// keep-alive AND no Content-Length); mark the response terminated so the
    /// converter emits a final DATA frame with END_STREAM.
    CloseDelimited,
    /// Backend produced a partial response and went away mid-response: the
    /// connection is keep-alive (or otherwise expected to terminate cleanly),
    /// or the response already failed (Error phase, e.g. a body truncated by
    /// the backend close) after some of it reached the client. The caller must
    /// forcefully terminate with an internal error: RST_STREAM on H2, a
    /// connection close on H1.
    ForwardUnterminated,
    /// No response is available and the request was already partially consumed,
    /// so retrying is unsafe — send the given default status (502 Bad Gateway).
    /// Also chosen for a request an H2 backend encoded and did not send
    /// ([`Stream::front_bound_to_backend`]): it cannot be sent elsewhere.
    SendDefault(u16),
    /// No response is available and the request is untouched, so the caller may
    /// link the stream to a fresh backend and retry.
    Reconnect,
    /// No response is available and the request WAS written, but it went onto a
    /// reused keep-alive upstream whose peer had already closed it, and the
    /// whole request is still buffered: the caller may queue the captured bytes
    /// back onto the front kawa and link the stream to a fresh backend.
    ///
    /// Distinct from [`Self::Reconnect`] because the caller has extra work to
    /// do — `Stream::queue_upstream_replay` — before the stream can be linked.
    /// See `Stream::can_replay_on_fresh_upstream` for the boundary and its
    /// sources (sozu-proxy/sozu#1442).
    ReplayOnFreshBackend,
}

/// Compute the canonical end-of-stream decision for a server-side stream.
///
/// Mirrors the H1 and H2 server end-of-stream logic so both protocols agree on
/// the outcome (in particular, "backend closed without response" is normalised
/// to **502 Bad Gateway**).
pub(super) fn end_stream_decision(stream: &Stream) -> EndStreamAction {
    if stream.back.is_main_phase() {
        if stream.back.is_terminated() {
            EndStreamAction::ForwardTerminated
        } else if !stream.context.keep_alive_backend {
            EndStreamAction::CloseDelimited
        } else {
            EndStreamAction::ForwardUnterminated
        }
    } else if stream.back.consumed
        && (stream.back.is_error() || (stream.back.is_initial() && !stream.back.out.is_empty()))
    {
        // The response failed after part of it was already handed to the
        // client (`Kawa::consume` sets `consumed` from the H1 write path and
        // the H2 converter). A default answer would clear the kawa and follow
        // those bytes as a second response: an H1 client would read it as body
        // bytes, an H2 client as DATA of the stream it already has HEADERS
        // for. End the stream in error instead (sozu-proxy/sozu#1633).
        //
        // An initial kawa with bytes queued is the same case for an interim
        // head: its start has left, its rest is still in `out`, and the head
        // that came behind it was refused ([`reopen_behind_interim_head`]).
        EndStreamAction::ForwardUnterminated
    } else if stream.front.consumed {
        // The request reached the upstream. That is only replayable in the
        // stale-keep-alive case: no response byte was received, the method is
        // idempotent so re-issuing is permitted (RFC 9110 §9.2.2), and the
        // bytes were captured for exactly this. Every other shape stays 502.
        if stream.can_replay_on_fresh_upstream() {
            EndStreamAction::ReplayOnFreshBackend
        } else {
            EndStreamAction::SendDefault(502)
        }
    } else if stream.front_bound_to_backend {
        // Nothing reached the backend, but an H2 backend encoded the request:
        // `front.out` holds frames bound to that connection's stream id and
        // HPACK encoder, and the blocks they came from are gone. Linking it
        // to another backend would send those frames there, where they decode
        // against another table (sozu-proxy/sozu#1632); it cannot be encoded
        // again either. An H1 backend's output never sets the flag, so its
        // untouched requests keep `Reconnect`.
        debug_assert!(
            !stream.front.out.is_empty(),
            "a request bound to a backend holds that backend's unsent frames"
        );
        EndStreamAction::SendDefault(502)
    } else {
        EndStreamAction::Reconnect
    }
}

/// [`end_stream_decision`] for an H2 frontend.
///
/// A backend lost behind an interim head the client has not taken owes the
/// response. An H1 frontend forwards the head and closes, which tells its
/// client that nothing follows (`crates/lib/src/protocol/mux/LIFECYCLE.md`,
/// §8.4). An H2 connection stays open, so the stream must end: with a 502 in
/// place of the head, or with RST_STREAM once part of the head has left.
pub(super) fn h2_end_stream_decision(stream: &Stream) -> EndStreamAction {
    match end_stream_decision(stream) {
        EndStreamAction::ForwardTerminated if holds_interim_head(&stream.back) => {
            if stream.back.consumed {
                EndStreamAction::ForwardUnterminated
            } else {
                EndStreamAction::SendDefault(502)
            }
        }
        decision => decision,
    }
}

/// Drain rustls's pending TLS output before the underlying TCP socket is
/// shut down. A single write attempt is insufficient when the kernel send
/// buffer is full (common during large-response transfers): without this
/// drain loop, a partial TLS record can be left in-flight, producing
/// "TLS decode error / unexpected eof" on the client side.
///
/// Emits close_notify the first time it is called for a given session
/// (tracked by the caller's `close_notify_sent` flag) and then attempts
/// up to `MAX_DRAIN_ROUNDS` empty-vectored writes to flush rustls.
///
/// Returns `(tls_still_pending, drain_rounds)` so the caller can log or
/// react to an incomplete drain.
pub(crate) fn drain_tls_close_notify<S: SocketHandler>(
    socket: &mut S,
    close_notify_sent: &mut bool,
) -> (bool, u32) {
    const MAX_DRAIN_ROUNDS: u32 = 16;
    if !*close_notify_sent {
        socket.socket_close();
        *close_notify_sent = true;
    }
    let mut drain_rounds = 0;
    while socket.socket_wants_write() && drain_rounds < MAX_DRAIN_ROUNDS {
        let (_size, status) = socket.socket_write_vectored(&[]);
        drain_rounds += 1;
        match status {
            SocketResult::WouldBlock | SocketResult::Error | SocketResult::Closed => break,
            SocketResult::Continue => {}
        }
    }
    (socket.socket_wants_write(), drain_rounds)
}

/// Whether `kawa` holds the head of an interim (1xx) response.
///
/// Such a head ends as a message of its own, so [`kawa::Kawa::is_terminated`]
/// holds for it while the response it announces is still to come (RFC 9110
/// §15.2). Whoever asks whether a response is over must ask this too. A 101
/// is final: the connection switches protocol behind it.
pub(super) fn holds_interim_head<T: AsBuffer>(kawa: &kawa::Kawa<T>) -> bool {
    matches!(
        kawa.detached.status_line,
        kawa::StatusLine::Response {
            code: 100 | 102..=199,
            ..
        }
    )
}

/// Whether `kawa` holds a response the backend sent whole: terminated, and
/// not an interim head the response is still to follow
/// ([`holds_interim_head`]).
pub(super) fn holds_whole_response<T: AsBuffer>(kawa: &kawa::Kawa<T>) -> bool {
    kawa.is_terminated() && !holds_interim_head(kawa)
}

/// Whether the final head of the response `kawa` is for is still to come:
/// nothing decoded yet, or an interim head only.
pub(super) fn awaits_final_head<T: AsBuffer>(kawa: &kawa::Kawa<T>) -> bool {
    kawa.is_initial() || holds_interim_head(kawa)
}

/// Whether an H1 backend sent more behind an interim head the client has not
/// taken yet.
///
/// kawa parses nothing past that head, so the bytes, which may be the whole
/// response, wait in the buffer for the head to leave and `kawa` to be
/// cleared. Until then the backend owes nothing: its close, or its timeout,
/// must not discard them. Bytes left in the middle of the head itself are not
/// behind it: the backend owes their end.
pub(super) fn holds_bytes_behind_interim_head<T: AsBuffer>(kawa: &kawa::Kawa<T>) -> bool {
    kawa.is_terminated() && holds_interim_head(kawa) && !kawa.storage.unparsed_data().is_empty()
}

/// Make room in `kawa` for the response that follows an interim head the
/// client has not taken yet, and answer whether there was one.
///
/// Called for an H2 backend only. Its connection carries other streams and is
/// read on while the client stalls, so the final HEADERS can arrive first,
/// and must be decoded for the HPACK table of the connection to stay right.
/// What an H1 backend sends there waits in the buffer
/// ([`holds_bytes_behind_interim_head`]).
///
/// An interim head already encoded for the client stays queued, and the
/// response is encoded behind it. One that is not is dropped: `kawa` holds a
/// single status line, and a client about to receive the response needs no
/// interim one (RFC 9110 §15.2). When what follows is not the response but
/// another interim head, a dropped `100 Continue` comes back in its place
/// ([`requeue_continue`]). The two can be there together, when a second
/// interim head came behind the first. Both converters encode a head whole,
/// so `blocks` never holds the rest of a head `out` starts.
pub(super) fn reopen_behind_interim_head<T: AsBuffer>(kawa: &mut kawa::Kawa<T>) -> bool {
    if !kawa.is_terminated() || !holds_interim_head(kawa) {
        return false;
    }
    debug_assert!(
        kawa.blocks.is_empty() || matches!(kawa.blocks[0], kawa::Block::StatusLine),
        "an interim head is dropped whole"
    );
    // `Kawa::clear`, but for what is queued and for `consumed`, which says
    // whether the client has part of it.
    let out = std::mem::take(&mut kawa.out);
    let consumed = kawa.consumed;
    kawa.clear();
    if out.is_empty() && !consumed {
        kawa.storage.clear();
    }
    kawa.out = out;
    kawa.consumed = consumed;
    debug_assert!(
        kawa.is_initial() && kawa.blocks.is_empty(),
        "a reopened response waits for its status line with no block queued"
    );
    true
}

/// Whether `kawa` holds a `100 Continue` the client has nothing of yet, not
/// even encoded.
///
/// It is the one interim head a client may wait for, before it sends the body
/// its backend waits for in turn (RFC 9110 §10.1.1), so no other interim head
/// may take its place: see [`requeue_continue`].
pub(super) fn holds_unencoded_continue<T: AsBuffer>(kawa: &kawa::Kawa<T>) -> bool {
    kawa.is_terminated()
        && !kawa.blocks.is_empty()
        && matches!(
            kawa.detached.status_line,
            kawa::StatusLine::Response { code: 100, .. }
        )
}

/// Put a `100 Continue` back in place of the interim head `kawa` holds, which
/// took the place of one ([`holds_unencoded_continue`]).
///
/// A 100 says nothing but its status, so nothing had to be kept of the first.
pub(super) fn requeue_continue<T: AsBuffer>(kawa: &mut kawa::Kawa<T>) {
    let reopened = reopen_behind_interim_head(kawa);
    debug_assert!(reopened, "a 100 takes the place of an interim head only");
    kawa.detached.status_line = kawa::StatusLine::Response {
        version: kawa::Version::V20,
        code: 100,
        status: kawa::Store::Static(b"100"),
        reason: kawa::Store::Static(b"Continue"),
    };
    kawa.push_block(kawa::Block::StatusLine);
    kawa.push_block(kawa::Block::Flags(kawa::Flags {
        end_body: false,
        end_chunk: false,
        end_header: true,
        end_stream: false,
    }));
    kawa.parsing_phase = kawa::ParsingPhase::Terminated;
    debug_assert!(
        holds_unencoded_continue(kawa),
        "the client is still to get its 100"
    );
}

/// Run the response header edits routing stashed for this request on the
/// response head waiting in `kawa`, if there is one.
///
/// They are drained by the head of the response, so it carries them exactly
/// once. A backend may send any number of interim (1xx) heads first (RFC
/// 9110 §15.2), and each goes through the same write path. An interim head
/// is stripped of the headers the edits remove or replace, since a header
/// the operator hides stays hidden, but takes none of the ones they add, and
/// leaves the edits in place: spent on a 103, they decorated the 103 and the
/// response went out without them.
///
/// Without a head in `blocks` there is nothing to edit yet: the edits are
/// there as soon as the request is routed, and the write path may run before
/// the backend has answered.
pub(super) fn edit_response_head<T: AsBuffer>(
    kawa: &mut kawa::Kawa<T>,
    edits: &mut Vec<HeaderEditSnapshot>,
) {
    if edits.is_empty() || end_of_headers_index(kawa).is_none() {
        return;
    }
    if holds_interim_head(kawa) {
        drop_edited_headers(kawa, edits);
        debug_assert!(!edits.is_empty(), "an interim head must leave the edits");
    } else {
        apply_response_header_edits(kawa, &std::mem::take(edits));
        debug_assert!(edits.is_empty(), "the final head must drain the edits");
    }
}

/// Apply per-frontend response-side header edits to a response kawa
/// just before [`kawa::Kawa::prepare`] runs. Mirrors the request-side
/// pass that `Router::route_from_request` runs against the front kawa
/// at routing time. Each edit's [`HeaderEditMode`] selects the action:
///
/// - [`HeaderEditMode::Append`] with a non-empty `val` → append the
///   header before the `end_header` flag block.
/// - [`HeaderEditMode::Append`] with an empty `val` → fall back to the
///   legacy delete encoding (HAProxy `del-header` parity).
/// - [`HeaderEditMode::SetIfAbsent`] → append the header only when no
///   non-elided header with the same name already exists on the
///   response (RFC 6797 §6.1 single-`Strict-Transport-Security`
///   requirement, generalised to any operator-supplied
///   set-only-when-missing edit). The presence check runs against the
///   pre-edit response state, so a `SetIfAbsent` does NOT race against
///   a sibling `Set` (or empty-`val` Append) issued in the same batch.
/// - [`HeaderEditMode::Set`] → remove every existing header with the
///   matching name from `kawa.blocks`, then append the new value.
///   Used by typed policies that want to override a backend-supplied
///   header unconditionally (e.g. HSTS with
///   `force_replace_backend = true`).
///
/// Both H1 and H2 emission paths funnel through here so the on-wire
/// header set stays consistent.
pub(super) fn apply_response_header_edits<T: AsBuffer>(
    kawa: &mut kawa::Kawa<T>,
    edits: &[HeaderEditSnapshot],
) {
    use kawa::{Block, Pair, Store};

    if edits.is_empty() {
        return;
    }

    // Snapshot the lowercased header names already present on the
    // response BEFORE any edit runs. Used by `SetIfAbsent` to honour
    // upstream-supplied headers (e.g. backend already sent its own
    // `Strict-Transport-Security`) without racing against a sibling
    // `Set` edit in the same batch.
    //
    // Skip the scan when the batch contains no `SetIfAbsent` entry —
    // `Append` and `Set` never consult `existing_keys`, so the
    // common operator-defined response-header path (Append-only)
    // pays zero allocation overhead.
    let needs_existing_snapshot = edits
        .iter()
        .any(|e| matches!(e.mode, HeaderEditMode::SetIfAbsent));
    let existing_keys: Vec<Vec<u8>> = if needs_existing_snapshot {
        let buf = kawa.storage.buffer();
        kawa.blocks
            .iter()
            .filter_map(|block| {
                if let Block::Header(Pair { key, val: _ }) = block {
                    // Skip elided headers — see `Store::Empty` note below
                    // in the retain pass for the panic rationale.
                    if matches!(key, Store::Empty) {
                        None
                    } else {
                        Some(key.data(buf).iter().map(u8::to_ascii_lowercase).collect())
                    }
                } else {
                    None
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    drop_edited_headers(kawa, edits);

    let end_header_idx = end_of_headers_index(kawa);

    let mut to_insert: Vec<Block> = Vec::new();
    for edit in edits {
        match edit.mode {
            // Empty-`val` Append is the legacy delete shape — the
            // retain pass above already removed any matching headers.
            HeaderEditMode::Append if edit.val.is_empty() => continue,
            HeaderEditMode::Append => {}
            HeaderEditMode::SetIfAbsent => {
                let key_lower: Vec<u8> = edit.key.iter().map(u8::to_ascii_lowercase).collect();
                if existing_keys
                    .iter()
                    .any(|k| k.as_slice() == key_lower.as_slice())
                {
                    // Upstream already supplied this header — honour
                    // the operator's "set only when missing" intent and
                    // skip the insert (RFC 6797 §6.1).
                    continue;
                }
            }
            // `Set` is delete-then-insert: the retain pass above has
            // already dropped any pre-existing header with the same
            // name, and this branch falls through to the insert below
            // unconditionally (no presence check).
            HeaderEditMode::Set => {}
        }
        to_insert.push(Block::Header(Pair {
            key: Store::from_slice(&edit.key),
            val: Store::from_slice(&edit.val),
        }));
    }
    if !to_insert.is_empty() {
        // Insert each edit one position deeper than the previous so we
        // preserve operator order at the wire. `insert_at` points at the
        // existing `Block::Flags { end_header: true }` (or
        // `kawa.blocks.len()` when absent); each successive insert pushes
        // that anchor right by one — the `+ offset` keeps the flag block
        // (and any post-headers blocks) trailing the new entries even
        // when elided headers sit between them.
        let insert_at = end_header_idx.unwrap_or(kawa.blocks.len());
        for (offset, block) in to_insert.into_iter().enumerate() {
            kawa.blocks.insert(insert_at + offset, block);
        }
    }
}

/// Remove from `kawa` every header the edits delete, or replace with a value
/// of their own.
fn drop_edited_headers<T: AsBuffer>(kawa: &mut kawa::Kawa<T>, edits: &[HeaderEditSnapshot]) {
    use kawa::{Block, Pair, Store};

    let keys_to_drop: Vec<Vec<u8>> = edits
        .iter()
        .filter(|e| {
            // Explicit `Set` (delete-then-insert in one entry) OR legacy
            // empty-`val` Append (delete encoding preserved for callers
            // still using the implicit shape).
            matches!(e.mode, HeaderEditMode::Set)
                || (matches!(e.mode, HeaderEditMode::Append) && e.val.is_empty())
        })
        .map(|e| e.key.iter().map(u8::to_ascii_lowercase).collect())
        .collect();
    if !keys_to_drop.is_empty() {
        let buf = kawa.storage.buffer();
        kawa.blocks.retain(|block| {
            if let Block::Header(Pair { key, val: _ }) = block {
                // Skip elided headers — kawa's earlier passes (HPACK
                // decoder, H1 header parser) rewrite headers they want to
                // suppress to `Pair { key: Store::Empty, val: Store::Empty }`
                // rather than removing them in-place. Calling `.data()` on
                // `Store::Empty` panics in `kawa-0.6.8/src/storage/repr.rs`
                // (the impl unwraps a `None` slice). Pinning this guard
                // explicitly until kawa changes its policy.
                if matches!(key, Store::Empty) {
                    return true;
                }
                // Both `keys_to_drop` and `key_lower` are already
                // ASCII-lowercased, so a byte-equality compare is enough;
                // a second `compare_no_case` pass would just refold
                // bytes that are already canonical.
                let key_lower: Vec<u8> = key.data(buf).iter().map(u8::to_ascii_lowercase).collect();
                !keys_to_drop
                    .iter()
                    .any(|k| k.as_slice() == key_lower.as_slice())
            } else {
                true
            }
        });
    }
}

/// Locate the `Block::Flags { end_header: true }` block in `kawa.blocks`.
///
/// Both the request-side rewrite helper (`mux::router`) and the
/// response-side edit helper above use this anchor as the insertion
/// point for new header blocks: anything after the end-of-headers flag
/// is body / chunks / trailers and must NOT receive a Header block. A
/// shared helper keeps the predicate canonical so a future change to
/// `kawa::Flags` (e.g. adding fields) only needs touching once.
pub(super) fn end_of_headers_index<T: AsBuffer>(kawa: &kawa::Kawa<T>) -> Option<usize> {
    kawa.blocks.iter().position(|b| {
        matches!(
            b,
            kawa::Block::Flags(kawa::Flags {
                end_header: true,
                ..
            })
        )
    })
}

#[cfg(test)]
mod tests {
    use super::{
        apply_response_header_edits, awaits_final_head, edit_response_head,
        holds_bytes_behind_interim_head, holds_interim_head, holds_unencoded_continue,
        holds_whole_response, reopen_behind_interim_head, requeue_continue,
    };
    use crate::protocol::http::editor::{HeaderEditMode, HeaderEditSnapshot};
    use kawa::{
        AsBuffer, Block, Buffer, Flags, Kawa, Kind, Pair, SliceBuffer, StatusLine, Store, Version,
    };

    fn make_kawa<'a>(buf: &'a mut [u8]) -> Kawa<SliceBuffer<'a>> {
        Kawa::new(Kind::Response, Buffer::new(SliceBuffer(buf)))
    }

    fn pretty_blocks<T: AsBuffer>(kawa: &Kawa<T>) -> Vec<(Vec<u8>, Vec<u8>)> {
        let buf = kawa.storage.buffer();
        kawa.blocks
            .iter()
            .filter_map(|b| {
                if let Block::Header(Pair { key, val }) = b {
                    if matches!(key, Store::Empty) {
                        Some((b"<elided>".to_vec(), b"".to_vec()))
                    } else {
                        Some((key.data(buf).to_vec(), val.data(buf).to_vec()))
                    }
                } else {
                    None
                }
            })
            .collect()
    }

    fn edit(key: &str, val: &str, mode: HeaderEditMode) -> HeaderEditSnapshot {
        HeaderEditSnapshot {
            key: key.as_bytes().to_vec(),
            val: val.as_bytes().to_vec(),
            mode,
        }
    }

    /// The headers of `head` once `edits` have run on it, as the client reads
    /// them.
    fn edited(head: &str, edits: &mut Vec<HeaderEditSnapshot>) -> Vec<String> {
        let mut buf = [0; 512];
        let mut kawa = make_kawa(&mut buf);
        kawa.storage.space()[..head.len()].copy_from_slice(head.as_bytes());
        kawa.storage.fill(head.len());
        kawa::h1::parse(&mut kawa, &mut kawa::h1::NoCallbacks);
        edit_response_head(&mut kawa, edits);
        pretty_blocks(&kawa)
            .into_iter()
            .map(|(key, val)| {
                format!(
                    "{}: {}",
                    String::from_utf8_lossy(&key),
                    String::from_utf8_lossy(&val)
                )
            })
            .collect()
    }

    /// Parse `head` behind what `kawa` already holds.
    fn parse_into<T: AsBuffer>(kawa: &mut Kawa<T>, head: &str) {
        kawa.storage.space()[..head.len()].copy_from_slice(head.as_bytes());
        kawa.storage.fill(head.len());
        kawa::h1::parse(kawa, &mut kawa::h1::NoCallbacks);
    }

    /// What `kawa` has queued for the client, as the socket would take it.
    fn queued<T: AsBuffer>(kawa: &mut Kawa<T>) -> String {
        kawa.prepare(&mut kawa::h1::BlockConverter);
        let bytes = kawa
            .as_io_slice()
            .iter()
            .flat_map(|slice| slice.to_vec())
            .collect::<Vec<_>>();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    const EARLY_HINTS: &str = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\n";
    const NO_CONTENT: &str = "HTTP/1.1 204 No Content\r\nX-Final: 1\r\n\r\n";

    /// An interim head ends as a message of its own, but only a final one is
    /// the response. A 101 is final.
    #[test]
    fn an_interim_head_is_not_a_whole_response() {
        for (status, interim) in [
            (100, true),
            (101, false),
            (102, true),
            (103, true),
            (199, true),
            (200, false),
            (204, false),
        ] {
            let mut buf = [0; 128];
            let mut kawa = make_kawa(&mut buf);
            assert!(!holds_interim_head(&kawa) && !holds_whole_response(&kawa));
            parse_into(
                &mut kawa,
                &format!("HTTP/1.1 {status} Any\r\nContent-Length: 0\r\n\r\n"),
            );
            assert!(kawa.is_terminated(), "{status}");
            assert_eq!(holds_interim_head(&kawa), interim, "{status}");
            assert_eq!(holds_whole_response(&kawa), !interim, "{status}");
        }
    }

    /// The response follows an interim head already encoded for the client,
    /// whether or not the client has taken part of it, and replaces one that
    /// is not, a second one behind the first included. Nothing else makes
    /// room for another head.
    #[test]
    fn a_response_goes_behind_an_encoded_interim_head_and_replaces_any_other() {
        for (encoded, taken, again) in [
            (false, 0, false),
            (true, 0, false),
            (true, 9, false),
            (false, 0, true),
            (true, 0, true),
            (true, 9, true),
            (true, EARLY_HINTS.len(), true),
        ] {
            let mut buf = [0; 256];
            let mut kawa = make_kawa(&mut buf);
            parse_into(&mut kawa, EARLY_HINTS);
            if encoded {
                assert_eq!(queued(&mut kawa), EARLY_HINTS);
                kawa.consume(taken);
            }
            assert!(reopen_behind_interim_head(&mut kawa));
            assert!(kawa.is_initial());
            assert_eq!(kawa.consumed, taken > 0, "the client's part is not lost");
            if again {
                parse_into(&mut kawa, "HTTP/1.1 102 Processing\r\nX-A: b\r\n\r\n");
                assert!(reopen_behind_interim_head(&mut kawa), "a second one");
                assert!(kawa.is_initial() && kawa.blocks.is_empty());
                assert_eq!(kawa.consumed, taken > 0);
            }
            parse_into(&mut kawa, NO_CONTENT);
            assert!(holds_whole_response(&kawa));
            assert!(
                !reopen_behind_interim_head(&mut kawa),
                "a second response never follows the first"
            );
            let expected = if encoded {
                format!("{}{NO_CONTENT}", &EARLY_HINTS[taken..])
            } else {
                NO_CONTENT.to_owned()
            };
            assert_eq!(
                queued(&mut kawa),
                expected,
                "encoded={encoded} taken={taken} again={again}"
            );
        }
        let mut buf = [0; 128];
        let mut kawa = make_kawa(&mut buf);
        assert!(!reopen_behind_interim_head(&mut kawa), "no head at all");
        parse_into(&mut kawa, "HTTP/1.1 103 Early Hints\r\nLink: ");
        assert!(!reopen_behind_interim_head(&mut kawa), "a head in parts");
    }

    /// A client may wait for a 100 before it sends its body, and for no other
    /// interim head: one that is not encoded yet takes the place of the head
    /// that dropped it, behind what is already on its way.
    #[test]
    fn a_continue_outlives_the_interim_heads_behind_it() {
        const CONTINUE: &str = "HTTP/1.1 100 Continue\r\n\r\n";
        for encoded in [false, true] {
            let mut buf = [0; 256];
            let mut kawa = make_kawa(&mut buf);
            if encoded {
                parse_into(&mut kawa, EARLY_HINTS);
                assert!(!holds_unencoded_continue(&kawa), "a 103 can be dropped");
                assert_eq!(queued(&mut kawa), EARLY_HINTS);
                assert!(reopen_behind_interim_head(&mut kawa));
            }
            parse_into(&mut kawa, CONTINUE);
            assert!(holds_unencoded_continue(&kawa));
            for _ in 0..2 {
                assert!(reopen_behind_interim_head(&mut kawa));
                assert!(!holds_unencoded_continue(&kawa));
                parse_into(&mut kawa, EARLY_HINTS);
                requeue_continue(&mut kawa);
                assert!(holds_unencoded_continue(&kawa) && holds_interim_head(&kawa));
            }
            let on_its_way = if encoded { EARLY_HINTS } else { "" };
            assert_eq!(queued(&mut kawa), format!("{on_its_way}{CONTINUE}"));
            assert!(!holds_unencoded_continue(&kawa), "it is on its way too");
        }
        let mut buf = [0; 256];
        let mut kawa = make_kawa(&mut buf);
        parse_into(&mut kawa, NO_CONTENT);
        assert!(!holds_unencoded_continue(&kawa));
    }

    /// What an H1 backend sends behind an interim head waits in the buffer:
    /// it is not parsed, and it is what keeps the backend from being closed
    /// or timed out.
    #[test]
    fn bytes_behind_an_interim_head_are_held_until_it_leaves() {
        let mut buf = [0; 256];
        let mut kawa = make_kawa(&mut buf);
        assert!(awaits_final_head(&kawa));
        parse_into(&mut kawa, EARLY_HINTS);
        assert!(awaits_final_head(&kawa) && !holds_bytes_behind_interim_head(&kawa));
        parse_into(&mut kawa, NO_CONTENT);
        assert!(holds_interim_head(&kawa) && holds_bytes_behind_interim_head(&kawa));

        assert_eq!(queued(&mut kawa), EARLY_HINTS);
        kawa.consume(EARLY_HINTS.len());
        kawa.clear();
        parse_into(&mut kawa, "");
        assert!(holds_whole_response(&kawa) && !awaits_final_head(&kawa));
        assert!(!holds_bytes_behind_interim_head(&kawa));
        assert_eq!(queued(&mut kawa), NO_CONTENT);

        // A head received in part keeps no backend: the client waits for it.
        let mut buf = [0; 256];
        let mut kawa = make_kawa(&mut buf);
        parse_into(&mut kawa, "HTTP/1.1 103 Early Hints\r\nLink: </a");
        assert!(holds_interim_head(&kawa) && !kawa.storage.unparsed_data().is_empty());
        assert!(!holds_bytes_behind_interim_head(&kawa));
    }

    /// The edits that add a header wait for the response, whatever the number
    /// of interim heads before it, and run on it once. Those that remove or
    /// replace one run on every head.
    #[test]
    fn response_edits_wait_for_the_final_head_but_hide_headers_on_every_one() {
        let edits = [
            edit(
                "strict-transport-security",
                "max-age=1",
                HeaderEditMode::SetIfAbsent,
            ),
            edit("x-added", "yes", HeaderEditMode::Append),
            edit("x-hidden", "", HeaderEditMode::Append),
            edit("x-replaced", "ours", HeaderEditMode::Set),
        ];
        let backend = "X-Hidden: secret\r\nX-Replaced: theirs\r\nX-Kept: a\r\n\r\n";
        for status in [101, 200, 204, 304, 503] {
            let mut stash = edits.to_vec();
            for interim in [100, 102, 103, 199] {
                assert_eq!(
                    edited(&format!("HTTP/1.1 {interim} Wait\r\n{backend}"), &mut stash),
                    ["X-Kept: a"],
                    "{interim}"
                );
                assert_eq!(stash.len(), edits.len(), "{interim} spent the edits");
            }
            assert_eq!(
                edited(&format!("HTTP/1.1 {status} Done\r\n{backend}"), &mut stash),
                [
                    "X-Kept: a",
                    "strict-transport-security: max-age=1",
                    "x-added: yes",
                    "x-replaced: ours",
                ],
                "{status}"
            );
            assert!(stash.is_empty(), "{status} left edits for a second pass");
        }
    }

    /// The write path can run between the routing of a request, which stashes
    /// the edits, and the first byte of its response. Edits run then would
    /// leave alone, ahead of any status line.
    #[test]
    fn response_edits_wait_for_a_whole_head() {
        for received in ["", "HTTP/1.1 200 OK\r\nX-Kept: a\r\n"] {
            let mut stash = vec![edit("x-added", "yes", HeaderEditMode::Append)];
            let headers = edited(received, &mut stash);
            assert!(!headers.iter().any(|header| header.starts_with("x-added")));
            assert_eq!(stash.len(), 1, "{received:?} spent the edits");
        }
    }

    /// Insertion offset arithmetic: when the response already carries
    /// elided headers (kawa marks suppressed headers as `Store::Empty`
    /// instead of removing them), inserting two new headers must keep
    /// them contiguous AND keep the `end_header` flag block trailing.
    #[test]
    fn test_response_edit_offsets_with_elided_headers() {
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.detached.status_line = StatusLine::Response {
            version: Version::V11,
            code: 200,
            status: Store::Static(b"200"),
            reason: Store::Static(b"OK"),
        };
        // Pre-populate with a real header, an elided header (suppressed
        // by an earlier kawa pass), another real header, and finally the
        // end-of-headers flag block.
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"server"),
            val: Store::Static(b"sozu"),
        }));
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Empty,
            val: Store::Empty,
        }));
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"content-length"),
            val: Store::Static(b"3"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[
                HeaderEditSnapshot {
                    key: b"x-frame-options".to_vec(),
                    val: b"DENY".to_vec(),
                    mode: HeaderEditMode::Append,
                },
                HeaderEditSnapshot {
                    key: b"x-content-type-options".to_vec(),
                    val: b"nosniff".to_vec(),
                    mode: HeaderEditMode::Append,
                },
            ],
        );

        let names: Vec<Vec<u8>> = pretty_blocks(&kawa).into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            names,
            vec![
                b"server".to_vec(),
                b"<elided>".to_vec(),
                b"content-length".to_vec(),
                b"x-frame-options".to_vec(),
                b"x-content-type-options".to_vec(),
            ],
            "new headers must land in order, between the last real header and the end-of-headers flag"
        );

        // The end-of-headers flag must still be the final block.
        assert!(
            matches!(
                kawa.blocks.back(),
                Some(Block::Flags(Flags {
                    end_header: true,
                    ..
                }))
            ),
            "end_header flag must remain the last block"
        );
    }

    /// Delete-by-name with elided headers around the target: the elided
    /// blocks must survive the retain pass (their `key.data()` would
    /// panic) and the targeted header must be dropped.
    #[test]
    fn test_response_edit_delete_skips_elided_blocks() {
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Empty,
            val: Store::Empty,
        }));
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"x-internal"),
            val: Store::Static(b"secret"),
        }));
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Empty,
            val: Store::Empty,
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[HeaderEditSnapshot {
                key: b"X-Internal".to_vec(),
                val: Vec::new(),
                mode: HeaderEditMode::Append,
            }],
        );

        let names: Vec<Vec<u8>> = pretty_blocks(&kawa).into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            names,
            vec![b"<elided>".to_vec(), b"<elided>".to_vec()],
            "x-internal must be dropped; elided blocks must survive the retain pass"
        );
    }

    /// Delete-then-set: the helper applies all deletes first, then
    /// inserts the non-empty edits. Two edits with the same key
    /// (one delete, one set) effectively replace the value.
    #[test]
    fn test_response_edit_delete_then_set_replaces() {
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"cache-control"),
            val: Store::Static(b"public"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[
                HeaderEditSnapshot {
                    key: b"Cache-Control".to_vec(),
                    val: Vec::new(),
                    mode: HeaderEditMode::Append,
                },
                HeaderEditSnapshot {
                    key: b"Cache-Control".to_vec(),
                    val: b"no-store".to_vec(),
                    mode: HeaderEditMode::Append,
                },
            ],
        );

        let pairs = pretty_blocks(&kawa);
        assert_eq!(pairs.len(), 1, "only the replacement header must remain");
        assert_eq!(pairs[0].0, b"Cache-Control");
        assert_eq!(pairs[0].1, b"no-store");
    }

    /// `SetIfAbsent` MUST NOT add a second header when the upstream
    /// response already carries one with the same name. This is the
    /// HSTS-on-listener-default contract: if the backend already
    /// emitted its own `Strict-Transport-Security`, the operator's
    /// listener-default policy steps aside (RFC 6797 §6.1).
    #[test]
    fn test_response_edit_set_if_absent_skips_when_present() {
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"strict-transport-security"),
            val: Store::Static(b"max-age=12345"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[HeaderEditSnapshot {
                key: b"strict-transport-security".to_vec(),
                val: b"max-age=31536000".to_vec(),
                mode: HeaderEditMode::SetIfAbsent,
            }],
        );

        let pairs = pretty_blocks(&kawa);
        assert_eq!(
            pairs.len(),
            1,
            "SetIfAbsent must not duplicate an existing header"
        );
        assert_eq!(pairs[0].0, b"strict-transport-security");
        assert_eq!(
            pairs[0].1, b"max-age=12345",
            "the upstream-supplied STS value must be preserved unchanged"
        );
    }

    /// `SetIfAbsent` MUST insert the new header when no upstream
    /// header with the same name is present. The new entry lands
    /// before the end-of-headers flag (same insertion point as a
    /// regular `Append`).
    #[test]
    fn test_response_edit_set_if_absent_inserts_when_absent() {
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"server"),
            val: Store::Static(b"sozu"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[HeaderEditSnapshot {
                key: b"strict-transport-security".to_vec(),
                val: b"max-age=31536000".to_vec(),
                mode: HeaderEditMode::SetIfAbsent,
            }],
        );

        let pairs = pretty_blocks(&kawa);
        assert_eq!(
            pairs.len(),
            2,
            "SetIfAbsent must insert exactly one new header when absent"
        );
        assert_eq!(pairs[0].0, b"server");
        assert_eq!(pairs[1].0, b"strict-transport-security");
        assert_eq!(pairs[1].1, b"max-age=31536000");

        // The end-of-headers flag must remain the final block.
        assert!(
            matches!(
                kawa.blocks.back(),
                Some(Block::Flags(Flags {
                    end_header: true,
                    ..
                }))
            ),
            "end_header flag must remain the last block"
        );
    }

    #[test]
    fn test_response_edit_set_replaces_existing_header() {
        // `HeaderEditMode::Set` is delete-then-insert: a pre-existing
        // header with the matching name (case-insensitive) must be
        // dropped, and the new value inserted exactly once.
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"Strict-Transport-Security"),
            val: Store::Static(b"max-age=300"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[HeaderEditSnapshot {
                key: b"strict-transport-security".to_vec(),
                val: b"max-age=31536000; includeSubDomains".to_vec(),
                mode: HeaderEditMode::Set,
            }],
        );

        let pairs = pretty_blocks(&kawa);
        assert_eq!(
            pairs.len(),
            1,
            "Set must drop the pre-existing header and insert exactly one"
        );
        assert_eq!(pairs[0].0, b"strict-transport-security");
        assert_eq!(pairs[0].1, b"max-age=31536000; includeSubDomains");
    }

    #[test]
    fn test_response_edit_set_inserts_when_absent() {
        // `Set` with no pre-existing header must still insert the new
        // value (the retain pass is a no-op when nothing matches).
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"server"),
            val: Store::Static(b"sozu"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[HeaderEditSnapshot {
                key: b"strict-transport-security".to_vec(),
                val: b"max-age=31536000".to_vec(),
                mode: HeaderEditMode::Set,
            }],
        );

        let pairs = pretty_blocks(&kawa);
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].0, b"server");
        assert_eq!(pairs[1].0, b"strict-transport-security");
        assert_eq!(pairs[1].1, b"max-age=31536000");
    }

    /// `end_stream_decision` on a response already in the Error phase: once
    /// part of it was handed to the client (`consumed`), a default answer
    /// would follow those bytes as a second response, so the stream ends in
    /// error. Before any byte left, a clean 502 is still the answer.
    ///
    /// Red on `d5161919`, which answered `SendDefault(502)` in both cases, so
    /// a 502 was written into the body of a truncated 200
    /// (sozu-proxy/sozu#1633).
    #[test]
    fn an_errored_response_already_handed_to_the_client_is_not_replaced() {
        use std::{cell::RefCell, rc::Rc};

        use rusty_ulid::Ulid;

        use super::{EndStreamAction, end_stream_decision};
        use crate::{pool::Pool, protocol::mux::test_support::test_context};

        let pool = Rc::new(RefCell::new(Pool::with_capacity(4, 8, 16384)));
        let mut context = test_context(&pool);
        let id = context
            .create_stream(Ulid::generate(), 1 << 16)
            .expect("the test pool must hand out stream buffers");
        let stream = &mut context.streams[id];
        stream.front.consumed = true;
        stream
            .back
            .parsing_phase
            .error(kawa::ParsingErrorKind::Processing {
                message: "INTERNAL_ERROR",
            });
        assert_eq!(
            end_stream_decision(stream),
            EndStreamAction::SendDefault(502),
            "nothing of the response left yet: a clean 502 replaces it"
        );
        stream.back.consumed = true;
        assert_eq!(
            end_stream_decision(stream),
            EndStreamAction::ForwardUnterminated,
            "part of the response left: it ends in error, never followed by a 502"
        );
    }
}
