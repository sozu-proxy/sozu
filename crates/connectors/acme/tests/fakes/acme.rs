//! An ACME server (RFC 8555) that validates a domain as a real one does: it checks the
//! signature of each request, computes the answer of the challenge from the key of the
//! account, and looks for it in the zone.

use std::{
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};

use aws_lc_rs::{
    digest::{SHA256, digest},
    signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey},
};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{Method, StatusCode, Uri, header},
    response::Response,
    serve::Listener,
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, CertifiedIssuer, IsCa,
    KeyPair, SanType,
};
use rustls::{
    ServerConfig,
    crypto::aws_lc_rs::default_provider,
    pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, server::TlsStream};

use super::dns::Zone;

pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// An answer that is not the one of an order.
#[derive(Clone)]
pub struct Refusal {
    pub status: u16,
    pub retry_after: Option<&'static str>,
    pub body: String,
}

pub struct Order {
    /// As the client asked for them, with `*.`
    pub domains: Vec<String>,
    pub profile: Option<String>,
    status: &'static str,
    authorizations: Vec<Authorization>,
    certificate: Option<String>,
}

struct Authorization {
    /// Without `*.`
    domain: String,
    is_wildcard: bool,
    token: String,
    status: &'static str,
}

pub struct Directory {
    url: String,
    authority: CertifiedIssuer<'static, KeyPair>,
    zone: Arc<Mutex<Zone>>,
    nonces: HashSet<String>,
    /// The coordinates of the public key of each account
    pub accounts: Vec<(String, String)>,
    /// What each account agreed to and gave as contacts
    pub agreements: Vec<Value>,
    pub orders: Vec<Order>,
    /// How many times a client asked for an order, refused or not
    pub attempts: usize,
    /// What a client gets when it asks for an order
    pub refusal: Option<Refusal>,
    /// The type and the name for which a client is asked to put a record, instead of the
    /// ones that it ordered
    pub asks_for: Option<(&'static str, &'static str)>,
    /// The `Retry-After` of the other answers
    pub retry_after: Option<&'static str>,
    /// How long the certificates are valid, and how much of it is over when a client gets
    /// one
    pub lifetime: Duration,
    pub age: Duration,
}

pub struct Acme {
    /// URL of the directory
    pub url: String,
    /// The certificate of the authority that signs the one of the server
    pub ca_file: PathBuf,
    directory: Arc<Mutex<Directory>>,
}

impl Acme {
    /// Start a server that finds the records in `zone`, and write its authority in
    /// `directory`.
    pub async fn start(zone: Arc<Mutex<Zone>>, directory: &Path) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let address = listener.local_addr().expect("an address");
        let base = format!("https://localhost:{}", address.port());

        let mut params = CertificateParams::new(Vec::new()).expect("no name");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().expect("a key");
        let authority = CertifiedIssuer::self_signed(params, key).expect("an authority");
        let ca_file = directory.join("acme-ca.pem");
        std::fs::write(&ca_file, authority.pem()).expect("to write the authority");

        let key = KeyPair::generate().expect("a key");
        let certificate = CertificateParams::new(vec!["localhost".to_owned()])
            .expect("a name")
            .signed_by(&key, &authority)
            .expect("a certificate");
        let tls = ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .expect("the versions of TLS")
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().to_owned()],
                PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .expect("a configuration");

        let state = Arc::new(Mutex::new(Directory {
            url: base.to_owned(),
            authority,
            zone,
            nonces: HashSet::new(),
            accounts: Vec::new(),
            agreements: Vec::new(),
            orders: Vec::new(),
            attempts: 0,
            refusal: None,
            asks_for: None,
            retry_after: None,
            lifetime: 90 * DAY,
            age: Duration::ZERO,
        }));
        let router = Router::new().fallback(handle).with_state(state.to_owned());
        let listener = TlsListener(listener, TlsAcceptor::from(Arc::new(tls)));
        tokio::spawn(async move { axum::serve(listener, router).await });

        Self {
            url: format!("{base}/directory"),
            ca_file,
            directory: state,
        }
    }

    pub fn directory(&self) -> MutexGuard<'_, Directory> {
        self.directory.lock().expect("the directory")
    }
}

struct TlsListener(TcpListener, TlsAcceptor);

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, address) = self.0.accept().await.expect("a connection");
            // A client that refuses the certificate ends the handshake.
            if let Ok(stream) = self.1.accept(stream).await {
                return (stream, address);
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

// -----------------------------------------------------------------------------
// Answers

type Answer = Result<(StatusCode, Option<String>, Value), Refusal>;

async fn handle(
    State(directory): State<Arc<Mutex<Directory>>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let mut directory = directory.lock().expect("the directory");
    let nonce = random();
    directory.nonces.insert(nonce.to_owned());

    let builder = Response::builder().header("Replay-Nonce", nonce);
    let (builder, body) = match directory.answer(&method, uri.path(), &body) {
        Ok((status, location, Value::String(certificate))) => {
            assert!(location.is_none());
            let kind = "application/pem-certificate-chain";
            let builder = builder.status(status).header(header::CONTENT_TYPE, kind);
            (builder, certificate)
        }
        Ok((status, location, answer)) => {
            let mut builder = builder.status(status);
            if let Some(location) = location {
                builder = builder.header(header::LOCATION, location);
            }
            if let Some(retry_after) = directory.retry_after {
                builder = builder.header(header::RETRY_AFTER, retry_after);
            }
            (builder, answer.to_string())
        }
        Err(refusal) => {
            let mut builder = builder.status(refusal.status);
            if let Some(retry_after) = refusal.retry_after {
                builder = builder.header(header::RETRY_AFTER, retry_after);
            }
            (builder, refusal.body)
        }
    };
    builder.body(Body::from(body)).expect("an answer")
}

impl Directory {
    fn answer(&mut self, method: &Method, path: &str, body: &[u8]) -> Answer {
        let base = self.url.to_owned();
        if path == "/directory" {
            assert_eq!(method, Method::GET);
            let answer = json!({
                "newNonce": format!("{base}/new-nonce"),
                "newAccount": format!("{base}/new-account"),
                "newOrder": format!("{base}/new-order"),
                "revokeCert": format!("{base}/revoke"),
                "keyChange": format!("{base}/key-change"),
                "meta": {
                    "termsOfService": format!("{base}/terms"),
                    "profiles": {"shortlived": "six days"},
                },
            });
            return Ok((StatusCode::OK, None, answer));
        }
        if path == "/new-nonce" {
            return Ok((StatusCode::OK, None, Value::Null));
        }

        assert_eq!(method, Method::POST);
        let (account, payload) = self.check_signature(path, body)?;
        let path: Vec<_> = path.split('/').skip(1).collect();
        match path[..] {
            ["new-account"] => {
                self.agreements.push(payload);
                let location = format!("{base}/account/{account}");
                Ok((
                    StatusCode::CREATED,
                    Some(location),
                    json!({"status": "valid"}),
                ))
            }
            ["new-order"] => {
                self.attempts += 1;
                if let Some(refusal) = &self.refusal {
                    return Err(refusal.to_owned());
                }
                self.orders.push(Order::new(&payload));
                let index = self.orders.len() - 1;
                let location = format!("{base}/order/{index}");
                Ok((StatusCode::CREATED, Some(location), self.order(index)))
            }
            ["order", index] => {
                let index = index.parse().expect("an order");
                Ok((StatusCode::OK, None, self.order(index)))
            }
            ["authorization", order, index] => {
                let (order, index) = (order.parse().expect("one"), index.parse().expect("one"));
                Ok((StatusCode::OK, None, self.authorization(order, index)))
            }
            ["challenge", order, index] => {
                let (order, index) = (order.parse().expect("one"), index.parse().expect("one"));
                assert_eq!(payload, json!({}), "RFC 8555 section 7.5.1");
                self.validate(account, order, index);
                // The verdict is in the authorization, as if the check took time.
                let mut challenge = self.authorization(order, index)["challenges"][0].take();
                challenge["status"] = "processing".into();
                challenge["error"].take();
                Ok((StatusCode::OK, None, challenge))
            }
            ["finalize", index] => {
                let index = index.parse().expect("an order");
                self.finalize(index, &payload)?;
                Ok((StatusCode::OK, None, self.order(index)))
            }
            ["certificate", index] => {
                let index: usize = index.parse().expect("an order");
                let certificate = self.orders[index].certificate.to_owned();
                Ok((
                    StatusCode::OK,
                    None,
                    certificate.expect("a certificate").into(),
                ))
            }
            _ => panic!("no resource at {path:?}"),
        }
    }

    /// Check the JWS of a request (RFC 8555 section 6.2), and return the account that
    /// signed it with its payload.
    fn check_signature(&mut self, path: &str, body: &[u8]) -> Result<(usize, Value), Refusal> {
        let body: HashMap<String, String> = serde_json::from_slice(body).expect("a JWS");
        let decode = |text: &str| BASE64_URL_SAFE_NO_PAD.decode(text).expect("base64url");
        let protected: Value =
            serde_json::from_slice(&decode(&body["protected"])).expect("a header");

        assert_eq!(protected["alg"], "ES256");
        assert_eq!(protected["url"], format!("{}{path}", self.url));
        let nonce = protected["nonce"].as_str().expect("a nonce");
        assert!(self.nonces.remove(nonce), "a nonce of this server, once");

        let account = if path == "/new-account" {
            let coordinate = |name: &str| protected["jwk"][name].as_str().expect("one").to_owned();
            let key = (coordinate("x"), coordinate("y"));
            self.accounts.push(key);
            self.accounts.len() - 1
        } else {
            let url = protected["kid"].as_str().expect("the URL of an account");
            let id = url.strip_prefix(&format!("{}/account/", self.url));
            id.and_then(|id| id.parse().ok()).expect("an account")
        };
        let Some((x, y)) = self.accounts.get(account) else {
            return Err(problem(400, "accountDoesNotExist", "no such account"));
        };

        let point = [vec![4], decode(x), decode(y)].concat();
        let signed = format!("{}.{}", body["protected"], body["payload"]);
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
            .verify(signed.as_bytes(), &decode(&body["signature"]))
            .expect("the signature of the account");

        let payload = decode(&body["payload"]);
        // An empty payload reads a resource (RFC 8555 section 6.3).
        let payload =
            (!payload.is_empty()).then(|| serde_json::from_slice(&payload).expect("JSON"));
        Ok((account, payload.unwrap_or_default()))
    }

    fn order(&self, index: usize) -> Value {
        let order = &self.orders[index];
        let authorizations: Vec<_> = (0..order.authorizations.len())
            .map(|position| format!("{}/authorization/{index}/{position}", self.url))
            .collect();
        let mut answer = json!({
            "status": order.status,
            "authorizations": authorizations,
            "finalize": format!("{}/finalize/{index}", self.url),
        });
        if order.certificate.is_some() {
            answer["certificate"] = format!("{}/certificate/{index}", self.url).into();
        }
        answer
    }

    fn authorization(&self, order: usize, index: usize) -> Value {
        let authorization = &self.orders[order].authorizations[index];
        let mut challenge = json!({
            "type": "dns-01",
            "url": format!("{}/challenge/{order}/{index}", self.url),
            "token": authorization.token,
            "status": authorization.status,
        });
        if authorization.status == "invalid" {
            challenge["error"] = json!({
                "type": "urn:ietf:params:acme:error:unauthorized",
                "detail": format!("no TXT record that is right for {}", authorization.domain),
            });
        }
        let (kind, name) = self
            .asks_for
            .unwrap_or(("dns", authorization.domain.as_str()));
        json!({
            "status": authorization.status,
            "identifier": {"type": kind, "value": name},
            "wildcard": authorization.is_wildcard,
            "challenges": [challenge],
        })
    }

    /// RFC 8555 section 8.4: the digest of the token and of the key of the account is one
    /// of the values at `_acme-challenge`.
    fn validate(&mut self, account: usize, order: usize, index: usize) {
        let (x, y) = &self.accounts[account];
        // RFC 7638: the members of the key in this order, without a space.
        let key = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#);
        let encode = |data: &[u8]| BASE64_URL_SAFE_NO_PAD.encode(digest(&SHA256, data));
        let thumbprint = encode(key.as_bytes());

        let order = &mut self.orders[order];
        let authorization = &mut order.authorizations[index];
        let expected = (
            format!("_acme-challenge.{}", authorization.domain),
            encode(format!("{}.{thumbprint}", authorization.token).as_bytes()),
        );
        let is_right = self
            .zone
            .lock()
            .expect("the zone")
            .records
            .contains(&expected);

        authorization.status = if is_right { "valid" } else { "invalid" };
        order.status = if !is_right {
            "invalid"
        } else if order.authorizations.iter().all(|one| one.status == "valid") {
            "ready"
        } else {
            order.status
        };
    }

    fn finalize(&mut self, index: usize, payload: &Value) -> Result<(), Refusal> {
        let order = &mut self.orders[index];
        if order.status != "ready" {
            return Err(problem(403, "orderNotReady", "the order is not ready"));
        }

        let csr = payload["csr"].as_str().expect("a CSR");
        let csr = BASE64_URL_SAFE_NO_PAD.decode(csr).expect("base64url");
        let mut csr =
            CertificateSigningRequestParams::from_der(&csr.into()).expect("a CSR that is signed");
        let names: Vec<_> = csr.params.subject_alt_names.iter().map(name).collect();
        assert_eq!(names, order.domains, "RFC 8555 section 7.4");

        let from = SystemTime::now() - self.age;
        csr.params.not_before = OffsetDateTime::from(from);
        csr.params.not_after = OffsetDateTime::from(from + self.lifetime);
        let certificate = csr.signed_by(&self.authority).expect("a certificate");
        order.certificate = Some(format!("{}{}", certificate.pem(), self.authority.pem()));
        order.status = "valid";
        Ok(())
    }
}

impl Order {
    /// Whether the client asked to look at one of its records.
    pub fn is_answered(&self) -> bool {
        self.authorizations
            .iter()
            .any(|one| one.status != "pending")
    }

    fn new(payload: &Value) -> Self {
        let domains: Vec<String> = payload["identifiers"]
            .as_array()
            .expect("the identifiers")
            .iter()
            .map(|identifier| identifier["value"].as_str().expect("a domain").to_owned())
            .collect();
        Self {
            authorizations: domains
                .iter()
                .map(|domain| {
                    let name = domain.strip_prefix("*.");
                    Authorization {
                        domain: name.unwrap_or(domain).to_owned(),
                        is_wildcard: name.is_some(),
                        token: random(),
                        status: "pending",
                    }
                })
                .collect(),
            domains,
            profile: payload["profile"].as_str().map(str::to_owned),
            status: "pending",
            certificate: None,
        }
    }
}

pub fn problem(status: u16, kind: &str, detail: &str) -> Refusal {
    Refusal {
        status,
        retry_after: None,
        body: json!({
            "type": format!("urn:ietf:params:acme:error:{kind}"),
            "detail": detail,
        })
        .to_string(),
    }
}

fn name(name: &SanType) -> String {
    match name {
        SanType::DnsName(name) => name.to_string(),
        other => panic!("{other:?} is not a domain"),
    }
}

fn random() -> String {
    BASE64_URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>())
}
