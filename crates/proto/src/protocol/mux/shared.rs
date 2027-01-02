//! Helpers shared between the H1 and H2 multiplexers.
//!
//! Both protocol state machines have converged on a handful of small
//! routines that operate on `Transport` and `StreamState` in the same way.
//! Keeping them here prevents drift between the two write paths.
//!
//! That co-location is load-bearing for TLS close_notify ordering.
//! `H1Shell::close` and `H2Shell::close` both reach
//! `drain_tls_close_notify`, which emits close_notify once and then keeps
//! flushing rustls until the socket stops wanting a write, before the
//! underlying TCP socket is shut down. A per-protocol copy is how one of
//! the two drifts back to a single write attempt, which leaves a partial
//! TLS record in flight whenever the kernel send buffer is full — the
//! client reports that as a TLS decode error or an unexpected eof. The
//! drain loop and its round cap are documented on the helper itself.

use std::{
    cell::Cell,
    time::{Duration, Instant},
};

use kawa::response::holds_interim_head;
use sozu_command::ready::Ready;

use crate::{
    L7ListenerHandler, ListenerHandler, Readiness, Token,
    socket::{SocketResult, TransportProtocol},
    transport::Transport,
};

use super::{Context, Endpoint, GenericHttpStream, GlobalStreamId, Stream, memoized_rtt};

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
/// carrying an error code (a protocol violation, a flood), or the
/// GOAWAY(NO_ERROR) of a client that its idle timeout closes, which is owed no
/// answer either. Never longer than the graceful bound: the deadline is the
/// smaller of this and the listener's `request_timeout`, fixed when the linger
/// is decided and not moved by what the client sends.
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
pub(super) const ERROR_GOAWAY_LINGER_TIMEOUT: Duration = Duration::from_secs(1);

/// Most bytes the lingering close after an error GOAWAY, or after that of an idle
/// client, reads and discards before it closes anyway.
///
/// Sōzu sets no `SO_RCVBUF` on a frontend socket, so a connection starts with
/// Linux's default receive buffer, `net.ipv4.tcp_rmem[1]` = 128 KiB, and
/// autotuning only grows it while the reader keeps up — which stops at the
/// final GOAWAY, when reading does. 256 KiB is that default buffer, what
/// can already be queued when the drain starts, plus as much again arriving
/// before the client reads the GOAWAY. A peer that sends more is still
/// sending regardless of the GOAWAY, and the reset it then gets is its own.
pub(super) const ERROR_GOAWAY_LINGER_MAX_BYTES: usize = 256 * 1024;

/// Most bytes read and dropped at once from an HTTP/1.1 client whose session a
/// drain closes (`H1Shell::discard_unread_input`). As for an error GOAWAY, it is
/// twice what Linux's default receive buffer holds. A client that has more in
/// flight may still be reset: the worker does nothing else during this read, and
/// makes it for each token of each of its sessions.
pub(super) const LAST_READ_MAX_BYTES: usize = 256 * 1024;

const _: () = assert!(
    ERROR_GOAWAY_LINGER_MAX_BYTES <= LINGER_MAX_BYTES,
    "the error-GOAWAY linger reads no more than a graceful one"
);

/// Size of one lingering read. A stack buffer: the drain allocates nothing.
pub(super) const LINGER_READ_CHUNK: usize = 16 * 1024;

/// Lingering close of a frontend that closes while its client may still be
/// sending: an H1 connection whose request was not received whole when its
/// response ended or was cut, or was followed by another one (RFC 9112 §9.6),
/// or an H2 connection after its final GOAWAY (RFC 9113 §6.8 leaves the peer
/// free to send until it reads it) — under [`ERROR_GOAWAY_LINGER_TIMEOUT`] and
/// [`ERROR_GOAWAY_LINGER_MAX_BYTES`] when that GOAWAY carries an error code, or
/// ends an idle connection.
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

/// Whether nothing was announced on a connection that nobody has dealt with yet:
/// neither bytes, nor the end of its stream, nor an error.
pub(super) fn has_nothing_announced(readiness: &Readiness) -> bool {
    let event = readiness.event;
    !event.is_readable() && !event.is_hup() && !event.is_error() && !event.is_write_closed()
}

/// Record the end that a client over TLS says inside its stream.
///
/// It may send its `close_notify` alone, and keep its TCP connection open until it
/// has the one of Sōzu (RFC 5246 §7.2.1, RFC 8446 §6.1). The read that finds it
/// answers `Closed`, and no event comes with it: for the kernel, that record is
/// bytes like others. The HUP recorded here is the one that the kernel reports for
/// a client that half-closes, and the session goes on as it does for that one: what
/// is in flight leaves first (`Mux::frontend_exchange_in_flight`), then it closes.
pub(super) fn record_close_notify<S: Transport>(
    socket: &S,
    status: SocketResult,
    readiness: &mut Readiness,
) {
    if status == SocketResult::Closed && socket.protocol() != TransportProtocol::Tcp {
        readiness.event.insert(Ready::HUP);
    }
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
pub(super) fn drain_discard<S: Transport>(
    socket: &mut S,
    remaining: &mut usize,
    mut on_read: impl FnMut(usize),
) -> LingerRead {
    use std::io::ErrorKind;
    let mut buf = [0u8; LINGER_READ_CHUNK];
    loop {
        if *remaining == 0 {
            return LingerRead::Close;
        }
        let len = (*remaining).min(buf.len());
        match socket.raw_read(&mut buf[..len]) {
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

/// The error of a head that does not fit in the buffer. See
/// [`refuse_head_over_buffer`].
const HEAD_OVER_BUFFER: &str = "The head does not fit in the buffer";

/// Put a message in error when its head takes the whole buffer and is not whole.
///
/// The parser needs that head in one piece, and nothing of it is forwarded
/// before its end: no write makes room for the rest, which is never read. A
/// buffer that holds something else besides, such as the request before this
/// one, is shifted first, and one whose output is still to be written waits
/// for that write.
#[inline]
pub(super) fn refuse_head_over_buffer(kawa: &mut GenericHttpStream) {
    if kawa.is_main_phase() || kawa.is_error() || kawa.storage.available_space() > 0 {
        return;
    }
    kawa.make_room();
    if kawa.storage.available_space() == 0 && kawa.out.is_empty() {
        debug_assert_eq!(
            kawa.storage.data().len(),
            kawa.storage.capacity(),
            "a head is refused only when it has the buffer for itself"
        );
        kawa.parsing_phase.error(HEAD_OVER_BUFFER.into());
    }
}

/// Whether [`refuse_head_over_buffer`] refused this message.
pub(super) fn is_head_over_buffer(kawa: &GenericHttpStream) -> bool {
    matches!(
        kawa.parsing_phase,
        kawa::ParsingPhase::Error {
            kind: kawa::ParsingErrorKind::Processing {
                message: HEAD_OVER_BUFFER
            },
            ..
        }
    )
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
    /// Backend produced a partial response, was to close behind it (no
    /// keep-alive), and is gone without the EOF that would end it, which the
    /// read of an H1 backend acts upon: what was read of it is forwarded, and
    /// the response ends in error.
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
    /// ([`Stream::front_bound_to_backend`]): it cannot be sent elsewhere. And
    /// for one in error, which cannot be sent at all.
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
        // that came behind it was refused (`kawa::response::reopen_behind_interim_head`).
        EndStreamAction::ForwardUnterminated
    } else if stream.front.consumed {
        // The request reached the upstream. That is only replayable in the
        // stale-keep-alive case: no response byte was received, the method is
        // idempotent so re-issuing is permitted (RFC 9110 §9.2.2), and the
        // bytes were captured for exactly this. Every other shape stays 502.
        if stream.can_replay_on_fresh_upstream() {
            EndStreamAction::ReplayOnFreshBackend
        } else if is_head_over_buffer(&stream.back) {
            EndStreamAction::SendDefault(507)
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
    } else if stream.front.is_error() {
        // Nothing reached the backend either, and nothing can reach another
        // one: the request failed on its way out, and its blocks are gone
        // (`ConnectionH2::fail_request`).
        EndStreamAction::SendDefault(502)
    } else {
        EndStreamAction::Reconnect
    }
}

/// [`end_stream_decision`] for an H2 frontend.
///
/// A backend lost behind an interim head the client has not taken owes the
/// response. An H1 frontend forwards the head and closes, which tells its
/// client that nothing follows (`crates/proto/src/protocol/mux/LIFECYCLE.md`,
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
pub(crate) fn drain_tls_close_notify<S: Transport>(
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

/// The [`Endpoint`] a shell (`H1Shell`, `H2Shell`) hands its core: every call
/// forwards to `inner`, except [`Endpoint::local_rtt`], which the shell
/// answers from its own socket.
///
/// The core asks for the local round-trip time only when it logs a stream
/// (`ConnectionH1::handle_write`, `ConnectionH2::snapshot_rtts`), so the
/// `getsockopt(TCP_INFO)` happens then and only then, once per connection:
/// the first ask samples and stores into `sample`, every later one on the
/// connection reuses it. Built per core call from disjoint borrows of the
/// shell's fields, so the core never holds the socket. Issue #1590.
pub(super) struct ShellEndpoint<'a, E, Front> {
    inner: &'a mut E,
    socket: &'a Front,
    sample: &'a Cell<Option<Option<Duration>>>,
}

impl<'a, E, Front> ShellEndpoint<'a, E, Front> {
    pub(super) fn new(
        inner: &'a mut E,
        socket: &'a Front,
        sample: &'a Cell<Option<Option<Duration>>>,
    ) -> Self {
        ShellEndpoint {
            inner,
            socket,
            sample,
        }
    }
}

impl<E: Endpoint, Front: Transport> std::fmt::Debug for ShellEndpoint<'_, E, Front> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellEndpoint")
            .field("inner", &self.inner)
            .field("sample", &self.sample.get())
            .finish()
    }
}

impl<E: Endpoint, Front: Transport> Endpoint for ShellEndpoint<'_, E, Front> {
    fn readiness(&self, token: Token) -> &Readiness {
        self.inner.readiness(token)
    }
    fn readiness_mut(&mut self, token: Token) -> &mut Readiness {
        self.inner.readiness_mut(token)
    }
    fn peer_rtt(&self, token: Token) -> Option<Duration> {
        self.inner.peer_rtt(token)
    }
    fn local_rtt(&self) -> Option<Duration> {
        memoized_rtt(self.sample, self.socket)
    }
    fn is_http2(&self, token: Token) -> bool {
        self.inner.is_http2(token)
    }
    fn end_stream<L: ListenerHandler + L7ListenerHandler>(
        &mut self,
        token: Token,
        stream: GlobalStreamId,
        context: &mut Context<L>,
    ) {
        self.inner.end_stream(token, stream, context)
    }
    fn start_stream<L: ListenerHandler + L7ListenerHandler>(
        &mut self,
        token: Token,
        stream: GlobalStreamId,
        context: &mut Context<L>,
    ) -> bool {
        self.inner.start_stream(token, stream, context)
    }
}

#[cfg(test)]
mod tests {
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
