//! What the `http` and `admin` connectors of Sōzu decide alike, in one copy.
//!
//! - [`actions`]: the actions, the types of resources, and the right that each route asks for.
//! - [`biscuit`]: the policies, and what a service does with a token that it receives.
//! - [`reduction`]: what the holder of a client token keeps it to, and what a token says of itself.
//! - [`types`]: the JSON of the API of the `http` connector.
//! - [`canonical`]: the canonical form, its digest, and the identifiers made from it.
//! - [`identity`]: the names, and what a certificate says of the one that shows it.
//!
//! No file of this crate does I/O, reads a clock or draws a random number. The time, the root
//! keys, the revoked blocks and the key of a new block are arguments, so a connector, a simulation
//! and a test decide the same thing from the same input. `tests/sans_io.rs` reads the sources and
//! holds the crate to it. `biscuit-auth` itself looks at the monotonic clock to stop an evaluation
//! that lasts too long ([`biscuit::run_limits`]): that can only refuse.
//!
//! The two OpenAPI documents are in `openapi/`. They are the contract with the clients, and the
//! tests compare the tables and the types of this crate with them.

pub mod actions;
pub mod biscuit;
pub mod canonical;
pub mod identity;
pub mod reduction;
pub mod types;

/// The example of the README compiles.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;
