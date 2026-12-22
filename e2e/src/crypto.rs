//! The rustls provider the e2e test clients and mock TLS backends build their
//! configurations with.
//!
//! rustls 0.23.49 deprecates the builders that resolve the process-default
//! provider on their own (`ClientConfig::builder`, `ServerConfig::builder`,
//! `WebPkiClientVerifier::builder`). [`provider`] names the provider those
//! builders picked here: the one rustls's crate features select, which this
//! crate's provider features decide through the `hyper-rustls` features they
//! forward (`crypto-ring` turns on `rustls/ring`; `crypto-aws-lc-rs`,
//! `crypto-openssl` and `fips` turn on `rustls/aws-lc-rs`).
//!
//! It is the test side's provider, not necessarily the proxy's: under
//! `crypto-openssl` the proxy runs `rustls-openssl` while the clients and
//! mock backends keep aws-lc-rs, exactly as before the builders were
//! deprecated. Where both `rustls/ring` and `rustls/aws-lc-rs` are on (an
//! `--all-features` build), the deprecated builders panicked at runtime; this
//! picks aws-lc-rs.

use std::sync::Arc;

use rustls::{
    ClientConfig, ConfigBuilder, RootCertStore, ServerConfig, WantsVerifier,
    crypto::CryptoProvider, server::ClientCertVerifierBuilder, server::WebPkiClientVerifier,
};

/// The *ring* provider, for a build whose only rustls provider is *ring*.
#[cfg(all(
    feature = "crypto-ring",
    not(any(
        feature = "crypto-aws-lc-rs",
        feature = "crypto-openssl",
        feature = "fips"
    ))
))]
#[expect(
    deprecated,
    reason = "rustls 0.23.48 deprecates its ring provider and offers no replacement for it"
)]
fn crate_features_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// The aws-lc-rs provider, which every provider feature but `crypto-ring`
/// turns on in rustls.
#[cfg(any(
    feature = "crypto-aws-lc-rs",
    feature = "crypto-openssl",
    feature = "fips"
))]
fn crate_features_provider() -> CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// The provider every test-side rustls configuration is built with.
pub(crate) fn provider() -> Arc<CryptoProvider> {
    Arc::new(crate_features_provider())
}

/// `ClientConfig::builder()`, with the provider named explicitly: TLS 1.2 and
/// TLS 1.3, the provider's cipher suites and key exchange groups.
pub(crate) fn client_config_builder() -> ConfigBuilder<ClientConfig, WantsVerifier> {
    ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("the test provider supports the default TLS 1.2 and TLS 1.3 versions")
}

/// `ServerConfig::builder()`, with the provider named explicitly.
pub(crate) fn server_config_builder() -> ConfigBuilder<ServerConfig, WantsVerifier> {
    ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("the test provider supports the default TLS 1.2 and TLS 1.3 versions")
}

/// `WebPkiClientVerifier::builder(roots)`, with the provider named explicitly.
pub(crate) fn client_cert_verifier_builder(roots: Arc<RootCertStore>) -> ClientCertVerifierBuilder {
    WebPkiClientVerifier::builder_with_provider(roots, provider())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cipher suites, key exchange groups and FIPS status a provider
    /// offers, which is what a handshake sees of it.
    fn offer(
        provider: &CryptoProvider,
    ) -> (Vec<rustls::CipherSuite>, Vec<rustls::NamedGroup>, bool) {
        (
            provider
                .cipher_suites
                .iter()
                .map(|suite| suite.suite())
                .collect(),
            provider
                .kx_groups
                .iter()
                .map(|group| group.name())
                .collect(),
            provider.fips(),
        )
    }

    /// The explicit builders offer what the deprecated ones did. Skipped where
    /// rustls has two providers on, since the deprecated builders panic there.
    #[cfg(not(all(
        feature = "crypto-ring",
        any(
            feature = "crypto-aws-lc-rs",
            feature = "crypto-openssl",
            feature = "fips"
        )
    )))]
    #[test]
    #[expect(
        deprecated,
        reason = "the deprecated builders are the reference this test compares against"
    )]
    fn the_explicit_builders_offer_what_the_process_default_ones_did() {
        let explicit = offer(&provider());
        assert!(
            !explicit.0.is_empty(),
            "the test provider offers no cipher suite"
        );
        assert!(
            !explicit.1.is_empty(),
            "the test provider offers no key exchange group"
        );

        assert_eq!(offer(ClientConfig::builder().crypto_provider()), explicit);
        assert_eq!(offer(ServerConfig::builder().crypto_provider()), explicit);
        assert_eq!(offer(client_config_builder().crypto_provider()), explicit);
        assert_eq!(offer(server_config_builder().crypto_provider()), explicit);
    }
}
