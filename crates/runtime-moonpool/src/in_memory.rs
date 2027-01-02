//! What a worker held in memory runs on: the connections of [`crate::net`], and a
//! channel to a main process that the harness plays.
//!
//! It is the runtime of `sozu_proto::server::Worker` here, as `Mio` is in production. Who
//! waits for the events and gives them to the worker is the harness
//! (`crates/testing/sim/src/worker.rs`).

use std::{io, os::fd::RawFd};

use sozu_command_lib::scm_socket::{Listeners, ScmSocketError};
use sozu_proto::runtime::{Handoff, Runtime, WorkerNetwork};

use crate::{
    net::{SimListener, SimNetwork, SimUdp},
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

    fn datagram_fd(&self, _datagram: &SimUdp) -> RawFd {
        unreachable!("no worker takes over from this one")
    }

    unsafe fn listener_from_fd(&self, fd: RawFd) -> SimListener {
        unreachable!("this worker was given no socket, and not {fd}")
    }

    unsafe fn datagram_from_fd(&self, fd: RawFd) -> SimUdp {
        unreachable!("this worker was given no socket, and not {fd}")
    }
}
