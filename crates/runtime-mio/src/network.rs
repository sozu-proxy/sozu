//! The network of a worker of production: the sockets of the kernel, watched by mio.
//!
//! [`MioNetwork`] is what a worker asks for a connection, a listening socket or a UDP one.
//! What it does with a connection is in [`socket`](crate::socket).

use std::{
    fmt, io,
    net::SocketAddr,
    ops::Deref,
    os::fd::{AsRawFd, FromRawFd, RawFd},
};

use mio::{
    Poll, Registry,
    net::{TcpListener, TcpStream, UdpSocket},
};

use sozu_proto::{
    Interest, Token,
    runtime::WorkerNetwork,
    socket::ServerBindError,
    transport::{MakeRoom, Network},
    udp::{UdpNetwork, UdpProbeNetwork},
};

use crate::socket::{MioStream, register, reregister, server_bind, udp_bind, udp_connect};

/// Open a nonblocking stream connection to a backend: TCP to `address`, or a
/// UNIX domain connect to `unix_path` when it is set (an absolute path, or
/// `@name` for the Linux abstract namespace).
///
/// A UNIX stream comes back as the descriptor of a [`TcpStream`], so
/// the H1, H2 and TCP pipelines take it unchanged. Everything they do on a
/// backend socket is a socket call that answers the same way on both
/// families: `read(2)`, `write(2)`, `writev(2)`, `shutdown(2)`, `SO_ERROR`,
/// `getpeername(2)` through `socket2` (std's `peer_addr` rejects a non-INET
/// family), `recv(2)` with `MSG_PEEK` (the probe of an idle H1 connection,
/// `H1Shell::probe_unsolicited_input` in `crates/proto/src/protocol/mux/h1.rs`),
/// and epoll registration. The TCP-only options are skipped by the
/// callers (`TCP_NODELAY`) or already optional (`TCP_INFO` in
/// `socket::stats::socket_rtt` answers `None`), and the peer the logs render
/// is the identity `address` cached in `SessionTcpStream`.
pub fn connect_backend(address: SocketAddr, unix_path: Option<&str>) -> io::Result<TcpStream> {
    let Some(unix_path) = unix_path else {
        return TcpStream::connect(address);
    };
    let unix_address = sozu_command_lib::config::parse_backend_unix_path(unix_path)
        .map_err(|reason| io::Error::new(io::ErrorKind::InvalidInput, reason))?;
    // The error names the socket: `address` is all the failure logs carry. A process that
    // lacks a descriptor says nothing about the socket, and `MioNetwork::with_room` has
    // to recognize it.
    let stream =
        mio::net::UnixStream::connect_addr(&unix_address).map_err(|error| match error {
            error if error.lacks_a_descriptor() => error,
            error => io::Error::new(error.kind(), format!("{unix_path}: {error}")),
        })?;
    let stream = TcpStream::from_std(std::net::TcpStream::from(std::os::fd::OwnedFd::from(
        stream,
    )));
    // POST: the descriptor is the UNIX socket just dialed, not a TCP one.
    debug_assert!(
        socket2::SockRef::from(&stream)
            .local_addr()
            .is_ok_and(|local| local.is_unix()),
        "a unix_path backend dials a UNIX domain socket"
    );
    Ok(stream)
}

/// An error of a call that opens a descriptor.
trait OpenError {
    /// Whether the call failed because the process, or the machine, has no descriptor left.
    fn lacks_a_descriptor(&self) -> bool;
}

impl OpenError for io::Error {
    fn lacks_a_descriptor(&self) -> bool {
        matches!(self.raw_os_error(), Some(libc::EMFILE | libc::ENFILE))
    }
}

impl OpenError for ServerBindError {
    fn lacks_a_descriptor(&self) -> bool {
        matches!(self, Self::SocketCreationError(error) if error.lacks_a_descriptor())
    }
}

/// The network of a worker of production: the sockets of the kernel, and the events that
/// the `mio::Poll` of this registry returns.
pub struct MioNetwork {
    registry: Registry,
    /// See [`Network::make_room_with`].
    make_room: Option<MakeRoom>,
}

impl MioNetwork {
    /// The network whose events `poll` returns.
    pub fn of(poll: &Poll) -> io::Result<Self> {
        poll.registry().try_clone().map(Self::from)
    }

    /// Another handle on the same network.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            registry: self.registry.try_clone()?,
            make_room: self.make_room.clone(),
        })
    }

    /// Call `open`, and once more when it found no descriptor and the worker had one to
    /// give back. What it gives back, it closes: one is enough for one call.
    fn with_room<T, E: OpenError>(&self, open: impl Fn() -> Result<T, E>) -> Result<T, E> {
        match (open(), &self.make_room) {
            (Err(error), Some(make_room)) if error.lacks_a_descriptor() && make_room() => open(),
            (opened, _) => opened,
        }
    }
}

impl From<Registry> for MioNetwork {
    fn from(registry: Registry) -> Self {
        Self {
            registry,
            make_room: None,
        }
    }
}

impl fmt::Debug for MioNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("MioNetwork").field(&self.registry).finish()
    }
}

impl AsRawFd for MioNetwork {
    fn as_raw_fd(&self) -> RawFd {
        self.registry.as_raw_fd()
    }
}

impl Deref for MioNetwork {
    type Target = Registry;

    fn deref(&self) -> &Registry {
        &self.registry
    }
}

impl Network for MioNetwork {
    type Stream = MioStream;
    type Listener = TcpListener;

    fn make_room_with(&mut self, make_room: MakeRoom) {
        self.make_room = Some(make_room);
    }

    fn dial(&self, address: SocketAddr, unix_path: Option<&str>) -> io::Result<MioStream> {
        let stream = self.with_room(|| connect_backend(address, unix_path))?;
        Ok(MioStream(stream))
    }

    fn register(&self, stream: &mut MioStream, token: Token, interest: Interest) -> io::Result<()> {
        register(&self.registry, &mut stream.0, token, interest)
    }

    fn deregister(&self, stream: &mut MioStream) -> io::Result<()> {
        self.registry.deregister(&mut stream.0)
    }

    fn listen(
        &self,
        address: SocketAddr,
        interface: Option<&str>,
    ) -> Result<TcpListener, ServerBindError> {
        self.with_room(|| server_bind(address, interface))
    }

    fn set_listener_nodelay(&self, listener: &TcpListener) -> io::Result<()> {
        socket2::SockRef::from(listener).set_tcp_nodelay(true)
    }

    fn register_listener(&self, listener: &mut TcpListener, token: Token) -> io::Result<()> {
        register(&self.registry, listener, token, Interest::READABLE)
    }

    fn deregister_listener(&self, listener: &mut TcpListener) -> io::Result<()> {
        self.registry.deregister(listener)
    }

    fn accept(&self, listener: &TcpListener) -> io::Result<(MioStream, SocketAddr)> {
        let (stream, peer) = self.with_room(|| listener.accept())?;
        Ok((MioStream(stream), peer))
    }
}

/// The datagrams of the UDP proxy and of its health probes, on the sockets of the kernel.
impl UdpProbeNetwork for MioNetwork {
    type Datagram = UdpSocket;

    fn connect_datagram(&self, address: SocketAddr) -> io::Result<UdpSocket> {
        self.with_room(|| udp_connect(address))
            .map_err(io::Error::other)
    }

    fn register_datagram(&self, socket: &mut UdpSocket, token: Token) -> io::Result<()> {
        register(&self.registry, socket, token, Interest::READABLE)
    }

    fn deregister_datagram(&self, socket: &mut UdpSocket) -> io::Result<()> {
        self.registry.deregister(socket)
    }

    fn send(&self, socket: &UdpSocket, payload: &[u8]) -> io::Result<usize> {
        socket.send(payload)
    }

    fn recv(&self, socket: &UdpSocket, buffer: &mut [u8]) -> io::Result<usize> {
        socket.recv(buffer)
    }
}

impl UdpNetwork for MioNetwork {
    fn bind_datagram(
        &self,
        address: SocketAddr,
        interface: Option<&str>,
    ) -> Result<UdpSocket, ServerBindError> {
        self.with_room(|| udp_bind(address, interface))
    }

    fn datagram_address(&self, socket: &UdpSocket) -> io::Result<SocketAddr> {
        socket.local_addr()
    }

    fn reregister_datagram(
        &self,
        socket: &mut UdpSocket,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        reregister(&self.registry, socket, token, interest)
    }

    fn send_to(
        &self,
        socket: &UdpSocket,
        payload: &[u8],
        address: SocketAddr,
    ) -> io::Result<usize> {
        socket.send_to(payload, address)
    }

    fn recv_from(&self, socket: &UdpSocket, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        socket.recv_from(buffer)
    }

    fn try_clone(&self) -> io::Result<Self> {
        MioNetwork::try_clone(self)
    }
}

impl WorkerNetwork for MioNetwork {
    fn listener_fd(&self, listener: &TcpListener) -> RawFd {
        listener.as_raw_fd()
    }

    fn datagram_fd(&self, datagram: &UdpSocket) -> RawFd {
        datagram.as_raw_fd()
    }

    unsafe fn listener_from_fd(&self, fd: RawFd) -> TcpListener {
        // SAFETY: the caller vouches that `fd` is a listening socket that nothing else
        // owns. It is closed when the `TcpListener` is dropped.
        unsafe { TcpListener::from_raw_fd(fd) }
    }

    unsafe fn datagram_from_fd(&self, fd: RawFd) -> UdpSocket {
        // SAFETY: as for `listener_from_fd`, of a UDP socket.
        unsafe { UdpSocket::from_raw_fd(fd) }
    }
}
