//! # Sōzu connector issuer
//!
//! The issuer of the `http` and `admin` connectors, and its command line: it creates the root key
//! and the certification authority, and signs the tokens and the certificates that these connectors
//! accept. It is a crate of its own so that none of them links what reads the private root key.
//!
//! The library target exists so `crates/bin/` can run the commands from the `sozu` binary behind a
//! compile-time feature: [`cli::run`] is blocking. The standalone `sozu-connector-issuer` binary
//! calls it too.
//!
//! What a service decides alike is in `sozu-connector-contract`, and this crate holds what the
//! issuer alone does. It depends on nothing that opens the command socket of a Sōzu.
//!
//! [`cli::token`] is for the holders of the tokens, who have no key of the issuer: it reads a token,
//! and makes one that does less.

pub mod cli;
pub mod issuer;
