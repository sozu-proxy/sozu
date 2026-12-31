//! What a worker held in memory runs on: the connections of [`crate::net`], and a
//! channel to a main process that the harness plays.
//!
//! It is the runtime of `sozu_proto::server::Worker` here, as `Mio` is in production. Who
//! waits for the events and gives them to the worker is the harness
//! (`crates/testing/sim/src/worker.rs`).

use std::{
    convert::Infallible,
    io::{self, ErrorKind},
    net::SocketAddr,
    os::fd::RawFd,
};

use sozu_command_lib::scm_socket::{Listeners, ScmSocketError};
use sozu_proto::{
    Interest, Token,
    runtime::{Handoff, Runtime, WorkerNetwork},
    socket::ServerBindError,
    udp::{UdpNetwork, UdpProbeNetwork},
};

use crate::{
    net::{SimListener, SimNetwork},
    socket::Socket,
};

/// The runtime of a worker that has no kernel under it.
pub struct InMemory;

impl Runtime for InMemory {
    type Network = SimNetwork;
    type Channel = Socket;
    type Handoff = FirstWorker;

    fn run_aside(_name: &'static str, work: fn()) -> io::Result<()> {
        work();
        Ok(())
    }
}

/// The hand-off of a worker that replaces nobody, and that nobody replaces: no listening
/// socket changes hands.
pub struct FirstWorker;

impl Handoff for FirstWorker {
    fn set_blocking(&mut self, _blocking: bool) -> Result<(), ScmSocketError> {
        Ok(())
    }

    fn send_listeners(&self, _listeners: &Listeners) -> Result<(), ScmSocketError> {
        Ok(())
    }

    fn receive_listeners(&self) -> Result<Listeners, ScmSocketError> {
        Ok(Listeners::default())
    }

    fn receive_listener_batches(&self) -> Result<Listeners, ScmSocketError> {
        self.receive_listeners()
    }
}

/// No socket of this network goes to another worker: see [`FirstWorker`].
impl WorkerNetwork for SimNetwork {
    fn listener_fd(&self, _listener: &SimListener) -> RawFd {
        unreachable!("no worker takes over from this one")
    }

    fn datagram_fd(&self, datagram: &Infallible) -> RawFd {
        match *datagram {}
    }

    unsafe fn listener_from_fd(&self, fd: RawFd) -> SimListener {
        unreachable!("this worker was given no socket, and not {fd}")
    }

    unsafe fn datagram_from_fd(&self, fd: RawFd) -> Infallible {
        unreachable!("this worker was given no socket, and not {fd}")
    }
}

/// This network carries no datagram, so it has no socket for them.
impl UdpProbeNetwork for SimNetwork {
    type Datagram = Infallible;

    fn connect_datagram(&self, _address: SocketAddr) -> io::Result<Infallible> {
        Err(ErrorKind::Unsupported.into())
    }

    fn register_datagram(&self, socket: &mut Infallible, _token: Token) -> io::Result<()> {
        match *socket {}
    }

    fn deregister_datagram(&self, socket: &mut Infallible) -> io::Result<()> {
        match *socket {}
    }

    fn send(&self, socket: &Infallible, _payload: &[u8]) -> io::Result<usize> {
        match *socket {}
    }

    fn recv(&self, socket: &Infallible, _buffer: &mut [u8]) -> io::Result<usize> {
        match *socket {}
    }
}

impl UdpNetwork for SimNetwork {
    fn bind_datagram(
        &self,
        _address: SocketAddr,
        _interface: Option<&str>,
    ) -> Result<Infallible, ServerBindError> {
        Err(ServerBindError::SocketCreationError(
            ErrorKind::Unsupported.into(),
        ))
    }

    fn datagram_address(&self, socket: &Infallible) -> io::Result<SocketAddr> {
        match *socket {}
    }

    fn reregister_datagram(
        &self,
        socket: &mut Infallible,
        _token: Token,
        _interest: Interest,
    ) -> io::Result<()> {
        match *socket {}
    }

    fn send_to(
        &self,
        socket: &Infallible,
        _payload: &[u8],
        _address: SocketAddr,
    ) -> io::Result<usize> {
        match *socket {}
    }

    fn recv_from(
        &self,
        socket: &Infallible,
        _buffer: &mut [u8],
    ) -> io::Result<(usize, SocketAddr)> {
        match *socket {}
    }

    fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }
}
