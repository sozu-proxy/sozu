//! # Configuration module
//!
//! This module provides structures and helpers to interact with the configuration

use std::{
    env::{self, VarError},
    fmt,
    net::SocketAddr,
    path::PathBuf,
};

use config::{Config, ConfigError, File};
use serde::{Deserialize, Serialize};
use sozu_client::config::WithoutText;

use crate::svc::logging::SentryContext;

// -----------------------------------------------------------------------------
// Error

/// The file can hold a credential: neither the `Display` nor the `Debug` quotes
/// it, see [`WithoutText`].
#[derive(thiserror::Error)]
pub enum Error {
    #[error("failed to build configuration, {}", WithoutText(.0))]
    Build(ConfigError),
    #[error("failed to serialize configuration, {}", WithoutText(.0))]
    Serialize(ConfigError),
    #[error("failed to retrieve environment variable '{0}', {1}")]
    EnvironmentVariable(&'static str, VarError),
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Build(error) => f.debug_tuple("Build").field(&WithoutText(error)).finish(),
            Self::Serialize(error) => f
                .debug_tuple("Serialize")
                .field(&WithoutText(error))
                .finish(),
            Self::EnvironmentVariable(name, error) => f
                .debug_tuple("EnvironmentVariable")
                .field(name)
                .field(error)
                .finish(),
        }
    }
}

// -----------------------------------------------------------------------------
// Sozu

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct Sozu {
    #[serde(rename = "configuration")]
    pub configuration: PathBuf,
}

// -----------------------------------------------------------------------------
// Configuration

/// Default of `metrics-cache-ttl-seconds`: shorter than any usual scrape
/// interval, so a single Prometheus never reads an outcome twice, and long
/// enough that requests nobody asked for cost Sōzu a query every five seconds
/// at most.
pub const DEFAULT_METRICS_CACHE_TTL_SECONDS: u64 = 5;

const fn default_metrics_cache_ttl_seconds() -> u64 {
    DEFAULT_METRICS_CACHE_TTL_SECONDS
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct ConnectorConfiguration {
    #[serde(rename = "listening-address")]
    pub listening_address: SocketAddr,
    /// How long, in seconds, the outcome of a metrics query to Sōzu answers
    /// the `/metrics` requests that follow it, a failure included. Sōzu is
    /// queried at most once per such period, and never by two requests at
    /// once. `0` keeps nothing: every request that finds no query in flight
    /// sends one.
    #[serde(
        rename = "metrics-cache-ttl-seconds",
        default = "default_metrics_cache_ttl_seconds"
    )]
    pub metrics_cache_ttl_seconds: u64,
    /// Emit per-worker metric series (labelled with `worker_id`) in addition to
    /// the aggregated ones. Disabled by default to keep the exported output
    /// byte-identical to earlier releases and to avoid the extra cardinality.
    #[serde(rename = "per-worker-metrics", default)]
    pub per_worker_metrics: bool,
    #[serde(rename = "sozu")]
    pub sozu: Sozu,
    #[serde(rename = "sentry")]
    pub sentry: Option<SentryContext>,
}

impl TryFrom<PathBuf> for ConnectorConfiguration {
    type Error = Error;

    #[tracing::instrument]
    fn try_from(path: PathBuf) -> Result<Self, Self::Error> {
        Config::builder()
            .add_source(File::from(path).required(true))
            .build()
            .map_err(Error::Build)?
            .try_deserialize()
            .map_err(Error::Serialize)
    }
}

impl ConnectorConfiguration {
    #[tracing::instrument]
    pub fn try_new() -> Result<Self, Error> {
        let homedir = env::var("HOME").map_err(|err| Error::EnvironmentVariable("HOME", err))?;

        Config::builder()
            .add_source(
                File::from(PathBuf::from(format!(
                    "/usr/share/{}/config",
                    env!("CARGO_PKG_NAME")
                )))
                .required(false),
            )
            .add_source(
                File::from(PathBuf::from(format!(
                    "/etc/{}/config",
                    env!("CARGO_PKG_NAME")
                )))
                .required(false),
            )
            .add_source(
                File::from(PathBuf::from(format!(
                    "{}/.config/{}/config",
                    homedir,
                    env!("CARGO_PKG_NAME")
                )))
                .required(false),
            )
            .add_source(
                File::from(PathBuf::from(format!(
                    "{}/.local/share/{}/config",
                    homedir,
                    env!("CARGO_PKG_NAME")
                )))
                .required(false),
            )
            .add_source(File::from(PathBuf::from("config")).required(false))
            .build()
            .map_err(Error::Build)?
            .try_deserialize()
            .map_err(Error::Serialize)
    }
}

// -----------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use config::FileFormat;

    use super::*;

    fn parse(toml: &str) -> ConnectorConfiguration {
        Config::builder()
            .add_source(File::from_str(toml, FileFormat::Toml))
            .build()
            .expect("configuration to build")
            .try_deserialize()
            .expect("configuration to deserialize")
    }

    const MINIMAL: &str = r#"
        listening-address = "127.0.0.1:3000"

        [sozu]
        configuration = "/etc/sozu/config.toml"
    "#;

    /// A configuration written before the key existed gets the cache.
    #[test]
    fn the_metrics_cache_is_on_when_the_key_is_absent() {
        let config = parse(MINIMAL);

        assert_eq!(
            config.metrics_cache_ttl_seconds,
            DEFAULT_METRICS_CACHE_TTL_SECONDS
        );
        assert_ne!(config.metrics_cache_ttl_seconds, 0);
    }

    #[test]
    fn the_metrics_cache_time_to_live_is_read_from_the_file() {
        let zero = parse(&format!("metrics-cache-ttl-seconds = 0\n{MINIMAL}"));
        assert_eq!(zero.metrics_cache_ttl_seconds, 0);

        let thirty = parse(&format!("metrics-cache-ttl-seconds = 30\n{MINIMAL}"));
        assert_eq!(thirty.metrics_cache_ttl_seconds, 30);
    }

    /// The README tells to start from it.
    #[test]
    fn the_example_is_a_valid_file() {
        let example = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/example.config.toml"));

        let config = ConnectorConfiguration::try_from(example).expect("a file for the connector");

        assert!(config.sentry.is_some(), "it has a [sentry] section");
    }

    /// `main` prints the `Debug` of the error that it returns, and `sozu` its
    /// `Display` too.
    #[test]
    fn an_error_does_not_hold_the_text_of_the_file() {
        const SECRET: &str = "FAKE-S3CRET";
        let directory = tempfile::tempdir().expect("a directory");
        let file = directory.path().join("connector.toml");

        for (content, place) in [
            (
                format!("[sentry]\ndsn = \"{SECRET}\" oops"),
                "connector.toml",
            ),
            (
                example().replace(
                    "# metrics-cache-ttl-seconds = 5",
                    &format!("metrics-cache-ttl-seconds = \"{SECRET}\""),
                ),
                "metrics-cache-ttl-seconds",
            ),
        ] {
            std::fs::write(&file, content).expect("to write the file");

            let error = ConnectorConfiguration::try_from(file.to_owned()).expect_err("a bad file");

            let (Error::Build(detail) | Error::Serialize(detail)) = &error else {
                panic!("an error of the file, got {error:?}");
            };
            assert!(detail.to_string().contains(SECRET), "got {detail}");
            for shown in [error.to_string(), format!("{error:?}")] {
                assert!(!shown.contains(SECRET), "got {shown}");
                assert!(shown.contains(place), "got {shown}");
            }
        }
    }

    fn example() -> String {
        let example = concat!(env!("CARGO_MANIFEST_DIR"), "/example.config.toml");
        std::fs::read_to_string(example).expect("the example")
    }
}
