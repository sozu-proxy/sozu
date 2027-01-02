//! The TLS client of a health check: whom a probe trusts, and the state of its
//! connection.
//!
//! [`TlsClient`] is what one cluster's `tls` block becomes: the authorities, the
//! name to verify, and the `rustls` configuration that its probes share. A
//! [`TlsProbe`] is one connection. It reads and writes through a [`Transport`] and
//! reads no clock: the time that certificates are judged at comes from the
//! [`TimeProvider`] that [`TlsClient::build`] is given.
//!
//! A probe goes through three stages ([`ProbeStage`]): it waits for its connection,
//! then for the end of the handshake, then for its response. Its request stays here,
//! in memory that is wiped, until the backend is verified and has agreed on the
//! protocol: nothing of it leaves before that, encrypted or not.

use std::{
    fmt,
    io::{self, ErrorKind, Read, Write},
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use rustls::{
    AlertDescription, CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct,
    RootCertStore, SignatureScheme,
    client::{
        Resumption, WebPkiServerVerifier,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, DnsName, ServerName, UnixTime, pem::PemObject},
    time_provider::TimeProvider,
};
use sozu_command::{
    proto::command::{BackendTlsConfig, BackendTlsVerification, HealthCheckConfig},
    secret::Zeroizing,
};

use super::{MAX_HEALTH_RESPONSE_SIZE, ProbeFailure, ProbeStage};
use crate::{crypto::default_provider, transport::Transport};

/// How many bytes of the backend one probe reads, handshake included. A chain of
/// certificates and the response a probe keeps are far below it. It bounds what a
/// backend can make a worker decrypt.
const MAX_CIPHERTEXT: usize = 128 * 1024;

/// Why no TLS client can be built from a configuration. The texts are fixed: none of
/// them quotes the certificates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TlsClientError {
    #[error("the health check verifies its backends in a way this version does not know")]
    Verification,
    #[error("a CA certificate of the health check is not valid PEM")]
    Pem,
    #[error("a CA certificate of the health check cannot be a trust anchor")]
    TrustAnchor,
    #[error("the server name of the health check is not a DNS name")]
    ServerName,
    #[error("the cryptographic provider refuses the TLS client of the health check")]
    Provider,
    #[error(
        "the health check relies on the root certificates of the system, which has none: install them and restart, or set ca_file"
    )]
    NoSystemRoots,
}

/// Check that a worker can build the TLS client of `config`, when it has one. The
/// main process asks before it accepts a health check: `sozu-command-lib` validates
/// its shape, and does not link `rustls`.
///
/// `system_roots` gives the authorities of the system, as
/// `crate::system_roots::shared` does. It is called only when `config` relies on them.
pub fn validate_tls_client(
    config: &HealthCheckConfig,
    time: Arc<dyn TimeProvider>,
    system_roots: impl FnOnce() -> Arc<RootCertStore>,
) -> Result<(), TlsClientError> {
    match &config.tls {
        Some(tls) => TlsClient::build(tls, time, system_roots).map(|_| ()),
        None => Ok(()),
    }
}

/// The TLS client that the probes of one cluster share.
#[derive(Clone)]
pub(super) struct TlsClient {
    config: Arc<ClientConfig>,
    /// The name every backend has to prove, `None` when each proves the address it
    /// is probed at.
    name: Option<DnsName<'static>>,
}

impl fmt::Debug for TlsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsClient")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl TlsClient {
    pub(super) fn build(
        tls: &BackendTlsConfig,
        time: Arc<dyn TimeProvider>,
        system_roots: impl FnOnce() -> Arc<RootCertStore>,
    ) -> Result<Self, TlsClientError> {
        let verification = tls.verification.unwrap_or_default();
        let provider = Arc::new(default_provider());
        let roots = match BackendTlsVerification::try_from(verification) {
            Ok(BackendTlsVerification::CaCertificates) => {
                Some(Arc::new(trust_anchors(&tls.ca_certificates)?))
            }
            // Authorities that come with it were to replace the ones of the system:
            // to trust these instead would verify less than what was asked.
            Ok(BackendTlsVerification::SystemRoots) if tls.ca_certificates.is_empty() => {
                Some(system_roots())
            }
            Ok(BackendTlsVerification::None) => None,
            Ok(BackendTlsVerification::SystemRoots) | Err(_) => {
                return Err(TlsClientError::Verification);
            }
        };
        debug_assert!(
            roots.is_some() || verification == BackendTlsVerification::None as i32,
            "a backend goes unverified only when the check says so"
        );
        let verifier: Arc<dyn ServerCertVerifier> = match roots {
            // Only the store of the system can be empty: `trust_anchors` refuses it.
            Some(roots) if roots.is_empty() => return Err(TlsClientError::NoSystemRoots),
            Some(roots) => {
                WebPkiServerVerifier::builder_with_provider(roots, Arc::clone(&provider))
                    .build()
                    .map_err(|_| TlsClientError::Provider)?
            }
            None => Arc::new(NoVerification {
                provider: Arc::clone(&provider),
            }),
        };
        let name = tls
            .server_name
            .as_ref()
            .map(|name| DnsName::try_from(name.to_owned()))
            .transpose()
            .map_err(|_| TlsClientError::ServerName)?;

        let mut config = ClientConfig::builder_with_details(provider, time)
            .with_safe_default_protocol_versions()
            .map_err(|_| TlsClientError::Provider)?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        // Every probe verifies the backend from scratch.
        config.resumption = Resumption::disabled();
        debug_assert!(!config.enable_early_data, "a probe sends nothing early");
        debug_assert!(
            config.alpn_protocols.is_empty(),
            "each probe brings the protocol it offers"
        );
        Ok(TlsClient {
            config: Arc::new(config),
            name,
        })
    }

    /// Whether every backend proves the same name, rather than its own address.
    pub(super) fn has_name(&self) -> bool {
        self.name.is_some()
    }

    /// The `Host` or `:authority` of a probe sent to `address`: the name, with the
    /// port unless it is the default one of `https`, or the address itself.
    pub(super) fn authority(&self, address: SocketAddr) -> String {
        let authority = match (&self.name, address.port()) {
            (Some(name), 443) => name.as_ref().to_owned(),
            (Some(name), port) => format!("{}:{port}", name.as_ref()),
            (None, _) => address.to_string(),
        };
        debug_assert!(!authority.is_empty(), "a request names its host");
        debug_assert!(
            !authority.contains(['\r', '\n']),
            "an authority fits on one line"
        );
        authority
    }

    /// What a backend probed at `address` has to prove. The kernel dials the IPv4
    /// host of an IPv4-mapped address, so that is the address the certificate names.
    fn server_name(&self, address: IpAddr) -> ServerName<'static> {
        match &self.name {
            Some(name) => ServerName::DnsName(name.to_owned()),
            None => ServerName::IpAddress(address.to_canonical().into()),
        }
    }
}

/// The certificates of `pems`, each of which holds one or more.
fn trust_anchors(pems: &[String]) -> Result<RootCertStore, TlsClientError> {
    let mut roots = RootCertStore::empty();
    for pem in pems {
        let before = roots.len();
        for certificate in CertificateDer::pem_slice_iter(pem.as_bytes()) {
            let certificate = certificate.map_err(|_| TlsClientError::Pem)?;
            roots
                .add(certificate)
                .map_err(|_| TlsClientError::TrustAnchor)?;
        }
        if roots.len() == before {
            return Err(TlsClientError::Pem);
        }
    }
    if roots.is_empty() {
        return Err(TlsClientError::Pem);
    }
    debug_assert!(roots.len() >= pems.len(), "each item brought a certificate");
    Ok(roots)
}

/// `verify = "none"`: any certificate is accepted. The signatures of the handshake
/// are still checked, so the backend holds the key of the one it shows.
#[derive(Debug)]
struct NoVerification {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoVerification {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, certificate, signed, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, certificate, signed, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// What a probe asks for once the backend is verified.
pub(super) struct TlsRequest {
    /// Wiped when it is dropped, handed over or not.
    pub(super) bytes: Zeroizing<Vec<u8>>,
    /// Whether they are HTTP/2, which the backend has to agree on (ALPN).
    pub(super) http2: bool,
}

/// The TLS connection of one probe.
pub(super) struct TlsProbe {
    client: TlsClient,
    /// The probed address, which the certificate names when the check has no name.
    address: IpAddr,
    stage: ProbeStage,
    /// `None` until the connection is established: a backend that is down costs no key.
    session: Option<Box<ClientConnection>>,
    /// `None` for `HealthCheckMode::Tls`, which ends with the handshake, and once
    /// it was handed over.
    request: Option<TlsRequest>,
    /// `HealthCheckMode::Tls`.
    handshake_only: bool,
    /// Whether every byte of the request left. What the backend says before that
    /// answers nothing.
    sent: bool,
    /// How many bytes came from the backend.
    received: usize,
}

/// Metadata only: neither the request nor anything of the session.
impl fmt::Debug for TlsProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsProbe")
            .field("stage", &self.stage)
            .field(
                "request_len",
                &self.request.as_ref().map(|request| request.bytes.len()),
            )
            .field("handshake_only", &self.handshake_only)
            .field("sent", &self.sent)
            .field("received", &self.received)
            .finish_non_exhaustive()
    }
}

impl TlsProbe {
    /// A probe of the backend at `address`. Without a `request`, it passes once the
    /// handshake is over.
    pub(super) fn new(client: TlsClient, address: IpAddr, request: Option<TlsRequest>) -> Self {
        TlsProbe {
            client,
            address,
            stage: ProbeStage::Connect,
            session: None,
            handshake_only: request.is_none(),
            request,
            sent: false,
            received: 0,
        }
    }

    pub(super) fn stage(&self) -> ProbeStage {
        self.stage
    }

    /// Whether the backend has all that it needs to answer: the request, or the start
    /// of the handshake when that is all the probe wants.
    pub(super) fn has_asked(&self) -> bool {
        self.sent || self.handshake_only && self.session.is_some()
    }

    /// Do all that `stream` allows now, in both directions whatever the event was: a
    /// handshake reads and writes in turn, and each event comes once. `judge` says what
    /// the response means once enough of it is in `response`. `None` when the probe
    /// waits for another event.
    ///
    /// Every turn of the loop reads at least one byte or is the last, and the bytes
    /// read are bounded by [`MAX_CIPHERTEXT`].
    pub(super) fn advance<T: Transport>(
        &mut self,
        stream: &mut T,
        response: &mut Vec<u8>,
        judge: impl Fn(&[u8]) -> Option<bool>,
    ) -> Option<Result<(), ProbeFailure>> {
        let mut session = match self.session.take() {
            Some(session) => session,
            None => {
                debug_assert_eq!(self.stage, ProbeStage::Connect, "a session has begun");
                match stream.connect_outcome() {
                    Ok(true) => {}
                    Ok(false) => return None,
                    Err(_) => return Some(Err(ProbeFailure::Connect)),
                }
                match self.hello() {
                    Ok(session) => {
                        self.stage = ProbeStage::Handshake;
                        Box::new(session)
                    }
                    Err(error) => return Some(Err(self.explain(&error))),
                }
            }
        };
        let outcome = loop {
            let before = self.received;
            let step = self.turn(&mut session, stream, response, &judge);
            debug_assert!(
                self.received >= before && self.received <= MAX_CIPHERTEXT,
                "a probe reads no more than its budget"
            );
            debug_assert!(
                response.len() <= MAX_HEALTH_RESPONSE_SIZE,
                "a response stays within what a probe keeps of it"
            );
            match step {
                Ok(Step::Again) => debug_assert!(self.received > before, "it made progress"),
                Ok(Step::Wait) => break None,
                Ok(Step::Pass) => break Some(Ok(())),
                Err(failure) => break Some(Err(failure)),
            }
        };
        self.session = Some(session);
        outcome
    }

    /// The session of a new connection, with its ClientHello to send.
    fn hello(&self) -> Result<ClientConnection, rustls::Error> {
        let offered = match &self.request {
            // The handshake is all that is asked for, whatever is spoken over it.
            None => Vec::new(),
            Some(request) => vec![protocol(request.http2).to_vec()],
        };
        let config = Arc::clone(&self.client.config);
        let name = self.client.server_name(self.address);
        let mut session = ClientConnection::new_with_alpn(config, name, offered)?;
        // The request is written whole, and may be larger than the 64 KiB that `rustls`
        // keeps by default: it is in memory already, and nothing else is written.
        session.set_buffer_limit(None);
        debug_assert!(session.wants_write(), "the client speaks first");
        debug_assert!(session.is_handshaking(), "nobody is verified yet");
        Ok(session)
    }

    /// Write what there is to write, judge what came, then read once.
    fn turn<T: Transport>(
        &mut self,
        session: &mut ClientConnection,
        stream: &mut T,
        response: &mut Vec<u8>,
        judge: &impl Fn(&[u8]) -> Option<bool>,
    ) -> Result<Step, ProbeFailure> {
        if self.stage == ProbeStage::Handshake && !session.is_handshaking() {
            self.agree(session)?;
        }
        let is_flushed = flush(session, stream)?;
        if self.stage == ProbeStage::Response {
            if self.handshake_only {
                // Nothing that the backend may say matters any more.
                return Ok(if is_flushed { Step::Pass } else { Step::Wait });
            }
            self.sent |= is_flushed;
            match self.read_response(session, response, judge) {
                Some(Ok(())) => return Ok(Step::Pass),
                Some(Err(failure)) => return Err(failure),
                None => {}
            }
        }

        let budget = MAX_CIPHERTEXT - self.received;
        if budget == 0 {
            return Err(ProbeFailure::TooLarge);
        }
        let size = match session.read_tls(&mut Incoming { stream, budget }) {
            // The end of the connection, or of what the backend had to say
            // (`close_notify`). All that came before was judged above.
            Ok(0) => return Err(ProbeFailure::Eof),
            Ok(size) => size,
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(Step::Wait),
            Err(_) => return Err(ProbeFailure::Eof),
        };
        debug_assert!(size <= budget, "no read goes past the budget");
        self.received += size;
        if let Err(error) = session.process_new_packets() {
            // Tell the backend why, once: it may log the alert.
            let _ = session.write_tls(&mut Outgoing(stream));
            return Err(self.explain(&error));
        }
        Ok(Step::Again)
    }

    /// The handshake is over: `rustls` verified the backend. Hand the request over, if
    /// the backend agreed on its protocol.
    fn agree(&mut self, session: &mut ClientConnection) -> Result<(), ProbeFailure> {
        debug_assert!(!session.is_handshaking(), "the backend is verified");
        debug_assert!(!self.sent, "nothing was sent before that");
        if let Some(request) = self.request.take() {
            // A server of HTTP/1.1 may know nothing of ALPN. One that picks no
            // protocol does not speak HTTP/2 (RFC 9113 §3.2).
            let agrees = match session.alpn_protocol() {
                Some(agreed) => agreed == protocol(request.http2),
                None => !request.http2,
            };
            if !agrees {
                return Err(ProbeFailure::Alpn);
            }
            let written = session.writer().write_all(&request.bytes);
            written.map_err(|_| ProbeFailure::Local)?;
            debug_assert!(session.wants_write(), "the request has to leave");
            // `request` is wiped here: `rustls` encrypted its own copy.
        }
        self.stage = ProbeStage::Response;
        Ok(())
    }

    /// Take what `rustls` decrypted, in the same pieces as a probe without TLS reads,
    /// and judge it. What came before the request left is kept, and judged once it did.
    fn read_response(
        &self,
        session: &mut ClientConnection,
        response: &mut Vec<u8>,
        judge: &impl Fn(&[u8]) -> Option<bool>,
    ) -> Option<Result<(), ProbeFailure>> {
        debug_assert_eq!(self.stage, ProbeStage::Response, "the backend is verified");
        debug_assert!(!self.handshake_only, "a response is expected");
        let judge = |response: &[u8]| {
            let passes = judge(response).filter(|_| self.sent)?;
            Some(if passes {
                Ok(())
            } else {
                Err(ProbeFailure::Status)
            })
        };
        if let Some(verdict) = judge(response) {
            return Some(verdict);
        }
        let mut buf = [0u8; 256];
        loop {
            let room = (MAX_HEALTH_RESPONSE_SIZE - response.len()).min(buf.len());
            if room == 0 {
                return Some(Err(ProbeFailure::TooLarge));
            }
            // `Err` when there is nothing to read for now, and `Ok(0)` at the end,
            // which the next read of the connection tells too.
            match session.reader().read(&mut buf[..room]) {
                Ok(0) | Err(_) => return None,
                Ok(size) => response.extend_from_slice(&buf[..size]),
            }
            if let Some(verdict) = judge(response) {
                return Some(verdict);
            }
        }
    }

    /// What is wrong, in one word. The whole error is only for who debugs a backend:
    /// it can quote the names of a certificate.
    fn explain(&self, error: &rustls::Error) -> ProbeFailure {
        debug!(
            "{} TLS with {} failed at the {}: {}",
            log_context!(),
            self.address,
            self.stage,
            error
        );
        failure(error)
    }
}

/// What a turn of [`TlsProbe::advance`] leaves to do.
enum Step {
    /// Bytes came: go on.
    Again,
    /// Nothing before the next event.
    Wait,
    /// The probe passed.
    Pass,
}

/// The name of the protocol of a request (RFC 7301).
fn protocol(http2: bool) -> &'static [u8] {
    if http2 { b"h2" } else { b"http/1.1" }
}

/// Send what the session has to say. `false` when the connection takes no more of it
/// for now.
fn flush<T: Transport>(
    session: &mut ClientConnection,
    stream: &mut T,
) -> Result<bool, ProbeFailure> {
    while session.wants_write() {
        match session.write_tls(&mut Outgoing(stream)) {
            Ok(0) => return Err(ProbeFailure::Eof),
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(false),
            Err(_) => return Err(ProbeFailure::Eof),
        }
    }
    debug_assert!(!session.wants_write(), "everything left");
    Ok(true)
}

fn failure(error: &rustls::Error) -> ProbeFailure {
    use rustls::Error;
    match error {
        Error::InvalidCertificate(
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
        ) => ProbeFailure::Name,
        Error::InvalidCertificate(_) | Error::NoCertificatesPresented => ProbeFailure::Certificate,
        Error::NoApplicationProtocol
        | Error::AlertReceived(AlertDescription::NoApplicationProtocol) => ProbeFailure::Alpn,
        _ => ProbeFailure::Tls,
    }
}

/// The records that the backend sent, up to `budget` bytes.
struct Incoming<'a, T> {
    stream: &'a mut T,
    budget: usize,
}

impl<T: Transport> Read for Incoming<'_, T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let room = buf.len().min(self.budget);
        let size = self.stream.raw_read(&mut buf[..room])?;
        debug_assert!(size <= room, "a read fills no more than its buffer");
        self.budget -= size.min(self.budget);
        Ok(size)
    }
}

/// The records that leave for the backend.
struct Outgoing<'a, T>(&'a mut T);

impl<T: Transport> Write for Outgoing<'_, T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.raw_write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        io::IoSlice,
        net::{Ipv4Addr, Shutdown},
        rc::Rc,
        time::{Duration, Instant},
    };

    use base64::{Engine, engine::general_purpose::STANDARD};
    use rcgen::{
        BasicConstraints, Certificate, CertificateParams, DnType, IsCa, Issuer, KeyIdMethod,
        SanType, date_time_ymd,
    };
    use rustls::{
        HandshakeKind, NamedGroup, ServerConfig, ServerConnection, pki_types::PrivateKeyDer,
        sign::SigningKey,
    };
    use sozu_command::{
        config::validate_health_check_config,
        proto::command::{
            HealthCheckAlpn, HealthCheckHeader, HealthCheckHeaderValue, HealthCheckMode,
            QueryMetricsOptions, SetProtectedHealthCheck, filtered_metrics::Inner,
            response_content::ContentType,
        },
        secret::{FingerprintKey, ProtectedHealthCheck},
    };

    use super::*;
    use crate::{
        Interest, Token,
        backends::{Backend, BackendMap},
        crypto::{any_supported_type, generate_p256_pkcs8},
        health_check::{HealthChecker, MAX_TLS_LAUNCHES_PER_TURN},
        metrics::{METRICS, names::health_check::TLS_CLIENT_ERROR},
        protected_health_check::ProtectedWorker,
        socket::{SocketResult, TransportProtocol},
        transport::Network,
    };

    const NAME: &str = "app.internal";
    const REQUEST: &[u8] = b"GET /synthetic-secret-path HTTP/1.1\r\n\r\n";

    /// Midnight, 2030-01-01 unless a test says otherwise.
    #[derive(Debug)]
    struct Date(u64);

    const IN_2030: Date = Date(1_893_456_000);
    const IN_2041: Date = Date(2_240_611_200);

    impl TimeProvider for Date {
        fn current_time(&self) -> Option<UnixTime> {
            Some(UnixTime::since_unix_epoch(Duration::from_secs(self.0)))
        }
    }

    /// A key of the provider of this build, for `rcgen` to sign certificates with.
    struct Key {
        pkcs8: PrivateKeyDer<'static>,
        signing: Arc<dyn SigningKey>,
        /// The uncompressed point, at the end of the `SubjectPublicKeyInfo`.
        point: Vec<u8>,
    }

    impl Key {
        fn new() -> Self {
            let pkcs8 = generate_p256_pkcs8().expect("a key").into();
            let signing = any_supported_type(&pkcs8).expect("a key of the provider");
            let public = signing.public_key().expect("its public half");
            let point = public[public.len() - 65..].to_vec();
            assert_eq!(point[0], 4, "an uncompressed point");
            Key {
                pkcs8,
                signing,
                point,
            }
        }
    }

    impl rcgen::PublicKeyData for Key {
        fn der_bytes(&self) -> &[u8] {
            &self.point
        }

        fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
            &rcgen::PKCS_ECDSA_P256_SHA256
        }
    }

    impl rcgen::SigningKey for Key {
        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
            let scheme = [SignatureScheme::ECDSA_NISTP256_SHA256];
            let signer = self.signing.choose_scheme(&scheme).expect("its scheme");
            Ok(signer.sign(message).expect("a signature"))
        }
    }

    /// What `rcgen` cannot derive by itself here: it is built without a hash.
    fn certificate_params() -> CertificateParams {
        let mut params = CertificateParams::default();
        params.serial_number = Some(1_u64.into());
        params.key_identifier_method = KeyIdMethod::PreSpecified(vec![1; 20]);
        params
    }

    /// An authority, valid as long as what it signs: from 2020 to 2040.
    fn pem(certificate: &Certificate) -> String {
        format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            STANDARD.encode(certificate.der())
        )
    }

    struct Authority {
        issuer: Issuer<'static, Key>,
        pem: String,
    }

    impl Authority {
        fn new() -> Self {
            let mut params = certificate_params();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            params.not_after = date_time_ymd(2060, 1, 1);
            let key = Key::new();
            let certificate = params.self_signed(&key).expect("an authority");
            let pem = pem(&certificate);
            Authority {
                issuer: Issuer::new(params, key),
                pem,
            }
        }

        /// A server whose certificate has these names.
        fn server(&self, names: &[SanType], protocols: &[&[u8]]) -> Arc<ServerConfig> {
            self.server_with(default_provider(), names, protocols)
        }

        /// A server that asks for another key share (HelloRetryRequest), so the handshake
        /// takes one more exchange. It wants P-256, for which no probe sends a share: they
        /// send one for the first post-quantum group and one for the first other group.
        fn server_that_asks_again(&self, names: &[SanType]) -> Arc<ServerConfig> {
            let mut provider = default_provider();
            provider
                .kx_groups
                .retain(|group| group.name() == NamedGroup::secp256r1);
            self.server_with(provider, names, &[])
        }

        fn server_with(
            &self,
            provider: CryptoProvider,
            names: &[SanType],
            protocols: &[&[u8]],
        ) -> Arc<ServerConfig> {
            let mut params = certificate_params();
            // Nobody reads the common name (RFC 9525 §2).
            params
                .distinguished_name
                .push(DnType::CommonName, "192.0.2.1");
            params.subject_alt_names = names.to_vec();
            params.not_before = date_time_ymd(2020, 1, 1);
            params.not_after = date_time_ymd(2040, 1, 1);
            let key = Key::new();
            let certificate = params.signed_by(&key, &self.issuer).expect("a certificate");
            serve(provider, &certificate, key, protocols)
        }

        fn client(&self, name: Option<&str>) -> TlsClient {
            self.client_in(name, IN_2030)
        }

        fn client_in(&self, name: Option<&str>, date: Date) -> TlsClient {
            let tls = BackendTlsConfig {
                server_name: name.map(ToOwned::to_owned),
                verification: Some(BackendTlsVerification::CaCertificates as i32),
                ca_certificates: vec![self.pem.to_owned()],
            };
            TlsClient::build(&tls, Arc::new(date), no_roots).expect("a client")
        }
    }

    /// The store of a system that trusts nobody.
    fn no_roots() -> Arc<RootCertStore> {
        Arc::new(RootCertStore::empty())
    }

    /// Whether a server with the groups of the probe asks for another key share. `rustls`
    /// prefers a post-quantum group, then P-384. OpenSSL before 3.5 has no such group, and
    /// its probes send a share for X25519 alone.
    fn is_asked_again_by_default() -> bool {
        let groups = default_provider().kx_groups;
        let has = |name| groups.iter().any(|group| group.name() == name);
        !has(NamedGroup::X25519MLKEM768) && groups[0].name() != NamedGroup::secp384r1
    }

    fn serve(
        provider: CryptoProvider,
        certificate: &Certificate,
        key: Key,
        protocols: &[&[u8]],
    ) -> Arc<ServerConfig> {
        let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("the versions of the provider")
            .with_no_client_auth()
            .with_single_cert(vec![certificate.der().to_owned()], key.pkcs8)
            .expect("a server");
        config.alpn_protocols = protocols.iter().map(|name| name.to_vec()).collect();
        Arc::new(config)
    }

    fn dns(name: &str) -> SanType {
        SanType::DnsName(name.try_into().expect("a name"))
    }

    /// The connection of a probe, held in memory.
    #[derive(Default)]
    struct Wire {
        from_backend: VecDeque<u8>,
        to_backend: Vec<u8>,
        /// How much of a read or a write goes through at once, 0 for all of it.
        piece: usize,
        /// How many more bytes the probe may write, `None` for any.
        room: Option<usize>,
        has_ended: bool,
        is_connected: Cell<Option<bool>>,
    }

    impl Transport for Wire {
        fn socket_read(&mut self, _: &mut [u8]) -> (usize, SocketResult) {
            unreachable!("a probe reads the records")
        }
        fn socket_write(&mut self, _: &[u8]) -> (usize, SocketResult) {
            unreachable!("a probe writes the records")
        }
        fn socket_write_vectored(&mut self, _: &[IoSlice]) -> (usize, SocketResult) {
            unreachable!("a probe writes the records")
        }
        fn protocol(&self) -> TransportProtocol {
            TransportProtocol::Tcp
        }
        fn peer_addr(&self) -> Option<SocketAddr> {
            None
        }
        fn local_addr(&self) -> Option<SocketAddr> {
            None
        }
        fn raw_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.from_backend.is_empty() && !self.has_ended {
                return Err(ErrorKind::WouldBlock.into());
            }
            let most = if self.piece == 0 {
                buf.len()
            } else {
                self.piece
            };
            let room = buf.len().min(most);
            self.from_backend.read(&mut buf[..room])
        }
        fn raw_write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let most = if self.piece == 0 {
                buf.len()
            } else {
                self.piece
            };
            let size = buf.len().min(most).min(self.room.unwrap_or(usize::MAX));
            if size == 0 {
                return Err(ErrorKind::WouldBlock.into());
            }
            self.room = self.room.map(|room| room - size);
            self.to_backend.extend(&buf[..size]);
            Ok(size)
        }
        fn peek(&self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!("a probe reads what it looks at")
        }
        fn shutdown(&self, _: Shutdown) -> io::Result<()> {
            Ok(())
        }
        fn connect_outcome(&self) -> io::Result<bool> {
            match self.is_connected.get() {
                None => Ok(true),
                Some(false) => Ok(false),
                Some(true) => Err(ErrorKind::ConnectionRefused.into()),
            }
        }
        fn set_nodelay(&self, _: bool) -> io::Result<()> {
            Ok(())
        }
    }

    /// A probe and the backend it speaks to.
    struct Meeting {
        probe: TlsProbe,
        wire: Wire,
        response: Vec<u8>,
        backend: ServerConnection,
        /// What the backend decrypted, and all that it was sent.
        heard: Vec<u8>,
        seen: Vec<u8>,
    }

    impl Meeting {
        fn new(
            client: TlsClient,
            address: &str,
            request: Option<bool>,
            server: &Arc<ServerConfig>,
        ) -> Self {
            let request = request.map(|http2| TlsRequest {
                bytes: Zeroizing::new(REQUEST.to_vec()),
                http2,
            });
            Meeting {
                probe: TlsProbe::new(client, address.parse().expect("an address"), request),
                wire: Wire::default(),
                response: Vec::new(),
                backend: ServerConnection::new(Arc::clone(server)).expect("a backend"),
                heard: Vec::new(),
                seen: Vec::new(),
            }
        }

        /// An event on the connection. A response is judged by its first byte.
        fn advance(&mut self) -> Option<Result<(), ProbeFailure>> {
            self.probe
                .advance(&mut self.wire, &mut self.response, |response| {
                    response.first().map(|byte| *byte == b'+')
                })
        }

        /// The backend takes what the probe wrote, and answers in the handshake.
        fn answer(&mut self) {
            let sent = std::mem::take(&mut self.wire.to_backend);
            self.seen.extend(&sent);
            let mut sent = &sent[..];
            while !sent.is_empty() {
                self.backend.read_tls(&mut sent).expect("a slice");
                // The alert of a probe that gave up.
                if self.backend.process_new_packets().is_err() {
                    return;
                }
                let _ = self.backend.reader().read_to_end(&mut self.heard);
            }
            self.speak();
        }

        fn say(&mut self, bytes: &[u8]) {
            self.backend.writer().write_all(bytes).expect("room");
            self.speak();
        }

        fn speak(&mut self) {
            while self.backend.wants_write() {
                let mut records = Vec::new();
                self.backend.write_tls(&mut records).expect("a vector");
                self.wire.from_backend.extend(records);
            }
        }

        /// Go on until the last flight of the backend is there for the probe to read. A
        /// backend that asks for another key share sends it one exchange later.
        fn begin(&mut self) {
            assert_eq!(self.advance(), None);
            self.answer();
            if self.asked_again() {
                assert_eq!(self.advance(), None);
                self.answer();
            }
        }

        /// Whether the backend asked for another key share.
        fn asked_again(&self) -> bool {
            self.backend.handshake_kind() == Some(HandshakeKind::FullWithHelloRetryRequest)
        }

        /// Both take turns until the probe has a verdict, or the backend the request.
        fn settle(&mut self) -> Option<Result<(), ProbeFailure>> {
            for _ in 0..8 {
                let outcome = self.advance();
                self.answer();
                if outcome.is_some() || !self.heard.is_empty() {
                    return outcome;
                }
            }
            None
        }
    }

    /// A backend that has not verified itself was asked for nothing, whatever waits in
    /// the socket: a probe that is out of time then does not send its request.
    ///
    /// TO SEE THIS RED: count a session that began as a request in
    /// `TlsProbe::has_asked`.
    #[test]
    fn a_probe_has_asked_once_its_request_left() {
        let by = Authority::new();
        let server = by.server(&[dns(NAME)], &[]);
        for (request, once_begun) in [(Some(false), false), (None, true)] {
            let client = by.client(Some(NAME));
            let mut meeting = Meeting::new(client, "192.0.2.1", request, &server);
            assert!(!meeting.probe.has_asked(), "{request:?}");
            meeting.begin();
            assert_eq!(meeting.probe.has_asked(), once_begun, "{request:?}");
            meeting.settle();
            assert!(meeting.probe.has_asked(), "{request:?}");
        }
    }

    /// The verdict of a probe that only wants the handshake.
    fn handshake(
        client: TlsClient,
        address: &str,
        names: &[SanType],
        by: &Authority,
    ) -> Option<Result<(), ProbeFailure>> {
        let mut meeting = Meeting::new(client, address, None, &by.server(names, &[]));
        let verdict = meeting.settle();
        assert!(meeting.heard.is_empty(), "nothing is asked for");
        verdict
    }

    /// TO SEE THIS RED: give `ServerName::IpAddress` for a check that has a name, or
    /// answer `Ok` from `NoVerification` for every client.
    #[test]
    fn a_backend_proves_the_name_of_the_check() {
        let (by, stranger) = (Authority::new(), Authority::new());
        let client = || by.client(Some(NAME));
        let probe = |client, name, by: &Authority| handshake(client, "192.0.2.1", &[dns(name)], by);

        assert_eq!(probe(client(), NAME, &by), Some(Ok(())));
        let below = by.client(Some("one.app.internal"));
        assert_eq!(probe(below, "*.app.internal", &by), Some(Ok(())));
        assert_eq!(
            probe(client(), "other.internal", &by),
            Some(Err(ProbeFailure::Name))
        );
        assert_eq!(
            probe(client(), NAME, &stranger),
            Some(Err(ProbeFailure::Certificate))
        );
        // The address of the backend stands for nothing here.
        let address = SanType::IpAddress(Ipv4Addr::new(192, 0, 2, 1).into());
        assert_eq!(
            handshake(client(), "192.0.2.1", &[address], &by),
            Some(Err(ProbeFailure::Name))
        );
    }

    /// A self-signed backend is trusted through its own certificate, unless this one is
    /// marked as an authority: `doc/health_checks.md` says so.
    #[test]
    fn a_self_signed_backend_is_trusted_unless_it_is_an_authority() {
        for (is_ca, expected) in [
            (IsCa::NoCa, Ok(())),
            (IsCa::ExplicitNoCa, Ok(())),
            (
                IsCa::Ca(BasicConstraints::Unconstrained),
                Err(ProbeFailure::Certificate),
            ),
        ] {
            let mut params = certificate_params();
            params.is_ca = is_ca;
            params.subject_alt_names = vec![dns(NAME)];
            params.not_after = date_time_ymd(2040, 1, 1);
            let key = Key::new();
            let certificate = params.self_signed(&key).expect("a certificate");
            let tls = trusting(&pem(&certificate), Some(NAME)).expect("a TLS client");
            let client = TlsClient::build(&tls, Arc::new(IN_2030), no_roots).expect("a client");
            let server = serve(default_provider(), &certificate, key, &[]);
            let verdict = Meeting::new(client, "192.0.2.1", None, &server).settle();
            assert_eq!(verdict, Some(expected));
        }
    }

    /// The date comes from the caller, not from the system.
    ///
    /// TO SEE THIS RED: build the configuration with `ClientConfig::builder_with_provider`.
    #[test]
    fn a_certificate_is_judged_at_the_given_date() {
        let by = Authority::new();
        let probe = |date| {
            handshake(
                by.client_in(Some(NAME), date),
                "192.0.2.1",
                &[dns(NAME)],
                &by,
            )
        };
        assert_eq!(probe(IN_2030), Some(Ok(())));
        assert_eq!(probe(IN_2041), Some(Err(ProbeFailure::Certificate)));
    }

    /// Without a name, the certificate has to hold the probed address, as an address.
    ///
    /// TO SEE THIS RED: leave `to_canonical` out of `TlsClient::server_name`.
    #[test]
    fn a_backend_without_a_name_proves_its_address() {
        let by = Authority::new();
        let address = |address: &str| SanType::IpAddress(address.parse().expect("an address"));
        let probe = |probed, names: &[SanType]| handshake(by.client(None), probed, names, &by);
        let another = Some(Err(ProbeFailure::Name));

        assert_eq!(probe("192.0.2.1", &[address("192.0.2.1")]), Some(Ok(())));
        assert_eq!(
            probe("2001:db8::1", &[address("2001:db8::1")]),
            Some(Ok(()))
        );
        assert_eq!(
            probe("::ffff:192.0.2.1", &[address("192.0.2.1")]),
            Some(Ok(())),
            "the IPv4 host is dialed"
        );
        assert_eq!(probe("192.0.2.2", &[address("192.0.2.1")]), another);
        assert_eq!(probe("192.0.2.1", &[dns("a192.0.2.1.internal")]), another);
        // The common name is the address in all of them.
        assert_eq!(probe("192.0.2.1", &[dns(NAME)]), another);
    }

    /// The name goes in the clear (SNI), and an address never does (RFC 6066 §3).
    #[test]
    fn a_probe_sends_the_name_of_the_check_and_no_address() {
        let by = Authority::new();
        let server = by.server(&[dns(NAME)], &[]);
        for name in [Some(NAME), None] {
            let mut meeting = Meeting::new(by.client(name), "192.0.2.1", Some(false), &server);
            let _ = meeting.settle();
            assert_eq!(meeting.backend.server_name(), name);
        }
    }

    /// The request is in no byte that a listener sees, and in none that a backend that
    /// is not verified can decrypt.
    ///
    /// TO SEE THIS RED: write the request in `TlsProbe::hello`.
    #[test]
    fn a_request_leaves_only_for_a_verified_backend() {
        let (by, stranger) = (Authority::new(), Authority::new());
        let is_in = |bytes: &[u8]| bytes.windows(REQUEST.len()).any(|part| part == REQUEST);
        for (authority, is_trusted) in [(&by, true), (&stranger, false)] {
            let server = authority.server(&[dns(NAME)], &[]);
            let mut meeting =
                Meeting::new(by.client(Some(NAME)), "192.0.2.1", Some(false), &server);
            assert_eq!(meeting.advance(), None);
            assert_eq!(meeting.probe.stage(), ProbeStage::Handshake);
            let queued = meeting
                .probe
                .request
                .as_ref()
                .map(|request| request.bytes.len());
            assert_eq!(queued, Some(REQUEST.len()), "kept until the verification");
            meeting.answer();

            let expected = (!is_trusted).then_some(Err(ProbeFailure::Certificate));
            assert_eq!(meeting.settle(), expected);
            assert_eq!(meeting.heard, if is_trusted { REQUEST } else { b"" });
            assert!(!is_in(&meeting.seen), "in cleartext");
            assert_eq!(meeting.probe.request.is_none(), is_trusted);
            let shown = format!("{:?}", meeting.probe);
            assert!(
                !shown.contains("secret") && !shown.contains("71, 69, 84"),
                "{shown}"
            );
        }
    }

    /// A request leaves whole, however large the configuration made it, as in cleartext.
    ///
    /// TO SEE THIS RED: leave `rustls` its limit in `TlsProbe::hello`.
    #[test]
    fn a_request_larger_than_the_buffer_of_the_session_leaves_whole() {
        let by = Authority::new();
        let server = by.server(&[dns(NAME)], &[]);
        let mut meeting = Meeting::new(by.client(Some(NAME)), "192.0.2.1", Some(false), &server);
        let large = format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(100 * 1024));
        meeting.probe.request = Some(TlsRequest {
            bytes: Zeroizing::new(large.to_owned().into_bytes()),
            http2: false,
        });
        assert_eq!(meeting.settle(), None);
        assert!(meeting.heard == large.as_bytes(), "the whole request");
        meeting.say(b"+");
        assert_eq!(meeting.settle(), Some(Ok(())));
    }

    /// TO SEE THIS RED: take any protocol in `TlsProbe::agree`.
    #[test]
    fn a_backend_agrees_on_the_protocol_of_the_request() {
        let by = Authority::new();
        let wrong = Some(Err(ProbeFailure::Alpn));
        for (http2, spoken, expected) in [
            (false, &[&b"http/1.1"[..]][..], None),
            (false, &[], None),
            (false, &[b"h2"], wrong),
            (true, &[b"h2", b"http/1.1"], None),
            (true, &[], wrong),
            (true, &[b"http/1.1"], wrong),
        ] {
            let server = by.server(&[dns(NAME)], spoken);
            let mut meeting =
                Meeting::new(by.client(Some(NAME)), "192.0.2.1", Some(http2), &server);
            assert_eq!(meeting.settle(), expected, "{http2} {spoken:?}");
            assert_eq!(meeting.heard.is_empty(), expected.is_some());
        }
        // Without a request, no protocol is offered: a server that wants one of its own
        // passes.
        assert_eq!(
            Meeting::new(
                by.client(Some(NAME)),
                "192.0.2.1",
                None,
                &by.server(&[dns(NAME)], &[b"imap"])
            )
            .settle(),
            Some(Ok(()))
        );
    }

    /// Bytes come and go one at a time, and each event comes once.
    ///
    /// TO SEE THIS RED: return `Step::Wait` after the first read, or after a write that
    /// was cut short.
    #[test]
    fn a_probe_goes_through_in_single_bytes() {
        let by = Authority::new();
        let server = by.server(&[dns(NAME)], &[]);
        let mut meeting = Meeting::new(by.client(Some(NAME)), "192.0.2.1", Some(false), &server);
        meeting.wire.piece = 1;
        assert_eq!(meeting.settle(), None);
        assert_eq!(meeting.heard, REQUEST);
        meeting.say(b"+");
        assert_eq!(meeting.advance(), Some(Ok(())));
    }

    /// A probe that could not write everything waits, and goes on where it stopped.
    ///
    /// TO SEE THIS RED: pass, or judge, whether the output left or not.
    #[test]
    fn a_probe_passes_once_all_it_had_to_say_left() {
        let by = Authority::new();
        let names = [dns(NAME)];
        for (mut server, asks_again) in [
            (by.server(&names, &[]), is_asked_again_by_default()),
            (by.server_that_asks_again(&names), true),
        ] {
            Arc::make_mut(&mut server).send_half_rtt_data = true;
            for request in [None, Some(false)] {
                let mut meeting =
                    Meeting::new(by.client(Some(NAME)), "192.0.2.1", request, &server);
                meeting.begin();
                assert_eq!(meeting.asked_again(), asks_again);
                // An answer that did not wait for the question.
                meeting.say(b"+");
                meeting.wire.room = Some(0);
                assert_eq!(meeting.advance(), None, "{request:?}");
                assert_eq!(meeting.probe.stage(), ProbeStage::Response);
                meeting.wire.room = Some(10);
                assert_eq!(meeting.advance(), None, "{request:?}");
                meeting.wire.room = None;
                assert_eq!(meeting.advance(), Some(Ok(())), "{request:?}");
            }
        }
    }

    /// TO SEE THIS RED: go on after a read of 0 bytes, or judge what came before it.
    #[test]
    fn a_backend_that_leaves_early_fails_the_probe() {
        let by = Authority::new();
        let server = by.server(&[dns(NAME)], &[]);
        let begin = || {
            let mut meeting =
                Meeting::new(by.client(Some(NAME)), "192.0.2.1", Some(false), &server);
            meeting.begin();
            meeting
        };
        // In the middle of its ServerHello.
        let mut meeting = begin();
        meeting.wire.from_backend.truncate(20);
        meeting.wire.has_ended = true;
        assert_eq!(meeting.advance(), Some(Err(ProbeFailure::Eof)));
        assert_eq!(meeting.probe.stage(), ProbeStage::Handshake);

        // After the request, with and without a word (`close_notify`).
        for says_so in [true, false] {
            let mut meeting = begin();
            assert_eq!(meeting.settle(), None);
            if says_so {
                meeting.backend.send_close_notify();
                meeting.speak();
            } else {
                meeting.wire.has_ended = true;
            }
            assert_eq!(meeting.advance(), Some(Err(ProbeFailure::Eof)));
        }

        // A response that ends with the connection is judged first.
        let mut meeting = begin();
        assert_eq!(meeting.settle(), None);
        meeting.say(b"+");
        meeting.wire.has_ended = true;
        assert_eq!(meeting.advance(), Some(Ok(())));
        let mut meeting = begin();
        assert_eq!(meeting.settle(), None);
        meeting.say(b"-");
        assert_eq!(meeting.advance(), Some(Err(ProbeFailure::Status)));
    }

    #[test]
    fn a_connection_that_is_not_one_of_tls_fails_the_probe() {
        let by = Authority::new();
        let server = by.server(&[dns(NAME)], &[]);
        let new = || Meeting::new(by.client(Some(NAME)), "192.0.2.1", None, &server);

        let mut meeting = new();
        meeting.wire.is_connected = Cell::new(Some(false));
        assert_eq!(meeting.advance(), None, "not established yet");
        assert_eq!(meeting.probe.stage(), ProbeStage::Connect);
        assert!(meeting.wire.to_backend.is_empty());
        meeting.wire.is_connected = Cell::new(Some(true));
        assert_eq!(meeting.advance(), Some(Err(ProbeFailure::Connect)));

        let mut meeting = new();
        let refusal = b"HTTP/1.1 400 Bad Request\r\n\r\n";
        meeting.wire.from_backend.extend(refusal);
        assert_eq!(meeting.advance(), Some(Err(ProbeFailure::Tls)));
    }

    /// TO SEE THIS RED: leave the budget, or the room of the response, out.
    #[test]
    fn a_backend_that_says_too_much_fails_the_probe() {
        let by = Authority::new();
        let server = by.server(&[dns(NAME)], &[]);
        let talk = |judge: fn(&[u8]) -> Option<bool>| {
            let mut meeting =
                Meeting::new(by.client(Some(NAME)), "192.0.2.1", Some(false), &server);
            assert_eq!(meeting.settle(), None);
            meeting.say(&[b' '; 2 * MAX_HEALTH_RESPONSE_SIZE]);
            let outcome = meeting
                .probe
                .advance(&mut meeting.wire, &mut meeting.response, judge);
            (outcome, meeting.response.len())
        };
        let too_large = Some(Err(ProbeFailure::TooLarge));
        assert_eq!(talk(|_| None), (too_large, MAX_HEALTH_RESPONSE_SIZE));
        let at_the_end =
            |response: &[u8]| (response.len() == MAX_HEALTH_RESPONSE_SIZE).then_some(true);
        assert_eq!(talk(at_the_end), (Some(Ok(())), MAX_HEALTH_RESPONSE_SIZE));

        // Records that bring nothing are counted too.
        let mut meeting = Meeting::new(by.client(Some(NAME)), "192.0.2.1", Some(false), &server);
        let change_cipher_spec = [20, 3, 3, 0, 1, 1];
        meeting.probe.received = MAX_CIPHERTEXT - 3;
        meeting.wire.from_backend.extend(change_cipher_spec);
        assert_eq!(meeting.advance(), too_large);
        assert_eq!(meeting.wire.from_backend.len(), 3, "the rest is not read");
    }

    /// TO SEE THIS RED: leave `Resumption::disabled` out of `TlsClient::build`.
    #[test]
    fn every_probe_verifies_the_backend_again() {
        let by = Authority::new();
        let names = [dns(NAME)];
        for (server, asks_again) in [
            (by.server(&names, &[]), is_asked_again_by_default()),
            (by.server_that_asks_again(&names), true),
        ] {
            let client = by.client(Some(NAME));
            for _ in 0..3 {
                let mut meeting =
                    Meeting::new(client.to_owned(), "192.0.2.1", Some(false), &server);
                assert_eq!(meeting.settle(), None);
                // The tickets come with the response.
                meeting.say(b"+");
                assert_eq!(meeting.advance(), Some(Ok(())));
                let kind = meeting.backend.handshake_kind();
                assert!(kind.is_some_and(|kind| kind != HandshakeKind::Resumed));
                assert_eq!(meeting.asked_again(), asks_again);
            }
        }
    }

    /// Any certificate passes, but the backend must hold its key.
    #[test]
    fn a_check_that_verifies_nothing_takes_any_certificate() {
        let tls = BackendTlsConfig {
            verification: Some(BackendTlsVerification::None as i32),
            ..Default::default()
        };
        let client = TlsClient::build(&tls, Arc::new(IN_2041), no_roots).expect("a client");
        let by = Authority::new();
        assert_eq!(
            handshake(client, "192.0.2.1", &[dns("other.internal")], &by),
            Some(Ok(()))
        );
    }

    /// Without authorities of its own a check trusts the ones of the system, which a
    /// `ca_file` replaces: nobody asks for them then.
    ///
    /// TO SEE THIS RED: call `system_roots` for `CaCertificates` too in
    /// `TlsClient::build`, or build a `NoVerification` for `SystemRoots`.
    #[test]
    fn the_roots_of_the_system_verify_a_check_that_names_none() {
        let (system, other) = (Authority::new(), Authority::new());
        let mut store = RootCertStore::empty();
        let authority = CertificateDer::from_pem_slice(system.pem.as_bytes());
        store
            .add(authority.expect("a certificate"))
            .expect("a trust anchor");
        let store = Arc::new(store);
        for verification in [None, Some(BackendTlsVerification::SystemRoots as i32)] {
            let tls = BackendTlsConfig {
                server_name: Some(NAME.to_owned()),
                verification,
                ca_certificates: Vec::new(),
            };
            let build = || {
                let client = TlsClient::build(&tls, Arc::new(IN_2030), || Arc::clone(&store));
                client.expect("a client")
            };
            for (name, by, expected) in [
                (NAME, &system, Ok(())),
                ("other.internal", &system, Err(ProbeFailure::Name)),
                (NAME, &other, Err(ProbeFailure::Certificate)),
            ] {
                let verdict = handshake(build(), "192.0.2.1", &[dns(name)], by);
                assert_eq!(verdict, Some(expected), "{name}");
            }
        }

        let replaced = trusting(&other.pem, Some(NAME)).expect("a TLS client");
        let untouched = || unreachable!("a check with authorities needs no other");
        let client = TlsClient::build(&replaced, Arc::new(IN_2030), untouched).expect("a client");
        let verdict = handshake(client, "192.0.2.1", &[dns(NAME)], &other);
        assert_eq!(verdict, Some(Ok(())));
    }

    #[test]
    fn an_authority_names_the_port_that_is_not_the_default_one() {
        let by = Authority::new();
        let authority = |name, address: &str| by.client(name).authority(address.parse().unwrap());
        assert_eq!(authority(Some(NAME), "192.0.2.1:443"), NAME);
        assert_eq!(authority(Some(NAME), "192.0.2.1:8443"), "app.internal:8443");
        assert_eq!(authority(None, "192.0.2.1:443"), "192.0.2.1:443");
        assert_eq!(authority(None, "[2001:db8::1]:8443"), "[2001:db8::1]:8443");
    }

    /// `sozu-command-lib` checks the shape of a name without `rustls`: what it accepts,
    /// `rustls` accepts too, or a worker could not build a check that the main process
    /// took.
    #[test]
    fn a_name_that_the_validation_accepts_makes_a_client() {
        let by = Authority::new();
        let mut config = HealthCheckConfig {
            uri: "/".to_owned(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 1,
            unhealthy_threshold: 1,
            mode: HealthCheckMode::Https as i32,
            ..Default::default()
        };
        let mut check = |name: String| {
            config.tls = Some(BackendTlsConfig {
                server_name: Some(name.to_owned()),
                verification: Some(BackendTlsVerification::CaCertificates as i32),
                ca_certificates: vec![by.pem.to_owned()],
            });
            let is_valid = validate_health_check_config(&config).is_ok();
            assert!(
                !is_valid || DnsName::try_from(name.to_owned()).is_ok(),
                "{name:?} is accepted, and rustls refuses it"
            );
            if is_valid {
                assert_eq!(
                    validate_tls_client(&config, Arc::new(IN_2030), no_roots),
                    Ok(())
                );
            }
            is_valid
        };
        // Every name of up to five characters of an alphabet that has one of each kind.
        let alphabet = ['a', 'Z', '1', '-', '_', '.', '*'];
        let mut accepted = 0;
        let mut names = vec![String::new()];
        for _ in 0..5 {
            names = names
                .iter()
                .flat_map(|name| alphabet.map(|character| format!("{name}{character}")))
                .collect();
            for name in &names {
                let is_dns = DnsName::try_from(name.to_owned()).is_ok();
                let is_valid = names.len() < 500 && check(name.to_owned());
                accepted += usize::from(is_valid);
                assert!(!is_valid || is_dns);
            }
        }
        assert!(accepted > 50, "{accepted} names say something");
        for (label, last) in [(63, 61), (64, 1), (63, 62)] {
            let label = "a".repeat(label);
            let name = format!("{label}.{label}.{label}.{}", "a".repeat(last));
            assert_eq!(check(name), last == 61);
        }
    }

    /// What `sozu-command-lib` cannot see: a certificate that is no authority.
    #[test]
    fn a_client_that_cannot_be_built_says_why_without_quoting_it() {
        let build = |tls: BackendTlsConfig| {
            let error = TlsClient::build(&tls, Arc::new(IN_2030), no_roots).expect_err("refused");
            (error, error.to_string())
        };
        let pem = |pem: &str| BackendTlsConfig {
            verification: Some(BackendTlsVerification::CaCertificates as i32),
            ca_certificates: vec![pem.to_owned()],
            ..Default::default()
        };
        let good = Authority::new().pem;
        let garbage = "-----BEGIN CERTIFICATE-----\nc3ludGhldGlj\n-----END CERTIFICATE-----\n";
        assert_eq!(build(pem(garbage)).0, TlsClientError::TrustAnchor);
        assert!(!build(pem(garbage)).1.contains("c3lud"));
        assert_eq!(build(pem("")).0, TlsClientError::Pem);
        assert_eq!(build(pem(&good[..good.len() / 2])).0, TlsClientError::Pem);
        for verification in [None, Some(0), Some(9)] {
            let tls = BackendTlsConfig {
                verification,
                ..pem(&good)
            };
            assert_eq!(build(tls).0, TlsClientError::Verification);
        }
        for verification in [None, Some(0)] {
            let tls = BackendTlsConfig {
                verification,
                ..Default::default()
            };
            assert_eq!(build(tls).0, TlsClientError::NoSystemRoots);
        }
        let tls = BackendTlsConfig {
            server_name: Some("not a name".to_owned()),
            ..pem(&good)
        };
        assert_eq!(build(tls).0, TlsClientError::ServerName);
    }

    /// A network whose connections all begin at once, on a [`Wire`] each.
    struct Lab;

    impl fmt::Debug for Wire {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("Wire")
        }
    }

    impl Network for Lab {
        type Stream = Wire;
        type Listener = std::convert::Infallible;

        fn dial(&self, _: SocketAddr, _: Option<&str>) -> io::Result<Wire> {
            Ok(Wire::default())
        }
        fn register(&self, _: &mut Wire, _: Token, _: Interest) -> io::Result<()> {
            Ok(())
        }
        fn deregister(&self, _: &mut Wire) -> io::Result<()> {
            Ok(())
        }
    }

    const CLUSTER: &str = "tls-checker-cluster";

    /// A check with this `tls`, that puts a backend down on its first failure.
    fn check(mode: HealthCheckMode, tls: Option<BackendTlsConfig>) -> HealthCheckConfig {
        HealthCheckConfig {
            uri: "/".to_owned(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 1,
            unhealthy_threshold: 1,
            mode: mode as i32,
            tls,
            ..Default::default()
        }
    }

    fn trusting(pem: &str, name: Option<&str>) -> Option<BackendTlsConfig> {
        Some(BackendTlsConfig {
            server_name: name.map(ToOwned::to_owned),
            verification: Some(BackendTlsVerification::CaCertificates as i32),
            ca_certificates: vec![pem.to_owned()],
        })
    }

    /// The backend `index` of a cluster.
    fn id(index: usize) -> String {
        format!("backend-{index:03}")
    }

    fn address(index: usize) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, 1], 8000 + index as u16))
    }

    fn add(backends: &Rc<RefCell<BackendMap>>, cluster: &str, count: usize) {
        for index in 0..count {
            let backend = Backend::new(&id(index), address(index), None, None, None);
            backends.borrow_mut().add_backend(cluster, backend);
        }
    }

    fn cluster_of(count: usize, config: HealthCheckConfig) -> Rc<RefCell<BackendMap>> {
        let backends = Rc::new(RefCell::new(BackendMap::new()));
        add(&backends, CLUSTER, count);
        backends
            .borrow_mut()
            .set_health_check_config(CLUSTER, Some(config));
        backends
    }

    fn probed(checker: &HealthChecker<Lab>, cluster: &str) -> Vec<String> {
        let probes = checker.in_flight.iter();
        let probes = probes.filter(|probe| *probe.cluster_id == *cluster);
        probes.map(|probe| probe.backend_id.to_owned()).collect()
    }

    fn global_count(name: &str) -> i64 {
        let query = QueryMetricsOptions {
            metric_names: vec![name.to_owned()],
            ..Default::default()
        };
        let answer = METRICS.with(|metrics| metrics.borrow_mut().query(&query));
        let Some(ContentType::WorkerMetrics(worker)) = answer.expect("metrics").content_type else {
            panic!("a worker answers with its metrics");
        };
        match worker
            .proxy
            .get(name)
            .and_then(|metric| metric.inner.as_ref())
        {
            Some(Inner::Count(count)) => *count,
            _ => 0,
        }
    }

    /// A turn launches as many handshakes as it may, the next ones go on in order, and the
    /// queue tells the event loop when to come back at once, and when to sleep.
    ///
    /// TO SEE THIS RED: launch the whole queue in one turn, pop it from the back, answer
    /// `true` from `has_launches_left` whatever is left, or give the date of the cycle to
    /// every probe.
    #[test]
    fn the_handshakes_of_a_large_cluster_spread_over_the_next_turns() {
        let by = Authority::new();
        let backends = cluster_of(
            80,
            check(HealthCheckMode::Tls, trusting(&by.pem, Some(NAME))),
        );
        let mut checker = HealthChecker::<Lab>::new(Arc::new(IN_2030), no_roots());
        let start = Instant::now();
        let turn = |checker: &mut HealthChecker<Lab>, turn: u64| {
            checker.poll(&backends, &Lab, start + Duration::from_millis(turn));
        };
        let all: Vec<String> = (0..80).map(id).collect();

        turn(&mut checker, 0);
        assert_eq!(probed(&checker, CLUSTER), all[..32]);
        assert!(checker.has_launches_left());

        // One of those that wait is replaced by a twin: it is not the one of this cycle.
        let gone = (id(40), address(40));
        backends
            .borrow_mut()
            .remove_backend(CLUSTER, &gone.0, &gone.1);
        let twin = Backend::new(&gone.0, gone.1, None, None, None);
        backends.borrow_mut().add_backend(CLUSTER, twin);
        turn(&mut checker, 1);
        let mut expected = all.to_owned();
        expected.remove(40);
        assert_eq!(probed(&checker, CLUSTER), expected[..64]);
        assert_eq!(
            checker.in_flight[63].started_at,
            start + Duration::from_millis(1),
            "its timeout runs from its own launch"
        );

        turn(&mut checker, 2);
        assert_eq!(probed(&checker, CLUSTER), expected);
        assert!(!checker.has_launches_left(), "the event loop may sleep");
        assert!(!checker.is_idle(&backends), "probes are in flight");
    }

    /// A large cluster does not keep the others waiting longer than its queue, even when it
    /// comes due again.
    ///
    /// TO SEE THIS RED: put the probes of a new cycle at the front of the queue.
    #[test]
    fn a_large_cluster_does_not_starve_a_small_one() {
        let by = Authority::new();
        let config = check(HealthCheckMode::Tls, trusting(&by.pem, Some(NAME)));
        let backends = cluster_of(200, config.to_owned());
        let mut checker = HealthChecker::<Lab>::new(Arc::new(IN_2030), no_roots());
        let start = Instant::now();
        checker.poll(&backends, &Lab, start);
        const SMALL: &str = "a-small-cluster";
        add(&backends, SMALL, 1);
        backends
            .borrow_mut()
            .set_health_check_config(SMALL, Some(config));
        let mut turns = 0;
        while probed(&checker, SMALL).is_empty() {
            turns += 1;
            assert!(turns <= 200 / MAX_TLS_LAUNCHES_PER_TURN, "it still waits");
            // Every launch ran out of time, and the large cluster is due every turn.
            checker.poll(
                &backends,
                &Lab,
                start + Duration::from_secs(20 * turns as u64),
            );
        }
        // In cleartext, nobody waits for a handshake.
        const PLAIN: &str = "a-plain-cluster";
        add(&backends, PLAIN, 40);
        let plain = Some(check(HealthCheckMode::Tcp, None));
        backends.borrow_mut().set_health_check_config(PLAIN, plain);
        checker.poll(
            &backends,
            &Lab,
            start + Duration::from_secs(20 * turns as u64),
        );
        assert_eq!(probed(&checker, PLAIN).len(), 40);
    }

    /// Header values that were replaced or withdrawn while a probe waited in the queue are
    /// not sent. That is no verdict on the backend, and the next cycle probes it.
    ///
    /// TO SEE THIS RED: leave `is_current` out of `launch_queued`.
    #[test]
    fn a_waiting_probe_does_not_send_values_that_were_withdrawn() {
        let by = Authority::new();
        let mut config = check(HealthCheckMode::Https, trusting(&by.pem, Some(NAME)));
        config.unhealthy_threshold = u32::MAX;
        config.headers = vec![HealthCheckHeader {
            name: "Authorization".to_owned(),
            fingerprint: String::new(),
        }];
        let issue = |value: &str| {
            let key = FingerprintKey::from_parts(Zeroizing::new([3; 32]), [4; 16]);
            let mut order = SetProtectedHealthCheck {
                cluster_id: CLUSTER.to_owned(),
                config: config.to_owned(),
                values: vec![HealthCheckHeaderValue {
                    name: "Authorization".to_owned(),
                    value: value.as_bytes().to_vec(),
                }],
            };
            let protected = ProtectedHealthCheck::from_ingress(&key, &mut order).expect("values");
            (
                protected.config().to_owned(),
                protected.headers().to_owned(),
            )
        };
        for (what, next, is_kept) in [
            ("nothing", None, true),
            ("another value", Some(Some("Bearer new")), false),
            ("no value", Some(None), false),
        ] {
            let (config, held) = issue("Bearer old");
            let backends = cluster_of(80, config);
            let hold = |held| {
                let mut map = backends.borrow_mut();
                map.protected_health_check_headers
                    .insert(CLUSTER.into(), held)
            };
            hold(held);
            let mut checker = HealthChecker::<Lab>::new(Arc::new(IN_2030), no_roots());
            let start = Instant::now();
            checker.poll(&backends, &Lab, start);
            assert_eq!(checker.in_flight.len(), MAX_TLS_LAUNCHES_PER_TURN);

            match next {
                None => {}
                Some(None) => {
                    let mut map = backends.borrow_mut();
                    map.protected_health_check_headers.remove(CLUSTER);
                }
                Some(Some(value)) => {
                    let (config, held) = issue(value);
                    let mut map = backends.borrow_mut();
                    map.set_health_check_config(CLUSTER, Some(config));
                    drop(map);
                    hold(held);
                }
            }
            checker.poll(&backends, &Lab, start + Duration::from_millis(1));
            let expected = if is_kept { 64 } else { 32 };
            assert_eq!(checker.in_flight.len(), expected, "replaced by {what}");
            assert_eq!(checker.has_launches_left(), is_kept, "replaced by {what}");
            let failures: u32 = backends.borrow().backends[CLUSTER]
                .backends
                .iter()
                .map(|backend| backend.borrow().health.consecutive_failures)
                .sum();
            assert_eq!(failures, 0, "replaced by {what}");

            // Those in flight run out of time, and the next cycle has what is held now.
            checker.poll(&backends, &Lab, start + Duration::from_secs(20));
            checker.poll(&backends, &Lab, start + Duration::from_secs(40));
            let is_probed = !probed(&checker, CLUSTER).is_empty();
            assert_eq!(is_probed, next != Some(None), "replaced by {what}");
        }
    }

    /// The same, when the cluster came due while they waited: the turn that drops them
    /// began no cycle for them, and the next one does.
    ///
    /// TO SEE THIS RED: call `check_nothing_missed` after `launch_queued` in
    /// `HealthChecker::initiate_checks`, or do not wake the cluster of a dropped probe.
    #[test]
    fn probes_dropped_after_their_interval_begin_again_on_the_next_turn() {
        let by = Authority::new();
        let mut config = check(HealthCheckMode::Https, trusting(&by.pem, Some(NAME)));
        // Those that left are still in flight when the cluster is due again.
        config.timeout = 60;
        let held = |value: &str| {
            let key = FingerprintKey::from_parts(Zeroizing::new([3; 32]), [4; 16]);
            let mut config = config.to_owned();
            config.headers = vec![HealthCheckHeader {
                name: "Authorization".to_owned(),
                fingerprint: String::new(),
            }];
            let mut order = SetProtectedHealthCheck {
                cluster_id: CLUSTER.to_owned(),
                config,
                values: vec![HealthCheckHeaderValue {
                    name: "Authorization".to_owned(),
                    value: value.as_bytes().to_vec(),
                }],
            };
            ProtectedHealthCheck::from_ingress(&key, &mut order).expect("values")
        };
        let old = held("Bearer old");
        let backends = cluster_of(80, old.config().to_owned());
        let hold = |held: ProtectedHealthCheck| {
            let mut map = backends.borrow_mut();
            map.set_health_check_config(CLUSTER, Some(held.config().to_owned()));
            map.protected_health_check_headers
                .insert(CLUSTER.into(), held.headers().to_owned());
        };
        hold(old);
        let mut checker = HealthChecker::<Lab>::new(Arc::new(IN_2030), no_roots());
        let start = Instant::now();
        checker.poll(&backends, &Lab, start);
        assert_eq!(checker.in_flight.len(), MAX_TLS_LAUNCHES_PER_TURN);

        hold(held("Bearer new"));
        let late = start + Duration::from_secs(30);
        checker.poll(&backends, &Lab, late);
        assert_eq!(checker.in_flight.len(), MAX_TLS_LAUNCHES_PER_TURN);
        assert!(!checker.has_launches_left());
        checker.poll(&backends, &Lab, late + Duration::from_millis(1));
        assert_eq!(checker.in_flight.len(), 2 * MAX_TLS_LAUNCHES_PER_TURN);
        assert!(checker.has_launches_left(), "the last 16");
    }

    /// A mode that this worker does not know is never probed in cleartext.
    ///
    /// TO SEE THIS RED: read it as `HTTP` in `probe_kind`.
    #[test]
    fn a_check_of_an_unknown_mode_probes_nothing() {
        let mut config = check(HealthCheckMode::Http, None);
        config.mode = 4;
        let backends = cluster_of(2, config);
        let mut checker = HealthChecker::<Lab>::new(Arc::new(IN_2030), no_roots());
        checker.poll(&backends, &Lab, Instant::now());
        assert!(checker.in_flight.is_empty() && !checker.has_launches_left());
    }

    /// TO SEE THIS RED: leave the queue, or the client, alone in `remove_cluster`.
    #[test]
    fn a_check_that_goes_away_leaves_nothing_behind() {
        let by = Authority::new();
        let config = check(HealthCheckMode::Tls, trusting(&by.pem, Some(NAME)));
        let backends = cluster_of(80, config);
        let mut checker = HealthChecker::<Lab>::new(Arc::new(IN_2030), no_roots());
        let now = Instant::now();
        checker.poll(&backends, &Lab, now);
        assert!(checker.has_launches_left() && checker.tls.contains_key(CLUSTER));

        let mut protected = ProtectedWorker::default();
        checker.stop_checking(CLUSTER, &mut protected, &mut backends.borrow_mut());
        assert!(!checker.has_launches_left(), "nothing keeps the loop awake");
        assert!(checker.tls.is_empty(), "the client went with its check");
        assert!(checker.in_flight.is_empty());
        assert!(checker.is_idle(&backends));
        checker.poll(&backends, &Lab, now);
        assert!(checker.in_flight.is_empty());
    }

    /// TO SEE THIS RED: build the client at every change, or never again.
    #[test]
    fn a_client_is_built_again_only_when_its_tls_changes() {
        let (by, other) = (Authority::new(), Authority::new());
        let mut config = check(HealthCheckMode::Tls, trusting(&by.pem, Some(NAME)));
        let backends = cluster_of(1, config.to_owned());
        let mut checker = HealthChecker::<Lab>::new(Arc::new(IN_2030), no_roots());
        let now = Instant::now();
        let mut client_of = |config: &HealthCheckConfig| {
            let config = Some(config.to_owned());
            backends
                .borrow_mut()
                .set_health_check_config(CLUSTER, config);
            checker.poll(&backends, &Lab, now);
            let held = checker.tls.get(CLUSTER);
            held.map(|held| Arc::clone(&held.client.as_ref().expect("a client").config))
        };
        let first = client_of(&config).expect("a client");
        config.unhealthy_threshold = 7;
        let kept = client_of(&config).expect("a client");
        assert!(Arc::ptr_eq(&first, &kept), "a threshold changes no client");
        config.tls = trusting(&other.pem, Some(NAME));
        let replaced = client_of(&config).expect("a client");
        assert!(!Arc::ptr_eq(&first, &replaced), "other authorities do");
        assert!(client_of(&check(HealthCheckMode::Tcp, None)).is_none());
    }

    /// A worker that cannot build the client says nothing of the backends, and never asks
    /// them in cleartext.
    ///
    /// TO SEE THIS RED: probe without a client in `initiate_checks`, or leave the metric out.
    #[test]
    fn a_check_without_a_client_probes_nothing() {
        let garbage = "-----BEGIN CERTIFICATE-----\nc3ludGhldGlj\n-----END CERTIFICATE-----\n";
        // A certificate that is none, and a system that has no root.
        for tls in [
            trusting(garbage, Some(NAME)),
            Some(BackendTlsConfig::default()),
        ] {
            let backends = cluster_of(2, check(HealthCheckMode::Https, tls));
            let mut checker = HealthChecker::<Lab>::new(Arc::new(IN_2030), no_roots());
            let start = Instant::now();
            let before = global_count(TLS_CLIENT_ERROR);
            for turn in 0..3 {
                checker.poll(&backends, &Lab, start + Duration::from_secs(20 * turn));
                // Between two cycles, nothing is counted.
                checker.poll(&backends, &Lab, start + Duration::from_secs(20 * turn));
            }
            assert_eq!(global_count(TLS_CLIENT_ERROR) - before, 3, "one per cycle");
            assert!(checker.in_flight.is_empty() && !checker.has_launches_left());
            let backends = backends.borrow();
            let mut list = backends.backends[CLUSTER].backends.iter();
            assert!(list.all(|backend| backend.borrow().health.is_healthy()));
        }
    }

    /// A check that loses its authorities trusts more of them than it did, which an
    /// operator may not have meant. It is said once, and of no other change.
    ///
    /// TO SEE THIS RED: leave the warning out of `HealthChecker::update_tls`, or any of its
    /// three conditions.
    #[test]
    fn a_check_that_loses_its_authorities_is_told_of() {
        let (by, other) = (Authority::new(), Authority::new());
        let mut store = RootCertStore::empty();
        let authority = CertificateDer::from_pem_slice(by.pem.as_bytes());
        store
            .add(authority.expect("a certificate"))
            .expect("a trust anchor");
        let store = Arc::new(store);

        let given = trusting(&by.pem, Some(NAME));
        let system = |verification: Option<BackendTlsVerification>| {
            Some(BackendTlsConfig {
                server_name: Some(NAME.to_owned()),
                verification: verification.map(|verification| verification as i32),
                ca_certificates: Vec::new(),
            })
        };
        let roots = system(Some(BackendTlsVerification::SystemRoots));
        let anyone = system(Some(BackendTlsVerification::None));
        let changes = [
            ("lost", &store, given.to_owned(), roots.to_owned()),
            ("absent", &store, given.to_owned(), system(None)),
            ("rootless", &no_roots(), given.to_owned(), roots.to_owned()),
            (
                "replaced",
                &store,
                given.to_owned(),
                trusting(&other.pem, Some(NAME)),
            ),
            ("unverified", &store, given.to_owned(), anyone.to_owned()),
            ("gained", &store, roots.to_owned(), given),
            ("never", &store, anyone, roots),
        ]
        .map(|(name, store, before, after)| (name, Arc::clone(store), before, after));

        let output = crate::capture_test_logs(move || {
            for (name, store, before, after) in changes {
                let mut checker = HealthChecker::<Lab>::new(Arc::new(IN_2030), store);
                // The last one changes nothing.
                for tls in [before, after.to_owned(), after] {
                    checker.update_tls(&name.into(), &check(HealthCheckMode::Https, tls));
                }
            }
            warn!("the end of the test");
        });
        assert!(output.contains("the end of the test"), "{output}");
        let told = |name: &str| {
            let warning = format!("of cluster {name} are now verified with the root certificates");
            output.matches(&warning).count()
        };
        for name in ["lost", "absent"] {
            assert_eq!(told(name), 1, "{name}: {output}");
        }
        for name in ["rootless", "replaced", "unverified", "gained", "never"] {
            assert_eq!(told(name), 0, "{name}: {output}");
        }
    }

    /// `alpn` wins over the `http2` of the cluster, and one value says what TLS offers, how
    /// the request is written and how the response is read.
    ///
    /// TO SEE THIS RED: read `cluster_http2` alone in `initiate_checks`.
    #[test]
    fn a_check_speaks_its_own_http_version_or_the_one_of_the_cluster() {
        let by = Authority::new();
        let server = by.server(&[dns(NAME)], &[b"h2", b"http/1.1"]);
        for (alpn, http2, expected) in [
            (None, false, false),
            (None, true, true),
            (Some(HealthCheckAlpn::Http11), true, false),
            (Some(HealthCheckAlpn::H2), false, true),
        ] {
            let mut config = check(HealthCheckMode::Https, trusting(&by.pem, Some(NAME)));
            config.alpn = alpn.map(|alpn| alpn as i32);
            let backends = cluster_of(1, config);
            backends.borrow_mut().set_cluster_http2(CLUSTER, http2);
            let mut checker = HealthChecker::<Lab>::new(Arc::new(IN_2030), no_roots());
            let now = Instant::now();
            checker.poll(&backends, &Lab, now);
            assert_eq!(checker.in_flight[0].h2c, expected, "{alpn:?} {http2}");

            let mut backend = ServerConnection::new(Arc::clone(&server)).expect("a backend");
            let mut heard = Vec::new();
            for _ in 0..4 {
                let probe = &mut checker.in_flight[0];
                let sent = std::mem::take(&mut probe.stream.to_backend);
                let mut sent = &sent[..];
                while !sent.is_empty() {
                    backend.read_tls(&mut sent).expect("a slice");
                    backend.process_new_packets().expect("a good record");
                }
                let _ = backend.reader().read_to_end(&mut heard);
                while backend.wants_write() {
                    let mut records = Vec::new();
                    backend.write_tls(&mut records).expect("a vector");
                    probe.stream.from_backend.extend(records);
                }
                let token = probe.token;
                checker.ready(token);
                checker.poll(&backends, &Lab, now);
            }
            assert_eq!(backend.alpn_protocol(), Some(protocol(expected)));
            let (preface, line) = (&b"PRI * HTTP/2.0"[..], &b"GET / HTTP/1.1"[..]);
            assert!(
                heard.starts_with(if expected { preface } else { line }),
                "{alpn:?} {http2}"
            );
        }
    }

    /// The reason in the log line of a backend that goes DOWN.
    #[test]
    fn a_failure_says_where_the_probe_stopped() {
        let by = Authority::new();
        let mut meeting = Meeting::new(
            by.client(Some(NAME)),
            "192.0.2.1",
            Some(false),
            &by.server(&[dns(NAME)], &[]),
        );
        let timeout = |meeting: &Meeting| ProbeFailure::Timeout(meeting.probe.stage()).to_string();
        assert_eq!(timeout(&meeting), "timeout during the connection");
        assert_eq!(meeting.advance(), None);
        assert_eq!(timeout(&meeting), "timeout during the TLS handshake");
        assert_eq!(meeting.settle(), None);
        assert_eq!(timeout(&meeting), "timeout during the response");
    }
}
