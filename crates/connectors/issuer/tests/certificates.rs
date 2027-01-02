//! The certificates of the internal authority: who they name, and whom they let talk to whom.

mod common;

use std::{io, sync::Arc, time::Duration};

use common::*;
use data_encoding::BASE64;
use rcgen::{CertificateParams, DnType, DnValue, KeyPair, SigningKey};
use rustls::{
    CertificateError, ClientConfig, ClientConnection, RootCertStore, ServerConfig,
    ServerConnection,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
    server::WebPkiClientVerifier,
    time_provider::TimeProvider,
};
use sozu_connector_issuer::issuer::{
    Error, Issuer,
    ca::{self, Endpoint, LIFETIME},
};
use x509_parser::prelude::*;

/// A key on P-384 that signs its request with SHA-256, as `openssl req -sha256` does:
/// `openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:secp384r1 -nodes -sha256 -subj /CN=lb-03`.
const P384_WITH_SHA256: &str = "\
-----BEGIN CERTIFICATE REQUEST-----
MIIBCTCBjwIBADAQMQ4wDAYDVQQDDAVsYi0wMzB2MBAGByqGSM49AgEGBSuBBAAi
A2IABEQ5bzTes13KThb1IA+odfgdeBHAreuxb8ejc3NnWtz5f3Ccoal4sSQtCz32
J6QmVd0GvPQ6qyYVn7Nfz9UOOLhRoE0jX/F4LGDJDb9X81xaoXxZ0+OM0YRR1Eqx
TAju/qAAMAoGCCqGSM49BAMCA2kAMGYCMQCkB8RTCTcjxbhhflDHTHIeA5xIszzL
bvA5Eo+TJqkLWS7W848CWCMk0BuIZ6v7OkQCMQDmh0vgUtpmXasPoVLQT8Bdqh4S
bOMU1UVMdMaMH/yVoXhIY0ii6EVzy8x8RwJF5aQ=
-----END CERTIFICATE REQUEST-----
";

/// What a certificate says: its identities and names, and whether it can answer and ask.
fn read(pem: &str) -> (Vec<String>, bool, bool) {
    let (_, block) = parse_x509_pem(pem.as_bytes()).expect("PEM");
    let certificate = block.parse_x509().expect("a certificate");
    let names = certificate
        .subject_alternative_name()
        .expect("one extension");
    let names = names.expect("the names").value.general_names.iter();
    let names = names.map(|name| match name {
        GeneralName::URI(uri) => (*uri).to_owned(),
        GeneralName::DNSName(name) => format!("DNS:{name}"),
        GeneralName::IPAddress(address) => format!("IP:{address:?}"),
        other => panic!("{other:?}"),
    });
    let usage = certificate.extended_key_usage().expect("one extension");
    let usage = usage.expect("the usages").value;
    assert!(!certificate.is_ca(), "it signs no certificate");
    assert!(!usage.any, "it has the usages that it needs");
    (names.collect(), usage.server_auth, usage.client_auth)
}

/// The identity comes from the command, and the addresses too. A request that asks to be the admin
/// gets the certificate of an instance, and the answer names what was left out.
///
/// TO SEE THIS RED: start from `request.params.params` instead of `params(…)` in `Authority::sign`
/// (`crates/connectors/issuer/src/issuer/ca.rs`).
#[test]
fn a_certificate_holds_what_the_command_says() {
    let lab = lab();
    let (_, request) = lab.machine(&["lb-03.example.com", "admin.example.com"]);
    let addresses = [
        endpoint("lb-03.example.com"),
        endpoint("192.0.2.3"),
        endpoint("2001:db8::3"),
    ];

    let member = (lab
        .issuer
        .sign_member(&name("lb-03"), &request, &addresses, NOW))
    .expect("it");
    let (names, server, client) = read(&member.certificate.pem);
    assert_eq!(
        names,
        [
            "sozu://jardin/member/lb-03",
            "DNS:lb-03.example.com",
            "IP:[192, 0, 2, 3]",
            "IP:[32, 1, 13, 184, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]",
        ]
    );
    assert!(server && client, "an instance answers and asks");
    assert_eq!(request.not_signed(&addresses), ["DNS:admin.example.com"]);
    assert_eq!(member.certificate.issued.expires_at, NOW + LIFETIME);

    let certificate = lab
        .issuer
        .sign_client(&name("ci"), &request, NOW)
        .expect("it");
    let (names, server, client) = read(&certificate.pem);
    assert_eq!(names, ["sozu://jardin/client/ci"]);
    assert!(!server && client, "a client only asks");

    let admin = std::fs::read_to_string(lab.issuer.admin_directory().join("admin.pem"));
    let (names, server, client) = read(&admin.expect("the certificate of the admin"));
    assert_eq!(names, ["sozu://jardin/admin"]);
    assert!(server && client);
}

/// A machine that somebody took over writes what it wants in its request. The error quotes it, and
/// a terminal would take it for orders.
///
/// TO SEE THIS RED: remove `escape_default` from `ca::Error`, then from `Request::not_signed`
/// (`crates/connectors/issuer/src/issuer/ca.rs`).
#[test]
fn a_request_writes_nothing_on_the_terminal() {
    let (_, good) = lab().machine(&["lb-03\x1b[2K\r\n"]);
    assert_eq!(good.not_signed(&[]), ["DNS:lb-03\\u{1b}[2K\\r\\n"]);

    let key = KeyPair::generate_for(&rcgen::PKCS_ED25519).expect("a key");
    let mut parameters = CertificateParams::default();
    let name = "lb-03 Wrote the certificate".try_into().expect("a name");
    (parameters.distinguished_name).push(DnType::CommonName, DnValue::PrintableString(name));
    let request = parameters.serialize_request(&key).expect("a request");
    let mut der = request.der().to_vec();
    let at = der.windows(5).position(|bytes| bytes == b"lb-03");
    let at = at.expect("the name");
    der[at..at + 6].copy_from_slice(b"\x1b[2K\r\n");
    // Its key signs it again: an Ed25519 signature is the last 64 bytes.
    let (_, parsed) = X509CertificationRequest::from_der(&der).expect("a request");
    let signature = key.sign(parsed.certification_request_info.raw).expect("it");
    let start = der.len() - signature.len();
    der[start..].copy_from_slice(&signature);

    let lab = lab();
    let path = lab.directory.path().join("hostile.pem");
    let body = BASE64.encode(&der);
    let pem =
        format!("-----BEGIN CERTIFICATE REQUEST-----\n{body}\n-----END CERTIFICATE REQUEST-----\n");
    std::fs::write(&path, pem).expect("written");
    let refused = ca::Request::read(&path).err().expect("a refusal");
    for text in [refused.to_string(), format!("{refused:?}")] {
        assert!(text.contains("Wrote the certificate"), "{text:?}");
        assert!(!text.contains(['\x1b', '\r', '\n']), "{text:?}");
    }
}

/// Renewed for the same key, a certificate is another one: an audit tells them apart.
#[test]
fn no_two_certificates_have_the_same_number() {
    let lab = lab();
    let (_, request) = lab.machine(&[]);
    let sign = || {
        lab.issuer
            .sign_client(&name("ci"), &request, NOW)
            .expect("it")
            .issued
    };
    assert_ne!(sign().serial, sign().serial);
}

/// The library would write this key as one on P-256, which nobody could use.
///
/// TO SEE THIS RED: remove the comparison of the keys from `Authority::sign`.
#[test]
fn a_key_that_the_library_would_change_is_refused() {
    let lab = lab();
    let path = lab.directory.path().join("p384.csr");
    std::fs::write(&path, P384_WITH_SHA256).expect("written");
    let request = ca::Request::read(&path).expect("a request");

    let refused = lab.issuer.sign_client(&name("ci"), &request, NOW);
    assert!(
        matches!(refused, Err(Error::Certificate(ca::Error::UnusualKey(_)))),
        "{refused:?}"
    );
    assert!(lab.issuer.registry().expect("it").clients.is_empty());
}

/// Somebody who does not have a key cannot ask for a certificate of it.
#[test]
fn a_request_that_its_key_did_not_sign_is_refused() {
    let lab = lab();
    let (_, pem) = certificate_request(&["lb-03.example.com"]);
    let (_, block) = parse_x509_pem(pem.as_bytes()).expect("PEM");
    let mut request = block.contents;
    let at = (request.windows(5).position(|bytes| bytes == b"lb-03")).expect("the name");
    request[at + 4] = b'4';
    let forged = format!(
        "-----BEGIN CERTIFICATE REQUEST-----\n{}\n-----END CERTIFICATE REQUEST-----\n",
        BASE64.encode(&request)
    );
    let path = lab.directory.path().join("forged.csr");
    std::fs::write(&path, forged).expect("written");

    let refused = ca::Request::read(&path).err().expect("a refusal");
    assert!(matches!(refused, ca::Error::Request { .. }), "{refused}");
}

#[test]
fn an_address_is_a_dns_name_or_an_ip_address() {
    for good in ["lb-03", "LB-03.example.com", "192.0.2.3", "2001:db8::3"] {
        assert!(good.parse::<Endpoint>().is_ok(), "{good}");
    }
    for bad in [
        "",
        "*.example.com",
        "lb_03",
        "lb-03.",
        "https://lb-03",
        "lb-03:8443",
        "a b",
    ] {
        assert!(bad.parse::<Endpoint>().is_err(), "{bad}");
    }
}

/// The certificate of the authority ends after every one that it signs.
#[test]
fn nothing_is_signed_for_longer_than_the_authority() {
    let lab = lab();
    let (_, _, end) = lab.issuer.authority().expect("the authority");
    let last = end - LIFETIME;
    lab.client("ci", last).expect("the last day");
    let refused = lab.client("ci", last + 1);
    assert!(
        matches!(refused, Err(Error::Certificate(ca::Error::AuthorityEnds))),
        "{refused:?}"
    );
}

// -----------------------------------------------------------------------------
// Connections

/// A certificate and its key, as the configuration of a service names them.
struct Identity {
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

impl Identity {
    fn new(certificate: &str, key: &str) -> Self {
        Self {
            chain: vec![CertificateDer::from_pem_slice(certificate.as_bytes()).expect("PEM")],
            key: PrivateKeyDer::from_pem_slice(key.as_bytes()).expect("PEM"),
        }
    }

    fn of_the_admin(issuer: &Issuer) -> Self {
        let read = |name: &str| {
            let path = issuer.admin_directory().join(name);
            std::fs::read_to_string(path).expect("what init made")
        };
        Self::new(&read("admin.pem"), &read("admin.key"))
    }

    fn of_a_member(lab: &Lab) -> Self {
        let (key, request) = lab.machine(&[]);
        let member = (lab.issuer).sign_member(
            &name("lb-03"),
            &request,
            &[endpoint("lb-03.example.com")],
            NOW,
        );
        Self::new(&member.expect("it").certificate.pem, &key.serialize_pem())
    }

    fn of_a_client(lab: &Lab) -> Self {
        let (key, request): (KeyPair, _) = lab.machine(&[]);
        let certificate = lab.issuer.sign_client(&name("ci"), &request, NOW);
        Self::new(&certificate.expect("it").pem, &key.serialize_pem())
    }
}

#[derive(Debug)]
struct At(u64);

impl TimeProvider for At {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(Duration::from_secs(self.0)))
    }
}

/// Opens a connection in memory from one to the other. Each believes the authority of `lab` alone,
/// and the server asks for a certificate, as the connectors will.
fn connect(lab: &Lab, from: Identity, to: Identity, now: u64) -> Result<(), rustls::Error> {
    let (authority, _, _) = lab.issuer.authority().expect("the authority");
    let mut roots = RootCertStore::empty();
    let authority = CertificateDer::from_pem_slice(authority.as_bytes()).expect("PEM");
    roots.add(authority).expect("an authority");
    let roots = Arc::new(roots);
    let provider = Arc::new(aws_lc_rs::default_provider());

    let verifier = WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone());
    let server = ServerConfig::builder_with_details(provider.clone(), Arc::new(At(now)))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier.build().expect("a verifier"))
        .with_single_cert(to.chain, to.key)?;
    let client = ClientConfig::builder_with_details(provider, Arc::new(At(now)))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_client_auth_cert(from.chain, from.key)?;
    let to = ServerName::try_from("lb-03.example.com").expect("a name");
    let mut client = ClientConnection::new(Arc::new(client), to)?;
    let mut server = ServerConnection::new(Arc::new(server))?;

    while client.is_handshaking() || server.is_handshaking() {
        let mut flight = Vec::new();
        client.write_tls(&mut flight).expect("in memory");
        server
            .read_tls(&mut io::Cursor::new(flight))
            .expect("in memory");
        server.process_new_packets()?;
        let mut flight = Vec::new();
        server.write_tls(&mut flight).expect("in memory");
        client
            .read_tls(&mut io::Cursor::new(flight))
            .expect("in memory");
        client.process_new_packets()?;
    }
    Ok(())
}

/// TO SEE THIS RED: remove either usage from the certificates in `Authority::sign`.
#[test]
fn the_admin_and_a_client_reach_an_instance() {
    let lab = lab();
    let admin = Identity::of_the_admin(&lab.issuer);
    connect(&lab, admin, Identity::of_a_member(&lab), NOW).expect("the admin");
    connect(
        &lab,
        Identity::of_a_client(&lab),
        Identity::of_a_member(&lab),
        NOW,
    )
    .expect("a client");

    // A month later, nobody renewed anything.
    let late = connect(
        &lab,
        Identity::of_a_client(&lab),
        Identity::of_a_member(&lab),
        NOW + LIFETIME + 1,
    );
    assert!(late.is_err(), "the certificates are over");
}

#[test]
fn another_authority_opens_nothing_and_a_client_answers_to_nobody() {
    let lab = lab();
    let other = common::lab();
    let stranger = Identity::of_the_admin(&other.issuer);
    let refused = connect(&lab, stranger, Identity::of_a_member(&lab), NOW);
    assert!(refused.is_err(), "the admin of another issuer");

    let admin = Identity::of_the_admin(&lab.issuer);
    let refused = connect(&lab, admin, Identity::of_a_client(&lab), NOW);
    // And not because of its name, which it does not have either.
    assert!(
        matches!(
            refused,
            Err(rustls::Error::InvalidCertificate(
                CertificateError::InvalidPurpose | CertificateError::InvalidPurposeContext { .. }
            ))
        ),
        "a client in the place of an instance: {refused:?}"
    );
}
