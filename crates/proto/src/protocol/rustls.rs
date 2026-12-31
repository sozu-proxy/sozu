//! Rustls handshake driver.
//!
//! Owns the per-session `rustls::ServerConnection` during the TLS
//! handshake: pumps `read_tls`/`write_tls`, surfaces handshake completion
//! to the parent state, and emits handshake-completion metrics. Cipher /
//! ALPN / SNI binding decisions live in `crates/proto/src/https.rs`; certificate
//! resolution and dynamic cert reload live in `crates/proto/src/tls.rs`.

use std::{
    cell::RefCell,
    io::{ErrorKind, Read, Write},
    net::SocketAddr,
    rc::Rc,
    time::Instant,
};

use rustls::{Error as RustlsError, ServerConnection};
use rusty_ulid::Ulid;
use sozu_command::{
    config::MAX_LOOP_ITERATIONS,
    logging::{LogContext, ansi_palette},
};

use crate::metrics::names;
use crate::{
    Readiness, Ready, SessionMetrics, SessionResult, StateResult, Token, clock,
    protocol::SessionState, socket::ShortReadProbe, timer::TimeoutContainer,
    transport::HttpsStream,
};

/// This macro is defined uniquely in this module to help the tracking of tls
/// issues inside Sōzu. When the logger emits to a TTY the protocol label is
/// bold bright-white (uniform across every protocol), the `Session` keyword is
/// light grey, attribute keys are gray and values are bright white. ANSI codes
/// are skipped when output goes to a file or otherwise non-colored sink. The
/// `[ulid - - -]` context prefix comes first to keep column alignment with
/// `MUX-*` and `SOCKET` logs.
macro_rules! log_context {
    ($self:expr) => {{
        let (open, reset, grey, gray, white) = ansi_palette();
        format!(
            "{gray}{ctx}{reset}\t{open}RUSTLS{reset}\t{grey}Session{reset}({gray}sni_bytes{reset}={white}{sni_bytes:?}{reset}, {gray}alpn_bytes{reset}={white}{alpn_bytes:?}{reset}, {gray}version{reset}={white}{version:?}{reset}, {gray}source{reset}={white}{source:?}{reset}, {gray}frontend{reset}={white}{frontend}{reset}, {gray}readiness{reset}={white}{readiness}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            ctx = $self.log_context(),
            sni_bytes = $self.session.server_name().map(str::len),
            alpn_bytes = $self.session.alpn_protocol().map(|bytes| bytes.len()),
            version = $self.session.protocol_version(),
            source = $self
                .peer_address
                .map(|addr| addr.to_string())
                .unwrap_or_else(|| "<none>".to_string()),
            frontend = $self.frontend_token.0,
            readiness = $self.frontend_readiness,
        )
    }};
}

/// Why [`handshake_read`] ended the handshake, handed back rather than logged
/// so [`TlsHandshake::readable`] can render it with its session context.
#[derive(Debug)]
enum HandshakeReadFault {
    /// `read_tls` answered `Ok(0)`: the peer ended its stream.
    Closed,
    /// `read_tls` failed with something other than `WouldBlock` or
    /// `Interrupted`.
    ReadTls(std::io::Error),
    /// `process_new_packets` rejected what `read_tls` delivered.
    ProcessPackets(RustlsError),
}

/// Read half of [`TlsHandshake::readable`], generic over the transport so
/// tests can count every `recv(2)` it issues.
///
/// Calls `read_tls` (one `recv`) and `process_new_packets` while rustls
/// `wants_read()`, and stops on the first of:
///
/// - EAGAIN;
/// - a short read: a `recv` that answered fewer bytes than the 4096 rustls
///   offered (`rustls-0.23.45/src/msgs/deframer/buffers.rs:208,220`) emptied
///   the receive queue, exactly as in [`crate::socket::ShortReadProbe`]'s
///   other caller, so a second `recv` could only answer EAGAIN. What it
///   delivered is still processed;
/// - `wants_read()` turning false: rustls holds plaintext, or has a flight to
///   send first (`rustls-0.23.45/src/common_state.rs:674-684`).
///
/// A `recv` the kernel interrupted (`EINTR`) is none of these: rustls hands
/// it back from `read_tls`, and it says nothing about the socket, so it is
/// retried at once, as `flush_tls` (`crates/proto/src/socket.rs`) retries an
/// interrupted write. The probe only records a successful read, so the retry
/// leaves `was_short` exact.
///
/// A TLS 1.3 server `wants_read()` again as soon as its own flight is queued,
/// because it may already send application data; without the stop on a short
/// read the ClientHello and the client `Finished` were each followed by a
/// `recv` that answered EAGAIN.
///
/// Readiness contract, the one `rustls_socket_read` (`crates/proto/src/socket.rs`)
/// follows:
///
/// - EAGAIN and a short read both drop READABLE from `event`. mio registers
///   every socket edge-triggered (`mio/src/sys/unix/selector/epoll.rs`,
///   `EPOLLET`), and "an event will be generated upon each receipt of a chunk
///   of data" (`man 7 epoll`), so the next segment of a ClientHello split
///   across several raises the next event and the next call reads it. The
///   handshake never waits for bytes that are already queued;
/// - a read that fills what rustls offered is not a short read: the loop
///   reads again;
/// - HUP needs no exception here, unlike the mux (`update_readiness_after_read`
///   in `crates/proto/src/protocol/mux/mod.rs`): a client whose FIN arrived before its
///   handshake completed can never send its `Finished`, so
///   `TlsHandshake::readable` closes such a handshake instead of reading to
///   the EOF. Behind a handshake that did complete, the EOF is for the mux to
///   read (`HttpsSession::upgrade_handshake`, `crates/proto/src/https.rs`), even
///   when it was already read here while the last flight waited for room;
/// - TCP urgent data is the exception to "a short read empties the queue":
///   `recv` stops before an urgent mark with bytes queued behind it (see
///   `plain_socket_read` in `crates/proto/src/socket.rs`), so a peer that sends OOB
///   data inside its handshake stalls until its next send, as it does after
///   the handshake since #1606. TLS never uses urgent data.
///
/// HAProxy drives the handshake the same way: `ssl_sock_handshake`
/// (`src/ssl_sock.c:6462`) returns on `SSL_ERROR_WANT_READ` and subscribes
/// for the next receive event (`src/ssl_sock.c:6676-6682`), and its BIO reads
/// through `raw_sock_to_buf`, which stops on `ret < try` (`src/raw_sock.c:315-317`).
/// tokio-rustls loops `read_tls` until `Pending`
/// (`tokio-rustls-0.26.4/src/common/mod.rs:161-170`), and that `Pending` costs
/// no `recv` after a short read because tokio clears the readiness when
/// `0 < n < len` (`tokio-1.53.1/src/io/poll_evented.rs:211-213`).
fn handshake_read<R: Read>(
    session: &mut ServerConnection,
    stream: &mut R,
    event: &mut Ready,
) -> Result<(), HandshakeReadFault> {
    let mut can_read = true;
    while can_read && session.wants_read() {
        let mut probe = ShortReadProbe::new(&mut *stream);
        let read = loop {
            match session.read_tls(&mut probe) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                read => break read,
            }
        };
        match read {
            Ok(0) => return Err(HandshakeReadFault::Closed),
            Ok(_) => {
                if probe.was_short() {
                    event.remove(Ready::READABLE);
                    can_read = false;
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                event.remove(Ready::READABLE);
                can_read = false;
            }
            Err(e) => {
                // A reset during the handshake is counted with the ones after
                // it (sozu-proxy/sozu#434), and so is any other failure of the
                // socket; the session closes either way. A handshake that fails
                // on what the client sent is counted by
                // `TlsHandshake::log_handshake_error`.
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ) {
                    incr!(names::rustls::READ_RESET);
                } else {
                    incr!(names::rustls::READ_ERROR);
                }
                return Err(HandshakeReadFault::ReadTls(e));
            }
        }
        session
            .process_new_packets()
            .map_err(HandshakeReadFault::ProcessPackets)?;
    }
    // Every exit that stops reading while rustls still wants to proved the
    // queue empty, and dropped READABLE with it.
    debug_assert!(
        can_read || !event.is_readable(),
        "the handshake stopped reading on an empty queue but kept READABLE"
    );
    Ok(())
}

/// One `write_tls` of the handshake, generic over the transport so tests can
/// interrupt it.
///
/// A write the kernel interrupted (`EINTR`) is retried at once, as
/// `flush_tls` (`crates/proto/src/socket.rs`) does after the handshake: it says nothing
/// about the socket, so it must neither stop the pump as `WouldBlock`, which
/// no edge would follow, nor close the session as an error.
fn handshake_write<W: Write>(
    session: &mut ServerConnection,
    stream: &mut W,
) -> std::io::Result<usize> {
    let written = loop {
        match session.write_tls(stream) {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            written => break written,
        }
    };
    if let Err(e) = &written
        && matches!(
            e.kind(),
            ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
        )
    {
        incr!(names::rustls::WRITE_RESET);
    }
    written
}

pub enum TlsState {
    Initial,
    Handshake,
    Established,
    Error,
}

/// The handshake of a client, on the connection `S` that carries its records.
pub struct TlsHandshake<S> {
    pub container_frontend_timeout: TimeoutContainer,
    pub frontend_readiness: Readiness,
    frontend_token: Token,
    pub peer_address: Option<SocketAddr>,
    pub request_id: Ulid,
    pub session: ServerConnection,
    pub stream: S,
    /// Wall-clock anchor for the `tls.handshake_ms` histogram. Captured the
    /// first time the handshake state actually does I/O (not at construction,
    /// because the session may sit in the accept queue or in expect-proxy for
    /// an unbounded amount of time before the TLS bytes start flowing).
    handshake_started_at: Option<Instant>,
}

impl<S: Read + Write> TlsHandshake<S> {
    /// Instantiate a new TlsHandshake SessionState with:
    ///
    /// - frontend_interest: READABLE | HUP | ERROR
    /// - frontend_event: EMPTY
    ///
    /// Remember to set the events from the previous State!
    pub fn new(
        container_frontend_timeout: TimeoutContainer,
        session: ServerConnection,
        stream: S,
        frontend_token: Token,
        request_id: Ulid,
        peer_address: Option<SocketAddr>,
    ) -> TlsHandshake<S> {
        TlsHandshake {
            container_frontend_timeout,
            frontend_readiness: Readiness {
                interest: Ready::READABLE | Ready::HUP | Ready::ERROR,
                event: Ready::EMPTY,
            },
            frontend_token,
            peer_address,
            request_id,
            session,
            stream,
            handshake_started_at: None,
        }
    }

    /// Returns the elapsed handshake duration in milliseconds and clears the
    /// captured start instant so the histogram is only recorded once. Returns
    /// `None` when no I/O happened (e.g. the connection closed mid-handshake
    /// before any bytes were exchanged); callers should not emit
    /// `tls.handshake_ms` in that case.
    fn record_handshake_duration_ms(&mut self) -> Option<u128> {
        let was_anchored = self.handshake_started_at.is_some();
        let elapsed = self
            .handshake_started_at
            .take()
            .map(|t| (clock::now() - t).as_millis());
        // `take()` is idempotent-disarming: the anchor is always cleared so the
        // histogram is recorded at most once, and a duration is returned iff an
        // anchor existed.
        debug_assert!(
            self.handshake_started_at.is_none(),
            "handshake anchor must be cleared after recording the duration"
        );
        debug_assert_eq!(
            elapsed.is_some(),
            was_anchored,
            "a duration is returned iff the handshake had been anchored"
        );
        elapsed
    }

    pub fn readable(&mut self) -> SessionResult {
        // Anchor the handshake duration the first time we observe TLS bytes
        // moving in either direction. Using `get_or_insert_with` keeps the
        // anchor sticky across `WouldBlock` retries and across the
        // readable/writable boundary.
        self.handshake_started_at.get_or_insert_with(clock::now);
        // The anchor is sticky once set: this method must never run unanchored.
        debug_assert!(
            self.handshake_started_at.is_some(),
            "handshake anchor must be set before driving TLS I/O"
        );

        // rustls handshake completion is monotonic (`true → false`, never
        // back). Snapshot it so the exit assertions can prove we never resurrect
        // a finished handshake.
        let was_handshaking = self.session.is_handshaking();

        match handshake_read(
            &mut self.session,
            &mut self.stream,
            &mut self.frontend_readiness.event,
        ) {
            Ok(()) => {}
            // A FIN or a reset before the handshake completes is routine
            // (health checks, scanners): not an error.
            Err(HandshakeReadFault::Closed) => {
                if self.session.is_handshaking() || !self.session.wants_write() {
                    debug!("{} Connection closed during handshake", log_context!(self));
                    return SessionResult::Close;
                }
                // The handshake is complete, and its last flight waits for
                // room. The FIN may be a half-close: keep it as a HUP for the
                // mux, and read no more.
                self.frontend_readiness.event.insert(Ready::HUP);
                self.frontend_readiness.event.remove(Ready::READABLE);
                self.frontend_readiness.interest.remove(Ready::READABLE);
            }
            Err(HandshakeReadFault::ReadTls(e))
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ) =>
            {
                debug!(
                    "{} Connection reset during handshake: {:?}",
                    log_context!(self),
                    e
                );
                return SessionResult::Close;
            }
            Err(HandshakeReadFault::ReadTls(e)) => {
                error!(
                    "{} Could not perform handshake: {:?}",
                    log_context!(self),
                    e
                );
                return SessionResult::Close;
            }
            Err(HandshakeReadFault::ProcessPackets(e)) => return self.refuse(&e),
        }

        // Handshake completion is monotonic: a handshake that had already
        // finished at entry cannot become unfinished by pumping `read_tls`.
        debug_assert!(
            was_handshaking || !self.session.is_handshaking(),
            "rustls handshake must not regress from finished back to handshaking"
        );

        // The client sent its FIN before its handshake completed: it can
        // never send its `Finished`, so nothing it sent can be answered. A
        // FIN after the `Finished` is a half-close the mux serves (the HUP
        // survives the upgrade, `upgraded_frontend_events` in
        // `crates/proto/src/https.rs`).
        if self.frontend_readiness.event.is_hup() && self.session.is_handshaking() {
            debug!(
                "{} Connection closed before the handshake completed",
                log_context!(self)
            );
            return SessionResult::Close;
        }

        // Readiness must mirror rustls's own wants: we only drop READABLE
        // interest when the session no longer wants to read.
        if !self.session.wants_read() {
            self.frontend_readiness.interest.remove(Ready::READABLE);
        }
        debug_assert!(
            self.session.wants_read() || !self.frontend_readiness.interest.is_readable(),
            "READABLE interest must be cleared once rustls stops wanting reads"
        );

        if self.session.wants_write() {
            self.frontend_readiness.interest.insert(Ready::WRITABLE);
        }

        if self.session.is_handshaking() {
            SessionResult::Continue
        } else {
            // handshake might be finished, but we still have something to send
            if self.session.wants_write() {
                SessionResult::Continue
            } else {
                // Upgrade is only signalled once the handshake is complete and
                // there is nothing left to flush to the peer.
                debug_assert!(
                    !self.session.is_handshaking() && !self.session.wants_write(),
                    "Upgrade requires a completed handshake with no pending output"
                );
                // No `event.insert(READABLE)` here: whether the upgraded
                // session must read at once is decided by
                // `upgraded_frontend_events` (`crates/proto/src/https.rs`) from what is
                // left in `event` — READABLE survives only when no read proved
                // the socket empty since the last edge — and from the
                // plaintext rustls already holds. Forcing it here made every
                // upgraded session issue one `recv` that answered EAGAIN.
                self.frontend_readiness.interest.insert(Ready::READABLE);
                self.frontend_readiness.interest.insert(Ready::WRITABLE);
                if let Some(elapsed_ms) = self.record_handshake_duration_ms() {
                    time!(names::tls::HANDSHAKE_MS, elapsed_ms);
                }
                SessionResult::Upgrade
            }
        }
    }

    pub fn writable(&mut self) -> SessionResult {
        // Same anchor logic as `readable()` — see the comment there.
        self.handshake_started_at.get_or_insert_with(clock::now);
        debug_assert!(
            self.handshake_started_at.is_some(),
            "handshake anchor must be set before driving TLS I/O"
        );

        // Snapshot handshake completion for the monotonicity post-condition.
        let was_handshaking = self.session.is_handshaking();

        let mut can_write = true;

        loop {
            let mut can_work = false;

            if self.session.wants_write() && can_write {
                can_work = true;

                match handshake_write(&mut self.session, &mut self.stream) {
                    Ok(_) => {}
                    Err(e) => match e.kind() {
                        ErrorKind::WouldBlock => {
                            self.frontend_readiness.event.remove(Ready::WRITABLE);
                            can_write = false
                        }
                        _ => {
                            error!(
                                "{} Could not perform handshake: {:?}",
                                log_context!(self),
                                e
                            );
                            return SessionResult::Close;
                        }
                    },
                }

                if let Err(e) = self.session.process_new_packets() {
                    return self.refuse(&e);
                }
            }

            if !can_work {
                break;
            }
        }

        // Handshake completion is monotonic: pumping `write_tls` can finish a
        // handshake but never un-finish one.
        debug_assert!(
            was_handshaking || !self.session.is_handshaking(),
            "rustls handshake must not regress from finished back to handshaking"
        );

        // Readiness mirrors rustls's wants: WRITABLE interest is only dropped
        // once the session no longer wants to write.
        if !self.session.wants_write() {
            self.frontend_readiness.interest.remove(Ready::WRITABLE);
        }
        debug_assert!(
            self.session.wants_write() || !self.frontend_readiness.interest.is_writable(),
            "WRITABLE interest must be cleared once rustls stops wanting writes"
        );

        if self.session.wants_read() {
            self.frontend_readiness.interest.insert(Ready::READABLE);
        }

        // The mux starts without WRITABLE interest: what rustls still holds
        // would stay there.
        if self.session.is_handshaking() || self.session.wants_write() {
            SessionResult::Continue
        } else if self.session.wants_read() {
            // Upgrade after a completed handshake with no pending output; the
            // session still wants to read application data, which the upgraded
            // state will drive.
            debug_assert!(
                !self.session.is_handshaking() && !self.session.wants_write(),
                "Upgrade requires a completed handshake with no pending output"
            );
            self.frontend_readiness.interest.insert(Ready::READABLE);
            if let Some(elapsed_ms) = self.record_handshake_duration_ms() {
                time!(names::tls::HANDSHAKE_MS, elapsed_ms);
            }
            SessionResult::Upgrade
        } else {
            debug_assert!(
                !self.session.is_handshaking() && !self.session.wants_write(),
                "Upgrade requires a completed handshake with no pending output"
            );
            self.frontend_readiness.interest.insert(Ready::WRITABLE);
            self.frontend_readiness.interest.insert(Ready::READABLE);
            if let Some(elapsed_ms) = self.record_handshake_duration_ms() {
                time!(names::tls::HANDSHAKE_MS, elapsed_ms);
            }
            SessionResult::Upgrade
        }
    }

    /// Close a handshake that rustls refuses, and tell the client why.
    ///
    /// rustls queues a fatal alert with most of its errors. RFC 8446 §6.2 asks
    /// for it, and RFC 7301 §3.2 requires the one that answers an ALPN offer
    /// with no protocol in common. Nothing writes to the client after this, so
    /// the alert goes out here, behind what is left of an earlier flight. It
    /// gets one write, which waits for no room: a client that reads nothing
    /// must not keep its session open.
    fn refuse(&mut self, err: &RustlsError) -> SessionResult {
        self.log_handshake_error(err);
        if self.session.wants_write()
            && let Err(e) = handshake_write(&mut self.session, &mut self.stream)
        {
            debug!("{} Could not send the alert: {:?}", log_context!(self), e);
        }
        SessionResult::Close
    }

    pub fn log_context(&self) -> LogContext<'_> {
        LogContext {
            session_id: self.request_id,
            request_id: None,
            cluster_id: None,
            backend_id: None,
        }
    }

    /// Tiered logging for TLS handshake errors surfaced by `process_new_packets`.
    ///
    /// - `AlertReceived(_)`: remote peer rejected our cert/config (e.g. old
    ///   CA bundle, scanner, cert-pinning client). Not actionable per-connection
    ///   on a public endpoint, so log at `debug!`.
    /// - Peer protocol violations (`PeerIncompatible`, `PeerMisbehaved`,
    ///   `InvalidMessage`, inappropriate message / handshake message,
    ///   oversized record, ALPN mismatch, bad client cert, `DecryptError`,
    ///   `NoCertificatesPresented`): occasionally useful to spot buggy
    ///   clients or stale roots, so log at `warn!`.
    /// - Everything else (local/config/provider failures like `EncryptError`,
    ///   `General`, `Other`, CRL issues, missing entropy): genuine server-side
    ///   problems, stay at `error!`.
    ///
    /// Each tier additionally bumps `tls.handshake.failed.<reason>` so dashboards
    /// can split spikes by category without having to grep logs.
    fn log_handshake_error(&self, err: &RustlsError) {
        let reason = handshake_failure_reason(err);
        // Every reason must stay inside the bounded `tls.handshake.failed.*`
        // namespace so statsd cardinality is predictable — unknown variants
        // collapse to `.other`, never an unnamespaced key.
        debug_assert!(
            reason.starts_with("tls.handshake.failed."),
            "handshake failure metric {reason} escaped the tls.handshake.failed. namespace"
        );
        match err {
            RustlsError::AlertReceived(_) => debug!(
                "{} Could not perform handshake: {:?}",
                log_context!(self),
                err
            ),
            RustlsError::PeerIncompatible(_)
            | RustlsError::PeerMisbehaved(_)
            | RustlsError::InvalidMessage(_)
            | RustlsError::InappropriateMessage { .. }
            | RustlsError::InappropriateHandshakeMessage { .. }
            | RustlsError::PeerSentOversizedRecord
            | RustlsError::NoApplicationProtocol
            | RustlsError::InvalidCertificate(_)
            | RustlsError::DecryptError
            | RustlsError::NoCertificatesPresented => warn!(
                "{} Could not perform handshake: {:?}",
                log_context!(self),
                err
            ),
            _ => error!(
                "{} Could not perform handshake: {:?}",
                log_context!(self),
                err
            ),
        }
        count!(reason, 1);
    }
}

/// Compile-time literal `tls.handshake.failed.<reason>` keys for every variant
/// the proxy can observe. Free function (rather than a method) so unit tests
/// can drive it without constructing a real `ServerConnection`. The set of
/// suffixes is bounded — anything outside the explicit `match` arms collapses
/// to `tls.handshake.failed.other` so statsd cardinality stays predictable.
fn handshake_failure_reason(err: &RustlsError) -> &'static str {
    match err {
        RustlsError::AlertReceived(_) => "tls.handshake.failed.alert_received",
        RustlsError::PeerIncompatible(_) => "tls.handshake.failed.peer_incompatible",
        RustlsError::PeerMisbehaved(_) => "tls.handshake.failed.peer_misbehaved",
        RustlsError::InvalidMessage(_) => "tls.handshake.failed.invalid_message",
        RustlsError::InappropriateMessage { .. } => "tls.handshake.failed.inappropriate_message",
        RustlsError::InappropriateHandshakeMessage { .. } => {
            "tls.handshake.failed.inappropriate_handshake_message"
        }
        RustlsError::PeerSentOversizedRecord => "tls.handshake.failed.oversized_record",
        RustlsError::NoApplicationProtocol => "tls.handshake.failed.no_alpn",
        RustlsError::InvalidCertificate(_) => "tls.handshake.failed.invalid_certificate",
        RustlsError::DecryptError => "tls.handshake.failed.decrypt_error",
        RustlsError::NoCertificatesPresented => "tls.handshake.failed.no_certificates_present",
        _ => "tls.handshake.failed.other",
    }
}

#[cfg(test)]
thread_local! {
    /// Passes of `TlsHandshake::drive`'s loop, so a test can prove one event
    /// settles in a few passes rather than at `MAX_LOOP_ITERATIONS`.
    static HANDSHAKE_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<S: HttpsStream> TlsHandshake<S> {
    /// One readiness event's worth of handshake work; `SessionState::ready`
    /// is this with arguments the handshake does not use.
    fn drive(&mut self) -> SessionResult {
        let mut counter = 0;

        // A HUP with no read due closes the handshake. With a read due it may
        // be a client's half-close (`EPOLLRDHUP`, which `Ready::from(&Event)`
        // in `crates/command/src/ready.rs` reports as HUP): with TLS 1.3 its
        // `Finished`, its request and its FIN may arrive together. Read them
        // first: `TlsHandshake::readable` closes the handshake if they did not
        // complete it. If they did, and the last flight still waits for room,
        // the session stays to write it.
        if self.frontend_readiness.event.is_hup()
            && !self.frontend_readiness.filter_interest().is_readable()
            && (self.session.is_handshaking() || !self.session.wants_write())
        {
            return SessionResult::Close;
        }

        while counter < MAX_LOOP_ITERATIONS {
            #[cfg(test)]
            HANDSHAKE_PASSES.with(|passes| passes.set(passes.get() + 1));
            let frontend_interest = self.frontend_readiness.filter_interest();

            trace!("{} Interest({:?})", log_context!(self), frontend_interest);
            // HUP alone is no work this loop can do: nothing here acts on it.
            if !frontend_interest.is_readable()
                && !frontend_interest.is_writable()
                && !frontend_interest.is_error()
            {
                break;
            }

            if frontend_interest.is_readable() {
                let protocol_result = self.readable();
                if protocol_result != SessionResult::Continue {
                    return protocol_result;
                }
            }

            if frontend_interest.is_writable() {
                let protocol_result = self.writable();
                if protocol_result != SessionResult::Continue {
                    return protocol_result;
                }
            }

            if frontend_interest.is_error() {
                error!("{} Front socket error, disconnecting", log_context!(self));
                self.frontend_readiness.interest = Ready::EMPTY;
                return SessionResult::Close;
            }

            counter += 1;
        }

        if counter >= MAX_LOOP_ITERATIONS {
            error!(
                "{}\tHandling session went through {} iterations, there's a probable infinite loop bug, closing the connection",
                log_context!(self),
                MAX_LOOP_ITERATIONS
            );

            incr!(names::http::INFINITE_LOOP_ERROR);
            self.print_state("HTTPS");

            return SessionResult::Close;
        }

        SessionResult::Continue
    }
}

impl<S: HttpsStream> SessionState<S::Named> for TlsHandshake<S> {
    fn ready(
        &mut self,
        _session: Rc<RefCell<dyn crate::ProxySession>>,
        _proxy: Rc<RefCell<dyn crate::L7Proxy<S::Named>>>,
        _metrics: &mut SessionMetrics,
    ) -> SessionResult {
        self.drive()
    }

    fn update_readiness(&mut self, token: Token, events: Ready) {
        if self.frontend_token == token {
            self.frontend_readiness.event |= events;
        }
    }

    fn timeout(&mut self, token: Token, _metrics: &mut SessionMetrics) -> StateResult {
        // relevant timeout is still stored in the Session as front_timeout.
        if self.frontend_token == token {
            self.container_frontend_timeout.triggered();
            return StateResult::CloseSession;
        }

        error!(
            "{}, Expect state: got timeout for an invalid token: {:?}",
            log_context!(self),
            token
        );
        StateResult::CloseSession
    }

    fn cancel_timeouts(&mut self) {
        self.container_frontend_timeout.cancel();
    }

    fn print_state(&self, context: &str) {
        error!(
            "{} Session(Handshake) frontend: token: {:?}, readiness: {:?}",
            context, self.frontend_token, self.frontend_readiness
        );
    }
}

// -----------------------------------------------------------------------------
// Unit tests

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        io::{Read, Write},
    };

    use rustls::{
        AlertDescription, CertificateError, ContentType, Error as RustlsError, HandshakeType,
        InvalidMessage, PeerIncompatible, PeerMisbehaved,
        version::{TLS12, TLS13},
    };

    use rusty_ulid::Ulid;

    use super::{
        HandshakeReadFault, TlsHandshake, handshake_failure_reason, handshake_read, handshake_write,
    };
    use crate::{
        Interest, Ready, SessionResult, Token,
        metrics::names,
        protocol::SessionState,
        socket::{
            MioStream,
            rustls_read_tests::{fresh_pair, fresh_pair_with},
        },
        timer::TimeoutContainer,
        transport::MemoryTransport,
    };
    use std::io::ErrorKind;

    /// Room for any flight of a server.
    const ROOM: usize = 1 << 16;

    /// Every rustls error variant the proxy can observe must map to a distinct,
    /// compile-time literal `tls.handshake.failed.<reason>` key. Unknown
    /// variants (future rustls additions, `General`, `Other`, CRL errors, etc.)
    /// collapse to `tls.handshake.failed.other` so statsd cardinality stays
    /// bounded. This test also guards against accidental duplicate keys.
    #[test]
    fn handshake_failure_reason_maps_every_variant_to_unique_namespaced_key() {
        let cases: &[(RustlsError, &str)] = &[
            (
                RustlsError::AlertReceived(AlertDescription::HandshakeFailure),
                "tls.handshake.failed.alert_received",
            ),
            (
                RustlsError::PeerIncompatible(PeerIncompatible::NoCipherSuitesInCommon),
                "tls.handshake.failed.peer_incompatible",
            ),
            (
                RustlsError::PeerMisbehaved(PeerMisbehaved::IllegalMiddleboxChangeCipherSpec),
                "tls.handshake.failed.peer_misbehaved",
            ),
            (
                RustlsError::InvalidMessage(InvalidMessage::InvalidContentType),
                "tls.handshake.failed.invalid_message",
            ),
            (
                RustlsError::InappropriateMessage {
                    expect_types: vec![ContentType::Handshake],
                    got_type: ContentType::ApplicationData,
                },
                "tls.handshake.failed.inappropriate_message",
            ),
            (
                RustlsError::InappropriateHandshakeMessage {
                    expect_types: vec![HandshakeType::ClientHello],
                    got_type: HandshakeType::Finished,
                },
                "tls.handshake.failed.inappropriate_handshake_message",
            ),
            (
                RustlsError::PeerSentOversizedRecord,
                "tls.handshake.failed.oversized_record",
            ),
            (
                RustlsError::NoApplicationProtocol,
                "tls.handshake.failed.no_alpn",
            ),
            (
                RustlsError::InvalidCertificate(CertificateError::Expired),
                "tls.handshake.failed.invalid_certificate",
            ),
            (
                RustlsError::DecryptError,
                "tls.handshake.failed.decrypt_error",
            ),
            (
                RustlsError::NoCertificatesPresented,
                "tls.handshake.failed.no_certificates_present",
            ),
            // `Other` bucket — any variant not in the explicit list collapses here.
            (
                RustlsError::General("test".to_owned()),
                "tls.handshake.failed.other",
            ),
            (RustlsError::EncryptError, "tls.handshake.failed.other"),
            (
                RustlsError::FailedToGetCurrentTime,
                "tls.handshake.failed.other",
            ),
            (
                RustlsError::HandshakeNotComplete,
                "tls.handshake.failed.other",
            ),
        ];

        let mut seen = HashSet::new();
        for (err, expected) in cases {
            let got = handshake_failure_reason(err);
            assert_eq!(got, *expected, "variant {err:?} → {got}, want {expected}");
            assert!(
                got.starts_with("tls.handshake.failed."),
                "reason {got} missing tls.handshake.failed. namespace"
            );
            seen.insert(got);
        }

        // 11 explicit buckets + 1 shared `other` bucket = 12 distinct keys.
        assert_eq!(seen.len(), 12, "unexpected key set: {seen:?}");
    }

    /// Everything `conn` has queued for the wire.
    fn flight<D>(conn: &mut rustls::ConnectionCommon<D>) -> Vec<u8> {
        let mut wire = Vec::new();
        while conn.wants_write() {
            conn.write_tls(&mut wire)
                .expect("a TLS flight must serialize into memory");
        }
        wire
    }

    /// Feed a whole server flight to the client, in memory.
    fn deliver(client: &mut rustls::ClientConnection, wire: &[u8]) {
        let mut cursor = std::io::Cursor::new(wire);
        while (cursor.position() as usize) < wire.len() {
            client
                .read_tls(&mut cursor)
                .expect("the server flight must be readable from memory");
            client
                .process_new_packets()
                .expect("the server flight must process cleanly");
        }
    }

    /// The ClientHello and the client `Finished` each fit in one `recv`
    /// shorter than the 4096 bytes rustls offers: each costs that one `recv`
    /// and drops READABLE, with no second `recv` answering EAGAIN (#1609).
    #[test]
    fn a_short_handshake_read_stops_without_an_eagain() {
        use crate::socket::rustls_read_tests::{CountingTransport, fresh_pair};

        let (mut server, mut client) = fresh_pair(Vec::new());
        let hello = flight(&mut client);
        assert!(
            hello.len() < 4096,
            "premise: the ClientHello is a short read"
        );
        let mut transport = CountingTransport {
            wire: hello.into_iter().collect(),
            ..Default::default()
        };

        let mut event = Ready::READABLE;
        handshake_read(&mut server, &mut transport, &mut event)
            .expect("the ClientHello must process");
        assert_eq!((transport.reads, transport.eagains), (1, 0));
        assert!(
            !event.is_readable(),
            "a short read proved the queue empty: READABLE must go"
        );
        assert!(server.is_handshaking());

        deliver(&mut client, &flight(&mut server));
        transport.wire.extend(flight(&mut client));
        event = Ready::READABLE;
        handshake_read(&mut server, &mut transport, &mut event)
            .expect("the client Finished must process");
        assert_eq!(
            (transport.reads, transport.eagains),
            (2, 0),
            "the Finished costs one recv and no EAGAIN"
        );
        assert!(!event.is_readable());
        assert!(!server.is_handshaking(), "the handshake is complete");
    }

    /// A peer that resets the connection during the handshake closes the
    /// session, as it always did, and counts `rustls.read.reset` once, like
    /// a reset after the handshake (sozu-proxy/sozu#434).
    ///
    /// To SEE THIS RED: drop `incr!(names::rustls::READ_RESET)` from
    /// `handshake_read`.
    #[test]
    fn a_reset_during_the_handshake_counts_a_read_reset() {
        use crate::socket::{rustls_read_tests::fresh_pair, tests};

        let (mut server, _client) = fresh_pair(Vec::new());
        let mut stream = tests::reset_stream();
        let before = tests::proxy_count(names::rustls::READ_RESET);

        let mut event = Ready::READABLE;
        let fault = handshake_read(&mut server, &mut stream, &mut event)
            .expect_err("a reset socket cannot carry a handshake");
        assert!(
            matches!(&fault, HandshakeReadFault::ReadTls(e) if e.kind() == ErrorKind::ConnectionReset),
            "the reset surfaces as a read fault, got {fault:?}"
        );
        assert_eq!(tests::proxy_count(names::rustls::READ_RESET) - before, 1);
    }

    /// A socket that fails during the handshake counts `rustls.read.error`. A
    /// ClientHello that does not parse does not: it is a failed handshake,
    /// which `tls.handshake.failed.*` counts.
    ///
    /// To SEE THIS RED: drop `incr!(names::rustls::READ_ERROR)` from
    /// `handshake_read`.
    #[test]
    fn a_socket_error_during_the_handshake_counts_a_read_error() {
        use crate::socket::{
            rustls_read_tests::{CountingTransport, fresh_pair},
            tests::{AnswersEveryRead, proxy_count},
        };

        let errors = || proxy_count(names::rustls::READ_ERROR);
        let resets = proxy_count(names::rustls::READ_RESET);
        let mut event = Ready::READABLE;

        let (mut server, _client) = fresh_pair(Vec::new());
        let before = errors();
        let fault = handshake_read(
            &mut server,
            &mut AnswersEveryRead(Some(ErrorKind::TimedOut)),
            &mut event,
        )
        .expect_err("a dead socket cannot carry a handshake");
        assert!(matches!(fault, HandshakeReadFault::ReadTls(_)), "{fault:?}");
        assert_eq!(errors() - before, 1);
        assert_eq!(proxy_count(names::rustls::READ_RESET) - resets, 0);

        let (mut server, _client) = fresh_pair(Vec::new());
        let mut transport = CountingTransport {
            wire: b"GET / HTTP/1.1\r\n\r\n".iter().copied().collect(),
            ..Default::default()
        };
        let before = errors();
        let fault = handshake_read(&mut server, &mut transport, &mut event)
            .expect_err("a plain HTTP request is no ClientHello");
        assert!(
            matches!(fault, HandshakeReadFault::ProcessPackets(_)),
            "{fault:?}"
        );
        assert_eq!(errors() - before, 0);
    }

    /// A read that fills the 4096 bytes rustls offered is not a short read:
    /// the loop reads again. A ClientHello padded past 4096 bytes by a long
    /// ALPN list takes one full read and one short one, still no EAGAIN.
    #[test]
    fn a_full_handshake_read_reads_again() {
        use crate::socket::rustls_read_tests::{CountingTransport, fresh_pair};

        let alpn = (0..64u8)
            .map(|index| vec![b'a' + index % 26; 100])
            .collect();
        let (mut server, mut client) = fresh_pair(alpn);
        let hello = flight(&mut client);
        assert!(
            4096 < hello.len() && hello.len() < 8192,
            "premise: one full read and one short one, got {} bytes",
            hello.len()
        );
        let mut transport = CountingTransport {
            wire: hello.into_iter().collect(),
            ..Default::default()
        };
        let mut event = Ready::READABLE;
        handshake_read(&mut server, &mut transport, &mut event)
            .expect("the padded ClientHello must process");
        assert_eq!(
            (transport.reads, transport.eagains),
            (2, 0),
            "a full read is followed by one more recv, which is short"
        );
        assert!(!event.is_readable());
        assert!(server.wants_write(), "the whole ClientHello was processed");
    }

    /// A transport whose first call, read or write, is interrupted (`EINTR`)
    /// and whose later calls reach `inner`.
    struct InterruptedOnce<T> {
        inner: T,
        calls: usize,
    }

    impl<T> InterruptedOnce<T> {
        fn new(inner: T) -> Self {
            InterruptedOnce { inner, calls: 0 }
        }

        fn interrupt_first(&mut self) -> std::io::Result<()> {
            self.calls += 1;
            if self.calls == 1 {
                return Err(ErrorKind::Interrupted.into());
            }
            Ok(())
        }
    }

    impl<T: std::io::Read> std::io::Read for InterruptedOnce<T> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.interrupt_first()?;
            self.inner.read(buf)
        }
    }

    impl<T: std::io::Write> std::io::Write for InterruptedOnce<T> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.interrupt_first()?;
            self.inner.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    /// An interrupted `recv` during the handshake is retried, not reported as
    /// a `ReadTls` fault that closes the session: it says nothing about the
    /// socket. The retry reads the ClientHello short, which still drops
    /// READABLE.
    ///
    /// TO SEE THIS RED: remove the `Interrupted` arm of the `read_tls` retry
    /// loop in `handshake_read`.
    #[test]
    fn an_interrupted_handshake_read_is_retried() {
        use crate::socket::rustls_read_tests::{CountingTransport, fresh_pair};

        let (mut server, mut client) = fresh_pair(Vec::new());
        let mut transport = InterruptedOnce::new(CountingTransport {
            wire: flight(&mut client).into_iter().collect(),
            ..Default::default()
        });

        let mut event = Ready::READABLE;
        handshake_read(&mut server, &mut transport, &mut event)
            .expect("an interrupted read must be retried, not reported");

        assert_eq!(transport.calls, 2, "one interrupted read, one retry");
        assert_eq!(
            (transport.inner.reads, transport.inner.eagains),
            (1, 0),
            "the retry is the only recv to reach the socket"
        );
        assert!(
            transport.inner.wire.is_empty(),
            "the retry read the ClientHello"
        );
        assert!(
            !event.is_readable(),
            "the retried read was short: READABLE must go"
        );
        assert!(server.wants_write(), "the whole ClientHello was processed");
    }

    /// An interrupted handshake write is retried, not reported as an error
    /// that closes the session.
    ///
    /// TO SEE THIS RED: remove the `Interrupted` arm of the retry loop in
    /// `handshake_write`.
    #[test]
    fn an_interrupted_handshake_write_is_retried() {
        use crate::socket::rustls_read_tests::fresh_pair;

        let (mut server, mut client) = fresh_pair(Vec::new());
        let hello = flight(&mut client);
        server
            .read_tls(&mut std::io::Cursor::new(hello))
            .expect("the ClientHello must be readable from memory");
        server
            .process_new_packets()
            .expect("the ClientHello must process cleanly");
        assert!(server.wants_write(), "premise: the server flight is queued");
        let mut transport = InterruptedOnce::new(Vec::new());

        let written = handshake_write(&mut server, &mut transport)
            .expect("an interrupted write must be retried, not reported");

        assert_eq!(transport.calls, 2, "one interrupted write, one retry");
        assert!(written > 0 && transport.inner.len() == written);
        let mut wire = transport.inner;
        wire.extend(flight(&mut server));
        deliver(&mut client, &wire);
        assert!(
            client.wants_write(),
            "the client got the whole server flight and answers it"
        );
    }

    /// A client that rustls refuses is told why. It read the end of the stream
    /// and nothing else, whatever it had done wrong. The alert waits for no
    /// room: a client that reads nothing is closed at once all the same.
    ///
    /// TO SEE THIS RED: drop the `handshake_write` from `TlsHandshake::refuse`.
    #[test]
    fn a_refused_client_is_told_why() {
        use crate::{socket::rustls_read_tests::fresh_pair, transport::MemoryTransport};

        const ROOM: usize = 1 << 16;
        // Which flight of the client is damaged, and how.
        type Damage = fn(&mut Vec<u8>);
        let not_a_record: Damage = |flight| flight[0] = b'G';
        let wrong_tag: Damage = |finished| *finished.last_mut().expect("a record") ^= 1;
        let mut cases = vec![
            (0, not_a_record, AlertDescription::DecodeError),
            (1, not_a_record, AlertDescription::DecodeError),
        ];
        // The OpenSSL provider reports a wrong tag as an error that rustls does
        // not know, and rustls has no alert for those.
        if crate::crypto::PROVIDER_FEATURE != "crypto-openssl" {
            cases.push((1, wrong_tag, AlertDescription::BadRecordMac));
        }

        for (good_flights, damage, alert) in cases {
            for room in [ROOM, 0] {
                let (server, mut client) = fresh_pair(Vec::new());
                let mut handshake = TlsHandshake::new(
                    TimeoutContainer::new_empty(std::time::Duration::from_secs(10)),
                    server,
                    MemoryTransport {
                        room: ROOM,
                        ..Default::default()
                    },
                    Token(7),
                    Ulid::generate(),
                    None,
                );
                for _ in 0..good_flights {
                    handshake.stream.arrived.extend(flight(&mut client));
                    assert_eq!(handshake.readable(), SessionResult::Continue);
                    assert_eq!(handshake.writable(), SessionResult::Continue);
                    deliver(&mut client, &std::mem::take(&mut handshake.stream.sent));
                }

                let mut damaged = flight(&mut client);
                damage(&mut damaged);
                handshake.stream.arrived.extend(damaged);
                handshake.stream.room = room;
                assert_eq!(handshake.readable(), SessionResult::Close);

                let mut sent = &handshake.stream.sent[..];
                if room == 0 {
                    assert!(sent.is_empty(), "there was no room for {alert:?}");
                    continue;
                }
                client
                    .read_tls(&mut sent)
                    .expect("the client must read what was sent");
                let told = client
                    .process_new_packets()
                    .expect_err("the client must learn that it is refused");
                assert_eq!(told, RustlsError::AlertReceived(alert));
                assert!(sent.is_empty(), "nothing comes behind the alert");
            }
        }
    }

    /// A client sends `hello_len` bytes of its ClientHello, then its FIN, and
    /// the handshake gets one event carrying `event`. Returns what the pass
    /// decided and how many loop passes it took.
    fn hello_then_fin(hello_part: impl Fn(usize) -> usize, event: Ready) -> (SessionResult, usize) {
        use std::io::Write as _;

        use crate::socket::rustls_read_tests::fresh_pair;

        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("test listener must bind to a loopback port");
        let mut peer = std::net::TcpStream::connect(
            listener
                .local_addr()
                .expect("test listener must report its local address"),
        )
        .expect("loopback connect must complete");
        let (accepted, _) = listener.accept().expect("the connection must be accepted");
        accepted
            .set_nonblocking(true)
            .expect("mio requires a nonblocking stream");
        let (server, mut client) = fresh_pair(Vec::new());
        let hello = flight(&mut client);
        peer.write_all(&hello[..hello_part(hello.len())])
            .expect("the client must send");
        peer.shutdown(std::net::Shutdown::Write)
            .expect("the client must send its FIN");

        let token = Token(7);
        let mut handshake = TlsHandshake::new(
            TimeoutContainer::new_empty(std::time::Duration::from_secs(10)),
            server,
            MioStream::from_std(accepted),
            token,
            Ulid::generate(),
            None,
        );
        handshake.update_readiness(token, event);
        super::HANDSHAKE_PASSES.with(|passes| passes.set(0));
        let result = handshake.drive();
        (result, super::HANDSHAKE_PASSES.with(|passes| passes.get()))
    }

    /// A ClientHello cut short by the client's FIN: the short read stops
    /// before the EOF, and the client can never complete the handshake, so
    /// the handshake closes. Waiting for a read that never comes left the HUP
    /// spinning the loop to `MAX_LOOP_ITERATIONS`.
    ///
    /// TO SEE THIS RED, for this test and the two below: drop the
    /// `is_hup() && is_handshaking()` close from `TlsHandshake::readable` and
    /// the HUP-alone break from `TlsHandshake::drive`.
    #[test]
    fn a_partial_client_hello_then_fin_closes_without_spinning() {
        let (result, passes) = hello_then_fin(|len| len / 2, Ready::READABLE | Ready::HUP);
        assert_eq!(result, SessionResult::Close, "the EOF closes the handshake");
        assert!(
            passes < 4,
            "one event settles in a few passes, took {passes}"
        );
    }

    /// A whole ClientHello then the FIN: rustls wants to answer, but the
    /// client can never finish the handshake, and its EOF closes it.
    #[test]
    fn a_full_client_hello_then_fin_closes_without_spinning() {
        let (result, passes) = hello_then_fin(|len| len, Ready::READABLE | Ready::HUP);
        assert_eq!(result, SessionResult::Close, "the EOF closes the handshake");
        assert!(
            passes < 4,
            "one event settles in a few passes, took {passes}"
        );
    }

    /// The same with WRITABLE in the event, as the first edge of a fresh
    /// socket reports it.
    #[test]
    fn a_full_client_hello_then_fin_with_writable_closes_without_spinning() {
        let (result, passes) =
            hello_then_fin(|len| len, Ready::READABLE | Ready::WRITABLE | Ready::HUP);
        assert_eq!(result, SessionResult::Close, "the EOF closes the handshake");
        assert!(
            passes < 4,
            "one event settles in a few passes, took {passes}"
        );
    }

    /// Give `handshake` one event.
    fn raise(handshake: &mut TlsHandshake<MemoryTransport>, events: Ready) -> SessionResult {
        handshake.update_readiness(Token(7), events);
        handshake.drive()
    }

    /// A handshake on a connection in memory, whose peer sent `arrived` and
    /// takes `room` bytes.
    fn handshake_in_memory(
        server: rustls::ServerConnection,
        arrived: Vec<u8>,
        room: usize,
    ) -> TlsHandshake<MemoryTransport> {
        TlsHandshake::new(
            TimeoutContainer::new_empty(std::time::Duration::from_secs(10)),
            server,
            MemoryTransport {
                arrived,
                room,
                ..Default::default()
            },
            Token(7),
            Ulid::generate(),
            None,
        )
    }

    /// A handshake that read the last flight of its client, with `request`
    /// behind it, and had `room` for less than its own last flight: the
    /// `Finished` of TLS 1.2, or two session tickets of TLS 1.3. `events`
    /// announced the flight.
    fn blocked_last_flight(
        version: &'static rustls::SupportedProtocolVersion,
        request: &[u8],
        room: usize,
        events: Ready,
    ) -> (TlsHandshake<MemoryTransport>, rustls::ClientConnection) {
        let (server, mut client) = fresh_pair_with(version, 2, Vec::new());
        let mut handshake = handshake_in_memory(server, flight(&mut client), ROOM);
        assert_eq!(
            raise(&mut handshake, Ready::READABLE | Ready::WRITABLE),
            SessionResult::Continue
        );
        assert!(handshake.session.is_handshaking());
        assert!(!handshake.session.wants_write());
        deliver(&mut client, &std::mem::take(&mut handshake.stream.sent));

        client
            .writer()
            .write_all(request)
            .expect("the client must take its request");
        let last_flight = flight(&mut client);
        assert!(
            !last_flight.is_empty(),
            "the client must emit a last flight"
        );
        handshake.stream.arrived.extend(last_flight);
        handshake.stream.room = room;
        assert_eq!(
            raise(&mut handshake, events),
            SessionResult::Continue,
            "no upgrade while rustls still wants to write"
        );
        assert!(
            !handshake.session.is_handshaking(),
            "premise: rustls ends the handshake before its last flight is written"
        );
        assert!(
            handshake.session.wants_write(),
            "premise: rustls still holds its last flight"
        );
        (handshake, client)
    }

    /// Everything rustls decrypted and nobody read yet.
    fn held_plaintext(handshake: &mut TlsHandshake<MemoryTransport>) -> Vec<u8> {
        let mut plaintext = Vec::new();
        let end = handshake.session.reader().read_to_end(&mut plaintext);
        assert!(
            matches!(&end, Err(e) if e.kind() == ErrorKind::WouldBlock),
            "unexpected end of the plaintext: {end:?}"
        );
        plaintext
    }

    fn assert_writable_waits_for_final_flight(
        version: &'static rustls::SupportedProtocolVersion,
        room: usize,
    ) {
        let both = Ready::READABLE | Ready::WRITABLE;
        let (mut handshake, mut client) = blocked_last_flight(version, b"", room, both);
        assert!(
            handshake.frontend_readiness.interest.is_writable(),
            "WRITABLE interest must stay until the last flight is written"
        );
        assert!(
            !handshake.frontend_readiness.event.is_writable(),
            "WouldBlock must clear the WRITABLE event"
        );

        handshake.stream.room = ROOM;
        assert_eq!(
            raise(&mut handshake, Ready::WRITABLE),
            SessionResult::Upgrade
        );
        assert!(!handshake.session.is_handshaking());
        assert!(!handshake.session.wants_write());
        assert!(!handshake.frontend_readiness.interest.is_writable());

        deliver(&mut client, &handshake.stream.sent);
        assert!(
            !client.is_handshaking(),
            "the client must complete its handshake with what was written"
        );
    }

    /// The `Finished` of a TLS 1.2 server finds no room, or too little: the
    /// session stays in the handshake, which alone asks for WRITABLE, until it
    /// is written.
    ///
    /// TO SEE THIS RED, for this test and the one below: remove
    /// `|| self.session.wants_write()` from `TlsHandshake::writable`.
    #[test]
    fn tls12_writable_wouldblock_does_not_upgrade_before_final_flight_flushes() {
        assert_writable_waits_for_final_flight(&TLS12, 0);
        assert_writable_waits_for_final_flight(&TLS12, 12);
    }

    /// The same for the session tickets of a TLS 1.3 server.
    #[test]
    fn tls13_writable_wouldblock_does_not_upgrade_before_session_tickets_flush() {
        assert_writable_waits_for_final_flight(&TLS13, 0);
        assert_writable_waits_for_final_flight(&TLS13, 12);
    }

    /// `Finished`, request and FIN in one event, while the tickets find no room.
    /// The upgrade comes with the room, and the mux gets the request and the HUP.
    ///
    /// TO SEE THIS RED, for this test and the one below: remove
    /// `&& (self.session.is_handshaking() || !self.session.wants_write())`
    /// from `TlsHandshake::drive`.
    #[test]
    fn tls13_half_close_with_request_and_blocked_tickets_upgrades_when_writable() {
        let request = b"GET / HTTP/1.1\r\nHost: handshake.test\r\n\r\n";
        let all = Ready::READABLE | Ready::WRITABLE | Ready::HUP;
        let (mut handshake, _client) = blocked_last_flight(&TLS13, request, 0, all);
        assert!(handshake.frontend_readiness.event.is_hup());
        assert!(!handshake.frontend_readiness.event.is_readable());

        handshake.stream.room = ROOM;
        assert_eq!(
            raise(&mut handshake, Ready::WRITABLE),
            SessionResult::Upgrade
        );
        assert!(!handshake.session.wants_write());
        assert!(
            handshake.frontend_readiness.event.is_hup(),
            "the mux must see the half-close of the client"
        );
        assert_eq!(held_plaintext(&mut handshake), request);
    }

    /// The FIN comes alone, behind a request that rustls holds: rustls wants no
    /// read, so the HUP has no read due. The session still waits for room.
    #[test]
    fn tls13_separate_fin_while_tickets_blocked_preserves_request() {
        let request = b"GET /separate-fin HTTP/1.1\r\nHost: handshake.test\r\n\r\n";
        let both = Ready::READABLE | Ready::WRITABLE;
        let (mut handshake, _client) = blocked_last_flight(&TLS13, request, 0, both);

        handshake.stream.ended = true;
        assert_eq!(
            raise(&mut handshake, Ready::READABLE | Ready::HUP),
            SessionResult::Continue
        );
        assert!(handshake.frontend_readiness.event.is_hup());
        assert!(!handshake.frontend_readiness.interest.is_readable());
        assert_eq!(
            handshake.drive(),
            SessionResult::Continue,
            "a turn with the HUP alone must not close"
        );

        handshake.stream.room = ROOM;
        assert_eq!(
            raise(&mut handshake, Ready::WRITABLE),
            SessionResult::Upgrade
        );
        assert!(handshake.frontend_readiness.event.is_hup());
        assert_eq!(held_plaintext(&mut handshake), request);
    }

    /// The FIN comes alone and rustls holds no request, so the handshake reads
    /// the end of the stream itself. It keeps it as a HUP, and waits for room.
    ///
    /// TO SEE THIS RED: close on every `HandshakeReadFault::Closed` in
    /// `TlsHandshake::readable`.
    #[test]
    fn tls13_fin_read_while_tickets_blocked_upgrades_when_writable() {
        let both = Ready::READABLE | Ready::WRITABLE;
        let (mut handshake, _client) = blocked_last_flight(&TLS13, b"", 0, both);
        assert!(handshake.session.wants_read());
        assert!(handshake.frontend_readiness.interest.is_readable());

        handshake.stream.ended = true;
        assert_eq!(
            raise(&mut handshake, Ready::READABLE),
            SessionResult::Continue
        );
        assert!(handshake.frontend_readiness.event.is_hup());
        assert!(!handshake.frontend_readiness.event.is_readable());
        assert!(!handshake.frontend_readiness.interest.is_readable());

        handshake.stream.room = ROOM;
        assert_eq!(
            raise(&mut handshake, Ready::WRITABLE),
            SessionResult::Upgrade
        );
        assert!(handshake.frontend_readiness.event.is_hup());
    }

    /// Output that waits for room keeps no session whose client left before the
    /// handshake completed.
    ///
    /// TO SEE THIS RED: remove `self.session.is_handshaking() ||` from the HUP
    /// check of `TlsHandshake::drive`.
    #[test]
    fn a_hup_before_the_handshake_completes_closes_with_output_pending() {
        let (server, mut client) = fresh_pair(Vec::new());
        let mut handshake = handshake_in_memory(server, flight(&mut client), 0);
        assert_eq!(
            raise(&mut handshake, Ready::READABLE),
            SessionResult::Continue
        );
        assert!(handshake.session.is_handshaking());
        assert!(handshake.session.wants_write());
        assert_eq!(raise(&mut handshake, Ready::HUP), SessionResult::Close);
    }

    /// The end of the stream in the middle of a ClientHello, with no HUP to
    /// announce it.
    ///
    /// TO SEE THIS RED: in `TlsHandshake::readable`, drop the close of
    /// `HandshakeReadFault::Closed`, and the `is_hup() && is_handshaking()` one.
    #[test]
    fn an_eof_before_the_handshake_completes_closes() {
        let (server, mut client) = fresh_pair(Vec::new());
        let mut hello = flight(&mut client);
        hello.truncate(hello.len() / 2);
        let mut handshake = handshake_in_memory(server, hello, 0);
        assert_eq!(
            raise(&mut handshake, Ready::READABLE),
            SessionResult::Continue
        );
        assert!(handshake.session.is_handshaking());
        assert!(handshake.session.wants_read());

        handshake.stream.ended = true;
        assert_eq!(raise(&mut handshake, Ready::READABLE), SessionResult::Close);
    }

    /// A client that is gone, not half-closed: the write of the tickets fails,
    /// and the session closes instead of waiting for room.
    ///
    /// TO SEE THIS RED: make `TlsHandshake::writable` treat every error as
    /// `WouldBlock`.
    #[test]
    fn a_reset_while_tickets_are_blocked_closes() {
        let all = Ready::READABLE | Ready::WRITABLE | Ready::HUP;
        let (mut handshake, _client) = blocked_last_flight(&TLS13, b"", 0, all);
        handshake.stream.reset = true;
        assert_eq!(raise(&mut handshake, Ready::WRITABLE), SessionResult::Close);
    }

    /// Drive a handshake the way `TlsHandshake::ready` does, for one event.
    fn drive(handshake: &mut TlsHandshake<MioStream>) -> SessionResult {
        for _ in 0..16 {
            let interest = handshake.frontend_readiness.filter_interest();
            if interest.is_empty() {
                return SessionResult::Continue;
            }
            if interest.is_readable() {
                let result = handshake.readable();
                if result != SessionResult::Continue {
                    return result;
                }
            }
            if interest.is_writable() {
                let result = handshake.writable();
                if result != SessionResult::Continue {
                    return result;
                }
            }
        }
        panic!("the handshake did not settle within 16 passes");
    }

    /// A ClientHello split over three TCP segments completes on a real
    /// loopback socket registered edge-triggered with mio. After each short
    /// read the handshake drops READABLE, no event is pending, and the next
    /// segment raises the edge that resumes it: stopping on a short read never
    /// leaves the handshake waiting for bytes already queued. The upgrade that
    /// follows the client `Finished` leaves READABLE unset, because the last
    /// read proved the socket empty (#1609).
    #[test]
    fn a_client_hello_in_three_segments_completes_on_a_loopback_socket() {
        use std::io::{Read as _, Write as _};

        use crate::socket::rustls_read_tests::fresh_pair;

        let token = Token(7);
        let mut poll = mio::Poll::new().expect("a poll instance must open");
        let mut events = mio::Events::with_capacity(8);
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("test listener must bind to a loopback port");
        let mut peer = std::net::TcpStream::connect(
            listener
                .local_addr()
                .expect("test listener must report its local address"),
        )
        .expect("loopback connect must complete");
        peer.set_nodelay(true)
            .expect("the client must disable Nagle to send each segment at once");
        let (accepted, _) = listener.accept().expect("the connection must be accepted");
        accepted
            .set_nonblocking(true)
            .expect("mio requires a nonblocking stream");
        let mut stream = MioStream::from_std(accepted);
        crate::socket::register(poll.registry(), &mut stream.0, token, Interest::READABLE)
            .expect("the stream must register");

        let (server, mut client) = fresh_pair(Vec::new());
        let mut handshake = TlsHandshake::new(
            TimeoutContainer::new_empty(std::time::Duration::from_secs(10)),
            server,
            stream,
            token,
            Ulid::generate(),
            None,
        );
        let mut edge_within = |poll: &mut mio::Poll, timeout: std::time::Duration| {
            poll.poll(&mut events, Some(timeout))
                .expect("poll must succeed");
            events
                .iter()
                .any(|event| Token(event.token().0) == token && event.is_readable())
        };
        let edge = std::time::Duration::from_secs(5);
        let quiet = std::time::Duration::from_millis(50);

        let hello = flight(&mut client);
        let third = hello.len() / 3;
        let segments = [
            &hello[..third],
            &hello[third..2 * third],
            &hello[2 * third..],
        ];
        for (index, segment) in segments.iter().enumerate() {
            peer.write_all(segment).expect("the client must send");
            assert!(
                edge_within(&mut poll, edge),
                "segment {index} must raise an edge"
            );
            handshake.update_readiness(token, Ready::READABLE);
            assert_eq!(drive(&mut handshake), SessionResult::Continue);
            assert!(
                !handshake.frontend_readiness.event.is_readable(),
                "segment {index}: the short read must drop READABLE"
            );
            if index + 1 < segments.len() {
                assert!(handshake.session.is_handshaking());
                assert!(
                    !edge_within(&mut poll, quiet),
                    "segment {index}: edge-triggered, nothing new, no event"
                );
                let mut probe = [0u8; 1];
                assert!(
                    matches!(
                        handshake.stream.read(&mut probe),
                        Err(ref e) if e.kind() == ErrorKind::WouldBlock
                    ),
                    "segment {index}: nothing is left queued"
                );
            }
        }
        assert!(
            handshake.session.wants_write(),
            "the whole ClientHello was read and processed"
        );

        // The server flight: write it as `ready` would once WRITABLE fires.
        handshake.update_readiness(token, Ready::WRITABLE);
        assert_eq!(drive(&mut handshake), SessionResult::Continue);
        assert!(!handshake.session.wants_write(), "the server flight is out");

        peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("the client read timeout must set");
        while client.is_handshaking() {
            client
                .read_tls(&mut peer)
                .expect("the client must read the server flight");
            client
                .process_new_packets()
                .expect("the server flight must process cleanly");
        }
        peer.write_all(&flight(&mut client))
            .expect("the client must send its Finished");
        assert!(
            edge_within(&mut poll, edge),
            "the Finished must raise an edge"
        );
        handshake.update_readiness(token, Ready::READABLE);
        assert_eq!(drive(&mut handshake), SessionResult::Upgrade);
        assert!(!handshake.session.is_handshaking());
        assert!(
            !handshake.frontend_readiness.event.is_readable(),
            "the socket is empty: the upgrade must not be handed a READABLE"
        );
    }
}
