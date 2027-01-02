//! The sockets of the kernel, watched by mio.
//!
//! What a worker of production has where a simulation has its own: how a socket is
//! opened and watched, and how the bytes of a session go through it. The rules of a read
//! and of a write are in the parent module, over anything that reads and writes. Here
//! they meet a real socket, and the log lines that only a real socket can fill.

use std::{
    fmt,
    io::{self, ErrorKind, IoSlice, Read, Write},
    net::SocketAddr,
    ops::{Deref, DerefMut},
    os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd},
};

use mio::{
    Registry,
    event::Source,
    net::{TcpListener, TcpStream, UdpSocket},
};
use rustls::ProtocolVersion;
use rusty_ulid::Ulid;
use socket2::{Domain, Protocol, Socket, Type};
use sozu_command_lib::{error, logging::ansi_palette, warn};
use sozu_proto::{
    Interest, Token, incr,
    metrics::names,
    socket::{
        PlainWriteFault, RustlsReadFault, RustlsWriteFault, ServerBindError, SocketResult,
        TransportProtocol, plain_socket_read, plain_socket_write, plain_socket_write_vectored,
    },
    transport::{HttpStream, HttpsStream},
};

use self::stats::socket_snapshot;
use crate::over_mio::FrontRustls;

pub mod stats;
#[cfg(test)]
pub(crate) mod tests;

/// Have the `mio::Poll` of `registry` report the events of `source` under `token`.
pub fn register<S: Source + ?Sized>(
    registry: &Registry,
    source: &mut S,
    token: Token,
    interest: Interest,
) -> std::io::Result<()> {
    registry.register(source, mio::Token(token.0), mio_interest(interest))
}

/// [`register`] for a `source` that already is, to change its `token` or `interest`.
pub fn reregister<S: Source + ?Sized>(
    registry: &Registry,
    source: &mut S,
    token: Token,
    interest: Interest,
) -> std::io::Result<()> {
    registry.reregister(source, mio::Token(token.0), mio_interest(interest))
}

pub(crate) fn mio_interest(interest: Interest) -> mio::Interest {
    match (interest.is_readable(), interest.is_writable()) {
        (true, true) => mio::Interest::READABLE | mio::Interest::WRITABLE,
        (true, false) => mio::Interest::READABLE,
        _ => mio::Interest::WRITABLE,
    }
}

pub trait SocketHandler {
    fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult);
    fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult);
    fn socket_write_vectored(&mut self, _buf: &[std::io::IoSlice]) -> (usize, SocketResult);
    fn socket_wants_write(&self) -> bool {
        false
    }
    fn socket_close(&mut self) {}
    /// Write `buf`, then begin the close [`Self::socket_close`] begins, and
    /// report what [`Self::socket_write`] would for `buf`.
    ///
    /// The close is begun only when the whole of `buf` was accepted, so a
    /// caller that gets back less resumes with the rest and the close still
    /// follows its last byte. A handler without a close of its own does
    /// exactly the two calls; [`FrontRustls`] puts the plaintext and its
    /// `close_notify` behind one flush, so the last application bytes and
    /// the alert leave in one `writev(2)` instead of two.
    fn socket_write_then_close(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        let (size, status) = self.socket_write(buf);
        if size == buf.len() {
            self.socket_close();
        }
        (size, status)
    }
    fn socket_ref(&self) -> &TcpStream;
    fn socket_mut(&mut self) -> &mut TcpStream;
    /// Peer address of this connection, preferring a snapshot taken when the
    /// handler was built over a live `getpeername(2)`.
    ///
    /// `getpeername(2)` fails with `ENOTCONN` the moment the peer resets, so a
    /// live lookup renders `peer=None` on exactly the error lines an operator
    /// reads during an incident. It also reports the transport peer, which on a
    /// PROXY-protocol frontend is the load balancer rather than the client the
    /// rest of the session is logged against.
    ///
    /// Implementations that cache an address ([`SessionTcpStream`],
    /// [`FrontRustls`]) return it and fall back to the live lookup only when
    /// they have none; the raw [`TcpStream`] impl carries no context and has
    /// nothing but the live lookup. Deliberately has no default body: a new
    /// handler must state which of the two it is.
    fn peer_addr(&self) -> Option<SocketAddr>;
    fn protocol(&self) -> TransportProtocol;
    fn read_error(&self);
    fn write_error(&self);
    /// Returns the owning connection's session ULID when known. Used by
    /// `log_socket_context!` to render the `[<session_ulid> - - -]` segment
    /// of the socket-layer log prefix, matching the format used by the
    /// rest of the mux stack. Returns `None` for contextless implementations
    /// (e.g. raw `mio::TcpStream`); the macro renders `-` in the ULID slot.
    fn session_ulid(&self) -> Option<Ulid> {
        None
    }
    /// Bytes the kernel has taken from this handler since it was built
    /// (wrapping), or `None` for a handler that does not count them.
    ///
    /// This is what tells a peer that still reads, however slowly, from one
    /// that stopped (`Mux::client_stopped_reading`,
    /// `crates/proto/src/protocol/mux/mod.rs`). What [`Self::socket_write`]
    /// accepts does not: a TLS handler buffers part of it while the peer
    /// reads nothing.
    fn bytes_sent(&self) -> Option<usize> {
        None
    }
    /// Have the next [`Self::socket_read`] ask the kernel, whatever an earlier one
    /// found. For a caller that reads without an event: a handler that remembers
    /// an empty socket until the next event would answer from that memory.
    fn forget_empty_socket(&mut self) {}
    /// Name `session` in the log lines of this handler from now on, and answer it to
    /// [`Self::session_ulid`]. Nothing to do for a handler that names no session.
    fn rename_session(&mut self, _session: Ulid) {}
    /// Give up on what this handler still holds for its peer: from then on
    /// [`Self::socket_wants_write`] reports nothing to flush. Nothing to do
    /// for a handler that keeps nothing back.
    fn discard_pending(&mut self) {}
    /// Whether a read or a write found that the peer reset the connection.
    /// Both then answer [`SocketResult::Closed`], as they do once the peer
    /// ended its stream. `false` for a handler that does not tell them apart.
    fn was_reset(&self) -> bool {
        false
    }
}

/// Format the socket-layer log prefix `[<session_ulid_or_->]\tSOCKET\tSession(
/// peer=..., local=..., rtt=..., state=..., protocol=...)\t >>>` for a
/// [`SocketHandler`] impl that has `self` in scope. When `$self.session_ulid()`
/// returns `None` (e.g. the raw [`TcpStream`] impl that carries no session
/// context) the ULID slot is rendered as `-` so the column layout stays
/// stable across sessionless plumbing. The `[ulid - - -]` context comes first
/// to stay aligned with `MUX-*`, `PIPE` and `RUSTLS` log lines. Colour scheme
/// comes from [`sozu_command_lib::logging::ansi_palette`] — single source of
/// truth for every `log_*_context!` macro in the proxy.
///
/// `peer` is [`SocketHandler::peer_addr`] — the address the handler cached,
/// falling back to a live `getpeername(2)` only where it has none. Same
/// preference order, and now the same single source, as
/// [`log_socket_module_prefix`] and the `MUX-*` contexts, so every rendering
/// of one connection names one host.
///
/// Spelled as a fully-qualified trait call to foreclose a latent hazard, not
/// to fix a present one: `$self.peer_addr()` compiles clean today and passes
/// every test, because no current expansion sits on a raw [`TcpStream`] — all
/// of them are in the logs of a [`FrontRustls`] over a socket, which has no
/// inherent `peer_addr` for method resolution to prefer. Add one on a bare `mio`
/// [`TcpStream`] and the unqualified form silently picks mio's inherent
/// method instead of this trait's: measured, that slot renders
/// `peer=Ok(127.0.0.1:33587)` beside `local=Some(..)` — an `io::Result` where
/// every other expansion renders an `Option`. The qualification makes that
/// impossible rather than merely unlikely.
///
/// `local`, `rtt`, `state` render per [`log_socket_module_prefix`]'s
/// description; `local` stays a live `getsockname(2)`, which survives what
/// `getpeername(2)` does not.
macro_rules! log_socket_context {
    ($self:expr) => {{
        let (open, reset, grey, gray, white) = sozu_command_lib::logging::ansi_palette();
        let ulid = match $self.session_ulid() {
            Some(ulid) => ulid.to_string(),
            None => "-".to_string(),
        };
        let snapshot = $crate::socket::stats::socket_snapshot($self.socket_ref());
        let rtt = snapshot.as_ref().map(|s| s.rtt);
        let state = snapshot.as_ref().map(|s| s.state);
        format!(
            "[{ulid} - - -]\t{open}SOCKET{reset}\t{grey}Session{reset}({gray}peer{reset}={white}{peer:?}{reset}, {gray}local{reset}={white}{local:?}{reset}, {gray}rtt{reset}={white}{rtt:?}{reset}, {gray}state{reset}={white}{state:?}{reset}, {gray}protocol{reset}={white}{protocol:?}{reset})\t >>>",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            ulid = ulid,
            peer = SocketHandler::peer_addr($self),
            local = $self.socket_ref().local_addr().ok(),
            rtt = rtt,
            state = state,
            protocol = $self.protocol(),
        )
    }};
}
#[cfg(test)]
pub(crate) use log_socket_context;

/// Module-level socket log prefix used from free functions (e.g. the shared
/// `tcp_socket_*` helpers) where `self` is not in scope but the caller can
/// still thread a session `Ulid`, a cached peer address, and the underlying
/// [`TcpStream`] through as parameters. Renders the same
/// `[<ulid> - - -]\tSOCKET\tSession(peer=..., local=..., rtt=..., state=..., protocol=Tcp)\t >>>`
/// prefix as [`log_socket_context!`]; colour scheme via
/// [`sozu_command_lib::logging::ansi_palette`].
///
/// Per-slot semantics:
///
/// - `peer` — prefers the caller-supplied `configured_peer` (cached at
///   [`SessionTcpStream`] construction, immune to ENOTCONN on a socket that
///   failed an asynchronous `connect()`) and falls back to a live
///   `getpeername(2)` lookup when no cache was provided.
/// - `local` — `getsockname(2)`, stays valid across failed connects.
/// - `rtt` / `state` — a single `getsockopt(TCP_INFO)` call via
///   [`stats::socket_snapshot`]; both render as `None` on an FSM state
///   where the kernel rejects the call. `state="SYN_SENT"` is the
///   clearest signal for a failed outbound `connect()`.
/// - `protocol` — hardcoded to `Tcp` (raw-TCP helpers only).
fn log_socket_module_prefix(
    stream: &TcpStream,
    session_ulid: Option<Ulid>,
    configured_peer: Option<SocketAddr>,
) -> String {
    let (open, reset, grey, gray, white) = ansi_palette();
    let ulid = match session_ulid {
        Some(ulid) => ulid.to_string(),
        None => "-".to_string(),
    };
    let snapshot = socket_snapshot(stream);
    let rtt = snapshot.as_ref().map(|s| s.rtt);
    let state = snapshot.as_ref().map(|s| s.state);
    format!(
        "[{ulid} - - -]\t{open}SOCKET{reset}\t{grey}Session{reset}({gray}peer{reset}={white}{peer:?}{reset}, {gray}local{reset}={white}{local:?}{reset}, {gray}rtt{reset}={white}{rtt:?}{reset}, {gray}state{reset}={white}{state:?}{reset}, {gray}protocol{reset}={white}Tcp{reset})\t >>>",
        peer = configured_peer.or_else(|| stream.peer_addr().ok()),
        local = stream.local_addr().ok(),
    )
}

/// Shared read/write/vectored-write logic used by both
/// [`impl SocketHandler for TcpStream`] and
/// [`impl SocketHandler for SessionTcpStream`]. Free-function entry point:
/// `self` is out of scope here, so error logs use [`log_socket_module_prefix`]
/// which renders the same `Session(peer, rtt, protocol)` context as
/// [`log_socket_context!`] by reading from the `stream` + `session_ulid`
/// parameters threaded through each helper. The read itself is
/// [`plain_socket_read`].
pub(crate) fn tcp_socket_read(
    stream: &mut TcpStream,
    buf: &mut [u8],
    session_ulid: Option<Ulid>,
    configured_peer: Option<SocketAddr>,
) -> (usize, SocketResult) {
    session_socket_read(stream, buf, session_ulid, configured_peer, &mut false)
}

/// [`tcp_socket_read`], which also sets `reset` when the peer reset the
/// connection.
fn session_socket_read(
    stream: &mut TcpStream,
    buf: &mut [u8],
    session_ulid: Option<Ulid>,
    configured_peer: Option<SocketAddr>,
    reset: &mut bool,
) -> (usize, SocketResult) {
    let (size, result, fault) = plain_socket_read(stream, buf);
    if let Some(e) = fault {
        match e.kind() {
            // Counted already, and not an error of the proxy.
            ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => *reset = true,
            // Noisy-expected transport failures: backend unreachable,
            // TCP_USER_TIMEOUT expiry, post-close reads. Keep a log line
            // so operators can still trend the rate, but `warn!` — this
            // is reality-at-scale, not a sozu invariant break.
            ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::TimedOut
            | ErrorKind::NotConnected => warn!(
                "{} socket_read error={:?}",
                log_socket_module_prefix(stream, session_ulid, configured_peer),
                e
            ),
            // Genuinely loud variants (`PermissionDenied`, `AddrNotAvailable`,
            // `InvalidInput`/`Data`, …) and the unknown catch-all stay at
            // `error!` so operators keep paging on real misconfig.
            _ => error!(
                "{} socket_read error={:?}",
                log_socket_module_prefix(stream, session_ulid, configured_peer),
                e
            ),
        }
    }
    (size, result)
}

/// Log a [`PlainWriteFault`] with the socket context of [`tcp_socket_read`].
fn log_plain_write_fault(
    stream: &TcpStream,
    session_ulid: Option<Ulid>,
    configured_peer: Option<SocketAddr>,
    fault: PlainWriteFault,
) {
    match fault {
        PlainWriteFault::Reset => {}
        PlainWriteFault::LoopLimit => error!(
            "{} MAX_LOOP_ITERATION reached in TcpStream::socket_write",
            log_socket_module_prefix(stream, session_ulid, configured_peer)
        ),
        PlainWriteFault::Io(e) => match e.kind() {
            // Noisy-expected transport failures (see `tcp_socket_read` for
            // rationale): `warn!`, the `tcp.write.error` counter still bumped
            // so rate-based dashboards stay accurate.
            ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::TimedOut
            | ErrorKind::NotConnected => warn!(
                "{} socket_write error={:?}",
                log_socket_module_prefix(stream, session_ulid, configured_peer),
                e
            ),
            //FIXME: timeout and other common errors should be sent up
            _ => error!(
                "{} socket_write error={:?}",
                log_socket_module_prefix(stream, session_ulid, configured_peer),
                e
            ),
        },
    }
}

fn tcp_socket_write(
    stream: &mut TcpStream,
    buf: &[u8],
    session_ulid: Option<Ulid>,
    configured_peer: Option<SocketAddr>,
    reset: &mut bool,
) -> (usize, SocketResult) {
    let (size, result, fault) = plain_socket_write(stream, buf);
    if let Some(fault) = fault {
        *reset |= matches!(fault, PlainWriteFault::Reset);
        log_plain_write_fault(stream, session_ulid, configured_peer, fault);
    }
    (size, result)
}

fn tcp_socket_write_vectored(
    stream: &mut TcpStream,
    bufs: &[std::io::IoSlice],
    session_ulid: Option<Ulid>,
    configured_peer: Option<SocketAddr>,
    reset: &mut bool,
) -> (usize, SocketResult) {
    let (size, result, fault) = plain_socket_write_vectored(stream, bufs);
    if let Some(fault) = fault {
        *reset |= matches!(fault, PlainWriteFault::Reset);
        log_plain_write_fault(stream, session_ulid, configured_peer, fault);
    }
    (size, result)
}

/// Make a [`Transport`] of `$connection`, whose bytes go through a socket of the kernel.
/// That socket is behind the [`SocketHandler`] that `$connection` is, or that it holds in
/// its field `$field`.
macro_rules! transport_over_socket {
    ($connection:ty $(, $field:tt)?) => {
        const _: () = {
            #[cfg(all(target_os = "linux", feature = "splice"))]
            use std::os::fd::AsRawFd;
            use std::{
                io::{self, ErrorKind, IoSlice, Read, Write},
                net::{Shutdown, SocketAddr},
                time::Duration,
            };

            use rusty_ulid::Ulid;
            #[cfg(all(target_os = "linux", feature = "splice"))]
            use $crate::splice;
            #[cfg(all(target_os = "linux", feature = "splice"))]
            use sozu_proto::transport::SplicePipe;
            use sozu_proto::{
                socket::{SocketResult, TransportProtocol},
                transport::Transport,
            };
            use $crate::socket::{SocketHandler, stats::socket_rtt};

            impl Transport for $connection {
                fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
                    SocketHandler::socket_read(&mut (*self)$(.$field)?, buf)
                }

                fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
                    SocketHandler::socket_write(&mut (*self)$(.$field)?, buf)
                }

                fn socket_write_vectored(&mut self, bufs: &[IoSlice]) -> (usize, SocketResult) {
                    SocketHandler::socket_write_vectored(&mut (*self)$(.$field)?, bufs)
                }

                fn socket_wants_write(&self) -> bool {
                    SocketHandler::socket_wants_write(&(*self)$(.$field)?)
                }

                fn bytes_sent(&self) -> Option<usize> {
                    SocketHandler::bytes_sent(&(*self)$(.$field)?)
                }

                fn forget_empty_socket(&mut self) {
                    SocketHandler::forget_empty_socket(&mut (*self)$(.$field)?)
                }

                fn rename_session(&mut self, session: Ulid) {
                    SocketHandler::rename_session(&mut (*self)$(.$field)?, session)
                }

                fn discard_pending(&mut self) {
                    SocketHandler::discard_pending(&mut (*self)$(.$field)?)
                }

                fn was_reset(&self) -> bool {
                    SocketHandler::was_reset(&(*self)$(.$field)?)
                }

                fn socket_close(&mut self) {
                    SocketHandler::socket_close(&mut (*self)$(.$field)?)
                }

                fn socket_write_then_close(&mut self, buf: &[u8]) -> (usize, SocketResult) {
                    SocketHandler::socket_write_then_close(&mut (*self)$(.$field)?, buf)
                }

                fn protocol(&self) -> TransportProtocol {
                    SocketHandler::protocol(&(*self)$(.$field)?)
                }

                fn peer_addr(&self) -> Option<SocketAddr> {
                    SocketHandler::peer_addr(&(*self)$(.$field)?)
                }

                fn local_addr(&self) -> Option<SocketAddr> {
                    SocketHandler::socket_ref(&(*self)$(.$field)?).local_addr().ok()
                }

                fn raw_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                    SocketHandler::socket_mut(&mut (*self)$(.$field)?).read(buf)
                }

                fn raw_write(&mut self, buf: &[u8]) -> io::Result<usize> {
                    SocketHandler::socket_mut(&mut (*self)$(.$field)?).write(buf)
                }

                fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
                    SocketHandler::socket_ref(&(*self)$(.$field)?).peek(buf)
                }

                fn shutdown(&self, how: Shutdown) -> io::Result<()> {
                    SocketHandler::socket_ref(&(*self)$(.$field)?).shutdown(how)
                }

                fn connect_outcome(&self) -> io::Result<bool> {
                    // The kernel leaves the reason of a failed connect in `SO_ERROR`. An empty
                    // one proves nothing alone: the connect may still be in progress, and only
                    // then the socket has no peer.
                    if let Some(error) = SocketHandler::socket_ref(&(*self)$(.$field)?).take_error()? {
                        return Err(error);
                    }
                    // `socket2` rather than `TcpStream::peer_addr`, which refuses the AF_UNIX
                    // address of a backend reached through its `unix_path`
                    // (`connect_backend`, `crates/runtime-mio/src/network.rs`).
                    match socket2::SockRef::from(SocketHandler::socket_ref(&(*self)$(.$field)?)).peer_addr() {
                        Ok(_) => Ok(true),
                        Err(error) if error.kind() == ErrorKind::NotConnected => Ok(false),
                        Err(error) => Err(error),
                    }
                }

                fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
                    SocketHandler::socket_ref(&(*self)$(.$field)?).set_nodelay(nodelay)
                }

                fn rtt(&self) -> Option<Duration> {
                    socket_rtt(SocketHandler::socket_ref(&(*self)$(.$field)?))
                }

                #[cfg(all(target_os = "linux", feature = "splice"))]
                fn descriptor(&self) -> Option<&dyn AsRawFd> {
                    Some(SocketHandler::socket_ref(&(*self)$(.$field)?))
                }

                #[cfg(all(target_os = "linux", feature = "splice"))]
                fn splice_pipe(&self) -> Option<SplicePipe> {
                    splice::splice_pipe()
                }
            }
        };
    };
}
#[cfg(test)]
pub(crate) use transport_over_socket;

// A test may run a session over a bare socket.
#[cfg(test)]
transport_over_socket!(TcpStream);
#[cfg(test)]
transport_over_socket!(FrontRustls);

/// A connection of the kernel that mio watches: one of TCP, or the Unix socket of a
/// backend (`connect_backend`, `crates/runtime-mio/src/network.rs`).
pub struct MioStream(pub TcpStream);

impl MioStream {
    /// `stream`, which must not block (`TcpStream::from_std` of mio).
    pub fn from_std(stream: std::net::TcpStream) -> Self {
        Self(TcpStream::from_std(stream))
    }
}

impl Deref for MioStream {
    type Target = TcpStream;

    fn deref(&self) -> &TcpStream {
        &self.0
    }
}

impl DerefMut for MioStream {
    fn deref_mut(&mut self) -> &mut TcpStream {
        &mut self.0
    }
}

impl From<TcpStream> for MioStream {
    fn from(stream: TcpStream) -> Self {
        Self(stream)
    }
}

impl From<MioStream> for TcpStream {
    fn from(stream: MioStream) -> Self {
        stream.0
    }
}

/// As its socket, whose addresses and descriptor the logs show.
impl fmt::Debug for MioStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl AsFd for MioStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl AsRawFd for MioStream {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Read for MioStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for MioStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    /// Every slice at once, as the socket takes them. The provided method writes the first
    /// one alone.
    fn write_vectored(&mut self, bufs: &[IoSlice]) -> io::Result<usize> {
        self.0.write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

transport_over_socket!(MioStream, 0);

impl SocketHandler for TcpStream {
    fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
        tcp_socket_read(self, buf, None, None)
    }

    fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        tcp_socket_write(self, buf, None, None, &mut false)
    }

    fn socket_write_vectored(&mut self, bufs: &[std::io::IoSlice]) -> (usize, SocketResult) {
        tcp_socket_write_vectored(self, bufs, None, None, &mut false)
    }

    fn socket_ref(&self) -> &TcpStream {
        self
    }

    fn socket_mut(&mut self) -> &mut TcpStream {
        self
    }

    /// No context to cache: a bare stream is all there is, so this is the live
    /// lookup and renders `None` once the peer has reset. Call sites that need
    /// a surviving address use [`SessionTcpStream`] or [`FrontRustls`].
    /// Fully-qualified so it reads as the inherent `mio` method, not a
    /// recursive call into the trait method being defined.
    fn peer_addr(&self) -> Option<SocketAddr> {
        TcpStream::peer_addr(self).ok()
    }

    fn protocol(&self) -> TransportProtocol {
        TransportProtocol::Tcp
    }

    fn read_error(&self) {
        incr!(names::tcp::READ_ERROR);
    }

    fn write_error(&self) {
        incr!(names::tcp::WRITE_ERROR);
    }
}

/// [`TcpStream`] wrapped with the owning session's ULID. Exists so plain-TCP
/// frontends and backends inside the mux stack can prefix SOCKET-layer error
/// logs with `[<session_ulid> - - -]`, matching what TLS-wrapped frontends
/// already do via [`FrontRustls::session_ulid`].
///
/// The inner [`MioStream`] is exposed directly so mio registration sites can
/// borrow it as-is; the outer type only participates in the [`SocketHandler`]
/// trait dispatch.
#[derive(Debug)]
pub struct SessionTcpStream {
    pub stream: MioStream,
    pub session_ulid: Ulid,
    /// Peer address cached at construction. For backend-facing sockets
    /// (created from a nonblocking `connect()` in `Mux::dial_backend`) this is
    /// the cluster-configured backend address — reliable across ENOTCONN
    /// after a failed handshake, which is the sharp case that motivates the
    /// cache. For frontend-facing sockets constructed from an accepted
    /// `TcpStream`, this is the client's peer address — identical to what a
    /// live `getpeername(2)` would return, but threaded through the same
    /// plumbing for uniformity. Used as the preferred source of truth for
    /// the `peer=` slot in `log_socket_module_prefix`, falling back to a
    /// live lookup when `None`.
    pub configured_peer: Option<SocketAddr>,
    /// Bytes the kernel has taken from this handler (wrapping). See
    /// [`SocketHandler::bytes_sent`].
    bytes_sent: usize,
    /// See [`SocketHandler::was_reset`]. The kernel says it once, to the first
    /// call that follows.
    reset: bool,
}

/// The connection alone, for a [`Pipe`](sozu_proto::protocol::Pipe), whose own log lines name
/// the session.
impl From<SessionTcpStream> for MioStream {
    fn from(socket: SessionTcpStream) -> Self {
        socket.stream
    }
}

impl AsRef<MioStream> for SessionTcpStream {
    fn as_ref(&self) -> &MioStream {
        &self.stream
    }
}

impl AsMut<MioStream> for SessionTcpStream {
    fn as_mut(&mut self) -> &mut MioStream {
        &mut self.stream
    }
}

impl HttpStream for MioStream {
    type Named = SessionTcpStream;

    fn named(self, session: Ulid, peer: Option<SocketAddr>) -> SessionTcpStream {
        SessionTcpStream::new(self, session, peer)
    }
}

impl HttpsStream for MioStream {
    type Secured = MioTlsStream;
}

impl SessionTcpStream {
    pub fn new(
        stream: impl Into<MioStream>,
        session_ulid: Ulid,
        configured_peer: Option<SocketAddr>,
    ) -> Self {
        Self {
            stream: stream.into(),
            session_ulid,
            configured_peer,
            bytes_sent: 0,
            reset: false,
        }
    }
}

transport_over_socket!(SessionTcpStream);

impl SocketHandler for SessionTcpStream {
    fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
        session_socket_read(
            &mut self.stream.0,
            buf,
            Some(self.session_ulid),
            self.configured_peer,
            &mut self.reset,
        )
    }

    fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        let (size, result) = tcp_socket_write(
            &mut self.stream.0,
            buf,
            Some(self.session_ulid),
            self.configured_peer,
            &mut self.reset,
        );
        self.bytes_sent = self.bytes_sent.wrapping_add(size);
        (size, result)
    }

    fn socket_write_vectored(&mut self, bufs: &[std::io::IoSlice]) -> (usize, SocketResult) {
        let (size, result) = tcp_socket_write_vectored(
            &mut self.stream.0,
            bufs,
            Some(self.session_ulid),
            self.configured_peer,
            &mut self.reset,
        );
        self.bytes_sent = self.bytes_sent.wrapping_add(size);
        (size, result)
    }

    fn socket_ref(&self) -> &TcpStream {
        &self.stream.0
    }

    fn socket_mut(&mut self) -> &mut TcpStream {
        &mut self.stream.0
    }

    /// Same preference order as `log_socket_module_prefix` (private, so not
    /// linked), which this type's
    /// I/O helpers already feed `configured_peer` into — one address for both
    /// the `SOCKET` and `MUX-*` renderings of the same connection.
    fn peer_addr(&self) -> Option<SocketAddr> {
        self.configured_peer
            .or_else(|| self.stream.0.peer_addr().ok())
    }

    fn protocol(&self) -> TransportProtocol {
        TransportProtocol::Tcp
    }

    fn read_error(&self) {
        incr!(names::tcp::READ_ERROR);
    }

    fn write_error(&self) {
        incr!(names::tcp::WRITE_ERROR);
    }

    fn session_ulid(&self) -> Option<Ulid> {
        Some(self.session_ulid)
    }

    fn rename_session(&mut self, session: Ulid) {
        self.session_ulid = session;
    }

    fn bytes_sent(&self) -> Option<usize> {
        Some(self.bytes_sent)
    }

    fn was_reset(&self) -> bool {
        self.reset
    }
}

/// The TLS connection of a client over a socket of the kernel, as the multiplexer and the
/// tunnel of an upgrade have it: a [`FrontRustls`], and the log lines of its socket.
#[derive(Debug)]
pub struct MioTlsStream(FrontRustls);

impl From<FrontRustls> for MioTlsStream {
    fn from(connection: FrontRustls) -> Self {
        Self(connection)
    }
}

impl AsRef<FrontRustls> for MioTlsStream {
    fn as_ref(&self) -> &FrontRustls {
        &self.0
    }
}

impl AsMut<FrontRustls> for MioTlsStream {
    fn as_mut(&mut self) -> &mut FrontRustls {
        &mut self.0
    }
}

impl Deref for MioTlsStream {
    type Target = FrontRustls;

    fn deref(&self) -> &FrontRustls {
        &self.0
    }
}

impl DerefMut for MioTlsStream {
    fn deref_mut(&mut self) -> &mut FrontRustls {
        &mut self.0
    }
}

transport_over_socket!(MioTlsStream, 0);

/// Log what made `method` of `connection` fail, with the context of its socket.
fn log_rustls_write_fault(connection: &FrontRustls, method: &str, fault: RustlsWriteFault) {
    match fault {
        RustlsWriteFault::LoopLimit => error!(
            "{} MAX_LOOP_ITERATION reached in FrontRustls::{}",
            log_socket_context!(connection),
            method
        ),
        RustlsWriteFault::Plaintext(e) => error!(
            "{} could not write data to TLS stream: {:?}",
            log_socket_context!(connection),
            e
        ),
        RustlsWriteFault::Records(e) => error!(
            "{} could not write TLS stream to socket: {:?}",
            log_socket_context!(connection),
            e
        ),
        RustlsWriteFault::Flush(e) => error!(
            "{} could not flush TLS stream to socket: {:?}",
            log_socket_context!(connection),
            e
        ),
    }
}

impl SocketHandler for FrontRustls {
    fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
        let (size, result, fault) = self.read_plaintext(buf);
        match fault {
            None => {}
            Some(RustlsReadFault::LoopLimit) => {
                error!(
                    "{} MAX_LOOP_ITERATION reached in FrontRustls::socket_read",
                    log_socket_context!(self)
                );
                incr!(names::rustls::READ_INFINITE_LOOP_ERROR);
            }
            Some(RustlsReadFault::ReadTls(e)) => error!(
                "{} could not read TLS stream from socket: {:?}",
                log_socket_context!(self),
                e
            ),
            Some(RustlsReadFault::ProcessPackets(e)) => error!(
                "{} could not process read TLS packets: {:?}",
                log_socket_context!(self),
                e
            ),
            Some(RustlsReadFault::Plaintext(e)) => error!(
                "{} could not read data from TLS stream: {:?}",
                log_socket_context!(self),
                e
            ),
        }
        (size, result)
    }

    fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        let (size, result, fault) = self.write_plaintext(buf);
        if let Some(fault) = fault {
            log_rustls_write_fault(self, "socket_write", fault);
        }
        (size, result)
    }

    fn socket_write_vectored(&mut self, bufs: &[std::io::IoSlice]) -> (usize, SocketResult) {
        let (size, result, fault) = self.write_plaintext_vectored(bufs);
        if let Some(fault) = fault {
            log_rustls_write_fault(self, "socket_write_vectored", fault);
        }
        (size, result)
    }

    fn socket_close(&mut self) {
        self.session.send_close_notify();
    }

    fn socket_write_then_close(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        let (size, result, fault) = self.write_plaintext_then_close(buf);
        if let Some(fault) = fault {
            log_rustls_write_fault(self, "socket_write", fault);
        }
        (size, result)
    }

    fn socket_wants_write(&self) -> bool {
        self.holds_records()
    }

    fn bytes_sent(&self) -> Option<usize> {
        Some(self.bytes_sent)
    }

    fn forget_empty_socket(&mut self) {
        self.recv_memory.forget_empty_socket();
    }

    fn discard_pending(&mut self) {
        self.peer_reset = true;
    }

    fn socket_ref(&self) -> &TcpStream {
        &self.stream.0
    }

    fn socket_mut(&mut self) -> &mut TcpStream {
        &mut self.stream.0
    }

    /// No production route reaches the fallback any more. The expect-proxy
    /// route gets there only through `upgrade_expect`, which returns `None`
    /// unless both PROXY addresses parse, so `peer_address` is `Some` by the
    /// time a handshake exists; the direct route seeds it in
    /// `HttpsSession::new` (`https.rs`) with the address `accept(2)` returned
    /// with the socket, which cannot fail the way `getpeername(2)` can. The
    /// arm stays as defence in depth: a handler built without a peer would
    /// otherwise blank the `peer=` slot of a healthy connection. Do not
    /// delete it — `https::tests::front_rustls_peer_addr_falls_back_to_the_live_lookup`
    /// builds such a handler by hand and fails without it.
    fn peer_addr(&self) -> Option<SocketAddr> {
        self.configured_peer
            .or_else(|| self.stream.0.peer_addr().ok())
    }

    fn protocol(&self) -> TransportProtocol {
        self.session
            .protocol_version()
            .map(|version| match version {
                ProtocolVersion::SSLv2 => TransportProtocol::Ssl2,
                ProtocolVersion::SSLv3 => TransportProtocol::Ssl3,
                ProtocolVersion::TLSv1_0 => TransportProtocol::Tls1_0,
                ProtocolVersion::TLSv1_1 => TransportProtocol::Tls1_1,
                ProtocolVersion::TLSv1_2 => TransportProtocol::Tls1_2,
                ProtocolVersion::TLSv1_3 => TransportProtocol::Tls1_3,
                _ => TransportProtocol::Tls1_3,
            })
            .unwrap_or(TransportProtocol::Tcp)
    }

    fn read_error(&self) {
        incr!(names::rustls::READ_ERROR);
    }

    fn write_error(&self) {
        incr!(names::rustls::WRITE_ERROR);
    }

    fn session_ulid(&self) -> Option<Ulid> {
        Some(self.session_ulid)
    }
}

/// Bind `sock`, the listening socket for `addr`, to the network `interface`
/// (`SO_BINDTODEVICE`), before `bind(2)`: the listener then accepts only what
/// arrives through that interface, whatever address it holds, which is what
/// lets a listener follow an interface whose address is not known ahead (a
/// WireGuard `wg0`). `None` leaves the socket unbound, as before interfaces
/// existed.
///
/// The option is set before `bind(2)` so that two listeners on the same
/// address, bound to different interfaces, can both bind under
/// `SO_REUSEADDR`/`SO_REUSEPORT`. It survives the SCM hand-off of an upgrade:
/// it is a property of the socket, not of the process.
fn bind_to_device(
    sock: &Socket,
    addr: SocketAddr,
    interface: Option<&str>,
) -> Result<(), ServerBindError> {
    let Some(interface) = interface else {
        return Ok(());
    };
    #[cfg(target_os = "linux")]
    {
        sock.bind_device(Some(interface.as_bytes()))
            .map_err(|error| ServerBindError::BindToDevice {
                address: addr,
                interface: interface.to_owned(),
                error,
            })?;
        debug_assert!(
            sock.device().map_or(true, |device| device.as_deref()
                == Some(interface.as_bytes())),
            "a socket bound to an interface must report that interface"
        );
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = sock;
        Err(ServerBindError::BindToDeviceUnsupported {
            address: addr,
            interface: interface.to_owned(),
        })
    }
}

/// Why the listener `address` got no socket, with the remedy when the system forbids it.
fn refused_bind(
    address: SocketAddr,
    protocol: &'static str,
    error: std::io::Error,
) -> ServerBindError {
    if error.kind() == ErrorKind::PermissionDenied {
        ServerBindError::BindDenied {
            address,
            protocol,
            error,
        }
    } else {
        ServerBindError::BindError(error)
    }
}

pub fn server_bind(
    addr: SocketAddr,
    interface: Option<&str>,
) -> Result<TcpListener, ServerBindError> {
    let sock = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))
        .map_err(ServerBindError::SocketCreationError)?;

    bind_to_device(&sock, addr, interface)?;

    // set so_reuseaddr, but only on unix (mirrors what libstd does)
    if cfg!(unix) {
        sock.set_reuse_address(true)
            .map_err(ServerBindError::SetReuseAddress)?;
    }

    sock.set_reuse_port(true)
        .map_err(ServerBindError::SetReusePort)?;

    sock.bind(&addr.into())
        .map_err(|error| refused_bind(addr, "tcp", error))?;

    sock.set_nonblocking(true)
        .map_err(ServerBindError::SetNonBlocking)?;

    // listen
    // FIXME: make the backlog configurable?
    sock.listen(1024).map_err(ServerBindError::Listen)?;

    // Post-conditions (invariant violations only — every fallible syscall above
    // already returns an error; these `debug_assert!`s catch a flag we *set*
    // silently not sticking, which would be our own logic bug, not a syscall
    // failure on network input). The getters return `io::Result`; we only
    // assert when the kernel answers, degrading to a no-op on the rare query
    // failure so we never panic on a dying fd.
    if let Ok(nonblocking) = sock.nonblocking() {
        debug_assert!(
            nonblocking,
            "server_bind must return a non-blocking socket (the worker event loop is edge-triggered)"
        );
    }
    // `SO_REUSEPORT` is set on every platform; assert it stuck so a SCM hand-off
    // across a hot-upgrade can re-bind the same address.
    #[cfg(unix)]
    if let Ok(reuse_port) = sock.reuse_port() {
        debug_assert!(
            reuse_port,
            "server_bind must set SO_REUSEPORT so the listener survives a hot-upgrade re-bind"
        );
    }
    // `SO_REUSEADDR` is unix-only here (mirrors libstd).
    #[cfg(unix)]
    if let Ok(reuse_address) = sock.reuse_address() {
        debug_assert!(
            reuse_address,
            "server_bind must set SO_REUSEADDR on unix (mirrors libstd)"
        );
    }
    // A bound STREAM socket carries a local address in the requested family.
    if let Ok(local) = sock.local_addr() {
        debug_assert_eq!(
            local.is_ipv4(),
            addr.is_ipv4(),
            "bound socket family must match the requested address family"
        );
        debug_assert_eq!(
            local.is_ipv6(),
            addr.is_ipv6(),
            "bound socket family must match the requested address family"
        );
    }

    Ok(TcpListener::from_std(sock.into()))
}

/// Bind a non-blocking UDP listener socket on `addr`.
///
/// Mirrors [`server_bind`] but for DGRAM: `SO_REUSEADDR` (unix) + `SO_REUSEPORT`
/// so the socket can be SCM-passed and re-bound across a hot-upgrade, then
/// `bind` + non-blocking. Unlike TCP there is **no `listen()`** — a UDP socket
/// receives datagrams directly. The returned `mio::net::UdpSocket` is the one
/// listener socket the UDP datapath demuxes many flows over (one-socket-many-
/// flows; per-flow return sockets are created by [`udp_connect`]).
pub fn udp_bind(addr: SocketAddr, interface: Option<&str>) -> Result<UdpSocket, ServerBindError> {
    let sock = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))
        .map_err(ServerBindError::SocketCreationError)?;

    bind_to_device(&sock, addr, interface)?;

    // set so_reuseaddr, but only on unix (mirrors what libstd does)
    if cfg!(unix) {
        sock.set_reuse_address(true)
            .map_err(ServerBindError::SetReuseAddress)?;
    }

    sock.set_reuse_port(true)
        .map_err(ServerBindError::SetReusePort)?;

    sock.bind(&addr.into())
        .map_err(|error| refused_bind(addr, "udp", error))?;

    sock.set_nonblocking(true)
        .map_err(ServerBindError::SetNonBlocking)?;

    // No `listen()` for DGRAM sockets.

    // Post-conditions — same rationale as `server_bind`: assert the flags we set
    // stuck (logic bug if not), degrading to a no-op when the kernel refuses the
    // query so a dying fd never panics. There is deliberately no `listen()`
    // check here: DGRAM sockets are never listened on.
    if let Ok(nonblocking) = sock.nonblocking() {
        debug_assert!(
            nonblocking,
            "udp_bind must return a non-blocking socket (the worker event loop is edge-triggered)"
        );
    }
    #[cfg(unix)]
    if let Ok(reuse_port) = sock.reuse_port() {
        debug_assert!(
            reuse_port,
            "udp_bind must set SO_REUSEPORT so the listener survives a hot-upgrade re-bind"
        );
    }
    #[cfg(unix)]
    if let Ok(reuse_address) = sock.reuse_address() {
        debug_assert!(
            reuse_address,
            "udp_bind must set SO_REUSEADDR on unix (mirrors libstd / server_bind)"
        );
    }
    if let Ok(local) = sock.local_addr() {
        debug_assert_eq!(
            local.is_ipv4(),
            addr.is_ipv4(),
            "bound UDP socket family must match the requested address family"
        );
        debug_assert_eq!(
            local.is_ipv6(),
            addr.is_ipv6(),
            "bound UDP socket family must match the requested address family"
        );
    }

    Ok(UdpSocket::from_std(sock.into()))
}

/// Create a non-blocking **connected** per-flow upstream UDP socket toward
/// `backend`.
///
/// The socket is bound to an ephemeral local port (family matched to the
/// backend) and `connect`-ed to the backend address. A connected UDP socket
/// "only receives from the connected address" (`connect(2)`), so its fd is the
/// symmetric-NAT return-demux key for one flow: the shell registers
/// `upstream_token -> FlowId` and feeds anything that arrives on it back into
/// the manager as a `BackendDatagram`. `send` (not `send_to`) is then used for
/// the forward path. Errors (`EMFILE`/`ENFILE`/connect refusal) bubble up so
/// the caller can shed the flow rather than panic.
///
/// On Linux the socket is created non-blocking and close-on-exec in the one
/// `socket(2)` call (`SOCK_NONBLOCK | SOCK_CLOEXEC`; `Socket::new` adds the
/// latter), so a new flow costs `socket`, `bind`, `connect` and no `fcntl(2)`.
/// Other platforms keep the `set_nonblocking` round trip. The post-condition
/// queries (`fcntl(F_GETFL)`, `getsockname(2)`, `getpeername(2)`) only feed
/// `debug_assert!`s, so they are compiled out of release builds.
pub fn udp_connect(backend: SocketAddr) -> Result<UdpSocket, ServerBindError> {
    let unspecified: SocketAddr = match backend {
        SocketAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    // The ephemeral bind address must be in the backend's family with port 0,
    // or the subsequent `connect` would mix families / pin a wrong local port.
    debug_assert_eq!(
        unspecified.is_ipv4(),
        backend.is_ipv4(),
        "ephemeral bind family must match the backend family"
    );
    debug_assert_eq!(
        unspecified.port(),
        0,
        "ephemeral bind must use port 0 so the kernel picks the source port"
    );
    // Linux takes `O_NONBLOCK` at creation, which saves the `F_GETFL`/`F_SETFL`
    // pair of `set_nonblocking` on every new flow.
    #[cfg(target_os = "linux")]
    let ty = Type::DGRAM.nonblocking();
    #[cfg(not(target_os = "linux"))]
    let ty = Type::DGRAM;
    let sock = Socket::new(Domain::for_address(backend), ty, Some(Protocol::UDP))
        .map_err(ServerBindError::SocketCreationError)?;

    sock.bind(&unspecified.into())
        .map_err(ServerBindError::BindError)?;
    #[cfg(not(target_os = "linux"))]
    sock.set_nonblocking(true)
        .map_err(ServerBindError::SetNonBlocking)?;
    // `connect` on a DGRAM socket pins the return 4-tuple; a non-blocking
    // connect on UDP completes immediately (no handshake).
    sock.connect(&backend.into())
        .map_err(ServerBindError::BindError)?;

    // Post-conditions — assert the flag/connect state stuck (logic bug if not),
    // degrading to a no-op when the kernel refuses the query so a dying fd never
    // panics on this network-facing path. Each query is a syscall that only
    // feeds a `debug_assert!`, so release builds skip them on this per-flow path.
    #[cfg(debug_assertions)]
    {
        if let Ok(nonblocking) = sock.nonblocking() {
            debug_assert!(
                nonblocking,
                "udp_connect must return a non-blocking socket (the worker event loop is edge-triggered)"
            );
        }
        // The connected return socket's local addr family must match the backend,
        // and the kernel must have assigned a concrete source port (no longer 0).
        if let Ok(local) = sock.local_addr() {
            debug_assert_eq!(
                local.is_ipv4(),
                backend.is_ipv4(),
                "connected UDP socket family must match the backend family"
            );
            if let Some(local) = local.as_socket() {
                debug_assert_ne!(
                    local.port(),
                    0,
                    "connect must bind a concrete ephemeral source port (the return-demux key)"
                );
            }
        }
        // `connect` pinned the peer 4-tuple — `getpeername(2)` must echo the backend.
        if let Ok(peer) = sock.peer_addr()
            && let Some(peer) = peer.as_socket()
        {
            debug_assert_eq!(
                peer, backend,
                "connect must pin the peer to the requested backend (symmetric-NAT return-demux key)"
            );
        }
    }

    Ok(UdpSocket::from_std(sock.into()))
}
