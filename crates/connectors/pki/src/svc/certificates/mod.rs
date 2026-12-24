//! # Certificates module
//!
//! This module provides helpers around the management of certificates

use std::{
    collections::{HashMap, HashSet},
    io,
    path::PathBuf,
};

use sozu_command_lib::{
    certificate::{
        CertificateError, Fingerprint, calculate_fingerprint, get_cn_and_san_attributes, parse_pem,
        parse_x509, split_certificate_chain,
    },
    proto::command::CertificateAndKey,
};
use tokio::{
    fs,
    task::{JoinError, spawn_blocking as blocking},
};
use tracing::{debug, warn};

pub mod diff;
pub mod message;
pub mod watcher;

// -------------------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to read directory '{0}', {1}")]
    ReadDir(PathBuf, io::Error),
    #[error("failed to read entry, '{0}'")]
    ReadEntry(io::Error),
    #[error("failed to retrieve directory name of path '{0}'")]
    DirectoryName(PathBuf),
    #[error("failed to read path '{0}', {1}")]
    Read(PathBuf, io::Error),
    #[error("failed to parse pem, '{0}'")]
    ParsePem(CertificateError),
    #[error("failed to parse x509 from pem, '{0}'")]
    ParseX509(CertificateError),
    #[error("failed to compute fingerprint, {0}")]
    Fingerprint(Box<dyn std::error::Error + Send + Sync>),
    #[error("failed to join on task, {0}")]
    Join(JoinError),
}

impl From<JoinError> for Error {
    fn from(err: JoinError) -> Self {
        Self::Join(err)
    }
}

// -------------------------------------------------------------------------------------
// Metadata

#[derive(PartialEq, Eq, Debug, Clone)]
pub struct Metadata {
    pub fingerprint: Fingerprint,
    pub names: HashSet<String>,
    pub path: PathBuf,
    pub chain_fingerprints: HashSet<Fingerprint>,
}

impl Metadata {
    #[tracing::instrument]
    pub fn new(
        path: PathBuf,
        fingerprint: Fingerprint,
        names: HashSet<String>,
        chain_fingerprints: HashSet<Fingerprint>,
    ) -> Self {
        Self {
            path,
            names,
            fingerprint,
            chain_fingerprints,
        }
    }
}

// -------------------------------------------------------------------------------------
// Helpers

#[tracing::instrument]
pub async fn find(path: &PathBuf) -> Result<HashMap<PathBuf, CertificateAndKey>, Error> {
    let mut scanner = fs::read_dir(path)
        .await
        .map_err(|err| Error::ReadDir(path.to_owned(), err))?;

    let mut acc = HashMap::new();
    while let Some(entry) = scanner.next_entry().await.map_err(Error::ReadEntry)? {
        let path = entry.path();

        if path.is_dir() {
            debug!(
                path = path.display().to_string(),
                "Found certificate directory"
            );

            // Read certificates and key from path
            let certificate_and_key = match read(path.to_owned()).await {
                Ok(Some(certificate_and_key)) => certificate_and_key,
                Ok(None) => {
                    warn!(
                        path = path.display().to_string(),
                        "Could not read certificates and key"
                    );

                    continue;
                }
                Err(err) => {
                    warn!(
                        error = err.to_string(),
                        path = path.display().to_string(),
                        "Could not read certificates and key"
                    );

                    continue;
                }
            };

            // Compute there metadata
            acc.insert(path, certificate_and_key);
        } else {
            warn!(
                path = path.display().to_string(),
                "Found a path in certificate directory which is not a directory"
            );
        }
    }

    Ok(acc)
}

#[tracing::instrument]
pub async fn read(path: PathBuf) -> Result<Option<CertificateAndKey>, Error> {
    // ---------------------------------------------------------------------------------
    // Retrieve name of the current directory
    let name = path
        .file_name()
        .ok_or_else(|| Error::DirectoryName(path.to_owned()))?
        .to_string_lossy();

    // ---------------------------------------------------------------------------------
    // Compute path to certificate and key
    let certificates_path = path.join(format!("{name}.crt"));
    let key_path = path.join(format!("{name}.key"));
    let tls_path = path.join("options.json");

    // ---------------------------------------------------------------------------------
    // Load certificates, key and optional options
    let certificates = split_certificate_chain(
        fs::read_to_string(&certificates_path)
            .await
            .map_err(|err| Error::Read(certificates_path, err))?,
    );

    // Skip if there is no certificate
    let (certificate, certificate_chain) = match certificates.len() {
        0 => {
            warn!(
                error = "there is no certificate",
                path = path.display().to_string(),
                "Could not parse certificates"
            );

            return Ok(None);
        }
        1 => (certificates[0].to_string(), vec![]),
        _ => (certificates[0].to_string(), certificates[1..].to_vec()),
    };

    let key = fs::read_to_string(&key_path)
        .await
        .map_err(|err| Error::Read(key_path, err))?;

    // Check if the path exists, see [std::path::Path::exists] method
    let mut versions = vec![];
    if fs::metadata(&tls_path).await.is_ok() {
        let options = fs::read_to_string(&tls_path)
            .await
            .map_err(|err| Error::Read(tls_path.to_owned(), err))?;

        match blocking(move || serde_json::from_str(&options)).await? {
            Ok(options) => {
                versions = options;
            }
            Err(err) => {
                warn!(
                    error = err.to_string(),
                    path = tls_path.display().to_string(),
                    "Could not deserialize TLS versions, skip it.."
                );
            }
        }
    }

    // ---------------------------------------------------------------------------------
    // Parse certificate to retrieve SAN and CN attributes from pem
    let pem = parse_pem(certificate.as_bytes()).map_err(Error::ParsePem)?;
    let x509 = parse_x509(&pem.contents).map_err(Error::ParseX509)?;
    let names = get_cn_and_san_attributes(&x509);

    Ok(Some(CertificateAndKey {
        certificate,
        certificate_chain,
        key,
        versions,
        names: names.into_iter().collect(),
    }))
}

#[tracing::instrument(skip(certificate_and_key))]
pub async fn metadata(
    path: PathBuf,
    certificate_and_key: &CertificateAndKey,
) -> Result<Metadata, Error> {
    let names = certificate_and_key.names.iter().cloned().collect();

    // ---------------------------------------------------------------------------------
    // Compute fingerprints
    let fingerprint = calculate_fingerprint(certificate_and_key.certificate.as_bytes())
        .map(Fingerprint)
        .map_err(|err| Error::Fingerprint(err.into()))?;

    let mut chain_fingerprints = HashSet::new();
    for certificate in &certificate_and_key.certificate_chain {
        chain_fingerprints.insert(
            calculate_fingerprint(certificate.as_bytes())
                .map(Fingerprint)
                .map_err(|err| Error::Fingerprint(err.into()))?,
        );
    }

    Ok(Metadata::new(path, fingerprint, names, chain_fingerprints))
}

// -------------------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::{Arc, Mutex},
    };

    use sozu_command_lib::proto::command::request::RequestType;

    use super::*;

    /// What the connector logs when it finds a certificate whose `options.json`,
    /// if any, holds `options`, what it logs at the next interval, when nothing
    /// changed, and the versions of the certificate it sends.
    async fn log_of_two_lookups(options: Option<&str>) -> (String, String, Vec<i32>) {
        #[derive(Clone, Default)]
        struct Lines(Arc<Mutex<Vec<u8>>>);
        impl io::Write for Lines {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0
                    .lock()
                    .expect("the captured lines")
                    .extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let directory = tempfile::tempdir().expect("a directory");
        let app = directory.path().join("app");
        fs::create_dir(&app).expect("the directory of the certificate");
        let certificate = include_str!("../../../../../lib/assets/local-certificate.pem");
        let key = include_str!("../../../../../lib/assets/local-key.pem");
        fs::write(app.join("app.crt"), certificate).expect("the certificate");
        fs::write(app.join("app.key"), key).expect("the key");
        if let Some(options) = options {
            fs::write(app.join("options.json"), options).expect("the options");
        }

        let lines = Lines::default();
        let writer = lines.to_owned();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.to_owned())
            .finish();
        let _logged = tracing::subscriber::set_default(subscriber);
        let listener = "127.0.0.1:8443".parse().expect("an address");
        let mut known = HashMap::new();
        let mut versions = Vec::new();
        let mut logs = Vec::new();
        for _ in 0..2 {
            let pki = find(&directory.path().to_owned())
                .await
                .expect("the pki is read");
            let on_disk = metadata(app.to_owned(), &pki[&app])
                .await
                .expect("the metadata of the certificate");
            let on_disk = HashMap::from([(app.to_owned(), on_disk)]);
            for (_, request) in
                message::create(listener, &known, &on_disk, &pki).expect("the requests")
            {
                let RequestType::AddCertificate(add) = request else {
                    panic!("the certificate is new, got {request:?}");
                };
                versions.extend(add.certificate.versions);
            }
            known = on_disk;
            let logged = std::mem::take(&mut *lines.0.lock().expect("the captured lines"));
            logs.push(String::from_utf8(logged).expect("text"));
        }
        let [first, second] = logs.try_into().expect("two lookups");
        (first, second, versions)
    }

    /// The versions of `options.json` go to Sōzu, which does not apply them:
    /// the connector says so when it sends the certificate. It reads the file
    /// again at each interval, and does not repeat itself.
    ///
    /// TO SEE THIS RED: remove the `warn!` of `certificate_to_send`, or give it in
    /// `read`. Measured: no line at all, and one more line in the second lookup.
    #[tokio::test]
    async fn the_versions_of_the_options_file_are_said_to_have_no_effect() {
        let (lines, next_lines, versions) = log_of_two_lookups(Some("[5]")).await;
        assert_eq!(versions, [5]);
        let told: Vec<_> = lines
            .lines()
            .filter(|line| line.contains("have no effect"))
            .collect();
        assert_eq!(told.len(), 1, "{lines}");
        assert!(
            told[0].contains("WARN") && told[0].contains("app/options.json"),
            "the line names the file: {lines}"
        );
        assert!(!next_lines.contains("have no effect"), "{next_lines}");

        for options in [None, Some("[]")] {
            let (lines, _, versions) = log_of_two_lookups(options).await;
            assert!(versions.is_empty());
            assert!(!lines.contains("have no effect"), "{options:?}: {lines}");
        }
    }
}
