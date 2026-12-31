//! # Http module
//!
//! This module serves the health checks and the metrics of the connector.
//!
//! Anyone who reaches the address can ask: an answer holds nothing of the request, of an
//! error nor of a certificate, and a request writes nothing to the log.

use axum::{
    Json, Router,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use prometheus::{TEXT_FORMAT, TextEncoder};
use tokio::net::TcpListener;
use tracing::{error, info};

use crate::svc::config::ConnectorConfiguration;

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to bind server, {0}")]
    Bind(std::io::Error),
    #[error("failed to serve content, {0}")]
    Serve(std::io::Error),
}

// -----------------------------------------------------------------------------
// Server

/// Listen on `listening-address`. Done before the first order: an address that is taken
/// stops the connector, and an order has records to remove.
pub async fn bind(config: &ConnectorConfiguration) -> Result<TcpListener, Error> {
    let listener = TcpListener::bind(config.listening_address)
        .await
        .map_err(Error::Bind)?;
    info!(
        addr = config.listening_address.to_string(),
        "Begin to listen on address"
    );
    Ok(listener)
}

pub async fn serve(listener: TcpListener) -> Result<(), Error> {
    let router = Router::new()
        .route("/healthz", get(healthz))
        .route("/livez", get(healthz))
        .route("/readyz", get(healthz))
        .route("/status", get(healthz))
        .route("/metrics", get(metrics))
        .fallback(StatusCode::NOT_FOUND);
    axum::serve(listener, router).await.map_err(Error::Serve)
}

async fn healthz() -> Response {
    Json(serde_json::json!({"message": "Everything is fine!"})).into_response()
}

async fn metrics() -> Response {
    match TextEncoder::new().encode_to_string(&prometheus::gather()) {
        Ok(text) => ([(header::CONTENT_TYPE, TEXT_FORMAT)], text).into_response(),
        Err(err) => {
            error!(error = err.to_string(), "Could not write the metrics");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

// -----------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    };

    use super::*;

    /// The answer to `GET path`, from a request with a header that holds a secret.
    async fn get(listener: TcpListener, path: &str) -> String {
        let address = listener.local_addr().expect("an address");
        let mut answer = String::new();
        let request = async {
            let mut stream = TcpStream::connect(address).await.expect("a connection");
            let head = format!(
                "GET {path} HTTP/1.1\r\nHost: secret\r\nAuthorization: secret\r\n\
                 X-Request-Id: secret\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(head.as_bytes()).await.expect("to ask");
            stream.read_to_string(&mut answer).await.expect("an answer");
        };
        tokio::select! {
            result = serve(listener) => panic!("the server stopped: {result:?}"),
            () = request => {}
        }
        answer
    }

    #[tokio::test]
    async fn the_health_and_the_metrics_are_served() {
        prometheus::register_int_gauge!("proxy_manager_acme_test", "A test")
            .expect("a metric")
            .set(3);

        for (path, status, body) in [
            ("/healthz", "200 OK", "Everything is fine!"),
            ("/livez", "200 OK", "Everything is fine!"),
            ("/readyz", "200 OK", "Everything is fine!"),
            ("/status", "200 OK", "Everything is fine!"),
            ("/metrics", "200 OK", "proxy_manager_acme_test 3"),
            ("/secret", "404 Not Found", ""),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
            let answer = get(listener, path).await;

            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status}")),
                "{path}: {answer}"
            );
            assert!(answer.contains(body), "{path}: {answer}");
            assert!(!answer.contains("secret"), "{path}: {answer}");
        }
    }
}
