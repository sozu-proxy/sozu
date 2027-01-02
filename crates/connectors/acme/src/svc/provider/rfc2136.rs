//! # RFC 2136 module
//!
//! This module changes a DNS zone with dynamic updates (RFC 2136) signed with a TSIG key
//! (RFC 8945), which BIND, Knot DNS and PowerDNS take

use std::{
    io,
    path::PathBuf,
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use base64::{Engine, prelude::BASE64_STANDARD};
use hickory_proto::{
    op::{Message, ResponseCode, update_message},
    rr::{
        Name, RData, Record, RecordSet, TSigner,
        rdata::{
            TXT,
            tsig::{TsigAlgorithm, TsigError},
        },
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tracing::debug;

use crate::svc::{
    config::{self, KeyAlgorithm},
    provider::{self, Provider, TxtRecord},
    store::{self, OTHERS},
};

/// How long an update can take, from the connection to its answer.
const DEADLINE: Duration = Duration::from_secs(10);
/// How long a resolver can keep a record of a challenge, in seconds.
const TTL: u32 = 60;
/// How far the clock of the server can be from this one, in seconds: the value that
/// RFC 8945 section 10 recommends.
const FUDGE: u16 = 300;

// -----------------------------------------------------------------------------
// Error

/// No variant holds the secret, nor what a decoder has against it.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to read the secret of the TSIG key, {0}")]
    ReadSecret(store::Error),
    #[error("there is no secret of the TSIG key at '{0}'")]
    NoSecret(PathBuf),
    #[error("'{0}' does not hold the secret of a TSIG key in base64")]
    InvalidSecret(PathBuf),
    #[error("invalid value for key `dns.rfc2136.{0}`: it is not a name of the DNS")]
    InvalidName(&'static str),
    #[error("no zone of `dns.rfc2136.zones` holds '{0}'")]
    NoZone(String),
    #[error("failed to build the update of '{0}', {1}")]
    Build(String, String),
    #[error("failed to reach the DNS server '{0}', {1}")]
    Io(String, io::Error),
    #[error("the DNS server '{0}' did not answer within {1:?}")]
    TooLong(String, Duration),
    #[error("the DNS server '{0}' refused to update '{1}', {2}{3}")]
    Refused(String, String, ResponseCode, Hint),
    /// An answer that anyone could have written says nothing of the update.
    #[error("the answer of the DNS server '{0}' does not have a valid signature, {1}")]
    Unsigned(String, String),
}

/// What the TSIG error of an answer means for the operator.
#[derive(Debug)]
pub struct Hint(Option<TsigError>);

impl std::fmt::Display for Hint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            None => Ok(()),
            Some(TsigError::BadKey) => {
                f.write_str(" (BADKEY: it does not know the TSIG key by this name and algorithm)")
            }
            Some(TsigError::BadSig) => {
                f.write_str(" (BADSIG: the secret of the TSIG key is not the one it has)")
            }
            Some(TsigError::BadTime) => {
                f.write_str(" (BADTIME: its clock and the one of this machine differ)")
            }
            Some(other) => write!(f, " (TSIG error {})", u16::from(other)),
        }
    }
}

// -----------------------------------------------------------------------------
// Rfc2136

/// A name server that takes updates, and the key that signs them.
///
/// It has no `Debug`, because [`TSigner`] has none: the secret cannot be printed.
pub struct Rfc2136 {
    server: String,
    zones: Vec<Name>,
    signer: TSigner,
}

impl Rfc2136 {
    /// Read the secret of the key. Nothing is sent to the server before a challenge.
    pub fn try_new(config: &config::Rfc2136) -> Result<Self, Error> {
        let path = &config.secret_file;
        let secret = store::read_private(path, OTHERS)
            .map_err(Error::ReadSecret)?
            .ok_or_else(|| Error::NoSecret(path.to_owned()))?;
        let secret = BASE64_STANDARD
            .decode(secret.trim_ascii())
            .ok()
            .filter(|secret| !secret.is_empty())
            .ok_or_else(|| Error::InvalidSecret(path.to_owned()))?;

        let algorithm = match config.key_algorithm {
            KeyAlgorithm::HmacSha256 => TsigAlgorithm::HmacSha256,
            KeyAlgorithm::HmacSha384 => TsigAlgorithm::HmacSha384,
            KeyAlgorithm::HmacSha512 => TsigAlgorithm::HmacSha512,
        };
        let key_name = name(&config.key_name).ok_or(Error::InvalidName("key-name"))?;

        Ok(Self {
            server: config.server.to_owned(),
            zones: config
                .zones
                .iter()
                .map(|zone| name(zone).ok_or(Error::InvalidName("zones")))
                .collect::<Result<_, _>>()?,
            // It only fails on an algorithm that hickory does not have.
            signer: TSigner::new(secret, algorithm, key_name, FUDGE)
                .map_err(|_| Error::InvalidName("key-algorithm"))?,
        })
    }

    /// The zone of a record: the longest one, as the server chooses.
    fn zone_of(&self, record: &Name) -> Option<&Name> {
        self.zones
            .iter()
            .filter(|zone| zone.zone_of(record))
            .max_by_key(|zone| zone.num_labels())
    }

    /// Send the update that `build` makes of a record and of its zone, and wait for the
    /// server to say that it did it.
    async fn update(
        &self,
        record: &TxtRecord,
        build: impl FnOnce(RecordSet, Name) -> Message,
    ) -> Result<(), Error> {
        let no_zone = || Error::NoZone(record.name.to_owned());
        let owner = name(&record.name).ok_or_else(no_zone)?;
        let zone = self.zone_of(&owner).ok_or_else(no_zone)?.to_owned();
        let failed = |err: &dyn ToString| Error::Build(record.name.to_owned(), err.to_string());

        let txt =
            TXT::try_new(std::iter::once(record.value.as_bytes())).map_err(|err| failed(&err))?;
        let mut message = build(Record::from_rdata(owner, TTL, RData::TXT(txt)).into(), zone);
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|err| failed(&err))?
            .as_secs();
        let mut verifier = message
            .finalize(&self.signer, now)
            .map_err(|err| failed(&err))?
            .ok_or_else(|| failed(&"it is not signed"))?;
        let query = message.to_vec().map_err(|err| failed(&err))?;

        let answer = timeout(DEADLINE, exchange(&self.server, &query))
            .await
            .map_err(|_| Error::TooLong(self.server.to_owned(), DEADLINE))?
            .map_err(|err| Error::Io(self.server.to_owned(), err))?;

        let unsigned = |err: String| Error::Unsigned(self.server.to_owned(), err);
        let message = Message::from_vec(&answer).map_err(|err| unsigned(err.to_string()))?;
        // Before the signature: a server that refuses the key does not sign (RFC 8945
        // section 5.3.2).
        let code = message.metadata.response_code;
        if code != ResponseCode::NoError {
            return Err(Error::Refused(
                self.server.to_owned(),
                record.name.to_owned(),
                code,
                Hint(message.signature().and_then(|tsig| tsig.data.error)),
            ));
        }
        verifier
            .verify(&answer)
            .map_err(|err| unsigned(err.to_string()))?;
        Ok(())
    }
}

#[async_trait]
impl Provider for Rfc2136 {
    async fn present(&self, record: &TxtRecord) -> Result<(), provider::Error> {
        // RFC 2136 section 2.5.1: the records that have the same name stay.
        self.update(record, |record, zone| {
            update_message::append(record, zone, false, false)
        })
        .await?;
        debug!(name = record.name, "Added the record of a challenge");
        Ok(())
    }

    async fn remove(&self, record: &TxtRecord) -> Result<(), provider::Error> {
        // RFC 2136 section 2.5.4: this value only, and nothing when it is not there.
        self.update(record, |record, zone| {
            update_message::delete_by_rdata(record, zone, false)
        })
        .await?;
        debug!(name = record.name, "Removed the record of a challenge");
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// Helpers

/// An absolute name, from its text with or without a final dot.
fn name(text: &str) -> Option<Name> {
    let mut name = Name::from_ascii(text).ok()?;
    name.set_fqdn(true);
    (!name.is_root()).then_some(name)
}

/// Send a message over TCP, where nothing is truncated, and read the answer (RFC 1035
/// section 4.2.2).
async fn exchange(server: &str, query: &[u8]) -> io::Result<Vec<u8>> {
    let length = u16::try_from(query.len()).map_err(io::Error::other)?;
    let mut stream = TcpStream::connect(server).await?;
    // In one write: some servers read the length and the message together.
    let mut framed = length.to_be_bytes().to_vec();
    framed.extend_from_slice(query);
    stream.write_all(&framed).await?;

    let mut answer = vec![0; stream.read_u16().await?.into()];
    stream.read_exact(&mut answer).await?;
    Ok(answer)
}

// -----------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    const SECRET: &str = "RkFLRS1TM0NSRVQtb2YtdGhlLVRTSUcta2V5IQ==";

    fn provider(secret: &str, mode: u32, zones: &[&str]) -> Result<Rfc2136, Error> {
        let directory = tempfile::tempdir().expect("a directory");
        let secret_file = directory.path().join("tsig.secret");
        fs::write(&secret_file, secret).expect("to write");
        fs::set_permissions(&secret_file, fs::Permissions::from_mode(mode)).expect("the rights");
        Rfc2136::try_new(&config::Rfc2136 {
            server: "127.0.0.1:53".to_owned(),
            zones: zones.iter().map(|zone| zone.to_string()).collect(),
            key_name: "sozu-acme".to_owned(),
            key_algorithm: KeyAlgorithm::HmacSha256,
            secret_file,
        })
    }

    #[test]
    fn a_record_goes_to_the_longest_zone_that_holds_it() {
        let provider = provider(SECRET, 0o600, &["example.com", "sub.example.com", "b.org"])
            .expect("a provider");
        let zone = |record: &str| {
            let record = name(record).expect("a name");
            provider.zone_of(&record).map(Name::to_ascii)
        };

        assert_eq!(
            zone("_acme-challenge.example.com").as_deref(),
            Some("example.com.")
        );
        assert_eq!(
            zone("_acme-challenge.www.sub.example.com").as_deref(),
            Some("sub.example.com.")
        );
        assert_eq!(zone("_acme-challenge.badexample.com"), None);
    }

    /// A group can read it, as it can what systemd and Kubernetes give to a service.
    #[test]
    fn a_secret_that_every_account_can_read_is_refused() {
        for mode in [0o600, 0o440] {
            assert!(provider(&format!("{SECRET}\n"), mode, &["b.org"]).is_ok());
        }
        for mode in [0o644, 0o602] {
            let refusal = provider(SECRET, mode, &["b.org"]).err().expect("a refusal");
            assert!(
                matches!(&refusal, Error::ReadSecret(store::Error::TooOpen { .. })),
                "got {refusal:?}"
            );
        }
    }

    #[test]
    fn the_error_of_a_secret_does_not_hold_it() {
        for secret in [
            String::new(),
            format!("{SECRET}!"),
            format!("secret \"{SECRET}\";"),
        ] {
            let error = provider(&secret, 0o600, &["b.org"])
                .err()
                .expect("a bad secret");
            for shown in [error.to_string(), format!("{error:?}")] {
                assert!(!shown.contains(&SECRET[..8]), "got {shown}");
                assert!(shown.contains("tsig.secret"), "got {shown}");
            }
        }
    }
}
