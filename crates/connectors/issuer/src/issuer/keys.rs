//! # Keys module
//!
//! The root key, which signs every token, and the key of the certification authority. No other
//! module reads their files nor holds their bytes: `tests/private_key.rs` reads the sources to hold
//! it to that.
//!
//! A key is read for the signature that needs it. The root key is erased after. Copies of the one of
//! the authority stay in the memory of the process until it ends, because its library keeps them.
//!
//! `of_a_block` is not one of them. It is here so that no other module has to name a private key.

use std::path::{Path, PathBuf};

use biscuit_auth::{
    Biscuit,
    builder::{Algorithm, Fact},
    datalog::SymbolTable,
};
use rcgen::{KeyPair, PKCS_ECDSA_P384_SHA384};
use sozu_connector_contract::biscuit::{PrivateKey, PublicKey};
use zeroize::Zeroizing;

use crate::issuer::files;

/// The number of the root key that `issuer init` creates. The next one is for a rotation.
pub(super) const FIRST_ROOT_KEY: u32 = 1;

const AUTHORITY_KEY: &str = "authority.key";

/// No variant holds what a library says of a key.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    File(#[from] files::Error),
    #[error("'{0}' is not a private key of the issuer")]
    NotAKey(PathBuf),
    #[error("'{0}' is not the root key that the journal names")]
    OtherKey(PathBuf),
    #[error("failed to create a private key")]
    Create,
    #[error("failed to sign")]
    Sign,
}

/// The key that the next block of a token is signed with. The token that comes out holds it, so that
/// whoever has this token can add one more. It opens nothing.
pub(crate) fn of_a_block() -> PrivateKey {
    PrivateKey::new()
}

/// Where the private keys are.
#[derive(Clone, Debug)]
pub(super) struct Keys {
    directory: PathBuf,
}

impl Keys {
    pub(super) fn new(directory: &Path) -> Self {
        Self {
            directory: directory.to_owned(),
        }
    }

    /// Creates the first root key and the key of the authority, and never over others.
    pub(super) fn create(&self) -> Result<(PublicKey, KeyPair), Error> {
        let root = PrivateKey::new();
        let pem = root.to_pem().map_err(|_| Error::Create)?;
        files::write_new(&self.root_path(FIRST_ROOT_KEY), pem.as_bytes())?;

        let authority = new_certificate_key()?;
        let pem = Zeroizing::new(authority.serialize_pem());
        files::write_new(&self.directory.join(AUTHORITY_KEY), pem.as_bytes())?;
        Ok((root.public(), authority))
    }

    /// The root key of this number, when it is the one that `public` verifies.
    pub(super) fn root(&self, number: u32, public: &PublicKey) -> Result<RootKey, Error> {
        let path = self.root_path(number);
        let pem = files::read_private(&path)?;
        let key = PrivateKey::from_pem_with_algorithm(&pem, Algorithm::Ed25519)
            .map_err(|_| Error::NotAKey(path.to_owned()))?;
        if key.public() != *public {
            return Err(Error::OtherKey(path));
        }
        Ok(RootKey { number, key })
    }

    /// The key that signs the certificates.
    pub(super) fn authority(&self) -> Result<KeyPair, Error> {
        let path = self.directory.join(AUTHORITY_KEY);
        let pem = files::read_private(&path)?;
        KeyPair::from_pem(&pem).map_err(|_| Error::NotAKey(path))
    }

    fn root_path(&self, number: u32) -> PathBuf {
        self.directory.join(format!("root-{number}.key"))
    }
}

/// The key of the authority or of the admin, on P-384.
pub(super) fn new_certificate_key() -> Result<KeyPair, Error> {
    KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).map_err(|_| Error::Create)
}

/// The root key, for one signature. It has no `Debug`, and gives its bytes to nobody.
pub(super) struct RootKey {
    number: u32,
    key: PrivateKey,
}

impl RootKey {
    /// A key that no service knows, to see whether a token would fit before there is one to sign.
    pub(super) fn of_nobody() -> Self {
        Self {
            number: FIRST_ROOT_KEY,
            key: PrivateKey::new(),
        }
    }

    pub(super) fn public(&self) -> PublicKey {
        self.key.public()
    }

    /// Signs an authority block made of these facts and of nothing else. They are terms, never the
    /// text of a program, so no name can add a statement.
    ///
    /// The key of the block that could follow is new each time. The algorithm of both is Ed25519:
    /// a signature has one form, so a block has one revocation identifier.
    pub(super) fn sign(&self, facts: Vec<Fact>) -> Result<Vec<u8>, Error> {
        let mut builder = Biscuit::builder().root_key_id(self.number);
        for fact in facts {
            builder = builder.fact(fact).map_err(|_| Error::Sign)?;
        }
        builder
            .build_with_key_pair(&self.key, SymbolTable::new(), &PrivateKey::new())
            .and_then(|token| token.to_vec())
            .map_err(|_| Error::Sign)
    }
}
