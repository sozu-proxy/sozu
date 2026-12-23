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
//! The library target exists so `crates/bin/` can run either from the `sozu` binary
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

use std::{path::PathBuf, sync::Arc};

use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info};

use crate::svc::{
    config::{self, ConnectorConfiguration},
    http,
    logging::{self, LoggingInitGuard},
    messaging,
};

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to load configuration, {0}")]
    Configuration(config::Error),
    #[error("failed to initialize the logging system, {0}")]
    Logging(logging::Error),
    #[error("failed to create handler on termination signal, {0}")]
    Termination(std::io::Error),
    #[error("failed to serve http server, {0}")]
    HttpServer(http::server::Error),
    #[error("failed to load sōzu configuration, {0}")]
    SozuConfiguration(Box<sozu_client::config::Error>),
    #[error("failed to connect and consume pulsar topic, {0}")]
    Consume(messaging::Error),
    #[error("failed to build the tokio runtime, {0}")]
    Runtime(std::io::Error),
}

/// Resolve once the process receives SIGINT (Ctrl-C) or SIGTERM (what
/// `systemctl stop` sends), so that both take the graceful exit path.
async fn terminate() -> std::io::Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;

    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }

    Ok(())
}

/// Blocking entry point of the connector: consume a Pulsar topic and apply
/// the requests it carries to Sōzu.
///
/// Owns its tokio runtime, so a caller that must stay free of `async fn` —
/// `crates/bin/`, for `sozu connector pulsar` (#2002) — only parses arguments and
/// calls this. The standalone `sozu-pulsar-connector` binary calls it too, so
/// there is one implementation rather than two that drift.
pub fn run(config_path: Option<PathBuf>, verbosity: usize) -> Result<(), Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Runtime)?
        .block_on(consume(config_path, verbosity))
}

async fn consume(config_path: Option<PathBuf>, verbosity: usize) -> Result<(), Error> {
    let config = Arc::new(match config_path {
        Some(path) => ConnectorConfiguration::try_from(path).map_err(Error::Configuration)?,
        None => ConnectorConfiguration::try_new().map_err(Error::Configuration)?,
    });

    let _guard = match &config.sentry {
        Some(sentry_ctx) => logging::initialize_with_sentry(verbosity, sentry_ctx.to_owned())
            .map_err(Error::Logging)?,
        None => logging::initialize(verbosity)
            .map(|_| LoggingInitGuard::default())
            .map_err(Error::Logging)?,
    };

    info!(
        path = config.sozu.configuration.display().to_string(),
        "Load Sōzu configuration"
    );

    let sozu_config = Arc::new(
        sozu_client::config::try_from(&config.sozu.configuration)
            .map_err(|error| Error::SozuConfiguration(Box::new(error)))?,
    );

    // Terminate, serve and consume concurrently rather than in parallel.
    let result = tokio::select! {
        r = terminate() => r.map_err(Error::Termination),
        r = http::server::serve(config.to_owned()) => r.map_err(Error::HttpServer),
        r = messaging::consume(config, sozu_config) => r.map_err(Error::Consume),
    };

    if let Err(err) = result {
        error!(
            error = err.to_string(),
            "Could not execute {} properly",
            env!("CARGO_PKG_NAME")
        );
        return Err(err);
    }

    info!("Gracefully halted {}!", env!("CARGO_PKG_NAME"));
    Ok(())
}
