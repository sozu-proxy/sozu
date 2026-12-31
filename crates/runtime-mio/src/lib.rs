//! The runtime of a worker of production: the sockets of the kernel, watched by mio.
//!
//! What a worker does is in `sozu-proto`, which names neither a socket nor a system call.
//! This crate gives it both: [`server::Mio`] is its runtime, and [`server::Server`] the loop
//! that waits for its events.
//!
//! The unit tests of `sozu-proto` run sessions over real sockets. They include this file as
//! a module of their own, since a dependency would bring a second copy of the traits that it
//! implements. So a file of this crate names those of `sozu-proto` as `sozu_proto::…`, and
//! its own as `crate::…`, which `sozu-proto` has at the same path under test.

pub mod network;
pub mod over_mio;
pub mod server;
pub mod socket;
#[cfg(all(target_os = "linux", feature = "splice"))]
pub mod splice;
pub mod statsd;
pub mod testing;
pub mod workers;
