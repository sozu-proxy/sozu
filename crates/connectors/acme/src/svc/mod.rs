//! # Service module
//!
//! This module exports all services that the connector needs

pub mod acme;
pub mod certificate;
pub mod config;
pub mod http;
pub mod issuer;
pub mod loader;
pub mod logging;
pub mod provider;
pub mod schedule;
pub mod store;

use std::{error::Error, iter};

/// An error and its causes on one line. The `Display` of an HTTP error does not say
/// more than `client error (Connect)`: why is in its sources.
fn with_causes(error: &(dyn Error + 'static)) -> String {
    let mut line = error.to_string();
    for cause in iter::successors(error.source(), |&cause| cause.source()) {
        let cause = cause.to_string();
        // Several types write their source in their own `Display`.
        if !line.contains(&cause) {
            line.push_str(": ");
            line.push_str(&cause);
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    #[derive(thiserror::Error, Debug)]
    #[error("client error (Connect)")]
    struct Outer(#[source] io::Error);

    #[derive(thiserror::Error, Debug)]
    #[error("failed to read, {0}")]
    struct Quoting(#[source] io::Error);

    #[test]
    fn a_cause_is_written_once() {
        let refused = || io::Error::other("connection refused");

        assert_eq!(
            with_causes(&Outer(refused())),
            "client error (Connect): connection refused"
        );
        assert_eq!(
            with_causes(&Quoting(refused())),
            "failed to read, connection refused"
        );
    }
}
