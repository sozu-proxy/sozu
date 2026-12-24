//! # Socket module
//!
//! This module provides helpers to interact with Unix sockets

use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use mio::net::UnixStream;
use tokio::time::sleep;
use tracing::{debug, trace};

use crate::transport::{Transport, UnixTransport};

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to wait for the socket to be ready, {0}")]
    Wait(io::Error),
}

// -----------------------------------------------------------------------------
// helpers

#[expect(clippy::ptr_arg, reason = "the published signature")]
pub async fn connect(path: &PathBuf) -> Result<UnixStream, Error> {
    connect_over(&UnixTransport, path).await
}

#[tracing::instrument(name = "connect", skip(transport))]
pub(crate) async fn connect_over<T: Transport>(
    transport: &T,
    path: &Path,
) -> Result<T::Stream, Error> {
    loop {
        return match transport.connect(path) {
            Ok(stream) => {
                debug!(
                    path = path.display().to_string(),
                    "Successfully connected to socket"
                );
                Ok(stream)
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                trace!(
                    path = path.display().to_string(),
                    "Try to connect to socket"
                );
                sleep(Duration::from_millis(100)).await;
                continue;
            }
            Err(err) => Err(Error::Wait(err)),
        };
    }
}
