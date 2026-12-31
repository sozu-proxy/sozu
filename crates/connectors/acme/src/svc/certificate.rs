//! # Certificate module
//!
//! This module provides the certificate that the connector obtains, keeps on disk and
//! gives to Sōzu

use std::{
    collections::HashSet,
    time::{Duration, SystemTime},
};

use rcgen::{KeyPair, PublicKeyData};
use sozu_command_lib::{
    certificate::{
        CertificateError, Fingerprint, calculate_fingerprint_from_der, get_cn_and_san_attributes,
        parse_pem, parse_x509, split_certificate_chain,
    },
    proto::command::CertificateAndKey,
};

use crate::svc::schedule::Validity;

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("there is no certificate")]
    NoCertificate,
    /// What `rcgen` has against it is left out: this is about a private key.
    #[error("there is no private key that can be read")]
    NoKey,
    #[error("failed to parse the certificate, {0}")]
    Parse(CertificateError),
    #[error("the private key is not the one of the certificate")]
    OtherKey,
}

// -----------------------------------------------------------------------------
// Certificate

/// A certificate, its chain and its private key.
///
/// Its `Debug` does not show the key: the one of [`CertificateAndKey`] does not.
#[derive(PartialEq, Clone, Debug)]
pub struct Certificate {
    /// What Sōzu receives
    pub material: CertificateAndKey,
    /// What Sōzu knows the certificate by
    pub fingerprint: Fingerprint,
    pub validity: Validity,
}

impl Certificate {
    /// Read a certificate from its private key and its chain, in PEM and in one text:
    /// what [`Self::bundle`] gives.
    pub fn parse(bundle: &str) -> Result<Self, Error> {
        // It leaves out every private key, and what is beside the certificates.
        let mut chain = split_certificate_chain(bundle.to_owned()).into_iter();
        let certificate = chain.next().ok_or(Error::NoCertificate)?;
        let key = private_key(bundle).ok_or(Error::NoKey)?;

        let chain: Vec<_> = chain.collect();
        for link in &chain {
            let pem = parse_pem(link.as_bytes()).map_err(Error::Parse)?;
            parse_x509(&pem.contents).map_err(Error::Parse)?;
        }

        let pem = parse_pem(certificate.as_bytes()).map_err(Error::Parse)?;
        let x509 = parse_x509(&pem.contents).map_err(Error::Parse)?;
        let pair = KeyPair::from_pem(key).map_err(|_| Error::NoKey)?;
        if x509.public_key().raw != pair.subject_public_key_info() {
            return Err(Error::OtherKey);
        }

        let validity = x509.validity();
        Ok(Self {
            fingerprint: Fingerprint(calculate_fingerprint_from_der(&pem.contents)),
            validity: Validity {
                not_before: time(validity.not_before.timestamp()),
                not_after: time(validity.not_after.timestamp()),
            },
            material: CertificateAndKey {
                certificate,
                certificate_chain: chain,
                key: format!("{key}\n"),
                // The ones of the listener apply.
                versions: vec![],
                names: get_cn_and_san_attributes(&x509),
            },
        })
    }

    /// The private key and the chain, in PEM and in one text. One file holds both, so
    /// that a certificate is never beside the key of another one.
    pub fn bundle(key: &str, chain: &str) -> String {
        format!("{}\n{}\n", key.trim(), chain.trim())
    }

    /// Whether the certificate is valid for each of these domains.
    pub fn covers(&self, domains: &[String]) -> bool {
        let names: HashSet<_> = self
            .material
            .names
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect();
        domains.iter().all(|domain| names.contains(domain))
    }
}

/// The block of the private key, from its first line to its last one.
fn private_key(bundle: &str) -> Option<&str> {
    const END: &str = "-----END PRIVATE KEY-----";
    let start = bundle.find("-----BEGIN PRIVATE KEY-----")?;
    let end = start + bundle[start..].find(END)? + END.len();
    Some(&bundle[start..end])
}

/// The time of an X.509 date, which is a number of seconds.
fn time(timestamp: i64) -> SystemTime {
    let distance = Duration::from_secs(timestamp.unsigned_abs());
    if timestamp < 0 {
        SystemTime::UNIX_EPOCH - distance
    } else {
        SystemTime::UNIX_EPOCH + distance
    }
}

// -----------------------------------------------------------------------------
// Tests

#[cfg(test)]
pub(crate) mod tests {
    use rcgen::CertificateParams;
    use time::OffsetDateTime;

    use super::*;

    pub(crate) const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    /// A certificate for these domains with its key, valid between two times.
    pub(crate) fn bundle(domains: &[&str], from: SystemTime, to: SystemTime) -> String {
        let domains: Vec<_> = domains.iter().map(|name| name.to_string()).collect();
        let mut params = CertificateParams::new(domains).expect("names");
        params.not_before = OffsetDateTime::from(from);
        params.not_after = OffsetDateTime::from(to);
        let key = KeyPair::generate().expect("a key");
        let certificate = params.self_signed(&key).expect("a certificate");
        Certificate::bundle(&key.serialize_pem(), &certificate.pem())
    }

    #[test]
    fn a_bundle_gives_back_the_certificate_its_chain_and_its_key() {
        let start = SystemTime::UNIX_EPOCH + 20_000 * DAY;
        let first = bundle(&["example.com", "*.example.com"], start, start + 90 * DAY);
        let other = bundle(&["authority.example"], start, start + 90 * DAY);
        let authority = &other[other.find("-----BEGIN CERTIFICATE").expect("one")..];

        let certificate =
            Certificate::parse(&format!("{first}{authority}")).expect("a certificate");

        assert_eq!(
            certificate.validity,
            Validity {
                not_before: start,
                not_after: start + 90 * DAY
            }
        );
        let CertificateAndKey {
            certificate: leaf,
            certificate_chain: chain,
            key,
            versions,
            names,
        } = &certificate.material;
        assert_eq!(first, format!("{key}{leaf}\n"));
        assert_eq!(chain.as_slice(), [authority.trim()]);
        assert_eq!(
            names.iter().map(String::as_str).collect::<HashSet<_>>(),
            HashSet::from(["example.com", "*.example.com"])
        );
        assert!(versions.is_empty());

        let shown = format!("{certificate:?}");
        assert!(!shown.contains("PRIVATE KEY"), "got {shown}");
    }

    #[test]
    fn a_certificate_covers_its_domains_and_no_other() {
        let start = SystemTime::UNIX_EPOCH + 20_000 * DAY;
        let certificate = Certificate::parse(&bundle(
            &["example.com", "*.example.com"],
            start,
            start + DAY,
        ))
        .expect("a certificate");
        let covers = |domains: &[&str]| {
            let domains: Vec<_> = domains.iter().map(|name| name.to_string()).collect();
            certificate.covers(&domains)
        };

        assert!(covers(&["*.example.com", "example.com"]));
        assert!(covers(&["example.com"]), "one that was removed since");
        assert!(!covers(&["example.com", "example.org"]));
        assert!(!covers(&["www.example.com"]), "it was asked for by name");
    }

    /// The ACME server writes the chain, and clients receive it.
    #[test]
    fn what_is_not_a_certificate_does_not_stay_in_the_chain() {
        let start = SystemTime::UNIX_EPOCH + 20_000 * DAY;
        let first = bundle(&["example.com"], start, start + DAY);
        let (key, certificate) =
            first.split_at(first.find("-----BEGIN CERTIFICATE").expect("a certificate"));
        let parse = |chain: &str| Certificate::parse(&Certificate::bundle(key, chain));
        let link = |content: &str| {
            format!("-----BEGIN CERTIFICATE-----\n{content}\n-----END CERTIFICATE-----\n")
        };

        for chain in [
            format!("PRIVATE KEY\n{certificate}"),
            format!("{certificate}PRIVATE KEY\n"),
            format!("{certificate}{key}"),
            format!("{certificate}{}", link("PRIVATE KEY")),
        ] {
            let found = parse(&chain).expect("a certificate").material;
            assert_eq!(found.certificate, certificate.trim(), "{chain}");
            assert!(found.certificate_chain.is_empty(), "{chain}");
        }
        for chain in [
            format!("{certificate}{}", link("AAAA")),
            format!("{certificate}{}", link("é")),
            format!("{certificate}{}", link("")),
            format!("{}{certificate}", link("AAAA")),
        ] {
            let outcome = parse(&chain);
            assert!(matches!(outcome, Err(Error::Parse(_))), "{outcome:?}");
        }
    }

    #[test]
    fn half_a_bundle_is_refused() {
        let start = SystemTime::UNIX_EPOCH + 20_000 * DAY;
        let first = bundle(&["example.com"], start, start + DAY);
        let second = bundle(&["example.com"], start, start + DAY);
        let split = |bundle: &str| {
            let (key, certificate) = bundle.split_at(
                bundle
                    .find("-----BEGIN CERTIFICATE")
                    .expect("a certificate"),
            );
            (key.to_owned(), certificate.to_owned())
        };
        let ((key, certificate), (other_key, _)) = (split(&first), split(&second));

        assert!(matches!(Certificate::parse(""), Err(Error::NoCertificate)));
        assert!(matches!(
            Certificate::parse(&key),
            Err(Error::NoCertificate)
        ));
        assert!(matches!(
            Certificate::parse(&certificate),
            Err(Error::NoKey)
        ));
        assert!(matches!(
            Certificate::parse(&format!("{other_key}{certificate}")),
            Err(Error::OtherKey)
        ));
    }
}
