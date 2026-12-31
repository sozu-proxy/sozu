//! A unified certificate resolver for rustls.
//!
//! Persists certificates in the Rustls
//! [`CertifiedKey` format](https://docs.rs/rustls/latest/rustls/sign/struct.CertifiedKey.html),
//! exposes them to the HTTPS listener for TLS handshakes.
#[cfg(test)]
use std::collections::HashSet;
use std::{
    collections::HashMap,
    fmt, mem, panic,
    str::FromStr,
    sync::{Arc, LazyLock, Mutex, PoisonError},
};

use rustls::{
    InconsistentKeys,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};

use crate::crypto::any_supported_type;
use sha2::{Digest, Sha256};
use sozu_command::{
    certificate::{
        CertificateError, Fingerprint, get_cn_and_san_attributes, parse_pem, parse_x509,
        split_certificate_chain,
    },
    logging::ansi_palette,
    proto::command::{AddCertificate, CertificateAndKey, ReplaceCertificate},
};

use crate::metrics::names;
use crate::router::MAX_HOSTNAME_LENGTH;
use crate::router::pattern_trie::{InsertResult, Key, KeyValue, TrieNode};

/// Module-level prefix used on every log line emitted from this module.
/// Produces a bold bright-white `TLS-RESOLVER` label (uniform across every
/// protocol) when the logger is in colored mode. The certificate resolver
/// runs at listener scope -- it has no per-session state -- so this is the
/// only macro the module needs. `RUSTLS` covers the protocol-side logs in
/// `crates/proto/src/protocol/rustls.rs`; `TLS-RESOLVER` is intentionally distinct so
/// operators can tell handshake failures (RUSTLS) apart from cert-store
/// management noise (TLS-RESOLVER).
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!(
            "{open}TLS-RESOLVER{reset}\t >>>",
            open = open,
            reset = reset
        )
    }};
}

// -----------------------------------------------------------------------------
// Default certificate

/// The only name on the default certificate, as its common name and its one
/// DNS subject alternative name. `.invalid` is reserved (RFC 6761 §6.4): no
/// client resolves it and no certificate authority issues it, so a client
/// that checks the certificate refuses it whatever name it asked for.
pub const DEFAULT_CERTIFICATE_NAME: &str = "default.invalid";

/// DER prefix of a P-256 `SubjectPublicKeyInfo` (RFC 5480): the
/// `id-ecPublicKey` and `secp256r1` identifiers, then the BIT STRING header of
/// the 65-byte uncompressed point that follows it.
const P256_SPKI_PREFIX: &[u8] = &[
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

/// DER prefix of the `SubjectPublicKeyInfo` of an RSA key whose modulus is
/// exactly 2048 bits long and whose public exponent is 65537 (RFC 3279
/// §2.3.1): the `rsaEncryption` identifier and its NULL parameters, then the
/// BIT STRING header of the 270-byte `RSAPublicKey` that follows it.
const RSA_2048_SPKI_PREFIX: &[u8] = &[
    0x30, 0x82, 0x01, 0x22, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01,
    0x01, 0x05, 0x00, 0x03, 0x82, 0x01, 0x0f, 0x00,
];

/// The two keys a default certificate is generated for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DefaultKey {
    /// Every provider generates it, and every TLS 1.3 client and every TLS
    /// 1.2 client offering an ECDHE-ECDSA suite can use it.
    EcdsaP256,
    /// For a client or a listener that cannot use the ECDSA one: a TLS 1.2
    /// `cipher_list` holding `ECDHE_RSA` suites only, or a client that
    /// verifies RSA signatures only. *ring* cannot generate it.
    Rsa2048,
}

impl DefaultKey {
    fn name(self) -> &'static str {
        match self {
            Self::EcdsaP256 => "ECDSA P-256",
            Self::Rsa2048 => "RSA 2048",
        }
    }

    fn generate(
        self,
    ) -> Option<
        Result<rustls::pki_types::PrivatePkcs8KeyDer<'static>, crate::crypto::KeyGenerationError>,
    > {
        match self {
            Self::EcdsaP256 => Some(crate::crypto::generate_p256_pkcs8()),
            Self::Rsa2048 => crate::crypto::generate_rsa_2048_pkcs8(),
        }
    }

    /// The scheme the certificate's own signature is made with.
    fn scheme(self) -> rustls::SignatureScheme {
        match self {
            Self::EcdsaP256 => rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            Self::Rsa2048 => rustls::SignatureScheme::RSA_PKCS1_SHA256,
        }
    }

    /// The same algorithm, as rcgen writes it into the certificate.
    fn algorithm(self) -> &'static rcgen::SignatureAlgorithm {
        match self {
            Self::EcdsaP256 => &rcgen::PKCS_ECDSA_P256_SHA256,
            Self::Rsa2048 => &rcgen::PKCS_RSA_SHA256,
        }
    }

    /// The `subjectPublicKey` bytes of `spki`, when `spki` is a public key
    /// of this type: the uncompressed P-256 point, or the `RSAPublicKey`.
    fn subject_public_key(self, spki: &[u8]) -> Option<&[u8]> {
        match self {
            Self::EcdsaP256 => spki
                .strip_prefix(P256_SPKI_PREFIX)
                .filter(|point| point.len() == 65 && point[0] == 0x04),
            Self::Rsa2048 => spki
                .strip_prefix(RSA_2048_SPKI_PREFIX)
                .filter(|key| key.len() == 270 && key.starts_with(&[0x30, 0x82, 0x01, 0x0a])),
        }
    }
}

/// The certificates served to a client whose SNI no certificate covers,
/// and when the resolver lock is poisoned (`MutexCertificateResolver::resolve`),
/// one per key type: `DefaultCertificates::for_client` picks the one the
/// handshake can use.
///
/// Each process generates its own, once, with the provider the build selects
/// (`generate_default_certificate`); the private keys exist in that
/// process's memory only. No key is compiled into the binary: one that is
/// ships to everyone who downloads it, so anyone could present this
/// certificate and a client that ever pinned or trusted it would accept
/// them.
///
/// `Worker::prepare_default_certificates` (`crates/proto/src/server.rs`) has the
/// runtime generate them beside the event loop, which serves nothing while it
/// computes: an RSA key takes hundreds of milliseconds, without a bound.
static DEFAULT_CERTIFICATES: DefaultCertificates = DefaultCertificates {
    ecdsa: LazyLock::new(|| {
        generate_or_report(DefaultKey::EcdsaP256, generate_default_certificate)
    }),
    rsa: LazyLock::new(|| generate_or_report(DefaultKey::Rsa2048, generate_default_certificate)),
};

/// The generations that failed, until `log_generation_failures` logs them.
/// The logger belongs to a thread, and the one that generates may have none.
static GENERATION_FAILURES: Mutex<Vec<(DefaultKey, DefaultCertificateError)>> =
    Mutex::new(Vec::new());

/// A default certificate, generated by the first thread that asks for it. A
/// `None` is a key type the build cannot generate (RSA on *ring*) or whose
/// generation failed, which is logged once.
type DefaultCertificate = LazyLock<Option<Arc<CertifiedKey>>>;

/// The default certificates of this process.
struct DefaultCertificates {
    ecdsa: DefaultCertificate,
    rsa: DefaultCertificate,
}

impl DefaultCertificates {
    /// The default certificate whose key can sign with one of
    /// `signature_schemes`, ECDSA first. rustls hands the resolver, for TLS
    /// 1.2, only the schemes the cipher suites the client and the listener
    /// share can use, so a listener whose `cipher_list` holds `ECDHE_RSA`
    /// suites only gets the RSA one. When neither key fits, the ECDSA one,
    /// and the handshake fails as it would have with it alone.
    ///
    /// This runs on the event loop, so it does not wait for the RSA one:
    /// until it is ready, there is the ECDSA one alone. It does wait for that
    /// one. Its key takes less than a millisecond, but the first key of a
    /// process, whatever its type, also waits for the seed of the random
    /// generator, which the handshake needs as well.
    fn for_client(
        &self,
        signature_schemes: &[rustls::SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        let ecdsa = LazyLock::force(&self.ecdsa).as_ref();
        let generated_rsa = LazyLock::get(&self.rsa);
        let rsa = generated_rsa.and_then(Option::as_ref);
        // A generation reports its failure before it ends, so what is missing
        // here for that reason is explained here.
        log_generation_failures();

        let fitting = ecdsa
            .into_iter()
            .chain(rsa)
            .find(|certified| certified.key.choose_scheme(signature_schemes).is_some());
        if fitting.is_none() && generated_rsa.is_none() {
            debug!(
                "{} a handshake may need the {} default certificate, which is not ready",
                log_module_context!(),
                DefaultKey::Rsa2048.name()
            );
        }
        let chosen = fitting.or(ecdsa).or(rsa).cloned();
        debug_assert!(
            chosen.is_some() || (ecdsa.is_none() && rsa.is_none()),
            "a default certificate exists, so one is served"
        );
        chosen
    }
}

/// What `generate` makes for `kind`. A failure is left to
/// `log_generation_failures`.
///
/// So is a panic: it would poison the `LazyLock` this initialises, and
/// `DefaultCertificates::for_client` would then panic in the event loop.
fn generate_or_report(
    kind: DefaultKey,
    generate: fn(DefaultKey) -> Option<Result<Arc<CertifiedKey>, DefaultCertificateError>>,
) -> Option<Arc<CertifiedKey>> {
    let generated = panic::catch_unwind(|| generate(kind))
        .unwrap_or(Some(Err(DefaultCertificateError::Panicked)))?;
    match generated {
        Ok(certified) => Some(certified),
        Err(error) => {
            GENERATION_FAILURES
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((kind, error));
            None
        }
    }
}

/// Log each generation that failed, once, with the logger of this thread.
fn log_generation_failures() {
    let failures = mem::take(
        &mut *GENERATION_FAILURES
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
    );
    for (kind, error) in failures {
        error!(
            "{} could not generate the {} default certificate, a name no certificate covers will fail its handshake if it needs one: {}",
            log_module_context!(),
            kind.name(),
            error
        );
    }
}

/// Generate this process's default certificates now if they have not been,
/// and tell whether the ECDSA one, which every build generates, exists.
/// Cheap once they are there. The ECDSA one comes first: it is the one that
/// `DefaultCertificates::for_client` waits for.
pub fn prepare_default_certificate() -> bool {
    let ecdsa = LazyLock::force(&DEFAULT_CERTIFICATES.ecdsa);
    LazyLock::force(&DEFAULT_CERTIFICATES.rsa);
    ecdsa.is_some()
}

/// Why the default certificate could not be generated. Each variant is an
/// internal failure of the crypto provider or of the certificate writer, not
/// something a client or a configuration can cause.
#[derive(thiserror::Error, Debug)]
pub enum DefaultCertificateError {
    #[error(transparent)]
    KeyGeneration(#[from] crate::crypto::KeyGenerationError),
    #[error("the crypto provider refused the key it generated: {0}")]
    KeyLoading(rustls::Error),
    #[error("the generated key cannot sign with {0:?}")]
    NoSignatureScheme(rustls::SignatureScheme),
    #[error("the generated key's public half is not the {0} key it should be")]
    UnexpectedPublicKey(&'static str),
    #[error("could not write the certificate: {0}")]
    Certificate(#[from] rcgen::Error),
    #[error("the generated certificate does not match its key: {0}")]
    KeyMismatch(rustls::Error),
    #[error("the generation panicked, as the standard error of the process says")]
    Panicked,
}

/// Lets rcgen sign the certificate with the key rustls will serve it with,
/// through the provider's own signer.
struct ProviderSigner<'a> {
    signer: Box<dyn rustls::sign::Signer>,
    kind: DefaultKey,
    /// The `subjectPublicKey` bytes, as rcgen writes them into the
    /// certificate (`DefaultKey::subject_public_key`).
    public_key: &'a [u8],
}

impl rcgen::PublicKeyData for ProviderSigner<'_> {
    fn der_bytes(&self) -> &[u8] {
        self.public_key
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        self.kind.algorithm()
    }
}

impl rcgen::SigningKey for ProviderSigner<'_> {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        // `ECDSA_NISTP256_SHA256` signers return the DER `Ecdsa-Sig-Value`
        // (RFC 8446 §4.2.3), the encoding X.509 expects (RFC 5758 §3.2);
        // `RSA_PKCS1_SHA256` signers return the PKCS #1 v1.5 signature that
        // `sha256WithRSAEncryption` names (RFC 4055 §5).
        self.signer
            .sign(message)
            .map_err(|_| rcgen::Error::RemoteKeyError)
    }
}

/// Generate a self-signed certificate for `DEFAULT_CERTIFICATE_NAME` and
/// its `kind` key, both new on every call. `None` when the build cannot
/// generate that key (`crate::crypto::generate_rsa_2048_pkcs8`).
///
/// Nothing in it depends on the process or the moment: the validity runs
/// from 1970-01-01 to 9999-12-31T23:59:59Z, the value RFC 5280 §4.1.2.5 gives
/// a certificate with no expiration, and the serial number is taken from the
/// public key. A client therefore learns from it neither when the process
/// started nor anything about its host.
fn generate_default_certificate(
    kind: DefaultKey,
) -> Option<Result<Arc<CertifiedKey>, DefaultCertificateError>> {
    let pkcs8 = kind.generate()?;
    Some(
        pkcs8
            .map_err(DefaultCertificateError::from)
            .and_then(|pkcs8| {
                let certified = certify(kind, pkcs8)?;
                debug_assert_eq!(
                    certified.cert.len(),
                    1,
                    "the default certificate has no chain"
                );
                debug_assert!(
                    certified.end_entity_cert().is_ok(),
                    "the default certificate must expose its end-entity certificate"
                );
                Ok(certified)
            }),
    )
}

fn certify(
    kind: DefaultKey,
    pkcs8: rustls::pki_types::PrivatePkcs8KeyDer<'static>,
) -> Result<Arc<CertifiedKey>, DefaultCertificateError> {
    let key = any_supported_type(&PrivateKeyDer::Pkcs8(pkcs8))
        .map_err(DefaultCertificateError::KeyLoading)?;
    let signer = key
        .choose_scheme(&[kind.scheme()])
        .ok_or(DefaultCertificateError::NoSignatureScheme(kind.scheme()))?;
    let spki = key
        .public_key()
        .ok_or(DefaultCertificateError::UnexpectedPublicKey(kind.name()))?;
    let public_key = kind
        .subject_public_key(spki.as_ref())
        .ok_or(DefaultCertificateError::UnexpectedPublicKey(kind.name()))?;

    // 16 bytes of the key's digest, first bit clear so the INTEGER is
    // positive and second bit set so it is never zero nor shortened
    // (RFC 5280 §4.1.2.2).
    let digest = Sha256::digest(spki.as_ref());
    let mut serial = digest[..16].to_vec();
    serial[0] = (serial[0] & 0x7f) | 0x40;

    let mut params = rcgen::CertificateParams::new(vec![DEFAULT_CERTIFICATE_NAME.to_owned()])?;
    let mut subject = rcgen::DistinguishedName::new();
    subject.push(rcgen::DnType::CommonName, DEFAULT_CERTIFICATE_NAME);
    params.distinguished_name = subject;
    params.not_before = rcgen::date_time_ymd(1970, 1, 1);
    params.not_after =
        rcgen::date_time_ymd(9999, 12, 31) + std::time::Duration::from_secs(24 * 3600 - 1);
    params.serial_number = Some(rcgen::SerialNumber::from(serial));
    params.is_ca = rcgen::IsCa::ExplicitNoCa;
    params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];

    let certificate = params.self_signed(&ProviderSigner {
        signer,
        kind,
        public_key,
    })?;
    let certified = CertifiedKey::new(vec![certificate.der().clone()], key);
    // Every provider Sōzu builds with exposes the public key, so the check
    // runs for real: `InconsistentKeys::Unknown` is a failure here.
    certified
        .keys_match()
        .map_err(DefaultCertificateError::KeyMismatch)?;
    Ok(Arc::new(certified))
}

#[derive(thiserror::Error, Debug)]
pub enum CertificateResolverError {
    #[error("failed to get common name and subject alternate names from pem, {0}")]
    InvalidCommonNameAndSubjectAlternateNames(CertificateError),
    #[error("invalid private key: {0}")]
    InvalidPrivateKey(String),
    #[error("empty key")]
    EmptyKeys,
    #[error("error parsing x509 cert from bytes: {0}")]
    ParseX509(CertificateError),
    #[error("error parsing pem formated certificate from bytes: {0}")]
    ParsePem(CertificateError),
    #[error("error parsing overriding names in new certificate: {0}")]
    ParseOverridingNames(CertificateError),
    #[error("the SNI route table cannot host a certificate name, name_bytes={}", .0.len())]
    InvalidName(String),
}

/// A wrapper around the Rustls
/// [`CertifiedKey` type](https://docs.rs/rustls/latest/rustls/sign/struct.CertifiedKey.html),
/// stored and returned by the certificate resolver.
#[derive(Clone)]
pub struct CertifiedKeyWrapper {
    inner: Arc<CertifiedKey>,
    /// domain names, override what can be found in the cert
    names: Vec<String>,
    expiration: i64,
    fingerprint: Fingerprint,
    /// Canonical source material identity used to distinguish a true retry
    /// from a same-leaf replacement that changes chain, key, protocol
    /// versions, or names. It is deliberately omitted from `Debug`.
    material_digest: [u8; 32],
}

impl fmt::Debug for CertifiedKeyWrapper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names_len = self
            .names
            .iter()
            .map(String::len)
            .fold(0usize, usize::saturating_add);

        f.debug_struct("CertifiedKeyWrapper")
            .field("certificate", &"[redacted]")
            .field("certificate_chain_count", &self.inner.cert.len())
            .field("private_key", &"[redacted]")
            .field("names_count", &self.names.len())
            .field("names_len", &names_len)
            .field("expiration", &self.expiration)
            .field("fingerprint_bytes", &self.fingerprint.0.len())
            .finish()
    }
}

fn update_digest_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn certificate_material_digest(
    certificate: &CertificateAndKey,
    canonical_names: &[String],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"sozu-certificate-material-v1");
    update_digest_bytes(&mut hasher, certificate.certificate.as_bytes());
    hasher.update((certificate.certificate_chain.len() as u64).to_be_bytes());
    for chain_entry in &certificate.certificate_chain {
        update_digest_bytes(&mut hasher, chain_entry.as_bytes());
    }
    update_digest_bytes(&mut hasher, certificate.key.as_bytes());
    hasher.update((certificate.versions.len() as u64).to_be_bytes());
    for version in &certificate.versions {
        hasher.update(version.to_be_bytes());
    }
    hasher.update((canonical_names.len() as u64).to_be_bytes());
    for name in canonical_names {
        update_digest_bytes(&mut hasher, name.as_bytes());
    }
    hasher.finalize().into()
}

/// Convert an AddCertificate request into the Rustls format.
/// Support RSA and ECDSA certificates.
impl TryFrom<&AddCertificate> for CertifiedKeyWrapper {
    type Error = CertificateResolverError;

    fn try_from(add: &AddCertificate) -> Result<Self, Self::Error> {
        let mut cert = add.certificate.clone();
        // The main process has cleaned what it sends, unless it runs an older release.
        let ignored = cert.keep_certificates();

        let pem =
            parse_pem(cert.certificate.as_bytes()).map_err(CertificateResolverError::ParsePem)?;

        let x509 = parse_x509(&pem.contents).map_err(CertificateResolverError::ParseX509)?;

        // ASCII-lowercase every name at the single point where the set
        // is built, so the SNI trie key, the name index, the removal
        // walk and the SAN snapshot all agree by construction.
        //
        // The lookup side is already lowercase and there is nothing we
        // can do about it: rustls lowercases the SNI inside
        // `process_client_hello` (`DnsName::to_lowercase_owned`) before
        // `ResolvesServerCert::resolve` ever sees it, so a name stored
        // with uppercase — an X.509 SAN carrying it (RFC 5280 does not
        // forbid it) or an operator `names` override — was reachable by
        // no SNI at all and every handshake for it fell back to
        // `DEFAULT_CERTIFICATES`. DNS names compare case-insensitively
        // (RFC 4343), so normalising loses nothing.
        let canonical_names = if add.certificate.names.is_empty() {
            get_cn_and_san_attributes(&x509)
        } else {
            add.certificate.names.clone()
        };
        let material_digest = certificate_material_digest(&cert, &canonical_names);
        let overriding_names: Vec<String> = canonical_names
            .into_iter()
            .map(|mut name| {
                name.make_ascii_lowercase();
                name
            })
            .collect();

        let expiration = add
            .expired_at
            .unwrap_or(x509.validity().not_after.timestamp());

        let fingerprint = Fingerprint(Sha256::digest(&pem.contents).iter().cloned().collect());
        if !ignored.is_empty() {
            warn!(
                "{} certificate {}: {}",
                log_module_context!(),
                fingerprint,
                ignored
            );
        }

        // The leaf is at index 0; chain entries follow. ACME clients
        // emitting `fullchain.pem` (Certbot default, lego, acme.sh)
        // place the leaf at the start, which would store
        // `[leaf, leaf, intermediate, root]` and fail strict
        // validators (Node.js `UNABLE_TO_VERIFY_LEAF_SIGNATURE`).
        // Each entry is split through `split_certificate_chain` so a
        // single multi-PEM string fans out (`parse_pem` would
        // otherwise stop at the first block); each split entry is
        // dedup'd against the leaf's DER bytes.
        let leaf_der = pem.contents;
        let mut chain = vec![CertificateDer::from(leaf_der.to_owned())];
        let mut dropped_duplicates = 0usize;
        for cert in &cert.certificate_chain {
            for split_pem in split_certificate_chain(cert.to_owned()) {
                let chain_link =
                    parse_pem(split_pem.as_bytes()).map_err(CertificateResolverError::ParsePem)?;
                // The chain goes to every client. The blocks above are certificates
                // already: this holds whatever becomes of the way they are cut.
                if chain_link.label != "CERTIFICATE" {
                    continue;
                }
                let chain_link = chain_link.contents;

                if chain_link == leaf_der {
                    dropped_duplicates += 1;
                    continue;
                }
                chain.push(CertificateDer::from(chain_link));
            }
        }
        if dropped_duplicates > 0 {
            debug!(
                "{} dropped {} duplicate leaf certificate(s) from the supplied chain",
                log_module_context!(),
                dropped_duplicates
            );
        }

        // Parse the PEM-encoded private key into a `PrivateKeyDer` via
        // `rustls-pki-types`'s `PemObject` trait. `from_pem_slice` accepts
        // PKCS1 / PKCS8 / SEC1 key formats the same way the old
        // `rustls-pemfile::read_one` + per-variant `From::from` chain did,
        // and folds the empty-input / no-PEM-object / unsupported-format
        // cases into a single `Err` we surface as `EmptyKeys` (the
        // existing variant covers any failure to extract a key from the
        // supplied PEM blob).
        let private_key = PrivateKeyDer::from_pem_slice(cert.key.as_bytes())
            .map_err(|_| CertificateResolverError::EmptyKeys)?;

        // Postconditions of chain assembly: the leaf was pushed first, so the
        // chain is never empty and its head is exactly the parsed leaf DER.
        // Dedup only ever *drops* entries it recognises as the leaf, so the
        // assembled length can never exceed leaf + supplied links.
        debug_assert!(
            !chain.is_empty(),
            "assembled certificate chain must contain at least the leaf"
        );
        debug_assert_eq!(
            chain[0].as_ref(),
            leaf_der.as_slice(),
            "the leaf must remain at index 0 of the chain"
        );
        // SHA-256 fingerprint is exactly 32 bytes — anything else means the
        // digest pipeline changed underneath us.
        debug_assert_eq!(
            fingerprint.0.len(),
            32,
            "a SHA-256 fingerprint must be 32 bytes"
        );

        match any_supported_type(&private_key) {
            Ok(signing_key) => {
                let stored_certificate = CertifiedKeyWrapper {
                    inner: Arc::new(CertifiedKey::new(chain, signing_key)),
                    names: overriding_names,
                    expiration,
                    fingerprint,
                    material_digest,
                };
                Ok(stored_certificate)
            }
            Err(sign_error) => Err(CertificateResolverError::InvalidPrivateKey(
                sign_error.to_string(),
            )),
        }
    }
}

/// Build the exact certificate representation a worker resolver will store,
/// without mutating a resolver or publishing metrics.
///
/// The main process calls this before committing certificate material to
/// `ConfigState`, and [`CertificateResolver::add_certificate`] calls it before
/// touching its indexes. Keeping key consistency and SNI-name admission here
/// prevents the control-plane preflight from drifting from the worker runtime.
pub fn build_validated_certificate(
    add: &AddCertificate,
) -> Result<CertifiedKeyWrapper, CertificateResolverError> {
    let certificate = CertifiedKeyWrapper::try_from(add)?;

    match certificate.inner.keys_match() {
        Ok(()) | Err(rustls::Error::InconsistentKeys(InconsistentKeys::Unknown)) => {}
        Err(error) => {
            return Err(CertificateResolverError::InvalidPrivateKey(
                error.to_string(),
            ));
        }
    }

    let mut scratch: TrieNode<()> = TrieNode::root();
    for name in &certificate.names {
        if name.len() > MAX_HOSTNAME_LENGTH
            || name.contains('/')
            || scratch.domain_insert(name.to_owned().into_bytes(), ()) == InsertResult::Failed
        {
            return Err(CertificateResolverError::InvalidName(name.to_owned()));
        }
    }

    Ok(certificate)
}

/// Parses and stores TLS certificates, makes them available to Rustls for TLS handshakes
///
/// the `domains` TrieNode is an addressing system to resolve a certificate
/// for a given domain name.
/// Certificates are stored in a hashmap that may contain unreachable certificates if
/// no domain name points to it.
/// `Clone` lets an HTTPS listener added next to a sibling on the same address
/// take over its certificates (`HttpsProxy::add_listener`, `crates/proto/src/https.rs`).
#[derive(Default, Clone)]
pub struct CertificateResolver {
    /// routing one domain name to one certificate for fast resolving
    pub domains: TrieNode<Fingerprint>,
    /// a storage map: fingerprint -> stored_certificate
    certificates: HashMap<Fingerprint, CertifiedKeyWrapper>,
    /// maps each domain name to several compatible certificates, sorted by expiration date
    /// map of domain_name -> all fingerprints (and expiration) linked to this domain name
    //  the vector of (fingerprint, expiration) is sorted by expiration
    name_fingerprint_idx: HashMap<String, Vec<(Fingerprint, i64)>>,
    /// when the first of the certificates expires
    soonest_expiration: Option<i64>,
}

impl fmt::Debug for CertificateResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let indexed_certificate_links = self
            .name_fingerprint_idx
            .values()
            .map(Vec::len)
            .fold(0usize, usize::saturating_add);

        f.debug_struct("CertificateResolver")
            .field("domains", &"[redacted]")
            .field("certificates_count", &self.certificates.len())
            .field("indexed_names_count", &self.name_fingerprint_idx.len())
            .field("indexed_certificate_links", &indexed_certificate_links)
            .finish()
    }
}

impl CertificateResolver {
    /// return the certificate in the Rustls-usable form
    pub fn get_certificate(&self, fingerprint: &Fingerprint) -> Option<CertifiedKeyWrapper> {
        self.certificates.get(fingerprint).map(ToOwned::to_owned)
    }

    /// When the first of its certificates expires, in Unix seconds. `HttpsProxy`
    /// publishes the soonest of its listeners.
    pub fn soonest_expiration(&self) -> Option<i64> {
        self.soonest_expiration
    }

    /// [`Self::soonest_expiration`], read from every certificate.
    fn find_soonest_expiration(&self) -> Option<i64> {
        self.certificates.values().map(|c| c.expiration).min()
    }

    /// Insert one already validated wrapper.
    /// Callers perform every fallible step before mutating the resolver.
    fn insert_validated_certificate(&mut self, certificate: CertifiedKeyWrapper) {
        for name in &certificate.names {
            let fingerprints_for_this_name = self
                .name_fingerprint_idx
                .entry(name.to_owned())
                .or_default();
            fingerprints_for_this_name
                .push((certificate.fingerprint.to_owned(), certificate.expiration));
            fingerprints_for_this_name.sort_by_key(|(_, expiration)| *expiration);

            let longest_lived_cert = fingerprints_for_this_name
                .last()
                .expect("inserting a certificate must leave its name index non-empty");
            self.domains.remove(&name.to_owned().into_bytes());
            let insert_result = self.domains.insert(
                name.to_owned().into_bytes(),
                longest_lived_cert.0.to_owned(),
            );
            debug_assert_ne!(
                insert_result,
                InsertResult::Failed,
                "validated certificate names must remain insertable"
            );
            if insert_result == InsertResult::Failed {
                error!(
                    "{} the SNI trie rejected a certificate name despite passing \
                     the shared preflight validation, name_bytes={}",
                    log_module_context!(),
                    name.len(),
                );
            }
        }

        let expiration = certificate.expiration;
        self.soonest_expiration = Some(
            self.soonest_expiration
                .map_or(expiration, |soonest| soonest.min(expiration)),
        );
        self.certificates
            .insert(certificate.fingerprint.to_owned(), certificate);
        debug_assert_eq!(
            self.soonest_expiration,
            self.find_soonest_expiration(),
            "a new certificate can only bring the soonest expiration forward"
        );
    }

    /// Remove one wrapper and all of its indexes.
    /// Returns whether the fingerprint was present.
    fn remove_stored_certificate(&mut self, fingerprint: &Fingerprint) -> bool {
        let Some(certificate_to_remove) = self.certificates.get(fingerprint).cloned() else {
            return false;
        };

        for name in certificate_to_remove.names {
            self.domains.domain_remove(&name.as_bytes().to_vec());

            if let std::collections::hash_map::Entry::Occupied(mut entry) =
                self.name_fingerprint_idx.entry(name.to_owned())
            {
                entry.get_mut().retain(|(stored, _)| stored != fingerprint);
                if let Some((longest_lived, _)) = entry.get().last() {
                    let insert_result = self
                        .domains
                        .insert(name.as_bytes().to_vec(), longest_lived.to_owned());
                    debug_assert_ne!(
                        insert_result,
                        InsertResult::Failed,
                        "validated certificate names must remain insertable"
                    );
                    if insert_result == InsertResult::Failed {
                        error!(
                            "{} the SNI trie rejected a re-inserted certificate name \
                             that was validated on add, name_bytes={}",
                            log_module_context!(),
                            name.len(),
                        );
                    }
                }
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }

        self.certificates.remove(fingerprint);
        if self.soonest_expiration == Some(certificate_to_remove.expiration) {
            self.soonest_expiration = self.find_soonest_expiration();
        }
        debug_assert_eq!(
            self.soonest_expiration,
            self.find_soonest_expiration(),
            "only the certificate that expires first can push the soonest expiration back"
        );
        true
    }

    /// persist a certificate, after ensuring validity, and checking if it can replace another certificate.
    /// return the certificate fingerprint regardless of having inserted it or not
    pub fn add_certificate(
        &mut self,
        add: &AddCertificate,
    ) -> Result<Fingerprint, CertificateResolverError> {
        let cert_to_add = build_validated_certificate(add)?;

        trace!(
            "{} adding certificate {:?}",
            log_module_context!(),
            cert_to_add
        );

        if self.certificates.contains_key(&cert_to_add.fingerprint) {
            return Ok(cert_to_add.fingerprint);
        }

        // Past the duplicate guard the fingerprint is genuinely new, so the
        // store will grow by exactly one. Snapshot the count to assert that
        // delta below (ungated `let` — read only inside the debug_assert, so
        // the optimizer drops it in release while it still compiles).
        let certificates_before = self.certificates.len();
        let new_fingerprint = cert_to_add.fingerprint.clone();
        debug_assert!(
            !self.certificates.contains_key(&new_fingerprint),
            "add_certificate past the dedup guard must be inserting a new fingerprint"
        );

        self.insert_validated_certificate(cert_to_add.to_owned());

        // Postconditions: the new fingerprint is now stored, the store grew by
        // exactly one (the dedup guard above ruled out an overwrite), and
        // every name the cert advertises now resolves to it through the index.
        debug_assert!(
            self.certificates.contains_key(&new_fingerprint),
            "add_certificate must store the new certificate"
        );
        debug_assert_eq!(
            self.certificates.len(),
            certificates_before + 1,
            "add_certificate must grow the store by exactly one"
        );
        debug_assert!(
            cert_to_add.names.iter().all(|name| {
                self.name_fingerprint_idx
                    .get(name)
                    .is_some_and(|fps| fps.iter().any(|(fp, _)| *fp == new_fingerprint))
            }),
            "every name of the added cert must be indexed to its fingerprint"
        );

        trace!("{} {:#?}", log_module_context!(), self);

        Ok(cert_to_add.fingerprint)
    }

    /// Delete a certificate from the resolver. May fail if there is no alternative for
    // a domain name
    pub fn remove_certificate(
        &mut self,
        fingerprint: &Fingerprint,
    ) -> Result<(), CertificateResolverError> {
        // Snapshot the store size so the postcondition can assert that a
        // present cert drops the count by exactly one and an absent one is a
        // no-op. Ungated `let`: read only inside the debug_asserts below, so
        // it compiles in release and the optimizer drops it.
        let certificates_before = self.certificates.len();
        let was_present = self.certificates.contains_key(fingerprint);
        #[cfg(debug_assertions)]
        let removed_names = self
            .certificates
            .get(fingerprint)
            .map(|certificate| certificate.names.to_owned());
        let removed = self.remove_stored_certificate(fingerprint);
        if removed {
            // Postconditions on the present-cert path: the fingerprint is
            // truly gone, the store shrank by exactly one, and no name still
            // points at the removed fingerprint in the index (a leftover would
            // let `resolve` hand back a fingerprint with no backing cert).
            debug_assert!(
                !self.certificates.contains_key(fingerprint),
                "remove_certificate must evict the fingerprint"
            );
            debug_assert_eq!(
                self.certificates.len(),
                certificates_before - 1,
                "removing a present cert must shrink the store by exactly one"
            );
            #[cfg(debug_assertions)]
            debug_assert!(
                removed_names
                    .as_ref()
                    .is_some_and(|names| names.iter().all(|name| {
                        self.name_fingerprint_idx
                            .get(name)
                            .is_none_or(|fingerprints| {
                                fingerprints.iter().all(|(stored, _)| stored != fingerprint)
                            })
                    })),
                "no name may still index the removed fingerprint"
            );
        } else {
            // Absent-cert path is a pure no-op: the store size is unchanged.
            debug_assert!(
                !was_present,
                "the absent-cert branch must only run when the fingerprint was not stored"
            );
            debug_assert_eq!(
                self.certificates.len(),
                certificates_before,
                "removing an absent cert must not change the store"
            );
        }
        trace!("{} {:#?}", log_module_context!(), self);

        Ok(())
    }

    /// Validate the complete replacement before changing any resolver state,
    /// then update the indexes.
    /// A byte-for-byte effective retry keeps the existing wrapper in place so
    /// it also preserves name-index ordering.
    pub fn replace_certificate(
        &mut self,
        replace: &ReplaceCertificate,
    ) -> Result<Fingerprint, CertificateResolverError> {
        let add = AddCertificate {
            address: replace.address.to_owned(),
            certificate: replace.new_certificate.to_owned(),
            expired_at: replace.new_expired_at.to_owned(),
        };
        let new_cert = build_validated_certificate(&add)?;
        let new_fingerprint = new_cert.fingerprint.to_owned();
        // `ConfigState` rejects an invalid hexadecimal old fingerprint before
        // dispatching to a worker. Direct users of this public resolver method
        // historically received `Ok(new_fingerprint)` after the replacement
        // was stored, with a warning that the old entry could not be removed.
        // Parse before mutation, but preserve that public 2.3.x contract and
        // the existing `CertificateResolverError` variant set.
        let old_fingerprint = Fingerprint::from_str(&replace.old_fingerprint);
        let new_material_already_stored =
            self.certificates
                .get(&new_fingerprint)
                .is_some_and(|stored| {
                    stored.material_digest == new_cert.material_digest
                        && stored.expiration == new_cert.expiration
                });

        if old_fingerprint
            .as_ref()
            .is_ok_and(|old| old == &new_fingerprint)
            && new_material_already_stored
        {
            return Ok(new_fingerprint);
        }

        if !new_material_already_stored {
            self.remove_stored_certificate(&new_fingerprint);
            self.insert_validated_certificate(new_cert);
        }
        if let Ok(old_fingerprint) = old_fingerprint.as_ref()
            && old_fingerprint != &new_fingerprint
        {
            self.remove_stored_certificate(old_fingerprint);
        }

        debug_assert!(
            self.certificates.contains_key(&new_fingerprint),
            "replace_certificate must leave the replacement stored"
        );
        debug_assert!(
            old_fingerprint.as_ref().is_err()
                || old_fingerprint.as_ref().is_ok_and(|old| {
                    old == &new_fingerprint || !self.certificates.contains_key(old)
                }),
            "replace_certificate must remove a distinct old fingerprint"
        );

        if let Err(error) = old_fingerprint {
            warn!(
                "{} new certificate stored but could not remove old one: \
                 failed to parse old fingerprint, {}",
                log_module_context!(),
                error
            );
        }

        Ok(new_fingerprint)
    }

    /// return all fingerprints that are available for these domain names,
    /// provided at least one name is given
    #[cfg(test)]
    fn find_certificates_by_names(
        &self,
        names: &HashSet<String>,
    ) -> Result<HashSet<Fingerprint>, CertificateResolverError> {
        let mut fingerprints = HashSet::new();
        for name in names {
            if let Some(fprints) = self.name_fingerprint_idx.get(name) {
                fprints.iter().for_each(|fingerprint| {
                    fingerprints.insert(fingerprint.to_owned().0);
                });
            }
        }

        Ok(fingerprints)
    }

    /// return the hashset of subjects that the certificate is able to handle.
    /// the certificate must be already persisted for this check
    #[cfg(test)]
    fn certificate_names(
        &self,
        fingerprint: &Fingerprint,
    ) -> Result<HashSet<String>, CertificateResolverError> {
        if let Some(cert) = self.certificates.get(fingerprint) {
            return Ok(cert.names.iter().cloned().collect());
        }
        Ok(HashSet::new())
    }

    pub fn domain_lookup(
        &self,
        domain: &[u8],
        accept_wildcard: bool,
    ) -> Option<&KeyValue<Key, Fingerprint>> {
        self.domains.domain_lookup(domain, accept_wildcard)
    }

    /// Resolve the SAN set Sōzu would serve for `domain` (the same trie
    /// lookup rustls uses, wildcard-aware via `domain_lookup`). Returns the
    /// certificate's `names` exactly as stored — wildcards retain their
    /// leading `*.` so the caller can apply RFC 6125 §6.4.3 matching. `None`
    /// when no cert covers `domain` (rustls would fall back to
    /// `DEFAULT_CERTIFICATES`).
    ///
    /// Mirrors `MutexCertificateResolver::resolve` minus the rustls glue, so
    /// the SAN snapshot taken at handshake matches the certificate the peer
    /// actually validated (RFC 7540 §9.1.1 / RFC 9113 §9.1.1 connection
    /// reuse).
    pub fn names_for_sni(&self, domain: &[u8]) -> Option<Vec<String>> {
        let (_, fingerprint) = self.domain_lookup(domain, true)?;
        self.certificates
            .get(fingerprint)
            .map(|cert| cert.names.clone())
    }
}

// -----------------------------------------------------------------------------
// MutexWrappedCertificateResolver struct

#[derive(Default)]
pub struct MutexCertificateResolver(pub Mutex<CertificateResolver>);

impl ResolvesServerCert for MutexCertificateResolver {
    fn resolve(&self, client_hello: ClientHello) -> Option<Arc<CertifiedKey>> {
        let server_name = client_hello.server_name();
        let sigschemes = client_hello.signature_schemes();

        let Some(name) = server_name else {
            error!(
                "{} cannot look up certificate: no SNI from session",
                log_module_context!()
            );
            return None;
        };
        trace!(
            "{} trying to resolve certificate with name_bytes={} signature_schemes_count={}",
            log_module_context!(),
            name.len(),
            sigschemes.len()
        );
        // Every other site uses blocking `lock()`, and silently falling
        // back to `DEFAULT_CERTIFICATES` on lock
        // contention is an attacker-detectable mismatch (different
        // chain → different fingerprint) and a footgun the moment
        // multi-threading enters the worker. Block here. Lock-poisoning
        // (panic-while-holding) is mapped to the same default-cert
        // fallback the previous `try_lock` Err arm produced — preserves
        // the existing observable behaviour for that one corner case
        // without inventing a new failure mode.
        let resolver = match self.0.lock() {
            Ok(guard) => guard,
            Err(_poisoned) => {
                error!(
                    "{} cert resolver mutex poisoned, returning default cert",
                    log_module_context!()
                );
                return DEFAULT_CERTIFICATES.for_client(sigschemes);
            }
        };
        if let Some((_, fingerprint)) = resolver.domains.domain_lookup(name.as_bytes(), true) {
            trace!(
                "{} looking for certificate with name_bytes={} fingerprint_bytes={}",
                log_module_context!(),
                name.len(),
                fingerprint.0.len()
            );

            // Strict-binding invariant: when the SNI trie resolves a name to a
            // fingerprint, the served cert is exactly the one stored under
            // that fingerprint — never a substitute. This guards cert
            // SELECTION (our own store consistency), not the peer-supplied SNI
            // itself, so a `debug_assert` is correct here (a violation is a
            // resolver bug, not hostile traffic). The cert may legitimately be
            // `None` if the trie still indexes a fingerprint whose cert was
            // concurrently removed; we only assert the positive case.
            let cert = resolver
                .certificates
                .get(fingerprint)
                .map(|cert| cert.inner.clone());
            debug_assert!(
                cert.is_none()
                    || resolver
                        .certificates
                        .get(fingerprint)
                        .is_some_and(|stored| Arc::ptr_eq(&stored.inner, cert.as_ref().unwrap())),
                "resolved certificate must be the one stored under the looked-up fingerprint"
            );

            trace!(
                "{} certificate lookup fingerprint_bytes={} found={}",
                log_module_context!(),
                fingerprint.0.len(),
                cert.is_some()
            );
            return cert;
        }
        drop(resolver);

        // error!("could not look up a certificate for server name '{}'", name);
        // This certificate is used for TLS tunneling with another TLS termination endpoint
        // Note that this is unsafe and you should provide a valid certificate
        debug!(
            "{} default certificate is used for name_bytes={}",
            log_module_context!(),
            name.len()
        );
        incr!(names::tls::DEFAULT_CERT_USED);
        DEFAULT_CERTIFICATES.for_client(sigschemes)
    }
}

impl MutexCertificateResolver {
    /// Snapshot of the SAN set Sōzu would serve for `domain`. Acquires the
    /// resolver lock once. Returns `None` when the underlying mutex is
    /// poisoned — the caller is expected to treat poison the same as
    /// "default cert served" (legacy fallback), mirroring `resolve`'s
    /// own poison handling at the rustls hot path.
    pub fn names_for_sni(&self, domain: &[u8]) -> Option<Vec<String>> {
        match self.0.lock() {
            Ok(guard) => guard.names_for_sni(domain),
            Err(_poisoned) => {
                error!(
                    "{} cert resolver mutex poisoned, treating as no SAN match",
                    log_module_context!()
                );
                None
            }
        }
    }
}

impl fmt::Debug for MutexCertificateResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MutexWrappedCertificateResolver")
    }
}

// -----------------------------------------------------------------------------
// Unit tests

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        error::Error,
        io::Cursor,
        sync::Arc,
        time::{Duration, SystemTime},
    };

    // use rand::{seq::SliceRandom, thread_rng};
    use sozu_command::proto::command::{
        AddCertificate, CertificateAndKey, ReplaceCertificate, SocketAddress,
    };

    use super::{
        CertificateResolver, CertificateResolverError, CertifiedKeyWrapper,
        MutexCertificateResolver, build_validated_certificate,
    };

    fn drive_client_hello(resolver: Arc<MutexCertificateResolver>, server_name: String) {
        let provider = Arc::new(crate::crypto::default_provider());
        let server_config = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("test server provider must support TLS 1.3")
            .with_no_client_auth()
            .with_cert_resolver(resolver);
        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("test client provider must support TLS 1.3")
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let server_name = rustls::pki_types::ServerName::try_from(server_name)
            .expect("test SNI must be a valid DNS name");
        let mut client = rustls::ClientConnection::new(Arc::new(client_config), server_name)
            .expect("test client connection must initialize");
        let mut server = rustls::ServerConnection::new(Arc::new(server_config))
            .expect("test server connection must initialize");

        let mut client_hello = Vec::new();
        client
            .write_tls(&mut client_hello)
            .expect("test client hello must serialize");
        server
            .read_tls(&mut Cursor::new(client_hello))
            .expect("test server must read the client hello");
        server
            .process_new_packets()
            .expect("test server must process the client hello");
    }

    /// A certificate carrying a name the SNI route table cannot host must
    /// be rejected as a whole, BEFORE any resolver state is touched. On
    /// `main` such a name panicked inside `TrieNode::insert`; once the
    /// insert reports `InsertResult::Failed` gracefully, silently
    /// discarding the result would register the certificate while
    /// `domains` never learns the name -- a dead SNI route failing every
    /// handshake with no diagnostic on either side.
    #[test]
    fn add_certificate_rejects_a_name_the_route_table_cannot_host() {
        for name in ["sni-secret.example/", ".sni-secret.example"] {
            let mut resolver = CertificateResolver::default();
            let result = resolver.add_certificate(&AddCertificate {
                address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
                certificate: CertificateAndKey {
                    certificate: include_str!("../assets/certificate.pem").to_owned(),
                    key: include_str!("../assets/key.pem").to_owned(),
                    names: vec![(*name).to_owned()],
                    ..Default::default()
                },
                expired_at: None,
            });
            assert!(result.is_err(), "{name:?} must be rejected, not stored");
            assert!(
                resolver.certificates.is_empty(),
                "{name:?} was rejected but the certificate store was mutated",
            );
            assert!(
                resolver.name_fingerprint_idx.is_empty(),
                "{name:?} was rejected but the name index was mutated",
            );
            assert!(
                resolver.domains.is_empty(),
                "{name:?} was rejected but the SNI trie was mutated",
            );
        }
    }

    #[test]
    fn shared_preflight_rejects_a_certificate_with_a_mismatched_private_key() {
        let result = build_validated_certificate(&AddCertificate {
            address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
            certificate: CertificateAndKey {
                certificate: include_str!("../assets/tests/certificate-1y.pem").to_owned(),
                key: include_str!("../assets/tests/key-2y.pem").to_owned(),
                names: vec!["mismatch.example.com".to_owned()],
                ..Default::default()
            },
            expired_at: None,
        });

        assert!(
            matches!(result, Err(CertificateResolverError::InvalidPrivateKey(_))),
            "a mismatched certificate/private-key pair must be refused, got {result:?}"
        );
    }

    // Asserts on `trace!` output: gate on the same condition that compiles it in.
    #[cfg(any(debug_assertions, feature = "logs-trace"))]
    #[test]
    fn certificate_resolver_logs_redact_matching_sni_and_fingerprint() {
        const SNI_SECRET: &str = "resolver-sni-secret.example";

        let certificate = CertificateAndKey {
            certificate: include_str!("../assets/certificate.pem").to_owned(),
            key: include_str!("../assets/key.pem").to_owned(),
            names: vec![SNI_SECRET.to_owned()],
            ..Default::default()
        };
        let fingerprint = certificate
            .fingerprint()
            .expect("test certificate fingerprint must be computable")
            .to_string();
        let output = crate::capture_test_logs_at_level("trace", move || {
            let resolver = Arc::new(MutexCertificateResolver::default());
            resolver
                .0
                .lock()
                .expect("test resolver lock must be available")
                .add_certificate(&AddCertificate {
                    address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
                    certificate,
                    expired_at: None,
                })
                .expect("test certificate must load into the resolver");
            drive_client_hello(resolver, SNI_SECRET.to_owned());
        });

        assert!(
            !output.contains(SNI_SECRET),
            "TLS resolver logs leaked the matching SNI: {output}"
        );
        assert!(
            !output.contains(&fingerprint),
            "TLS resolver logs leaked the matching certificate fingerprint: {output}"
        );
        for metadata in [
            format!("name_bytes={}", SNI_SECRET.len()),
            "fingerprint_bytes=32".to_owned(),
        ] {
            assert!(
                output.contains(&metadata),
                "TLS resolver logs omitted bounded metadata {metadata}: {output}"
            );
        }
        assert!(
            output.len() <= 4096,
            "TLS resolver log capture is not bounded: {} bytes",
            output.len()
        );
    }

    // Asserts on `trace!` output: gate on the same condition that compiles it in.
    #[cfg(any(debug_assertions, feature = "logs-trace"))]
    #[test]
    fn certificate_resolver_logs_redact_fallback_sni() {
        const SNI_SECRET: &str = "fallback-sni-secret.example";

        let output = crate::capture_test_logs_at_level("trace", move || {
            drive_client_hello(
                Arc::new(MutexCertificateResolver::default()),
                SNI_SECRET.to_owned(),
            );
        });

        assert!(
            !output.contains(SNI_SECRET),
            "TLS resolver logs leaked the fallback SNI: {output}"
        );
        assert!(
            output.contains(&format!("name_bytes={}", SNI_SECRET.len())),
            "TLS resolver fallback log omitted bounded SNI metadata: {output}"
        );
        assert!(
            output.len() <= 2048,
            "TLS resolver fallback log capture is not bounded: {} bytes",
            output.len()
        );
    }

    #[test]
    fn certificate_resolver_poison_logs_are_bounded() {
        const SNI_SECRET: &str = "poison-sni-secret.example";
        const QUERY_SECRET: &str = "POISON_QUERY_SECRET_SENTINEL";

        let query = format!("{QUERY_SECRET}{}", "x".repeat(4096));
        let output = crate::capture_test_logs_at_level("trace", move || {
            let resolver = Arc::new(MutexCertificateResolver::default());
            let poison_target = resolver.clone();
            assert!(
                std::thread::spawn(move || {
                    let _guard = poison_target
                        .0
                        .lock()
                        .expect("test resolver lock must initially be available");
                    panic!("intentionally poison the test resolver lock");
                })
                .join()
                .is_err(),
                "test poison thread must panic"
            );

            drive_client_hello(resolver.clone(), SNI_SECRET.to_owned());
            assert!(resolver.names_for_sni(query.as_bytes()).is_none());
        });

        assert!(
            !output.contains(SNI_SECRET),
            "TLS resolver poison log leaked the handshake SNI: {output}"
        );
        assert!(
            !output.contains(QUERY_SECRET),
            "TLS resolver poison log leaked the 4 KiB direct query: {output}"
        );
        assert!(
            output.len() <= 2048,
            "TLS resolver poison log capture is not bounded: {} bytes",
            output.len()
        );
    }

    #[test]
    fn certified_key_wrapper_debug_redacts_runtime_certificate_material() {
        const NAME_SECRET: &str = "CERTIFIED_KEY_NAME_SECRET_SENTINEL";

        let add = AddCertificate {
            address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
            certificate: CertificateAndKey {
                certificate: include_str!("../assets/certificate.pem").to_owned(),
                key: include_str!("../assets/key.pem").to_owned(),
                names: vec![format!("{NAME_SECRET}{}", "x".repeat(4096))],
                ..Default::default()
            },
            expired_at: None,
        };
        let certified_key =
            CertifiedKeyWrapper::try_from(&add).expect("test certificate must parse");
        let fingerprint = certified_key.fingerprint.to_string();
        let output = format!("{certified_key:?}");

        assert!(
            !output.contains(NAME_SECRET),
            "CertifiedKeyWrapper Debug leaked an overridden certificate name: {output}"
        );
        assert!(
            !output.contains(&fingerprint),
            "CertifiedKeyWrapper Debug leaked the certificate fingerprint: {output}"
        );
        assert!(
            output.contains("fingerprint_bytes: 32"),
            "CertifiedKeyWrapper Debug omitted bounded fingerprint metadata: {output}"
        );
        assert!(
            output.contains("[redacted]"),
            "CertifiedKeyWrapper Debug must make certificate redaction explicit: {output}"
        );
        assert!(
            output.len() <= 1024,
            "CertifiedKeyWrapper Debug output is not bounded: {} bytes",
            output.len()
        );
    }

    #[test]
    fn certificate_resolver_debug_redacts_indexed_names() {
        const NAME_SECRET: &str = "CERTIFICATE_RESOLVER_NAME_SECRET_SENTINEL";

        let mut resolver = CertificateResolver::default();
        resolver
            .add_certificate(&AddCertificate {
                address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
                certificate: CertificateAndKey {
                    certificate: include_str!("../assets/certificate.pem").to_owned(),
                    key: include_str!("../assets/key.pem").to_owned(),
                    // Below `MAX_HOSTNAME_LENGTH` so the name passes the
                    // add-time validation and reaches the Debug formatting
                    // under test; the redaction property is
                    // length-independent.
                    names: vec![format!("{NAME_SECRET}{}", "x".repeat(2048))],
                    ..Default::default()
                },
                expired_at: None,
            })
            .expect("test certificate must load into the resolver");
        let output = format!("{resolver:?}");

        assert!(
            !output.contains(NAME_SECRET),
            "CertificateResolver Debug leaked an indexed certificate name: {output}"
        );
        assert!(
            output.len() <= 1024,
            "CertificateResolver Debug output is not bounded: {} bytes",
            output.len()
        );
    }

    #[test]
    fn lifecycle() -> Result<(), Box<dyn Error + Send + Sync>> {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();
        let certificate_and_key = CertificateAndKey {
            certificate: String::from(include_str!("../assets/certificate.pem")),
            key: String::from(include_str!("../assets/key.pem")),
            ..Default::default()
        };

        let fingerprint = resolver
            .add_certificate(&AddCertificate {
                address,
                certificate: certificate_and_key,
                expired_at: None,
            })
            .expect("could not add certificate");

        if resolver.get_certificate(&fingerprint).is_none() {
            return Err("failed to retrieve certificate".into());
        }

        // get the names to try and retrieve the certificate AFTER it is supposed to be removed
        let names = resolver.certificate_names(&fingerprint)?;

        if let Err(err) = resolver.remove_certificate(&fingerprint) {
            return Err(format!("the certificate was not removed, {err}").into());
        }

        if resolver.get_certificate(&fingerprint).is_some() {
            return Err("We have retrieved the certificate that should be deleted".into());
        }

        if !resolver.find_certificates_by_names(&names)?.is_empty() {
            return Err(
                "The certificate should be deleted but one of its names is in the index".into(),
            );
        }

        Ok(())
    }

    #[test]
    fn name_override() -> Result<(), Box<dyn Error + Send + Sync>> {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();
        let certificate_and_key = CertificateAndKey {
            certificate: String::from(include_str!("../assets/certificate.pem")),
            key: String::from(include_str!("../assets/key.pem")),
            names: vec!["localhost".into(), "lolcatho.st".into()],
            ..Default::default()
        };

        let fingerprint = resolver.add_certificate(&AddCertificate {
            address,
            certificate: certificate_and_key,
            expired_at: None,
        })?;

        if resolver.get_certificate(&fingerprint).is_none() {
            return Err("failed to retrieve certificate".into());
        }

        let mut lolcat = HashSet::new();
        lolcat.insert(String::from("lolcatho.st"));
        if resolver.find_certificates_by_names(&lolcat)?.is_empty()
            || resolver.get_certificate(&fingerprint).is_none()
        {
            return Err("failed to retrieve certificate with custom names".into());
        }

        if let Err(err) = resolver.remove_certificate(&fingerprint) {
            return Err(format!("the certificate could not be removed, {err}").into());
        }

        let names = resolver.certificate_names(&fingerprint)?;
        if !resolver.find_certificates_by_names(&names)?.is_empty()
            && resolver.get_certificate(&fingerprint).is_some()
        {
            return Err("We have retrieved the certificate that should be deleted".into());
        }

        Ok(())
    }

    #[test]
    fn keep_resolving_with_wildcard() -> Result<(), Box<dyn Error + Send + Sync>> {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();

        // ---------------------------------------------------------------------
        // load the wildcard certificate,  expiring in 3 years
        let wildcard_example_org = CertificateAndKey {
            certificate: String::from(include_str!("../assets/tests/certificate-3.pem")),
            key: String::from(include_str!("../assets/tests/key.pem")),
            ..Default::default()
        };

        let wildcard_example_org_fingerprint = resolver.add_certificate(&AddCertificate {
            address,
            certificate: wildcard_example_org,
            expired_at: Some(
                (SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?
                    + Duration::from_secs(365 * 24 * 3600))
                .as_secs() as i64,
            ),
        })?;

        if resolver
            .get_certificate(&wildcard_example_org_fingerprint)
            .is_none()
        {
            return Err("could not load the 2-year-valid certificate".into());
        }

        // ---------------------------------------------------------------------
        // try loading the ordinary certificate, expiring in 2 years
        // this one has two names: example.org and www.example.org
        let www_example_org = CertificateAndKey {
            certificate: String::from(include_str!("../assets/tests/certificate-2.pem")),
            key: String::from(include_str!("../assets/tests/key.pem")),
            ..Default::default()
        };

        let www_example_org_fingerprint = resolver.add_certificate(&AddCertificate {
            address,
            certificate: www_example_org,
            expired_at: Some(
                (SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?
                    + Duration::from_secs(2 * 365 * 24 * 3600))
                .as_secs() as i64,
            ),
        })?;

        let www_example_org = resolver
            .domain_lookup("www.example.org".as_bytes(), true)
            .expect("there should be a www.example.org cert");
        assert_eq!(www_example_org.1, www_example_org_fingerprint);

        let test_example_org = resolver
            .domain_lookup("test.example.org".as_bytes(), true)
            .expect("there should be a test.example.org cert");
        assert_eq!(test_example_org.1, wildcard_example_org_fingerprint);

        let example_org = resolver
            .domain_lookup("example.org".as_bytes(), true)
            .expect("there should be a example.org cert");
        assert_eq!(example_org.1, www_example_org_fingerprint);

        // check that when removing the www.example.org certificate
        // the resolver falls back on the wildcard
        resolver
            .remove_certificate(&www_example_org_fingerprint)
            .expect("should be able to remove the 2-year certificate");

        let should_be_wildcard_fingerprint = resolver
            .domain_lookup("www.example.org".as_bytes(), true)
            .expect("there should be a www.example.org cert");
        assert_eq!(
            should_be_wildcard_fingerprint.1,
            wildcard_example_org_fingerprint
        );

        assert!(
            resolver
                .domain_lookup("example.org".as_bytes(), true)
                .is_none()
        );

        Ok(())
    }

    #[test]
    fn resolve_the_longer_lived_cert() -> Result<(), Box<dyn Error + Send + Sync>> {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();

        // ---------------------------------------------------------------------
        // load the 2-year valid certificate
        let certificate_and_key_2y = CertificateAndKey {
            certificate: String::from(include_str!("../assets/tests/certificate-2y.pem")),
            key: String::from(include_str!("../assets/tests/key-2y.pem")),
            ..Default::default()
        };

        let fingerprint_2y = resolver.add_certificate(&AddCertificate {
            address,
            certificate: certificate_and_key_2y,
            expired_at: None,
        })?;

        if resolver.get_certificate(&fingerprint_2y).is_none() {
            return Err("could not load the 2-year-valid certificate".into());
        }

        // ---------------------------------------------------------------------
        // try loading the 1-year valid certificate
        let certificate_and_key_1y = CertificateAndKey {
            certificate: String::from(include_str!("../assets/tests/certificate-1y.pem")),
            key: String::from(include_str!("../assets/tests/key-1y.pem")),
            ..Default::default()
        };

        let fingerprint_1y = resolver.add_certificate(&AddCertificate {
            address,
            certificate: certificate_and_key_1y,
            ..Default::default()
        })?;

        let localhost_cert = resolver
            .domain_lookup("localhost".as_bytes(), true)
            .expect("there should be a localhost cert");

        assert_eq!(localhost_cert.1, fingerprint_2y);

        // check that when removing the longer-lived certificate,
        // the resolver falls back on the shorter-lived one

        resolver
            .remove_certificate(&fingerprint_2y)
            .expect("should be able to remove the 2-year certificate");

        let localhost_cert = resolver
            .domain_lookup("localhost".as_bytes(), true)
            .expect("there should be a localhost cert");

        assert_eq!(localhost_cert.1, fingerprint_1y);

        Ok(())
    }

    #[test]
    fn expiration_override() -> Result<(), Box<dyn Error + Send + Sync>> {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();

        // ---------------------------------------------------------------------
        // load first certificate
        let certificate_and_key_1y = CertificateAndKey {
            certificate: String::from(include_str!("../assets/tests/certificate-1y.pem")),
            key: String::from(include_str!("../assets/tests/key-1y.pem")),
            ..Default::default()
        };

        let fingerprint_1y_overriden = resolver.add_certificate(&AddCertificate {
            address,
            certificate: certificate_and_key_1y,
            expired_at: Some(
                (SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?
                    + Duration::from_secs(3 * 365 * 24 * 3600))
                .as_secs() as i64,
            ),
        })?;

        if resolver
            .get_certificate(&fingerprint_1y_overriden)
            .is_none()
        {
            return Err("failed to retrieve certificate".into());
        }

        // ---------------------------------------------------------------------
        // load second certificate
        let certificate_and_key_2y = CertificateAndKey {
            certificate: String::from(include_str!("../assets/tests/certificate-2y.pem")),
            key: String::from(include_str!("../assets/tests/key-2y.pem")),
            ..Default::default()
        };

        let fingerprint_2y = resolver.add_certificate(&AddCertificate {
            address,
            certificate: certificate_and_key_2y,
            expired_at: None,
        })?;

        let localhost_cert = resolver
            .domain_lookup("localhost".as_bytes(), true)
            .expect("there should be a localhost cert");

        assert_eq!(localhost_cert.1, fingerprint_1y_overriden);

        // check that when removing the overriden certificate,
        // the resolver falls back on the other one

        resolver
            .remove_certificate(&fingerprint_1y_overriden)
            .expect("should be able to remove the 1-year (3-year-overriden) certificate");

        let localhost_cert = resolver
            .domain_lookup("localhost".as_bytes(), true)
            .expect("there should be a localhost cert");

        assert_eq!(localhost_cert.1, fingerprint_2y);

        Ok(())
    }

    /// Verify that `replace_certificate` adds the new cert before removing
    /// the old one, so lookup always returns a valid certificate.
    #[test]
    fn replace_certificate_add_before_remove() -> Result<(), Box<dyn Error + Send + Sync>> {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();

        // add the initial (1-year) certificate
        let cert_1y = CertificateAndKey {
            certificate: String::from(include_str!("../assets/tests/certificate-1y.pem")),
            key: String::from(include_str!("../assets/tests/key-1y.pem")),
            ..Default::default()
        };

        let fingerprint_1y = resolver.add_certificate(&AddCertificate {
            address,
            certificate: cert_1y,
            expired_at: None,
        })?;

        // sanity: the 1y cert is resolvable
        assert!(
            resolver
                .domain_lookup("localhost".as_bytes(), true)
                .is_some(),
            "initial certificate should be resolvable"
        );

        // replace with the 2-year certificate
        let cert_2y = CertificateAndKey {
            certificate: String::from(include_str!("../assets/tests/certificate-2y.pem")),
            key: String::from(include_str!("../assets/tests/key-2y.pem")),
            ..Default::default()
        };

        let new_fingerprint = resolver.replace_certificate(&ReplaceCertificate {
            address,
            new_certificate: cert_2y,
            old_fingerprint: fingerprint_1y.to_string(),
            new_expired_at: None,
        })?;

        // the old certificate should be gone
        assert!(
            resolver.get_certificate(&fingerprint_1y).is_none(),
            "old certificate should have been removed"
        );

        // the new certificate should be present and resolvable
        assert!(
            resolver.get_certificate(&new_fingerprint).is_some(),
            "new certificate should be present"
        );
        let resolved = resolver
            .domain_lookup("localhost".as_bytes(), true)
            .expect("a certificate should resolve for localhost");
        assert_eq!(
            resolved.1, new_fingerprint,
            "resolved certificate should be the replacement"
        );

        Ok(())
    }

    /// Direct resolver callers historically receive success when the old
    /// fingerprint is malformed: the validated replacement is stored, the
    /// unaddressable old entry is retained, and the cleanup failure is logged.
    /// `ConfigState` rejects this input before worker dispatch, but the public
    /// resolver API must retain its 2.3.x behavior.
    #[test]
    fn replace_certificate_with_invalid_old_fingerprint_keeps_compatibility()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();
        let old_fingerprint = resolver.add_certificate(&AddCertificate {
            address,
            certificate: CertificateAndKey {
                certificate: include_str!("../assets/tests/certificate-1y.pem").to_owned(),
                key: include_str!("../assets/tests/key-1y.pem").to_owned(),
                ..Default::default()
            },
            expired_at: None,
        })?;

        let new_fingerprint = resolver.replace_certificate(&ReplaceCertificate {
            address,
            new_certificate: CertificateAndKey {
                certificate: include_str!("../assets/tests/certificate-2y.pem").to_owned(),
                key: include_str!("../assets/tests/key-2y.pem").to_owned(),
                ..Default::default()
            },
            old_fingerprint: "not-a-hex-fingerprint".to_owned(),
            new_expired_at: None,
        })?;

        assert!(resolver.certificates.contains_key(&old_fingerprint));
        assert!(resolver.certificates.contains_key(&new_fingerprint));

        Ok(())
    }

    /// When `ReplaceCertificate` carries the same certificate / fingerprint
    /// as the existing entry, the previous implementation called
    /// `add_certificate` (which early-returns on duplicate fingerprint
    /// without inserting) and then unconditionally removed the old
    /// fingerprint — i.e. the *current* entry — leaving the resolver
    /// without a certificate for that name. The fix short-circuits the
    /// idempotent case and keeps the existing entry in place. An
    /// idempotent ACME / operator retry must therefore still resolve.
    #[test]
    fn replace_certificate_with_same_fingerprint_is_noop()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();

        let cert = CertificateAndKey {
            certificate: String::from(include_str!("../assets/tests/certificate-1y.pem")),
            key: String::from(include_str!("../assets/tests/key-1y.pem")),
            ..Default::default()
        };

        let initial_fingerprint = resolver.add_certificate(&AddCertificate {
            address,
            certificate: cert.clone(),
            expired_at: None,
        })?;

        // Replace with the SAME PEM/key — identical fingerprint expected.
        let returned_fingerprint = resolver.replace_certificate(&ReplaceCertificate {
            address,
            new_certificate: cert,
            old_fingerprint: initial_fingerprint.to_string(),
            new_expired_at: None,
        })?;

        assert_eq!(
            returned_fingerprint, initial_fingerprint,
            "idempotent replace should return the existing fingerprint"
        );

        assert!(
            resolver.get_certificate(&initial_fingerprint).is_some(),
            "idempotent replace must NOT delete the existing certificate"
        );

        let resolved = resolver
            .domain_lookup("localhost".as_bytes(), true)
            .expect("certificate should still resolve after idempotent replace");
        assert_eq!(
            resolved.1, initial_fingerprint,
            "resolver should still hand back the original fingerprint"
        );

        Ok(())
    }

    /// A strict retry must keep the exact stored wrapper and the stable
    /// tie-break between certificates that cover the same name with the same
    /// expiration. Rebuilding the wrapper is observably different even when
    /// the winner happens to stay the same after the stable index sort.
    #[test]
    fn strict_same_fingerprint_retry_preserves_tie_break_and_wrapper()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();
        let shared_expiration = 2_000_000_000;

        let other_certificate = CertificateAndKey {
            certificate: include_str!("../assets/tests/certificate-2y.pem").to_owned(),
            key: include_str!("../assets/tests/key-2y.pem").to_owned(),
            names: vec!["tie.example.com".to_owned()],
            ..Default::default()
        };
        resolver.add_certificate(&AddCertificate {
            address,
            certificate: other_certificate,
            expired_at: Some(shared_expiration),
        })?;

        let target_certificate = CertificateAndKey {
            certificate: include_str!("../assets/tests/certificate-1y.pem").to_owned(),
            key: include_str!("../assets/tests/key-1y.pem").to_owned(),
            names: vec!["tie.example.com".to_owned()],
            ..Default::default()
        };
        let target_fingerprint = resolver.add_certificate(&AddCertificate {
            address,
            certificate: target_certificate.to_owned(),
            expired_at: Some(shared_expiration),
        })?;

        let index_before = resolver.name_fingerprint_idx.to_owned();
        let domains_before = format!("{:?}", resolver.domains);
        let winner_before = resolver
            .domain_lookup(b"tie.example.com", true)
            .expect("the tied certificates must have a selected winner")
            .1
            .to_owned();
        let wrapper_before = resolver
            .certificates
            .get(&target_fingerprint)
            .expect("the target certificate must be stored")
            .inner
            .to_owned();

        let returned_fingerprint = resolver.replace_certificate(&ReplaceCertificate {
            address,
            new_certificate: target_certificate,
            old_fingerprint: target_fingerprint.to_string(),
            new_expired_at: Some(shared_expiration),
        })?;

        assert_eq!(returned_fingerprint, target_fingerprint);
        assert_eq!(winner_before, target_fingerprint);
        assert_eq!(resolver.name_fingerprint_idx, index_before);
        assert_eq!(format!("{:?}", resolver.domains), domains_before);
        assert_eq!(
            resolver
                .domain_lookup(b"tie.example.com", true)
                .expect("the strict retry must preserve the selected winner")
                .1,
            target_fingerprint,
        );
        assert!(Arc::ptr_eq(
            &wrapper_before,
            &resolver
                .certificates
                .get(&target_fingerprint)
                .expect("the strict retry must preserve the stored certificate")
                .inner,
        ));

        Ok(())
    }

    /// Verify that removing the last certificate for a domain cleans up
    /// the empty entry in `name_fingerprint_idx` (no memory leak).
    #[test]
    fn removal_cleans_up_empty_index_entries() -> Result<(), Box<dyn Error + Send + Sync>> {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();

        let cert = CertificateAndKey {
            certificate: String::from(include_str!("../assets/tests/certificate-1y.pem")),
            key: String::from(include_str!("../assets/tests/key-1y.pem")),
            ..Default::default()
        };

        let fingerprint = resolver.add_certificate(&AddCertificate {
            address,
            certificate: cert,
            expired_at: None,
        })?;

        // record the names associated with this cert
        let names = resolver.certificate_names(&fingerprint)?;
        assert!(
            !names.is_empty(),
            "certificate should have at least one name"
        );

        // verify index is populated
        for name in &names {
            assert!(
                resolver.name_fingerprint_idx.contains_key(name),
                "name_fingerprint_idx should contain '{name}' before removal"
            );
        }

        resolver.remove_certificate(&fingerprint)?;

        // after removal, all index entries for these names should be gone
        for name in &names {
            assert!(
                !resolver.name_fingerprint_idx.contains_key(name),
                "name_fingerprint_idx should not contain empty entry for '{name}' after removal"
            );
        }

        Ok(())
    }

    /// Many ACME clients (Certbot's `fullchain.pem`, lego, acme.sh) emit
    /// the leaf certificate at the START of the chain file. Without
    /// dedup, the resolver previously stored `[leaf, leaf, ...]` and
    /// the on-wire TLS handshake replayed the leaf twice — accepted by
    /// browsers but rejected by stricter validators (Node.js,
    /// `UNABLE_TO_VERIFY_LEAF_SIGNATURE`). The fix in
    /// `TryFrom<&AddCertificate> for CertifiedKeyWrapper` drops any
    /// chain entry whose DER bytes match the leaf. Closes #1135 / #1148.
    ///
    /// This test passes the SAME leaf PEM as both `certificate` and the
    /// sole `certificate_chain` entry (the `fullchain.pem` shape). The
    /// stored chain length must be `1` (leaf only), not `2`
    /// (`[leaf, leaf]`).
    #[test]
    fn certificate_chain_dedup_drops_duplicate_leaf() -> Result<(), Box<dyn Error + Send + Sync>> {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();

        let leaf_pem = String::from(include_str!("../assets/certificate.pem"));

        let cert_with_duplicated_leaf = CertificateAndKey {
            certificate: leaf_pem.clone(),
            certificate_chain: vec![leaf_pem],
            key: String::from(include_str!("../assets/key.pem")),
            ..Default::default()
        };

        let fingerprint = resolver.add_certificate(&AddCertificate {
            address,
            certificate: cert_with_duplicated_leaf,
            expired_at: None,
        })?;

        let stored = resolver
            .get_certificate(&fingerprint)
            .ok_or("resolver lost the certificate after add")?;

        assert_eq!(
            stored.inner.cert.len(),
            1,
            "expected dedup to drop the duplicate leaf, got chain of {} cert(s)",
            stored.inner.cert.len()
        );

        Ok(())
    }

    /// When an operator passes the entire `fullchain.pem` content as a
    /// SINGLE chain entry (one string containing multiple
    /// `-----BEGIN CERTIFICATE-----` blocks back-to-back), the previous
    /// code called `parse_pem` once on the multi-PEM string, which only
    /// consumes the first PEM block and silently drops the rest. The
    /// fix splits each chain entry through
    /// `split_certificate_chain` so multi-PEM strings fan out into one
    /// entry per CA before parsing.
    ///
    /// This test concatenates two PEM blocks into a single chain entry
    /// (the leaf duplicated, so dedup also kicks in). The stored chain
    /// must end up with length 1 — the leaf — proving (a) the multi-PEM
    /// entry was split correctly, (b) the duplicate leaf was dropped.
    #[test]
    fn certificate_chain_handles_multi_pem_single_entry() -> Result<(), Box<dyn Error + Send + Sync>>
    {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut resolver = CertificateResolver::default();

        let leaf_pem = String::from(include_str!("../assets/certificate.pem"));
        // Two PEM blocks concatenated into one string; both are the
        // leaf so dedup brings the result back to length 1.
        let multi_pem_chain_entry = format!("{leaf_pem}\n{leaf_pem}");

        let cert = CertificateAndKey {
            certificate: leaf_pem,
            certificate_chain: vec![multi_pem_chain_entry],
            key: String::from(include_str!("../assets/key.pem")),
            ..Default::default()
        };

        let fingerprint = resolver.add_certificate(&AddCertificate {
            address,
            certificate: cert,
            expired_at: None,
        })?;

        let stored = resolver
            .get_certificate(&fingerprint)
            .ok_or("resolver lost the certificate after add")?;

        // Without the split, `parse_pem` would only consume the first
        // PEM block and drop the second; with the split + dedup, both
        // get fanned out, both get recognised as the leaf, both get
        // dropped — leaving the original leaf at index 0 only.
        assert_eq!(
            stored.inner.cert.len(),
            1,
            "expected split + dedup to leave only the leaf, got chain of {} cert(s)",
            stored.inner.cert.len()
        );

        Ok(())
    }

    /// The SNI half of the same add/lookup case asymmetry, with the two
    /// sides swapped.
    ///
    /// RFC 4343 makes DNS names compare case-insensitively, and rustls
    /// hands `ResolvesServerCert::resolve` an SNI it has ALREADY
    /// lowercased: `rustls::server::hs::process_client_hello` stores
    /// `dns_name.to_lowercase_owned()` (rustls 0.23,
    /// `rustls-pki-types`' `DnsName::to_lowercase_owned` is an
    /// `to_ascii_lowercase`), and `ClientHello::server_name()` surfaces
    /// that field. The ADD side had no such normalisation: a SAN read off
    /// the X.509 (`crates/command/src/certificate.rs`'s
    /// `get_cn_and_san_attributes`) or an operator-supplied `names`
    /// override went into the SNI trie and the name index verbatim.
    ///
    /// So a certificate carrying `MiXeD.Example.COM` was reachable by no
    /// SNI at all — every handshake for that name fell through to the
    /// `DEFAULT_CERTIFICATES` arm of `MutexCertificateResolver::resolve`,
    /// which also increments `names::tls::DEFAULT_CERT_USED`, while the
    /// certificate stayed recorded and queryable.
    ///
    /// To SEE THIS RED: in `CertifiedKeyWrapper::try_from`, delete the
    /// `let overriding_names: Vec<String> = overriding_names …` rebind
    /// that maps `|mut name| { name.make_ascii_lowercase(); name }`, so
    /// the names reach the trie as written. The FIRST assertion below
    /// fails — `domain_lookup(b"mixed.example.com", true)` is `None`, so
    /// the test panics there and the later ones are never reached.
    #[test]
    fn a_mixed_case_certificate_name_resolves_for_the_lowercased_sni() {
        const MIXED: &str = "MiXeD.Example.COM";
        const LOWER: &str = "mixed.example.com";

        let mut resolver = CertificateResolver::default();
        let fingerprint = resolver
            .add_certificate(&AddCertificate {
                address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
                certificate: CertificateAndKey {
                    certificate: include_str!("../assets/certificate.pem").to_owned(),
                    key: include_str!("../assets/key.pem").to_owned(),
                    names: vec![MIXED.to_owned()],
                    ..Default::default()
                },
                expired_at: None,
            })
            .expect("the mixed-case certificate must load");

        assert!(
            resolver.domain_lookup(LOWER.as_bytes(), true).is_some(),
            "rustls only ever asks for the lowercased SNI, so that is the \
             only key the trie can usefully hold",
        );
        assert_eq!(
            resolver.names_for_sni(LOWER.as_bytes()),
            Some(vec![LOWER.to_owned()]),
            "the SAN snapshot feeding the H2 `:authority` binding must \
             carry the normalised name",
        );

        // Removal walks the certificate's stored names, so it stays
        // symmetric with the add path by construction: normalise once at
        // the single point where `names` is built and both verbs agree.
        resolver
            .remove_certificate(&fingerprint)
            .expect("the mixed-case certificate must be removable");
        assert!(
            resolver.domain_lookup(LOWER.as_bytes(), true).is_none(),
            "removing the certificate must retire its normalised trie key",
        );
    }

    /// A certificate name enters the SNI `TrieNode` verbatim, and that
    /// trie is the same `crates/proto/src/router/pattern_trie.rs` the HTTP router
    /// uses: a dot-separated label wrapped in `/.../` is compiled as a
    /// REGEX segment (`insert_recursive` -> `anchored_segment` ->
    /// `Regex::new`). So an operator `names` entry such as
    /// `/te.*/.example.com` bound ONE certificate to an open-ended class
    /// of SNI values -- measured on `c7ac070e`, that name was served for
    /// both `test.example.com` and `tenant.example.com`
    /// (sozu-proxy/sozu#1378). A name like `/.*/.example.com` is one
    /// character away from a plausible typo, and the certificate
    /// inventory an operator reads shows a SAN-shaped string while the
    /// trie holds a pattern.
    ///
    /// The validation that already existed could not catch it: it
    /// dry-runs every name into a scratch trie and asks only whether the
    /// name INSERTS, and a regex segment inserts perfectly well. The
    /// check therefore has to be on the name's BYTES, and it has to run
    /// in the same pre-mutation block as the `MAX_HOSTNAME_LENGTH` bound
    /// so nothing is half-registered. `/` cannot occur in a DNS name, so
    /// nothing legitimate is refused -- and the ordinary `*.` wildcard
    /// name, which the trie handles as a wildcard and not as a regex,
    /// still loads; the second half of this test pins that the guard was
    /// not widened into "refuse anything that is not a literal".
    ///
    /// This mirrors `validate_sni_pattern` (`crates/command/src/config.rs`),
    /// which already rejects `/` on every path into the TCP SNI route
    /// table; the certificate trie was the one SNI table left open.
    ///
    /// To SEE THIS RED: in `build_validated_certificate`'s pre-mutation
    /// dry-run, delete the `|| name.contains('/')` disjunct from the rejection
    /// condition. The certificate then loads and `expect_err` panics on the
    /// returned `Ok(fingerprint)`, so the test fails at its first statement.
    #[test]
    fn a_certificate_name_carrying_a_regex_segment_is_refused() {
        const REGEX_NAME: &str = "/te.*/.example.com";

        let mut resolver = CertificateResolver::default();
        let error = resolver
            .add_certificate(&AddCertificate {
                address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
                certificate: CertificateAndKey {
                    certificate: include_str!("../assets/certificate.pem").to_owned(),
                    key: include_str!("../assets/key.pem").to_owned(),
                    names: vec![REGEX_NAME.to_owned()],
                    ..Default::default()
                },
                expired_at: None,
            })
            .expect_err("a certificate name carrying a regex segment must be refused");

        assert!(
            matches!(&error, CertificateResolverError::InvalidName(name) if name == REGEX_NAME),
            "the refusal must be InvalidName, got {error:?}",
        );

        // Refused BEFORE any mutation, exactly like the
        // `MAX_HOSTNAME_LENGTH` bound it sits beside: no certificate
        // stored, no name indexed, and -- the point of the report -- no
        // open-ended class of SNI values bound in the trie.
        assert!(
            resolver.certificates.is_empty(),
            "a refused certificate must not be stored",
        );
        assert!(
            resolver.name_fingerprint_idx.is_empty(),
            "a refused certificate must not index any name",
        );
        for sni in ["test.example.com", "tenant.example.com", REGEX_NAME] {
            assert!(
                resolver.domain_lookup(sni.as_bytes(), true).is_none(),
                "a refused certificate name must bind no SNI, yet {sni} resolved",
            );
        }

        // The guard is on `/` alone. An ordinary wildcard SAN is not a
        // regex segment, still loads, and still serves its subtree.
        resolver
            .add_certificate(&AddCertificate {
                address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
                certificate: CertificateAndKey {
                    certificate: include_str!("../assets/certificate.pem").to_owned(),
                    key: include_str!("../assets/key.pem").to_owned(),
                    names: vec!["*.example.com".to_owned()],
                    ..Default::default()
                },
                expired_at: None,
            })
            .expect("a wildcard certificate name must still load");
        assert!(
            resolver
                .domain_lookup(b"tenant.example.com", true)
                .is_some(),
            "the wildcard certificate must still serve a subdomain",
        );
    }

    // -------------------------------------------------------------------------
    // Default certificate

    /// How a test handshake departs from the defaults: the cipher suites the
    /// server keeps (as a listener's `cipher_list` does), the signature
    /// schemes the client says it verifies, and the chain of the certificate.
    #[derive(Default)]
    struct Peers {
        server_suites: Option<fn(&rustls::SupportedCipherSuite) -> bool>,
        client_schemes: Option<fn(&rustls::SignatureScheme) -> bool>,
        chain: Vec<String>,
    }

    /// `AcceptAnyServerCertificate`, verifying only the schemes `.0` keeps.
    #[derive(Debug)]
    struct VerifyingSchemes(fn(&rustls::SignatureScheme) -> bool);

    impl rustls::client::danger::ServerCertVerifier for VerifyingSchemes {
        fn verify_server_cert(
            &self,
            end_entity: &rustls::pki_types::CertificateDer<'_>,
            intermediates: &[rustls::pki_types::CertificateDer<'_>],
            server_name: &rustls::pki_types::ServerName<'_>,
            ocsp_response: &[u8],
            now: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            crate::socket::rustls_read_tests::AcceptAnyServerCertificate.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                now,
            )
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            crate::socket::rustls_read_tests::AcceptAnyServerCertificate
                .verify_tls12_signature(message, cert, dss)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            crate::socket::rustls_read_tests::AcceptAnyServerCertificate
                .verify_tls13_signature(message, cert, dss)
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            let mut schemes = crate::socket::rustls_read_tests::AcceptAnyServerCertificate
                .supported_verify_schemes();
            schemes.retain(self.0);
            schemes
        }
    }

    /// The certificate rustls hands a client that offers `server_name`,
    /// after a complete in-memory handshake at `version`, for a resolver that
    /// holds the test certificate under `lolcatho.st` only.
    fn served_certificate(
        server_name: &str,
        version: &'static rustls::SupportedProtocolVersion,
    ) -> Vec<rustls::pki_types::CertificateDer<'static>> {
        handshake(server_name, version, &Peers::default()).unwrap_or_else(|error| {
            panic!("premise: the in-memory handshake for {server_name} must complete: {error}")
        })
    }

    /// `served_certificate` with `peers`, or the error that stopped the
    /// handshake.
    fn handshake(
        server_name: &str,
        version: &'static rustls::SupportedProtocolVersion,
        peers: &Peers,
    ) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>, rustls::Error> {
        use rustls::client::danger::ServerCertVerifier;

        let resolver = Arc::new(MutexCertificateResolver::default());
        resolver
            .0
            .lock()
            .expect("test resolver lock must be available")
            .add_certificate(&AddCertificate {
                address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
                certificate: CertificateAndKey {
                    certificate: include_str!("../assets/certificate.pem").to_owned(),
                    key: include_str!("../assets/key.pem").to_owned(),
                    names: vec!["lolcatho.st".to_owned()],
                    certificate_chain: peers.chain.to_owned(),
                    ..Default::default()
                },
                expired_at: None,
            })
            .expect("test certificate must load into the resolver");

        let provider = crate::crypto::default_provider();
        let mut server_provider = provider.clone();
        if let Some(keep) = peers.server_suites {
            server_provider.cipher_suites.retain(keep);
        }
        let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(server_provider))
            .with_protocol_versions(&[version])
            .expect("test server provider must support the version")
            .with_no_client_auth()
            .with_cert_resolver(resolver);
        let verifier: Arc<dyn ServerCertVerifier> = match peers.client_schemes {
            Some(keep) => Arc::new(VerifyingSchemes(keep)),
            None => Arc::new(crate::socket::rustls_read_tests::AcceptAnyServerCertificate),
        };
        let client_config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[version])
            .expect("test client provider must support the version")
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        let mut client = rustls::ClientConnection::new(
            Arc::new(client_config),
            rustls::pki_types::ServerName::try_from(server_name.to_owned())
                .expect("test SNI must be a valid DNS name"),
        )
        .expect("test client connection must initialize");
        let mut server = rustls::ServerConnection::new(Arc::new(server_config))
            .expect("test server connection must initialize");

        for _ in 0..16 {
            if !client.is_handshaking() && !server.is_handshaking() {
                break;
            }
            let mut wire = Vec::new();
            while client.wants_write() {
                client
                    .write_tls(&mut wire)
                    .expect("client flight must serialize");
            }
            let mut cursor = Cursor::new(wire);
            while (cursor.position() as usize) < cursor.get_ref().len() {
                server
                    .read_tls(&mut cursor)
                    .expect("server must read the client flight");
                server.process_new_packets()?;
            }
            let mut wire = Vec::new();
            while server.wants_write() {
                server
                    .write_tls(&mut wire)
                    .expect("server flight must serialize");
            }
            let mut cursor = Cursor::new(wire);
            while (cursor.position() as usize) < cursor.get_ref().len() {
                client
                    .read_tls(&mut cursor)
                    .expect("client must read the server flight");
                client.process_new_packets()?;
            }
        }
        if client.is_handshaking() || server.is_handshaking() {
            return Err(rustls::Error::General(format!(
                "the in-memory handshake for {server_name} did not complete"
            )));
        }
        Ok(client
            .peer_certificates()
            .expect("a completed handshake must carry the server's certificate")
            .iter()
            .map(|certificate| certificate.clone().into_owned())
            .collect())
    }

    fn der_of(pem: &str) -> Vec<rustls::pki_types::CertificateDer<'static>> {
        use rustls::pki_types::pem::PemObject;
        rustls::pki_types::CertificateDer::pem_slice_iter(pem.as_bytes())
            .collect::<Result<_, _>>()
            .expect("test PEM must parse")
    }

    /// A private key in the chain never reaches a client: the handshake gives the leaf
    /// and the intermediate, whatever the kind and the place of the other blocks, and
    /// also when one entry holds them all, as a state saved by 2.3.8 has it.
    ///
    /// TO SEE THIS RED: remove both the call to `without_other_blocks` in
    /// `split_certificate_chain_and_tell` (`crates/command/src/certificate.rs`) and the
    /// check of the label in `CertifiedKeyWrapper::try_from`. The client then gets the
    /// key in place of the intermediate.
    #[test]
    fn a_private_key_in_the_chain_is_not_sent_to_the_clients() {
        use base64::Engine;

        let generated = crate::crypto::generate_p256_pkcs8().expect("a throwaway key");
        let key = generated.secret_pkcs8_der();
        let block = |label: &str| {
            let body = base64::engine::general_purpose::STANDARD.encode(key);
            format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n")
        };
        let leaf = include_str!("../assets/certificate.pem");
        let intermediate = include_str!("../assets/tests/certificate-1y.pem");
        let expected: Vec<_> = [leaf, intermediate].into_iter().flat_map(der_of).collect();

        for label in [
            "PRIVATE KEY",
            "RSA PRIVATE KEY",
            "EC PRIVATE KEY",
            "ENCRYPTED PRIVATE KEY",
            "EC PARAMETERS",
            "TRUSTED CERTIFICATE",
        ] {
            let other = block(label);
            for chain in [
                vec![format!("{other}{intermediate}")],
                vec![format!("{leaf}{other}{intermediate}")],
                vec![other.to_owned(), intermediate.to_owned()],
                vec![format!("{intermediate}{other}")],
            ] {
                for version in [&rustls::version::TLS13, &rustls::version::TLS12] {
                    let peers = Peers {
                        chain: chain.to_owned(),
                        ..Default::default()
                    };
                    let served =
                        handshake("lolcatho.st", version, &peers).expect("the handshake completes");
                    assert!(
                        served
                            .iter()
                            .all(|sent| !sent.windows(key.len()).any(|bytes| bytes == key)),
                        "{version:?}: a {label} block was sent"
                    );
                    assert_eq!(served, expected, "{version:?}, {label}");
                }
            }
        }
    }

    /// A client whose SNI no certificate covers gets a certificate this
    /// process generated: not one of the files under `crates/lib/assets/`, whose
    /// private key is public in the repository, but a P-256 certificate for
    /// `DEFAULT_CERTIFICATE_NAME` alone. Pair assertion: the name the
    /// resolver does hold still gets its own certificate. Both TLS versions,
    /// because TLS 1.2 needs an ECDHE-ECDSA suite for this key.
    ///
    /// TO SEE THIS RED: build the `ecdsa` field of `DEFAULT_CERTIFICATES` as
    /// the old `DEFAULT_CERTIFICATE` was built, an `AddCertificate` of
    /// `include_str!("../assets/certificate.pem")`, `certificate_chain.pem`
    /// and `key.pem` passed to `build_validated_certificate`. The handshake
    /// then serves the embedded
    /// certificate alone (`certificate_chain.pem` repeats the leaf, which the
    /// chain deduplication drops), and the test fails on "TLSv1_3: an
    /// unknown name got a certificate embedded in the binary".
    #[test]
    fn a_name_no_certificate_covers_gets_a_certificate_this_process_generated() {
        let embedded: Vec<_> = [
            include_str!("../assets/certificate.pem"),
            include_str!("../assets/certificate_chain.pem"),
        ]
        .into_iter()
        .flat_map(der_of)
        .collect();
        assert!(
            super::prepare_default_certificate(),
            "the default certificate must be generated"
        );

        for version in [&rustls::version::TLS13, &rustls::version::TLS12] {
            let served = served_certificate("unknown.example", version);
            assert_eq!(
                served.len(),
                1,
                "{version:?}: the default certificate is served alone, without a chain"
            );
            assert!(
                !embedded.contains(&served[0]),
                "{version:?}: an unknown name got a certificate embedded in the binary"
            );
            let x509 = sozu_command::certificate::parse_x509(served[0].as_ref())
                .expect("the served certificate must parse");
            assert_eq!(
                sozu_command::certificate::get_cn_and_san_attributes(&x509),
                vec![super::DEFAULT_CERTIFICATE_NAME.to_owned()],
                "{version:?}: the default certificate names nothing but its reserved name"
            );
            assert_eq!(
                x509.public_key().algorithm.algorithm.to_id_string(),
                "1.2.840.10045.2.1",
                "{version:?}: the default certificate carries an EC public key"
            );

            let known = served_certificate("lolcatho.st", version);
            assert_eq!(
                known,
                der_of(include_str!("../assets/certificate.pem")),
                "{version:?}: a name the resolver holds must get its own certificate"
            );
        }
    }

    /// The key types this build generates a default certificate for: both,
    /// but RSA on *ring*, which cannot generate an RSA key.
    fn generated_kinds() -> Vec<super::DefaultKey> {
        let kinds: Vec<_> = [super::DefaultKey::EcdsaP256, super::DefaultKey::Rsa2048]
            .into_iter()
            .filter(|&kind| {
                kind == super::DefaultKey::EcdsaP256
                    || !cfg!(all(feature = "crypto-ring", not(feature = "fips")))
            })
            .collect();
        assert!(
            kinds.contains(&super::DefaultKey::EcdsaP256),
            "premise: every build generates the ECDSA default certificate"
        );
        kinds
    }

    /// The process's default certificate of type `kind`.
    fn process_default(kind: super::DefaultKey) -> Option<Arc<rustls::sign::CertifiedKey>> {
        match kind {
            super::DefaultKey::EcdsaP256 => super::DEFAULT_CERTIFICATES.ecdsa.clone(),
            super::DefaultKey::Rsa2048 => super::DEFAULT_CERTIFICATES.rsa.clone(),
        }
    }

    /// Two generations give two keys and two certificates, so two
    /// processes never share a default key, for each key type. The
    /// process's own default certificate is a third one. Pair assertion:
    /// *ring* generates no RSA key, and every other build does.
    ///
    /// TO SEE THIS RED: make `generate_p256_pkcs8` (`crates/proto/src/crypto.rs`)
    /// return the first key it generated on every later call (keep it in a
    /// `static OnceLock`). The test fails on "EcdsaP256: two generations
    /// shared a key". The same change to `generate_rsa_2048_pkcs8` fails it
    /// on "Rsa2048: two generations shared a key".
    #[test]
    fn every_generation_has_its_own_key() {
        let rsa_generated = super::generate_default_certificate(super::DefaultKey::Rsa2048)
            .map(|generated| generated.expect("an RSA generation the build offers must succeed"));
        assert_eq!(
            rsa_generated.is_some(),
            generated_kinds().contains(&super::DefaultKey::Rsa2048),
            "every build but ring generates an RSA default certificate"
        );

        for kind in generated_kinds() {
            let generate = || {
                super::generate_default_certificate(kind)
                    .expect("this build generates this key type")
                    .expect("generation")
            };
            let first = generate();
            let second = generate();
            let process = process_default(kind).unwrap_or_else(|| {
                panic!("{kind:?}: the process's default certificate must exist")
            });

            let spki = |certified: &rustls::sign::CertifiedKey| {
                certified
                    .key
                    .public_key()
                    .expect("every provider exposes the public key")
                    .as_ref()
                    .to_owned()
            };
            assert!(
                kind.subject_public_key(&spki(&first)).is_some(),
                "{kind:?}: a generation made a key of another type"
            );
            assert_ne!(
                spki(&first),
                spki(&second),
                "{kind:?}: two generations shared a key"
            );
            assert_ne!(
                spki(&first),
                spki(&process),
                "{kind:?}: a generation reused the process's key"
            );
            assert_ne!(
                first.cert, second.cert,
                "{kind:?}: two generations wrote the same certificate"
            );
            assert_eq!(
                first.cert.len(),
                1,
                "{kind:?}: a generation writes one certificate"
            );
        }
    }

    /// The certificate says nothing about the process that made it nor
    /// about when: fixed validity, serial taken from the key, subject and
    /// issuer the reserved name. It is a leaf for server authentication,
    /// and its self-signature verifies with the provider's own verifier for
    /// the scheme of its key type (ECDSA P-256 SHA-256, RSA PKCS #1 SHA-256),
    /// which proves rcgen signed the bytes it wrote, in the encoding X.509
    /// expects. Checked for each key type the build generates.
    ///
    /// TO SEE THIS RED: in `certify`, set `params.not_before` to the day the
    /// process starts (replace `rcgen::date_time_ymd(1970, 1, 1)` with
    /// today's date); the test fails on "EcdsaP256: not_before". Making
    /// `ProviderSigner::sign` sign `&message[1..]` fails it on "EcdsaP256:
    /// the self-signature must verify with the certificate's own key"
    /// instead.
    #[test]
    fn the_default_certificate_tells_nothing_about_the_process() {
        for kind in generated_kinds() {
            let certified = super::generate_default_certificate(kind)
                .expect("this build generates this key type")
                .expect("generation");
            let x509 = sozu_command::certificate::parse_x509(certified.cert[0].as_ref())
                .expect("the generated certificate must parse");

            assert_eq!(
                x509.validity().not_before.timestamp(),
                0,
                "{kind:?}: not_before"
            );
            assert_eq!(
                x509.validity().not_after.timestamp(),
                253_402_300_799,
                "{kind:?}: not_after must be 9999-12-31T23:59:59Z"
            );

            let spki = certified
                .key
                .public_key()
                .expect("every provider exposes the public key");
            let digest = <sha2::Sha256 as sha2::Digest>::digest(spki.as_ref());
            let mut serial = digest[..16].to_vec();
            serial[0] = (serial[0] & 0x7f) | 0x40;
            assert_eq!(x509.raw_serial(), serial.as_slice(), "{kind:?}: serial");

            let subject: Vec<&str> = x509
                .subject()
                .iter_common_name()
                .map(|cn| cn.as_str().expect("the common name is a string"))
                .collect();
            assert_eq!(
                subject,
                vec![super::DEFAULT_CERTIFICATE_NAME],
                "{kind:?}: subject"
            );
            assert_eq!(
                x509.issuer().as_raw(),
                x509.subject().as_raw(),
                "{kind:?}: the certificate is self-issued"
            );
            assert_eq!(
                x509.basic_constraints()
                    .expect("basic constraints must parse")
                    .map(|extension| extension.value.ca),
                Some(false),
                "{kind:?}: the certificate is not a certificate authority"
            );
            assert_eq!(
                x509.extended_key_usage()
                    .expect("extended key usage must parse")
                    .map(|extension| (extension.value.server_auth, extension.value.client_auth)),
                Some((true, false)),
                "{kind:?}: the certificate authenticates a server and nothing else"
            );
            assert_eq!(
                x509.key_usage()
                    .expect("key usage must parse")
                    .map(|extension| extension.value.digital_signature()),
                Some(true),
                "{kind:?}: the key signs handshakes"
            );

            let provider = crate::crypto::default_provider();
            let verifiers = provider
                .signature_verification_algorithms
                .mapping
                .iter()
                .find(|(scheme, _)| *scheme == kind.scheme())
                .map(|(_, algorithms)| *algorithms)
                .unwrap_or_else(|| panic!("every provider verifies {:?}", kind.scheme()));
            let public_key = x509.public_key().subject_public_key.data.as_ref();
            let signature = x509.signature_value.data.as_ref();
            assert!(
                verifiers.iter().any(|algorithm| algorithm
                    .verify_signature(public_key, x509.tbs_certificate.as_ref(), signature)
                    .is_ok()),
                "{kind:?}: the self-signature must verify with the certificate's own key"
            );
            assert!(
                verifiers.iter().all(|algorithm| algorithm
                    .verify_signature(public_key, &x509.tbs_certificate.as_ref()[1..], signature)
                    .is_err()),
                "{kind:?}: premise: the verifier refuses a signature over other bytes"
            );
        }
    }

    /// A handshake that cannot use an ECDSA key gets the RSA default
    /// certificate: TLS 1.2 on a listener whose `cipher_list` holds
    /// `ECDHE_RSA` suites only, and TLS 1.3 with a client that verifies RSA
    /// signatures only. Pair assertions: a handshake that can use ECDSA
    /// still gets the ECDSA one, a listener holding `ECDHE_ECDSA` suites
    /// only included, and on *ring*, which generates no RSA key, the two
    /// handshakes that need one fail as they did with the ECDSA certificate
    /// alone. Every certificate served names `DEFAULT_CERTIFICATE_NAME`
    /// alone, so the RSA one is not the RSA certificate of `crates/lib/assets/`.
    ///
    /// TO SEE THIS RED: make `DefaultCertificates::for_client` look at the
    /// ECDSA certificate only (drop `.chain(rsa)`). The test fails on
    /// "TLS 1.2, cipher_list ECDHE_RSA only: the handshake fails: peer is
    /// incompatible: NoCipherSuitesInCommon". Preferring the RSA one
    /// (`rsa.into_iter().chain(ecdsa)`) fails it on "TLS 1.2, default
    /// suites: public key algorithm".
    #[test]
    fn a_handshake_that_cannot_use_ecdsa_gets_the_rsa_default_certificate() {
        use rustls::CipherSuite::{
            TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256, TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256, TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384, TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        };
        const EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
        const RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";

        assert!(
            super::prepare_default_certificate(),
            "the default certificate must be generated"
        );
        let rsa = generated_kinds().contains(&super::DefaultKey::Rsa2048);
        assert_eq!(
            super::DEFAULT_CERTIFICATES.rsa.is_some(),
            rsa,
            "the process holds an RSA default certificate unless the build is ring"
        );

        let ecdhe_rsa_only = Peers {
            server_suites: Some(|suite| {
                matches!(
                    suite.suite(),
                    TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
                        | TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384
                        | TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256
                )
            }),
            ..Default::default()
        };
        let ecdhe_ecdsa_only = Peers {
            server_suites: Some(|suite| {
                matches!(
                    suite.suite(),
                    TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
                        | TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
                        | TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
                )
            }),
            ..Default::default()
        };
        let verifies_rsa_only = Peers {
            client_schemes: Some(|scheme| {
                matches!(
                    scheme,
                    rustls::SignatureScheme::RSA_PSS_SHA256
                        | rustls::SignatureScheme::RSA_PSS_SHA384
                        | rustls::SignatureScheme::RSA_PSS_SHA512
                        | rustls::SignatureScheme::RSA_PKCS1_SHA256
                        | rustls::SignatureScheme::RSA_PKCS1_SHA384
                        | rustls::SignatureScheme::RSA_PKCS1_SHA512
                )
            }),
            ..Default::default()
        };
        let rsa_or_failure = if rsa { Some(RSA_ENCRYPTION) } else { None };
        // (label, version, peers, public key algorithm served, None: the
        // handshake fails)
        let cases = [
            (
                "TLS 1.2, cipher_list ECDHE_RSA only",
                &rustls::version::TLS12,
                &ecdhe_rsa_only,
                rsa_or_failure,
            ),
            (
                "TLS 1.3, client verifying RSA only",
                &rustls::version::TLS13,
                &verifies_rsa_only,
                rsa_or_failure,
            ),
            (
                "TLS 1.2, cipher_list ECDHE_ECDSA only",
                &rustls::version::TLS12,
                &ecdhe_ecdsa_only,
                Some(EC_PUBLIC_KEY),
            ),
            (
                "TLS 1.2, default suites",
                &rustls::version::TLS12,
                &Peers::default(),
                Some(EC_PUBLIC_KEY),
            ),
            (
                "TLS 1.3, default client",
                &rustls::version::TLS13,
                &Peers::default(),
                Some(EC_PUBLIC_KEY),
            ),
        ];
        for (label, version, peers, expected) in cases {
            let served = handshake("unknown.example", version, peers);
            let Some(expected) = expected else {
                assert!(
                    served.is_err(),
                    "{label}: without an RSA default certificate the handshake fails"
                );
                continue;
            };
            let served =
                served.unwrap_or_else(|error| panic!("{label}: the handshake fails: {error}"));
            assert_eq!(served.len(), 1, "{label}: one certificate, no chain");
            let x509 = sozu_command::certificate::parse_x509(served[0].as_ref())
                .expect("the served certificate must parse");
            assert_eq!(
                x509.public_key().algorithm.algorithm.to_id_string(),
                expected,
                "{label}: public key algorithm"
            );
            assert_eq!(
                sozu_command::certificate::get_cn_and_san_attributes(&x509),
                vec![super::DEFAULT_CERTIFICATE_NAME.to_owned()],
                "{label}: the default certificate names nothing but its reserved name"
            );
        }
    }

    /// The event loop does not wait for the RSA certificate: a client that
    /// needs it while it is generated gets the ECDSA one, which it cannot use,
    /// and the next one gets the RSA one once it is ready. The RSA certificate
    /// here is a test one, because *ring* generates none.
    ///
    /// TO SEE THIS RED: in `DefaultCertificates::for_client`, read the RSA
    /// certificate with `Some(LazyLock::force(&self.rsa))`. The test fails
    /// after ten seconds on "the event loop waited for the RSA certificate".
    #[test]
    fn a_client_does_not_wait_for_the_rsa_default_certificate() {
        use std::{
            sync::{Barrier, LazyLock, mpsc},
            thread,
            time::Duration,
        };

        use rustls::{
            SignatureAlgorithm::{self, ECDSA, RSA},
            SignatureScheme::{ECDSA_NISTP256_SHA256, RSA_PSS_SHA256},
            pki_types::{PrivateKeyDer, pem::PemObject},
            sign::CertifiedKey,
        };

        static GENERATING: Barrier = Barrier::new(2);
        static RELEASE: Barrier = Barrier::new(2);
        static CERTIFICATES: super::DefaultCertificates = super::DefaultCertificates {
            ecdsa: LazyLock::new(|| {
                super::generate_default_certificate(super::DefaultKey::EcdsaP256)?.ok()
            }),
            rsa: LazyLock::new(|| {
                GENERATING.wait();
                RELEASE.wait();
                let key = PrivateKeyDer::from_pem_slice(include_bytes!("../assets/key.pem"));
                let key = crate::crypto::any_supported_type(&key.expect("a private key"));
                let chain = der_of(include_str!("../assets/certificate.pem"));
                Some(Arc::new(CertifiedKey::new(chain, key.expect("an RSA key"))))
            }),
        };
        let served = |schemes: &[_]| -> Option<SignatureAlgorithm> {
            let certified = CERTIFICATES.for_client(schemes)?;
            Some(certified.key.algorithm())
        };

        thread::scope(|scope| {
            scope.spawn(|| LazyLock::force(&CERTIFICATES.rsa).is_some());
            GENERATING.wait();
            let (answer, answered) = mpsc::channel();
            scope.spawn(move || answer.send(served(&[RSA_PSS_SHA256])));
            let meanwhile = answered.recv_timeout(Duration::from_secs(10));
            RELEASE.wait();
            let meanwhile = meanwhile.expect("the event loop waited for the RSA certificate");
            assert_eq!(meanwhile, Some(ECDSA), "the only one that is ready");
        });

        assert_eq!(served(&[RSA_PSS_SHA256]), Some(RSA), "the RSA one is ready");
        assert_eq!(
            served(&[RSA_PSS_SHA256, ECDSA_NISTP256_SHA256]),
            Some(ECDSA),
            "a client that can use both still gets the ECDSA one"
        );
    }

    /// A generation that panics is one that failed: a panic would leave a
    /// poisoned `LazyLock`, and the event loop would panic when it reads it.
    ///
    /// TO SEE THIS RED: in `generate_or_report`, call `generate(kind)` without
    /// `catch_unwind`.
    #[test]
    fn a_generation_that_panics_gives_no_certificate() {
        for kind in [super::DefaultKey::EcdsaP256, super::DefaultKey::Rsa2048] {
            let generated = super::generate_or_report(kind, |kind| panic!("no {}", kind.name()));
            assert!(generated.is_none(), "{kind:?}");
        }
    }
}
