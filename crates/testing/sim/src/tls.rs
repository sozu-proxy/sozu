//! Both ends of a TLS connection, for the harnesses that simulate one.
//!
//! The harness has a [`TlsClient`], which speaks in records. It decides how many bytes
//! of them leave at a time, and the client says what each piece completed: a proxy can
//! read nothing of a record before its last byte is there. The client meets the proxy
//! with a [`TlsClient::hello`] of its own. A harness that only looks at what comes after
//! the handshake takes one from [`Handshake`], which settles a connection in memory, and
//! gives the proxy the session that a worker would have by then.
//!
//! The session of a proxy has its end as a [`Secured`].

use std::{
    collections::VecDeque,
    io::{self, IoSlice, Read, Write},
    net::{Shutdown, SocketAddr},
    sync::Arc,
};

use rustls::{
    CertificateError, ClientConfig, ClientConnection, ConnectionCommon, DigitallySignedStruct,
    Error, NamedGroup, ProtocolVersion, ServerConfig, ServerConnection, SignatureScheme,
    SupportedProtocolVersion,
    client::{
        Resumption,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
    version::TLS13,
};
use sozu_proto::{
    socket::{FrontRustls, SocketResult, TransportProtocol},
    transport::{HttpsStream, Transport},
};

use crate::net::SimStream;

/// A certificate for tests, whose name is [`HOST`]. Its key is one of RSA, whose
/// signatures all have one length: two runs of a seed send as many bytes.
pub const CERTIFICATE: &str = include_str!("../../../lib/assets/cert_test.pem");
pub const KEY: &str = include_str!("../../../lib/assets/key_test.pem");
pub const HOST: &str = "test.local";

/// The size of the header of a record: its type, its version and its length.
const HEADER: usize = 5;

/// The record that a client of TLS 1.3 sends somewhere before its `Finished`, for those on
/// the way who only know TLS 1.2 (RFC 8446, appendix D.4). A proxy ignores it.
const CHANGE_CIPHER_SPEC: [u8; 6] = [20, 3, 3, 0, 1, 1];

/// How many times in a row a client may change its keys. `rustls` takes one more for an
/// attack, and counts again from the next bytes.
const KEYS_IN_A_ROW: usize = 32;

/// What both sides agreed on before they met.
pub struct Handshake {
    server: Arc<ServerConfig>,
    client: Arc<ClientConfig>,
    most: usize,
}

impl Handshake {
    /// The client puts up to `most` bytes in one record.
    ///
    /// # Panics
    ///
    /// When `rustls` refuses it: it takes from 27 to 16,384 bytes.
    pub fn new(most: usize) -> Self {
        let mut provider = sozu_proto::crypto::default_provider();
        // One group on both sides, so that no provider asks for another round.
        provider.kx_groups.truncate(1);
        let provider = Arc::new(provider);
        let mut server = server_config(Arc::clone(&provider), &[&TLS13]);
        // Nothing is left to send once the handshake is over.
        server.send_tls13_tickets = 0;
        Handshake {
            server: Arc::new(server),
            client: Arc::new(client_config(provider, &[&TLS13], true, most)),
            most,
        }
    }

    /// A connection whose handshake is over, with nothing on its way.
    pub fn settle(&self) -> (ServerConnection, TlsClient) {
        let mut server = ServerConnection::new(Arc::clone(&self.server)).expect("a server");
        let mut client =
            ClientConnection::new(Arc::clone(&self.client), server_name()).expect("a client");
        while server.is_handshaking() || client.is_handshaking() || client.wants_write() {
            pass(&mut client, &mut server);
            pass(&mut server, &mut client);
        }
        assert!(!server.wants_write(), "the server still has to speak");
        (server, TlsClient::new(client, self.most))
    }
}

/// What a client offers in its ClientHello, and what it makes of the answer.
#[derive(Clone, Debug)]
pub struct Offer {
    pub versions: Vec<&'static SupportedProtocolVersion>,
    /// The client brings a key for the first one. A server that wants another asks for a
    /// second ClientHello.
    pub groups: Vec<NamedGroup>,
    pub protocols: Vec<&'static str>,
    /// Whether it takes the certificate of the server.
    pub trusts: bool,
    /// How many bytes it puts in one record, at most.
    pub most: usize,
}

/// A server that shows [`CERTIFICATE`].
fn server_config(
    provider: Arc<CryptoProvider>,
    versions: &[&'static SupportedProtocolVersion],
) -> ServerConfig {
    let certificate = CertificateDer::from_pem_slice(CERTIFICATE.as_bytes());
    let certificate = certificate.expect("a certificate");
    let key = PrivateKeyDer::from_pem_slice(KEY.as_bytes()).expect("its key");
    ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .expect("the provider has these versions")
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .expect("the key is the one of the certificate")
}

fn client_config(
    provider: Arc<CryptoProvider>,
    versions: &[&'static SupportedProtocolVersion],
    trusts: bool,
    most: usize,
) -> ClientConfig {
    let verifier = Arc::new(Verifier {
        provider: Arc::clone(&provider),
        trusts,
    });
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .expect("the provider has these versions")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.resumption = Resumption::disabled();
    config.max_fragment_size = Some(most + HEADER);
    config
}

fn server_name() -> ServerName<'static> {
    ServerName::try_from(HOST).expect("a name")
}

/// Everything that one side has to send reaches the other one.
fn pass<A, B>(from: &mut ConnectionCommon<A>, to: &mut ConnectionCommon<B>) {
    let mut wire = Vec::new();
    while from.wants_write() {
        from.write_tls(&mut wire).expect("a vector takes it");
    }
    let mut wire = &wire[..];
    while !wire.is_empty() {
        to.read_tls(&mut wire).expect("a slice gives it");
        to.process_new_packets().expect("a good record");
    }
}

/// What a record brings to the proxy, once all of it is there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Brings {
    /// Nothing.
    Nothing,
    /// A ClientHello: the first one, or the one that the proxy asked for.
    Hello,
    /// The last word of the client in the handshake (`Finished`), and the records that
    /// come with it.
    Finished,
    /// The reason why the client does not go on.
    Alert,
    /// The bytes of the client, up to this offset.
    Bytes(usize),
    /// The next keys of the client. It asks for new ones of the proxy, which come in
    /// front of its next bytes.
    Keys,
    /// The end of what the client says (`close_notify`).
    End,
    /// Nothing: the record was damaged, and the connection cannot go on.
    Damage,
}

/// The client of a connection.
#[derive(Debug)]
pub struct TlsClient {
    session: ClientConnection,
    /// How many bytes it puts in one record, at most.
    most: usize,
    /// The records that have not left.
    outgoing: Vec<u8>,
    /// How long each of them still is, and what it brings.
    records: VecDeque<(usize, Brings)>,
    /// How many bytes it put in records.
    said: usize,
    /// How many times it changed its keys since then.
    changes: usize,
}

impl TlsClient {
    /// A client that has its ClientHello to send, and asks for [`HOST`].
    ///
    /// # Panics
    ///
    /// When `rustls` refuses the offer: it wants a version, and a group for it.
    pub fn hello(offer: &Offer) -> Self {
        let mut provider = sozu_proto::crypto::default_provider();
        let known = provider.kx_groups;
        let group = |name: &NamedGroup| {
            let group = known.iter().find(|group| group.name() == *name);
            *group.unwrap_or_else(|| panic!("the provider has no {name:?}"))
        };
        provider.kx_groups = offer.groups.iter().map(group).collect();
        let provider = Arc::new(provider);
        let mut config = client_config(provider, &offer.versions, offer.trusts, offer.most);
        let protocols = offer.protocols.iter();
        config.alpn_protocols = protocols.map(|name| name.as_bytes().to_vec()).collect();
        let session = ClientConnection::new(Arc::new(config), server_name()).expect("a client");
        let mut client = Self::new(session, offer.most);
        client.push(Brings::Hello);
        client
    }

    fn new(session: ClientConnection, most: usize) -> Self {
        TlsClient {
            session,
            most,
            outgoing: Vec::new(),
            records: VecDeque::new(),
            said: 0,
            changes: 0,
        }
    }

    /// Whether its handshake is over, so that it may speak.
    pub fn is_ready(&self) -> bool {
        !self.session.is_handshaking()
    }

    /// The protocol that both sides chose (ALPN), once the client knows it.
    pub fn protocol(&self) -> Option<&[u8]> {
        self.session.alpn_protocol()
    }

    /// Put `bytes` in records.
    pub fn say(&mut self, bytes: &[u8]) {
        self.session.writer().write_all(bytes).expect("room for it");
        let end = self.said + bytes.len();
        let mut from = self.outgoing.len();
        self.make_records();
        while let Some(length) = record(&self.outgoing[from..]) {
            self.said = end.min(self.said + self.most);
            self.records.push_back((length, Brings::Bytes(self.said)));
            self.changes = 0;
            from += length;
        }
        assert_eq!(self.said, end, "the client keeps some bytes for itself");
    }

    /// Whether the proxy takes another [`Self::change_keys`].
    pub fn may_change_keys(&self) -> bool {
        self.changes < KEYS_IN_A_ROW
    }

    /// Change the keys, and ask the proxy to change its own.
    pub fn change_keys(&mut self) {
        self.session.refresh_traffic_keys().expect("TLS 1.3 has it");
        self.push(Brings::Keys);
        self.changes += 1;
    }

    /// Say that nothing comes behind.
    pub fn end(&mut self) {
        self.session.send_close_notify();
        self.push(Brings::End);
    }

    /// Send a record that the proxy cannot open.
    pub fn damage(&mut self) {
        self.session.writer().write_all(b"?").expect("room for it");
        self.push(Brings::Bytes(self.said));
        self.spoil();
    }

    /// Damage the end of what it has to send.
    pub fn spoil(&mut self) {
        *self.outgoing.last_mut().expect("a record") ^= 1;
        self.records.back_mut().expect("a record").1 = Brings::Damage;
    }

    /// Tell the proxy why it does not go on, after [`Self::hear`] said so. The proxy hears
    /// nothing else from it.
    pub fn give_up(&mut self) {
        self.push(Brings::Alert);
    }

    /// Hear something that was damaged on its way, and [`Self::give_up`]. The answer is what
    /// is wrong with it.
    pub fn sound_the_alarm(&mut self) -> Error {
        // Longer than any record, one that is half there included.
        let mut noise = &[0; 1 << 15][..];
        let error = loop {
            let size = self.session.read_tls(&mut noise).expect("room for it");
            assert!(size > 0, "the client takes noise for a record");
            if let Err(error) = self.session.process_new_packets() {
                break error;
            }
        };
        self.give_up();
        error
    }

    /// The bytes that it has to send.
    pub fn outgoing(&self) -> &[u8] {
        &self.outgoing
    }

    /// What the end of [`Self::outgoing`] brings.
    pub fn brings_last(&self) -> Option<Brings> {
        self.records.back().map(|(_, brings)| *brings)
    }

    /// The first `size` of [`Self::outgoing`] left. The answer is what the proxy can
    /// read now, and could not before.
    pub fn left(&mut self, mut size: usize) -> Vec<Brings> {
        self.outgoing.drain(..size);
        let mut complete = Vec::new();
        while let Some((length, brings)) = self.records.front_mut() {
            if size < *length {
                *length -= size;
                break;
            }
            size -= *length;
            complete.push(*brings);
            self.records.pop_front();
        }
        complete
    }

    /// The bytes of the proxy that `wire` completes, or the reason why the connection
    /// cannot go on. During the handshake the client answers at once, with the next thing
    /// that it has to send. What comes behind the `close_notify` of the proxy is ignored
    /// (RFC 8446, section 6.1).
    pub fn hear(&mut self, mut wire: &[u8]) -> Result<Vec<u8>, Error> {
        let mut heard = Vec::new();
        while !wire.is_empty() && !self.is_told_the_end() {
            let was_ready = self.is_ready();
            self.session.read_tls(&mut wire).expect("a slice gives it");
            let state = self.session.process_new_packets()?;
            if !was_ready && self.session.wants_write() {
                let from = self.outgoing.len();
                self.make_records();
                let brings = match &self.outgoing[from..] {
                    records if holds_a_hello(records) => Brings::Hello,
                    records if records == CHANGE_CIPHER_SPEC => Brings::Nothing,
                    _ => Brings::Finished,
                };
                self.records.push_back((self.outgoing.len() - from, brings));
            }
            let from = heard.len();
            heard.resize(from + state.plaintext_bytes_to_read(), 0);
            let mut reader = self.session.reader();
            reader.read_exact(&mut heard[from..]).expect("it is there");
        }
        Ok(heard)
    }

    /// Whether the proxy said that nothing comes behind.
    pub fn is_told_the_end(&mut self) -> bool {
        let state = self.session.process_new_packets();
        state.is_ok_and(|state| state.peer_has_closed())
    }

    fn push(&mut self, brings: Brings) {
        let from = self.outgoing.len();
        self.make_records();
        self.records.push_back((self.outgoing.len() - from, brings));
    }

    fn make_records(&mut self) {
        while self.session.wants_write() {
            let written = self.session.write_tls(&mut self.outgoing);
            written.expect("a vector takes it");
        }
    }
}

/// How long the record at the start of `wire` is, if there is one.
fn record(wire: &[u8]) -> Option<usize> {
    let length = wire.get(3..HEADER)?;
    Some(HEADER + usize::from(u16::from_be_bytes([length[0], length[1]])))
}

/// Whether these records begin with a ClientHello (RFC 8446, sections 4 and 5.1). The
/// others may be encrypted, and look like one by chance.
fn holds_a_hello(wire: &[u8]) -> bool {
    let wire = wire.strip_prefix(&CHANGE_CIPHER_SPEC).unwrap_or(wire);
    matches!(wire, [22, _, _, _, _, 1, ..])
}

/// What carries the TLS of a client to the session of a proxy. [`FrontRustls`] is a
/// [`Transport`] only over a socket of the kernel, which its log lines name. This one runs
/// the same code, and logs nothing.
#[derive(Debug)]
pub struct Secured(FrontRustls<SimStream>);

impl HttpsStream for SimStream {
    type Secured = Secured;
}

impl From<FrontRustls<SimStream>> for Secured {
    /// # Panics
    ///
    /// When the session leaves the handshake while `rustls` still holds the end of it, which
    /// would then wait for the next thing that the proxy says.
    fn from(front: FrontRustls<SimStream>) -> Self {
        let is_written = !front.holds_records();
        assert!(
            is_written,
            "a session leaves its handshake before it wrote the end of it"
        );
        Secured(front)
    }
}

impl AsRef<FrontRustls<SimStream>> for Secured {
    fn as_ref(&self) -> &FrontRustls<SimStream> {
        &self.0
    }
}

impl AsMut<FrontRustls<SimStream>> for Secured {
    fn as_mut(&mut self) -> &mut FrontRustls<SimStream> {
        &mut self.0
    }
}

impl Transport for Secured {
    fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
        let (size, result, _) = self.0.read_plaintext(buf);
        (size, result)
    }

    fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        let (size, result, _) = self.0.write_plaintext(buf);
        (size, result)
    }

    fn socket_write_vectored(&mut self, bufs: &[IoSlice]) -> (usize, SocketResult) {
        let (size, result, _) = self.0.write_plaintext_vectored(bufs);
        (size, result)
    }

    fn socket_write_then_close(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        let (size, result, _) = self.0.write_plaintext_then_close(buf);
        (size, result)
    }

    fn socket_wants_write(&self) -> bool {
        self.0.holds_records()
    }

    fn bytes_sent(&self) -> Option<usize> {
        Some(self.0.bytes_sent)
    }

    fn forget_empty_socket(&mut self) {
        self.0.recv_memory.forget_empty_socket();
    }

    fn discard_pending(&mut self) {
        self.0.peer_reset = true;
    }

    fn socket_close(&mut self) {
        self.0.session.send_close_notify();
    }

    fn protocol(&self) -> TransportProtocol {
        match self.0.session.protocol_version() {
            Some(ProtocolVersion::TLSv1_2) => TransportProtocol::Tls1_2,
            _ => TransportProtocol::Tls1_3,
        }
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.0.configured_peer
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        self.0.stream.local_addr()
    }

    fn raw_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.stream.raw_read(buf)
    }

    fn raw_write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.stream.raw_write(buf)
    }

    fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.stream.peek(buf)
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.0.stream.shutdown(how)
    }

    fn connect_outcome(&self) -> io::Result<bool> {
        self.0.stream.connect_outcome()
    }

    fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.0.stream.set_nodelay(nodelay)
    }
}

/// The client asks who the server is. It takes any answer, or none.
#[derive(Debug)]
struct Verifier {
    provider: Arc<CryptoProvider>,
    trusts: bool,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        match self.trusts {
            true => Ok(ServerCertVerified::assertion()),
            false => Err(CertificateError::UnknownIssuer.into()),
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let algorithms = self.provider.signature_verification_algorithms;
        algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls::{
        AlertDescription, CertificateError, Error, NamedGroup, ServerConfig, ServerConnection,
        version::{TLS12, TLS13},
    };

    use super::{
        Brings, HEADER, Handshake, KEYS_IN_A_ROW, Offer, Read, TlsClient, Write, server_config,
    };

    /// What TLS 1.3 puts behind the bytes of a record: the type of its content and the tag
    /// that seals it (RFC 8446, section 5.2).
    const SEAL: usize = 17;

    /// How the handshake of a client went.
    struct Meeting {
        client: TlsClient,
        /// What the client sent.
        brought: Vec<Brings>,
        /// Why each side refused the other one.
        server_refused: Option<Error>,
        client_refused: Option<Error>,
    }

    impl Meeting {
        /// The client hears `piece` bytes at once, and spoils its `Finished` when it
        /// `spoils`.
        fn new(offer: &Offer, server: &ServerConfig, piece: usize, spoils: bool) -> Self {
            let mut server = ServerConnection::new(Arc::new(server.clone())).expect("a server");
            let mut met = Meeting {
                client: TlsClient::hello(offer),
                brought: Vec::new(),
                server_refused: None,
                client_refused: None,
            };
            loop {
                let wire = met.client.outgoing().to_vec();
                met.brought.extend(met.client.left(wire.len()));
                let mut wire = &wire[..];
                while !wire.is_empty() {
                    server.read_tls(&mut wire).expect("a slice gives it");
                    met.server_refused = server.process_new_packets().err();
                }
                let mut answer = Vec::new();
                while server.wants_write() {
                    server.write_tls(&mut answer).expect("a vector takes it");
                }
                if answer.is_empty() {
                    return met;
                }
                let mut pieces = answer.chunks(piece);
                met.client_refused = pieces.find_map(|piece| met.client.hear(piece).err());
                match met.client_refused {
                    Some(Error::AlertReceived(_)) => return met,
                    Some(_) => met.client.give_up(),
                    None => {}
                }
                if spoils && met.client.brings_last() == Some(Brings::Finished) {
                    met.client.spoil();
                }
            }
        }
    }

    fn hears(server: &mut ServerConnection, mut wire: &[u8]) -> Vec<u8> {
        let mut heard = Vec::new();
        while !wire.is_empty() {
            server.read_tls(&mut wire).expect("a slice gives it");
            server.process_new_packets().expect("a good record");
        }
        let _ = server.reader().read_to_end(&mut heard);
        heard
    }

    #[test]
    fn a_client_says_what_each_step_of_its_handshake_brings() {
        let mut provider = sozu_proto::crypto::default_provider();
        let second = [NamedGroup::X25519, NamedGroup::secp256r1];
        provider.kx_groups.retain(|group| group.name() == second[1]);
        let mut server = server_config(Arc::new(provider.clone()), &[&TLS12, &TLS13]);
        server.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let offer = |version, first: NamedGroup| Offer {
            versions: vec![version],
            groups: match first == second[1] {
                true => vec![second[1]],
                false => second.to_vec(),
            },
            protocols: vec!["http/1.1", "h2"],
            trusts: true,
            most: 1_000,
        };

        // The proxy has to ask for a key of the second group, which TLS 1.2 never does.
        let (hello, finished) = (Brings::Hello, Brings::Finished);
        for (version, first, piece, brought) in [
            (&TLS13, second[1], usize::MAX, vec![hello, finished]),
            (&TLS13, second[1], 1, vec![hello, Brings::Nothing, finished]),
            (&TLS13, second[0], 1, vec![hello, hello, finished]),
            (&TLS12, second[0], 1, vec![hello, finished]),
        ] {
            let met = Meeting::new(&offer(version, first), &server, piece, false);
            assert_eq!(met.brought, brought, "{version:?}, {first:?} first");
            assert_eq!((met.server_refused, met.client_refused), (None, None));
            assert!(met.client.is_ready());
            assert_eq!(met.client.protocol(), Some(&b"h2"[..]));
        }

        for version in [&TLS12, &TLS13] {
            let good = offer(version, second[1]);
            // The client asks who the server is, and does not like the answer.
            let distrusts = Offer {
                trusts: false,
                ..good.clone()
            };
            let met = Meeting::new(&distrusts, &server, usize::MAX, false);
            assert_eq!(met.brought, [hello, Brings::Alert], "{version:?}");
            let unknown = CertificateError::UnknownIssuer;
            assert_eq!(met.client_refused, Some(unknown.into()));
            let told = Error::AlertReceived(AlertDescription::UnknownCA);
            assert_eq!(met.server_refused, Some(told));

            // The last word of the client is not what the keys make of it.
            let met = Meeting::new(&good, &server, usize::MAX, true);
            assert_eq!(met.brought, [hello, Brings::Damage], "{version:?}");
            assert_eq!(met.server_refused, Some(Error::DecryptError));
            let told = Error::AlertReceived(AlertDescription::BadRecordMac);
            assert_eq!(met.client_refused, Some(told));
        }
    }

    /// A piece of a record brings nothing, and its last byte brings all of it.
    #[test]
    fn a_record_counts_once_its_last_byte_left() {
        let (mut server, mut client) = Handshake::new(40).settle();
        client.say(&[7; 100]);
        let first = 40 + HEADER + SEAL;
        let wire = client.outgoing().to_vec();
        assert_eq!(wire.len(), 100 + 3 * (HEADER + SEAL), "three records");

        assert_eq!(client.left(1), []);
        assert_eq!(hears(&mut server, &wire[..1]), b"");
        assert_eq!(client.left(first - 2), []);
        assert_eq!(hears(&mut server, &wire[1..first - 1]), b"");
        assert_eq!(client.left(1), [Brings::Bytes(40)]);
        assert_eq!(hears(&mut server, &wire[first - 1..first]), [7; 40]);
        let rest = client.outgoing().len();
        assert_eq!(client.left(rest), [Brings::Bytes(80), Brings::Bytes(100)]);
        assert_eq!(hears(&mut server, &wire[first..]), [7; 60]);
    }

    /// What else a client can send, and what the proxy answers.
    #[test]
    fn a_client_changes_its_keys_ends_and_sends_garbage() {
        let (mut server, mut client) = Handshake::new(1_000).settle();
        client.change_keys();
        client.say(b"with the new keys");
        let wire = client.outgoing().to_vec();
        assert_eq!(client.left(wire.len()), [Brings::Keys, Brings::Bytes(17)]);
        assert_eq!(hears(&mut server, &wire), b"with the new keys");
        server.writer().write_all(b"as asked").expect("room for it");
        server.send_close_notify();
        let mut answer = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut answer).expect("a vector takes it");
        }
        assert_eq!(client.hear(&answer).expect("good records"), b"as asked");
        assert!(client.is_told_the_end());

        let (mut server, mut client) = Handshake::new(1_000).settle();
        client.end();
        client.damage();
        let wire = client.outgoing().to_vec();
        assert_eq!(client.left(wire.len()), [Brings::End, Brings::Damage]);
        assert!(!client.is_told_the_end());
        let mut wire = &wire[..];
        server.read_tls(&mut wire).expect("a slice gives it");
        let state = server
            .process_new_packets()
            .expect("nothing is read behind the end");
        assert!(state.peer_has_closed());

        let (mut server, mut client) = Handshake::new(1_000).settle();
        client.damage();
        let mut wire = client.outgoing();
        server.read_tls(&mut wire).expect("a slice gives it");
        let error = server.process_new_packets().expect_err("a bad record");
        assert_eq!(error, rustls::Error::DecryptError);
        let mut alert = Vec::new();
        server.write_tls(&mut alert).expect("a vector takes it");
        client.hear(&alert).expect_err("the server gave up");
    }

    #[test]
    fn a_client_changes_its_keys_so_many_times_in_a_row() {
        let (mut server, mut client) = Handshake::new(1_000).settle();
        for _ in 0..2 {
            while client.may_change_keys() {
                client.change_keys();
            }
            client.say(b"and bytes");
            let wire = client.outgoing().to_vec();
            client.left(wire.len());
            assert_eq!(hears(&mut server, &wire), b"and bytes");
        }
        for _ in 0..=KEYS_IN_A_ROW {
            client.change_keys();
        }
        assert!(!client.may_change_keys());
        let mut wire = client.outgoing();
        server.read_tls(&mut wire).expect("a slice gives it");
        let error = server.process_new_packets().expect_err("one too many");
        let too_many = rustls::PeerMisbehaved::TooManyKeyUpdateRequests;
        assert_eq!(error, too_many.into());
    }
}
