//! Who is who between an admin, an instance and a client: the names, and what a certificate of the
//! internal authority says of the one that shows it.
//!
//! A name goes in a token, in a certificate and in a path, where `:` and `/` separate.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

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

    /// Who a certificate that holds this URI is for, and the cluster of load balancers that signed
    /// it. `None` for a URI of another form: it names nobody.
    pub fn from_uri(uri: &str) -> Option<(Name, Self)> {
        let (lb_cluster, holder) = uri.strip_prefix("sozu://")?.split_once('/')?;
        let holder = match holder.split_once('/') {
            None if holder == "admin" => Self::Admin,
            Some(("member", name)) => Self::Member(name.parse().ok()?),
            Some(("client", name)) => Self::Client(name.parse().ok()?),
            _ => return None,
        };
        Some((lb_cluster.parse().ok()?, holder))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(text: &str) -> Name {
        text.parse().expect("the name is right")
    }

    /// TO SEE THIS RED: give `Self::Client` in the branch `member` of `Holder::from_uri`.
    #[test]
    fn a_certificate_says_who_shows_it() {
        for holder in [
            Holder::Admin,
            Holder::Member(name("lb-03")),
            Holder::Client(name("ci")),
        ] {
            let uri = holder.uri(&name("jardin"));
            assert_eq!(Holder::from_uri(&uri), Some((name("jardin"), holder)));
        }
    }

    /// TO SEE THIS RED: take any word for `member` in `Holder::from_uri`.
    #[test]
    fn a_uri_of_another_form_names_nobody() {
        for uri in [
            "",
            "sozu://",
            "sozu://jardin",
            "sozu://jardin/",
            "sozu://jardin/admin/",
            "sozu://jardin/admin/lb-03",
            "sozu://jardin/member",
            "sozu://jardin/member/",
            "sozu://jardin/member/lb-03/",
            "sozu://jardin/member/a/b",
            "sozu://jardin/member/LB-03",
            "sozu://jardin/account/alice",
            "sozu:///admin",
            "sozu://jar:din/admin",
            "SOZU://jardin/admin",
            "https://jardin/admin",
            " sozu://jardin/admin",
        ] {
            assert_eq!(Holder::from_uri(uri), None, "{uri}");
        }
    }
}
