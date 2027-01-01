//! # Sōzu admin connector
//!
//! What the `admin` connector is made of. Today it is the issuer alone, and its command line: it
//! creates the root key and the certification authority, and signs the tokens and the certificates
//! that a connector accepts.
//!
//! The library target exists so `crates/bin/` can run the commands from the `sozu` binary behind a
//! compile-time feature: [`cli::run`] is blocking. The standalone `sozu-admin-connector` binary
//! calls it too.
//!
//! What a service decides alike is in `sozu-connector-contract`, and this crate holds what the
//! issuer alone does. It depends on nothing that opens the command socket of a Sōzu.

pub mod cli;
pub mod issuer;
