//! # Configuration module
//!
//! This module provides structures and helpers to interact with the configuration

use std::{
    collections::HashSet,
    env::{self, VarError},
    fmt,
    net::SocketAddr,
    num::NonZeroU64,
    path::PathBuf,
};

use config::{Config, ConfigError, File};
use hyper::Uri;
use serde::{Deserialize, Serialize};
use sozu_client::config::WithoutText;

use crate::svc::logging::SentryContext;

/// The longest `propagation-delay`, in seconds. An order waits for it before each check
/// of the ACME server.
const LONGEST_PROPAGATION_DELAY: u64 = 60 * 60;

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
    #[error("invalid value for key `{key}`{}: {reason}", InFile(.file))]
    Invalid {
        file: Option<PathBuf>,
        key: String,
        reason: &'static str,
    },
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
            Self::Invalid { file, key, reason } => f
                .debug_struct("Invalid")
                .field("file", file)
                .field("key", key)
                .field("reason", reason)
                .finish(),
            Self::EnvironmentVariable(name, error) => f
                .debug_tuple("EnvironmentVariable")
                .field(name)
                .field(error)
                .finish(),
        }
    }
}

/// The file of an error, when there is only one that the value can come from.
struct InFile<'a>(&'a Option<PathBuf>);

impl fmt::Display for InFile<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(file) => write!(f, " in {}", file.display()),
            None => Ok(()),
        }
    }
}

// -----------------------------------------------------------------------------
// Sōzu

/// Sōzu-related configuration
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct Sozu {
    /// Path to configuration file
    #[serde(rename = "configuration")]
    pub configuration: PathBuf,
    /// Listener socket address
    #[serde(rename = "listener")]
    pub listener: SocketAddr,
}

// -----------------------------------------------------------------------------
// Acme

/// The ACME server, and the account that the connector has there
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct Acme {
    /// URL of the directory of the ACME server, which gives its other URLs
    #[serde(rename = "directory-url")]
    pub directory_url: String,
    /// Whether the operator accepts the terms of service of the ACME server. The
    /// connector does nothing until then
    #[serde(rename = "accept-terms-of-service")]
    pub accept_terms_of_service: bool,
    /// Where the ACME server can write to the operator, as `mailto:` URLs
    #[serde(rename = "contacts", default)]
    pub contacts: Vec<String>,
    /// The profile of the certificates, when the ACME server has several
    #[serde(rename = "profile")]
    pub profile: Option<String>,
    /// Path to the authorities that sign the certificate of the ACME server itself, in
    /// PEM. Those of the system by default
    #[serde(rename = "ca-file")]
    pub ca_file: Option<PathBuf>,
}

// -----------------------------------------------------------------------------
// Dns

/// How to answer the challenges of the ACME server
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct Dns {
    /// How long the records take to reach every name server of the zone, in seconds
    #[serde(rename = "propagation-delay", default = "default_propagation_delay")]
    pub propagation_delay: u64,
    /// The name server that takes the updates of the zones
    #[serde(rename = "rfc2136")]
    pub rfc2136: Rfc2136,
}

const fn default_propagation_delay() -> u64 {
    30
}

/// A name server that takes dynamic updates (RFC 2136) signed with TSIG (RFC 8945)
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct Rfc2136 {
    /// Host and port of the primary name server, `192.0.2.53:53` for example
    #[serde(rename = "server")]
    pub server: String,
    /// The zones that this server has and that the key can update
    #[serde(rename = "zones")]
    pub zones: Vec<String>,
    /// Name of the TSIG key, as the server knows it
    #[serde(rename = "key-name")]
    pub key_name: String,
    /// Algorithm of the TSIG key
    #[serde(rename = "key-algorithm", default)]
    pub key_algorithm: KeyAlgorithm,
    /// Path to the file that holds the secret of the TSIG key, in base64
    #[serde(rename = "secret-file")]
    pub secret_file: PathBuf,
}

/// The algorithms of a TSIG key. MD5 and SHA-1 are left out on purpose
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy, Default, Debug)]
pub enum KeyAlgorithm {
    #[default]
    #[serde(rename = "hmac-sha256")]
    HmacSha256,
    #[serde(rename = "hmac-sha384")]
    HmacSha384,
    #[serde(rename = "hmac-sha512")]
    HmacSha512,
}

// -----------------------------------------------------------------------------
// Certificate

/// A certificate to obtain and to keep valid
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct CertificateConfiguration {
    /// Name of the certificate, for the log and for its file
    #[serde(rename = "name")]
    pub name: String,
    /// Every domain of the certificate, wildcards included
    #[serde(rename = "domains")]
    pub domains: Vec<String>,
}

// -----------------------------------------------------------------------------
// Configuration

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Debug)]
pub struct ConnectorConfiguration {
    /// Socket address on which expose metrics server
    #[serde(rename = "listening-address")]
    pub listening_address: SocketAddr,
    /// Duration between two checks, which send Sōzu what it lost with a restart or refused,
    /// in milliseconds
    #[serde(rename = "interval")]
    pub interval: NonZeroU64,
    /// Path to the directory where the connector keeps the key of its account and the
    /// certificates
    #[serde(rename = "state-directory")]
    pub state_directory: PathBuf,
    /// Sōzu configuration
    #[serde(rename = "sozu")]
    pub sozu: Sozu,
    /// ACME configuration
    #[serde(rename = "acme")]
    pub acme: Acme,
    /// DNS configuration
    #[serde(rename = "dns")]
    pub dns: Dns,
    /// The certificates to obtain
    #[serde(rename = "certificates")]
    pub certificates: Vec<CertificateConfiguration>,
    /// Sentry configuration
    #[serde(rename = "sentry")]
    pub sentry: Option<SentryContext>,
}

impl TryFrom<PathBuf> for ConnectorConfiguration {
    type Error = Error;

    fn try_from(path: PathBuf) -> Result<Self, Self::Error> {
        Config::builder()
            .add_source(File::from(path.as_path()).required(true))
            .build()
            .map_err(Error::Build)?
            .try_deserialize::<Self>()
            .map_err(|error| {
                // Not every error of `config` names the file.
                Error::Serialize(ConfigError::At {
                    error: Box::new(error),
                    origin: Some(path.display().to_string()),
                    key: None,
                })
            })?
            .checked(Some(path))
    }
}

impl ConnectorConfiguration {
    pub fn try_new() -> Result<Self, Error> {
        let homedir = env::var("HOME").map_err(|err| Error::EnvironmentVariable("HOME", err))?;

        [
            format!("/usr/share/{}/config", env!("CARGO_PKG_NAME")),
            format!("/etc/{}/config", env!("CARGO_PKG_NAME")),
            format!("{homedir}/.config/{}/config", env!("CARGO_PKG_NAME")),
            format!("{homedir}/.local/share/{}/config", env!("CARGO_PKG_NAME")),
            String::from("config"),
        ]
        .into_iter()
        .fold(Config::builder(), |builder, path| {
            builder.add_source(File::from(PathBuf::from(path)).required(false))
        })
        .build()
        .map_err(Error::Build)?
        .try_deserialize::<Self>()
        .map_err(Error::Serialize)?
        .checked(None)
    }

    /// Refuse what the types above let through and the connector could only fail on
    /// later, at the first order or at a renewal.
    fn checked(self, file: Option<PathBuf>) -> Result<Self, Error> {
        match self.first_invalid_value() {
            None => Ok(self),
            Some((key, reason)) => Err(Error::Invalid { file, key, reason }),
        }
    }

    /// The key of the first value that cannot be used, and why. The reason never quotes
    /// the value.
    fn first_invalid_value(&self) -> Option<(String, &'static str)> {
        let invalid = |key: &str, reason| Some((key.to_owned(), reason));

        // RFC 8555 section 6.1.
        let url = self.acme.directory_url.parse::<Uri>();
        if !url.is_ok_and(|url| url.scheme_str() == Some("https") && url.host().is_some()) {
            return invalid("acme.directory-url", "it is not an https:// URL");
        }
        if self.dns.propagation_delay > LONGEST_PROPAGATION_DELAY {
            return invalid("dns.propagation-delay", "it is longer than an hour");
        }

        let rfc2136 = &self.dns.rfc2136;
        let port = rfc2136.server.rsplit_once(':').map(|(_, port)| port);
        if !port.is_some_and(|port| port.parse::<u16>().is_ok()) {
            return invalid(
                "dns.rfc2136.server",
                "it is not a host and a port, such as 192.0.2.53:53",
            );
        }
        if rfc2136.zones.is_empty() {
            return invalid("dns.rfc2136.zones", "there is no zone");
        }
        for (index, zone) in rfc2136.zones.iter().enumerate() {
            if !is_name(zone) {
                let key = format!("dns.rfc2136.zones[{index}]");
                return Some((key, "it is not the name of a zone, in lower case"));
            }
        }

        if self.certificates.is_empty() {
            return invalid("certificates", "there is no certificate");
        }
        let mut names = HashSet::new();
        for (index, certificate) in self.certificates.iter().enumerate() {
            if !is_file_name(&certificate.name) {
                return Some((
                    format!("certificates[{index}].name"),
                    "it has another character than a letter, a digit, `-`, `_` and `.`, \
                     or starts with `.`",
                ));
            }
            // Two files whose names differ by their case are one on some systems.
            if !names.insert(certificate.name.to_ascii_lowercase()) {
                return Some((
                    format!("certificates[{index}].name"),
                    "another certificate has this name",
                ));
            }
            if certificate.domains.is_empty() {
                return Some((
                    format!("certificates[{index}].domains"),
                    "there is no domain",
                ));
            }
            for (position, domain) in certificate.domains.iter().enumerate() {
                if let Some(reason) = self.refusal(domain) {
                    let key = format!("certificates[{index}].domains[{position}]");
                    return Some((key, reason));
                }
            }
        }
        None
    }

    /// Why a certificate for this domain cannot be ordered, if so.
    fn refusal(&self, domain: &str) -> Option<&'static str> {
        let name = domain.strip_prefix("*.").unwrap_or(domain);
        if !is_name(name) || !name.contains('.') {
            return Some(
                "it is not a domain in lower case, such as example.com or *.example.com \
                 (an internationalized one starts with xn--)",
            );
        }
        let is_in_a_zone = self
            .dns
            .rfc2136
            .zones
            .iter()
            .any(|zone| is_in_zone(name, zone));
        (!is_in_a_zone).then_some("it is in none of the zones of `dns.rfc2136.zones`")
    }
}

/// Whether `name` is `zone` or under it.
fn is_in_zone(name: &str, zone: &str) -> bool {
    name.strip_suffix(zone)
        .is_some_and(|above| above.is_empty() || above.ends_with('.'))
}

/// Whether this is a name of the DNS with the characters of a host, in lower case and
/// without a final dot.
fn is_name(text: &str) -> bool {
    text.len() <= 253
        && text.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
}

/// Whether this can be the name of a file of the state directory, and of no other.
fn is_file_name(text: &str) -> bool {
    (1..=128).contains(&text.len())
        && !text.starts_with('.')
        && text
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> String {
        let example = concat!(env!("CARGO_MANIFEST_DIR"), "/example.config.toml");
        std::fs::read_to_string(example).expect("the example")
    }

    /// Read `content` as the file of the connector.
    fn read(content: &str) -> Result<ConnectorConfiguration, Error> {
        let directory = tempfile::tempdir().expect("a directory");
        let file = directory.path().join("connector.toml");
        std::fs::write(&file, content).expect("to write the file");
        ConnectorConfiguration::try_from(file)
    }

    /// The README tells to start from it.
    #[test]
    fn the_example_is_a_valid_file() {
        let config = read(&example()).expect("a file for the connector");

        assert!(config.sentry.is_some(), "it has a [sentry] section");
        assert!(
            !config.acme.accept_terms_of_service,
            "the operator accepts the terms, not the example"
        );
        assert!(
            config.acme.directory_url.contains("staging"),
            "an operator who tries it does not use up the limits of production"
        );
        assert_eq!(config.dns.rfc2136.key_algorithm, KeyAlgorithm::HmacSha256);
    }

    #[test]
    fn what_can_be_left_out_has_a_default() {
        let mut example = example();
        for line in [
            "propagation-delay = 30\n",
            "key-algorithm = \"hmac-sha256\"\n",
            "contacts = [\"mailto:admin@example.com\"]\n",
        ] {
            assert!(example.contains(line), "{line}");
            example = example.replace(line, "");
        }

        let config = read(&example).expect("a file for the connector");

        assert_eq!(config.dns.propagation_delay, 30);
        assert_eq!(config.dns.rfc2136.key_algorithm, KeyAlgorithm::HmacSha256);
        assert!(config.acme.contacts.is_empty());
        assert_eq!((config.acme.profile, config.acme.ca_file), (None, None));
    }

    /// The error of a value that has the right type names the file and the key too, and
    /// does not quote the value.
    #[test]
    fn a_value_that_cannot_be_used_is_refused_with_its_key() {
        for (line, instead, key) in [
            (
                "directory-url = \"https://acme-staging-v02.api.letsencrypt.org/directory\"",
                "directory-url = \"http://FAKE.example/directory\"",
                "`acme.directory-url`",
            ),
            (
                "propagation-delay = 30",
                "propagation-delay = 3601",
                "`dns.propagation-delay`",
            ),
            (
                "server = \"192.0.2.53:53\"",
                "server = \"FAKE\"",
                "`dns.rfc2136.server`",
            ),
            (
                "zones = [\"example.com\"]",
                "zones = []",
                "`dns.rfc2136.zones`",
            ),
            (
                "zones = [\"example.com\"]",
                "zones = [\"example.com\", \"FAKE\"]",
                "`dns.rfc2136.zones[1]`",
            ),
            (
                "name = \"example\"",
                "name = \"../FAKE\"",
                "`certificates[0].name`",
            ),
            (
                "domains = [\"example.com\", \"*.example.com\"]",
                "domains = []",
                "`certificates[0].domains`",
            ),
            (
                "domains = [\"example.com\", \"*.example.com\"]",
                "domains = [\"example.com\", \"FAKE.example.com\"]",
                "`certificates[0].domains[1]`",
            ),
            (
                "domains = [\"example.com\", \"*.example.com\"]",
                "domains = [\"fake.example.org\"]",
                "`certificates[0].domains[0]`",
            ),
        ] {
            assert!(example().contains(line), "{line}");

            let error = read(&example().replace(line, instead)).expect_err(instead);

            for shown in [error.to_string(), format!("{error:?}")] {
                assert!(shown.contains(key.trim_matches('`')), "got {shown}");
                assert!(shown.contains("connector.toml"), "got {shown}");
                assert!(!shown.to_lowercase().contains("fake"), "got {shown}");
            }
        }

        let twice = format!(
            "{}\n[[certificates]]\nname = \"Example\"\ndomains = [\"www.example.com\"]\n",
            example()
        );
        let error = read(&twice).expect_err("the same name twice").to_string();
        assert!(error.contains("`certificates[1].name`"), "got {error}");
    }

    /// `badexample.com` ends with the letters of the zone `example.com`.
    #[test]
    fn a_name_is_in_a_zone_by_its_labels() {
        assert!(is_in_zone("example.com", "example.com"));
        assert!(is_in_zone("a.b.example.com", "example.com"));
        assert!(!is_in_zone("badexample.com", "example.com"));
        assert!(!is_in_zone("com", "example.com"));
    }

    #[test]
    fn a_name_has_the_characters_of_a_host() {
        for name in ["example.com", "xn--bcher-kva.example", "a-1.b", "com"] {
            assert!(is_name(name), "{name}");
        }
        for name in [
            "",
            ".",
            "example.com.",
            "a..b",
            "-a.b",
            "a-.b",
            "Example.com",
            "bücher.example",
            "*.example.com",
            "a b",
            "_acme-challenge.example.com",
        ] {
            assert!(!is_name(name), "{name}");
        }
        assert!(!is_name(&format!("{}.b", "a".repeat(64))));
        assert!(!is_name(&["a"; 128].join(".")));
    }

    /// The timer of the connector would never wait.
    #[test]
    fn an_interval_of_zero_is_refused() {
        let error = read(&example().replace("interval = 30_000", "interval = 0"))
            .expect_err("an interval of zero");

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
        for (content, places) in [
            (
                format!("[sentry]\ndsn = \"{SECRET}\" oops"),
                &["connector.toml", "line 2"][..],
            ),
            (
                example().replace("interval = 30_000", &format!("interval = \"{SECRET}\"")),
                &["connector.toml", "`interval`"],
            ),
            (
                example().replace("\"hmac-sha256\"", &format!("\"{SECRET}\"")),
                &["connector.toml"],
            ),
            (
                example().replace("secret-file", "secret"),
                &["connector.toml", "secret-file"],
            ),
        ] {
            let error = read(&content).expect_err("a bad file");

            for shown in [error.to_string(), format!("{error:?}")] {
                assert!(!shown.contains(SECRET), "got {shown}");
                for place in places {
                    assert!(shown.contains(place), "{place} is not in {shown}");
                }
            }
        }
    }
}
