//! # Layer module
//!
//! This module provides middlewares to give to the server implementation.
//! It could be seen as interceptor in h2.
//!
//! ## Labels of the access counters
//!
//! The server answers anyone who reaches its address, so nothing a request
//! carries may become a label value. `prometheus` keeps one series for each
//! distinct tuple of label values until the process exits and writes every one
//! of them into every scrape: a label read from the request lets a client grow
//! the process and its `/metrics` answer by one series per request, for good.
//!
//! - `method` goes through `method_label`, which knows ten values. hyper hands
//!   over any token as a method, so the method itself is not a bounded set.
//! - `status` is the status of the answer this server built.
//! - There is no `host` label: the client writes both the authority of the
//!   request target and the `Host` header as it likes. The access log carries
//!   them instead, since a log line is written once and not kept.

use std::{sync::LazyLock, time::Instant};

use axum::{
    body::Body,
    http::{Method, Request, header},
    middleware::Next,
};
use prometheus::{IntCounterVec, register_int_counter_vec};
use tracing::{Instrument, info, info_span};

// -----------------------------------------------------------------------------
// Telemetry

/// The labels of [`ACCESS_REQUEST`] and [`ACCESS_REQUEST_DURATION`]. None of
/// them may take its values from the request: see the module documentation.
const ACCESS_LABELS: [&str; 2] = ["method", "status"];

/// The `method` label of a request whose method [`method_label`] does not know.
const OTHER_METHOD: &str = "OTHER";

static ACCESS_REQUEST: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "http_access_requests_count",
        "Number of access request",
        &ACCESS_LABELS
    )
    .expect("'http_access_requests_count' to not be already registered")
});

static ACCESS_REQUEST_DURATION: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "http_access_requests_duration",
        "Duration of access requests, in microseconds",
        &ACCESS_LABELS
    )
    .expect("'http_access_requests_duration' to not be already registered")
});

/// The `method` label of a request: its method when it is one of the nine that
/// RFC 9110 section 9.3 and RFC 5789 (`PATCH`) define, [`OTHER_METHOD`] for
/// every other token.
fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::CONNECT => "CONNECT",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        Method::PATCH => "PATCH",
        _ => OTHER_METHOD,
    }
}

// -----------------------------------------------------------------------------
// Access

#[tracing::instrument(skip_all)]
pub async fn access(req: Request<Body>, next: Next) -> axum::response::Response {
    // ---------------------------------------------------------------------------------------------
    // Retrieve information
    // The method as the access counters label it; the log keeps it as sent.
    let counted_method = method_label(req.method());
    let method = req.method().to_string();
    let uri = req.uri().to_string();
    let headers = req.headers();

    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("<none>")
        .to_string();

    let referer = headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("<none>")
        .to_string();

    let forwarded = headers
        .get(header::FORWARDED)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("<none>")
        .to_string();

    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("<none>")
        .to_string();

    let host = req
        .uri()
        .host()
        .unwrap_or_else(|| {
            headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("<none>")
        })
        .to_string();

    // ---------------------------------------------------------------------------------------------
    // Call next handler
    let begin = Instant::now();
    let res = next.run(req).instrument(info_span!("next.run")).await;
    let duration = begin.elapsed().as_micros();

    // ---------------------------------------------------------------------------------------------
    // Emit the access log
    let status = res.status().as_u16();

    let labels: [&str; 2] = [counted_method, &status.to_string()];

    ACCESS_REQUEST.with_label_values(&labels).inc();

    ACCESS_REQUEST_DURATION
        .with_label_values(&labels)
        .inc_by(duration as u64);

    info!(
        method = method,
        uri = uri,
        origin = origin,
        referer = referer,
        forwarded = forwarded,
        agent = agent,
        host = host,
        duration = format!("{duration}us"),
        status = status,
        "Request received"
    );

    res
}

// -----------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        io::{Read, Write},
        net::{SocketAddr, TcpStream},
        time::Duration,
    };

    use axum::{
        Router, middleware,
        routing::{any, get},
    };
    use prometheus::{Encoder, TextEncoder, core::Collector};
    use tokio::net::TcpListener;

    use super::*;
    use crate::svc::http::server::handler;

    /// Requests per kind in `a_client_cannot_add_a_series_to_the_access_counters`:
    /// enough for a label read from the request to show as dozens of series.
    const WAVE: usize = 64;

    /// How long each of these requests takes at least.
    const THINK: Duration = Duration::from_millis(2);

    /// The labels of one series, as (name, value) pairs.
    type Labels = Vec<(String, String)>;

    fn labels(method: &str, status: &str) -> Labels {
        vec![
            ("method".to_owned(), method.to_owned()),
            ("status".to_owned(), status.to_owned()),
        ]
    }

    /// Sends `request` on a connection of its own and returns the status code
    /// of the answer, read to the end of the connection.
    fn status_of(address: SocketAddr, request: String) -> String {
        let mut stream = TcpStream::connect(address).expect("the server to accept a connection");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("a read timeout to be set");
        stream
            .write_all(request.as_bytes())
            .expect("the request to be written");

        let mut answer = Vec::new();
        stream
            .read_to_end(&mut answer)
            .expect("the answer to be read to its end");

        // "HTTP/1.1 200 OK": the status code is the second word.
        String::from_utf8_lossy(&answer)
            .split(' ')
            .nth(1)
            .unwrap_or("<no status>")
            .to_owned()
    }

    /// Every series of `family` in the default registry, with its value.
    fn series(family: &str) -> Vec<(Labels, u64)> {
        prometheus::gather()
            .iter()
            .filter(|candidate| candidate.name() == family)
            .flat_map(|family| family.get_metric())
            .map(|metric| {
                let labels = metric
                    .get_label()
                    .iter()
                    .map(|pair| (pair.name().to_owned(), pair.value().to_owned()))
                    .collect();

                (labels, metric.get_counter().value() as u64)
            })
            .collect()
    }

    #[test]
    fn a_method_label_is_one_of_ten_values() {
        for known in [
            "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
        ] {
            let method = Method::from_bytes(known.as_bytes()).expect("a method name to parse");
            assert_eq!(method_label(&method), known);
        }

        // Tokens that parse as a method and name none of the nine: an extension
        // method, a known one in another case, a known one with a suffix, and
        // one long enough that `http` stores it on the heap.
        let long = "X".repeat(4096);
        for unknown in ["PURGE", "get", "GETT", "PROBE7", long.as_str()] {
            let method = Method::from_bytes(unknown.as_bytes()).expect("a token to parse");
            assert_eq!(method_label(&method), OTHER_METHOD, "{unknown:.16}");
        }
    }

    /// Three kinds of request, each of which opens a series of its own in both
    /// access counters as soon as a label is read from the request: a `Host`
    /// header, the authority of an absolute-form target and a method that the
    /// client alone has chosen.
    ///
    /// The requests go through a real socket and hyper, as a client's would:
    /// what reaches the layer as a method or a host is hyper's to decide.
    ///
    /// To SEE THIS RED: add `"host"` back to `ACCESS_LABELS` and `&host` to the
    /// `labels` of `access` (two series become 129), or build those `labels`
    /// from `method` instead of `counted_method` (two become 65).
    #[tokio::test]
    async fn a_client_cannot_add_a_series_to_the_access_counters() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port to bind");
        let address = listener
            .local_addr()
            .expect("the listener to have an address");

        let router = Router::new()
            .route("/healthz", get(handler::healthz))
            .fallback(any(handler::not_found))
            .layer(middleware::from_fn(|req, next: Next| async {
                tokio::time::sleep(THINK).await;
                next.run(req).await
            }))
            .layer(middleware::from_fn(access));

        let server =
            tokio::spawn(async move { axum::serve(listener, router.into_make_service()).await });

        // The client blocks, on a thread of its own: this runtime has a single
        // thread, and it serves while the test waits for the client.
        let statuses = tokio::task::spawn_blocking(move || {
            let mut statuses = Vec::with_capacity(3 * WAVE);
            for i in 0..WAVE {
                statuses.push(status_of(
                    address,
                    format!(
                        "GET /healthz HTTP/1.1\r\nHost: probe-host-{i}.example\r\nConnection: close\r\n\r\n"
                    ),
                ));
                statuses.push(status_of(
                    address,
                    format!(
                        "GET http://probe-authority-{i}.example/healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
                    ),
                ));
                statuses.push(status_of(
                    address,
                    format!("PROBE{i} /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
                ));
            }

            statuses
        })
        .await
        .expect("the client not to panic");

        server.abort();

        // Every request was answered by the router, so each went through the
        // layer: none was refused by hyper before it.
        assert_eq!(statuses.len(), 3 * WAVE);
        for wave in statuses.chunks(3) {
            assert_eq!(wave, ["200", "200", "405"]);
        }

        let expected = BTreeSet::from([labels("GET", "200"), labels(OTHER_METHOD, "405")]);
        for family in [
            "http_access_requests_count",
            "http_access_requests_duration",
        ] {
            let found: BTreeSet<Labels> = series(family)
                .into_iter()
                .map(|(labels, _)| labels)
                .collect();

            assert_eq!(
                found,
                expected,
                "{family}: {} requests are two series",
                3 * WAVE
            );
        }

        // Nothing is lost by the grouping: each request is counted once.
        let mut counts = series("http_access_requests_count");
        counts.sort();
        assert_eq!(
            counts,
            [
                (labels("GET", "200"), 2 * WAVE as u64),
                (labels(OTHER_METHOD, "405"), WAVE as u64),
            ]
        );

        // The durations are in the unit that the help text gives.
        let durations: u64 = series("http_access_requests_duration")
            .into_iter()
            .map(|(_, duration)| duration)
            .sum();
        assert!(
            durations >= 3 * WAVE as u64 * THINK.as_micros() as u64,
            "{} requests of {THINK:?} at least are {durations} microseconds",
            3 * WAVE
        );
        let help = ACCESS_REQUEST_DURATION.desc()[0].help.to_owned();
        assert!(help.contains("microseconds"), "got {help:?}");

        // And nothing the client wrote is in what a scrape returns.
        let mut exposition = Vec::new();
        TextEncoder::new()
            .encode(&prometheus::gather(), &mut exposition)
            .expect("the registry to encode");
        let exposition = String::from_utf8_lossy(&exposition);
        assert!(exposition.contains("http_access_requests_count{"));
        for written in ["probe-host-", "probe-authority-", "PROBE", ".example"] {
            assert!(
                !exposition.contains(written),
                "{written:?} is in the exposition"
            );
        }
    }
}
