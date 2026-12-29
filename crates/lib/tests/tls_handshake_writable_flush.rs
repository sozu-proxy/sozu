//! `TlsHandshake::writable` must not upgrade while rustls still has pending output,
//! and a read-side half-close (FIN / `Ready::HUP`) after handshake completion must
//! not abort flushing that pending output before upgrade.
//!
//! When rustls processes a TLS 1.2 client's `Finished` (or queues TLS 1.3
//! `NewSessionTicket` records), `is_handshaking()` becomes `false` while
//! `wants_write()` is still `true` for the server's final flight
//! (`ChangeCipherSpec + Finished` or tickets). `TlsHandshake::readable` waits
//! for `wants_write()` to drain before returning `SessionResult::Upgrade`, but
//! `TlsHandshake::writable` used to return `SessionResult::Upgrade` even after
//! `WouldBlock` left those records unflushed inside `ServerConnection`.
//! Because the upgraded HTTP/1 or HTTP/2 `Mux` initializes frontend interest
//! without `Ready::WRITABLE`, a blocked TLS 1.2 final flight stayed trapped
//! until the session timed out.
//!
//! Keeping the session in `TlsHandshake` until `wants_write()` drains must also
//! preserve the read-side half-close contract (`Finished` + request + `FIN` in
//! one burst, or a separate `FIN` while tickets are blocked), while still
//! closing on mid-handshake `HUP`/EOF, post-handshake `HUP`/EOF with no pending
//! output, or a peer reset (`EPIPE`/`ECONNRESET`) on write.
//!
//! TO SEE THIS RED: remove `|| self.session.wants_write()` from
//! `TlsHandshake::writable`, or drop the `!self.session.wants_write()` guards
//! from `TlsHandshake::drive` and `TlsHandshake::readable` in
//! `crates/lib/src/protocol/rustls.rs`.

use std::{
    collections::VecDeque,
    io::{self, ErrorKind, Read, Write},
    sync::Arc,
    time::Duration,
};

use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme,
    SupportedProtocolVersion,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
    server::ServerConnection,
};
use rusty_ulid::Ulid;
use sozu_command_lib::{
    proto::command::{AddCertificate, CertificateAndKey, SocketAddress},
    ready::Ready,
};
use sozu_lib::{
    SessionResult, Token, protocol::rustls::TlsHandshake, timer::TimeoutContainer,
    tls::MutexCertificateResolver,
};

const TEST_SNI: &str = "handshake.test";

#[derive(Debug)]
struct AcceptAnyServerCertificate;

impl ServerCertVerifier for AcceptAnyServerCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        sozu_lib::crypto::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Default, Debug)]
struct BudgetStream {
    incoming: VecDeque<u8>,
    outgoing: Vec<u8>,
    write_budget: usize,
    eof: bool,
    write_error: Option<ErrorKind>,
}

impl Read for BudgetStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.incoming.is_empty() {
            if self.eof {
                return Ok(0);
            }
            return Err(ErrorKind::WouldBlock.into());
        }
        let n = self.incoming.len().min(buf.len());
        for slot in &mut buf[..n] {
            *slot = self.incoming.pop_front().expect("bounded by len");
        }
        Ok(n)
    }
}

impl Write for BudgetStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(kind) = self.write_error {
            return Err(kind.into());
        }
        if self.write_budget == 0 {
            return Err(ErrorKind::WouldBlock.into());
        }
        let n = buf.len().min(self.write_budget);
        self.write_budget -= n;
        self.outgoing.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn pair_for_version(
    version: &'static SupportedProtocolVersion,
    send_tls13_tickets: usize,
) -> (ServerConnection, ClientConnection) {
    let provider = Arc::new(sozu_lib::crypto::default_provider());
    let resolver = Arc::new(MutexCertificateResolver::default());
    resolver
        .0
        .lock()
        .expect("resolver lock must be available")
        .add_certificate(&AddCertificate {
            address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
            certificate: CertificateAndKey {
                certificate: include_str!("../assets/certificate.pem").to_owned(),
                key: include_str!("../assets/key.pem").to_owned(),
                names: vec![TEST_SNI.to_owned()],
                ..Default::default()
            },
            expired_at: None,
        })
        .expect("test certificate must load");

    let mut server_config = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[version])
        .expect("provider must support test TLS version")
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    server_config.send_tls13_tickets = send_tls13_tickets;

    let client_config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[version])
        .expect("provider must support test TLS version")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCertificate))
        .with_no_client_auth();

    let server =
        ServerConnection::new(Arc::new(server_config)).expect("server connection must initialize");
    let client = ClientConnection::new(
        Arc::new(client_config),
        ServerName::try_from(TEST_SNI).expect("valid DNS name"),
    )
    .expect("client connection must initialize");
    (server, client)
}

fn drain_client(client: &mut ClientConnection) -> Vec<u8> {
    let mut out = Vec::new();
    while client.wants_write() {
        client.write_tls(&mut out).expect("in-memory write");
    }
    out
}

fn feed_client(client: &mut ClientConnection, bytes: &[u8]) {
    let mut cursor = bytes;
    while !cursor.is_empty() {
        let n = client.read_tls(&mut cursor).expect("in-memory read");
        assert!(n > 0, "client must make progress reading server records");
        client
            .process_new_packets()
            .expect("server records must process cleanly");
    }
}

fn new_handshake(server: ServerConnection, write_budget: usize) -> TlsHandshake<BudgetStream> {
    TlsHandshake::new(
        TimeoutContainer::new_empty(Duration::from_secs(10)),
        server,
        BudgetStream {
            write_budget,
            ..Default::default()
        },
        Token(7),
        Ulid::generate(),
        None,
    )
}

fn assert_writable_waits_for_final_flight(
    version: &'static SupportedProtocolVersion,
    send_tls13_tickets: usize,
    partial_budget: usize,
) {
    let (server, mut client) = pair_for_version(version, send_tls13_tickets);
    let mut handshake = new_handshake(server, 1 << 16);

    // First round-trip: ClientHello -> ServerHello flight through drive().
    handshake.stream.incoming.extend(drain_client(&mut client));
    handshake
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::WRITABLE);
    assert_eq!(handshake.drive(), SessionResult::Continue);
    assert!(handshake.session.is_handshaking());
    assert!(!handshake.session.wants_write());

    let server_hello = std::mem::take(&mut handshake.stream.outgoing);
    feed_client(&mut client, &server_hello);

    // Client sends its final handshake flight (ClientKeyExchange + CCS + Finished for TLS 1.2,
    // or Finished for TLS 1.3), and the socket experiences backpressure on the server's write.
    let client_finished = drain_client(&mut client);
    assert!(!client_finished.is_empty(), "client must emit final flight");
    handshake.stream.incoming.extend(client_finished);
    handshake.stream.write_budget = partial_budget;
    handshake
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::WRITABLE);

    assert_eq!(
        handshake.drive(),
        SessionResult::Continue,
        "writable() must not upgrade while rustls still wants to write"
    );
    assert!(
        !handshake.session.is_handshaking(),
        "premise: rustls clears is_handshaking() before the final server flight is flushed"
    );
    assert!(
        handshake.session.wants_write(),
        "premise: rustls still has final flight or ticket bytes queued to write"
    );
    assert!(
        handshake.frontend_readiness.interest.is_writable(),
        "WRITABLE interest must remain armed until the pending TLS flight drains"
    );
    assert!(
        !handshake.frontend_readiness.event.is_writable(),
        "WouldBlock must clear the WRITABLE event edge"
    );

    // Once the socket becomes writable again, drive() flushes the remaining bytes and upgrades.
    handshake.stream.write_budget = 1 << 16;
    handshake.frontend_readiness.event.insert(Ready::WRITABLE);
    assert_eq!(handshake.drive(), SessionResult::Upgrade);
    assert!(!handshake.session.is_handshaking());
    assert!(!handshake.session.wants_write());
    assert!(!handshake.frontend_readiness.interest.is_writable());

    let final_flight = std::mem::take(&mut handshake.stream.outgoing);
    feed_client(&mut client, &final_flight);
    assert!(
        !client.is_handshaking(),
        "client must observe a completed TLS handshake from the flushed bytes"
    );
}

#[test]
fn tls12_writable_wouldblock_does_not_upgrade_before_final_flight_flushes() {
    assert_writable_waits_for_final_flight(&rustls::version::TLS12, 0, 0);
    assert_writable_waits_for_final_flight(&rustls::version::TLS12, 0, 12);
}

#[test]
fn tls13_writable_wouldblock_does_not_upgrade_before_session_tickets_flush() {
    assert_writable_waits_for_final_flight(&rustls::version::TLS13, 2, 0);
    assert_writable_waits_for_final_flight(&rustls::version::TLS13, 2, 12);
}

#[test]
fn tls13_half_close_with_request_and_blocked_tickets_upgrades_when_writable() {
    let request_bytes = b"GET / HTTP/1.1\r\nHost: handshake.test\r\n\r\n";
    let (server, mut client) = pair_for_version(&rustls::version::TLS13, 2);
    let mut handshake = new_handshake(server, 1 << 16);

    handshake.stream.incoming.extend(drain_client(&mut client));
    handshake
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::WRITABLE);
    assert_eq!(handshake.drive(), SessionResult::Continue);
    feed_client(&mut client, &std::mem::take(&mut handshake.stream.outgoing));

    // Client sends Finished + HTTP request + FIN (read-side half-close) in one burst.
    client
        .writer()
        .write_all(request_bytes)
        .expect("client must buffer HTTP request");
    handshake.stream.incoming.extend(drain_client(&mut client));
    handshake.stream.write_budget = 0;
    handshake
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::WRITABLE | Ready::HUP);

    assert_eq!(handshake.drive(), SessionResult::Continue);
    assert!(!handshake.session.is_handshaking());
    assert!(handshake.session.wants_write());
    assert!(handshake.frontend_readiness.event.is_hup());
    assert!(!handshake.frontend_readiness.event.is_readable());

    // A later WRITABLE edge must flush tickets and upgrade with HUP and plaintext intact.
    handshake.stream.write_budget = 1 << 16;
    handshake.frontend_readiness.event.insert(Ready::WRITABLE);
    assert_eq!(handshake.drive(), SessionResult::Upgrade);
    assert!(!handshake.session.wants_write());
    assert!(
        handshake.frontend_readiness.event.is_hup(),
        "HUP must survive the upgrade so Mux sees the client's half-close"
    );

    let mut plaintext = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        match handshake.session.reader().read(&mut buf) {
            Ok(0) => break,
            Ok(n) => plaintext.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) => panic!("unexpected plaintext read error: {e}"),
        }
    }
    assert_eq!(plaintext, request_bytes);
}

#[test]
fn tls13_separate_fin_while_tickets_blocked_preserves_request_and_closes_on_real_disconnect() {
    let request_bytes = b"GET /separate-fin HTTP/1.1\r\nHost: handshake.test\r\n\r\n";
    let (server, mut client) = pair_for_version(&rustls::version::TLS13, 2);
    let mut handshake = new_handshake(server, 1 << 16);

    handshake.stream.incoming.extend(drain_client(&mut client));
    handshake
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::WRITABLE);
    assert_eq!(handshake.drive(), SessionResult::Continue);
    feed_client(&mut client, &std::mem::take(&mut handshake.stream.outgoing));

    // Finished + request arrive first; ticket write hits WouldBlock.
    client
        .writer()
        .write_all(request_bytes)
        .expect("client must buffer HTTP request");
    handshake.stream.incoming.extend(drain_client(&mut client));
    handshake.stream.write_budget = 0;
    handshake
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::WRITABLE);
    assert_eq!(handshake.drive(), SessionResult::Continue);
    assert!(!handshake.session.is_handshaking());
    assert!(handshake.session.wants_write());

    // A separate FIN arrives before WRITABLE while the buffered request makes
    // rustls stop wanting reads (interest.READABLE is false): drive() must keep
    // the session alive without closing so the tickets can still flush.
    handshake.stream.eof = true;
    handshake
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::HUP);
    assert_eq!(handshake.drive(), SessionResult::Continue);
    assert!(handshake.frontend_readiness.event.is_hup());
    assert!(!handshake.frontend_readiness.interest.is_readable());

    // Spurious HUP-only turn before WRITABLE must also stay alive without spinning.
    assert_eq!(handshake.drive(), SessionResult::Continue);

    // Once WRITABLE arrives, tickets flush and upgrade succeeds with HUP and request intact.
    handshake.stream.write_budget = 1 << 16;
    handshake.frontend_readiness.event.insert(Ready::WRITABLE);
    assert_eq!(handshake.drive(), SessionResult::Upgrade);
    assert!(handshake.frontend_readiness.event.is_hup());
    let mut plaintext = vec![0u8; request_bytes.len()];
    handshake
        .session
        .reader()
        .read_exact(&mut plaintext)
        .expect("buffered HTTP request must survive the delayed flush");
    assert_eq!(plaintext, request_bytes);

    // Separate FIN with no buffered plaintext (wants_read() is still true) hits
    // readable() -> HandshakeReadFault::Closed while tickets are still blocked:
    // readable() must record HUP, disarm READABLE, and wait for WRITABLE.
    let (server_eof, mut client_eof) = pair_for_version(&rustls::version::TLS13, 2);
    let mut fin_on_read = new_handshake(server_eof, 1 << 16);
    fin_on_read
        .stream
        .incoming
        .extend(drain_client(&mut client_eof));
    fin_on_read
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::WRITABLE);
    assert_eq!(fin_on_read.drive(), SessionResult::Continue);
    feed_client(
        &mut client_eof,
        &std::mem::take(&mut fin_on_read.stream.outgoing),
    );
    fin_on_read
        .stream
        .incoming
        .extend(drain_client(&mut client_eof));
    fin_on_read.stream.write_budget = 0;
    fin_on_read
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::WRITABLE);
    assert_eq!(fin_on_read.drive(), SessionResult::Continue);
    assert!(!fin_on_read.session.is_handshaking());
    assert!(fin_on_read.session.wants_write());
    assert!(fin_on_read.session.wants_read());
    assert!(fin_on_read.frontend_readiness.interest.is_readable());

    fin_on_read.stream.eof = true;
    fin_on_read.frontend_readiness.event.insert(Ready::READABLE);
    assert_eq!(fin_on_read.drive(), SessionResult::Continue);
    assert!(fin_on_read.frontend_readiness.event.is_hup());
    assert!(!fin_on_read.frontend_readiness.event.is_readable());
    assert!(!fin_on_read.frontend_readiness.interest.is_readable());

    fin_on_read.stream.write_budget = 1 << 16;
    fin_on_read.frontend_readiness.event.insert(Ready::WRITABLE);
    assert_eq!(fin_on_read.drive(), SessionResult::Upgrade);
    assert!(fin_on_read.frontend_readiness.event.is_hup());

    // Contrast 1: mid-handshake HUP/EOF while server wants to write must still close.
    let (server2, mut client2) = pair_for_version(&rustls::version::TLS13, 2);
    let mut mid_handshake = new_handshake(server2, 0);
    mid_handshake
        .stream
        .incoming
        .extend(drain_client(&mut client2));
    mid_handshake
        .frontend_readiness
        .event
        .insert(Ready::READABLE);
    assert_eq!(mid_handshake.drive(), SessionResult::Continue);
    assert!(mid_handshake.session.is_handshaking());
    assert!(mid_handshake.session.wants_write());
    mid_handshake.frontend_readiness.event.insert(Ready::HUP);
    assert_eq!(
        mid_handshake.drive(),
        SessionResult::Close,
        "mid-handshake HUP with no read due must still close even when wants_write is true"
    );

    // Contrast 2: mid-handshake EOF on readable() must still close.
    let (server3, mut client3) = pair_for_version(&rustls::version::TLS13, 2);
    let mut mid_eof = new_handshake(server3, 0);
    let hello3 = drain_client(&mut client3);
    mid_eof.stream.incoming.extend(&hello3[..hello3.len() / 2]);
    mid_eof.frontend_readiness.event.insert(Ready::READABLE);
    assert_eq!(mid_eof.drive(), SessionResult::Continue);
    assert!(mid_eof.session.is_handshaking());
    assert!(mid_eof.session.wants_read());
    mid_eof.stream.eof = true;
    mid_eof.frontend_readiness.event.insert(Ready::READABLE);
    assert_eq!(
        mid_eof.drive(),
        SessionResult::Close,
        "mid-handshake EOF must still close"
    );

    // Contrast 3: post-handshake HUP with no pending output (!wants_write) must close,
    // and a full disconnect (BrokenPipe) when flushing blocked tickets must close.
    let (server4, mut client4) = pair_for_version(&rustls::version::TLS13, 0);
    let mut done_no_write = new_handshake(server4, 1 << 16);
    done_no_write
        .stream
        .incoming
        .extend(drain_client(&mut client4));
    done_no_write
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::WRITABLE);
    assert_eq!(done_no_write.drive(), SessionResult::Continue);
    feed_client(
        &mut client4,
        &std::mem::take(&mut done_no_write.stream.outgoing),
    );
    done_no_write
        .stream
        .incoming
        .extend(drain_client(&mut client4));
    assert_eq!(done_no_write.readable(), SessionResult::Upgrade);
    assert!(!done_no_write.session.is_handshaking());
    assert!(!done_no_write.session.wants_write());
    done_no_write.frontend_readiness.event = Ready::HUP;
    assert_eq!(
        done_no_write.drive(),
        SessionResult::Close,
        "HUP with no readable work and no pending writes must close"
    );
    done_no_write.stream.eof = true;
    done_no_write.frontend_readiness.event = Ready::READABLE;
    done_no_write
        .frontend_readiness
        .interest
        .insert(Ready::READABLE);
    assert_eq!(
        done_no_write.readable(),
        SessionResult::Close,
        "EOF with no pending writes must close"
    );

    // Contrast 4: peer reset (BrokenPipe) while flushing blocked tickets closes cleanly.
    let (server5, mut client5) = pair_for_version(&rustls::version::TLS13, 2);
    let mut reset_peer = new_handshake(server5, 1 << 16);
    reset_peer
        .stream
        .incoming
        .extend(drain_client(&mut client5));
    reset_peer
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::WRITABLE);
    assert_eq!(reset_peer.drive(), SessionResult::Continue);
    feed_client(
        &mut client5,
        &std::mem::take(&mut reset_peer.stream.outgoing),
    );
    reset_peer
        .stream
        .incoming
        .extend(drain_client(&mut client5));
    reset_peer.stream.write_budget = 0;
    reset_peer
        .frontend_readiness
        .event
        .insert(Ready::READABLE | Ready::WRITABLE | Ready::HUP);
    assert_eq!(reset_peer.drive(), SessionResult::Continue);
    reset_peer.stream.write_error = Some(ErrorKind::BrokenPipe);
    reset_peer.frontend_readiness.event.insert(Ready::WRITABLE);
    assert_eq!(reset_peer.drive(), SessionResult::Close);
}
