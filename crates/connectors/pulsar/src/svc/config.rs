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
// Batch

/// Batching-related configuration
#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug)]
pub struct Retry {
    /// Duration between considering that a connection has timeout
    #[serde(rename = "timeout")]
    pub timeout: u64,
    /// Duration to keep alive a connection
    #[serde(rename = "keep-alive")]
    pub keep_alive: u64,
    /// Minimum duration of a backoff retry
    #[serde(rename = "min-backoff-duration")]
    pub min_backoff_duration: u64,
    /// Maximum duration of a backoff retry
    #[serde(rename = "max-backoff-duration")]
    pub max_backoff_duration: u64,
    /// Maximum number of retries
    #[serde(rename = "max-retries")]
    pub max_retries: u32,
}

// -----------------------------------------------------------------------------
// Pulsar

/// Pulsar-related configuration
#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug)]
pub struct Pulsar {
    /// The URL of the pulsar server
    #[serde(rename = "url")]
    pub url: String,
    /// Biscuit for authentication to Pulsar
    #[serde(rename = "token")]
    pub token: String,
    /// The pulsar tenant/namespace/topic on which to consume messages to transmit to Sōzu
    #[serde(rename = "topic")]
    pub topic: String,
    /// Pulsar retry options
    #[serde(rename = "retry")]
    pub retry: Retry,
    /// PEM file of the certificate authorities that sign the broker's
    /// certificate, trusted instead of the system store. Absent, a
    /// `pulsar+ssl://` broker must present a certificate the system trust
    /// store accepts for the address the connector dials: the host of `url`,
    /// and each broker's advertised address after a lookup.
    #[serde(rename = "tls-trust-certs", default)]
    pub tls_trust_certs: Option<PathBuf>,
    /// Accept any broker certificate without verifying it. Off by default:
    /// with it on, anyone on the path to the broker can read `token` and send
    /// the connector requests it applies to Sōzu. Never set it together with
    /// `tls-trust-certs`.
    #[serde(rename = "tls-allow-insecure-connection", default)]
    pub tls_allow_insecure_connection: bool,
}

// -----------------------------------------------------------------------------
// Batch

/// Sōzu batching-related configuration
#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug)]
pub struct Batch {
    /// limit to the number of requests in a batch
    #[serde(rename = "max-requests")]
    pub max_requests: u64,
    /// limit to the size of a batch, (in bytes)
    #[serde(rename = "max-size")]
    pub max_size: u64,
    /// maximum time that a request waits in a batch before it is sent, (in seconds)
    #[serde(rename = "max-wait-time")]
    pub max_wait_time: u64,
}

// -----------------------------------------------------------------------------
// Sōzu

/// Sōzu-related configuration
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct Sozu {
    #[serde(rename = "batch")]
    pub batch: Batch,
    #[serde(rename = "configuration")]
    pub configuration: PathBuf,
    #[serde(rename = "deduplicate")]
    pub deduplicate: bool,
}

// -----------------------------------------------------------------------------
// Configuration

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct ConnectorConfiguration {
    /// Socket address on which expose metrics server
    #[serde(rename = "listening-address")]
    pub listening_address: SocketAddr,
    /// Pulsar configuration
    #[serde(rename = "pulsar")]
    pub pulsar: Pulsar,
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

// -----------------------------------------------------------------------------
// ExporterFileConfig

/// Configuration of `sozu exporter pulsar` (#2004).
///
/// Only the Pulsar half: where Sōzu's events socket lives comes from Sōzu's own
/// configuration, which the `sozu` binary already loads through its global
/// `-c`. So an operator writes the broker once and points the exporter at the
/// same `[pulsar]` section shape the connector uses, rather than learning a
/// second spelling for the same thing.
#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug)]
pub struct ExporterFileConfig {
    /// Pulsar broker, token and destination topic.
    #[serde(rename = "pulsar")]
    pub pulsar: Pulsar,
    /// Optional sentry reporting, as for the connector.
    #[serde(rename = "sentry")]
    pub sentry: Option<SentryContext>,
}

impl TryFrom<PathBuf> for ExporterFileConfig {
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

#[cfg(test)]
mod tests {
    use config::FileFormat;

    use super::*;

    fn parse(section: &str) -> Pulsar {
        Config::builder()
            .add_source(File::from_str(section, FileFormat::Toml))
            .build()
            .expect("a valid TOML section")
            .try_deserialize()
            .expect("a valid [pulsar] section")
    }

    const SECTION_WITHOUT_TLS_KEYS: &str = r#"
        url = "pulsar+ssl://broker.example.com:6651"
        token = "token"
        topic = "persistent://tenant/namespace/topic"

        [retry]
        timeout = 30000
        keep-alive = 600000
        min-backoff-duration = 100
        max-backoff-duration = 600000
        max-retries = 15
    "#;

    #[test]
    fn a_section_without_tls_keys_still_parses_and_verifies_the_broker() {
        let pulsar = parse(SECTION_WITHOUT_TLS_KEYS);

        assert_eq!(pulsar.tls_trust_certs, None);
        assert!(
            !pulsar.tls_allow_insecure_connection,
            "certificate verification must be on unless explicitly disabled"
        );
    }

    #[test]
    fn the_tls_keys_are_read_under_their_kebab_case_names() {
        let pulsar = parse(&format!(
            "tls-trust-certs = \"/etc/sozu-pulsar-connector/ca.pem\"\n\
             tls-allow-insecure-connection = true\n{SECTION_WITHOUT_TLS_KEYS}"
        ));

        assert_eq!(
            pulsar.tls_trust_certs,
            Some(PathBuf::from("/etc/sozu-pulsar-connector/ca.pem"))
        );
        assert!(pulsar.tls_allow_insecure_connection);
    }

    /// The README tells to start from it.
    #[test]
    fn the_example_is_a_file_for_the_connector_and_for_the_exporter() {
        let example = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/example.config.toml"));

        let connector =
            ConnectorConfiguration::try_from(example.to_owned()).expect("a file for the connector");
        let exporter = ExporterFileConfig::try_from(example).expect("a file for the exporter");

        assert_eq!(connector.pulsar, exporter.pulsar);
        assert!(exporter.sentry.is_some(), "it has a [sentry] section");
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
                format!("[pulsar]\ntoken = \"{SECRET}\" oops"),
                "connector.toml",
            ),
            (
                example().replace("max-retries = 15", &format!("max-retries = \"{SECRET}\"")),
                "max-retries",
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
