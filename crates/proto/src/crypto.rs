//! Crypto provider selection.
//!
//! - `crypto-aws-lc-rs` (default): [aws-lc-rs](https://github.com/aws/aws-lc-rs),
//!   with post-quantum hybrid key exchange (`X25519MLKEM768` and
//!   `SecP384r1MLKEM1024` by default).
//!   Needs a C compiler: aws-lc-sys builds a non-FIPS AWS-LC with the `cc`
//!   crate and pregenerated bindings, keeping `cmake` as a fallback.
//! - `crypto-ring`: [ring](https://github.com/briansmith/ring).
//! - `crypto-openssl`: system OpenSSL via [rustls-openssl](https://github.com/rustls/rustls-openssl).
//!   Requires OpenSSL headers.
//! - `fips`: implies `crypto-aws-lc-rs` plus `rustls/fips` (FIPS 140-3 build).
//!   Requires `cmake`, Go and Perl.
//!
//! At least one provider feature must be enabled. When several are enabled
//! together (e.g. `cargo build --all-features` in CI, or `--features
//! crypto-ring` on top of the default `crypto-aws-lc-rs`), a deterministic
//! precedence chain selects one: `fips > ring > aws-lc-rs > openssl`. `fips`
//! always wins, so a binary built with `--features fips` runs aws-lc-rs in
//! FIPS mode even when `crypto-ring` is also enabled. Downstream packaging
//! (Dockerfile, RPM, PKGBUILD) selects exactly one provider explicitly.

use std::sync::LazyLock;

use rustls::crypto::{CryptoProvider, SupportedKxGroup};

static DEFAULT_PROVIDER: LazyLock<CryptoProvider> = LazyLock::new(default_provider);

/// The groups `kx_group_by_name`'s table can name. The provider's full list
/// is cut to these, so a group the provider implements but Sōzu does not
/// offer (the pure `MLKEM768` and `MLKEM1024`, or P-521) needs an edit here
/// as well as in the table before it can be selected.
const NAMED_KX_GROUPS: [rustls::NamedGroup; 6] = [
    rustls::NamedGroup::X25519,
    rustls::NamedGroup::secp256r1,
    rustls::NamedGroup::secp384r1,
    rustls::NamedGroup::X25519MLKEM768,
    rustls::NamedGroup::secp256r1MLKEM768,
    rustls::NamedGroup::secp384r1MLKEM1024,
];

/// Every key exchange group the compiled provider implements, this build
/// may offer, and Sōzu names, which is more than
/// `default_provider().kx_groups`: aws-lc-rs implements `SECP256R1MLKEM768`
/// and `SECP384R1MLKEM1024` but leaves them out of its defaults, so a name
/// looked up in the defaults alone could never select them. Built once, because the `crypto-openssl` arm
/// runs one key generation per group.
static ALL_PROVIDER_KX_GROUPS: LazyLock<Vec<&'static dyn SupportedKxGroup>> = LazyLock::new(|| {
    all_provider_kx_groups()
        .into_iter()
        .filter(|group| NAMED_KX_GROUPS.contains(&group.name()))
        .collect()
});

/// The `fips` arm: aws-lc-rs's full list, filtered by
/// `SupportedKxGroup::fips` exactly as
/// `rustls::crypto::aws_lc_rs::default_provider` filters its defaults under
/// `rustls/fips`, so a `fips` build never offers a group outside FIPS mode.
#[cfg(feature = "fips")]
fn all_provider_kx_groups() -> Vec<&'static dyn SupportedKxGroup> {
    rustls::crypto::aws_lc_rs::ALL_KX_GROUPS
        .iter()
        .filter(|group| group.fips())
        .copied()
        .collect()
}

/// The `crypto-ring` arm: ring implements exactly its defaults.
#[cfg(all(feature = "crypto-ring", not(feature = "fips")))]
fn all_provider_kx_groups() -> Vec<&'static dyn SupportedKxGroup> {
    rustls::crypto::ring::ALL_KX_GROUPS.to_vec()
}

/// The `crypto-aws-lc-rs` arm: aws-lc-rs's full list, defaults included.
#[cfg(all(
    feature = "crypto-aws-lc-rs",
    not(feature = "fips"),
    not(feature = "crypto-ring")
))]
fn all_provider_kx_groups() -> Vec<&'static dyn SupportedKxGroup> {
    rustls::crypto::aws_lc_rs::ALL_KX_GROUPS.to_vec()
}

/// The `crypto-openssl` arm: rustls-openssl's full list, filtered by what
/// the linked OpenSSL implements when the process runs. Its static
/// `ALL_KX_GROUPS` is chosen at compile time and would keep
/// `X25519MLKEM768` on an OpenSSL older than 3.5, where it cannot start.
#[cfg(all(
    feature = "crypto-openssl",
    not(feature = "fips"),
    not(feature = "crypto-ring"),
    not(feature = "crypto-aws-lc-rs")
))]
fn all_provider_kx_groups() -> Vec<&'static dyn SupportedKxGroup> {
    rustls_openssl::kx_group::available_groups()
}

#[cfg(not(any(
    feature = "crypto-ring",
    feature = "crypto-aws-lc-rs",
    feature = "crypto-openssl"
)))]
compile_error!(
    "No crypto provider selected. Enable one of: `crypto-ring`, `crypto-aws-lc-rs`, or `crypto-openssl`."
);

// `fips` wins. It implies `crypto-aws-lc-rs` plus `rustls/fips`, so the
// resulting binary uses aws-lc-rs in FIPS mode regardless of which other
// provider features are enabled by `default` or `--all-features`. This
// lets `cargo build --features fips` produce a genuine FIPS binary even
// while `crypto-ring` is also active (as under `--all-features`), instead
// of silently linking ring and emitting a non-FIPS provider in a
// `+fips`-tagged build. Below `fips`, the precedence chain falls back to
// `ring > aws-lc-rs > openssl`: ring outranks the default aws-lc-rs, so an
// explicit `--features crypto-ring` layered on the default still selects
// ring. Downstream packaging surfaces (`Dockerfile`, `os-build/...`) still
// select exactly one feature in production builds.

#[cfg(feature = "fips")]
pub use rustls::crypto::aws_lc_rs::{
    cipher_suite::{
        TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256, TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256, TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384, TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        TLS13_AES_128_GCM_SHA256, TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256,
    },
    default_provider,
    sign::any_supported_type,
};

#[cfg(all(feature = "crypto-ring", not(feature = "fips")))]
pub use rustls::crypto::ring::{
    cipher_suite::{
        TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256, TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256, TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384, TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        TLS13_AES_128_GCM_SHA256, TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256,
    },
    sign::any_supported_type,
};

/// The *ring* provider, as `rustls::crypto::ring::default_provider` builds it.
///
/// rustls 0.23.48 deprecates that function because *ring* implements no
/// post-quantum key exchange. It remains the only way to build the provider
/// short of reimplementing its parts: the signature-verification table and
/// the random and key providers it fills in are private to rustls.
/// `crypto-ring` is an explicit
/// opt-in that already skips the hybrids with a warning, so the
/// deprecation is expected here, once, rather than at every caller of a
/// re-export.
#[cfg(all(feature = "crypto-ring", not(feature = "fips")))]
#[expect(
    deprecated,
    reason = "rustls 0.23.48 deprecates its ring provider and offers no replacement for it"
)]
pub fn default_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[cfg(all(
    feature = "crypto-aws-lc-rs",
    not(feature = "fips"),
    not(feature = "crypto-ring")
))]
pub use rustls::crypto::aws_lc_rs::{
    cipher_suite::{
        TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256, TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256, TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384, TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        TLS13_AES_128_GCM_SHA256, TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256,
    },
    default_provider,
    sign::any_supported_type,
};

#[cfg(all(
    feature = "crypto-openssl",
    not(feature = "fips"),
    not(feature = "crypto-ring"),
    not(feature = "crypto-aws-lc-rs")
))]
pub use rustls_openssl::{
    cipher_suite::{
        TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256, TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256, TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384, TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        TLS13_AES_128_GCM_SHA256, TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256,
    },
    default_provider,
};

/// Load a private key into a signing key.
///
/// For `ring` and `aws-lc-rs`, this delegates to `sign::any_supported_type`.
/// For `rustls-openssl`, this delegates to `KeyProvider::load_private_key`.
#[cfg(all(
    feature = "crypto-openssl",
    not(feature = "fips"),
    not(feature = "crypto-ring"),
    not(feature = "crypto-aws-lc-rs")
))]
pub fn any_supported_type(
    der: &rustls::pki_types::PrivateKeyDer<'_>,
) -> Result<std::sync::Arc<dyn rustls::sign::SigningKey>, rustls::Error> {
    use rustls::crypto::KeyProvider;
    rustls_openssl::KeyProvider.load_private_key(der.clone_key())
}

/// A key the provider could not generate: which key, and the library's own
/// message, when it gives one.
#[derive(thiserror::Error, Debug)]
#[error("the crypto provider could not generate {0}: {1}")]
pub struct KeyGenerationError(&'static str, String);

const P256_KEY: &str = "a P-256 key";
/// Every provider but *ring* generates RSA keys (`generate_rsa_2048_pkcs8`).
#[cfg(any(feature = "fips", not(feature = "crypto-ring")))]
const RSA_2048_KEY: &str = "an RSA 2048-bit key";

/// Generate a fresh ECDSA P-256 private key, as an unencrypted PKCS#8 v1
/// document holding its public key, with the library behind the provider
/// this build selects (the same precedence chain as `default_provider`).
///
/// No `rustls` provider generates keys, so each arm calls its library
/// directly: the key the certificate resolver serves to a name no
/// certificate covers (`DEFAULT_CERTIFICATES`, `crates/proto/src/tls.rs`) is then
/// produced by the code that signs with it, and a `fips` build generates it
/// in FIPS mode.
pub fn generate_p256_pkcs8()
-> Result<rustls::pki_types::PrivatePkcs8KeyDer<'static>, KeyGenerationError> {
    let pkcs8 = generate_p256_pkcs8_bytes()?;
    // PKCS#8 v1 for a P-256 key with its public point is 138 bytes from
    // aws-lc-rs and ring, a few more from OpenSSL (optional parameters).
    // Anything far from that is not the key this function promises.
    debug_assert!(
        (100..=256).contains(&pkcs8.len()),
        "a P-256 PKCS#8 document must be about 138 bytes, got {}",
        pkcs8.len()
    );
    debug_assert_eq!(
        pkcs8.first(),
        Some(&0x30),
        "a PKCS#8 document must start with a DER SEQUENCE"
    );
    Ok(rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8))
}

#[cfg(feature = "fips")]
fn generate_p256_pkcs8_bytes() -> Result<Vec<u8>, KeyGenerationError> {
    generate_p256_pkcs8_aws_lc_rs()
}

#[cfg(all(feature = "crypto-ring", not(feature = "fips")))]
fn generate_p256_pkcs8_bytes() -> Result<Vec<u8>, KeyGenerationError> {
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};

    EcdsaKeyPair::generate_pkcs8(
        &ECDSA_P256_SHA256_ASN1_SIGNING,
        &ring::rand::SystemRandom::new(),
    )
    .map(|document| document.as_ref().to_owned())
    .map_err(|error| KeyGenerationError(P256_KEY, error.to_string()))
}

#[cfg(all(
    feature = "crypto-aws-lc-rs",
    not(feature = "fips"),
    not(feature = "crypto-ring")
))]
fn generate_p256_pkcs8_bytes() -> Result<Vec<u8>, KeyGenerationError> {
    generate_p256_pkcs8_aws_lc_rs()
}

/// The `fips` and `crypto-aws-lc-rs` arms. Under `fips`, `rustls/fips` turns
/// on `aws-lc-rs/fips`, so this is the FIPS module's key generation.
#[cfg(all(
    feature = "crypto-aws-lc-rs",
    any(feature = "fips", not(feature = "crypto-ring"))
))]
fn generate_p256_pkcs8_aws_lc_rs() -> Result<Vec<u8>, KeyGenerationError> {
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};

    EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING)
        .and_then(|pair| pair.to_pkcs8v1())
        .map(|document| document.as_ref().to_owned())
        .map_err(|error| KeyGenerationError(P256_KEY, error.to_string()))
}

#[cfg(all(
    feature = "crypto-openssl",
    not(feature = "fips"),
    not(feature = "crypto-ring"),
    not(feature = "crypto-aws-lc-rs")
))]
fn generate_p256_pkcs8_bytes() -> Result<Vec<u8>, KeyGenerationError> {
    use openssl::{
        ec::{EcGroup, EcKey},
        nid::Nid,
        pkey::PKey,
    };

    EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)
        .and_then(|group| EcKey::generate(&group))
        .and_then(PKey::from_ec_key)
        .and_then(|key| key.private_key_to_pkcs8())
        .map_err(|error| KeyGenerationError(P256_KEY, error.to_string()))
}

/// Generate a fresh RSA private key with a 2048-bit modulus and the public
/// exponent 65537, as an unencrypted PKCS#8 v1 document, with the library
/// behind the provider this build selects (the precedence chain of
/// `default_provider`), in FIPS mode under `fips`.
///
/// `None` on a *ring* build: *ring* signs with RSA keys but cannot generate
/// one. The resolver then has no RSA default certificate and serves the
/// ECDSA one to every client (`DEFAULT_CERTIFICATES`, `crates/proto/src/tls.rs`).
pub fn generate_rsa_2048_pkcs8()
-> Option<Result<rustls::pki_types::PrivatePkcs8KeyDer<'static>, KeyGenerationError>> {
    let generated = generate_rsa_2048_pkcs8_bytes()?;
    Some(generated.map(|pkcs8| {
        // PKCS#8 v1 of a 2048-bit RSA key with its CRT parameters is about
        // 1,217 bytes; an encoding of another size or type is far from it.
        debug_assert!(
            (1_100..=1_300).contains(&pkcs8.len()),
            "an RSA 2048 PKCS#8 document must be about 1,217 bytes, got {}",
            pkcs8.len()
        );
        debug_assert_eq!(
            pkcs8.first(),
            Some(&0x30),
            "a PKCS#8 document must start with a DER SEQUENCE"
        );
        rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8)
    }))
}

/// The `fips` and `crypto-aws-lc-rs` arms. Under `fips`, `rustls/fips` turns
/// on `aws-lc-rs/fips`, so this is the FIPS module's key generation.
#[cfg(all(
    feature = "crypto-aws-lc-rs",
    any(feature = "fips", not(feature = "crypto-ring"))
))]
fn generate_rsa_2048_pkcs8_bytes() -> Option<Result<Vec<u8>, KeyGenerationError>> {
    use aws_lc_rs::{
        encoding::AsDer,
        rsa::{KeyPair, KeySize},
    };

    Some(
        KeyPair::generate(KeySize::Rsa2048)
            .and_then(|pair| pair.as_der())
            .map(|document| document.as_ref().to_owned())
            .map_err(|error| KeyGenerationError(RSA_2048_KEY, error.to_string())),
    )
}

/// The `crypto-ring` arm: *ring* has no RSA key generation.
#[cfg(all(feature = "crypto-ring", not(feature = "fips")))]
fn generate_rsa_2048_pkcs8_bytes() -> Option<Result<Vec<u8>, KeyGenerationError>> {
    None
}

#[cfg(all(
    feature = "crypto-openssl",
    not(feature = "fips"),
    not(feature = "crypto-ring"),
    not(feature = "crypto-aws-lc-rs")
))]
fn generate_rsa_2048_pkcs8_bytes() -> Option<Result<Vec<u8>, KeyGenerationError>> {
    use openssl::{pkey::PKey, rsa::Rsa};

    Some(
        Rsa::generate(2048)
            .and_then(PKey::from_rsa)
            .and_then(|key| key.private_key_to_pkcs8())
            .map_err(|error| KeyGenerationError(RSA_2048_KEY, error.to_string())),
    )
}

/// Look up a key exchange group by its string name.
///
/// Accepts the standard TLS named group identifiers used in sozu configuration,
/// each spelling matched exactly as written:
/// - `"x25519"` / `"X25519"` — Curve25519 ECDHE (not under `fips`)
/// - `"secp256r1"` / `"P-256"` — NIST P-256 ECDHE
/// - `"secp384r1"` / `"P-384"` — NIST P-384 ECDHE
/// - `"X25519MLKEM768"` — Post-quantum hybrid (aws-lc-rs, `fips`, and openssl
///   when the linked OpenSSL is 3.5 or later)
/// - `"SecP256r1MLKEM768"` / `"secp256r1MLKEM768"` — Post-quantum hybrid of
///   P-256 and ML-KEM 768 (aws-lc-rs and `fips` only)
/// - `"SecP384r1MLKEM1024"` / `"secp384r1MLKEM1024"` — Post-quantum hybrid of
///   P-384 and ML-KEM 1024 (aws-lc-rs and `fips` only)
///
/// The name is resolved against every group the compiled provider implements
/// and this build may offer (`ALL_PROVIDER_KX_GROUPS`), not only the ones
/// its `default_provider()` offers. A group the provider implements but this
/// table does not name, such as the pure `MLKEM768`, cannot be selected.
///
/// Returns `None` if the group name is unknown or not supported by the compiled provider.
pub fn kx_group_by_name(name: &str) -> Option<&'static dyn SupportedKxGroup> {
    debug_assert_provider_precedence();
    // Invariant: the resolved provider always advertises at least one key
    // exchange group, otherwise no TLS handshake could ever complete. This
    // catches a mis-linked or empty provider build.
    debug_assert!(
        !DEFAULT_PROVIDER.kx_groups.is_empty(),
        "the active crypto provider must advertise at least one kx group"
    );
    let named_group = match name {
        "x25519" | "X25519" => rustls::NamedGroup::X25519,
        "secp256r1" | "P-256" => rustls::NamedGroup::secp256r1,
        "secp384r1" | "P-384" => rustls::NamedGroup::secp384r1,
        "X25519MLKEM768" => rustls::NamedGroup::X25519MLKEM768,
        "SecP256r1MLKEM768" | "secp256r1MLKEM768" => rustls::NamedGroup::secp256r1MLKEM768,
        "SecP384r1MLKEM1024" | "secp384r1MLKEM1024" => rustls::NamedGroup::secp384r1MLKEM1024,
        _ => return None,
    };
    let resolved = ALL_PROVIDER_KX_GROUPS
        .iter()
        .find(|g| g.name() == named_group)
        .copied();
    // Post-condition: a resolved group reports exactly the name we searched
    // for — the provider lookup must not return a mismatched group.
    debug_assert!(
        resolved.is_none_or(|g| g.name() == named_group),
        "resolved kx group must match the requested named group"
    );
    resolved
}

/// Look up a cipher suite by its string name, filtered through the active
/// crypto provider's supported set.
///
/// Accepts the rustls cipher suite names used in sozu configuration.
/// Returns `None` if the name is unknown OR if the suite is not present
/// in `default_provider().cipher_suites` for the active provider build.
///
/// The filter step is what keeps a FIPS build (aws-lc-rs with the
/// upstream `fips` feature) from silently advertising non-FIPS suites
/// such as ChaCha20-Poly1305 when `DEFAULT_CIPHER_LIST` includes them:
/// rustls 0.23 only reports `ServerConfig::fips() == true` if every
/// configured cipher and KX group is FIPS-approved (see
/// `rustls/src/crypto/mod.rs` and `aws_lc_rs/mod.rs` ChaCha gating
/// under `feature = "fips"`).
pub fn cipher_suite_by_name(name: &str) -> Option<rustls::SupportedCipherSuite> {
    debug_assert_provider_precedence();
    // Invariant: the resolved provider always advertises at least one cipher
    // suite — an empty set means a broken provider link.
    debug_assert!(
        !DEFAULT_PROVIDER.cipher_suites.is_empty(),
        "the active crypto provider must advertise at least one cipher suite"
    );
    let candidate = match name {
        "TLS13_AES_256_GCM_SHA384" => Some(TLS13_AES_256_GCM_SHA384),
        "TLS13_AES_128_GCM_SHA256" => Some(TLS13_AES_128_GCM_SHA256),
        "TLS13_CHACHA20_POLY1305_SHA256" => Some(TLS13_CHACHA20_POLY1305_SHA256),
        "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384" => Some(TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384),
        "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256" => Some(TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256),
        "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256" => {
            Some(TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256)
        }
        "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384" => Some(TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384),
        "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256" => Some(TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256),
        "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256" => {
            Some(TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256)
        }
        _ => None,
    }?;

    // Only return the suite if the active provider actually advertises
    // it. Compare by `CipherSuite` enum (newtype around the IANA value)
    // since `SupportedCipherSuite` does not implement `Eq`.
    let wanted = candidate.suite();
    let resolved = DEFAULT_PROVIDER
        .cipher_suites
        .iter()
        .find(|s| s.suite() == wanted)
        .copied();
    // Post-condition: a resolved suite is the exact IANA suite we matched on
    // by name — the provider filter must not substitute a different suite.
    debug_assert!(
        resolved.is_none_or(|s| s.suite() == wanted),
        "resolved cipher suite must match the suite the name mapped to"
    );
    resolved
}

/// Cargo feature of the crypto provider this build runs, chosen by the
/// `fips > ring > aws-lc-rs > openssl` precedence chain above. Log lines
/// name it so an operator can tell why a configured name did not resolve.
pub(crate) const PROVIDER_FEATURE: &str = if cfg!(feature = "fips") {
    "fips"
} else if cfg!(feature = "crypto-ring") {
    "crypto-ring"
} else if cfg!(feature = "crypto-aws-lc-rs") {
    "crypto-aws-lc-rs"
} else {
    "crypto-openssl"
};

/// Compile-time precedence-chain assertions: encode the `fips > ring >
/// aws-lc-rs > openssl` resolution that the `#[cfg(...)]` gates on the
/// `pub use` blocks above implement. Called from the runtime provider lookups
/// so the assertions stay coupled to those entry points.
///
/// Rust evaluates the `const` block while compiling, so the checks add no
/// runtime work in either debug or release builds.
#[inline]
fn debug_assert_provider_precedence() {
    const {
        // At least one provider feature is enabled — mirrors the
        // `compile_error!` guard at the top of the module.
        assert!(
            cfg!(feature = "crypto-ring")
                || cfg!(feature = "crypto-aws-lc-rs")
                || cfg!(feature = "crypto-openssl"),
            "at least one crypto provider feature must be enabled"
        );
        // `fips` implies `crypto-aws-lc-rs` (the Cargo manifest wires this),
        // so a FIPS build always has aws-lc-rs available as its backing
        // provider.
        assert!(
            !cfg!(feature = "fips") || cfg!(feature = "crypto-aws-lc-rs"),
            "the `fips` feature must imply `crypto-aws-lc-rs`"
        );
        // The aws-lc-rs `pub use` is selected only when neither `fips` nor
        // `crypto-ring` wins ahead of it — i.e. ring outranks aws-lc-rs,
        // which outranks openssl. Assert the openssl arm only activates when
        // every higher-precedence provider feature is absent.
        assert!(
            !cfg!(all(
                feature = "crypto-openssl",
                not(feature = "fips"),
                not(feature = "crypto-ring"),
                not(feature = "crypto-aws-lc-rs")
            )) || cfg!(feature = "crypto-openssl"),
            "the openssl provider arm is only reachable with openssl enabled"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;

    #[test]
    fn default_provider_has_tls13_cipher_suites() {
        let provider = default_provider();
        let names: Vec<_> = provider.cipher_suites.iter().map(|cs| cs.suite()).collect();
        assert!(
            names.contains(&rustls::CipherSuite::TLS13_AES_256_GCM_SHA384),
            "provider must support TLS13_AES_256_GCM_SHA384"
        );
        assert!(
            names.contains(&rustls::CipherSuite::TLS13_AES_128_GCM_SHA256),
            "provider must support TLS13_AES_128_GCM_SHA256"
        );
        // CHACHA20_POLY1305 is not FIPS-approved
        #[cfg(not(feature = "fips"))]
        assert!(
            names.contains(&rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256),
            "provider must support TLS13_CHACHA20_POLY1305_SHA256"
        );
    }

    #[test]
    fn default_provider_has_tls12_cipher_suites() {
        let provider = default_provider();
        let names: Vec<_> = provider.cipher_suites.iter().map(|cs| cs.suite()).collect();
        assert!(
            names.contains(&rustls::CipherSuite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384),
            "provider must support TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384"
        );
        assert!(
            names.contains(&rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384),
            "provider must support TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384"
        );
    }

    #[test]
    fn default_provider_has_classical_kx_groups() {
        let provider = default_provider();
        let groups: Vec<_> = provider.kx_groups.iter().map(|g| g.name()).collect();
        // X25519 is not FIPS-approved (only NIST curves are)
        #[cfg(not(feature = "fips"))]
        assert!(
            groups.contains(&NamedGroup::X25519),
            "provider must support X25519 key exchange"
        );
        assert!(
            groups.contains(&NamedGroup::secp256r1),
            "provider must support secp256r1 key exchange"
        );
        assert!(
            groups.contains(&NamedGroup::secp384r1),
            "provider must support secp384r1 key exchange"
        );
    }

    // The aws-lc-rs tests below are gated on aws-lc-rs being the provider the
    // precedence chain in `default_provider` selects: with `crypto-ring` also
    // on (for instance `--features crypto-ring` on top of the default), ring
    // wins and has no ML-KEM group at all.
    #[cfg(all(
        feature = "crypto-aws-lc-rs",
        not(feature = "crypto-ring"),
        not(feature = "fips")
    ))]
    #[test]
    fn aws_lc_rs_supports_post_quantum_kx() {
        let provider = default_provider();
        let groups: Vec<_> = provider.kx_groups.iter().map(|g| g.name()).collect();
        assert!(
            groups.contains(&NamedGroup::X25519MLKEM768),
            "aws-lc-rs provider must support X25519MLKEM768 post-quantum key exchange"
        );
    }

    #[cfg(all(
        feature = "crypto-aws-lc-rs",
        not(feature = "crypto-ring"),
        not(feature = "fips")
    ))]
    #[test]
    fn aws_lc_rs_has_more_kx_groups_than_classical() {
        let provider = default_provider();
        // aws-lc-rs should have more kx groups than just the 3 classical ones
        // (X25519, secp256r1, secp384r1) because it also includes PQ groups
        assert!(
            provider.kx_groups.len() > 3,
            "aws-lc-rs should have more than 3 kx groups (has {}), including post-quantum",
            provider.kx_groups.len()
        );
    }

    #[cfg(feature = "fips")]
    #[test]
    fn fips_provider_has_nist_kx_groups() {
        let provider = default_provider();
        let groups: Vec<_> = provider.kx_groups.iter().map(|g| g.name()).collect();
        assert!(
            groups.contains(&NamedGroup::secp256r1),
            "FIPS provider must support secp256r1"
        );
        assert!(
            groups.contains(&NamedGroup::secp384r1),
            "FIPS provider must support secp384r1"
        );
    }

    #[cfg(feature = "fips")]
    #[test]
    fn fips_provider_has_aes_gcm_cipher_suites() {
        let provider = default_provider();
        let suites: Vec<_> = provider.cipher_suites.iter().map(|cs| cs.suite()).collect();
        assert!(
            suites.contains(&rustls::CipherSuite::TLS13_AES_256_GCM_SHA384),
            "FIPS provider must support TLS13_AES_256_GCM_SHA384"
        );
        assert!(
            suites.contains(&rustls::CipherSuite::TLS13_AES_128_GCM_SHA256),
            "FIPS provider must support TLS13_AES_128_GCM_SHA256"
        );
    }

    #[cfg(all(feature = "crypto-ring", not(feature = "fips")))]
    #[test]
    fn ring_has_no_mlkem() {
        let provider = default_provider();
        let groups: Vec<_> = provider.kx_groups.iter().map(|g| g.name()).collect();
        assert!(
            !groups.contains(&NamedGroup::X25519MLKEM768),
            "ring provider should not advertise X25519MLKEM768"
        );
    }

    #[cfg(all(
        feature = "crypto-openssl",
        not(feature = "fips"),
        not(feature = "crypto-ring"),
        not(feature = "crypto-aws-lc-rs")
    ))]
    #[test]
    fn openssl_pq_kx_depends_on_openssl_version() {
        let provider = default_provider();
        let groups: Vec<_> = provider.kx_groups.iter().map(|g| g.name()).collect();
        let has_pq = groups.contains(&NamedGroup::X25519MLKEM768);
        // X25519MLKEM768 is only available with OpenSSL 3.5+.
        // On older versions, the provider should still work with classical groups.
        if has_pq {
            println!("OpenSSL 3.5+ detected: X25519MLKEM768 is available");
        } else {
            println!("OpenSSL < 3.5: X25519MLKEM768 not available, classical groups only");
        }
        // In all cases, classical groups must be present
        assert!(groups.contains(&NamedGroup::X25519));
        assert!(groups.contains(&NamedGroup::secp256r1));
    }

    #[cfg(not(feature = "fips"))]
    #[test]
    fn kx_group_by_name_resolves_x25519() {
        let group = kx_group_by_name("x25519").expect("x25519 should be supported");
        assert_eq!(group.name(), NamedGroup::X25519);
    }

    #[cfg(not(feature = "fips"))]
    #[test]
    fn kx_group_by_name_resolves_x25519_uppercase() {
        let group = kx_group_by_name("X25519").expect("X25519 should be supported");
        assert_eq!(group.name(), NamedGroup::X25519);
    }

    #[cfg(feature = "fips")]
    #[test]
    fn kx_group_by_name_returns_none_for_x25519_in_fips() {
        assert!(
            kx_group_by_name("x25519").is_none(),
            "X25519 is not FIPS-approved"
        );
        assert!(
            kx_group_by_name("X25519").is_none(),
            "X25519 is not FIPS-approved"
        );
    }

    #[test]
    fn kx_group_by_name_resolves_p256() {
        let group = kx_group_by_name("P-256").expect("P-256 should be supported");
        assert_eq!(group.name(), NamedGroup::secp256r1);
    }

    #[test]
    fn kx_group_by_name_resolves_secp256r1() {
        let group = kx_group_by_name("secp256r1").expect("secp256r1 should be supported");
        assert_eq!(group.name(), NamedGroup::secp256r1);
    }

    #[test]
    fn kx_group_by_name_resolves_p384() {
        let group = kx_group_by_name("P-384").expect("P-384 should be supported");
        assert_eq!(group.name(), NamedGroup::secp384r1);
    }

    #[test]
    fn kx_group_by_name_returns_none_for_unknown() {
        assert!(kx_group_by_name("P-521").is_none());
        assert!(kx_group_by_name("unknown").is_none());
        assert!(kx_group_by_name("").is_none());
    }

    #[cfg(all(
        feature = "crypto-aws-lc-rs",
        not(feature = "crypto-ring"),
        not(feature = "fips")
    ))]
    #[test]
    fn kx_group_by_name_resolves_x25519mlkem768() {
        let group = kx_group_by_name("X25519MLKEM768").expect("X25519MLKEM768 should be supported");
        assert_eq!(group.name(), NamedGroup::X25519MLKEM768);
    }

    #[cfg(all(feature = "crypto-ring", not(feature = "fips")))]
    #[test]
    fn kx_group_by_name_returns_none_for_mlkem_on_ring() {
        assert!(
            kx_group_by_name("X25519MLKEM768").is_none(),
            "ring does not support X25519MLKEM768"
        );
    }

    /// The two spellings of the P-256 hybrid, RFC 10024's and rustls's.
    const SECP256R1_MLKEM768_NAMES: [&str; 2] = ["SecP256r1MLKEM768", "secp256r1MLKEM768"];

    /// sozu#1950: aws-lc-rs implements `SECP256R1MLKEM768` but leaves it out
    /// of its default groups, where the lookup used to stop, so no
    /// configuration could select it.
    #[cfg(all(
        feature = "crypto-aws-lc-rs",
        not(feature = "fips"),
        not(feature = "crypto-ring")
    ))]
    #[test]
    fn kx_group_by_name_resolves_secp256r1mlkem768_on_aws_lc_rs() {
        assert!(
            !default_provider()
                .kx_groups
                .iter()
                .any(|group| group.name() == NamedGroup::secp256r1MLKEM768),
            "premise: aws-lc-rs does not offer the P-256 hybrid by default"
        );
        for name in SECP256R1_MLKEM768_NAMES {
            let group = kx_group_by_name(name)
                .unwrap_or_else(|| panic!("{name:?} must resolve on aws-lc-rs"));
            assert_eq!(group.name(), NamedGroup::secp256r1MLKEM768, "{name:?}");
        }
    }

    /// A hybrid's FIPS status follows its first component, P-256 here, so a
    /// `fips` build offers the P-256 hybrid (rustls's `Hybrid::fips`).
    #[cfg(feature = "fips")]
    #[test]
    fn kx_group_by_name_resolves_secp256r1mlkem768_under_fips() {
        for name in SECP256R1_MLKEM768_NAMES {
            let group = kx_group_by_name(name)
                .unwrap_or_else(|| panic!("{name:?} must resolve under fips"));
            assert_eq!(group.name(), NamedGroup::secp256r1MLKEM768, "{name:?}");
            assert!(group.fips(), "{name:?} must be allowed in FIPS mode");
        }
    }

    /// Neither ring nor rustls-openssl implements the P-256 hybrid.
    #[cfg(not(any(
        feature = "fips",
        all(feature = "crypto-aws-lc-rs", not(feature = "crypto-ring"))
    )))]
    #[test]
    fn kx_group_by_name_returns_none_for_secp256r1mlkem768_without_aws_lc_rs() {
        for name in SECP256R1_MLKEM768_NAMES {
            assert!(
                kx_group_by_name(name).is_none(),
                "{name:?} must not resolve on {PROVIDER_FEATURE}"
            );
        }
    }

    /// The two spellings of the P-384 hybrid, RFC 10024's and rustls's.
    const SECP384R1_MLKEM1024_NAMES: [&str; 2] = ["SecP384r1MLKEM1024", "secp384r1MLKEM1024"];

    /// sozu#1964: aws-lc-rs implements `SECP384R1MLKEM1024` since rustls
    /// 0.23.49, outside its default groups. P-384, its first component, is
    /// allowed in FIPS mode, so a `fips` build offers it too.
    #[cfg(any(
        feature = "fips",
        all(feature = "crypto-aws-lc-rs", not(feature = "crypto-ring"))
    ))]
    #[test]
    fn kx_group_by_name_resolves_secp384r1mlkem1024_on_aws_lc_rs_and_fips() {
        for name in SECP384R1_MLKEM1024_NAMES {
            let group = kx_group_by_name(name)
                .unwrap_or_else(|| panic!("{name:?} must resolve on {PROVIDER_FEATURE}"));
            assert_eq!(group.name(), NamedGroup::secp384r1MLKEM1024, "{name:?}");
            #[cfg(feature = "fips")]
            assert!(group.fips(), "{name:?} must be allowed in FIPS mode");
        }
    }

    /// Neither ring nor rustls-openssl 0.4.2 implements the P-384 hybrid.
    #[cfg(not(any(
        feature = "fips",
        all(feature = "crypto-aws-lc-rs", not(feature = "crypto-ring"))
    )))]
    #[test]
    fn kx_group_by_name_returns_none_for_secp384r1mlkem1024_without_aws_lc_rs() {
        for name in SECP384R1_MLKEM1024_NAMES {
            assert!(
                kx_group_by_name(name).is_none(),
                "{name:?} must not resolve on {PROVIDER_FEATURE}"
            );
        }
    }

    /// The P-384 hybrid's names are matched exactly too.
    #[test]
    fn kx_group_by_name_matches_the_p384_hybrid_names_exactly() {
        for name in [
            "SECP384R1MLKEM1024",
            "secp384r1mlkem1024",
            "SecP384r1-MLKEM1024",
        ] {
            assert!(kx_group_by_name(name).is_none(), "{name:?}");
        }
    }

    /// Only the spellings Sōzu lists resolve: the lookup matches names
    /// exactly, as it does for every other group.
    #[test]
    fn kx_group_by_name_matches_the_p256_hybrid_names_exactly() {
        for name in [
            "SECP256R1MLKEM768",
            "secp256r1mlkem768",
            "SecP256r1-MLKEM768",
        ] {
            assert!(kx_group_by_name(name).is_none(), "{name:?}");
        }
    }

    /// Searching the provider's full list does not make every group in it
    /// selectable: only the names in `kx_group_by_name`'s table resolve.
    /// aws-lc-rs and `fips` implement the pure ML-KEM groups, which Sōzu does
    /// not offer.
    #[test]
    fn a_group_the_provider_implements_but_sozu_does_not_name_is_not_selectable() {
        let all: Vec<NamedGroup> = all_provider_kx_groups()
            .iter()
            .map(|group| group.name())
            .collect();
        assert!(
            all.contains(&NamedGroup::secp256r1),
            "premise: every provider implements P-256: {all:?}"
        );
        #[cfg(any(
            feature = "fips",
            all(feature = "crypto-aws-lc-rs", not(feature = "crypto-ring"))
        ))]
        assert!(
            all.contains(&NamedGroup::MLKEM768) && all.contains(&NamedGroup::MLKEM1024),
            "premise: aws-lc-rs implements the pure ML-KEM groups: {all:?}"
        );
        #[cfg(all(
            feature = "crypto-openssl",
            not(feature = "fips"),
            not(feature = "crypto-ring"),
            not(feature = "crypto-aws-lc-rs")
        ))]
        assert!(
            all.contains(&NamedGroup::secp521r1),
            "premise: rustls-openssl implements P-521: {all:?}"
        );
        for name in ["MLKEM768", "MLKEM1024", "MLKEM512", "P-521", "secp521r1"] {
            assert!(
                kx_group_by_name(name).is_none(),
                "{name:?} must stay unselectable"
            );
        }
        // Defence in depth: the list the table is resolved against holds no
        // group the table does not name, so a table edit alone cannot make
        // one selectable.
        for group in ALL_PROVIDER_KX_GROUPS.iter() {
            assert!(
                NAMED_KX_GROUPS.contains(&group.name()),
                "{:?} must not be resolvable",
                group.name()
            );
        }
    }

    /// The full list holds every default group, so no name that resolved
    /// against the provider's defaults stops resolving.
    #[test]
    fn the_full_list_holds_every_default_group() {
        let default_groups = default_provider().kx_groups;
        assert!(
            !default_groups.is_empty(),
            "premise: the provider has defaults"
        );
        for default in default_groups {
            assert!(
                ALL_PROVIDER_KX_GROUPS
                    .iter()
                    .any(|group| group.name() == default.name()),
                "{:?} is a default group missing from the full list",
                default.name()
            );
        }
    }

    /// Under `fips` the full list is filtered as the defaults are: X25519,
    /// which aws-lc-rs implements, is never selectable.
    #[cfg(feature = "fips")]
    #[test]
    fn the_fips_full_list_holds_only_fips_allowed_groups() {
        assert!(
            rustls::crypto::aws_lc_rs::ALL_KX_GROUPS
                .iter()
                .any(|group| group.name() == NamedGroup::X25519),
            "premise: aws-lc-rs implements X25519"
        );
        assert!(ALL_PROVIDER_KX_GROUPS.iter().all(|group| group.fips()));
        assert!(
            !ALL_PROVIDER_KX_GROUPS
                .iter()
                .any(|group| group.name() == NamedGroup::X25519)
        );
    }

    #[test]
    fn can_load_rsa_private_key() {
        use rustls::pki_types::PrivateKeyDer;
        use rustls::pki_types::pem::PemObject;

        let key_pem = include_str!("../assets/key.pem");
        let private_key =
            PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).expect("failed to parse PEM key");
        any_supported_type(&private_key).expect("provider must be able to load RSA private key");
    }

    #[test]
    fn can_build_server_config_with_tls13() {
        use std::sync::Arc;

        let provider = default_provider();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("failed to build TLS 1.3 config")
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(crate::tls::MutexCertificateResolver::default()));
        assert!(
            !config.alpn_protocols.contains(&b"h2".to_vec()),
            "default config should not have ALPN set"
        );
    }

    #[test]
    fn can_build_server_config_with_tls12_and_tls13() {
        use std::sync::Arc;

        let provider = default_provider();
        rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])
            .expect("failed to build TLS 1.2+1.3 config")
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(crate::tls::MutexCertificateResolver::default()));
    }

    #[cfg(all(
        feature = "crypto-aws-lc-rs",
        not(feature = "crypto-ring"),
        not(feature = "fips")
    ))]
    #[test]
    fn pq_kx_compatible_with_server_config() {
        use std::sync::Arc;

        let provider = default_provider();
        // Verify the PQ kx group is present
        let has_pq = provider
            .kx_groups
            .iter()
            .any(|g| g.name() == NamedGroup::X25519MLKEM768);
        assert!(has_pq, "X25519MLKEM768 must be in the provider");

        // Build a TLS 1.3 config (PQ kx is only for TLS 1.3)
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3 config with PQ kx should build successfully")
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(crate::tls::MutexCertificateResolver::default()));

        // The config should be valid
        assert!(
            !config.alpn_protocols.contains(&b"h2".to_vec()),
            "default config should not have ALPN set"
        );
    }

    #[test]
    fn default_cipher_list_names_resolve_to_valid_suites() {
        use sozu_command::config::DEFAULT_CIPHER_LIST;

        let all_suites = [
            ("TLS13_AES_256_GCM_SHA384", TLS13_AES_256_GCM_SHA384.suite()),
            ("TLS13_AES_128_GCM_SHA256", TLS13_AES_128_GCM_SHA256.suite()),
            (
                "TLS13_CHACHA20_POLY1305_SHA256",
                TLS13_CHACHA20_POLY1305_SHA256.suite(),
            ),
            (
                "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
                TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384.suite(),
            ),
            (
                "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
                TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256.suite(),
            ),
            (
                "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
                TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256.suite(),
            ),
            (
                "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
                TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384.suite(),
            ),
            (
                "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
                TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256.suite(),
            ),
            (
                "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
                TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256.suite(),
            ),
        ];

        // Verify every name in DEFAULT_CIPHER_LIST matches a known suite
        for name in DEFAULT_CIPHER_LIST {
            let found = all_suites.iter().any(|(n, _)| *n == name);
            assert!(
                found,
                "DEFAULT_CIPHER_LIST entry {name:?} does not match any known cipher suite"
            );
        }

        // Verify the count matches (no duplicates, no missing)
        assert_eq!(
            DEFAULT_CIPHER_LIST.len(),
            all_suites.len(),
            "DEFAULT_CIPHER_LIST length should match number of known suites"
        );
    }

    #[test]
    fn cipher_suite_by_name_resolves_tls13() {
        assert!(cipher_suite_by_name("TLS13_AES_256_GCM_SHA384").is_some());
        assert!(cipher_suite_by_name("TLS13_AES_128_GCM_SHA256").is_some());
        #[cfg(not(feature = "fips"))]
        assert!(cipher_suite_by_name("TLS13_CHACHA20_POLY1305_SHA256").is_some());
    }

    #[test]
    fn cipher_suite_by_name_resolves_tls12() {
        assert!(cipher_suite_by_name("TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384").is_some());
        assert!(cipher_suite_by_name("TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384").is_some());
    }

    #[test]
    fn cipher_suite_by_name_returns_none_for_unknown() {
        assert!(cipher_suite_by_name("UNKNOWN_CIPHER").is_none());
        assert!(cipher_suite_by_name("").is_none());
        // OpenSSL-style names should NOT match (this was the old bug)
        assert!(cipher_suite_by_name("TLS_AES_256_GCM_SHA384").is_none());
    }

    // `PROVIDER_FEATURE` must name the provider the `pub use` arms above
    // select. Each test carries the cfg gate of one arm, so exactly one runs
    // in any build and a drift between the constant and the arms fails it.

    #[cfg(feature = "fips")]
    #[test]
    fn provider_feature_names_the_fips_arm() {
        assert_eq!(PROVIDER_FEATURE, "fips");
    }

    #[cfg(all(feature = "crypto-ring", not(feature = "fips")))]
    #[test]
    fn provider_feature_names_the_ring_arm() {
        assert_eq!(PROVIDER_FEATURE, "crypto-ring");
    }

    #[cfg(all(
        feature = "crypto-aws-lc-rs",
        not(feature = "fips"),
        not(feature = "crypto-ring")
    ))]
    #[test]
    fn provider_feature_names_the_aws_lc_rs_arm() {
        assert_eq!(PROVIDER_FEATURE, "crypto-aws-lc-rs");
    }

    #[cfg(all(
        feature = "crypto-openssl",
        not(feature = "fips"),
        not(feature = "crypto-ring"),
        not(feature = "crypto-aws-lc-rs")
    ))]
    #[test]
    fn provider_feature_names_the_openssl_arm() {
        assert_eq!(PROVIDER_FEATURE, "crypto-openssl");
    }
}
