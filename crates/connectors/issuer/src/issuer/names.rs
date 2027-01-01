//! # Names module
//!
//! What a name may hold: it goes in a token, in a certificate and in a path, where `:` and `/`
//! separate.

use std::{fmt, str::FromStr};

use rand::RngExt;
use serde::{Deserialize, Serialize};
use sozu_connector_contract::actions::{Action, Operation, ResourceType};

/// The name of a cluster of load balancers, of an instance, of an account or of a client.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Name(String);

/// A name that does not have the form of a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "expected 1 to 63 lowercase letters, digits and hyphens, with a letter or a digit at both ends"
)]
pub struct NotAName;

impl Name {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Name {
    type Error = NotAName;

    /// The form of `MemberId` in `openapi/admin.yaml`.
    fn try_from(text: String) -> Result<Self, NotAName> {
        let inner = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
        let at_an_end = |byte: Option<u8>| byte.is_some_and(|byte| byte != b'-');
        let right = text.len() <= 63
            && text.bytes().all(inner)
            && at_an_end(text.bytes().next())
            && at_an_end(text.bytes().last());
        right.then_some(Self(text)).ok_or(NotAName)
    }
}

impl FromStr for Name {
    type Err = NotAName;

    fn from_str(text: &str) -> Result<Self, NotAName> {
        Self::try_from(text.to_owned())
    }
}

impl From<Name> for String {
    fn from(name: Name) -> Self {
        name.0
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who a certificate is for, and what a token calls the one that may show it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Holder {
    /// The admin. Its name is the one of its cluster of load balancers.
    Admin,
    Member(Name),
    Client(Name),
}

impl Holder {
    /// The identity that a service gets from the certificate, the `presenter` of the policies.
    pub fn identity(&self, lb_cluster: &Name) -> String {
        match self {
            Self::Admin => format!("admin:{lb_cluster}"),
            Self::Member(name) => format!("member:{name}"),
            Self::Client(name) => format!("client:{name}"),
        }
    }

    /// The same one, as the certificate holds it.
    pub fn uri(&self, lb_cluster: &Name) -> String {
        match self {
            Self::Admin => format!("sozu://{lb_cluster}/admin"),
            Self::Member(name) => format!("sozu://{lb_cluster}/member/{name}"),
            Self::Client(name) => format!("sozu://{lb_cluster}/client/{name}"),
        }
    }
}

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

/// An operation as a command and an answer write it: `config:apply:backend`.
pub fn operation_text((action, on): &Operation) -> String {
    format!("{action}:{on}")
}

/// Reads an operation: an action, whose name holds a colon, then a type of resource.
pub(crate) fn parse_operation(text: &str) -> Option<Operation> {
    let (action, on) = text.rsplit_once(':')?;
    Some((
        action.parse::<Action>().ok()?,
        on.parse::<ResourceType>().ok()?,
    ))
}
