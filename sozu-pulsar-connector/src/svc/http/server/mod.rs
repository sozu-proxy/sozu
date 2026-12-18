//! # Server module
//!
//! This module provide a server implementation with a lite router

use std::sync::Arc;

use axum::{
    Router,
    middleware::{self},
    routing::{any, get},
};
use tokio::net::TcpListener;
use tracing::info;

use crate::svc::config::ConnectorConfiguration;

pub mod handler;
pub mod layer;

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to bind server, {0}")]
    Bind(std::io::Error),
    #[error("failed to serve content, {0}")]
    Serve(std::io::Error),
    #[error("failed to create client, {0}")]
    CreateClient(sozu_client::Error),
    /// Boxed: `sozu_client::config::Error` is large enough that carrying it
    /// inline makes every `Result<_, Error>` in this module oversized
    /// (`clippy::result_large_err`), and this error is the rare path.
    #[error("failed to canonicalize path to command socket, {0}")]
    CanonicalizeSocket(Box<sozu_client::config::Error>),
}

// -----------------------------------------------------------------------------
// helpers

#[tracing::instrument(skip_all)]
pub async fn serve(config: Arc<ConnectorConfiguration>) -> Result<(), Error> {
    // -------------------------------------------------------------------------
    // Create router
    let router = Router::new()
        .route("/healthz", get(handler::healthz))
        .route("/livez", get(handler::healthz))
        .route("/readyz", get(handler::healthz))
        .route("/status", get(handler::healthz))
        .route("/metrics", get(handler::telemetry))
        .fallback(any(handler::not_found))
        .layer(middleware::from_fn(layer::access));

    // -------------------------------------------------------------------------
    // Serve router
    info!(
        addr = config.listening_address.to_string(),
        "Begin to listen on address"
    );

    let listener = TcpListener::bind(&config.listening_address)
        .await
        .map_err(Error::Bind)?;

    axum::serve(listener, router.into_make_service())
        .await
        .map_err(Error::Serve)?;

    Ok(())
}
