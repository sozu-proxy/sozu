#![recursion_limit = "256"]

//! # Sōzu ↔ Pulsar
//!
//! Both directions between Sōzu and an Apache Pulsar topic live here, so the
//! `magnetar` client, its retry mapping and the Pulsar configuration are
//! declared once:
//!
//! - [`svc::messaging`] **consumes** a topic and applies the requests it
//!   carries to Sōzu, which is what the `sozu-pulsar-connector` binary does;
//! - [`exporter`] **produces**, reading Sōzu's dedicated events socket
//!   (`events_socket`, #2001) and publishing each backend state change to a
//!   topic (#2004).
//!
//! The library target exists so `bin/` can run either from the `sozu` binary
//! behind a compile-time feature (#2002) while staying free of `async fn`:
//! every entry point exposed here is blocking and builds its own tokio
//! runtime.
//!
//! `magnetar` must be declared with `crypto-aws-lc-rs` wherever it appears in
//! this workspace — see the manifest and `CLAUDE.md`. A `crypto-ring`
//! declaration anywhere puts `rustls/ring` beside `rustls/aws-lc-rs` and
//! rustls then cannot pick a process-level provider, which panics at runtime
//! while compiling and `cargo check`ing clean.

pub mod exporter;
pub mod svc;
