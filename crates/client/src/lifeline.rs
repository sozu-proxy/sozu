//! # Lifeline module
//!
//! This module tells a client of Sōzu that Sōzu restarted

use std::{
    io::{ErrorKind, Read},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::Duration,
};

use tokio::time::timeout;

use crate::{DEFAULT_REQUEST_TIMEOUT, socket};

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to connect to Sōzu's command socket '{0}', {1}")]
    Connect(PathBuf, socket::Error),
    #[error("Sōzu's command socket '{0}' accepted no connection within {1:?}")]
    Unreachable(PathBuf, Duration),
}

// -----------------------------------------------------------------------------
// Lifeline

/// An idle connection to Sōzu's command socket, held to learn that Sōzu
/// restarted.
///
/// A Sōzu that starts without a saved state holds nothing of what it was sent
/// before, and no answer of the command socket tells one run of Sōzu from the
/// next. The end of a connection does: the kernel closes it with the process
/// that accepted it. The connections of [`Client`](crate::Client) cannot serve
/// here, because its pool replaces them on its own.
///
/// A hot upgrade keeps it open: the main process hands its connections over to
/// the one that takes its place, along with its state.
#[derive(Debug)]
pub struct Lifeline(UnixStream);

impl Lifeline {
    /// Connect to `path`, and wait for Sōzu to listen on it as long as a
    /// request of [`Client`](crate::Client) would.
    pub async fn open(path: &PathBuf) -> Result<Self, Error> {
        timeout(DEFAULT_REQUEST_TIMEOUT, socket::connect(path))
            .await
            .map_err(|_| Error::Unreachable(path.to_owned(), DEFAULT_REQUEST_TIMEOUT))?
            .map(|stream| Self(stream.into()))
            .map_err(|err| Error::Connect(path.to_owned(), err))
    }

    /// Whether the Sōzu that accepted this connection still runs.
    ///
    /// The stream is non-blocking and Sōzu sends nothing to a client that
    /// asked nothing: an open connection has nothing to read.
    pub fn is_open(&self) -> bool {
        match (&self.0).read(&mut [0; 64]) {
            Ok(read) => read > 0,
            Err(err) => matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    /// TO SEE THIS RED: in `Lifeline::is_open`, take the end of the connection
    /// for an open one.
    #[tokio::test]
    async fn a_lifeline_lasts_as_long_as_the_sozu_that_took_it() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("sozu.sock");
        let sozu = UnixListener::bind(&path).expect("to bind the command socket");
        let lifeline = Lifeline::open(&path).await.expect("a connection");
        let (accepted, _) = sozu.accept().expect("a client");
        assert!(lifeline.is_open());
        assert!(lifeline.is_open(), "to look at it changes nothing");

        drop(accepted);
        assert!(!lifeline.is_open());
    }
}
