//! # Certification authority module
//!
//! The internal authority, which every service believes instead of those of the system: a public
//! certificate for `lb-03.example.com` proves nothing here. The identity of a service is a URI in
//! its certificate.

use std::{
    fmt,
    net::IpAddr,
    path::{Path, PathBuf},
    str::FromStr,
};

use data_encoding::HEXLOWER;
use rand::RngExt;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName,
    DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType, SerialNumber,
};
use sha2::{Digest as _, Sha256};
use sozu_connector_contract::biscuit::CLOCK_SKEW;
use time::OffsetDateTime;
use x509_parser::{
    certification_request::X509CertificationRequest, pem::parse_x509_pem, prelude::FromDer,
};

use crate::issuer::{
    files,
    names::{Holder, Name},
    registry::CertificateIssued,
};

/// How long the certificate of a service lasts, in seconds.
pub const LIFETIME: u64 = 30 * 24 * 3600;

/// How long the one of the authority does. Every service has to be given the next one by hand.
const AUTHORITY_LIFETIME: u64 = 10 * 365 * 24 * 3600;

const FILE: &str = "authority.pem";

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    File(#[from] files::Error),
    /// The error can quote the request, which another machine wrote.
    #[error("'{path}' is not a certificate request in PEM: {}", .error.to_string().escape_default())]
    Request { path: PathBuf, error: rcgen::Error },
    /// The library keeps the type of the signature and not the one of the key.
    #[error(
        "'{0}' asks for a certificate of a key that does not go with its signature: \
         use Ed25519, P-256 with SHA-256, P-384 with SHA-384 or RSA"
    )]
    UnusualKey(PathBuf),
    #[error("'{0}' is not the certificate of the authority")]
    NotTheAuthority(PathBuf),
    #[error("the authority ends before this certificate would")]
    AuthorityEnds,
    #[error("failed to sign a certificate, {0}")]
    Sign(rcgen::Error),
}

/// A name or an address at which a service is reached. Its client checks it, then the identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    Dns(String),
    Ip(IpAddr),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("expected a DNS name without a wildcard, or an IP address")]
pub struct NotAnEndpoint;

impl FromStr for Endpoint {
    type Err = NotAnEndpoint;

    fn from_str(text: &str) -> Result<Self, NotAnEndpoint> {
        if let Ok(address) = text.parse() {
            return Ok(Self::Ip(address));
        }
        let text = text.to_ascii_lowercase();
        // The labels of a DNS name have the form of our names.
        let right = text.len() <= 253 && text.split('.').all(|label| Name::from_str(label).is_ok());
        right.then_some(Self::Dns(text)).ok_or(NotAnEndpoint)
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dns(name) => f.write_str(name),
            Self::Ip(address) => address.fmt(f),
        }
    }
}

/// A certificate request, whose signature proves that its author has the key. The issuer takes this
/// key and nothing else: the identity comes from the command.
pub struct Request {
    path: PathBuf,
    params: CertificateSigningRequestParams,
    /// The key as the request writes it.
    key: Vec<u8>,
}

impl Request {
    pub fn read(path: &Path) -> Result<Self, Error> {
        let pem = files::read_input(path)?;
        Self::parse(path, &pem)
    }

    /// The request of a key that the issuer made itself, for the admin.
    pub(super) fn of(path: &Path, key: &KeyPair) -> Result<Self, Error> {
        let request = CertificateParams::default().serialize_request(key);
        let pem = request.and_then(|request| request.pem());
        Self::parse(path, &pem.map_err(Error::Sign)?)
    }

    fn parse(path: &Path, pem: &str) -> Result<Self, Error> {
        let refused = |error| Error::Request {
            path: path.to_owned(),
            error,
        };
        let params = CertificateSigningRequestParams::from_pem(pem).map_err(refused)?;
        let unreadable = || refused(rcgen::Error::CouldNotParseCertificationRequest);
        let (_, block) = parse_x509_pem(pem.as_bytes()).map_err(|_| unreadable())?;
        let (_, request) =
            X509CertificationRequest::from_der(&block.contents).map_err(|_| unreadable())?;
        let key = request.certification_request_info.subject_pki.raw.to_vec();
        Ok(Self {
            path: path.to_owned(),
            params,
            key,
        })
    }

    /// The names that the request asks for and that the certificate will not have, as text that is
    /// safe to show.
    pub fn not_signed(&self, names: &[Endpoint]) -> Vec<String> {
        let asked = self.params.params.subject_alt_names.iter();
        let text = asked.filter_map(|name| {
            let (kind, text) = match name {
                SanType::DnsName(name) => ("DNS", name.as_str().to_owned()),
                SanType::IpAddress(address) => ("IP", address.to_string()),
                SanType::URI(uri) => ("URI", uri.as_str().to_owned()),
                SanType::Rfc822Name(name) => ("email", name.as_str().to_owned()),
                _ => ("other", String::new()),
            };
            let signed = (kind == "DNS" || kind == "IP")
                && (text.parse::<Endpoint>()).is_ok_and(|name| names.contains(&name));
            (!signed).then(|| format!("{kind}:{}", text.escape_default()))
        });
        text.collect()
    }
}

/// A certificate, and what the journal keeps of it.
#[derive(Clone, Debug)]
pub struct Certificate {
    pub pem: String,
    pub issued: CertificateIssued,
}

/// The authority: its certificate, next to the key that `keys` opens.
#[derive(Clone, Debug)]
pub(super) struct Authority {
    pub(super) pem: String,
    /// SHA-256 of the certificate.
    pub(super) fingerprint: String,
    pub(super) expires_at: u64,
}

impl Authority {
    /// Creates the certificate of the authority, and never over another one.
    pub(super) fn create(
        directory: &Path,
        lb_cluster: &Name,
        key: &KeyPair,
        now: u64,
    ) -> Result<Self, Error> {
        let mut params = params(
            &format!("Sozu issuer of {lb_cluster}"),
            now,
            now.saturating_add(AUTHORITY_LIFETIME),
        );
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let certificate = params.self_signed(key).map_err(Error::Sign)?;
        files::write_new(&directory.join(FILE), certificate.pem().as_bytes())?;
        Self::read(directory)
    }

    pub(super) fn read(directory: &Path) -> Result<Self, Error> {
        let path = directory.join(FILE);
        let pem = files::read_private(&path)?.to_string();
        let Some(read) = read_certificate(&pem) else {
            return Err(Error::NotTheAuthority(path));
        };
        Ok(Self {
            fingerprint: read.fingerprint,
            expires_at: read.expires_at,
            pem,
        })
    }

    /// Signs the certificate of a service, for the key of its request.
    pub(super) fn sign(
        &self,
        key: KeyPair,
        request: &Request,
        holder: &Holder,
        lb_cluster: &Name,
        names: &[Endpoint],
        now: u64,
    ) -> Result<Certificate, Error> {
        let expires_at = now.saturating_add(LIFETIME);
        if expires_at > self.expires_at {
            return Err(Error::AuthorityEnds);
        }
        let mut params = params(&holder.identity(lb_cluster), now, expires_at);
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        // An instance and the admin answer as much as they ask. A client only asks.
        if !matches!(holder, Holder::Client(_)) {
            (params.extended_key_usages).push(ExtendedKeyUsagePurpose::ServerAuth);
        }
        params.use_authority_key_identifier_extension = true;
        let uri = holder.uri(lb_cluster).try_into().map_err(Error::Sign)?;
        params.subject_alt_names.push(SanType::URI(uri));
        for name in names {
            params.subject_alt_names.push(match name {
                Endpoint::Dns(name) => {
                    SanType::DnsName(name.to_owned().try_into().map_err(Error::Sign)?)
                }
                Endpoint::Ip(address) => SanType::IpAddress(*address),
            });
        }

        let issuer = Issuer::from_ca_cert_pem(&self.pem, key).map_err(Error::Sign)?;
        let pem = (params.signed_by(&request.params.public_key, &issuer))
            .map_err(Error::Sign)?
            .pem();
        let unusual = || Error::UnusualKey(request.path.to_owned());
        let read = read_certificate(&pem).ok_or_else(unusual)?;
        // The library rebuilds the key from the algorithm of the signature of the request: a key on
        // P-384 that signs with SHA-256 would be written as one on P-256.
        if read.key != request.key {
            return Err(unusual());
        }
        Ok(Certificate {
            pem,
            issued: CertificateIssued {
                serial: read.serial,
                fingerprint: read.fingerprint,
                names: names.iter().map(Endpoint::to_string).collect(),
                expires_at,
            },
        })
    }
}

/// What every certificate has: a name to read, a time and a number that no other has.
fn params(common_name: &str, now: u64, expires_at: u64) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, common_name);
    params.not_before = date(now.saturating_sub(CLOCK_SKEW));
    params.not_after = date(expires_at);
    // By default, the library makes it from the key: a renewed certificate would have the number of
    // the one before.
    let mut serial: [u8; 16] = rand::rng().random();
    serial[0] = serial[0] & 0x7f | 0x40;
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    params
}

/// A date that a certificate can hold. After year 9999, none can.
fn date(seconds: u64) -> OffsetDateTime {
    let seconds = i64::try_from(seconds).unwrap_or(i64::MAX);
    OffsetDateTime::from_unix_timestamp(seconds)
        .unwrap_or(time::PrimitiveDateTime::MAX.assume_utc())
}

struct Read {
    serial: String,
    fingerprint: String,
    expires_at: u64,
    key: Vec<u8>,
}

fn read_certificate(pem: &str) -> Option<Read> {
    let (_, block) = parse_x509_pem(pem.as_bytes()).ok()?;
    let certificate = block.parse_x509().ok()?;
    Some(Read {
        serial: HEXLOWER.encode(certificate.raw_serial()),
        fingerprint: fingerprint(&block.contents),
        expires_at: u64::try_from(certificate.validity().not_after.timestamp()).ok()?,
        key: certificate.public_key().raw.to_vec(),
    })
}

/// SHA-256, as `sozu connector admin issuer show` prints it.
pub(crate) fn fingerprint(bytes: &[u8]) -> String {
    format!("sha256:{}", HEXLOWER.encode(&Sha256::digest(bytes)))
}
