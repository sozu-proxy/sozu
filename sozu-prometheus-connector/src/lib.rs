//! # Sōzu prometheus connector
//!
//! Serves Sōzu's internal metrics on a `/metrics` route in the Prometheus
//! exposition format, querying the proxy over its command socket.
//!
//! The library target exists so `bin/` can run the connector from the `sozu`
//! binary behind a compile-time feature (#2002) while staying free of
//! `async fn`: [`run`] is blocking and builds its own tokio runtime. The
//! standalone `sozu-prometheus-connector` binary calls the same entry point,
//! so there is one implementation rather than two that drift.

pub mod svc;

use std::{path::PathBuf, sync::Arc};

use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info};

use crate::svc::{
    config::{self, ConnectorConfiguration},
    http,
    logging::{self, LoggingInitGuard},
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
    /// Boxed: `sozu_client::config::Error` is large enough that carrying it
    /// inline makes every `Result<_, Error>` in this module oversized
    /// (`clippy::result_large_err`), and this error is the rare path.
    #[error("failed to load sōzu configuration, {0}")]
    SozuConfiguration(Box<sozu_client::config::Error>),
    #[error("failed to build the tokio runtime, {0}")]
    Runtime(std::io::Error),
}

// -----------------------------------------------------------------------------
// Termination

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

// -----------------------------------------------------------------------------
// Entry point

/// Blocking entry point of the connector: serve Sōzu's metrics in the
/// Prometheus exposition format.
///
/// Owns its tokio runtime, so a caller that must stay free of `async fn` —
/// `bin/`, for `sozu exporter prometheus` (#2002) — only parses arguments and
/// calls this.
pub fn run(config_path: Option<PathBuf>, verbosity: usize) -> Result<(), Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Runtime)?
        .block_on(serve(config_path, verbosity))
}

async fn serve(config_path: Option<PathBuf>, verbosity: usize) -> Result<(), Error> {
    // -------------------------------------------------------------------------
    // Retrieve configuration
    let config = Arc::new(match config_path {
        Some(path) => ConnectorConfiguration::try_from(path).map_err(Error::Configuration)?,
        None => ConnectorConfiguration::try_new().map_err(Error::Configuration)?,
    });

    // -------------------------------------------------------------------------
    // Initialize logging system
    let _guard = match &config.sentry {
        Some(sentry_ctx) => logging::initialize_with_sentry(verbosity, sentry_ctx.to_owned())
            .map_err(Error::Logging)?,
        None => logging::initialize(verbosity)
            .map(|_| LoggingInitGuard::default())
            .map_err(Error::Logging)?,
    };

    // -------------------------------------------------------------------------
    // Load Sōzu configuration
    info!(
        path = config.sozu.configuration.display().to_string(),
        "Load Sōzu configuration"
    );
    let sozu_config = Arc::new(
        sozu_client::config::try_from(&config.sozu.configuration)
            .map_err(|error| Error::SozuConfiguration(Box::new(error)))?,
    );

    // -------------------------------------------------------------------------
    // Start HTTP server and listener to termination signals concurrently and
    // not in parallel

    let result = tokio::select! {
        r = terminate() => r.map_err(Error::Termination),
        r = http::server::serve(config, sozu_config) => r.map_err(Error::HttpServer),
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
