//! # Provider module
//!
//! This module answers the DNS-01 challenge of an ACME server (RFC 8555 section 8.4):
//! a TXT record under `_acme-challenge` shows that the account controls the domain

use async_trait::async_trait;

pub mod rfc2136;

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("{0}")]
    Rfc2136(#[from] rfc2136::Error),
}

impl Error {
    /// Whether the DNS service answered that it changed nothing. After another error of
    /// [`Provider::present`], the record can be there.
    pub fn is_refusal(&self) -> bool {
        match self {
            Self::Rfc2136(error) => matches!(error, rfc2136::Error::Refused(..)),
        }
    }
}

// -----------------------------------------------------------------------------
// TxtRecord

/// A TXT record of a challenge.
///
/// Two of them can have the same name and differ by their value: `example.com` and
/// `*.example.com` in one order both ask for `_acme-challenge.example.com`.
#[derive(PartialEq, Eq, Clone, Debug)]
pub struct TxtRecord {
    /// Whole name of the record, without a final dot
    pub name: String,
    pub value: String,
}

impl TxtRecord {
    /// The record that answers a challenge for `domain`, which is the one of the
    /// authorization: it has no `*.`.
    pub fn new(domain: &str, value: String) -> Self {
        debug_assert!(!domain.starts_with("*."), "a wildcard is not in the name");
        debug_assert!(!value.is_empty(), "a challenge has an answer");
        Self {
            name: format!("_acme-challenge.{domain}"),
            value,
        }
    }
}

// -----------------------------------------------------------------------------
// Provider

/// What can change the DNS zone of a domain.
///
/// To support another DNS service, implement it, give it a section under `[dns]` in
/// [`crate::svc::config::Dns`], and choose it in [`crate::serve`].
#[async_trait]
pub trait Provider: Send + Sync {
    /// Add this record, beside those that already have its name.
    async fn present(&self, record: &TxtRecord) -> Result<(), Error>;

    /// Remove this record and no other. Removing a record that is not there is not an
    /// error: the answer to [`Self::present`] may have been lost.
    async fn remove(&self, record: &TxtRecord) -> Result<(), Error>;
}
