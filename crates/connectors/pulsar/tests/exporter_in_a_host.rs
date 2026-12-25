//! What `sozu exporter pulsar` says when it cannot reach the broker, to the log
//! of Sōzu and to the Sentry of its `[sentry]` section, which it ignored.

mod host_logger;

use std::{
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    sync::mpsc,
    thread,
    time::Duration,
};

use host_logger::{install, lines_with};
use log::Level;
use sozu_pulsar_connector::{
    exporter::{Error, ExporterConfiguration, run},
    svc::{
        config::{Pulsar, Retry},
        logging::SentryContext,
    },
};

const DEADLINE: Duration = Duration::from_secs(20);

/// Answer every request, and hand over what each of them carried.
fn serve_sentry(listener: TcpListener) -> mpsc::Receiver<String> {
    let (sender, requests) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("a connection");
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            // An envelope says how long it is in its head, and its last item
            // says what happened: reading until the text is there is enough.
            while !String::from_utf8_lossy(&request).contains(FAILURE) {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = sender.send(String::from_utf8_lossy(&request).into_owned());
        }
    });
    requests
}

const FAILURE: &str = "Could not export the backend events to Pulsar";

#[test]
fn a_broker_out_of_reach_is_logged_and_sent_to_sentry() {
    install();
    let sentry = TcpListener::bind("127.0.0.1:0").expect("a port");
    let dsn = format!(
        "http://key@{}/1",
        sentry.local_addr().expect("a local address")
    );
    let requests = serve_sentry(sentry);
    // Nothing listens on this port once the listener is dropped.
    let closed = TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a port");

    let outcome = run(ExporterConfiguration {
        events_socket: PathBuf::from("/nonexistent/events.sock"),
        producer_name: "exporter".to_owned(),
        pulsar: Pulsar {
            url: format!("pulsar+ssl://{closed}"),
            token: "token".to_owned(),
            topic: "persistent://public/default/events".to_owned(),
            retry: Retry {
                timeout: 100,
                keep_alive: 30_000,
                min_backoff_duration: 1,
                max_backoff_duration: 1,
                max_retries: 0,
            },
            tls_trust_certs: None,
            tls_allow_insecure_connection: true,
        },
        sentry: Some(SentryContext::new(dsn, "test")),
    });

    assert!(
        matches!(outcome, Err(Error::CreateClient(_))),
        "nothing answers for the broker, got {outcome:?}"
    );

    let warnings = lines_with("certificate is not verified");
    assert_eq!(warnings.len(), 1, "one line, once: {warnings:?}");
    assert_eq!(warnings[0].level, Level::Warn);

    let failures = lines_with(FAILURE);
    assert_eq!(failures.len(), 1, "one line, once: {failures:?}");
    assert_eq!(failures[0].level, Level::Error);
    assert_eq!(failures[0].target, "sozu_pulsar_connector::exporter");

    let request = requests
        .recv_timeout(DEADLINE)
        .expect("Sentry to hear of the failure");
    assert!(
        request.contains(FAILURE),
        "Sentry must get the error itself, got {request}"
    );
}
