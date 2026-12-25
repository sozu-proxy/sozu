//! # Handler module
//!
//! This module provides handlers to use with the server implementation
//!
//! Their spans leave the arguments out: a span goes to the log with each line
//! written in it, and to Sentry, and a request may carry an `Authorization`.

use std::{
    sync::{Arc, LazyLock},
    time::SystemTime,
};

use axum::{
    body::Body,
    extract::State,
    http::{HeaderValue, Request, Response, StatusCode, header},
};
use prometheus::{Encoder, IntCounterVec, TextEncoder, register_int_counter_vec};
use sozu_client::{Client, Sender};
use sozu_command_lib::proto::command::{
    self, AggregatedMetrics, QueryMetricsOptions, ResponseContent, request::RequestType,
    response_content::ContentType,
};
use tracing::{debug, error};

use crate::svc::{http::server, telemetry::prometheus::convert_metrics_to_prometheus};

// -----------------------------------------------------------------------------
// Telemetry

/// The `QueryMetrics` requests sent to Sōzu, by outcome (`ok`, `invalid`,
/// `error`). Beside `http_access_requests_count`, it shows how many of the
/// `/metrics` requests received reached Sōzu: the others were answered with
/// the outcome of a query already made (`server::scrape::ScrapeCache`).
static SOZU_METRICS_QUERIES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "sozu_metrics_queries_count",
        "Number of metrics queries sent to Sōzu",
        &["outcome"]
    )
    .expect("'sozu_metrics_queries_count' to not be already registered")
});

// -----------------------------------------------------------------------------
// Constants

pub const X_REQUEST_ID: &str = "X-Request-Id";
pub const X_TIMESTAMP: &str = "X-Timestamp";

// -----------------------------------------------------------------------------
// Sōzu metrics query

#[derive(Debug)]
enum QueryMetricsError {
    Client(sozu_client::Error),
    /// Boxed: `command::Response` is the largest thing this module can fail
    /// with, and carrying it inline makes every `Result<_, QueryMetricsError>`
    /// oversized (`clippy::result_large_err`) for an error path taken only when
    /// Sōzu answers something other than metrics.
    InvalidResponse(Box<command::Response>),
}

async fn query_metrics(
    client: &Client,
    workers: bool,
) -> Result<AggregatedMetrics, QueryMetricsError> {
    let result = match client
        .send(RequestType::QueryMetrics(QueryMetricsOptions {
            workers,
            ..Default::default()
        }))
        .await
    {
        Ok(command::Response {
            content:
                Some(ResponseContent {
                    content_type: Some(ContentType::Metrics(aggregated_metrics)),
                }),
            ..
        }) => Ok(aggregated_metrics),
        Ok(response) => Err(QueryMetricsError::InvalidResponse(Box::new(response))),
        Err(err) => Err(QueryMetricsError::Client(err)),
    };

    let outcome = match &result {
        Ok(_) => "ok",
        Err(QueryMetricsError::InvalidResponse(_)) => "invalid",
        Err(QueryMetricsError::Client(_)) => "error",
    };
    SOZU_METRICS_QUERIES.with_label_values(&[outcome]).inc();

    result
}

fn include_worker_metrics(
    aggregated_metrics: &mut AggregatedMetrics,
    worker_metrics: AggregatedMetrics,
) {
    aggregated_metrics.workers = worker_metrics.workers;
}

// -----------------------------------------------------------------------------
// Not found

#[tracing::instrument(skip_all)]
pub async fn not_found(_req: Request<Body>) -> Response<Body> {
    let mut res = Response::default();

    *res.status_mut() = StatusCode::NOT_FOUND;
    res
}

// -----------------------------------------------------------------------------
// Healthz

#[tracing::instrument(skip_all)]
pub async fn healthz(req: Request<Body>) -> Response<Body> {
    let mut res = Response::default();

    *res.status_mut() = StatusCode::OK;
    let headers = res.headers_mut();
    if let Some(header) = req.headers().get(X_REQUEST_ID) {
        headers.insert(X_REQUEST_ID, header.to_owned());
    }

    if let Ok(now) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
        headers.insert(
            X_TIMESTAMP,
            HeaderValue::from_str(&now.as_secs().to_string())
                .expect("number to be iso8859-1 compliant"),
        );
    }

    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime::APPLICATION_JSON.as_ref())
            .expect("constant to be iso8859-1 compliant"),
    );

    let message = serde_json::json!({"message": "Everything is fine! 🚀"}).to_string();

    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&message.len().to_string())
            .expect("constant to be iso8859-1 compliant"),
    );

    *res.body_mut() = Body::from(message);
    res
}

// -----------------------------------------------------------------------------
// Scrape

/// What a query of Sōzu's metrics gave, as `/metrics` answers it. This is
/// what `server::scrape::ScrapeCache` keeps and shares between requests.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Scrape {
    /// The metrics of Sōzu, in the Prometheus text format.
    Metrics(Arc<str>),
    /// Sōzu answered, with something else than metrics.
    InvalidResponse { status: i32 },
    /// The query got no answer.
    Failed { error: Arc<str> },
}

/// Query Sōzu for its metrics, twice when the per-worker breakdown is asked
/// for, and render them.
///
/// Only [`telemetry`] calls this, through the cache of the server state, so
/// that at most one of these runs at a time.
async fn scrape_sozu(client: Client, per_worker_metrics: bool) -> Scrape {
    debug!("Querying Sōzu metrics");
    let aggregated_metrics = async {
        let mut aggregated_metrics = query_metrics(&client, false).await?;

        if per_worker_metrics {
            let worker_metrics = query_metrics(&client, true).await?;
            include_worker_metrics(&mut aggregated_metrics, worker_metrics);
        }

        Ok::<_, QueryMetricsError>(aggregated_metrics)
    }
    .await;

    match aggregated_metrics {
        Ok(aggregated_metrics) => Scrape::Metrics(
            convert_metrics_to_prometheus(aggregated_metrics, per_worker_metrics).into(),
        ),
        Err(QueryMetricsError::InvalidResponse(response)) => {
            error!(
                status = response.status,
                "Could not query Sōzu on its command socket, got an invalid response"
            );
            Scrape::InvalidResponse {
                status: response.status,
            }
        }
        Err(QueryMetricsError::Client(err)) => {
            error!(
                error = err.to_string(),
                "Could not query Sōzu on its command socket"
            );
            Scrape::Failed {
                error: err.to_string().into(),
            }
        }
    }
}

/// The answer to a request that could not be served: a JSON object with one
/// `error` member, under the status the connector has always used for it.
fn error_response(error: &str) -> Response<Body> {
    let mut res = Response::default();
    let message = serde_json::json!({ "error": error }).to_string();

    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime::APPLICATION_JSON.as_ref())
            .expect("constant to be iso8859-1 compliant"),
    );

    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&message.len().to_string())
            .expect("buffer size to be iso8859-1 compliant"),
    );

    *res.status_mut() = StatusCode::OK;
    *res.body_mut() = Body::from(message);
    res
}

/// The answer of `/metrics` for a scrape: the connector's own telemetry, read
/// now, then the metrics of Sōzu as the scrape holds them.
fn scrape_response(scrape: &Scrape) -> Response<Body> {
    let sozu_metrics = match scrape {
        Scrape::Metrics(sozu_metrics) => sozu_metrics,
        Scrape::InvalidResponse { status } => {
            return error_response(&format!(
                "Could not query Sōzu on its command socket, got response status {status}"
            ));
        }
        Scrape::Failed { error } => return error_response(error),
    };

    // -------------------------------------------------------------------------
    // Retrieve internals telemetry

    let mut buf = vec![];
    let encoder = TextEncoder::new();
    let metrics = prometheus::gather();

    if let Err(err) = encoder.encode(&metrics, &mut buf) {
        return error_response(&err.to_string());
    }

    // -------------------------------------------------------------------------
    // Answer to http request

    buf.extend_from_slice(sozu_metrics.as_bytes());

    let mut res = Response::default();
    let headers = res.headers_mut();

    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime::TEXT_PLAIN_UTF_8.as_ref())
            .expect("constant to be iso8859-1 compliant"),
    );

    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&buf.len().to_string())
            .expect("buffer size to be iso8859-1 compliant"),
    );

    *res.status_mut() = StatusCode::OK;
    *res.body_mut() = Body::from(buf);

    res
}

// -----------------------------------------------------------------------------
// Telemetry

#[tracing::instrument(skip_all)]
/// Retrieve Sōzu internals and connector telemetry
///
/// The metrics of Sōzu come through the scrape cache of the server state:
/// this request sends Sōzu a query only if none is in flight and the last
/// outcome is older than `metrics-cache-ttl-seconds`. See
/// `server::scrape::ScrapeCache` for why no request may query Sōzu directly.
pub async fn telemetry(State(state): State<server::State>, _req: Request<Body>) -> Response<Body> {
    let client = state.client.to_owned();
    let per_worker_metrics = state.config.per_worker_metrics;

    let scrape = state
        .scrapes
        .get_or_query(move || scrape_sozu(client, per_worker_metrics))
        .await;

    match scrape {
        Ok(scrape) => scrape_response(&scrape),
        Err(err) => {
            error!(
                error = err.to_string(),
                "The task querying Sōzu on its command socket did not complete"
            );
            error_response("Could not query Sōzu on its command socket, the query did not complete")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        os::unix::net::UnixListener,
        sync::atomic::{AtomicUsize, Ordering},
        thread,
        time::{Duration, Instant},
    };

    use sozu_client::channel::ConnectionProperties;
    use sozu_command_lib::{
        channel::Channel,
        proto::command::{FilteredMetrics, ResponseStatus, WorkerMetrics, filtered_metrics::Inner},
    };

    use super::*;
    use crate::svc::{
        config::{ConnectorConfiguration, Sozu},
        logging::{SentryContext, capture},
    };

    const BUFFER_SIZE: u64 = 16_384;
    const MAX_BUFFER_SIZE: u64 = 163_840;

    /// A stand-in for Sōzu on a unix socket of its own. It answers every
    /// request with empty metrics, `think` after it read it, and counts the
    /// requests it read whether or not their sender is still there.
    struct FakeSozu {
        _dir: tempfile::TempDir,
        socket: std::path::PathBuf,
        read: Arc<AtomicUsize>,
        answered: Arc<AtomicUsize>,
    }

    impl FakeSozu {
        fn start(think: Duration) -> Self {
            let dir = tempfile::tempdir().expect("a temporary directory");
            let socket = dir.path().join("sozu.sock");
            let listener = UnixListener::bind(&socket).expect("the socket to bind");
            let read = Arc::new(AtomicUsize::new(0));
            let answered = Arc::new(AtomicUsize::new(0));

            let (seen, done) = (Arc::clone(&read), Arc::clone(&answered));
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { return };
                    let (seen, done) = (Arc::clone(&seen), Arc::clone(&done));
                    thread::spawn(move || {
                        stream
                            .set_nonblocking(true)
                            .expect("the accepted socket to become non-blocking");
                        let mut channel: Channel<command::Response, command::Request> =
                            Channel::new(
                                mio::net::UnixStream::from_std(stream),
                                BUFFER_SIZE,
                                MAX_BUFFER_SIZE,
                            );
                        channel.blocking().expect("a blocking channel");

                        while channel.read_message().is_ok() {
                            seen.fetch_add(1, Ordering::SeqCst);
                            thread::sleep(think);
                            let metrics = command::Response {
                                status: ResponseStatus::Ok as i32,
                                content: Some(ResponseContent {
                                    content_type: Some(ContentType::Metrics(
                                        AggregatedMetrics::default(),
                                    )),
                                }),
                                ..Default::default()
                            };
                            // The sender may be gone: Sōzu answers all the same.
                            let _ = channel.write_message(&metrics);
                            done.fetch_add(1, Ordering::SeqCst);
                        }
                    });
                }
            });

            Self {
                _dir: dir,
                socket,
                read,
                answered,
            }
        }

        fn queries(&self) -> usize {
            self.read.load(Ordering::SeqCst)
        }

        /// Wait until every query read so far is answered and none has come
        /// for a while, so that a late one cannot be missed by the count.
        async fn quiesce(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut calm_since = Instant::now();
            let mut last = (usize::MAX, usize::MAX);
            while Instant::now() < deadline {
                let now = (self.queries(), self.answered.load(Ordering::SeqCst));
                if now != last {
                    (last, calm_since) = (now, Instant::now());
                }
                if now.0 == now.1 && now.0 > 0 && calm_since.elapsed() > Duration::from_millis(400)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the stand-in for Sōzu did not come to rest: {last:?}");
        }

        /// The state of a server whose Sōzu is this stand-in.
        async fn state(&self, metrics_cache_ttl_seconds: u64) -> server::State {
            let client = Client::try_new(ConnectionProperties {
                socket: self.socket.to_owned(),
                buffer_size: BUFFER_SIZE,
                max_buffer_size: MAX_BUFFER_SIZE,
            })
            .await
            .expect("a client of the stand-in");

            server::State::new(
                client,
                Arc::new(ConnectorConfiguration {
                    listening_address: "127.0.0.1:0".parse().expect("an address"),
                    metrics_cache_ttl_seconds,
                    per_worker_metrics: false,
                    sozu: Sozu {
                        configuration: "/nonexistent/sozu.toml".into(),
                    },
                    sentry: None,
                }),
            )
        }
    }

    /// Nor is the state of the server, which holds the DSN of Sentry.
    #[tokio::test]
    async fn a_request_is_not_written_in_the_spans() {
        capture::start();
        let sozu = FakeSozu::start(Duration::ZERO);
        let mut state = sozu.state(0).await;
        state.config = Arc::new(ConnectorConfiguration {
            sentry: Some(SentryContext::new(
                "http://secret-key@127.0.0.1:1/1",
                "test",
            )),
            ..state.config.as_ref().to_owned()
        });
        let request = || {
            Request::builder()
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .body(Body::empty())
                .expect("a request")
        };

        healthz(request()).await;
        not_found(request()).await;
        telemetry(State(state), request()).await;

        let logged = capture::logged();
        for span in ["healthz", "not_found", "telemetry"] {
            assert!(
                logged.contains(span),
                "the span of {span} is captured, got {logged}"
            );
        }
        assert!(!logged.contains("secret"), "got {logged}");
    }

    /// The finding this route was fixed for, at the level of the route: a
    /// burst of `/metrics` requests reaches Sōzu as one query.
    ///
    /// To SEE THIS RED: in `telemetry`, call `scrape_sozu(client,
    /// per_worker_metrics).await` directly instead of going through
    /// `state.scrapes`. Sōzu then reads 32 queries.
    #[tokio::test]
    async fn a_burst_of_metrics_requests_is_one_query_to_sozu() {
        let sozu = FakeSozu::start(Duration::from_millis(200));
        let state = sozu.state(5).await;

        let requests: Vec<_> = (0..32)
            .map(|_| tokio::spawn(telemetry(State(state.to_owned()), Request::default())))
            .collect();
        for request in requests {
            let res = request.await.expect("the request task");
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(content_type(&res), mime::TEXT_PLAIN_UTF_8.as_ref());
        }

        sozu.quiesce().await;
        assert_eq!(sozu.queries(), 1, "32 requests at once are one query");
    }

    /// The attack itself: clients that send `GET /metrics` and hang up, which
    /// drops the future of the request. Before the scrape cache each of them
    /// left Sōzu a query to answer and gave its pooled connection back, so
    /// the pool of ten bounded one wave of them and not the next; now the
    /// first request sends a query and every other one waits for it.
    ///
    /// To SEE THIS RED: the same change as above. Sōzu then reads ten queries
    /// per wave, twenty in all.
    #[tokio::test]
    async fn requests_whose_client_hung_up_are_one_query_to_sozu() {
        let sozu = FakeSozu::start(Duration::from_millis(400));
        let state = sozu.state(5).await;

        for _wave in 0..2 {
            let requests: Vec<_> = (0..16)
                .map(|_| tokio::spawn(telemetry(State(state.to_owned()), Request::default())))
                .collect();
            tokio::time::sleep(Duration::from_millis(20)).await;
            for request in &requests {
                request.abort();
            }
            for request in requests {
                let hung_up = request.await;
                assert!(
                    hung_up.is_err_and(|error| error.is_cancelled()),
                    "the client left before the answer"
                );
            }
        }

        sozu.quiesce().await;
        assert_eq!(sozu.queries(), 1, "32 requests that hung up are one query");

        // The query they left behind was answered, and serves the next one.
        let res = telemetry(State(state.to_owned()), Request::default()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(content_type(&res), mime::TEXT_PLAIN_UTF_8.as_ref());
        assert_eq!(sozu.queries(), 1, "a request within the time to live too");
    }

    /// Without a time to live nothing is kept, and Sōzu still never has two
    /// queries of this connector to answer at once.
    #[tokio::test]
    async fn without_a_time_to_live_sozu_still_answers_one_query_at_a_time() {
        let sozu = FakeSozu::start(Duration::from_millis(100));
        let state = sozu.state(0).await;

        let requests: Vec<_> = (0..16)
            .map(|_| tokio::spawn(telemetry(State(state.to_owned()), Request::default())))
            .collect();
        for request in requests {
            assert_eq!(request.await.expect("the request task").status(), 200);
        }
        sozu.quiesce().await;
        assert_eq!(sozu.queries(), 1, "the 15 that waited took its outcome");

        let res = telemetry(State(state.to_owned()), Request::default()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(sozu.queries(), 2, "a later request sends its own");
    }

    #[test]
    fn includes_workers_without_replacing_aggregated_metrics() {
        let mut proxying = BTreeMap::new();
        proxying.insert(
            "requests".to_owned(),
            FilteredMetrics {
                inner: Some(Inner::Count(2)),
            },
        );
        let mut aggregated_metrics = AggregatedMetrics {
            proxying,
            ..Default::default()
        };

        let mut workers = BTreeMap::new();
        workers.insert("0".to_owned(), WorkerMetrics::default());
        let worker_metrics = AggregatedMetrics {
            workers,
            ..Default::default()
        };

        include_worker_metrics(&mut aggregated_metrics, worker_metrics);

        assert!(aggregated_metrics.proxying.contains_key("requests"));
        assert!(aggregated_metrics.workers.contains_key("0"));
    }

    async fn body_of(res: Response<Body>) -> String {
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("an in-memory body");
        String::from_utf8(bytes.to_vec()).expect("an utf-8 body")
    }

    fn content_type(res: &Response<Body>) -> &str {
        res.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .expect("a content type")
    }

    /// A scrape that holds metrics is answered with the connector's own
    /// telemetry, read at the time of the answer, then the metrics of Sōzu
    /// exactly as the scrape holds them: what the route sent before the
    /// cache existed.
    #[tokio::test]
    async fn a_scrape_of_metrics_is_the_exposition_with_the_connector_telemetry_first() {
        // Make sure the connector has telemetry of its own to expose.
        SOZU_METRICS_QUERIES.with_label_values(&["ok"]).inc_by(0);
        let sozu = "# TYPE requests counter\nrequests{cluster_id=\"a\"} 3\n";

        let res = scrape_response(&Scrape::Metrics(sozu.into()));

        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(content_type(&res), mime::TEXT_PLAIN_UTF_8.as_ref());
        let declared = res.headers().get(header::CONTENT_LENGTH).cloned();
        let body = body_of(res).await;
        assert_eq!(
            declared.and_then(|value| value.to_str().ok()?.parse::<usize>().ok()),
            Some(body.len())
        );
        let own = body
            .strip_suffix(sozu)
            .expect("the metrics of Sōzu close the body");
        assert!(
            own.contains("# TYPE sozu_metrics_queries_count counter"),
            "the telemetry of the connector opens it: {own:?}"
        );
    }

    /// The two failures keep the answers they had: a JSON `error` under a
    /// 200, with the same messages.
    #[tokio::test]
    async fn a_failed_scrape_keeps_its_json_answer() {
        let invalid = scrape_response(&Scrape::InvalidResponse { status: 2 });
        assert_eq!(invalid.status(), StatusCode::OK);
        assert_eq!(content_type(&invalid), mime::APPLICATION_JSON.as_ref());
        assert_eq!(
            body_of(invalid).await,
            r#"{"error":"Could not query Sōzu on its command socket, got response status 2"}"#
        );

        let failed = scrape_response(&Scrape::Failed {
            error: "failed to get connection to socket, Timed out in bb8".into(),
        });
        assert_eq!(failed.status(), StatusCode::OK);
        assert_eq!(content_type(&failed), mime::APPLICATION_JSON.as_ref());
        assert_eq!(
            body_of(failed).await,
            r#"{"error":"failed to get connection to socket, Timed out in bb8"}"#
        );
    }
}
