//! The connection under a protocol state machine, without the runtime around it.
//!
//! [`Transport`] is what a protocol state machine needs: the bytes, how a read or a
//! write ended, and a few questions about the connection. A socket of the kernel is
//! one, through the `SocketHandler` of `sozu_runtime_mio::socket` that hands out its
//! `TcpStream`. A connection held in memory can be one too, and then it decides when a
//! read is short, when a write is refused and when the peer goes away.
//!
//! The two traits share their method names, so that code can move from one to the
//! other as it is. They live in two modules because a concrete socket has both:
//! a file that imports only one never has to say which it means.
//!
//! [`Network`] is where those connections come from: it dials the backends, and
//! reports the events of the connections it watches. [`HttpStream`] and
//! [`HttpsStream`] say what the sessions of these protocols make of one.

#[cfg(all(target_os = "linux", feature = "splice"))]
use std::os::fd::{AsRawFd, RawFd};
use std::{
    fmt,
    io::{self, ErrorKind, IoSlice, Read, Write},
    net::{Shutdown, SocketAddr},
    rc::Rc,
    time::Duration,
};

use rusty_ulid::Ulid;

use crate::{
    Interest, Token,
    socket::{
        FrontRustls, ServerBindError, SocketResult, TransportProtocol, plain_socket_read,
        plain_socket_write, plain_socket_write_vectored,
    },
};

/// One connection, as a protocol state machine sees it.
///
/// # Events
///
/// No call waits. What a call cannot do now, an event announces later, and each
/// event comes **once**, when the connection changes (epoll's edge trigger). An
/// implementation and the state machine above it share this rule:
///
/// - [`SocketResult::WouldBlock`] uses up what was announced. What arrives after
///   the call (bytes, room, the end of the stream) comes with a new event.
/// - [`SocketResult::Continue`] does not. No event will repeat what is still
///   there, and the state machine has to remember that it can go on.
/// - What an event already announced is not announced again, even when a call
///   stopped before it. The last bytes and the end of the stream often come in
///   one event, readable and hang-up together. The read that takes the bytes is
///   short and answers `WouldBlock`, and only a further read sees `Closed`: the
///   state machine makes it because it remembers the hang-up.
///
/// # TLS
///
/// `socket_*` moves the bytes of the application. [`Self::raw_read`],
/// [`Self::raw_write`] and [`Self::peek`] move those of the socket, which are
/// records once TLS has begun.
///
/// # Example
///
/// What is written to this connection comes back. It names no socket.
///
/// ```
/// use std::{
///     io::{self, ErrorKind, IoSlice, Read, Write},
///     net::{Shutdown, SocketAddr},
/// };
///
/// use sozu_proto::{
///     socket::{SocketResult, TransportProtocol},
///     transport::{self, Transport},
/// };
///
/// /// What was written, and not read yet.
/// #[derive(Default)]
/// struct Echo(Vec<u8>);
///
/// impl Read for Echo {
///     fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
///         let size = self.peek(buf)?;
///         self.0.drain(..size);
///         Ok(size)
///     }
/// }
///
/// impl Transport for Echo {
///     fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
///         transport::read_stream(self, buf)
///     }
///     fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
///         transport::write_stream(&mut self.0, buf)
///     }
///     fn socket_write_vectored(&mut self, bufs: &[IoSlice]) -> (usize, SocketResult) {
///         transport::write_stream_vectored(&mut self.0, bufs)
///     }
///     fn protocol(&self) -> TransportProtocol {
///         TransportProtocol::Tcp
///     }
///     fn peer_addr(&self) -> Option<SocketAddr> {
///         None
///     }
///     fn local_addr(&self) -> Option<SocketAddr> {
///         None
///     }
///     fn raw_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
///         self.read(buf)
///     }
///     fn raw_write(&mut self, buf: &[u8]) -> io::Result<usize> {
///         self.0.write(buf)
///     }
///     fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
///         if self.0.is_empty() {
///             return Err(ErrorKind::WouldBlock.into());
///         }
///         self.0.as_slice().read(buf)
///     }
///     fn shutdown(&self, _how: Shutdown) -> io::Result<()> {
///         Ok(())
///     }
///     fn connect_outcome(&self) -> io::Result<bool> {
///         Ok(true)
///     }
///     fn set_nodelay(&self, _nodelay: bool) -> io::Result<()> {
///         Ok(())
///     }
/// }
///
/// let mut echo = Echo::default();
/// assert_eq!(echo.socket_write(b"hello"), (5, SocketResult::Continue));
/// let mut buf = [0; 8];
/// assert_eq!(echo.socket_read(&mut buf), (5, SocketResult::WouldBlock));
/// assert_eq!(&buf[..5], b"hello");
/// ```
pub trait Transport {
    /// Read what has arrived into `buf`. The answer says how many bytes, and how
    /// the read ended:
    ///
    /// - `Continue`: `buf` is full, and more bytes may be there already;
    /// - `WouldBlock`: nothing is left to read, after some bytes or none;
    /// - `Closed`: the peer ended its stream or reset the connection. Bytes that
    ///   come with it are the last ones, and no later read brings any;
    /// - `Error`: the connection failed, and the session has to end.
    ///
    /// An empty `buf` answers `(0, Continue)`, which says nothing about the peer.
    fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult);

    /// Hand `buf` over to be sent. The answer says how many bytes were taken,
    /// always the first ones, and why no more:
    ///
    /// - `Continue`: all of them were taken;
    /// - `WouldBlock`: there is no room for more now. The caller keeps what was
    ///   not taken. Under TLS everything may have been taken, see
    ///   [`Self::socket_wants_write`];
    /// - `Closed`: the peer is gone, and nothing more can reach it;
    /// - `Error`: the connection failed, and the session has to end.
    ///
    /// Bytes that were taken are never to be written again. An empty `buf` sends
    /// what [`Self::socket_wants_write`] tells is still held.
    fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult);

    /// [`Self::socket_write`] for several slices at once, in the order they are
    /// given. Unlike there, `Continue` may come before all the bytes were taken:
    /// the caller writes the rest, and stops at `WouldBlock`.
    fn socket_write_vectored(&mut self, bufs: &[IoSlice]) -> (usize, SocketResult);

    /// Whether bytes that were taken are still held on this side, not handed to
    /// the kernel: the records of a TLS connection. They are not on their way to
    /// the peer, and only another write sends them, an empty one included.
    fn socket_wants_write(&self) -> bool {
        false
    }

    /// How many bytes the kernel took from this connection since it began
    /// (wrapping), or `None` when nothing counts them. This tells a peer that
    /// still reads, however slowly, from one that stopped. The answers of
    /// [`Self::socket_write`] do not: a TLS connection takes bytes that it holds.
    fn bytes_sent(&self) -> Option<usize> {
        None
    }

    /// Have the next [`Self::socket_read`] ask the socket, whatever an earlier one
    /// found: the caller reads without an event, and one may be on its way. Nothing
    /// to do for a connection that asks each time.
    fn forget_empty_socket(&mut self) {}

    /// Name another session in the log lines from now on: a backend connection
    /// serves one session after the other. Nothing else changes, neither the bytes
    /// counted by [`Self::bytes_sent`] nor the answer of [`Self::was_reset`].
    /// Nothing to do for a connection that names no session.
    fn rename_session(&mut self, _session: Ulid) {}

    /// Give up on the bytes still held, for a session that closes without them:
    /// [`Self::socket_wants_write`] answers `false` from then on.
    fn discard_pending(&mut self) {}

    /// Whether a read or a write found that the peer reset the connection. Both
    /// answer `Closed` then, as they do once it ended its stream. `false` when
    /// nothing tells the two apart.
    fn was_reset(&self) -> bool {
        false
    }

    /// Queue the end of the outgoing stream behind the bytes already taken: the
    /// `close_notify` of TLS. The connection itself stays open. To be called once.
    fn socket_close(&mut self) {}

    /// [`Self::socket_write`], then [`Self::socket_close`] when all of `buf` was
    /// taken. A caller that is told less writes the rest first, so the end never
    /// overtakes the last bytes.
    fn socket_write_then_close(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        let (size, status) = self.socket_write(buf);
        if size == buf.len() {
            self.socket_close();
        }
        (size, status)
    }

    /// The protocol the bytes travel in: plain TCP, or a version of TLS.
    fn protocol(&self) -> TransportProtocol;

    /// The address of the peer, as the session knows it: the one recorded when
    /// the session began if there is one, which a reset does not take away and a
    /// PROXY protocol header can set, or else the one of the connection. `None`
    /// when neither is known.
    fn peer_addr(&self) -> Option<SocketAddr>;

    /// The address of this side of the connection, the one the peer reached.
    fn local_addr(&self) -> Option<SocketAddr>;

    /// One read of the socket, below any TLS. `Ok(0)` is the end of the stream,
    /// and `ErrorKind::WouldBlock` that nothing is there now. For a session that
    /// is closing, and drops what the peer still sends.
    fn raw_read(&mut self, buf: &mut [u8]) -> io::Result<usize>;

    /// One write to the socket, below any TLS. It may take less than `buf`, and
    /// `ErrorKind::WouldBlock` says that there is no room now. For a PROXY
    /// protocol header, which goes before everything else.
    fn raw_write(&mut self, buf: &[u8]) -> io::Result<usize>;

    /// [`Self::raw_read`], but the bytes stay there for the next read.
    fn peek(&self, buf: &mut [u8]) -> io::Result<usize>;

    /// Close one side of the connection, or both. With `Shutdown::Write` the peer
    /// still receives everything the socket took, and then the end of the stream.
    fn shutdown(&self, how: Shutdown) -> io::Result<()>;

    /// How the connect that started this connection ended: `Ok(true)` when the
    /// peer accepted, `Err` with the reason when it failed, and `Ok(false)` while
    /// it is in progress. To be asked on an event, which may come before the end.
    /// The reason is given once: a second call has none left and answers
    /// `Ok(false)`.
    fn connect_outcome(&self) -> io::Result<bool>;

    /// Send small writes at once instead of grouping them (`TCP_NODELAY`).
    fn set_nodelay(&self, nodelay: bool) -> io::Result<()>;

    /// The round-trip time that was measured on the connection, `None` when
    /// nothing measures it. For the access log.
    fn rtt(&self) -> Option<Duration> {
        None
    }

    /// The descriptor that `splice(2)` can move bytes from and to. A pipe whose
    /// frontend has none moves them through its buffers. Its backend must have one
    /// when its frontend does.
    #[cfg(all(target_os = "linux", feature = "splice"))]
    fn descriptor(&self) -> Option<&dyn AsRawFd> {
        None
    }

    /// Two empty pipes for the tunnel of this client, `None` when nothing moves bytes
    /// through one, or when none can be had: the tunnel copies them then. To be asked of
    /// a connection that has a [`Self::descriptor`].
    #[cfg(all(target_os = "linux", feature = "splice"))]
    fn splice_pipe(&self) -> Option<SplicePipe> {
        None
    }
}

/// A pair of kernel pipes used to carry zero-copy traffic between a
/// frontend socket and a backend socket.
///
/// `in_pipe` carries data from the frontend toward the backend.
/// `out_pipe` carries data from the backend toward the frontend.
///
/// Each pipe is `[read_end, write_end]`. `*_pipe_pending` tracks how
/// many bytes have been spliced into the pipe but not yet drained to
/// the destination socket — this is the "in flight in kernel" signal
/// that `Pipe::check_connections` consumes to keep half-closed sessions
/// alive while the kernel still owns the data.
///
/// `capacity` is the nominal kernel-pipe size in bytes after applying
/// the operator-requested capacity via `fcntl(F_SETPIPE_SZ)`. It may
/// differ from the request: the kernel rounds up to a page boundary
/// and clamps at `/proc/sys/fs/pipe-max-size` for unprivileged
/// processes. `splice_in` uses this value as the per-call `len`, so a
/// larger pipe means fewer syscalls under bulk-transfer load.
///
/// IMPORTANT: this is the *nominal* buffer size (what `F_GETPIPE_SZ`
/// reports), NOT a hard cap on bytes in flight. `splice(2)` moves
/// skb-backed segments by reference, so a single pipe ring slot can hold
/// a GRO super-packet far larger than a page; the pipe's actual
/// byte-occupancy (and thus `*_pipe_pending`) routinely *exceeds*
/// `capacity` on loopback bulk transfers. Treat it as a soft backpressure
/// threshold — never assert `pending <= capacity`.
#[cfg(all(target_os = "linux", feature = "splice"))]
pub struct SplicePipe {
    pub in_pipe: [RawFd; 2],
    pub out_pipe: [RawFd; 2],
    pub in_pipe_pending: usize,
    pub out_pipe_pending: usize,
    pub capacity: usize,
    /// What moves the bytes of these pipes, and takes them back.
    pub calls: &'static dyn SpliceCalls,
}

#[cfg(all(target_os = "linux", feature = "splice"))]
impl Drop for SplicePipe {
    fn drop(&mut self) {
        self.calls.release(self);
    }
}

/// What a runtime does with a [`SplicePipe`] that it made.
#[cfg(all(target_os = "linux", feature = "splice"))]
pub trait SpliceCalls {
    /// Move up to `len` bytes from the connection `from` to the pipe that
    /// `pipe_write_end` leads to. The answer reads as the one of
    /// [`Transport::socket_read`], and the bytes are to be added to the pending ones of
    /// that pipe.
    fn splice_in(
        &self,
        from: &dyn AsRawFd,
        pipe_write_end: RawFd,
        len: usize,
    ) -> (usize, SocketResult);

    /// Move up to `len` bytes, no more than there are, from the pipe behind
    /// `pipe_read_end` to the connection `to`. The answer reads as the one of
    /// [`Transport::socket_write`], and the bytes are to be taken off the pending ones of
    /// that pipe.
    fn splice_out(
        &self,
        pipe_read_end: RawFd,
        to: &dyn AsRawFd,
        len: usize,
    ) -> (usize, SocketResult);

    /// Take the two pipes of `pipe` back, to close them or to give them to another
    /// tunnel. It is dropped right after.
    fn release(&self, pipe: &mut SplicePipe);
}

/// A connection that an HTTP session can run over, to its client or to a backend.
///
/// The first stages of a session (a PROXY protocol header, the preface of HTTP/2)
/// and the tunnel of an upgrade take a connection as it is. The multiplexer between
/// them takes it as [`Self::Named`], because its connections write log lines of their
/// own, and only a session has the context they show.
///
/// The one of a worker is a `sozu_runtime_mio::socket::MioStream`, which becomes a
/// `SessionTcpStream`. A connection that logs
/// nothing can stay what it is.
pub trait HttpStream: Transport + fmt::Debug + Sized {
    /// This connection, as the multiplexer has it. It owns what it holds: the pool of the
    /// worker (`IdleBackends`) keeps one for longer than its session.
    type Named: Transport + fmt::Debug + AsRef<Self> + AsMut<Self> + Into<Self> + 'static;

    /// Name this connection after its `session`, and its other end after `peer`: an
    /// address that stays known when the connection does not tell it any more.
    fn named(self, session: Ulid, peer: Option<SocketAddr>) -> Self::Named;
}

/// A connection that an HTTPS session can run over. It is a client's until the end of
/// the TLS handshake, and [`Self::Secured`] from there.
pub trait HttpsStream: HttpStream + Read + Write {
    /// The TLS connection of a client over this one, as the multiplexer and the tunnel
    /// of an upgrade have it. It moves the bytes of the application.
    type Secured: Transport
        + fmt::Debug
        + From<FrontRustls<Self>>
        + AsRef<FrontRustls<Self>>
        + AsMut<FrontRustls<Self>>;
}

/// Have a worker give a descriptor back, one that it keeps open for nobody in particular.
/// `true` when it did: another one can be opened now.
pub type MakeRoom = Rc<dyn Fn() -> bool>;

/// The network, as a proxy sees it. It opens the connections to the backends, accepts
/// those of the clients, and reports the events of every one it was asked to watch.
///
/// The one of a worker is a `sozu_runtime_mio::network::MioNetwork`, over the sockets of the kernel. A
/// simulation brings its own, and then it decides how a connect ends and in which
/// order events come.
///
/// Neither the time nor randomness comes from here. What needs the time is given
/// a `now`, and what needs randomness draws from the generator of the
/// `BackendMap` (`BackendMap::rng`, `crates/proto/src/backends.rs`).
pub trait Network {
    /// A connection of this network. The logs name it by its `Debug`.
    type Stream: Transport + fmt::Debug;

    /// A socket of this network that takes connections. The logs name it by its
    /// `Debug`.
    ///
    /// A network that only dials names [`Infallible`](std::convert::Infallible), which
    /// has no value, and leaves out the calls from [`Self::listen`] on: they refuse.
    type Listener: fmt::Debug;

    /// Call `make_room` when the process has no descriptor left for a connection or a
    /// socket that this network has to open, then try once more. The handles cloned from
    /// this one do the same.
    ///
    /// `make_room` closes a backend connection at rest (`IdleBackends::make_room`,
    /// `crates/proto/src/protocol/mux/idle_backends.rs`), so nobody may hold a borrow of a
    /// `Backend` or of the `SessionManager` while it opens something here. A network
    /// without descriptors has nothing to do.
    fn make_room_with(&mut self, _make_room: MakeRoom) {}

    /// Start to connect to `address`, or to the Unix socket `unix_path` when it
    /// is given, without waiting for the answer.
    ///
    /// `Ok` is a connect that has started: an event tells when it ends, once the
    /// connection is registered, and [`Transport::connect_outcome`] tells how.
    /// `Err` is one that failed at once. Both failures are the backend's.
    fn dial(&self, address: SocketAddr, unix_path: Option<&str>) -> io::Result<Self::Stream>;

    /// Report the events of `stream` under `token`, those of `interest` and the
    /// end of the connection. Each comes once, see [`Transport`]. What happened
    /// before this call is reported too. To be called once for a connection,
    /// which may also be one that a listener accepted.
    fn register(
        &self,
        stream: &mut Self::Stream,
        token: Token,
        interest: Interest,
    ) -> io::Result<()>;

    /// Report no more events of `stream`. Dropping it does the same, without this
    /// call.
    fn deregister(&self, stream: &mut Self::Stream) -> io::Result<()>;

    /// Open a socket that takes connections on `address`, and only those that come
    /// through the network interface `interface` when it is given.
    fn listen(
        &self,
        _address: SocketAddr,
        _interface: Option<&str>,
    ) -> Result<Self::Listener, ServerBindError> {
        Err(ServerBindError::SocketCreationError(
            ErrorKind::Unsupported.into(),
        ))
    }

    /// Have the connections that `listener` accepts send small writes at once, as
    /// [`Transport::set_nodelay`] does for one. It holds for those that are established
    /// after this call, not for those that wait already.
    fn set_listener_nodelay(&self, _listener: &Self::Listener) -> io::Result<()> {
        Err(ErrorKind::Unsupported.into())
    }

    /// Report under `token` that `listener` has connections to accept. The event comes
    /// once for what is there, see [`Transport`]: [`Self::accept`] is to be called until
    /// it answers `ErrorKind::WouldBlock`.
    fn register_listener(&self, _listener: &mut Self::Listener, _token: Token) -> io::Result<()> {
        Err(ErrorKind::Unsupported.into())
    }

    /// Report no more connections of `listener`. Those that nobody accepted stay, for
    /// whoever has the socket next.
    fn deregister_listener(&self, _listener: &mut Self::Listener) -> io::Result<()> {
        Err(ErrorKind::Unsupported.into())
    }

    /// Take the next connection that waits on `listener`, with the address of its peer.
    /// It is not registered yet. `ErrorKind::WouldBlock` says that none is left.
    fn accept(&self, _listener: &Self::Listener) -> io::Result<(Self::Stream, SocketAddr)> {
        Err(ErrorKind::Unsupported.into())
    }
}

/// A connection of the network `N`, as the multiplexer of an HTTP session has it.
pub type Named<N> = <<N as Network>::Stream as HttpStream>::Named;

/// The TLS connection of a client over one of the network `N`.
pub type Secured<N> = <<N as Network>::Stream as HttpsStream>::Secured;

/// [`Transport::socket_read`] for a plain connection whose bytes come from
/// `stream`, which reads like a non-blocking socket. It is the same single read,
/// and the same reading of its errors, as for a `TcpStream`, less the log line:
/// `stream` has no address to name in it.
pub fn read_stream<R: Read>(stream: &mut R, buf: &mut [u8]) -> (usize, SocketResult) {
    let (size, result, _) = plain_socket_read(stream, buf);
    (size, result)
}

/// [`Transport::socket_write`], as [`read_stream`] is [`Transport::socket_read`].
pub fn write_stream<W: Write>(stream: &mut W, buf: &[u8]) -> (usize, SocketResult) {
    let (size, result, _) = plain_socket_write(stream, buf);
    (size, result)
}

/// [`Transport::socket_write_vectored`], as [`read_stream`] is
/// [`Transport::socket_read`].
pub fn write_stream_vectored<W: Write>(stream: &mut W, bufs: &[IoSlice]) -> (usize, SocketResult) {
    let (size, result, _) = plain_socket_write_vectored(stream, bufs);
    (size, result)
}

/// A connection held in memory, for the tests of the state machines above it. The
/// test plays the network and the peer: it puts there what arrives, says how much
/// room there is, and raises the events.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct MemoryTransport {
    /// What arrived, and is not read yet.
    pub(crate) arrived: Vec<u8>,
    /// Whether the peer ended its stream, behind what arrived.
    pub(crate) ended: bool,
    /// How many more bytes a write can take.
    pub(crate) room: usize,
    /// What was written to the peer.
    pub(crate) sent: Vec<u8>,
    /// Whether it counts that, as a TCP socket of the kernel does.
    pub(crate) counts: bool,
    /// What went wrong. The next call is told, and it is forgotten, as in the
    /// kernel. A read takes what arrived first.
    pub(crate) error: std::cell::Cell<Option<ErrorKind>>,
    /// Whether it was a `peek` that was told: [`Transport::was_reset`] stays `false`
    /// then, since only the reads and the writes of a session look for a reset.
    pub(crate) error_went_to_a_peek: std::cell::Cell<bool>,
    /// Whether the peer reset the connection: once a call was told the error, a
    /// write finds a broken pipe.
    pub(crate) reset: bool,
    /// Whether that reset came behind the last write: a shutdown finds nobody.
    pub(crate) left: bool,
    /// Whether it is a Unix socket: its shutdown always succeeds.
    pub(crate) is_unix: bool,
    pub(crate) peer: Option<SocketAddr>,
    pub(crate) local: Option<SocketAddr>,
}

#[cfg(test)]
impl Read for MemoryTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.arrived.is_empty()
            && let Some(error) = self.error.take()
        {
            return Err(error.into());
        }
        let size = self.peek(buf)?;
        self.arrived.drain(..size);
        Ok(size)
    }
}

#[cfg(test)]
impl Write for MemoryTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(error) = self.error.take() {
            return Err(error.into());
        }
        if self.reset {
            return Err(ErrorKind::BrokenPipe.into());
        }
        if self.room == 0 && !buf.is_empty() {
            return Err(ErrorKind::WouldBlock.into());
        }
        let size = buf.len().min(self.room);
        self.sent.extend_from_slice(&buf[..size]);
        self.room -= size;
        Ok(size)
    }

    /// Every slice there is room for, as a socket does. The provided method takes
    /// the first one alone.
    fn write_vectored(&mut self, bufs: &[IoSlice]) -> io::Result<usize> {
        let bytes: Vec<u8> = bufs.iter().flat_map(|slice| slice.to_vec()).collect();
        self.write(&bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl HttpStream for MemoryTransport {
    type Named = Self;

    fn named(self, _: Ulid, _: Option<SocketAddr>) -> Self {
        self
    }
}

#[cfg(test)]
impl AsRef<Self> for MemoryTransport {
    fn as_ref(&self) -> &Self {
        self
    }
}

#[cfg(test)]
impl AsMut<Self> for MemoryTransport {
    fn as_mut(&mut self) -> &mut Self {
        self
    }
}

#[cfg(test)]
impl Transport for MemoryTransport {
    fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
        read_stream(self, buf)
    }

    fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        write_stream(self, buf)
    }

    fn socket_write_vectored(&mut self, bufs: &[IoSlice]) -> (usize, SocketResult) {
        write_stream_vectored(self, bufs)
    }

    fn bytes_sent(&self) -> Option<usize> {
        self.counts.then_some(self.sent.len())
    }

    /// Known once a read or a write was told the error.
    fn was_reset(&self) -> bool {
        self.reset && self.error.get().is_none() && !self.error_went_to_a_peek.get()
    }

    fn protocol(&self) -> TransportProtocol {
        TransportProtocol::Tcp
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        self.local
    }

    fn raw_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read(buf)
    }

    fn raw_write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write(buf)
    }

    fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        if self.arrived.is_empty()
            && let Some(error) = self.error.take()
        {
            self.error_went_to_a_peek.set(true);
            return Err(error.into());
        }
        if self.arrived.is_empty() && !self.ended {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.arrived.as_slice().read(buf)
    }

    fn shutdown(&self, _how: Shutdown) -> io::Result<()> {
        match (self.reset || self.left) && !self.is_unix {
            true => Err(ErrorKind::NotConnected.into()),
            false => Ok(()),
        }
    }

    fn connect_outcome(&self) -> io::Result<bool> {
        self.error
            .take()
            .map_or(Ok(true), |error| Err(error.into()))
    }

    fn set_nodelay(&self, _nodelay: bool) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl HttpsStream for MemoryTransport {
    type Secured = FrontRustls<Self>;
}

/// A reduced version of the one over a socket (`transport_over_socket!`,
/// `crates/runtime-mio/src/socket.rs`).
#[cfg(test)]
impl Transport for FrontRustls<MemoryTransport> {
    fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
        let (size, result, _) = self.read_plaintext(buf);
        (size, result)
    }

    fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        let (size, result, _) = self.write_plaintext(buf);
        (size, result)
    }

    fn socket_write_vectored(&mut self, bufs: &[IoSlice]) -> (usize, SocketResult) {
        let (size, result, _) = self.write_plaintext_vectored(bufs);
        (size, result)
    }

    fn forget_empty_socket(&mut self) {
        self.recv_memory.forget_empty_socket();
    }

    fn socket_wants_write(&self) -> bool {
        self.holds_records()
    }

    fn socket_close(&mut self) {
        self.session.send_close_notify();
    }

    fn protocol(&self) -> TransportProtocol {
        match self.session.protocol_version() {
            Some(rustls::ProtocolVersion::TLSv1_2) => TransportProtocol::Tls1_2,
            _ => TransportProtocol::Tls1_3,
        }
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.configured_peer
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        self.stream.local_addr()
    }

    fn raw_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.raw_read(buf)
    }

    fn raw_write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.raw_write(buf)
    }

    fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.peek(buf)
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.stream.shutdown(how)
    }

    fn connect_outcome(&self) -> io::Result<bool> {
        self.stream.connect_outcome()
    }

    fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.stream.set_nodelay(nodelay)
    }
}

/// A network without a kernel, for the tests of the sessions. The dial of an address
/// succeeds, and the test moves the bytes and raises the events. The dial of a
/// `unix_path` fails at once: no service listens on one here.
#[cfg(test)]
pub(crate) struct MemoryNetwork;

#[cfg(test)]
impl Network for MemoryNetwork {
    type Stream = MemoryTransport;
    type Listener = std::convert::Infallible;

    fn dial(&self, address: SocketAddr, unix_path: Option<&str>) -> io::Result<MemoryTransport> {
        if unix_path.is_some() {
            return Err(ErrorKind::NotFound.into());
        }
        Ok(MemoryTransport {
            room: 4_096,
            peer: Some(address),
            ..Default::default()
        })
    }

    fn register(&self, _: &mut MemoryTransport, _: Token, _: Interest) -> io::Result<()> {
        Ok(())
    }

    fn deregister(&self, _: &mut MemoryTransport) -> io::Result<()> {
        Ok(())
    }
}

/// What the connections of a worker answer through [`Transport`], on real sockets.
/// The tests see a socket through the trait alone (`impl Transport`), as a state
/// machine does: on a `TcpStream` itself, its own `peek` or `shutdown` would
/// answer instead.
#[cfg(test)]
mod tests {
    use std::{
        net::{TcpListener as StdTcpListener, TcpStream as StdTcpStream},
        os::fd::AsRawFd,
        time::Instant,
    };

    use mio::net::TcpStream;
    use rusty_ulid::Ulid;

    use super::{
        Duration, ErrorKind, IoSlice, Read, Shutdown, SocketAddr, SocketResult, Transport,
        TransportProtocol, Write, io,
    };
    use crate::{
        network::connect_backend,
        over_mio::FrontRustls,
        socket::{MioStream, MioTlsStream, RecvMemory, rustls_read_tests::handshaken_pair},
    };

    fn seen_as_a_transport(socket: impl Transport) -> impl Transport {
        socket
    }

    fn loopback_listener() -> (StdTcpListener, SocketAddr) {
        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
        let address = listener.local_addr().expect("the listener has an address");
        (listener, address)
    }

    /// An accepted connection, and the peer at its other end. A read of the peer
    /// that waits 5 s fails, so bytes that never come fail the test.
    fn accepted_pair() -> (TcpStream, StdTcpStream) {
        let (listener, address) = loopback_listener();
        let peer = StdTcpStream::connect(address).expect("connect the peer");
        peer.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("a read timeout");
        let (accepted, _) = listener.accept().expect("accept the peer");
        accepted
            .set_nonblocking(true)
            .expect("mio wants a socket that does not block");
        (TcpStream::from_std(accepted), peer)
    }

    /// Repeat `attempt` while `pending` holds for its answer, 5 s at most: what
    /// one side of the loopback does takes a moment to reach the other.
    fn settled<T>(mut attempt: impl FnMut() -> T, pending: impl Fn(&T) -> bool) -> T {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let answer = attempt();
            if !pending(&answer) || Instant::now() >= deadline {
                return answer;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn would_block(answer: &io::Result<usize>) -> bool {
        matches!(answer, Err(error) if error.kind() == ErrorKind::WouldBlock)
    }

    fn in_progress(outcome: &io::Result<bool>) -> bool {
        matches!(outcome, Ok(false))
    }

    /// To SEE THIS RED: in `transport_over_socket!`, make `peek`
    /// answer `Ok(0)`, or `raw_write` answer `Ok(buf.len())` without writing.
    #[test]
    fn raw_calls_move_the_bytes_of_the_socket() {
        let (stream, mut peer) = accepted_pair();
        let mut socket = seen_as_a_transport(MioStream(stream));
        let mut buf = [0; 8];
        assert!(would_block(&socket.raw_read(&mut buf)), "nothing arrived");
        assert!(would_block(&socket.peek(&mut buf)), "nothing arrived");

        peer.write_all(b"hello").expect("the peer writes");
        let peeked = settled(|| socket.peek(&mut buf), would_block);
        assert_eq!((peeked.expect("a peek"), &buf[..5]), (5, &b"hello"[..]));
        buf.fill(0);
        let read = socket.raw_read(&mut buf);
        assert_eq!(
            (read.expect("a read"), &buf[..5]),
            (5, &b"hello"[..]),
            "a peek leaves the bytes for the next read"
        );

        assert_eq!(socket.raw_write(b"world").expect("a write"), 5);
        let mut received = [0; 5];
        peer.read_exact(&mut received).expect("the peer reads");
        assert_eq!(&received, b"world");

        drop(peer);
        let end = settled(|| socket.raw_read(&mut buf), would_block);
        assert_eq!(end.expect("the end of the stream is no error"), 0);
    }

    /// To SEE THIS RED: in `transport_over_socket!`, make
    /// `shutdown` answer `Ok(())` without closing anything.
    #[test]
    fn closing_the_write_side_ends_the_stream_behind_the_last_bytes() {
        let (stream, mut peer) = accepted_pair();
        let mut socket = seen_as_a_transport(MioStream(stream));

        assert_eq!(socket.socket_write(b"last"), (4, SocketResult::Continue));
        socket.shutdown(Shutdown::Write).expect("a half close");
        let mut received = Vec::new();
        peer.read_to_end(&mut received)
            .expect("the stream must end behind the last bytes");
        assert_eq!(received, b"last");

        peer.write_all(b"still open").expect("the peer writes");
        let mut buf = [0; 16];
        let read = settled(|| socket.raw_read(&mut buf), would_block);
        assert_eq!(read.expect("the read side stays open"), 10);
    }

    /// To SEE THIS RED: in `transport_over_socket!`, use
    /// `TcpStream::peer_addr` in `connect_outcome`, which refuses the address of a
    /// Unix socket.
    #[test]
    fn a_connect_is_established_over_tcp_and_over_a_unix_socket() {
        let (_listener, address) = loopback_listener();
        let path = std::env::temp_dir().join(format!("sozu-transport-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _unix_listener =
            std::os::unix::net::UnixListener::bind(&path).expect("bind a Unix listener");
        for unix_path in [None, path.to_str()] {
            let stream = connect_backend(address, unix_path).expect("start the connect");
            let socket = seen_as_a_transport(MioStream(stream));
            let outcome = settled(|| socket.connect_outcome(), in_progress);
            assert!(matches!(outcome, Ok(true)), "{unix_path:?}: {outcome:?}");
        }
        std::fs::remove_file(&path).expect("remove the Unix listener");
    }

    #[test]
    fn a_connect_nobody_answers_is_in_progress() {
        // A full accept queue drops the SYN, so the connect stays in progress.
        let (listener, address) = loopback_listener();
        // SAFETY: shrinks the backlog of a socket this test owns.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let mut queued = Vec::new();
        while let Ok(stream) = StdTcpStream::connect_timeout(&address, Duration::from_millis(300)) {
            queued.push(stream);
            assert!(queued.len() < 16, "the accept queue never filled");
        }
        let stream = TcpStream::connect(address).expect("start the connect");
        let outcome = seen_as_a_transport(MioStream(stream)).connect_outcome();
        assert!(in_progress(&outcome), "{outcome:?}");
    }

    /// To SEE THIS RED: in `transport_over_socket!`, drop the read
    /// of `SO_ERROR` from `connect_outcome`: the failure then reads as a connect
    /// in progress, which no later event ends.
    #[test]
    fn a_refused_connect_tells_its_reason_once() {
        // The listener is gone when this returns, so its port refuses.
        let (_, address) = loopback_listener();
        // A loopback refusal may also be reported by `connect(2)` itself, and
        // then there is no socket to ask.
        let Ok(stream) = TcpStream::connect(address) else {
            return;
        };
        let socket = seen_as_a_transport(MioStream(stream));
        let outcome = settled(|| socket.connect_outcome(), in_progress);
        assert_eq!(
            outcome.map_err(|error| error.kind()),
            Err(ErrorKind::ConnectionRefused)
        );
        let again = socket.connect_outcome();
        assert!(in_progress(&again), "asking takes the reason: {again:?}");
    }

    #[test]
    fn a_socket_tells_its_addresses_its_delay_and_its_round_trip() {
        let (stream, peer) = accepted_pair();
        assert_eq!(
            (
                Transport::local_addr(&stream),
                Transport::peer_addr(&stream)
            ),
            (peer.peer_addr().ok(), peer.local_addr().ok()),
            "each side is the peer of the other"
        );
        assert_eq!(Transport::protocol(&stream), TransportProtocol::Tcp);
        for nodelay in [true, false] {
            Transport::set_nodelay(&stream, nodelay).expect("set TCP_NODELAY");
            assert_eq!(stream.nodelay().expect("read TCP_NODELAY"), nodelay);
        }
        if cfg!(target_os = "linux") {
            assert!(
                Transport::rtt(&stream).is_some(),
                "Linux measures the handshake"
            );
        }
    }

    /// A settled TLS connection whose peer is recorded as `peer`, the TLS client,
    /// and the socket that the client writes to and reads from.
    fn tls_front(peer: SocketAddr) -> (FrontRustls, rustls::ClientConnection, StdTcpStream) {
        let (stream, client_socket) = accepted_pair();
        let (session, client) = handshaken_pair();
        let front = FrontRustls {
            stream: stream.into(),
            session,
            peer_disconnected: false,
            peer_reset: false,
            tls_fatal: false,
            session_ulid: Ulid::generate(),
            configured_peer: Some(peer),
            recv_memory: RecvMemory::default(),
            bytes_sent: 0,
        };
        (front, client, client_socket)
    }

    /// The first byte of a TLS record that carries application data.
    const APPLICATION_DATA: u8 = 0x17;

    /// `socket_*` moves the plaintext of a TLS connection, and the raw calls move
    /// its records.
    #[test]
    fn raw_calls_see_the_records_of_a_tls_connection() {
        let recorded: SocketAddr = "192.0.2.1:4321".parse().expect("an address");
        let (front, mut client, mut client_socket) = tls_front(recorded);
        let mut front = seen_as_a_transport(MioTlsStream::from(front));
        assert_eq!(front.protocol(), TransportProtocol::Tls1_3);
        assert_eq!(front.peer_addr(), Some(recorded), "not the loopback one");

        let mut seal = |plaintext: &[u8]| {
            client
                .writer()
                .write_all(plaintext)
                .expect("the client takes the plaintext");
            client
                .write_tls(&mut client_socket)
                .expect("the client sends its record")
        };
        let mut buf = [0; 128];
        let size = seal(b"plaintext");
        let peeked = settled(|| front.peek(&mut buf), would_block).expect("a peek");
        assert_eq!((peeked, buf[0]), (size, APPLICATION_DATA));
        assert_eq!(front.socket_read(&mut buf), (9, SocketResult::WouldBlock));
        assert_eq!(&buf[..9], b"plaintext");

        let size = seal(b"dropped");
        let read = settled(|| front.raw_read(&mut buf), would_block).expect("a read");
        assert_eq!((read, buf[0]), (size, APPLICATION_DATA));

        assert_eq!(front.raw_write(b"below TLS").expect("a write"), 9);
        let mut received = [0; 9];
        client_socket
            .read_exact(&mut received)
            .expect("the client's socket reads");
        assert_eq!(&received, b"below TLS");
    }

    /// The end of a TLS stream goes through the trait: `socket_close` queues the
    /// `close_notify`, `socket_wants_write` tells that it is held, an empty write
    /// sends it, and `socket_write_then_close` sends it with the last bytes.
    ///
    /// To SEE THIS RED: in `transport_over_socket!`, leave out
    /// any of these three methods. The default body of `Transport` answers then,
    /// which is the one of a plain connection.
    #[test]
    fn the_end_of_a_tls_stream_is_queued_told_and_sent() {
        let address: SocketAddr = "192.0.2.1:4321".parse().expect("an address");
        for (last, together) in [(&b""[..], false), (b"last bytes", true)] {
            let (mut front, mut client, mut client_socket) = tls_front(address);
            assert!(!Transport::socket_wants_write(&front));
            if together {
                assert_eq!(
                    Transport::socket_write_then_close(&mut front, last),
                    (last.len(), SocketResult::Continue)
                );
            } else {
                Transport::socket_close(&mut front);
                assert!(Transport::socket_wants_write(&front), "still held");
                Transport::socket_write_vectored(&mut front, &[IoSlice::new(last)]);
            }
            assert!(!Transport::socket_wants_write(&front), "all sent");

            let mut received = Vec::new();
            loop {
                client
                    .read_tls(&mut client_socket)
                    .expect("the end of the stream must reach the client");
                let state = client.process_new_packets().expect("valid records");
                let mut plaintext = vec![0; state.plaintext_bytes_to_read()];
                client
                    .reader()
                    .read_exact(&mut plaintext)
                    .expect("the plaintext rustls announced");
                received.extend(plaintext);
                if state.peer_has_closed() {
                    break;
                }
            }
            assert_eq!(received, last);
        }
    }
}
