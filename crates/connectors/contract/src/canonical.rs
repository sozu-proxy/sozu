//! The canonical form of a value, its digest, and the identifiers that are made from it.
//!
//! An instance and the admin compute them apart and compare them, so there is one way to write
//! each value: JSON as [RFC 8785](https://www.rfc-editor.org/rfc/rfc8785) says, with two refusals.
//! A number that is not an integer, and an integer that a `double` does not hold, are errors: no
//! value of the contract needs one, and two languages could write them differently.
//!
//! What to put in a value before it is written here (the default values, the lists without an
//! order) is for the code that compares: this module sorts the keys of objects only.

use std::collections::{BTreeMap, BTreeSet};

use data_encoding::{BASE32_NOPAD, HEXLOWER};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::types::{
    BackendClusterId, BackendId, BackendKey, Digest, FrontendId, HttpRouteKey, ListenerId, Masked,
    Protocol, RouteKey, SocketAddress,
};

/// The largest integer that a `double` and its neighbours hold: 2^53 - 1.
const LARGEST_INTEGER: u64 = (1 << 53) - 1;

/// Why a value has no canonical form.
#[derive(Debug, thiserror::Error)]
pub enum NotCanonical {
    #[error("only integers from -(2^53 - 1) to 2^53 - 1 have a canonical form")]
    Number,
    #[error("the value is not JSON")]
    NotJson(#[source] serde_json::Error),
}

/// Writes a value in its canonical form.
pub fn to_canonical_json(value: &impl Serialize) -> Result<String, NotCanonical> {
    let value = serde_json::to_value(value).map_err(NotCanonical::NotJson)?;
    let mut text = String::new();
    write(&value, &mut text)?;
    Ok(text)
}

/// `sha256:` and the SHA-256 of the canonical form of a value.
pub fn digest(value: &impl Serialize) -> Result<Digest, NotCanonical> {
    Ok(sha256(to_canonical_json(value)?.as_bytes()))
}

fn write(value: &Value, text: &mut String) -> Result<(), NotCanonical> {
    match value {
        Value::Null | Value::Bool(_) => text.push_str(&value.to_string()),
        Value::Number(number) => {
            let size = number
                .as_u64()
                .or_else(|| number.as_i64().map(i64::unsigned_abs));
            if size.is_none_or(|size| size > LARGEST_INTEGER) {
                return Err(NotCanonical::Number);
            }
            text.push_str(&number.to_string());
        }
        Value::String(string) => write_string(string, text),
        Value::Array(items) => {
            text.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                write(item, text)?;
            }
            text.push(']');
        }
        Value::Object(fields) => {
            // In the order of the UTF-16 code units: it differs from the one of Rust strings
            // beyond the basic plane. A map of `serde_json` can also keep the order of insertion.
            let sorted: BTreeMap<Vec<u16>, (&String, &Value)> = (fields.iter())
                .map(|(name, field)| (name.encode_utf16().collect(), (name, field)))
                .collect();
            text.push('{');
            for (index, (name, field)) in sorted.values().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                write_string(name, text);
                text.push(':');
                write(field, text)?;
            }
            text.push('}');
        }
    }
    Ok(())
}

/// The escapes of RFC 8785 are those of `serde_json`.
fn write_string(string: &str, text: &mut String) {
    text.push_str(&Value::from(string).to_string());
}

fn sha256(bytes: &[u8]) -> Digest {
    let digits = HEXLOWER.encode(&Sha256::digest(bytes));
    format!("sha256:{digits}")
        .parse()
        .expect("64 digits after `sha256:` have the form of a digest")
}

/// The first 26 characters of the base32 of the SHA-256 of a JSON array: 130 bits.
///
/// An array of strings, lists and `null` is its own canonical form: no key to sort, no number.
fn identifier(prefix: &str, key: &Value) -> String {
    debug_assert!(key.is_array(), "an identifier is made of an array");
    debug_assert_eq!(to_canonical_json(key).ok(), Some(key.to_string()));
    let digest = Sha256::digest(key.to_string().as_bytes());
    let text = BASE32_NOPAD.encode(&digest).to_ascii_lowercase();
    format!("{prefix}{}", &text[..26])
}

/// The identifier of a listener. Two connectors give the same listener the same one.
pub fn listener_id(
    protocol: Protocol,
    address: SocketAddress,
    interface: Option<&str>,
) -> ListenerId {
    identifier("lst_", &json!(["listener", protocol, address, interface]))
        .parse()
        .expect("`identifier` writes the form of a `ListenerId`")
}

/// The identifier of a frontend, made of what Sōzu tells it apart with: neither the backend
/// cluster, nor the position, nor the priority.
pub fn frontend_id(key: &RouteKey) -> FrontendId {
    let key = match key {
        RouteKey::Http(key) => http_key(key),
        RouteKey::Tcp(key) => json!([
            "frontend",
            "tcp",
            key.address,
            key.sni,
            key.alpn.as_deref().unwrap_or_default(),
        ]),
        RouteKey::Udp(key) => json!(["frontend", "udp", key.address]),
    };
    identifier("fe_", &key)
        .parse()
        .expect("`identifier` writes the form of a `FrontendId`")
}

fn http_key(key: &HttpRouteKey) -> Value {
    // The name of a header has no case, and neither the order nor a copy of a predicate matters:
    // they are sorted by name, then by kind, then by value.
    let predicates: BTreeSet<(String, &str, Option<&str>)> =
        (key.header_predicates.iter().flatten())
            .map(|predicate| {
                let name = predicate.name.as_str().to_ascii_lowercase();
                let value = predicate.value.as_ref().map(Masked::expose);
                (name, predicate.kind.as_str(), value)
            })
            .collect();
    json!([
        "frontend",
        key.protocol,
        key.address,
        key.hostname,
        key.path.kind,
        key.path.value,
        key.method,
        predicates,
    ])
}

/// The key of a backend in its backend cluster.
pub fn backend_key(
    backend_cluster: &BackendClusterId,
    backend_id: &BackendId,
    address: SocketAddress,
) -> BackendKey {
    let key = json!(["backend", backend_cluster, backend_id, address]);
    identifier("be_", &key)
        .parse()
        .expect("`identifier` writes the form of a `BackendKey`")
}

/// The digest of what goes with a backend cluster: the sorted lines `<identifier> <etag>`, each
/// with its line feed. It changes when somebody changes one of the objects.
pub fn effects_digest<'a>(effects: impl IntoIterator<Item = (&'a str, &'a str)>) -> Digest {
    let mut lines: Vec<String> = (effects.into_iter())
        .map(|(identifier, etag)| format!("{identifier} {etag}\n"))
        .collect();
    lines.sort_unstable();
    sha256(lines.concat().as_bytes())
}
