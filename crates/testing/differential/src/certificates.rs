//! The certificates that a worker shows, and how a client tells one from another.

use rustls::pki_types::{CertificateDer, pem::PemObject};
use sozu_command_lib::proto::command::CertificateAndKey;
use sozu_sim::tls::{self, TlsServer};

use crate::orders::PROBED_NAME;

/// One that the worker is given.
#[derive(Clone, Copy, Debug)]
pub struct Certificate {
    /// A host that it covers.
    pub name: &'static str,
    certificate: &'static str,
    key: &'static str,
}

/// The one of every host that a scenario asks for.
pub const SERVED: Certificate = Certificate {
    name: "served",
    certificate: include_str!("../assets/served.pem"),
    key: include_str!("../assets/served-key.pem"),
};

/// The one of [`tls::HOST`] alone, which no frontend has.
pub const OTHER: Certificate = Certificate {
    name: tls::HOST,
    certificate: tls::CERTIFICATE,
    key: tls::KEY,
};

/// The one that a backend shows to a probe, whose signatures all have one length.
pub(crate) const PROBED: Certificate = Certificate {
    name: PROBED_NAME,
    certificate: include_str!("../../e2e/assets/health_tls/app.pem"),
    key: include_str!("../../e2e/assets/health_tls/key.pem"),
};

/// One that somebody else signed, for the same name.
pub(crate) const STRANGER: Certificate = Certificate {
    certificate: include_str!("../../e2e/assets/health_tls/stranger.pem"),
    ..PROBED
};

impl Certificate {
    /// Whose certificate `shown` is: a worker makes one of its own for a name that it does
    /// not know.
    pub(crate) fn whose(shown: &[u8]) -> &'static str {
        let is_it = |its: &&Certificate| {
            let der = CertificateDer::from_pem_slice(its.certificate.as_bytes());
            der.expect("a certificate").as_ref() == shown
        };
        [SERVED, OTHER]
            .iter()
            .find(is_it)
            .map_or("nobody", |its| its.name)
    }

    /// A server that shows it.
    pub(crate) fn server(self) -> TlsServer {
        TlsServer::new(self.certificate, self.key)
    }

    pub fn with_its_key(self) -> CertificateAndKey {
        CertificateAndKey {
            certificate: self.certificate.to_owned(),
            key: self.key.to_owned(),
            ..Default::default()
        }
    }
}
