//! What the garden runs of Sōzu itself, in WebAssembly: the parser and the
//! converters of kawa, the balancing of `sozu-proto`, its HTTP/2 scheduler and its
//! UDP manager, taken from the files the proxy is built from.
//!
//! A page and a module share bytes only: JavaScript writes at [`input`], calls
//! a function, and reads its answer, JSON, at [`output`]. The number returned is
//! the length of that answer. `www/js/sozu.js` is the other side.

/// The logger of the proxy, which has nowhere to write here.
macro_rules! trace {
    ($($told:tt)*) => {};
}

mod clearing;
mod pond;
mod river;
mod storm;
mod weave;

/// The balancing policies, from the file the proxy is built from.
#[allow(dead_code)]
#[path = "../../../crates/proto/src/load_balancing.rs"]
mod load_balancing;

/// What the policies read of the time that a backend takes, from the file the proxy is
/// built from.
#[allow(dead_code)]
#[path = "../../../crates/proto/src/request_latency.rs"]
mod request_latency;

/// The UDP manager, whole: it does no input nor output.
#[allow(dead_code, unused_imports)]
#[path = "../../../crates/proto/src/protocol/udp/mod.rs"]
mod udp;
mod protocol {
    pub(crate) use crate::udp;
}

// These files name a few things of the proxy, which are given here: the crate
// `sozu_command`, `crate::sozu_command`, `crate::backends` and `crate::server`.
extern crate self as sozu_command;

/// What `load_balancing.rs` reads of a backend, and nothing else: the real one
/// holds sockets.
mod backends {
    use std::{net::SocketAddr, time::Instant};

    use crate::proto::command::LoadBalancingParams;

    #[derive(Debug)]
    pub struct Backend {
        pub address: SocketAddr,
        pub active_connections: usize,
        pub active_requests: usize,
        pub active_flows: usize,
        pub load_balancing_parameters: Option<LoadBalancingParams>,
    }

    impl Backend {
        /// Read by `LoadMetric::ConnectionTime` only, which the garden does not
        /// offer.
        pub fn peak_ewma_connection(&mut self, _now: Instant) -> f64 {
            0.0
        }

        /// Read by `LoadMetric::RequestLatency` only, which the garden does not
        /// offer either.
        pub fn expected_latency(&self, fastest: f64, _now: Instant) -> f64 {
            fastest
        }

        /// Read with [`Self::expected_latency`]. No request of the garden waits for a
        /// connection to open.
        pub fn requests_given(&self) -> usize {
            self.active_requests
        }

        /// Read with [`Self::expected_latency`].
        pub fn average_latency(&self) -> Option<f64> {
            None
        }

        /// No connection of the garden is ever at rest.
        pub fn connections_in_use(&self) -> usize {
            self.active_connections
        }
    }
}

pub mod config {
    pub const DEFAULT_SHARD_MIN_BACKENDS: u32 = 8;
    pub const DEFAULT_SUBNET_IPV4_PREFIX: u32 = 32;
    pub const DEFAULT_SUBNET_IPV6_PREFIX: u32 = 128;
}

pub mod state {
    pub type ClusterId = String;
}

mod server {
    use std::net::IpAddr;

    /// The key of the limit of flows per subnet, which the garden does not set.
    pub fn subnet_key(address: &IpAddr, _ipv4: u32, _ipv6: u32) -> IpAddr {
        *address
    }
}

pub mod logging {
    /// Read by the log lines only.
    pub fn ansi_palette() {}
}

/// The messages of `command.proto` that `load_balancing.rs` reads.
pub mod proto {
    pub mod command {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub enum LoadMetric {
            #[default]
            Connections,
            Requests,
            ConnectionTime,
            RequestLatency,
        }

        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub enum ShardMode {
            #[default]
            Fallback,
            Strict,
        }

        impl TryFrom<i32> for ShardMode {
            type Error = ();
            fn try_from(mode: i32) -> Result<Self, ()> {
                match mode {
                    0 => Ok(Self::Fallback),
                    1 => Ok(Self::Strict),
                    _ => Err(()),
                }
            }
        }

        #[derive(Clone, Copy, Debug)]
        pub struct LoadBalancingParams {
            pub weight: i32,
        }
    }
}

/// As much as one buffer of a session holds by default.
const INPUT: usize = 16_393;
const OUTPUT: usize = 1 << 17;
static mut IN: [u8; INPUT] = [0; INPUT];
static mut OUT: [u8; OUTPUT] = [0; OUTPUT];

/// Where JavaScript writes, at most `16_393` bytes.
#[unsafe(no_mangle)]
pub extern "C" fn input() -> *mut u8 {
    &raw mut IN as *mut u8
}

/// Where the last answer is.
#[unsafe(no_mangle)]
pub extern "C" fn output() -> *const u8 {
    &raw const OUT as *const u8
}

/// The first `length` bytes that JavaScript wrote.
fn given(length: usize) -> &'static [u8] {
    // SAFETY: a page runs one call at a time, on one thread, and writes to `IN`
    // between two calls only, so nothing changes these bytes while they are read.
    unsafe { std::slice::from_raw_parts(&raw const IN as *const u8, length.min(INPUT)) }
}

fn answer(text: &str) -> usize {
    assert!(text.len() <= OUTPUT, "the answer fits");
    // SAFETY: `text` is not longer than `OUT`, which no reference points to.
    unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), &raw mut OUT as *mut u8, text.len()) };
    text.len()
}
