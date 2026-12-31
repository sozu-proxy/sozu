//! What a worker asks of the runtime it runs on.
//!
//! A [`Worker`](crate::server::Worker) does everything but wait. A runtime gives it the
//! three things below, waits for an event of any of them, and hands the worker what
//! happened. It has to:
//!
//! 1. have the channel report its events under `Token(0)`, for reads and writes, and the
//!    statsd socket under `Token(2)`, for writes (`Aggregator::socket_mut`). The network
//!    reports those of the other tokens itself;
//! 2. call `Worker::start`, once;
//! 3. then, until a turn answers [`AfterTurn::Stop`](crate::turn::AfterTurn), call
//!    `Worker::before_wait`, wait for an event for as long as it says at most, and give
//!    the events to `Worker::turn`, in their order. A wait that leaves some for the next
//!    gives [`EVENTS_PER_TURN`](crate::turn::EVENTS_PER_TURN) of them or more, the first
//!    that came: the worker takes fewer for all there was, and judges the deadlines of
//!    the peers it did not hear of.
//!
//! `sozu_runtime_mio::server::Server` is that loop on mio, over the sockets of the kernel.
//! Two things are of the thread and not of the runtime: the clock ([`clock`](crate::clock)) and
//! the timers ([`TIMER`](crate::server::TIMER)). A simulation that runs several workers on one
//! thread keeps each of them in a [`GivenThread`](crate::thread::GivenThread).

use std::{io, os::fd::RawFd};

use sozu_command::{
    channel::ChannelStream,
    scm_socket::{Listeners, ScmSocket, ScmSocketError},
};

use crate::{
    transport::{HttpsStream, Network},
    udp::UdpNetwork,
};

/// The parts of a runtime that a worker holds.
pub trait Runtime {
    /// The clients, the backends and the listening sockets.
    type Network: WorkerNetwork;
    /// The stream that the orders of the main process come on.
    type Channel: ChannelStream;
    /// What the listening sockets go through, from a worker to the one that replaces it.
    type Handoff: Handoff;

    /// Run `work`, which computes for longer than a worker may stop serving. A runtime of
    /// production starts a thread for it, called `name` (15 bytes at most, or Linux cuts
    /// it), and returns at once. One that has a single thread runs it here: a simulation
    /// then finds it done, whatever its seed.
    ///
    /// `work` shares nothing with the worker, but what it leaves in a static that the worker
    /// reads without waiting. It has neither its logger nor its metrics, which belong to the
    /// thread of the worker. An error says that `work` did not and will not run.
    fn run_aside(name: &'static str, work: fn()) -> io::Result<()>;
}

/// A network that every listener of a worker can use, and whose listening sockets can go
/// to another worker.
///
/// [`Listeners`] names each socket that changes hands by a number. It is the file
/// descriptor of a socket of the kernel. Another network gives its sockets numbers of its
/// own, and no two sockets that are open have the same one.
pub trait WorkerNetwork: UdpNetwork + Network<Stream: HttpsStream> + 'static {
    /// The number of `listener`, which stays open and with its owner.
    fn listener_fd(&self, listener: &Self::Listener) -> RawFd;

    /// The number of `datagram`, as [`Self::listener_fd`].
    fn datagram_fd(&self, datagram: &Self::Datagram) -> RawFd;

    /// The listening socket that a [`Handoff`] received under the number `fd`.
    ///
    /// # Safety
    ///
    /// `fd` must name an open socket of this kind that nothing else owns: the caller took
    /// it out of the [`Listeners`] it came in, and gives it here once.
    unsafe fn listener_from_fd(&self, fd: RawFd) -> Self::Listener;

    /// The socket of a UDP listener that a [`Handoff`] received under the number `fd`.
    ///
    /// # Safety
    ///
    /// As for [`Self::listener_from_fd`].
    unsafe fn datagram_from_fd(&self, fd: RawFd) -> Self::Datagram;
}

/// What the listening sockets go through, from a worker to the one that replaces it.
///
/// A worker reads it once, before its first turn, and waits for the answer. The main
/// process always sends one: it is empty for a worker that replaces nobody.
pub trait Handoff {
    /// Whether the next calls wait for the other end.
    fn set_blocking(&mut self, blocking: bool) -> Result<(), ScmSocketError>;

    /// Send these sockets, in one message. They stay open here.
    fn send_listeners(&self, listeners: &Listeners) -> Result<(), ScmSocketError>;

    /// Receive the sockets of one message.
    fn receive_listeners(&self) -> Result<Listeners, ScmSocketError>;

    /// Receive the sockets of every message up to an empty one.
    fn receive_listener_batches(&self) -> Result<Listeners, ScmSocketError>;
}

impl Handoff for ScmSocket {
    fn set_blocking(&mut self, blocking: bool) -> Result<(), ScmSocketError> {
        ScmSocket::set_blocking(self, blocking)
    }

    fn send_listeners(&self, listeners: &Listeners) -> Result<(), ScmSocketError> {
        ScmSocket::send_listeners(self, listeners)
    }

    fn receive_listeners(&self) -> Result<Listeners, ScmSocketError> {
        ScmSocket::receive_listeners(self)
    }

    fn receive_listener_batches(&self) -> Result<Listeners, ScmSocketError> {
        ScmSocket::receive_listener_batches(self)
    }
}
