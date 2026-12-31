//! A Sōzu worker on Moonpool, instead of mio.
//!
//! A worker is one loop: it waits for events or for a deadline, and serves them. In
//! production mio waits, on the sockets of the machine and on its clock. Here a runtime
//! of Moonpool does, through the traits of [`moonpool_core`]: its simulator carries the
//! bytes over a network that delays, cuts and resets, on a clock that jumps to the next
//! thing that happens, and one seed always gives the same run.
//!
//! - [`MoonpoolNetwork`] is the network of that worker, and its epoll.
//! - [`MoonpoolWorker`] is the worker, with the loop around that epoll, and
//!   [`MainProcess`] what gives it orders.
//!
//! Nothing that ships links this crate, so neither Moonpool nor tokio enters `sozu` or
//! `sozu-lib` with it. `doc/testing.md` says where it stands among the simulations.

mod alarm;
mod network;
mod worker;

pub use network::{MoonpoolNetwork, NoDatagram};
pub use worker::{MainProcess, Moonpool, MoonpoolWorker, Nothing, Story};
