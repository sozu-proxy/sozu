//! End-to-end coverage for a request host whose leftmost label is empty.
//!
//! `Host: .secret.svc.example.com` passes `hostname_and_port`
//! (`crates/proto/src/protocol/kawa_h1/parser.rs`) and reaches the routing trie.
//! Once the exact child missed, `TrieNode::lookup_recursive`
//! (`crates/proto/src/router/pattern_trie.rs`) read `.secret` as the single label
//! `secret`: the `*.svc.example.com` wildcard answered, `$HOST[1]` was
//! `secret`, and its `rewrite_host = "$HOST[1].internal"` sent the backend
//! `Host: secret.internal`, the name the exact `secret.svc.example.com`
//! frontend sends only after its `required_auth` passed. The lookup now
//! misses, so the request gets the no-route answer: a 404, since nothing
//! here is a catch-all.
//!
//! One worker serves a plain HTTP listener and an HTTPS listener with
//! `strict_sni_binding = false`; under the default binding the request is
//! already refused with a 421, because no SAN covers the host. Each leg
//! (HTTP/1.1, HTTP/1.1 over TLS, HTTP/2) sends the bypass request and three
//! controls. Each backend echoes the `Host` it received and keeps a log of
//! them, so the test reads both what the client got and what reached each
//! backend.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    sync::Arc,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, Cluster, ListenerType,
        RequestHttpFrontend, RulePosition, request::RequestType,
    },
};

use crate::{
    http_utils::http_ok_response,
    mock::{
        aggregator::Aggregator, async_backend::BackendHandle as AsyncBackend, client::Client,
        https_client::Verifier,
    },
    port_registry::{attach_reserved_http_listener, attach_reserved_https_listener},
    sozu::worker::Worker,
    tests::{
        State,
        h2_utils::{
            H2_FLAG_END_STREAM, H2_FRAME_DATA, H2_FRAME_HEADERS, H2Frame, h2_handshake,
            parse_h2_frames, raw_h2_connection_with_sni, read_all_available, stream_status_matches,
        },
        repeat_until_error_or,
        tests::create_local_address,
    },
};

const WILDCARD_CLUSTER: &str = "empty_label_wildcard";
const SECRET_CLUSTER: &str = "empty_label_secret";

/// How long a client waits for one answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// The `Host` of every request one backend received, in order.
#[derive(Debug, Clone, Default)]
struct HostLog {
    hosts: Vec<String>,
}

impl Aggregator for HostLog {}

/// A backend answering 200 to every request with `<name> host=<Host>` as
/// its body, and logging that `Host`.
fn spawn_host_echo_backend(name: &'static str, address: SocketAddr) -> AsyncBackend<HostLog> {
    AsyncBackend::spawn_detached_backend(
        name,
        address,
        HostLog::default(),
        Box::new(move |mut stream: &TcpStream, _: &str, mut log: HostLog| {
            let mut buffer = [0u8; 4096];
            let read = match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return log,
                Ok(read) => read,
            };
            let request = String::from_utf8_lossy(&buffer[..read]);
            let host = request
                .lines()
                .find_map(|line| {
                    let (field, value) = line.split_once(':')?;
                    field
                        .eq_ignore_ascii_case("host")
                        .then(|| value.trim().to_owned())
                })
                .unwrap_or_default();
            let _ = stream.write_all(http_ok_response(format!("{name} host={host}")).as_bytes());
            log.hosts.push(host);
            log
        }),
    )
}

/// The two frontends of one listener, both explicitly on the trie: the
/// wildcard maps its label to an internal name, the exact name carries
/// `required_auth`.
fn frontends(address: SocketAddr) -> [RequestHttpFrontend; 2] {
    [
        RequestHttpFrontend {
            hostname: "*.svc.example.com".to_owned(),
            position: RulePosition::Tree.into(),
            rewrite_host: Some("$HOST[1].internal".to_owned()),
            ..Worker::default_http_frontend(WILDCARD_CLUSTER, address)
        },
        RequestHttpFrontend {
            hostname: "secret.svc.example.com".to_owned(),
            position: RulePosition::Tree.into(),
            required_auth: Some(true),
            rewrite_host: Some("secret.internal".to_owned()),
            ..Worker::default_http_frontend(SECRET_CLUSTER, address)
        },
    ]
}

struct Proxy {
    worker: Worker,
    http: SocketAddr,
    https: SocketAddr,
    wildcard: AsyncBackend<HostLog>,
    secret: AsyncBackend<HostLog>,
}

fn start_proxy(name: &str) -> Proxy {
    let http = create_local_address();
    let https = create_local_address();
    let (config, mut listeners, state) = Worker::empty_config();
    attach_reserved_http_listener(&mut listeners, http);
    attach_reserved_https_listener(&mut listeners, https);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpListener(
        ListenerBuilder::new_http(http.into())
            .to_http(None)
            .expect("the HTTP listener must build"),
    ));
    let mut https_listener = ListenerBuilder::new_https(https.into())
        .to_tls(None)
        .expect("the HTTPS listener must build");
    https_listener.strict_sni_binding = Some(false);
    worker.send_proxy_request_type(RequestType::AddHttpsListener(https_listener));
    for (address, proxy) in [(http, ListenerType::Http), (https, ListenerType::Https)] {
        worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: address.into(),
            proxy: proxy.into(),
            from_scm: true,
        }));
    }
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: https.into(),
        certificate: CertificateAndKey {
            certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
            key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
            certificate_chain: vec![],
            versions: vec![],
            names: vec![],
        },
        expired_at: None,
    }));

    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        WILDCARD_CLUSTER,
    )));
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        authorized_hashes: vec![
            sozu_command_lib::basic_auth::hash_password("admin", b"secret")
                .expect("a salted entry"),
        ],
        www_authenticate: Some("Basic realm=\"secret\"".to_owned()),
        ..Worker::default_cluster(SECRET_CLUSTER)
    }));
    for frontend in frontends(http) {
        worker.send_proxy_request_type(RequestType::AddHttpFrontend(frontend));
    }
    for frontend in frontends(https) {
        worker.send_proxy_request_type(RequestType::AddHttpsFrontend(frontend));
    }

    let wildcard_address = create_local_address();
    let secret_address = create_local_address();
    for (cluster, address) in [
        (WILDCARD_CLUSTER, wildcard_address),
        (SECRET_CLUSTER, secret_address),
    ] {
        worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
            cluster,
            format!("{cluster}-0"),
            address,
            None,
        )));
    }
    let wildcard = spawn_host_echo_backend("WILDCARD", wildcard_address);
    let secret = spawn_host_echo_backend("SECRET", secret_address);

    worker.read_to_last();
    Proxy {
        worker,
        http,
        https,
        wildcard,
        secret,
    }
}

/// What a client got: the status, and the backend body when a backend
/// answered.
type Answer = (Option<u16>, Option<String>);

fn h1_request(host: &str, authorization: Option<&str>) -> String {
    let authorization = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    format!("GET / HTTP/1.1\r\nHost: {host}\r\n{authorization}Connection: close\r\n\r\n")
}

fn h1_answer(response: &str) -> Answer {
    let status = response
        .strip_prefix("HTTP/1.1 ")
        .and_then(|rest| rest.get(..3))
        .and_then(|code| code.parse().ok());
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .filter(|body| body.contains(" host="))
        .map(str::to_owned);
    (status, body)
}

fn plain_h1(proxy: &Proxy, host: &str, authorization: Option<&str>) -> Answer {
    let mut client = Client::new(
        format!("EMPTY-LABEL-H1 {host}"),
        proxy.http,
        h1_request(host, authorization),
    );
    client.connect();
    client.send();
    client
        .receive_until_eof(ANSWER_WITHIN)
        .map(|response| h1_answer(&response))
        .unwrap_or((None, None))
}

fn tls_h1(proxy: &Proxy, host: &str, authorization: Option<&str>) -> Answer {
    let mut config = crate::crypto::client_config_builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let server_name =
        rustls::pki_types::ServerName::try_from("localhost").expect("a valid server name");
    let connection =
        rustls::ClientConnection::new(Arc::new(config), server_name).expect("a TLS client");
    let tcp = TcpStream::connect(proxy.https).expect("could not connect to sozu");
    tcp.set_read_timeout(Some(Duration::from_millis(200)))
        .expect("set read timeout");
    let mut tls = rustls::StreamOwned::new(connection, tcp);
    super::h2_utils::finish_tls_handshake(&mut tls).expect("the TLS handshake with sozu completes");
    if tls
        .write_all(h1_request(host, authorization).as_bytes())
        .is_err()
    {
        return (None, None);
    }
    let started = Instant::now();
    let mut response = Vec::new();
    let mut buffer = [0u8; 4096];
    while started.elapsed() < ANSWER_WITHIN {
        match tls.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => response.extend_from_slice(&buffer[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }
    h1_answer(&String::from_utf8_lossy(&response))
}

/// A GET HEADERS block: `:method GET`, `:path /` and `:scheme https` from
/// the static table, then `:authority` and the optional `authorization` as
/// literals without indexing and without Huffman coding (RFC 7541 §6.2.2),
/// so any value under 128 bytes goes on the wire as written.
fn h2_headers(authority: &str, authorization: Option<&str>) -> Vec<u8> {
    let mut block = vec![0x82, 0x84, 0x87, 0x01, authority.len() as u8];
    block.extend_from_slice(authority.as_bytes());
    if let Some(value) = authorization {
        // `authorization` is static index 23: past the 4-bit prefix (15),
        // so the index continues in one more byte (23 - 15 = 8).
        block.extend_from_slice(&[0x0f, 0x08, value.len() as u8]);
        block.extend_from_slice(value.as_bytes());
    }
    block
}

fn h2(proxy: &Proxy, authority: &str, authorization: Option<&str>) -> Answer {
    let mut tls = raw_h2_connection_with_sni(proxy.https, "localhost");
    h2_handshake(&mut tls);
    let frame = H2Frame::headers(1, h2_headers(authority, authorization), true, true);
    if tls
        .write_all(&frame.encode())
        .and_then(|()| tls.flush())
        .is_err()
    {
        return (None, None);
    }
    // Read until stream 1 ends rather than for a fixed number of rounds:
    // the connection's 2 s read timeout would make every round that finds
    // nothing more to read cost 2 s.
    tls.sock
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");
    let started = Instant::now();
    let mut received = Vec::new();
    let mut frames = Vec::new();
    while started.elapsed() < ANSWER_WITHIN {
        received.extend(read_all_available(&mut tls, Duration::from_millis(100)));
        frames = parse_h2_frames(&received);
        let stream_ended = frames.iter().any(|(frame_type, flags, stream_id, _)| {
            *stream_id == 1
                && flags & H2_FLAG_END_STREAM != 0
                && matches!(*frame_type, H2_FRAME_DATA | H2_FRAME_HEADERS)
        });
        if stream_ended {
            break;
        }
    }
    let status = [200, 401, 404, 421]
        .into_iter()
        .find(|status| stream_status_matches(&frames, 1, *status));
    let body: Vec<u8> = frames
        .iter()
        .filter(|(frame_type, _, stream_id, _)| *frame_type == H2_FRAME_DATA && *stream_id == 1)
        .flat_map(|(_, _, _, payload)| payload.iter().copied())
        .collect();
    let body = String::from_utf8_lossy(&body).into_owned();
    (status, body.contains(" host=").then_some(body))
}

/// To SEE THIS RED: in `TrieNode::lookup_recursive`
/// (`crates/proto/src/router/pattern_trie.rs`), delete the `pos == Some(0)` early
/// return. On all three legs `.secret.svc.example.com` then answers
/// `(Some(200), Some("WILDCARD host=secret.internal"))`, and the wildcard
/// backend logs `secret.internal` three times.
fn try_an_empty_leftmost_label_reaches_neither_the_wildcard_nor_its_backend() -> State {
    let mut proxy = start_proxy("EMPTY-LABEL");
    let credentials = format!("Basic {}", STANDARD.encode("admin:secret"));
    let legs: [(&str, fn(&Proxy, &str, Option<&str>) -> Answer); 3] = [
        ("HTTP/1.1", plain_h1),
        ("HTTP/1.1 TLS", tls_h1),
        ("HTTP/2", h2),
    ];
    let wildcard_answer = (Some(200), Some("WILDCARD host=foo.internal".to_owned()));
    let secret_answer = (Some(200), Some("SECRET host=secret.internal".to_owned()));

    let mut failed = false;
    for (leg, send) in legs {
        for (host, authorization, expected) in [
            ("foo.svc.example.com", None, wildcard_answer.clone()),
            ("secret.svc.example.com", None, (Some(401), None)),
            (
                "secret.svc.example.com",
                Some(credentials.as_str()),
                secret_answer.clone(),
            ),
            (".secret.svc.example.com", None, (Some(404), None)),
        ] {
            let answer = send(&proxy, host, authorization);
            let verdict = if answer == expected { "ok" } else { "WRONG" };
            println!(
                "EMPTY-LABEL {leg:<12} {host:<24} auth={:<5} -> {answer:?} (expected {expected:?}) {verdict}",
                authorization.is_some(),
            );
            failed |= answer != expected;
        }
    }

    proxy.worker.soft_stop();
    let stopped = proxy.worker.wait_for_server_stop();
    let wildcard_hosts = proxy
        .wildcard
        .stop_and_get_aggregator()
        .unwrap_or_default()
        .hosts;
    let secret_hosts = proxy
        .secret
        .stop_and_get_aggregator()
        .unwrap_or_default()
        .hosts;
    println!(
        "EMPTY-LABEL backends: wildcard={wildcard_hosts:?} secret={secret_hosts:?} stopped={stopped}"
    );

    // One control per leg reached each backend, and nothing else did.
    let backends_saw_only_the_controls =
        wildcard_hosts == ["foo.internal"; 3] && secret_hosts == ["secret.internal"; 3];
    if !failed && backends_saw_only_the_controls && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_an_empty_leftmost_label_reaches_neither_the_wildcard_nor_its_backend() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "router: a host with an empty leftmost label is not served by the trie wildcard",
            try_an_empty_leftmost_label_reaches_neither_the_wildcard_nor_its_backend,
        ),
        State::Success,
    );
}
