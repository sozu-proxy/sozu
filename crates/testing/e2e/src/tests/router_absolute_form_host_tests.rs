//! End-to-end coverage for a request host in the DNS absolute form, one
//! trailing dot (RFC 1034 §3.1): `Host: admin.example.com.` names the
//! host of the `admin.example.com` frontend.
//!
//! The router used to keep that dot, so the dotted host reached no tree
//! frontend and fell through to a `hostname = "*"`, `position = "POST"`
//! catch-all on the same cluster. Basic auth (`required_auth`) and the deny
//! policy (`redirect = "unauthorized"`) run on the selected frontend only,
//! so they never ran, while the TLS side already treated the two spellings
//! as one host (`authority_matched_cert_name` in
//! `crates/proto/src/protocol/mux/router.rs`) and let the request through the SNI
//! binding. `split_absolute_form` (`crates/proto/src/router/mod.rs`) now removes the
//! dot on lookup and on insert and remove.
//!
//! One cluster, three frontends, the same on every leg: plain HTTP/1.1,
//! HTTPS HTTP/1.1 and HTTPS HTTP/2. Every frontend adds a request header
//! `x-frontend: <name>`, and the echo backend answers 200 with that header
//! and the `Host` it received, so each answer says which frontend served it
//! and that the forwarded host is still the client's spelling. Each leg
//! also sends the dotted host with a port and in upper case, and the two
//! HTTP/1.1 legs an absolute-form request target,
//! `GET <scheme>://admin.example.com./users`, with the same `Host` and with
//! `Host: other.example.com`: the target's host decides.
//!
//! To SEE THIS RED: make `split_absolute_form` return
//! `(hostname, HostnameForm::Relative)` unconditionally. Every dotted case
//! except the catch-all one is then served by `catch-all`.

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    str::from_utf8,
    sync::Arc,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, Cluster, Header, HeaderPosition,
        ListenerType, RedirectPolicy, Request, RequestHttpFrontend, RulePosition, SocketAddress,
        request::RequestType,
    },
};

use crate::{
    mock::{aggregator::SimpleAggregator, async_backend::BackendHandle as AsyncBackend},
    sozu::worker::Worker,
    tests::{
        State,
        h2_utils::{
            H2_FLAG_END_STREAM, H2_FRAME_DATA, H2_FRAME_HEADERS, H2_FRAME_RST_STREAM, H2Frame,
            advance_one_frame, decode_status, h2_handshake, raw_h2_connection_with_sni,
        },
        repeat_until_error_or,
        tests::create_local_address,
    },
};

const CLUSTER: &str = "absolute_form_cluster";

/// SHA-256 of `secret`, as `redirect_rewrite_auth_tests` pins it.
const SECRET_SHA256_HEX: &str = "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b";

/// `base64("admin:secret")`.
const CREDENTIALS: &str = "YWRtaW46c2VjcmV0";

/// How long one exchange may take before it counts as unanswered.
const EXCHANGE_DEADLINE: Duration = Duration::from_secs(5);

/// The names the test certificate is installed under, so the SNI of every
/// host below resolves to it and the SNI binding accepts its authority.
const CERTIFICATE_NAMES: [&str; 3] = [
    "admin.example.com",
    "internal.example.com",
    "other.example.com",
];

/// One request and the answer it must get: `(host, with credentials,
/// status, backend body or None when Sōzu answers itself)`. `{port}` in a
/// host or a body stands for the listener's port.
type Case = (&'static str, bool, u16, Option<&'static str>);

const CASES: [Case; 14] = [
    ("admin.example.com.", false, 401, None),
    (
        "admin.example.com.",
        true,
        200,
        Some("frontend=admin host=admin.example.com."),
    ),
    ("internal.example.com.", false, 401, None),
    (
        "other.example.com.",
        false,
        200,
        Some("frontend=catch-all host=other.example.com."),
    ),
    // The dotted host with a port, and in upper case: the same host.
    ("admin.example.com.:{port}", false, 401, None),
    (
        "admin.example.com.:{port}",
        true,
        200,
        Some("frontend=admin host=admin.example.com.:{port}"),
    ),
    ("ADMIN.EXAMPLE.COM.", false, 401, None),
    (
        "ADMIN.EXAMPLE.COM.",
        true,
        200,
        Some("frontend=admin host=ADMIN.EXAMPLE.COM."),
    ),
    // The controls, without the dot: unchanged.
    ("admin.example.com", false, 401, None),
    (
        "admin.example.com",
        true,
        200,
        Some("frontend=admin host=admin.example.com"),
    ),
    ("internal.example.com", false, 401, None),
    (
        "other.example.com",
        false,
        200,
        Some("frontend=catch-all host=other.example.com"),
    ),
    ("admin.example.com:{port}", false, 401, None),
    (
        "admin.example.com:{port}",
        true,
        200,
        Some("frontend=admin host=admin.example.com:{port}"),
    ),
];

/// HTTP/1.1 only: an absolute-form request target (RFC 9112 §3.2.2) naming
/// the dotted host, `GET <scheme>://admin.example.com./users`, sent with the
/// same `Host` and with `Host: other.example.com`, the host of the
/// catch-all. The request target wins over `Host` (kawa's H1 parser takes
/// the authority from the target and elides `Host`), so both are routed by
/// the target's host. `(Host, with credentials, status, backend body or
/// None)`.
const ABSOLUTE_TARGET_CASES: [Case; 4] = [
    ("admin.example.com.", false, 401, None),
    (
        "admin.example.com.",
        true,
        200,
        Some("frontend=admin host=admin.example.com."),
    ),
    ("other.example.com", false, 401, None),
    (
        "other.example.com",
        true,
        200,
        Some("frontend=admin host=admin.example.com."),
    ),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Leg {
    Http1,
    Https1,
    Https2,
}

fn tag(name: &str) -> Vec<Header> {
    vec![Header {
        position: HeaderPosition::Request as i32,
        key: "x-frontend".to_owned(),
        val: name.to_owned(),
    }]
}

/// The value of header `name` in a raw HTTP/1.1 request, or `-`.
fn request_header<'a>(request: &'a str, name: &str) -> &'a str {
    request
        .split("\r\n")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
        .unwrap_or("-")
}

/// Answer every request with `frontend=<x-frontend> host=<Host>`.
fn spawn_echo_backend(address: SocketAddr) -> AsyncBackend<SimpleAggregator> {
    AsyncBackend::spawn_detached_backend(
        "ABSOLUTE_FORM_BACKEND",
        address,
        SimpleAggregator::default(),
        Box::new(|mut stream, _name, mut aggregator| {
            // A GET carries no body: the request ends at its blank line,
            // which may arrive over several segments.
            let mut received = Vec::new();
            let mut buf = [0u8; 4096];
            while !received.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => return aggregator,
                    Ok(n) => received.extend_from_slice(&buf[..n]),
                }
            }
            aggregator.requests_received += 1;
            let request = String::from_utf8_lossy(&received);
            let body = format!(
                "frontend={} host={}",
                request_header(&request, "x-frontend"),
                request_header(&request, "host"),
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            if stream.write_all(response.as_bytes()).is_ok() {
                aggregator.responses_sent += 1;
            }
            aggregator
        }),
    )
}

/// A worker with one listener of `leg`'s kind, the cluster, its three
/// frontends and the echo backend.
fn setup(name: &str, leg: Leg) -> (Worker, SocketAddr, AsyncBackend<SimpleAggregator>) {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let (config, mut listeners, state) = Worker::empty_config();
    let https = leg != Leg::Http1;
    if https {
        crate::port_registry::attach_reserved_https_listener(&mut listeners, front_address);
    } else {
        crate::port_registry::attach_reserved_http_listener(&mut listeners, front_address);
    }
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    let listener = if https {
        RequestType::AddHttpsListener(
            ListenerBuilder::new_https(front_address.into())
                .to_tls(None)
                .expect("default HTTPS listener must build"),
        )
    } else {
        RequestType::AddHttpListener(
            ListenerBuilder::new_http(front_address.into())
                .to_http(None)
                .expect("default HTTP listener must build"),
        )
    };
    worker.send_proxy_request(Request {
        request_type: Some(listener),
    });
    worker.send_proxy_request(Request {
        request_type: Some(RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: front_address.into(),
            proxy: if https {
                ListenerType::Https
            } else {
                ListenerType::Http
            }
            .into(),
            from_scm: true,
        })),
    });
    if https {
        worker.send_proxy_request(Request {
            request_type: Some(RequestType::AddCertificate(AddCertificate {
                address: SocketAddress::from(front_address),
                certificate: CertificateAndKey {
                    certificate: include_str!("../../../../lib/assets/local-certificate.pem")
                        .to_owned(),
                    key: include_str!("../../../../lib/assets/local-key.pem").to_owned(),
                    certificate_chain: vec![],
                    versions: vec![],
                    names: CERTIFICATE_NAMES.map(str::to_owned).to_vec(),
                },
                expired_at: None,
            })),
        });
    }

    worker.send_proxy_request(
        RequestType::AddCluster(Cluster {
            authorized_hashes: vec![format!("admin:{SECRET_SHA256_HEX}")],
            www_authenticate: Some("Basic realm=\"absolute-form\"".to_owned()),
            ..Worker::default_cluster(CLUSTER)
        })
        .into(),
    );
    let frontends = [
        RequestHttpFrontend {
            hostname: "admin.example.com".to_owned(),
            position: RulePosition::Tree.into(),
            required_auth: Some(true),
            headers: tag("admin"),
            ..Worker::default_http_frontend(CLUSTER, front_address)
        },
        RequestHttpFrontend {
            hostname: "internal.example.com".to_owned(),
            position: RulePosition::Tree.into(),
            redirect: Some(RedirectPolicy::Unauthorized as i32),
            headers: tag("internal"),
            ..Worker::default_http_frontend(CLUSTER, front_address)
        },
        RequestHttpFrontend {
            hostname: "*".to_owned(),
            position: RulePosition::Post.into(),
            headers: tag("catch-all"),
            ..Worker::default_http_frontend(CLUSTER, front_address)
        },
    ];
    for frontend in frontends {
        worker.send_proxy_request(
            if https {
                RequestType::AddHttpsFrontend(frontend)
            } else {
                RequestType::AddHttpFrontend(frontend)
            }
            .into(),
        );
    }
    worker.send_proxy_request(
        RequestType::AddBackend(Worker::default_backend(
            CLUSTER,
            "absolute_form_back_0",
            back_address,
            None,
        ))
        .into(),
    );
    let backend = spawn_echo_backend(back_address);
    worker.read_to_last();
    (worker, front_address, backend)
}

/// Read until the peer closes or `EXCHANGE_DEADLINE` passes.
fn read_until_close(stream: &mut impl Read) -> Vec<u8> {
    let deadline = Instant::now() + EXCHANGE_DEADLINE;
    let mut received = Vec::new();
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    received
}

/// `(status, body)` of a raw HTTP/1.1 response.
fn parse_h1_response(raw: &[u8]) -> (Option<u16>, String) {
    let text = String::from_utf8_lossy(raw);
    let status = text
        .strip_prefix("HTTP/1.1 ")
        .and_then(|rest| rest.get(..3))
        .and_then(|code| code.parse().ok());
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default();
    (status, body)
}

fn h1_request(target: &str, host: &str, credentials: bool) -> String {
    let authorization = if credentials {
        format!("Authorization: Basic {CREDENTIALS}\r\n")
    } else {
        String::new()
    };
    format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n{authorization}Connection: close\r\n\r\n")
}

fn exchange_http1(
    front: SocketAddr,
    target: &str,
    host: &str,
    credentials: bool,
) -> (Option<u16>, String) {
    let mut tcp = TcpStream::connect(front).expect("connect to the HTTP listener");
    tcp.set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");
    tcp.write_all(h1_request(target, host, credentials).as_bytes())
        .expect("send the HTTP/1.1 request");
    parse_h1_response(&read_until_close(&mut tcp))
}

/// The SNI a client sends for `host`: no port, no absolute-form trailing
/// dot (RFC 6066 §3), lower case.
fn sni_of(host: &str) -> String {
    let name = host.split_once(':').map_or(host, |(name, _)| name);
    name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase()
}

fn exchange_https1(
    front: SocketAddr,
    target: &str,
    host: &str,
    credentials: bool,
) -> (Option<u16>, String) {
    let mut config = crate::crypto::client_config_builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(crate::mock::https_client::Verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    // The SNI carries no trailing dot (RFC 6066 §3); the `Host` keeps it.
    let sni = rustls::pki_types::ServerName::try_from(sni_of(host)).expect("SNI must parse");
    let connection =
        rustls::ClientConnection::new(Arc::new(config), sni).expect("client TLS state must build");
    let tcp = TcpStream::connect(front).expect("connect to the HTTPS listener");
    tcp.set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");
    let mut tls = rustls::StreamOwned::new(connection, tcp);
    super::h2_utils::finish_tls_handshake(&mut tls).expect("the TLS handshake with sozu completes");
    tls.write_all(h1_request(target, host, credentials).as_bytes())
        .expect("send the HTTPS/1.1 request");
    tls.flush().expect("flush the HTTPS/1.1 request");
    parse_h1_response(&read_until_close(&mut tls))
}

/// A literal header field without indexing whose name is static-table
/// entry `index` (RFC 7541 §6.2.2), value without Huffman coding.
fn literal_with_indexed_name(block: &mut Vec<u8>, index: u8, value: &str) {
    if index < 15 {
        block.push(index);
    } else {
        block.push(0x0f);
        block.push(index - 15);
    }
    let length = u8::try_from(value.len()).expect("a short value");
    assert!(length < 0x7f, "one length byte");
    block.push(length);
    block.extend_from_slice(value.as_bytes());
}

fn exchange_https2(front: SocketAddr, host: &str, credentials: bool) -> (Option<u16>, String) {
    // The SNI carries no trailing dot (RFC 6066 §3); `:authority` keeps it.
    let mut tls = raw_h2_connection_with_sni(front, &sni_of(host));
    h2_handshake(&mut tls);
    tls.sock
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");

    // :method GET, :path /, :scheme https (static indices 2, 4, 7).
    let mut block = vec![0x82, 0x84, 0x87];
    literal_with_indexed_name(&mut block, 1, host); // :authority
    if credentials {
        literal_with_indexed_name(&mut block, 23, &format!("Basic {CREDENTIALS}"));
    }
    tls.write_all(&H2Frame::headers(1, block, true, true).encode())
        .expect("send the HEADERS frame");
    tls.flush().expect("flush the HEADERS frame");

    let deadline = Instant::now() + EXCHANGE_DEADLINE;
    let mut carry = Vec::new();
    let mut buf = [0u8; 4096];
    let mut status = None;
    let mut body = Vec::new();
    'read: while Instant::now() < deadline {
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => carry.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(_) => break,
        }
        while let Some((frame_type, flags, stream_id, payload)) = advance_one_frame(&mut carry) {
            if stream_id != 1 {
                continue;
            }
            match frame_type {
                H2_FRAME_HEADERS if status.is_none() => status = decode_status(&payload),
                H2_FRAME_DATA => body.extend_from_slice(&payload),
                H2_FRAME_RST_STREAM => break 'read,
                _ => {}
            }
            if flags & H2_FLAG_END_STREAM != 0 {
                break 'read;
            }
        }
    }
    (status, from_utf8(&body).unwrap_or_default().to_owned())
}

fn try_an_absolute_form_host_reaches_its_frontend(leg: Leg) -> State {
    let (mut worker, front, mut backend) = setup(&format!("ABSOLUTE-FORM-{leg:?}"), leg);
    let port = front.port().to_string();
    let scheme = if leg == Leg::Http1 { "http" } else { "https" };
    let absolute_target = format!("{scheme}://admin.example.com./users");
    let mut requests: Vec<(String, String, bool, u16, Option<String>)> = CASES
        .iter()
        .map(|(host, credentials, status, body)| {
            (
                "/".to_owned(),
                host.replace("{port}", &port),
                *credentials,
                *status,
                body.map(|body| body.replace("{port}", &port)),
            )
        })
        .collect();
    if leg != Leg::Https2 {
        requests.extend(
            ABSOLUTE_TARGET_CASES
                .iter()
                .map(|(host, credentials, status, body)| {
                    (
                        absolute_target.clone(),
                        (*host).to_owned(),
                        *credentials,
                        *status,
                        body.map(str::to_owned),
                    )
                }),
        );
    }
    let mut state = State::Success;
    for (target, host, credentials, expected_status, expected_body) in requests {
        let (status, body) = match leg {
            Leg::Http1 => exchange_http1(front, &target, &host, credentials),
            Leg::Https1 => exchange_https1(front, &target, &host, credentials),
            Leg::Https2 => exchange_https2(front, &host, credentials),
        };
        // A 401 is Sōzu's own answer, so its body never comes from the
        // backend; a 200 must carry exactly the backend's echo.
        let served_as_expected = status == Some(expected_status)
            && match &expected_body {
                Some(expected) => body == *expected,
                None => !body.contains("frontend="),
            };
        if !served_as_expected {
            eprintln!(
                "{leg:?} GET {target} Host: {host} (credentials: {credentials}) -> {status:?} \
                 {body:?}, expected {expected_status} {expected_body:?}"
            );
            state = State::Fail;
        }
    }
    worker.soft_stop();
    worker.wait_for_server_stop();
    backend.stop_and_get_aggregator();
    state
}

#[test]
fn test_an_absolute_form_host_reaches_its_frontend_over_http1() {
    assert_eq!(
        repeat_until_error_or(1, "absolute-form host, HTTP/1.1", || {
            try_an_absolute_form_host_reaches_its_frontend(Leg::Http1)
        }),
        State::Success
    );
}

#[test]
fn test_an_absolute_form_host_reaches_its_frontend_over_https1() {
    assert_eq!(
        repeat_until_error_or(1, "absolute-form host, HTTPS HTTP/1.1", || {
            try_an_absolute_form_host_reaches_its_frontend(Leg::Https1)
        }),
        State::Success
    );
}

#[test]
fn test_an_absolute_form_host_reaches_its_frontend_over_h2() {
    assert_eq!(
        repeat_until_error_or(1, "absolute-form host, HTTP/2", || {
            try_an_absolute_form_host_reaches_its_frontend(Leg::Https2)
        }),
        State::Success
    );
}
