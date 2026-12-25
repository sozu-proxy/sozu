//! # Logging module
//!
//! This module provides logging facilities and helpers

use sentry_tracing::{BreadcrumbLayer, ErrorLayer, SpanLayer};
use serde::{Deserialize, Serialize};
use tracing::Level;
use tracing_subscriber::{
    filter::{LevelFilter, filter_fn},
    prelude::*,
};

// -----------------------------------------------------------------------------
// Error enumeration

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to set global default subscriber, {0}")]
    GlobalDefaultSubscriber(tracing::subscriber::SetGlobalDefaultError),
    #[error("failed to create a tracing registry")]
    TracingRegistry(tracing_subscriber::util::TryInitError),
    #[error("the 'dsn' of '[sentry]' is not valid, {0}")]
    SentryDsn(sentry::types::ParseDsnError),
}

// -----------------------------------------------------------------------------
// SentryContext

/// The URL and context used to forward errors to our sentry API
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct SentryContext {
    /// The Data Source Name of our API, typically "https://something@glitchtip.corp.clever-cloud.com/xx"
    #[serde(rename = "dsn")]
    pub dsn: String,
    /// Possible values: "development" or "production",
    /// see https://docs.rs/sentry/0.49.6/sentry/struct.ClientOptions.html#structfield.environment
    #[serde(rename = "environment")]
    pub environment: String,
}

impl SentryContext {
    pub fn new<T, S>(dsn: T, env: S) -> Self
    where
        T: ToString,
        S: ToString,
    {
        Self {
            dsn: dsn.to_string(),
            environment: env.to_string(),
        }
    }
}

// -----------------------------------------------------------------------------
// LoggingInitGuard

#[derive(Default)]
pub struct LoggingInitGuard {
    #[allow(dead_code)]
    sentry_guard: Option<sentry::ClientInitGuard>,
}

impl From<Option<sentry::ClientInitGuard>> for LoggingInitGuard {
    #[tracing::instrument(skip_all)]
    fn from(sentry_guard: Option<sentry::ClientInitGuard>) -> Self {
        Self { sentry_guard }
    }
}

// -----------------------------------------------------------------------------
// Initialize logging system functions

/// Initialize the local logger
#[tracing::instrument]
pub fn initialize(verbosity: usize) -> Result<(), Error> {
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(level(verbosity))
            .with_thread_names(true)
            .with_line_number(true)
            .with_thread_ids(true)
            .with_target(true)
            .finish(),
    )
    .map_err(Error::GlobalDefaultSubscriber)
}

/// Initialize the local logger and the sentry hook.
///
/// Most importantly, keep the produced logging guard in a variable that will not
/// leave the main scope:
///
/// ```
/// use functions_sdk::logging::{initialize_with_sentry, SentryContext};
///
/// let _logging_guard_to_keep_around = initialize_with_sentry(
///     2,
///     SentryContext::new(
///         "https://something@glitchtip.corp.clever-cloud.com/xx",
///         "development",
///     )
/// ).expect("Could not initialize logging together with the sentry hook");
/// ```
#[tracing::instrument(skip_all)]
pub fn initialize_with_sentry(
    verbosity: usize,
    sentry_ctx: SentryContext,
) -> Result<LoggingInitGuard, Error> {
    let format_layer = tracing_subscriber::fmt::Layer::new()
        .with_writer(std::io::stdout.with_max_level(level(verbosity)))
        .with_thread_names(true)
        .with_line_number(true)
        .with_thread_ids(true)
        .with_target(true);

    let sentry_guard =
        LoggingInitGuard::from(sentry_initialize(sentry_ctx.dsn, sentry_ctx.environment)?);

    tracing_subscriber::registry()
        .with(format_layer)
        // The default selection of the former combined `sentry_tracing::layer()`:
        // INFO and above spans become transactions, WARN and INFO events
        // breadcrumbs, and ERROR events Sentry events.
        .with(SpanLayer::new().with_filter(LevelFilter::INFO))
        .with(BreadcrumbLayer::new().with_filter(filter_fn(|metadata| {
            matches!(*metadata.level(), Level::WARN | Level::INFO)
        })))
        .with(ErrorLayer::new().with_filter(LevelFilter::ERROR))
        .try_init()
        .map_err(Error::TracingRegistry)?;

    Ok(sentry_guard)
}

// -----------------------------------------------------------------------------
// helpers

pub const fn level(verbosity: usize) -> Level {
    match verbosity {
        0 => Level::ERROR,
        1 => Level::WARN,
        2 => Level::INFO,
        3 => Level::DEBUG,
        _ => Level::TRACE,
    }
}

fn sentry_initialize(
    dsn: String,
    environment: String,
) -> Result<Option<sentry::ClientInitGuard>, Error> {
    if dsn.is_empty() {
        return Ok(None);
    }
    // `sentry::init` panics on a text that it cannot parse.
    let dsn: sentry::types::Dsn = dsn.parse().map_err(Error::SentryDsn)?;

    let options = sentry::ClientOptions::new()
        .maybe_release(sentry::release_name!())
        .environment(environment);

    Ok(Some(sentry::init((dsn, options))))
}

/// What the code under test logs, spans included.
#[cfg(test)]
pub(crate) mod capture {
    use std::{cell::RefCell, io, sync::Once};

    use tracing::Level;
    use tracing_subscriber::{filter::Targets, fmt::format::FmtSpan, prelude::*};

    thread_local! {
        /// Each test has a thread of its own.
        static LOG: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    struct Log;

    impl io::Write for Log {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            LOG.with_borrow_mut(|log| log.extend(buffer));
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Keep what this crate logs, in every test from now on.
    ///
    /// `tracing` remembers for the whole process whether a line is wanted, so
    /// that a subscriber of one test would miss the lines that another test,
    /// which has none, reaches first.
    pub(crate) fn start() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            tracing_subscriber::registry()
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_ansi(false)
                        .with_span_events(FmtSpan::NEW)
                        .with_writer(|| Log),
                )
                .with(Targets::new().with_target(env!("CARGO_CRATE_NAME"), Level::TRACE))
                .init();
        });
    }

    /// Everything that the running test logged.
    pub(crate) fn logged() -> String {
        LOG.with_borrow(|log| String::from_utf8_lossy(log).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The DSN holds the key that lets a program write to the project.
    #[test]
    fn the_dsn_is_not_written_in_a_span() {
        capture::start();

        // Nothing listens on this port, and the subscriber of the test is there
        // first.
        let refused = initialize_with_sentry(
            0,
            SentryContext::new("http://secret-key@127.0.0.1:1/1", "test"),
        );
        assert!(refused.is_err(), "a process has one subscriber");

        let logged = capture::logged();
        assert!(
            logged.contains("initialize_with_sentry"),
            "the span is captured, got {logged}"
        );
        assert!(!logged.contains("secret-key"), "got {logged}");
    }

    /// `example.config.toml` holds this value, and Sentry panics on it.
    #[test]
    fn an_invalid_dsn_is_refused_without_a_panic() {
        let refused = sentry_initialize(String::from("https://..."), String::from("test"));

        assert!(matches!(refused, Err(Error::SentryDsn(_))));
    }
}
