//! The authorities that the system trusts, for the health checks that name none.
//!
//! [`load`] reads files and blocks, and a worker may lose its access to them once it
//! serves. So a worker takes its [`shared`] copy before its event loop starts, and
//! hands it to its `HealthChecker` (`crates/proto/src/health_check.rs`), which reads no
//! file. The main process takes one of its own, the first time a check that it is asked
//! to accept needs it. Neither looks at the files again: a root that is added or removed
//! counts from the next process on.

use std::{
    env,
    ffi::OsStr,
    sync::{Arc, LazyLock},
};

use rustls::{RootCertStore, pki_types::CertificateDer};

macro_rules! log_context {
    () => {
        "SYSTEM-ROOTS"
    };
}

/// The two variables that replace the store of the platform, as `rustls_native_certs`
/// and OpenSSL read them.
const CERT_FILE: &str = "SSL_CERT_FILE";
const CERT_DIR: &str = "SSL_CERT_DIR";

/// The roots of this process, loaded by the first call. Empty when the system has none
/// that can be used.
pub fn shared() -> Arc<RootCertStore> {
    static ROOTS: LazyLock<Arc<RootCertStore>> = LazyLock::new(|| Arc::new(load()));
    Arc::clone(&ROOTS)
}

/// Read the roots of the system. What cannot be read or used is counted in the log and
/// left out: one odd certificate does not cost the others.
pub fn load() -> RootCertStore {
    let source = source(
        env::var_os(CERT_FILE).as_deref(),
        env::var_os(CERT_DIR).as_deref(),
    );
    let found = rustls_native_certs::load_native_certs();
    // Of the errors only the number: their texts quote what the files hold.
    usable(found.certs, found.errors.len(), source)
}

/// Where the roots come from. Of a variable, its name only.
fn source(file: Option<&OsStr>, directories: Option<&OsStr>) -> &'static str {
    let has_directory = directories.is_some_and(|directories| {
        env::split_paths(directories).any(|directory| !directory.as_os_str().is_empty())
    });
    match (file.is_some(), has_directory) {
        (true, true) => "SSL_CERT_FILE and SSL_CERT_DIR",
        (true, false) => CERT_FILE,
        (false, true) => CERT_DIR,
        (false, false) => "the store of the platform",
    }
}

fn usable(
    certificates: Vec<CertificateDer<'static>>,
    errors: usize,
    source: &'static str,
) -> RootCertStore {
    let found = certificates.len();
    let mut roots = RootCertStore::empty();
    let (kept, ignored) = roots.add_parsable_certificates(certificates);
    debug_assert_eq!(kept, roots.len(), "every root that is kept is in the store");
    debug_assert_eq!(kept + ignored, found, "a certificate is kept or ignored");
    if errors + ignored > 0 {
        warn!(
            "{} {} system root certificates cannot be used, and {} files or entries cannot be read (from {})",
            log_context!(),
            ignored,
            errors,
            source
        );
    }
    info!(
        "{} {} system root certificates loaded from {}",
        log_context!(),
        kept,
        source
    );
    roots
}

#[cfg(test)]
mod tests {
    use rustls::pki_types::pem::PemObject;

    use super::*;

    /// A certificate that `rustls` cannot trust takes none of the others with it.
    ///
    /// TO SEE THIS RED: return `RootCertStore::empty()` from `usable` when something was
    /// ignored or could not be read.
    #[test]
    fn what_cannot_be_used_does_not_cost_the_other_roots() {
        let authority =
            CertificateDer::from_pem_slice(include_bytes!("../assets/mtls/ca-cert.pem"))
                .expect("a certificate");
        let garbage = CertificateDer::from(vec![0x30, 0x00]);
        let store = usable(vec![garbage.to_owned(), authority], 3, "a test");
        assert_eq!(store.len(), 1);
        assert!(usable(vec![garbage], 0, "a test").is_empty());
        assert!(usable(Vec::new(), 1, "a test").is_empty());
    }

    /// The log names the variables that `rustls_native_certs` follows: a file even when
    /// its name is empty, a directory only when it has a name.
    ///
    /// TO SEE THIS RED: ignore either argument of `source`.
    #[test]
    fn the_log_names_the_variables_that_replace_the_platform_store() {
        let source = |file: Option<&str>, directories: Option<&str>| {
            source(file.map(OsStr::new), directories.map(OsStr::new))
        };
        let platform = "the store of the platform";
        assert_eq!(source(None, None), platform);
        assert_eq!(source(None, Some("")), platform);
        assert_eq!(source(None, Some(":")), platform);
        assert_eq!(source(Some("/a.pem"), None), "SSL_CERT_FILE");
        assert_eq!(source(Some(""), Some("")), "SSL_CERT_FILE");
        assert_eq!(source(None, Some(":/a")), "SSL_CERT_DIR");
        let both = source(Some("/a.pem"), Some("/a:/b"));
        assert_eq!(both, "SSL_CERT_FILE and SSL_CERT_DIR");
    }
}
