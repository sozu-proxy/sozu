//! # Certificates module
//!
//! This module provides helpers around the management of certificates

use std::{
    collections::{HashMap, HashSet},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use sozu_command_lib::{
    certificate::{
        CertificateError, Fingerprint, IgnoredBlocks, calculate_fingerprint,
        get_cn_and_san_attributes, parse_pem, parse_x509, split_certificate_chain_and_tell,
    },
    proto::command::CertificateAndKey,
};
use tokio::{
    fs,
    task::{JoinError, spawn_blocking as blocking},
};
use tracing::{debug, error, warn};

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
    #[error("there is no certificate in '{0}'")]
    NoCertificate(PathBuf),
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
    /// In the order of the file, which is the one Sōzu sends the chain in
    pub chain_fingerprints: Vec<Fingerprint>,
    /// The TLS versions of `options.json`
    pub versions: Vec<i32>,
}

impl Metadata {
    #[tracing::instrument]
    pub fn new(
        path: PathBuf,
        fingerprint: Fingerprint,
        names: HashSet<String>,
        chain_fingerprints: Vec<Fingerprint>,
        versions: Vec<i32>,
    ) -> Self {
        Self {
            path,
            names,
            fingerprint,
            chain_fingerprints,
            versions,
        }
    }
}

// -------------------------------------------------------------------------------------
// Pki

/// What the directories of the pki hold.
#[derive(Default, Debug)]
pub struct Pki {
    /// The certificates that can be sent to Sōzu
    pub certificates: HashMap<PathBuf, CertificateAndKey>,
    /// What tells a certificate of `certificates` from the one that was there
    /// before, under the same paths
    pub metadata: HashMap<PathBuf, Metadata>,
    /// The directories that hold a certificate or a key which cannot be used,
    /// for now at least: a renewal may be writing it
    pub unusable: HashMap<PathBuf, Error>,
}

// -------------------------------------------------------------------------------------
// Helpers

/// Read every directory of the pki at `path`.
///
/// `accepted` are the certificates that Sōzu has, whose TLS versions stay when
/// `options.json` cannot be parsed.
#[tracing::instrument(skip(accepted))]
pub async fn find(path: &Path, accepted: &HashMap<PathBuf, Metadata>) -> Result<Pki, Error> {
    let mut scanner = fs::read_dir(path)
        .await
        .map_err(|err| Error::ReadDir(path.to_owned(), err))?;

    let mut pki = Pki::default();
    while let Some(entry) = scanner.next_entry().await.map_err(Error::ReadEntry)? {
        let path = entry.path();

        match fs::metadata(&path).await {
            Ok(entry) if entry.is_dir() => {}
            // Not there: removed since the directory was listed, or a link to
            // nothing.
            Err(err) if err.kind() != ErrorKind::NotFound => {
                pki.unusable.insert(path.to_owned(), Error::Read(path, err));
                continue;
            }
            _ => {
                warn!(
                    path = path.display().to_string(),
                    "Found a path in certificate directory which is not a directory"
                );
                continue;
            }
        }

        debug!(
            path = path.display().to_string(),
            "Found certificate directory"
        );

        match load(&path, accepted.get(&path)).await {
            Ok(Some((certificate_and_key, metadata))) => {
                pki.certificates
                    .insert(path.to_owned(), certificate_and_key);
                pki.metadata.insert(path, metadata);
            }
            Ok(None) => {
                warn!(
                    path = path.display().to_string(),
                    "Found a directory that holds neither a certificate nor a key"
                );
            }
            Err(err) => {
                pki.unusable.insert(path, err);
            }
        }
    }

    debug_assert!(
        pki.certificates
            .keys()
            .all(|path| pki.metadata.contains_key(path) && !pki.unusable.contains_key(path)),
        "a directory is either loaded, with its metadata, or unusable"
    );

    Ok(pki)
}

/// Read the certificate of one directory, and what tells it from another.
async fn load(
    path: &Path,
    accepted: Option<&Metadata>,
) -> Result<Option<(CertificateAndKey, Metadata)>, Error> {
    let Some((certificate_and_key, ignored)) = read(path, accepted).await? else {
        return Ok(None);
    };
    let metadata = metadata(path.to_owned(), &certificate_and_key)?;
    // Once, and not at each interval.
    if !ignored.is_empty() && accepted != Some(&metadata) {
        warn!(
            path = path.display().to_string(),
            "Certificate file: {ignored}"
        );
    }

    Ok(Some((certificate_and_key, metadata)))
}

/// Read the certificate, the key and the options of one directory. `None` when
/// it holds neither the first nor the second. With it, what its file held that is not a
/// certificate.
#[tracing::instrument(skip(accepted))]
pub async fn read(
    path: &Path,
    accepted: Option<&Metadata>,
) -> Result<Option<(CertificateAndKey, IgnoredBlocks)>, Error> {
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
    let (certificates, ignored) = match fs::read_to_string(&certificates_path).await {
        Ok(certificates) => split_certificate_chain_and_tell(certificates),
        Err(_) if is_absent(&certificates_path).await && is_absent(&key_path).await => {
            return Ok(None);
        }
        Err(err) => return Err(Error::Read(certificates_path, err)),
    };

    let (certificate, certificate_chain) = match certificates.split_first() {
        Some((certificate, chain)) => (certificate.to_owned(), chain.to_vec()),
        None => return Err(Error::NoCertificate(certificates_path)),
    };

    let key = fs::read_to_string(&key_path)
        .await
        .map_err(|err| Error::Read(key_path, err))?;

    let versions = match fs::read_to_string(&tls_path).await {
        Ok(options) => match blocking(move || serde_json::from_str(&options)).await? {
            Ok(versions) => versions,
            Err(err) => {
                error!(
                    error = err.to_string(),
                    path = tls_path.display().to_string(),
                    "Could not deserialize TLS versions, keep the previous ones if any"
                );

                accepted.map_or_else(Vec::new, |metadata| metadata.versions.to_owned())
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => vec![],
        Err(err) => return Err(Error::Read(tls_path, err)),
    };

    // ---------------------------------------------------------------------------------
    // Parse certificate to retrieve SAN and CN attributes from pem
    let pem = parse_pem(certificate.as_bytes()).map_err(Error::ParsePem)?;
    let x509 = parse_x509(&pem.contents).map_err(Error::ParseX509)?;
    let names = get_cn_and_san_attributes(&x509);

    let certificate_and_key = CertificateAndKey {
        certificate,
        certificate_chain,
        key,
        versions,
        names: names.into_iter().collect(),
    };
    Ok(Some((certificate_and_key, ignored)))
}

/// Whether nothing has this name: neither a file that cannot be read, nor a link
/// to nothing.
async fn is_absent(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .await
        .is_err_and(|err| err.kind() == ErrorKind::NotFound)
}

#[tracing::instrument(skip(certificate_and_key))]
pub fn metadata(path: PathBuf, certificate_and_key: &CertificateAndKey) -> Result<Metadata, Error> {
    let names = certificate_and_key.names.iter().cloned().collect();

    // ---------------------------------------------------------------------------------
    // Compute fingerprints
    let fingerprint = calculate_fingerprint(certificate_and_key.certificate.as_bytes())
        .map(Fingerprint)
        .map_err(|err| Error::Fingerprint(err.into()))?;

    let mut chain_fingerprints = Vec::new();
    for certificate in &certificate_and_key.certificate_chain {
        chain_fingerprints.push(
            calculate_fingerprint(certificate.as_bytes())
                .map(Fingerprint)
                .map_err(|err| Error::Fingerprint(err.into()))?,
        );
    }

    Ok(Metadata::new(
        path,
        fingerprint,
        names,
        chain_fingerprints,
        certificate_and_key.versions.to_owned(),
    ))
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
        let certificate = include_str!("../../../../../lib/assets/local-certificate.pem");
        let (first, second, sent) = two_lookups(certificate, options).await;
        let versions = sent.into_iter().flat_map(|sent| sent.versions).collect();
        (first, second, versions)
    }

    /// [`log_of_two_lookups`] of this `certificate`, with what the connector sends.
    async fn two_lookups(
        certificate: &str,
        options: Option<&str>,
    ) -> (String, String, Vec<CertificateAndKey>) {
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
        let mut sent = Vec::new();
        let mut logs = Vec::new();
        for _ in 0..2 {
            let pki = find(directory.path(), &known)
                .await
                .expect("the pki is read");
            for (_, request) in message::create(listener, &known, &pki.metadata, &pki.certificates)
                .expect("the requests")
            {
                let RequestType::AddCertificate(add) = request else {
                    panic!("the certificate is new, got {request:?}");
                };
                sent.push(add.certificate);
            }
            known = pki.metadata;
            let logged = std::mem::take(&mut *lines.0.lock().expect("the captured lines"));
            logs.push(String::from_utf8(logged).expect("text"));
        }
        let [first, second] = logs.try_into().expect("two lookups");
        (first, second, sent)
    }

    /// The file of the certificate may also hold its private key, as the ones of several
    /// tools do. The connector sends the certificates and leaves the key out, wherever it
    /// is, and says so once.
    ///
    /// TO SEE THIS RED: remove the call to `without_other_blocks` in
    /// `split_certificate_chain_and_tell` (`crates/command/src/certificate.rs`).
    #[tokio::test]
    async fn a_private_key_in_the_certificate_file_is_not_sent() {
        let leaf = include_str!("../../../../../lib/assets/local-certificate.pem");
        let intermediate = include_str!("../../../../../lib/assets/certificate.pem");
        let key = include_str!("../../../../../lib/assets/local-key.pem");
        for file in [
            format!("{leaf}{key}{intermediate}"),
            format!("{key}{leaf}{intermediate}"),
            format!("{leaf}{intermediate}{key}"),
        ] {
            let (first, second, sent) = two_lookups(&file, None).await;
            let [sent] = sent.as_slice() else {
                panic!("one certificate is sent, got {}", sent.len());
            };
            // The text that comes before the certificate in the fixture goes too.
            let start = leaf.find("-----BEGIN").expect("a certificate");
            assert_eq!(sent.certificate.trim(), leaf[start..].trim());
            let chain: Vec<_> = sent.certificate_chain.iter().map(|c| c.trim()).collect();
            assert_eq!(chain, [intermediate.trim()]);
            assert!(first.contains("ignored 1 private key(s)"), "{first}");
            assert!(
                first.contains("WARN") && !first.contains("BEGIN"),
                "{first}"
            );
            assert!(!second.contains("ignored"), "{second}");
        }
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
