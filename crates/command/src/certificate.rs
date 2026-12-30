use std::{fmt, str::FromStr};

use base64::{Engine, prelude::BASE64_STANDARD as BASE64};
use hex::{FromHex, FromHexError};
use serde::de::{self, Visitor};
use sha2::{Digest, Sha256};
use x509_parser::{
    certificate::X509Certificate,
    extensions::{GeneralName, ParsedExtension},
    oid_registry::{OID_X509_COMMON_NAME, OID_X509_EXT_SUBJECT_ALT_NAME},
    parse_x509_certificate, parse_x509_crl,
    pem::{Pem, parse_x509_pem},
};

use crate::{
    config::{Config, ConfigError},
    logging::eprint_line,
    proto::command::{CertificateAndKey, HttpsListenerConfig, TlsVersion},
};

/// Byte length of a SHA-256 digest. Every fingerprint Sōzu *computes*
/// (as opposed to one it *parses* from operator hex, which may be any
/// length) is a SHA-256 hash and therefore exactly this many bytes.
///
/// Intentionally NOT `#[cfg(debug_assertions)]`-gated: `debug_assert!`
/// compiles its arguments in every profile (it gates execution, not
/// compilation), so a cfg-gated const referenced inside one would fail
/// the release build with E0425. Ungated, it is dead code in release and
/// dropped by the optimizer.
#[allow(dead_code)]
const SHA256_FINGERPRINT_LEN: usize = 32;

// -----------------------------------------------------------------------------
// CertificateError

#[derive(thiserror::Error, Debug)]
pub enum CertificateError {
    #[error("Could not parse PEM certificate from bytes: {0}")]
    ParsePEMCertificate(String),
    #[error("Could not parse X509 certificate from bytes: {0}")]
    ParseX509Certificate(String),
    #[error("failed to parse tls version '{0}'")]
    InvalidTlsVersion(String),
    #[error("failed to parse fingerprint, {0}")]
    InvalidFingerprint(FromHexError),
    // `ConfigError` is boxed to keep `CertificateError` small: this enum is
    // embedded by value in `sozu-lib`'s `ListenerError`/`ProxyError`, and an
    // unboxed `ConfigError` (which grows with every new config-validation
    // variant) pushed those past clippy's `result_large_err` 128-byte
    // threshold at 42 call sites. Same pattern as
    // `ProxyError::WrongInputFrontend { front: Box<RequestHttpFrontend> }`.
    #[error("could not load file on path {path}: {error}")]
    LoadFile {
        path: String,
        error: Box<ConfigError>,
    },
    #[error("Failed at decoding the hex encoded certificate: {0}")]
    DecodeError(FromHexError),
}

// -----------------------------------------------------------------------------
// parse

/// A line that begins or ends a PEM block. It may come right after another one, when the
/// files put together did not end with a line break.
struct PemMarker<'a> {
    is_begin: bool,
    label: &'a [u8],
    start: usize,
    end: usize,
}

const PEM_DASHES: &[u8] = b"-----";

/// In one pass: the text comes from a client, and may be long.
fn pem_markers(text: &[u8]) -> Vec<PemMarker<'_>> {
    let mut markers = Vec::new();
    let mut from = 0;
    while let Some(found) = find(&text[from..], PEM_DASHES) {
        let start = from + found;
        from = start + PEM_DASHES.len();
        let after = &text[from..];
        let (is_begin, after) = if let Some(after) = after.strip_prefix(b"BEGIN ") {
            (true, after)
        } else if let Some(after) = after.strip_prefix(b"END ") {
            (false, after)
        } else {
            // The marker may begin one dash further, in a longer line of dashes.
            from = start + 1;
            continue;
        };
        let length = (0..after.len())
            .find(|&at| matches!(after[at], b'\r' | b'\n') || after[at..].starts_with(PEM_DASHES))
            .unwrap_or(after.len());
        let label = &after[..length];
        from = text.len() - after.len() + length;
        // The search goes on from the end of the label: when a line is cut, its last dashes
        // may also be the first ones of the next marker.
        let end = if after[length..].starts_with(PEM_DASHES) {
            from + PEM_DASHES.len()
        } else {
            from
        };
        // A comment may name the line that begins a certificate. Any other block counts
        // wherever it is, to be left out.
        if is_certificate(label) && !begins_or_follows_a_block(&text[..start]) {
            continue;
        }
        markers.push(PemMarker {
            is_begin,
            label,
            start,
            end,
        });
    }
    markers
}

fn names_a_private_key(text: &str) -> bool {
    text.contains("PRIVATE KEY")
}

/// Whether a marker can come after `before`: at the start of a line, or right after a block
/// that did not end with a line break, or that is cut. A byte order mark does not count.
fn begins_or_follows_a_block(before: &[u8]) -> bool {
    let before = before.strip_suffix("\u{feff}".as_bytes()).unwrap_or(before);
    before
        .last()
        .is_none_or(|last| last.is_ascii_alphanumeric() || b"\r\n+/=-".contains(last))
}

fn find(text: &[u8], wanted: &[u8]) -> Option<usize> {
    text.windows(wanted.len())
        .position(|window| window == wanted)
}

/// Whether a block with this label can hold the certificate of a server. The last two
/// are what OpenSSL also reads as a certificate.
fn is_certificate(label: &[u8]) -> bool {
    matches!(
        label,
        b"CERTIFICATE" | b"X509 CERTIFICATE" | b"TRUSTED CERTIFICATE"
    )
}

/// Whether a block with this label belongs in a chain.
fn is_chain_link(label: &[u8]) -> bool {
    label == b"CERTIFICATE"
}

/// How many PEM blocks were left out of a certificate and of its chain, where only
/// certificates belong. It tells what they were, and never what they held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IgnoredBlocks {
    /// In the chain, which is sent to the clients
    pub private_keys: usize,
    /// In the chain too
    pub others: usize,
    /// In the certificate itself, whatever they are
    pub in_certificate: usize,
}

impl IgnoredBlocks {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn count(&mut self, label: &[u8]) {
        if label.ends_with(b"PRIVATE KEY") {
            self.private_keys += 1;
        } else {
            self.others += 1;
        }
    }

    fn add(&mut self, other: Self) {
        self.private_keys += other.private_keys;
        self.others += other.others;
    }
}

impl fmt::Display for IgnoredBlocks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.in_certificate > 0 {
            write!(
                f,
                "left {} PEM block(s) that are not certificates out of the certificate",
                self.in_certificate
            )?;
        }
        if self.private_keys + self.others == 0 {
            return Ok(());
        }
        if self.in_certificate > 0 {
            f.write_str(". ")?;
        }
        write!(
            f,
            "ignored {} private key(s) and {} other PEM block(s) in a chain: only certificates \
             belong there",
            self.private_keys, self.others
        )?;
        if self.private_keys > 0 {
            write!(
                f,
                ". Sōzu 0.14.0 to 2.3.8 can send such a key to the clients: if one of them \
                 used this chain, replace the key and revoke its certificate"
            )?;
        }
        Ok(())
    }
}

/// `text` without the PEM blocks that `keep` refuses, or `None` when it has none of them
/// and stays as it is. Nothing remains of what is outside of the blocks either. A block
/// that begins with one label and ends with another needs both.
///
/// Once a block is refused, what comes back is made of the accepted blocks alone.
fn without_other_blocks(
    text: &str,
    keep: impl Fn(&[u8]) -> bool,
) -> Option<(String, IgnoredBlocks)> {
    let markers = pem_markers(text.as_bytes());
    let mut ignored = IgnoredBlocks::default();
    let mut kept = String::new();
    let mut previous_begins = false;
    for (index, marker) in markers.iter().enumerate() {
        let follows_a_begin = std::mem::replace(&mut previous_begins, marker.is_begin);
        if !marker.is_begin {
            // The end of a block that has no beginning.
            if !follows_a_begin && !keep(marker.label) {
                ignored.count(marker.label);
            }
            continue;
        }
        let next = markers.get(index + 1);
        let close = next.filter(|next| !next.is_begin);
        match close.map(|close| close.label).filter(|label| !keep(label)) {
            Some(other) => ignored.count(other),
            None if !keep(marker.label) => ignored.count(marker.label),
            None => {
                let end = match (close, next) {
                    (Some(close), _) => close.end,
                    (None, Some(next)) => next.start.max(marker.end),
                    (None, None) => text.len(),
                };
                // Both offsets are those of an ASCII character, or of the end.
                let block = text[marker.start..end].trim_end();
                if names_a_private_key(block) {
                    ignored.private_keys += 1;
                } else {
                    kept.push_str(block);
                    kept.push('\n');
                }
            }
        }
    }
    // Whatever the markers look like, a text that names a private key is not kept.
    if ignored.is_empty() && names_a_private_key(text) {
        ignored.private_keys += 1;
    }
    (!ignored.is_empty()).then_some((kept, ignored))
}

/// The certificate that Sōzu reads in `text`, written again from what was decoded: nothing
/// else of the text can be in it. Empty when there is none.
fn certificate_alone(text: &str) -> String {
    let Ok(pem) = parse_pem(text.as_bytes()) else {
        return String::new();
    };
    let Ok((rest, _)) = parse_x509_certificate(&pem.contents) else {
        return String::new();
    };
    // Trust settings follow the certificate under this label, and count in its fingerprint.
    let (label, der) = if pem.label == "TRUSTED CERTIFICATE" {
        ("TRUSTED CERTIFICATE", &pem.contents[..])
    } else {
        (
            "CERTIFICATE",
            &pem.contents[..pem.contents.len() - rest.len()],
        )
    };
    let encoded = BASE64.encode(der);
    let mut alone = format!("-----BEGIN {label}-----\n");
    for line in encoded.as_bytes().chunks(64) {
        alone.extend(line.iter().map(|&byte| char::from(byte)));
        alone.push('\n');
    }
    alone.push_str(&format!("-----END {label}-----\n"));
    alone
}

/// Leave only certificates in `certificate` and in `chain`, and tell what was there
/// besides. Text that holds certificates only is not changed.
///
/// Once `certificate` has another block, none of its text is kept: it becomes the
/// certificate that Sōzu reads in it, or nothing, for it is shown and saved. The order that
/// adds an empty one is refused later, as it was.
pub(crate) fn keep_certificates(
    certificate: &mut String,
    chain: &mut Vec<String>,
) -> IgnoredBlocks {
    let mut all_ignored = IgnoredBlocks::default();
    // An X.509 certificate under a label of its own loads, as it did.
    let unusual = parse_pem(certificate.as_bytes())
        .ok()
        .filter(|pem| parse_x509(&pem.contents).is_ok())
        .map(|pem| pem.label);
    let keep = |label: &[u8]| {
        let is_unusual = || {
            // x509-parser reads a label up to its first dash.
            label.split(|&byte| byte == b'-').next() == unusual.as_ref().map(|name| name.as_bytes())
        };
        is_certificate(label) || !label.ends_with(b"PRIVATE KEY") && is_unusual()
    };
    if let Some((_, ignored)) = without_other_blocks(certificate, keep) {
        *certificate = certificate_alone(certificate);
        all_ignored.in_certificate = ignored.private_keys + ignored.others;
    }
    if chain
        .iter()
        .any(|link| without_other_blocks(link, is_chain_link).is_some())
    {
        *chain = std::mem::take(chain)
            .into_iter()
            .flat_map(|link| {
                let Some((_, ignored)) = without_other_blocks(&link, is_chain_link) else {
                    return vec![link];
                };
                all_ignored.add(ignored);
                split_certificate_chain(link)
            })
            .collect();
    }
    all_ignored
}

/// Read the certificate of a PEM file: its first block when that is an X.509 certificate,
/// else the first one labelled as a certificate, whatever comes before, such as a private
/// key. Without any, the first block is returned, and is not an X.509 certificate.
pub fn parse_pem(certificate: &[u8]) -> Result<Pem, CertificateError> {
    let first = parse_x509_pem(certificate);
    if let Ok((_, pem)) = &first
        && parse_x509(&pem.contents).is_ok()
    {
        return Ok(pem.to_owned());
    }
    let labelled = pem_markers(certificate)
        .into_iter()
        .find(|marker| marker.is_begin && is_certificate(marker.label));
    let (_, pem) = match labelled {
        Some(marker) => parse_x509_pem(&certificate[marker.start..]),
        None => first,
    }
    .map_err(|err| CertificateError::ParsePEMCertificate(err.to_string()))?;

    Ok(pem)
}

/// parse x509 certificate from PEM bytes
pub fn parse_x509(pem_bytes: &[u8]) -> Result<X509Certificate<'_>, CertificateError> {
    parse_x509_certificate(pem_bytes)
        .map_err(|nom_e| CertificateError::ParseX509Certificate(nom_e.to_string()))
        .map(|t| t.1)
}

// -----------------------------------------------------------------------------
// get_cn_and_san_attributes

/// Retrieve the certificate's authoritative DNS identities for routing.
///
/// Per RFC 6125 §6.4.4: when the SubjectAlternativeName extension contains
/// at least one `dNSName` entry, the SAN entries are the sole authoritative
/// identities and the Common Name is ignored. The CN is only honoured as a
/// fallback when the certificate omits the SAN extension entirely or
/// declares it without a `dNSName` (e.g. SAN with only `iPAddress` /
/// `rfc822Name` / `directoryName` entries — uncommon, but legal).
///
/// Aligns Sōzu's coalescing trust boundary with browser implementations
/// (Firefox / Chrome both stopped honouring CN for hostname verification
/// circa 2017) so a cert with `CN=tenant-b.example` and `SAN=tenant-a.example`
/// cannot smuggle `tenant-b.example` into the routing authority list.
pub fn get_cn_and_san_attributes(x509: &X509Certificate) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut san_dns_seen = false;

    for extension in x509.extensions() {
        if extension.oid == OID_X509_EXT_SUBJECT_ALT_NAME
            && let ParsedExtension::SubjectAlternativeName(san) = extension.parsed_extension()
        {
            for name in &san.general_names {
                if let GeneralName::DNSName(name) = name {
                    san_dns_seen = true;
                    names.push(name.to_string());
                }
            }
        }
    }

    // POST: a dNSName SAN entry was observed iff at least one name has been
    // collected from the SAN branch. `san_dns_seen` and a non-empty `names`
    // must agree before the CN fallback runs — otherwise the RFC 6125
    // §6.4.4 trust boundary (SAN dNSName is authoritative when present) is
    // broken and the CN could smuggle an extra identity below.
    debug_assert_eq!(
        san_dns_seen,
        !names.is_empty(),
        "SAN dNSName presence must match the collected-names state before CN fallback"
    );

    if !san_dns_seen {
        for name in x509.subject().iter_by_oid(&OID_X509_COMMON_NAME) {
            names.push(
                name.as_str()
                    .map(String::from)
                    .unwrap_or_else(|_| String::from_utf8_lossy(name.as_slice()).to_string()),
            );
        }
    }
    let before_dedup = names.len();
    names.dedup();
    // POST: dedup only removes *consecutive* equal entries, so it can never
    // grow the list; the deduped length is an invariant upper bound.
    debug_assert!(
        names.len() <= before_dedup,
        "dedup must not grow the identity list"
    );
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6125 §6.4.4: when SAN contains at least one dNSName, the CN is
    /// ignored. A cert with `CN=tenant-b.example` and SAN `tenant-a.example`
    /// is authoritative for `tenant-a.example` only.
    #[test]
    fn san_dns_present_excludes_cn() {
        let pem = parse_pem(include_str!("../../lib/assets/cn-ne-san-cert.pem").as_bytes())
            .expect("parse PEM");
        let x509 = parse_x509(&pem.contents).expect("parse x509");
        let names = get_cn_and_san_attributes(&x509);
        assert_eq!(names, vec![String::from("tenant-a.example")]);
    }

    /// Fallback: SAN extension absent (no dNSName entries) ⇒ CN is honoured.
    /// `crates/lib/assets/certificate.pem` (CN=lolcatho.st, no SAN extension) is the
    /// canonical fixture for this branch.
    #[test]
    fn cn_used_when_san_absent() {
        let pem = parse_pem(include_str!("../../lib/assets/certificate.pem").as_bytes())
            .expect("parse PEM");
        let x509 = parse_x509(&pem.contents).expect("parse x509");
        let names = get_cn_and_san_attributes(&x509);
        assert_eq!(names, vec![String::from("lolcatho.st")]);
    }

    /// SAN dNSName present and CN ∈ SAN ⇒ the resulting list is the SAN
    /// dNSName set verbatim (dedup removes the duplicate CN entry from the
    /// pre-fix code path; the post-fix code never inserts the CN at all,
    /// so the same list is observed but via a tighter path).
    #[test]
    fn san_dns_present_cn_is_san_member() {
        let pem = parse_pem(include_str!("../../lib/assets/multi-sni-cert.pem").as_bytes())
            .expect("parse PEM");
        let x509 = parse_x509(&pem.contents).expect("parse x509");
        let names = get_cn_and_san_attributes(&x509);
        assert!(names.contains(&String::from("foo.example.com")));
        assert!(names.contains(&String::from("bar.example.com")));
        assert!(names.contains(&String::from("baz.example.com")));
        assert!(names.contains(&String::from("localhost")));
        assert_eq!(names.len(), 4);
    }
}

// -----------------------------------------------------------------------------
// TlsVersion

impl FromStr for TlsVersion {
    type Err = CertificateError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "SSL_V2" => Ok(TlsVersion::SslV2),
            "SSL_V3" => Ok(TlsVersion::SslV3),
            "TLSv1" => Ok(TlsVersion::TlsV10),
            "TLS_V11" => Ok(TlsVersion::TlsV11),
            "TLS_V12" => Ok(TlsVersion::TlsV12),
            "TLS_V13" => Ok(TlsVersion::TlsV13),
            _ => Err(CertificateError::InvalidTlsVersion(s.to_string())),
        }
    }
}

// -----------------------------------------------------------------------------
// Fingerprint

//FIXME: make fixed size depending on hash algorithm
/// A TLS certificates, encoded in bytes
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Fingerprint(pub Vec<u8>);

impl FromStr for Fingerprint {
    type Err = CertificateError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        hex::decode(s)
            .map_err(CertificateError::InvalidFingerprint)
            .map(Fingerprint)
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        write!(f, "CertificateFingerprint({})", hex::encode(&self.0))
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        write!(f, "{}", hex::encode(&self.0))
    }
}

impl serde::Serialize for Fingerprint {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&hex::encode(&self.0))
    }
}

struct FingerprintVisitor;

impl Visitor<'_> for FingerprintVisitor {
    type Value = Fingerprint;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("the certificate fingerprint must be in hexadecimal format")
    }

    fn visit_str<E>(self, value: &str) -> Result<Fingerprint, E>
    where
        E: de::Error,
    {
        FromHex::from_hex(value)
            .map_err(|e| E::custom(format!("could not deserialize hex: {e:?}")))
            .map(Fingerprint)
    }
}

impl<'de> serde::Deserialize<'de> for Fingerprint {
    fn deserialize<D>(deserializer: D) -> Result<Fingerprint, D::Error>
    where
        D: serde::de::Deserializer<'de>,
    {
        deserializer.deserialize_str(FingerprintVisitor {})
    }
}

/// Compute fingerprint from decoded pem as binary value
/// The `nextUpdate` of a DER-encoded certificate revocation list, in seconds
/// since the Unix epoch. `None` when the CRL does not parse or carries no
/// `nextUpdate`.
pub fn crl_next_update(crl_der: &[u8]) -> Option<i64> {
    let (_, crl) = parse_x509_crl(crl_der).ok()?;
    crl.next_update().map(|next_update| next_update.timestamp())
}

pub fn calculate_fingerprint_from_der(certificate: &[u8]) -> Vec<u8> {
    let fingerprint: Vec<u8> = Sha256::digest(certificate).iter().cloned().collect();
    // POST: a SHA-256 digest is unconditionally 32 bytes. Anything else
    // means the digest collection went wrong and downstream fingerprint
    // comparison / map keying would silently mismatch.
    debug_assert_eq!(
        fingerprint.len(),
        SHA256_FINGERPRINT_LEN,
        "SHA-256 fingerprint must be exactly 32 bytes"
    );
    fingerprint
}

/// Compute fingerprint from a certificate that is encoded in pem format
pub fn calculate_fingerprint(certificate: &[u8]) -> Result<Vec<u8>, CertificateError> {
    let parsed_certificate = parse_pem(certificate)?;
    let fingerprint = calculate_fingerprint_from_der(&parsed_certificate.contents);
    // POST: the result is a SHA-256 digest and recomputing it over the same
    // DER bytes yields the same value — the fingerprint is a pure function of
    // the parsed certificate contents, never of the surrounding PEM framing.
    debug_assert_eq!(
        fingerprint.len(),
        SHA256_FINGERPRINT_LEN,
        "PEM fingerprint must be a 32-byte SHA-256 digest"
    );
    debug_assert_eq!(
        fingerprint,
        calculate_fingerprint_from_der(&parsed_certificate.contents),
        "fingerprint must be a deterministic function of the DER contents"
    );
    Ok(fingerprint)
}

/// The certificates of a PEM file, in its order. Any other block is left out, a private
/// key first of all: what this returns is sent to the clients.
/// [`split_certificate_chain_and_tell`] says what was left out.
pub fn split_certificate_chain(chain: String) -> Vec<String> {
    split_certificate_chain_and_tell(chain).0
}

/// [`split_certificate_chain`], and what it left out, for the caller to warn of it.
pub fn split_certificate_chain_and_tell(mut chain: String) -> (Vec<String>, IgnoredBlocks) {
    let mut ignored = IgnoredBlocks::default();
    if let Some((kept, others)) = without_other_blocks(&chain, is_chain_link) {
        chain = kept;
        ignored = others;
    }
    let mut v = Vec::new();

    let end = "-----END CERTIFICATE-----";
    // PRE: the loop consumes exactly one END marker per iteration, so the
    // final chain length must equal the number of markers present on entry.
    // The leaf certificate is, by PEM convention, the first block — it lands
    // at index 0 because we drain from the front. (`matches().count()` is
    // overlap-free; the END marker cannot overlap itself.)
    let expected_certs = chain.matches(end).count();
    loop {
        if let Some(sz) = chain.find(end) {
            let cert: String = chain.drain(..sz + end.len()).collect();
            // INV: every emitted block carries exactly the END marker that
            // terminated it — the drain range includes `end.len()` bytes past
            // the match, so a non-terminated trailing block is impossible.
            debug_assert!(
                cert.contains(end),
                "each split block must contain its END CERTIFICATE marker"
            );
            v.push(cert.trim().to_string());
            continue;
        }

        break;
    }

    // POST: one block per END marker, leaf at index 0.
    debug_assert_eq!(
        v.len(),
        expected_certs,
        "split must yield exactly one certificate per END marker"
    );
    (v, ignored)
}

pub fn get_fingerprint_from_certificate_path(
    certificate_path: &str,
) -> Result<Fingerprint, CertificateError> {
    let bytes =
        Config::load_file_bytes(certificate_path).map_err(|e| CertificateError::LoadFile {
            path: certificate_path.to_string(),
            error: Box::new(e),
        })?;

    let parsed_bytes = calculate_fingerprint(&bytes)?;

    // POST: a computed fingerprint is always a 32-byte SHA-256 digest. (This
    // is distinct from a *parsed* fingerprint — see `decode_fingerprint` /
    // `Fingerprint::from_str` — which may be any operator-supplied length.)
    debug_assert_eq!(
        parsed_bytes.len(),
        SHA256_FINGERPRINT_LEN,
        "fingerprint loaded from a certificate path must be 32 bytes"
    );
    Ok(Fingerprint(parsed_bytes))
}

pub fn decode_fingerprint(fingerprint: &str) -> Result<Fingerprint, CertificateError> {
    let bytes = hex::decode(fingerprint).map_err(CertificateError::DecodeError)?;
    Ok(Fingerprint(bytes))
}

pub fn load_full_certificate(
    certificate_path: &str,
    certificate_chain_path: &str,
    key_path: &str,
    versions: Vec<TlsVersion>,
    names: Vec<String>,
) -> Result<CertificateAndKey, CertificateError> {
    let mut certificate =
        Config::load_file(certificate_path).map_err(|e| CertificateError::LoadFile {
            path: certificate_path.to_string(),
            error: Box::new(e),
        })?;

    let (certificate_chain, ignored) = Config::load_file(certificate_chain_path)
        .map(split_certificate_chain_and_tell)
        .map_err(|e| CertificateError::LoadFile {
            path: certificate_chain_path.to_string(),
            error: Box::new(e),
        })?;

    if !ignored.is_empty() {
        // The logger of a command with `--json` is off.
        eprint_line(format_args!(
            "warning: certificate chain {certificate_chain_path}: {ignored}"
        ));
    }
    let ignored = keep_certificates(&mut certificate, &mut Vec::new());
    if !ignored.is_empty() {
        eprint_line(format_args!(
            "warning: certificate {certificate_path}: {ignored}"
        ));
    }

    let key = Config::load_file(key_path).map_err(|e| CertificateError::LoadFile {
        path: key_path.to_string(),
        error: Box::new(e),
    })?;

    let versions_len = versions.len();
    let names_len = names.len();
    let versions: Vec<i32> = versions.iter().map(|v| *v as i32).collect();

    // POST: the i32-encoded TLS-version list is a 1:1 map of the input — no
    // version is dropped or duplicated by the `as i32` projection.
    debug_assert_eq!(
        versions.len(),
        versions_len,
        "version encoding must preserve the input cardinality"
    );

    let built = CertificateAndKey {
        certificate,
        certificate_chain,
        key,
        versions,
        names,
    };

    // POST: the routing-name list is carried through verbatim — the builder
    // does not synthesize or drop names (overriding names are derived later
    // via `apply_overriding_names`, never here).
    debug_assert_eq!(
        built.names.len(),
        names_len,
        "names must be carried through the builder unchanged"
    );
    Ok(built)
}

impl HttpsListenerConfig {
    /// See [`CertificateAndKey::keep_certificates`].
    pub fn keep_certificates(&mut self) -> IgnoredBlocks {
        let mut none = String::new();
        let certificate = self.certificate.as_mut().unwrap_or(&mut none);
        keep_certificates(certificate, &mut self.certificate_chain)
    }
}

impl CertificateAndKey {
    /// Leave only certificates in `certificate` and `certificate_chain`, which are shown
    /// to operators, saved, and for the second sent to clients. The private key of
    /// `key` is not looked at.
    pub fn keep_certificates(&mut self) -> IgnoredBlocks {
        keep_certificates(&mut self.certificate, &mut self.certificate_chain)
    }

    pub fn fingerprint(&self) -> Result<Fingerprint, CertificateError> {
        let pem = parse_pem(self.certificate.as_bytes())?;
        let fingerprint = Fingerprint(Sha256::digest(&pem.contents).iter().cloned().collect());
        // POST: the certificate fingerprint is a 32-byte SHA-256 digest of the
        // DER contents and agrees with the free-function recompute over the
        // same bytes — the two fingerprint paths must never diverge or a cert
        // would key into two different map slots.
        debug_assert_eq!(
            fingerprint.0.len(),
            SHA256_FINGERPRINT_LEN,
            "CertificateAndKey fingerprint must be 32 bytes"
        );
        debug_assert_eq!(
            fingerprint.0,
            calculate_fingerprint_from_der(&pem.contents),
            "method and free-function fingerprints must agree on the same DER"
        );
        Ok(fingerprint)
    }

    pub fn get_overriding_names(&self) -> Result<Vec<String>, CertificateError> {
        if self.names.is_empty() {
            let pem = parse_pem(self.certificate.as_bytes())?;
            let x509 = parse_x509(&pem.contents)?;

            let overriding_names = get_cn_and_san_attributes(&x509);

            Ok(overriding_names.into_iter().collect())
        } else {
            let names = self.names.to_owned();
            // POST: when explicit names are set, they are returned verbatim —
            // the cert is NOT consulted, so the operator's intent is the sole
            // authority. (`to_owned` preserves both length and order.)
            debug_assert_eq!(
                names, self.names,
                "explicit names must be returned unchanged when present"
            );
            Ok(names)
        }
    }

    pub fn apply_overriding_names(&mut self) -> Result<(), CertificateError> {
        let resolved = self.get_overriding_names()?;
        self.names = resolved.clone();
        // POST: after applying, the stored names are exactly the resolved set
        // and re-resolving is idempotent — a second `apply_overriding_names`
        // would now hit the "explicit names present" branch and be a no-op.
        debug_assert_eq!(
            self.names, resolved,
            "applied names must equal the resolved set"
        );
        Ok(())
    }

    /// Whether the certificate expires at the same time under two values of
    /// `expired_at`: without an override, the date written in the certificate
    /// counts.
    pub(crate) fn expires_the_same(&self, left: Option<i64>, right: Option<i64>) -> bool {
        if left == right {
            return true;
        }
        let Ok(pem) = parse_pem(self.certificate.as_bytes()) else {
            return false;
        };
        let Ok(x509) = parse_x509(&pem.contents) else {
            return false;
        };
        let written = x509.validity().not_after.timestamp();
        left.unwrap_or(written) == right.unwrap_or(written)
    }
}

#[cfg(test)]
mod chain_tests {
    use super::*;

    const LEAF: &str = include_str!("../assets/certificate.pem");
    const LINK: &str = include_str!("../../lib/assets/tests/certificate-1y.pem");
    /// What a block that is not a certificate holds.
    const CONTENT: &str = "c2VjcmV0";

    fn block(label: &str) -> String {
        format!("-----BEGIN {label}-----\n{CONTENT}\n-----END {label}-----\n")
    }

    fn trimmed(certificates: &[String]) -> Vec<&str> {
        certificates.iter().map(|text| text.trim()).collect()
    }

    /// Only certificates remain, whatever the other blocks are, where they are, and
    /// however they are written.
    ///
    /// TO SEE THIS RED: remove the call to `without_other_blocks` in
    /// `split_certificate_chain_and_tell`.
    #[test]
    fn a_chain_keeps_only_its_certificates() {
        let both = vec![LEAF.trim(), LINK.trim()];
        let truncated = format!("-----BEGIN PRIVATE KEY-----\n{CONTENT}\n");
        let headers = format!(
            "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n\n{CONTENT}\n\
             -----END RSA PRIVATE KEY-----\n"
        );
        let others = [
            (block("PRIVATE KEY"), 1),
            (block("ENCRYPTED PRIVATE KEY"), 1),
            (block("RSA PRIVATE KEY"), 1),
            (block("EC PRIVATE KEY"), 1),
            (block("OPENSSH PRIVATE KEY"), 1),
            (block("EC PARAMETERS"), 0),
            (block("TRUSTED CERTIFICATE"), 0),
            (block("CERTIFICATE REQUEST"), 0),
            (truncated, 1),
            (headers, 1),
            // It lost its first line.
            (
                block("PRIVATE KEY").replace("-----BEGIN PRIVATE KEY-----\n", ""),
                1,
            ),
            (
                block("PRIVATE KEY").replace("BEGIN PRIVATE KEY", "BEGIN CERTIFICATE"),
                1,
            ),
            (
                format!("Private-Key: {CONTENT}\n{}", block("EC PRIVATE KEY")),
                1,
            ),
            // Its line break is missing, and so is that of the certificate before.
            (block("PRIVATE KEY").trim_end().to_owned(), 1),
        ];
        for (other, private_keys) in others {
            for file in [
                format!("{other}{LEAF}{LINK}"),
                format!("{LEAF}{other}{LINK}"),
                format!("{}{other}{LINK}", LEAF.trim_end()),
                format!("{LEAF}{LINK}{other}"),
            ] {
                let (chain, ignored) = split_certificate_chain_and_tell(file.to_owned());
                assert_eq!(trimmed(&chain), both, "{file}");
                let expected = IgnoredBlocks {
                    private_keys,
                    others: 1 - private_keys,
                    in_certificate: 0,
                };
                assert_eq!(ignored, expected, "{file}");
                assert!(!ignored.to_string().contains(CONTENT));

                let (chain, windows) = split_certificate_chain_and_tell(file.replace('\n', "\r\n"));
                let unix: Vec<_> = chain.iter().map(|text| text.replace('\r', "")).collect();
                assert_eq!(trimmed(&unix), both, "CRLF, {file}");
                assert_eq!(windows, expected);
            }
        }
        for file in [block("PRIVATE KEY"), String::new()] {
            assert!(split_certificate_chain(file).is_empty());
        }
    }

    /// The text that tools write around the blocks is no block. Without any other block
    /// it stays, so a chain that was good is the same text as before.
    #[test]
    fn a_chain_of_certificates_is_not_changed() {
        let text = format!(
            "# -----BEGIN CERTIFICATE----- below\n  -----BEGIN CERTIFICATE-----\nBag Attributes\n    friendlyName: a - b\n\
             {LEAF}subject=/CN=x\n{LINK}"
        );
        let (chain, ignored) = split_certificate_chain_and_tell(text.to_owned());
        assert!(ignored.is_empty());
        assert_eq!(chain.len(), 2);
        assert!(chain.iter().all(|link| parse_pem(link.as_bytes()).is_ok()));
        assert_eq!(chain.join("\n"), text.trim_end());
        let mut kept = CertificateAndKey {
            certificate: text.to_owned(),
            certificate_chain: vec![text],
            ..Default::default()
        };
        let before = kept.to_owned();
        assert!(kept.keep_certificates().is_empty());
        assert_eq!(kept, before);
    }

    /// Whatever the blocks and their order, no private key remains in a certificate nor in a
    /// chain, no warning shows any of it, and a certificate that can be read stays the same.
    ///
    /// The certificate is compared with what x509-parser reads in the whole text, which is
    /// what Sōzu read before it looked at the labels.
    ///
    /// TO SEE THIS RED: in `keep_certificates`, change `certificate` only when a block is
    /// labelled as a certificate, or let
    /// `names_a_private_key` always be false.
    #[test]
    fn no_mix_of_blocks_keeps_a_private_key() {
        let key = block("PRIVATE KEY");
        let blocks = [
            LEAF.to_owned(),
            LINK.replace(" CERTIFICATE", " NEW CERTIFICATE"),
            LINK.replace(" CERTIFICATE", " NEW-CERTIFICATE"),
            LINK.replace(" CERTIFICATE", " X509 CERTIFICATE"),
            LINK.replace("END CERTIFICATE", "END FOO"),
            LEAF.replace('\n', "\r\n"),
            LINK.replace(" CERTIFICATE", " TRUSTED CERTIFICATE"),
            LINK[..LINK.len() / 2].to_owned() + "\n",
            key.to_owned(),
            block("EC PRIVATE KEY"),
            // without its last line, without its first one, and with that of a certificate
            format!("-----BEGIN PRIVATE KEY-----\n{CONTENT}\n"),
            format!("{CONTENT}\n-----END PRIVATE KEY-----\n"),
            key.replace("BEGIN PRIVATE KEY", "BEGIN CERTIFICATE"),
            key.replace("END PRIVATE KEY", "END CERTIFICATE"),
            key.replace("-----B", "# -----B")
                .replace(CONTENT, &format!("# {CONTENT}")),
            format!("key: -----BEGIN PRIVATE KEY-----{CONTENT}-----END PRIVATE KEY-----\n"),
            key.replace("-----", "------"),
            key.replace("-----", "---------"),
            key.replace('\n', "\r"),
            key.replace("-----B", "  -----B"),
            // The end of the certificate is cut, and shares its dashes with the key.
            LEAF.trim_end()
                .strip_suffix("----")
                .unwrap_or(LEAF)
                .to_owned()
                + &format!("-----BEGIN PRIVATE KEY-----\n{CONTENT}\n"),
            key.replace("-----", "----"),
            "\u{feff}".to_owned() + LINK,
            "subject=-----BEGIN CERTIFICATE-----\n".to_owned(),
            "Bag Attributes: -----\n".to_owned(),
        ];
        let count = blocks.len();
        for mix in 0..count.pow(3) {
            let mixed = [mix % count, mix / count % count, mix / count / count];
            for separator in ["", "\n"] {
                let text = mixed.map(|index| blocks[index].trim_end()).join(separator);
                let mut kept = CertificateAndKey {
                    certificate: text.to_owned(),
                    certificate_chain: vec![text.to_owned()],
                    ..Default::default()
                };
                let before = parse_x509_pem(text.as_bytes())
                    .ok()
                    .map(|(_, pem)| pem.contents)
                    .filter(|contents| parse_x509(contents).is_ok());
                let ignored = kept.keep_certificates();
                assert!(!kept.certificate.contains(CONTENT), "{text}");
                assert!(!kept.certificate_chain.concat().contains(CONTENT), "{text}");
                assert!(!ignored.to_string().contains(CONTENT));
                assert_eq!(
                    ignored.is_empty(),
                    !text.contains(CONTENT) && {
                        let labels = ["NEW", "X509 CERT", "TRUSTED CERT", "END FOO"];
                        !labels.iter().any(|label| text.contains(label))
                    },
                    "{text}"
                );
                for link in &kept.certificate_chain {
                    if let Ok(pem) = parse_pem(link.as_bytes()) {
                        assert_eq!(pem.label, "CERTIFICATE", "{text}");
                    }
                }
                if let Some(before) = before {
                    let after = parse_pem(kept.certificate.as_bytes()).expect("a certificate");
                    assert_eq!(after.contents, before, "{text}");
                }
                let once = kept.to_owned();
                assert!(kept.keep_certificates().is_empty(), "{text}");
                assert_eq!(kept, once);
            }
        }
    }

    /// A byte order mark, which some editors put at the start of a file, does not hide the
    /// certificate behind it.
    #[test]
    fn a_byte_order_mark_does_not_hide_a_certificate() {
        let file = format!("{LEAF}\u{feff}{LINK}{}", block("PRIVATE KEY"));
        let chain = split_certificate_chain(file);
        assert_eq!(trimmed(&chain), [LEAF.trim(), LINK.trim()]);
    }

    /// A long text is read in one pass. Measured in a debug build: 0.6 s, and no end
    /// after 80 s when each marker reads its line again.
    #[test]
    fn a_long_text_does_not_hold_the_main_process() {
        let started = std::time::Instant::now();
        for text in [
            "-",
            "-----BEGIN ",
            "-----BEGIN X",
            "-----END ",
            " -----BEGIN A-----",
        ] {
            let long = text.repeat(4_000_000 / text.len());
            assert!(split_certificate_chain(long).is_empty());
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
    }

    /// A certificate cut short is refused when it is parsed. It is not dropped, and the
    /// key behind it goes.
    #[test]
    fn a_truncated_certificate_is_still_refused() {
        let cut = &LEAF[..LEAF.len() / 2];
        let key = block("PRIVATE KEY");
        for file in [format!("{cut}\n{LINK}"), format!("{cut}\n{key}{LINK}")] {
            let chain = split_certificate_chain(file);
            assert_eq!(chain.len(), 1);
            assert!(!chain[0].contains(CONTENT));
            assert!(parse_pem(chain[0].as_bytes()).is_err());
        }
    }

    /// A key before the certificate of the server is skipped, and does not stay in what
    /// Sōzu shows. Without a certificate the text is refused, as it was.
    #[test]
    fn a_certificate_behind_a_key_is_read() {
        let expected = calculate_fingerprint(LEAF.as_bytes()).expect("a certificate");
        let mut combined = CertificateAndKey {
            certificate: format!("{}{LEAF}", block("PRIVATE KEY")),
            certificate_chain: vec![format!("{}{LINK}", block("PRIVATE KEY")), LEAF.to_owned()],
            ..Default::default()
        };
        assert_eq!(combined.fingerprint().expect("a certificate").0, expected);
        let ignored = combined.keep_certificates();
        assert_eq!((ignored.private_keys, ignored.others), (1, 0));
        assert_eq!(ignored.in_certificate, 1);
        assert_eq!(combined.certificate.trim(), LEAF.trim());
        assert_eq!(
            trimmed(&combined.certificate_chain),
            [LINK.trim(), LEAF.trim()]
        );

        let mut alone = CertificateAndKey {
            certificate: block("PRIVATE KEY"),
            names: vec!["app.test".to_owned()],
            ..Default::default()
        };
        let pem = parse_pem(alone.certificate.as_bytes()).expect("a block");
        assert!(parse_x509(&pem.contents).is_err());
        let ignored = alone.keep_certificates();
        assert_eq!(ignored.in_certificate, 1);
        assert!(!ignored.to_string().contains(CONTENT));
        assert_eq!(alone.certificate, "");
        assert!(alone.fingerprint().is_err());

        // A label that nobody uses, on a certificate: it loaded, and still does.
        let mut other = CertificateAndKey {
            certificate: LEAF.replace(" CERTIFICATE", " NEW CERTIFICATE"),
            ..Default::default()
        };
        assert!(other.keep_certificates().is_empty());
        assert_eq!(other.fingerprint().expect("a certificate").0, expected);
    }
}
