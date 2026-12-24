//! # Message module
//!
//! This module provides helpers to generate messages to send to Sōzu

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
};

use sozu_command_lib::{
    certificate::Fingerprint,
    proto::command::{
        AddCertificate, CertificateAndKey, RemoveCertificate, ReplaceCertificate,
        request::RequestType,
    },
};
use tracing::{Level, trace, warn};

use crate::svc::certificates::{self, Metadata};

// -------------------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to retrieve pki at '{0}'")]
    NoPKIAt(PathBuf),
    #[error("failed to retrieve metadata for '{0}'")]
    NoMetadataFor(PathBuf),
}

// -------------------------------------------------------------------------------------
// Helpers

/// Create the message that removes a certificate from the given listener
#[tracing::instrument(skip_all)]
pub fn remove(https_listener: SocketAddr, fingerprint: &Fingerprint) -> RequestType {
    trace!(
        address = https_listener.to_string(),
        fingerprint = fingerprint.to_string(),
        "Create a message to delete certificate from proxy for the given listener"
    );

    RequestType::RemoveCertificate(RemoveCertificate {
        address: https_listener.into(),
        fingerprint: fingerprint.to_string(),
    })
}

/// The certificate of the directory `path`. Its TLS versions are sent with it
/// and do nothing. The warning is given here because the directory is read
/// again at each interval, and its certificate is sent only when it changed.
fn certificate_to_send(
    pki: &HashMap<PathBuf, CertificateAndKey>,
    path: &Path,
) -> Result<CertificateAndKey, Error> {
    let certificate = pki
        .get(path)
        .ok_or_else(|| Error::NoPKIAt(path.to_owned()))?;
    if !certificate.versions.is_empty() {
        warn!(
            path = path.join("options.json").display().to_string(),
            "The TLS versions of a certificate have no effect, those of the HTTPS listener apply"
        );
    }
    Ok(certificate.to_owned())
}

#[tracing::instrument(skip_all)]
pub fn create(
    https_listener: SocketAddr,
    current: &HashMap<PathBuf, Metadata>,
    new: &HashMap<PathBuf, Metadata>,
    pki: &HashMap<PathBuf, CertificateAndKey>,
) -> Result<Vec<(PathBuf, RequestType)>, Error> {
    let diff = certificates::diff::create(current, new);

    // The proxy knows a certificate by its fingerprint alone, while several
    // directories may hold the same one, or one directory after another when it
    // is renamed.
    let wanted: HashSet<_> = new.values().map(|metadata| &metadata.fingerprint).collect();

    // ---------------------------------------------------------------------------------
    // Create messages to add new certificates
    let mut acc = vec![];
    for added in diff.added.into_iter() {
        let metadata = new
            .get(&added)
            .ok_or_else(|| Error::NoMetadataFor(added.to_owned()))?;

        let names = metadata.names.iter().cloned().collect::<Vec<_>>();
        trace!(
            address = https_listener.to_string(),
            names = names.join(", "),
            fingerprint = metadata.fingerprint.to_string(),
            "Create a message to add certificate to proxy for the given listener"
        );

        let request_type = RequestType::AddCertificate(AddCertificate {
            address: https_listener.into(),
            certificate: certificate_to_send(pki, &added)?,
            expired_at: None,
        });

        acc.push((added, request_type))
    }

    // ---------------------------------------------------------------------------------
    // Create messages to replace modified certificates
    for modified in diff.modified {
        let metadata = current
            .get(&modified)
            .ok_or_else(|| Error::NoMetadataFor(modified.to_owned()))?;

        let new_metadata = new
            .get(&modified)
            .ok_or_else(|| Error::NoMetadataFor(modified.to_owned()))?;

        let certificate = certificate_to_send(pki, &modified)?;

        if tracing::enabled!(Level::TRACE) {
            trace!(
                address = https_listener.to_string(),
                names = new_metadata
                    .names
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
                new_fingerprint = new_metadata.fingerprint.to_string(),
                old_fingerprint = metadata.fingerprint.to_string(),
                "Create a message to replace certificate of proxy for the given listener"
            );
        }

        // To replace a certificate removes the old one, which another directory
        // may still hold.
        let request_type = if metadata.fingerprint != new_metadata.fingerprint
            && wanted.contains(&metadata.fingerprint)
        {
            RequestType::AddCertificate(AddCertificate {
                address: https_listener.into(),
                certificate,
                expired_at: None,
            })
        } else {
            RequestType::ReplaceCertificate(ReplaceCertificate {
                address: https_listener.into(),
                new_certificate: certificate,
                old_fingerprint: metadata.fingerprint.to_string(),
                new_expired_at: None,
            })
        };

        acc.push((modified, request_type))
    }

    // ---------------------------------------------------------------------------------
    // Create messages to delete old certificates, last because the proxy refuses to replace
    // a certificate on a listener that holds none
    for deleted in diff.deleted.into_iter() {
        let metadata = current
            .get(&deleted)
            .ok_or_else(|| Error::NoMetadataFor(deleted.to_owned()))?;

        // It stays among the current certificates, so that it is removed from
        // the proxy when the last directory that holds it goes.
        if wanted.contains(&metadata.fingerprint) {
            continue;
        }

        let request_type = remove(https_listener, &metadata.fingerprint);
        acc.push((deleted, request_type))
    }

    Ok(acc)
}
