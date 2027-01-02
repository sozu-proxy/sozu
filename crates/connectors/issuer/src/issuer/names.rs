//! # Names module
//!
//! The names of what the issuer signs are those of the contract. What is here is the form of a
//! revision, of a mandate and of the reference of a token.

use rand::RngExt;
pub use sozu_connector_contract::identity::{Holder, Name, NotAName};

/// The number of a desired revision: 42 for `r42`, and for `r042` too, which has the form of the
/// contract. They are one revision.
pub(super) fn revision_number(text: &str) -> Option<u64> {
    let number = text.strip_prefix('r')?;
    let right =
        (1..=12).contains(&number.len()) && number.bytes().all(|byte| byte.is_ascii_digit());
    right.then(|| number.parse().ok()).flatten()
}

/// Whether a text has the form of the reference of a token in an audit.
pub(super) fn is_a_reference(text: &str) -> bool {
    let digit = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
    text.len() == 16 && text.bytes().all(digit)
}

/// Whether a text has the form of what [`new_mandate`] gives.
pub(super) fn is_a_mandate(text: &str) -> bool {
    let symbols = text.strip_prefix("mdt-");
    symbols.is_some_and(|text| {
        text.len() == 16
            && (text.bytes()).all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
    })
}

/// A new identifier of a mandate: `mdt-` and 80 random bits, in the alphabet of Crockford.
pub(super) fn new_mandate() -> String {
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let random: [u8; 16] = rand::rng().random();
    let symbols = random.map(|byte| char::from(ALPHABET[usize::from(byte % 32)]));
    format!("mdt-{}", String::from_iter(symbols))
}
