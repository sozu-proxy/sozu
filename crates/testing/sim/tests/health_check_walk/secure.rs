//! The TLS of the backends: what each of them shows of itself, what a probe asks of
//! that, and the side of a connection that a backend has. It is the server of `rustls`,
//! which decrypts what a probe sends, and says how far it let the probe go.

use std::{collections::VecDeque, io::Read, io::Write, sync::Arc};

use rustls::{
    Error, ProtocolVersion, RootCertStore, ServerConfig, ServerConnection,
    pki_types::{CertificateDer, PrivateKeyDer, UnixTime, pem::PemObject},
    time_provider::TimeProvider,
    version::{TLS12, TLS13},
};
use sozu_command_lib::proto::command::{BackendTlsConfig, BackendTlsVerification};

/// The authority of the backends, and another one.
pub const CA: &str = include_str!("../../../e2e/assets/health_tls/ca.pem");
pub const OTHER_CA: &str = include_str!("../../../e2e/assets/health_tls/other-ca.pem");
/// The name of the backends.
pub const NAME: &str = "app.internal";

/// An RSA key, whose signatures all have one length: two runs of a seed send as many
/// bytes.
const KEY: &str = include_str!("../../../e2e/assets/health_tls/key.pem");

/// The first byte of a connection that begins with a ClientHello (RFC 8446 §5.1).
pub const HANDSHAKE: u8 = 22;

/// The date of the simulation, 2030-01-01: the certificates are valid for a century, and
/// two runs of a seed judge them alike.
#[derive(Debug)]
pub struct Date;

impl TimeProvider for Date {
    fn current_time(&self) -> Option<UnixTime> {
        let date = std::time::Duration::from_secs(1_893_456_000);
        Some(UnixTime::since_unix_epoch(date))
    }
}

/// What the system of the simulation trusts: [`CA`], and nothing of the machine it runs on.
pub fn system_roots() -> Arc<RootCertStore> {
    let mut roots = RootCertStore::empty();
    let authority = CertificateDer::from_pem_slice(CA.as_bytes()).expect("a certificate");
    roots.add(authority).expect("a trust anchor");
    Arc::new(roots)
}

/// The certificate that a backend shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Credential {
    /// Its name and its address, from [`CA`].
    Whole,
    /// Its name only.
    Named,
    /// The address of another one.
    Elsewhere,
    /// Its name, from [`OTHER_CA`].
    Stranger,
}

/// The versions of HTTP that a backend agrees to in a handshake (ALPN).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Protocols {
    Both,
    Http1,
    /// It knows nothing of ALPN.
    Unsaid,
}

/// What a backend shows to a client of TLS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Front {
    pub credential: Credential,
    pub protocols: Protocols,
    /// It does not know TLS 1.3.
    pub is_old: bool,
}

impl Front {
    pub fn server(self) -> Arc<ServerConfig> {
        let certificate = match self.credential {
            Credential::Whole => include_str!("../../../e2e/assets/health_tls/simulated.pem"),
            Credential::Named => include_str!("../../../e2e/assets/health_tls/app.pem"),
            Credential::Elsewhere => include_str!("../../../e2e/assets/health_tls/address-1.pem"),
            Credential::Stranger => include_str!("../../../e2e/assets/health_tls/stranger.pem"),
        };
        let certificate = CertificateDer::from_pem_slice(certificate.as_bytes());
        let key = PrivateKeyDer::from_pem_slice(KEY.as_bytes()).expect("a key");
        let version = if self.is_old { &TLS12 } else { &TLS13 };
        let provider = Arc::new(sozu_proto::crypto::default_provider());
        let mut server = ServerConfig::builder_with_details(provider, Arc::new(Date))
            .with_protocol_versions(&[version])
            .expect("the provider has it")
            .with_no_client_auth()
            .with_single_cert(vec![certificate.expect("a certificate")], key)
            .expect("the key is the one of the certificate");
        let protocols: &[&[u8]] = match self.protocols {
            Protocols::Both => &[b"h2", b"http/1.1"],
            Protocols::Http1 => &[b"http/1.1"],
            Protocols::Unsaid => &[],
        };
        server.alpn_protocols = protocols.iter().map(|name| name.to_vec()).collect();
        Arc::new(server)
    }
}

/// What a probe asks of TLS.
#[derive(Clone, Debug)]
pub struct Demand {
    pub tls: BackendTlsConfig,
    /// The version of HTTP that it speaks. `None` when the handshake is all it wants.
    pub http2: Option<bool>,
}

impl Demand {
    /// Whether the probe trusts the backend that shows this.
    pub fn trusts(&self, credential: Credential) -> bool {
        if self.tls.verification == Some(BackendTlsVerification::None.into()) {
            return true;
        }
        let authority = match credential {
            Credential::Stranger => OTHER_CA,
            _ => CA,
        };
        let proves_it = match credential {
            Credential::Whole => true,
            Credential::Named | Credential::Stranger => self.tls.server_name.is_some(),
            Credential::Elsewhere => false,
        };
        // `None`: the check relies on the system.
        let trusted = self.tls.ca_certificates.first();
        proves_it && trusted.map_or(CA, String::as_str) == authority
    }

    /// Whether both sides find a version of HTTP. A client that wants HTTP/2 needs to be
    /// told so (RFC 9113 §3.2).
    pub fn agrees(&self, protocols: Protocols) -> bool {
        self.http2 != Some(true) || protocols == Protocols::Both
    }

    pub fn accepts(&self, front: Front) -> bool {
        self.trusts(front.credential) && self.agrees(front.protocols)
    }
}

/// What the last byte of a packet brings to the probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Brings {
    /// Nothing that it waits for.
    Nothing,
    /// The proof of who the backend is.
    Proof,
    /// The end of the handshake of the backend. With TLS 1.3, the proof comes with it.
    Ready,
    /// The reason why the backend does not go on.
    Refusal,
    /// This many bytes of the answer.
    Bytes(usize),
}

/// How much of a handshake arrived.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    /// The backend began to answer.
    pub something: bool,
    /// All that says who it is.
    pub proof: bool,
    /// All that it has to say before the answer.
    pub ready: bool,
    /// It does not go on.
    pub refusal: bool,
}

/// The backend's side of a TLS connection.
#[derive(Debug)]
pub struct Session {
    server: ServerConnection,
    /// What it has to send, whole records.
    outgoing: VecDeque<(Vec<u8>, Brings)>,
    /// Whether it answered the ClientHello, and whether it ended its handshake.
    greeted: bool,
    ended: bool,
    /// One of the two sides gave up.
    is_over: bool,
    pub shown: Shown,
}

impl Session {
    pub fn new(config: &Arc<ServerConfig>) -> Self {
        Session {
            server: ServerConnection::new(Arc::clone(config)).expect("a server"),
            outgoing: VecDeque::new(),
            greeted: false,
            ended: false,
            is_over: false,
            shown: Shown::default(),
        }
    }

    /// The name that the probe asked for, once it said it.
    pub fn asked_for(&self) -> Option<Option<&str>> {
        self.greeted.then(|| self.server.server_name())
    }

    /// Hear what the probe sent. The answer is what it said inside TLS.
    pub fn hear(&mut self, mut wire: &[u8]) -> Vec<u8> {
        let mut said = Vec::new();
        while !wire.is_empty() && !self.is_over {
            self.server.read_tls(&mut wire).expect("a slice gives it");
            let error = self.server.process_new_packets().err();
            self.is_over = error.is_some();
            // The end of the plaintext is an error, whatever came before it.
            let _ = self.server.reader().read_to_end(&mut said);
            let refuses = error.is_some_and(|error| !matches!(error, Error::AlertReceived(_)));
            self.speak(refuses);
        }
        said
    }

    /// Put `bytes`, which are not many, in one record.
    pub fn say(&mut self, bytes: &[u8]) {
        assert!(self.ended && !bytes.is_empty(), "the handshake is over");
        self.server.writer().write_all(bytes).expect("room for it");
        let record = self.take_records();
        self.outgoing
            .push_back((record, Brings::Bytes(bytes.len())));
    }

    /// Forget the end of what it has to say, and all that would come next.
    pub fn falter(&mut self, length: usize) {
        self.outgoing.truncate(1);
        if let Some((bytes, brings)) = self.outgoing.front_mut() {
            bytes.truncate(length);
            *brings = Brings::Nothing;
        }
        self.outgoing.retain(|(bytes, _)| !bytes.is_empty());
        self.is_over = true;
    }

    /// How long the next packet is.
    pub fn next_length(&self) -> Option<usize> {
        self.outgoing.front().map(|(bytes, _)| bytes.len())
    }

    /// The next `size` bytes leave. The answer is them, and how many bytes the probe can
    /// decrypt that it could not before.
    pub fn send(&mut self, size: usize) -> (Vec<u8>, usize) {
        let (bytes, brings) = self.outgoing.front_mut().expect("something to say");
        let (piece, brings) = (bytes.drain(..size).collect(), *brings);
        self.shown.something = true;
        if !bytes.is_empty() {
            return (piece, 0);
        }
        self.outgoing.pop_front();
        let mut brought = 0;
        match brings {
            Brings::Nothing => {}
            Brings::Proof => self.shown.proof = true,
            Brings::Ready => (self.shown.proof, self.shown.ready) = (true, true),
            Brings::Refusal => self.shown.refusal = true,
            Brings::Bytes(size) => brought = size,
        }
        (piece, brought)
    }

    /// Queue what the server answers to what it heard.
    fn speak(&mut self, refuses: bool) {
        let records = self.take_records();
        if records.is_empty() {
            return;
        }
        let is_old = self.server.protocol_version() == Some(ProtocolVersion::TLSv1_2);
        let brings = if refuses {
            Brings::Refusal
        } else if !std::mem::replace(&mut self.greeted, true) && is_old {
            Brings::Proof
        } else if !self.ended && (!is_old || !self.server.is_handshaking()) {
            self.ended = true;
            Brings::Ready
        } else {
            // A ticket for another connection, which no probe uses.
            Brings::Nothing
        };
        self.outgoing.push_back((records, brings));
    }

    fn take_records(&mut self) -> Vec<u8> {
        let mut records = Vec::new();
        while self.server.wants_write() {
            let written = self.server.write_tls(&mut records);
            written.expect("a vector takes it");
        }
        records
    }
}
