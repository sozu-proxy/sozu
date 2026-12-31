//! A Sōzu worker on Moonpool, instead of mio.
//!
//! A worker is one loop: it waits for events or for a deadline, and serves them. In
//! production mio waits, on the sockets of the machine and on its clock. Here a runtime
//! of Moonpool does, through the traits of [`moonpool_core`]: its simulator carries the
//! bytes over a network that delays, cuts and resets, on a clock that jumps to the next
//! thing that happens, and one seed always gives the same run.
//!
//! - [`net`] is the kernel of that worker's machine: a network held in memory, whose sockets
//!   and epoll answer like Linux's. [`Socket`] is one end of a pair of Unix sockets on it.
//! - [`MoonpoolNetwork`] carries what crosses it to the other machines, and waits.
//! - [`DatagramNetwork`] carries the datagrams, which Moonpool does not have, and gives the
//!   peers of the worker their UDP sockets.
//! - [`MoonpoolWorker`] is the worker, with the loop around that epoll, and
//!   [`MainProcess`] what gives it orders.
//! - [`in_memory`] is what a worker runs on without Moonpool: that kernel alone, for a
//!   harness that plays every other machine itself (`crates/testing/sim/src/worker.rs`).
//!
//! Nothing that ships links this crate, so neither Moonpool nor tokio enters `sozu` or
//! `sozu-lib` with it. `doc/testing.md` says where it stands among the simulations.

mod alarm;
mod datagrams;
pub mod in_memory;
pub mod net;
mod network;
mod socket;
mod worker;

pub use datagrams::{Crossing, DatagramNetwork, DatagramSocket, Quality};
pub use network::MoonpoolNetwork;
pub use socket::{Kernel, Socket};
pub use worker::{MainProcess, Moonpool, MoonpoolWorker, Nothing, Story};
