//! # Configuration module
//!
//! This module provides structures and helpers to interact with the configuration

use std::{
    env::{self, VarError},
    fmt,
    net::SocketAddr,
    num::NonZeroU64,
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
// Sōzu

/// Sōzu-related configuration
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct Sozu {
    /// Path to pki directory
    #[serde(rename = "pki")]
    pub pki: PathBuf,
    /// Path to configuration file
    #[serde(rename = "configuration")]
    pub configuration: PathBuf,
    /// Listener socket address
    #[serde(rename = "listener")]
    pub listener: SocketAddr,
}

// -----------------------------------------------------------------------------
// Configuration

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct ConnectorConfiguration {
    /// Socket address on which expose metrics server
    #[serde(rename = "listening-address")]
    pub listening_address: SocketAddr,
    /// Duration between two checks of pki directory, in milliseconds
    #[serde(rename = "interval")]
    pub interval: NonZeroU64,
    /// Sōzu configuration
    #[serde(rename = "sozu")]
    pub sozu: Sozu,
    /// Sentry configuration
    #[serde(rename = "sentry")]
    pub sentry: Option<SentryContext>,
}

impl TryFrom<PathBuf> for ConnectorConfiguration {
    type Error = Error;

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

#[cfg(test)]
mod tests {
    use super::*;

    /// The README tells to start from it.
    #[test]
    fn the_example_is_a_valid_file() {
        let example = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/example.config.toml"));

        let config = ConnectorConfiguration::try_from(example).expect("a file for the connector");

        assert!(config.sentry.is_some(), "it has a [sentry] section");
    }

    /// The timer of tokio panics on a period of zero.
    #[test]
    fn an_interval_of_zero_is_refused() {
        let directory = tempfile::tempdir().expect("a directory");
        let file = directory.path().join("connector.toml");
        std::fs::write(
            &file,
            r#"
                listening-address = "127.0.0.1:0"
                interval = 0

                [sozu]
                listener = "127.0.0.1:8443"
                configuration = "sozu.toml"
                pki = "pki"
            "#,
        )
        .expect("to write the file");

        let error = ConnectorConfiguration::try_from(file).expect_err("an interval of zero");

        assert!(
            error.to_string().contains("interval"),
            "the error names the key, got {error}"
        );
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
                example().replace("interval = 30_000", &format!("interval = \"{SECRET}\"")),
                "interval",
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
