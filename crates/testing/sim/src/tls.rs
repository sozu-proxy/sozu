//! The client of a TLS connection, for a harness that simulates what comes after the
//! handshake.
//!
//! [`Handshake`] settles a connection in memory. The proxy gets the session that a
//! worker has, and the harness a [`TlsClient`], which speaks in records. The harness
//! decides how many bytes of them leave at a time, and the client says what each piece
//! completed: a proxy can read nothing of a record before its last byte is there.

use std::{collections::VecDeque, io::Read, io::Write, sync::Arc};

use rustls::{
    ClientConfig, ClientConnection, ConnectionCommon, DigitallySignedStruct, Error, ServerConfig,
    ServerConnection, SignatureScheme,
    client::{
        Resumption,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
    version::TLS13,
};

const CERTIFICATE: &[u8] = include_bytes!("../../../lib/assets/cert_test.pem");
const KEY: &[u8] = include_bytes!("../../../lib/assets/key_test.pem");

/// What a record needs besides what it carries: its header, the type of its content and
/// the tag that seals it (RFC 8446, section 5.2).
const HEADER: usize = 5;
const SEAL: usize = 17;

/// How many times in a row a client may change its keys. `rustls` takes one more for an
/// attack, and counts again from the next bytes.
const KEYS_IN_A_ROW: usize = 32;

/// What both sides agreed on before they met.
pub struct Handshake {
    server: Arc<ServerConfig>,
    client: Arc<ClientConfig>,
}

impl Handshake {
    /// The client puts up to `most` bytes in one record.
    ///
    /// # Panics
    ///
    /// When `rustls` refuses it: it takes from 27 to 16,384 bytes.
    pub fn new(most: usize) -> Self {
        let mut provider = sozu_lib::crypto::default_provider();
        // One group on both sides, so that no provider asks for another round.
        provider.kx_groups.truncate(1);
        let provider = Arc::new(provider);
        let certificate = CertificateDer::from_pem_slice(CERTIFICATE).expect("a certificate");
        let key = PrivateKeyDer::from_pem_slice(KEY).expect("its key");
        let mut server = ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(&[&TLS13])
            .expect("the provider has TLS 1.3")
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .expect("the key is the one of the certificate");
        // Nothing is left to send once the handshake is over.
        server.send_tls13_tickets = 0;
        let verifier = Arc::new(TrustsEverybody(Arc::clone(&provider)));
        let mut client = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&TLS13])
            .expect("the provider has TLS 1.3")
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        client.resumption = Resumption::disabled();
        client.max_fragment_size = Some(most + HEADER);
        Handshake {
            server: Arc::new(server),
            client: Arc::new(client),
        }
    }

    /// A connection whose handshake is over, with nothing on its way.
    pub fn settle(&self) -> (ServerConnection, TlsClient) {
        let name = ServerName::try_from("test.local").expect("a name");
        let mut server = ServerConnection::new(Arc::clone(&self.server)).expect("a server");
        let mut client = ClientConnection::new(Arc::clone(&self.client), name).expect("a client");
        while server.is_handshaking() || client.is_handshaking() || client.wants_write() {
            pass(&mut client, &mut server);
            pass(&mut server, &mut client);
        }
        assert!(!server.wants_write(), "the server still has to speak");
        let client = TlsClient {
            session: client,
            outgoing: Vec::new(),
            records: VecDeque::new(),
            said: 0,
            changes: 0,
        };
        (server, client)
    }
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

/// The client of a connection whose handshake is over.
#[derive(Debug)]
pub struct TlsClient {
    session: ClientConnection,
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
    /// Put `bytes` in records.
    pub fn say(&mut self, bytes: &[u8]) {
        self.session.writer().write_all(bytes).expect("room for it");
        let mut from = self.outgoing.len();
        self.make_records();
        while from < self.outgoing.len() {
            let header = &self.outgoing[from..from + HEADER];
            let length = HEADER + usize::from(u16::from_be_bytes([header[3], header[4]]));
            self.said += length - HEADER - SEAL;
            self.records.push_back((length, Brings::Bytes(self.said)));
            self.changes = 0;
            from += length;
        }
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
        self.push(Brings::Damage);
        *self.outgoing.last_mut().expect("a record") ^= 1;
    }

    /// The bytes that it has to send.
    pub fn outgoing(&self) -> &[u8] {
        &self.outgoing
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
    /// cannot go on. What comes behind the `close_notify` of the proxy is ignored (RFC
    /// 8446, section 6.1).
    pub fn hear(&mut self, mut wire: &[u8]) -> Result<Vec<u8>, Error> {
        let mut heard = Vec::new();
        while !wire.is_empty() && !self.is_told_the_end() {
            self.session.read_tls(&mut wire).expect("a slice gives it");
            let state = self.session.process_new_packets()?;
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

/// The client asks who the server is, and takes any answer.
#[derive(Debug)]
struct TrustsEverybody(Arc<CryptoProvider>);

impl ServerCertVerifier for TrustsEverybody {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        unreachable!("both sides speak TLS 1.3")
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
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::{Brings, HEADER, Handshake, KEYS_IN_A_ROW, Read, SEAL, Write};

    fn hears(server: &mut rustls::ServerConnection, mut wire: &[u8]) -> Vec<u8> {
        let mut heard = Vec::new();
        while !wire.is_empty() {
            server.read_tls(&mut wire).expect("a slice gives it");
            server.process_new_packets().expect("a good record");
        }
        let _ = server.reader().read_to_end(&mut heard);
        heard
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
