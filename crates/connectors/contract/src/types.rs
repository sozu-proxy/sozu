//! The JSON of the API of the `http` connector, as `openapi/http.yaml` describes it.
//!
//! A type refuses what the schema of the same name refuses: a missing field, an unknown field
//! where the schema is closed, a `null` that it does not allow, an unknown word, a number out of
//! range, and a string that does not match its `pattern`. `tests/types.rs` plays all of this from
//! the schemas.
//!
//! An error can repeat a part of the JSON, as serde does, and a secret that is not where it should
//! be is such a part. It answers the client that sent it, and goes to no log: a log takes the line
//! and the column of the error.
//!
//! Three rules of the schemas are not here, and the connector checks them on a body that it
//! receives: the longest length of a list, of a map and of a string that is not one of the names
//! below; at least one field in a `PATCH`; and what one field says of another (`tls` on an HTTPS
//! listener only, a `secret_ref` in a header of a request only).

use std::{
    collections::BTreeMap,
    fmt,
    net::SocketAddr,
    num::{NonZeroU16, NonZeroU32},
    str::FromStr,
};

use data_encoding::BASE64URL_NOPAD;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error as _, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;

use crate::actions::names;

/// A string, or a number, that does not have the form of its type. It does not repeat the value.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("expected {0}")]
pub struct Malformed(pub &'static str);

/// Strings that the contract gives a form to, and that hold nothing else.
macro_rules! checked {
    ($($(#[$meta:meta])* $name:ident, $expected:literal, $check:expr;)+) => {$(
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = Malformed;

            fn from_str(text: &str) -> Result<Self, Malformed> {
                let check: fn(&str) -> bool = $check;
                check(text).then(|| Self(text.to_owned())).ok_or(Malformed($expected))
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer)?.parse().map_err(D::Error::custom)
            }
        }
    )+};
}

checked! {
    /// Computed by [`listener_id`](crate::canonical::listener_id).
    ListenerId, "`lst_` and 26 characters of base32", |text| has_id(text, "lst_", is_base32);
    /// Computed by [`frontend_id`](crate::canonical::frontend_id).
    FrontendId, "`fe_` and 26 characters of base32", |text| has_id(text, "fe_", is_base32);
    /// Computed by [`backend_key`](crate::canonical::backend_key).
    BackendKey, "`be_` and 26 characters of base32", |text| has_id(text, "be_", is_base32);
    OperationId, "`op_` and an ULID", |text| has_id(text, "op_", is_crockford);
    /// Changes each time the connector starts.
    BootId, "`boot_` and an ULID", |text| has_id(text, "boot_", is_crockford);
    /// `sha256:` and 64 digits. Computed by [`digest`](crate::canonical::digest).
    Digest, "`sha256:` and 64 hexadecimal digits", |text| text.strip_prefix("sha256:").is_some_and(is_sha256);
    /// SHA-256 of a DER certificate, or of a file to import, without a prefix.
    Sha256Hex, "64 hexadecimal digits", is_sha256;
    /// The `cluster_id` of Sōzu, unchanged. Never empty: in a [`Request`](crate::biscuit::Request),
    /// the empty string says "no backend cluster".
    BackendClusterId, "from 1 to 256 characters", |text| is_between(text, 256);
    /// The `backend_id` of Sōzu, unchanged.
    BackendId, "from 1 to 256 characters", |text| is_between(text, 256);
    Hostname, "from 1 to 253 characters", |text| is_between(text, 253);
    HeaderName, "from 1 to 128 characters", |text| is_between(text, 128);
    /// The audience of the connector: `http:<member>`.
    HttpAudience, "`http:` and the name of a member", |text| text.starts_with("http:");
    /// Not a path: no `/`, and no dot at the start.
    SecretName, "the name of a secret", |text| {
        is_name(text, 128, |byte| is_lower(byte) || b"._-".contains(&byte), is_lower)
    };
    SecretVersion, "the version of a secret", |text| {
        let alphanumeric = |byte: u8| byte.is_ascii_alphanumeric();
        is_name(text, 64, |byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte), alphanumeric)
    };
    /// A target of an export or a source of an import, by its name in the configuration.
    LocalName, "a name of the configuration", |text| {
        is_name(text, 64, |byte| is_lower(byte) || byte == b'-', is_lower)
    };
}

impl HeaderName {
    /// Whether the value of a header of this name often opens something: a token, a password, a
    /// session. A read gives `value: null` and `value_masked: true` for it, so what was written in
    /// clear cannot be compared with what is in place: it takes a `secret_ref`.
    ///
    /// The rule is about the words of the name, whatever its case, because nobody can list every
    /// header that an application reads. It hides too much rather than too little.
    pub fn is_sensitive(&self) -> bool {
        /// Anywhere in the name: `x-accesstoken` is one word.
        const PARTS: [&str; 10] = [
            "authorization",
            "cookie",
            "credential",
            "password",
            "passwd",
            "secret",
            "token",
            "apikey",
            "session",
            "signature",
        ];
        /// As a whole word: `x-author` and `x-inside` hold them too.
        const WORDS: [&str; 5] = ["auth", "bearer", "jwt", "pwd", "sid"];
        /// Before `key`, which says nothing alone: `surrogate-key` is a name in a cache.
        const KEYS: [&str; 8] = [
            "access",
            "api",
            "app",
            "auth",
            "encryption",
            "private",
            "signing",
            "subscription",
        ];

        let name = self.0.to_ascii_lowercase();
        let words: Vec<&str> = name.split(|c: char| !c.is_ascii_alphanumeric()).collect();
        PARTS.iter().any(|part| name.contains(part))
            || words.iter().any(|word| WORDS.contains(word))
            || (words.windows(2)).any(|pair| KEYS.contains(&pair[0]) && pair[1] == "key")
    }
}

/// The lengths of a schema are in characters, not in bytes.
fn is_between(text: &str, longest: usize) -> bool {
    !text.is_empty() && text.chars().nth(longest).is_none()
}

fn has_id(text: &str, prefix: &str, alphabet: fn(u8) -> bool) -> bool {
    text.strip_prefix(prefix)
        .is_some_and(|id| id.len() == 26 && id.bytes().all(alphabet))
}

fn is_base32(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'2'..=b'7')
}

fn is_crockford(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'A'..=b'H' | b'J' | b'K' | b'M' | b'N' | b'P'..=b'T' | b'V'..=b'Z')
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_lower(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

fn is_name(text: &str, longest: usize, allowed: fn(u8) -> bool, first: fn(u8) -> bool) -> bool {
    text.len() <= longest && text.bytes().next().is_some_and(first) && text.bytes().all(allowed)
}

/// `ip:port`, written the one way that the standard library writes it: an identifier is computed
/// from it, so `[0:0::1]:443` and `[::1]:443` must give the same one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct SocketAddress(SocketAddr);

impl SocketAddress {
    pub const fn get(self) -> SocketAddr {
        self.0
    }
}

impl TryFrom<SocketAddr> for SocketAddress {
    type Error = Malformed;

    /// The zone of an IPv6 address names an interface of one machine: no identifier can hold it.
    fn try_from(address: SocketAddr) -> Result<Self, Malformed> {
        match address {
            SocketAddr::V6(v6) if v6.scope_id() != 0 || v6.flowinfo() != 0 => {
                Err(Malformed("an address without a zone"))
            }
            _ => Ok(Self(address)),
        }
    }
}

impl FromStr for SocketAddress {
    type Err = Malformed;

    fn from_str(text: &str) -> Result<Self, Malformed> {
        // `%` starts the zone, which `[::1%0]:443` also has.
        let address = (!text.contains('%')).then(|| text.parse::<SocketAddr>().ok());
        let address = address.flatten().ok_or(Malformed("an address `ip:port`"))?;
        Self::try_from(address)
    }
}

impl fmt::Display for SocketAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<'de> Deserialize<'de> for SocketAddress {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

/// A number from `MIN` to `MAX`, both included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct Ranged<const MIN: u32, const MAX: u32>(u32);

impl<const MIN: u32, const MAX: u32> Ranged<MIN, MAX> {
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl<const MIN: u32, const MAX: u32> TryFrom<u32> for Ranged<MIN, MAX> {
    type Error = Malformed;

    fn try_from(number: u32) -> Result<Self, Malformed> {
        (MIN..=MAX)
            .contains(&number)
            .then_some(Self(number))
            .ok_or(Malformed("a number in its range"))
    }
}

impl<'de, const MIN: u32, const MAX: u32> Deserialize<'de> for Ranged<MIN, MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let number = u32::deserialize(deserializer)?;
        Self::try_from(number)
            .map_err(|_| D::Error::custom(format_args!("expected a number from {MIN} to {MAX}")))
    }
}

/// A value that no log may hold: the one of a header. `Debug` hides it, and [`Masked::expose`]
/// says where it is read.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Masked(String);

impl Masked {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for Masked {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Debug for Masked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[masked]")
    }
}

impl<'de> Deserialize<'de> for Masked {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        quiet_string(deserializer, "a string").map(Self)
    }
}

/// A string whose error does not say what was there instead.
fn quiet_string<'de, D: Deserializer<'de>>(
    deserializer: D,
    expected: &'static str,
) -> Result<String, D::Error> {
    match Value::deserialize(deserializer) {
        Ok(Value::String(text)) => Ok(text),
        _ => Err(D::Error::custom(Malformed(expected))),
    }
}

/// The signed list of revoked blocks, in base64url without padding. `Debug` hides it: it holds the
/// raw identifiers of the blocks.
#[derive(Clone, PartialEq, Eq)]
pub struct SignedList(Vec<u8>);

impl SignedList {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for SignedList {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl fmt::Debug for SignedList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[masked]")
    }
}

impl Serialize for SignedList {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&BASE64URL_NOPAD.encode_display(&self.0))
    }
}

impl<'de> Deserialize<'de> for SignedList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let expected = "base64url without padding";
        let text = quiet_string(deserializer, expected)?;
        match BASE64URL_NOPAD.decode(text.as_bytes()) {
            Ok(bytes) if !bytes.is_empty() => Ok(Self(bytes)),
            // The error of the library says which byte is wrong.
            _ => Err(D::Error::custom(Malformed(expected))),
        }
    }
}

/// A field that has to be there, and may be `null`.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

/// A field that may be absent, and never `null`.
fn not_null<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// Reads an object only. What serde derives for a struct also takes an array of its fields, in
/// their order, which no schema allows.
struct ObjectOnly<D>(D);

impl<'de, D: Deserializer<'de>> Deserializer<'de> for ObjectOnly<D> {
    type Error = D::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        self.0.deserialize_map(ObjectOnly(visitor))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option
        unit unit_struct newtype_struct seq tuple tuple_struct map struct enum identifier
        ignored_any
    }
}

impl<'de, V: Visitor<'de>> Visitor<'de> for ObjectOnly<V> {
    type Value = V::Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<V::Value, A::Error> {
        self.0.visit_map(map)
    }
}

/// The objects of the schemas. A field has to be there and has a value, unless a word before its
/// name says otherwise:
///
/// - `nullable`: it has to be there, and may be `null`;
/// - `optional`: it may be absent, and is never `null`;
/// - `either`: it may be absent or `null`, which say the same.
macro_rules! objects {
    ($($(#[$meta:meta])* $name:ident { $($fields:tt)* })+) => {$(
        objects!(@ [$(#[$meta])*] $name {} $($fields)*);
    )+};
    (@ [$($meta:tt)*] $name:ident { $($done:tt)* }) => {
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        // The functions that it derives are `Self::serialize` and `Self::deserialize`.
        #[serde(remote = "Self")]
        $($meta)*
        pub struct $name { $($done)* }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                Self::serialize(self, serializer)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Self::deserialize(ObjectOnly(deserializer))
            }
        }
    };
    (@ $meta:tt $name:ident { $($done:tt)* } $(#[$doc:meta])* nullable $field:ident: $type:ty, $($rest:tt)*) => {
        objects!(@ $meta $name { $($done)*
            $(#[$doc])*
            #[serde(deserialize_with = "present")]
            pub $field: Option<$type>,
        } $($rest)*);
    };
    (@ $meta:tt $name:ident { $($done:tt)* } $(#[$doc:meta])* optional $field:ident: $type:ty, $($rest:tt)*) => {
        objects!(@ $meta $name { $($done)*
            $(#[$doc])*
            #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "not_null")]
            pub $field: Option<$type>,
        } $($rest)*);
    };
    (@ $meta:tt $name:ident { $($done:tt)* } $(#[$doc:meta])* either $field:ident: $type:ty, $($rest:tt)*) => {
        objects!(@ $meta $name { $($done)*
            $(#[$doc])*
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub $field: Option<$type>,
        } $($rest)*);
    };
    (@ $meta:tt $name:ident { $($done:tt)* } $(#[$doc:meta])* $field:ident: $type:ty, $($rest:tt)*) => {
        objects!(@ $meta $name { $($done)*
            $(#[$doc])*
            pub $field: $type,
        } $($rest)*);
    };
}

/// A JSON value whose objects have no name twice. The type of an object refuses that by itself, and
/// a [`Value`] would keep the last of the two.
struct OneNameEach(Value);

impl<'de> Deserialize<'de> for OneNameEach {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Reader;

        impl<'de> Visitor<'de> for Reader {
            type Value = Value;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
                Ok(value.into())
            }

            fn visit_i64<E>(self, number: i64) -> Result<Value, E> {
                Ok(number.into())
            }

            fn visit_u64<E>(self, number: u64) -> Result<Value, E> {
                Ok(number.into())
            }

            fn visit_f64<E>(self, number: f64) -> Result<Value, E> {
                Ok(number.into())
            }

            fn visit_str<E>(self, text: &str) -> Result<Value, E> {
                Ok(text.into())
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
                let mut read = Vec::new();
                while let Some(OneNameEach(item)) = items.next_element()? {
                    read.push(item);
                }
                Ok(read.into())
            }

            fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Value, A::Error> {
                let mut read = serde_json::Map::new();
                while let Some((name, OneNameEach(field))) = fields.next_entry::<String, _>()? {
                    if read.insert(name, field).is_some() {
                        return Err(A::Error::custom("the same field twice"));
                    }
                }
                Ok(read.into())
            }
        }

        deserializer.deserialize_any(Reader).map(Self)
    }
}

/// An object with several shapes: the word at a JSON pointer names the one to read, so that an
/// error speaks of it and not of all of them.
macro_rules! shapes {
    ($($(#[$meta:meta])* $name:ident by $pointer:literal {
        $($word:literal => $variant:ident($type:ty),)+
        _ => $other:ident($other_type:ty),
    })+) => {$(
        $(#[$meta])*
        // The largest shape is the usual one: nearly every frontend is an HTTP one.
        #[allow(clippy::large_enum_variant)]
        #[derive(Clone, Debug, PartialEq, Eq, Serialize)]
        #[serde(untagged)]
        pub enum $name { $($variant($type),)+ $other($other_type), }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let OneNameEach(value) = OneNameEach::deserialize(deserializer)?;
                match value.pointer($pointer).and_then(Value::as_str) {
                    $(Some($word) => serde_json::from_value(value).map(Self::$variant),)+
                    _ => serde_json::from_value(value).map(Self::$other),
                }
                .map_err(D::Error::custom)
            }
        }
    )+};
}
/// RFC 3339, in UTC. This crate reads no date, so nothing here checks the form.
pub type Timestamp = String;
/// Weak validator of a resource, as the connector last read it.
pub type Etag = String;
/// SHA-256 of the DER certificate.
pub type Fingerprint = Sha256Hex;
/// Free labels, written in the access logs of Sōzu.
pub type Tags = BTreeMap<String, String>;
pub type Port = NonZeroU16;

// The pages of a listing.

/// The page of a listing that reads the state. A client that wants the next one sends
/// `next_page_token`, and starts again when `epoch` changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Page<T> {
    pub items: Vec<T>,
    /// `None` on the last page.
    #[serde(deserialize_with = "present")]
    pub next_page_token: Option<String>,
    pub epoch: String,
}

impl<T: Serialize> Serialize for Page<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Page<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize(ObjectOnly(deserializer))
    }
}

objects! {
    OperationPage {
        items: Vec<Operation>,
        nullable next_page_token: String,
        boot_id: BootId,
    }

    Workers {
        items: Vec<WorkerState>,
    }
}

// The identity of an instance.

objects! {
    /// Names a secret that the connector already holds. The value never travels in this API.
    #[serde(deny_unknown_fields)]
    SecretReference {
        name: SecretName,
        version: SecretVersion,
    }

    WorkerState {
        worker_id: u32,
        pid: NonZeroU32,
        run_state: RunState,
        /// Whether every configuration hash of this worker equals the one of the main process.
        /// `None`: not read, or the worker did not answer.
        nullable matches_main: bool,
    }

    SozuIdentity {
        nullable main_pid: NonZeroU32,
        main_pid_source: PidSource,
        /// Grows at each restart or upgrade that the connector sees. Compare it under one
        /// `boot_id` only.
        incarnation: u64,
        nullable last_change: IdentityChange,
        nullable version: String,
        version_source: VersionSource,
        workers: Vec<WorkerState>,
        /// `None` when this Sōzu is older than the field, never 0.
        nullable missing_workers: u32,
    }

    IdentityChange {
        observed_at: Timestamp,
        kind: IdentityChangeKind,
    }

    Instance {
        member: String,
        audience: HttpAudience,
        connector: ConnectorIdentity,
        timeouts: ConnectorTimeouts,
        sozu: SozuIdentity,
        observed_at: Timestamp,
    }

    ConnectorIdentity {
        version: String,
        api_version: ApiVersion,
        boot_id: BootId,
        started_at: Timestamp,
        enabled_privileged_actions: Vec<PrivilegedAction>,
    }

    /// What a client needs to know when to read again after an operation without an answer.
    ConnectorTimeouts {
        worker_seconds: NonZeroU32,
        socket_seconds: NonZeroU32,
        protected_socket_seconds: NonZeroU32,
    }

    Capabilities {
        observed_at: Timestamp,
        incarnation: u64,
        capabilities: Vec<Capability>,
    }

    Capability {
        name: CapabilityName,
        status: CapabilityStatus,
        evidence: Evidence,
        optional detail: String,
        /// The workers that do not prove the capability. Absent when every worker proves it.
        optional workers: Vec<u32>,
    }
}

names! { RunState, "run state" {
    Running = "running", Stopping = "stopping", Stopped = "stopped", NotAnswering = "not_answering",
} }
names! { PidSource, "source of a PID" {
    PidFile = "pid_file",
    /// The process that opened the socket: stale after an upgrade of the main process.
    PeerCredentials = "peer_credentials",
    Unavailable = "unavailable",
} }
names! { VersionSource, "source of a version" { Declared = "declared", Unavailable = "unavailable", } }
names! { IdentityChangeKind, "change of identity" {
    MainRestarted = "main_restarted", MainUpgraded = "main_upgraded",
    WorkerReplaced = "worker_replaced", WorkerCountChanged = "worker_count_changed",
} }
names! { ApiVersion, "version of the API" { V1 = "v1", } }
names! {
    /// The actions for which [`Action::is_privileged`](crate::actions::Action::is_privileged) holds.
    PrivilegedAction, "privileged action" {
        LifecycleManage = "lifecycle:manage", StateExport = "state:export",
        StateImport = "state:import", ConfigReload = "config:reload", SessionClose = "session:close",
    }
}
names! { CapabilityName, "capability" {
    ProtectedHealthCheck = "protected-health-check", UnixBackend = "unix-backend",
    HeaderPredicates = "header-predicates", SilentClose = "silent-close",
    HttpsClientAuth = "https-client-auth", SessionClose = "session-close",
    FixedAnswer = "fixed-answer", ExtendedRedirect = "extended-redirect",
    FrontendPriority = "frontend-priority", FrontendReplace = "frontend-replace",
    WeightedClusters = "weighted-clusters",
} }
names! { CapabilityStatus, "status of a capability" {
    Supported = "supported", Unsupported = "unsupported", Unknown = "unknown",
} }
names! { Evidence, "evidence" {
    /// The processes of Sōzu say what they know.
    Asked = "asked",
    /// An order on this verb was refused as unknown.
    Refusal = "refusal",
    /// From the configured version.
    Declared = "declared",
    None = "none",
} }

// Listeners.

objects! {
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    ListenerTimeouts {
        optional front_seconds: u32,
        optional back_seconds: u32,
        optional connect_seconds: u32,
        optional request_seconds: u32,
        optional drain_seconds: u32,
        optional sni_preread_seconds: u32,
    }

    #[serde(deny_unknown_fields)]
    Hsts {
        enabled: bool,
        optional max_age_seconds: u32,
        optional include_subdomains: bool,
        optional preload: bool,
        optional force_replace_backend: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    Forwarding {
        optional headers: ForwardingHeaders,
        optional send_x_real_ip: bool,
        optional elide_x_real_ip: bool,
        optional elide_client_forwarding_headers: bool,
        optional correlation_header: String,
    }

    #[serde(deny_unknown_fields)]
    ClientAuth {
        mode: ClientAuthMode,
        /// PEM, public.
        optional ca_certificates: Vec<String>,
        /// PEM, public.
        optional crls: Vec<String>,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    ListenerTls {
        optional versions: Vec<TlsVersion>,
        optional cipher_suites: Vec<String>,
        optional groups: Vec<String>,
        optional tickets_per_connection: Ranged<0, 1000>,
        optional alpn_protocols: Vec<Alpn>,
        optional strict_sni_binding: bool,
        optional disable_http11: bool,
        optional client_auth: ClientAuth,
    }

    /// What Sōzu can change on an existing listener. The other fields of [`ListenerTls`] take a
    /// removal and an addition.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    ListenerTlsPatch {
        optional alpn_protocols: Vec<Alpn>,
        optional strict_sni_binding: bool,
        optional disable_http11: bool,
        optional client_auth: ClientAuth,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    UdpListenerSettings {
        optional max_rx_datagram_size: NonZeroU16,
        optional max_flows: u32,
    }

    Listener {
        listener_id: ListenerId,
        protocol: Protocol,
        address: SocketAddress,
        nullable interface: String,
        active: bool,
        either public_address: SocketAddress,
        optional expect_proxy: bool,
        optional proxy_protocol_trusted_sources: Vec<String>,
        optional timeouts: ListenerTimeouts,
        optional sticky_name: String,
        optional http2: Http2Settings,
        optional forwarding: Forwarding,
        optional hsts: Hsts,
        optional udp: UdpListenerSettings,
        optional tls: ListenerTls,
        /// The fields that Sōzu holds and that this API does not describe.
        unmapped_fields: Vec<String>,
        etag: Etag,
    }

    #[serde(deny_unknown_fields)]
    ListenerCreate {
        protocol: Protocol,
        address: SocketAddress,
        either interface: String,
        /// Opens the socket at once. Absent: no.
        optional active: bool,
        either public_address: SocketAddress,
        optional expect_proxy: bool,
        optional proxy_protocol_trusted_sources: Vec<String>,
        optional timeouts: ListenerTimeouts,
        optional sticky_name: String,
        optional http2: Http2Settings,
        optional forwarding: Forwarding,
        optional hsts: Hsts,
        optional udp: UdpListenerSettings,
        optional tls: ListenerTls,
    }

    /// Only the keys present are changed. Sōzu cannot clear a value, so `null` is refused.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    ListenerPatch {
        optional expect_proxy: bool,
        optional proxy_protocol_trusted_sources: Vec<String>,
        optional timeouts: ListenerTimeouts,
        optional sticky_name: String,
        optional http2: Http2Settings,
        optional forwarding: Forwarding,
        optional hsts: Hsts,
        optional udp: UdpListenerSettings,
        optional public_address: SocketAddress,
        optional tls: ListenerTlsPatch,
    }
}

/// The HTTP/2 limits of a listener.
pub type Http2Settings = BTreeMap<Http2Setting, u64>;

names! {
    /// The name that the configuration of Sōzu gives to an HTTP/2 limit, without `h2_`.
    Http2Setting, "HTTP/2 setting" {
        MaxRstStreamPerWindow = "max_rst_stream_per_window",
        MaxPingPerWindow = "max_ping_per_window",
        MaxSettingsPerWindow = "max_settings_per_window",
        MaxEmptyDataPerWindow = "max_empty_data_per_window",
        MaxContinuationFrames = "max_continuation_frames",
        MaxGlitchCount = "max_glitch_count",
        InitialConnectionWindow = "initial_connection_window",
        MaxConcurrentStreams = "max_concurrent_streams",
        StreamShrinkRatio = "stream_shrink_ratio",
        MaxRstStreamLifetime = "max_rst_stream_lifetime",
        MaxRstStreamAbusiveLifetime = "max_rst_stream_abusive_lifetime",
        MaxRstStreamEmittedLifetime = "max_rst_stream_emitted_lifetime",
        MaxHeaderListSize = "max_header_list_size",
        MaxHeaderTableSize = "max_header_table_size",
        StreamIdleTimeoutSeconds = "stream_idle_timeout_seconds",
        GracefulShutdownDeadlineSeconds = "graceful_shutdown_deadline_seconds",
        MaxWindowUpdateStream0PerWindow = "max_window_update_stream0_per_window",
        MaxHeaderFields = "max_header_fields",
        StreamRefusalPercent = "stream_refusal_percent",
    }
}
names! { Protocol, "protocol" { Http = "http", Https = "https", Tcp = "tcp", Udp = "udp", } }
names! { ForwardingHeaders, "forwarding headers" {
    Both = "both", XForwarded = "x_forwarded", Rfc7239 = "rfc7239", None = "none",
} }
names! { ClientAuthMode, "client authentication" {
    None = "none", Optional = "optional", Required = "required",
} }
names! { TlsVersion, "TLS version" { Tls12 = "TLS_1_2", Tls13 = "TLS_1_3", } }
names! { Alpn, "ALPN protocol" { H2 = "h2", Http11 = "http/1.1", } }

// Frontends.

objects! {
    #[serde(deny_unknown_fields)]
    PathMatch {
        kind: PathKind,
        value: String,
    }

    #[serde(deny_unknown_fields)]
    HeaderPredicate {
        name: HeaderName,
        kind: PredicateKind,
        either value: Masked,
        /// In an answer only. `value` is then `None` because the name is
        /// [sensitive](HeaderName::is_sensitive): a write says the value.
        optional value_masked: bool,
    }

    /// The identity of an HTTP or HTTPS frontend in Sōzu. Neither the backend cluster, nor the
    /// position, nor the priority is part of it.
    #[serde(deny_unknown_fields)]
    HttpRouteKey {
        protocol: HttpProtocol,
        address: SocketAddress,
        hostname: Hostname,
        path: PathMatch,
        either method: String,
        optional header_predicates: Vec<HeaderPredicate>,
    }

    #[serde(deny_unknown_fields)]
    TcpRouteKey {
        protocol: TcpProtocol,
        address: SocketAddress,
        either sni: String,
        optional alpn: Vec<String>,
    }

    #[serde(deny_unknown_fields)]
    UdpRouteKey {
        protocol: UdpProtocol,
        address: SocketAddress,
    }

    #[serde(deny_unknown_fields)]
    Redirect {
        policy: RedirectPolicy,
        optional scheme: RedirectScheme,
        optional template: String,
        optional answer_status: AnswerStatus,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    Rewrite {
        optional host: String,
        optional path: String,
        optional port: Port,
    }

    /// An empty `value` removes the header. A `secret_ref` goes to a backend only: every client of
    /// the route reads a response.
    #[serde(deny_unknown_fields)]
    HeaderEditWrite {
        applies_to: HeaderSide,
        name: HeaderName,
        either value: Masked,
        optional secret_ref: SecretReference,
    }

    HeaderEdit {
        applies_to: HeaderSide,
        name: HeaderName,
        nullable value: Masked,
        /// `value` is `None` because the name is [sensitive](HeaderName::is_sensitive), or because
        /// it is the one of a secret.
        value_masked: bool,
        /// The secret that the connector proved to be the value in place. `None`: not proven.
        nullable secret_ref: SecretReference,
    }

    HttpFrontend {
        frontend_id: FrontendId,
        etag: Etag,
        key: HttpRouteKey,
        nullable backend_cluster_id: BackendClusterId,
        position: Position,
        priority: i32,
        optional tags: Tags,
        optional redirect: Redirect,
        optional required_auth: bool,
        optional rewrite: Rewrite,
        optional header_edits: Vec<HeaderEdit>,
        optional hsts: Hsts,
        /// The fields that Sōzu holds and that this API does not describe. A frontend that shares
        /// its requests between several backend clusters has no `backend_cluster_id`, and
        /// `weighted_clusters` here: this API neither replaces nor removes it, because a token is
        /// asked for one backend cluster.
        unmapped_fields: Vec<String>,
    }

    TcpFrontend {
        frontend_id: FrontendId,
        etag: Etag,
        key: TcpRouteKey,
        backend_cluster_id: BackendClusterId,
        optional tags: Tags,
    }

    UdpFrontend {
        frontend_id: FrontendId,
        etag: Etag,
        key: UdpRouteKey,
        backend_cluster_id: BackendClusterId,
        optional tags: Tags,
    }

    #[serde(deny_unknown_fields)]
    HttpFrontendWrite {
        key: HttpRouteKey,
        either backend_cluster_id: BackendClusterId,
        /// Absent: [`Position::Tree`].
        optional position: Position,
        /// Absent: 0. The highest answers first when several frontends match.
        optional priority: i32,
        optional tags: Tags,
        optional redirect: Redirect,
        optional required_auth: bool,
        optional rewrite: Rewrite,
        optional header_edits: Vec<HeaderEditWrite>,
        optional hsts: Hsts,
    }

    #[serde(deny_unknown_fields)]
    TcpFrontendWrite {
        key: TcpRouteKey,
        backend_cluster_id: BackendClusterId,
        optional tags: Tags,
    }

    #[serde(deny_unknown_fields)]
    UdpFrontendWrite {
        key: UdpRouteKey,
        backend_cluster_id: BackendClusterId,
        optional tags: Tags,
    }
}

shapes! {
    /// What identifies a frontend: [`frontend_id`](crate::canonical::frontend_id) is made of it.
    RouteKey by "/protocol" {
        "tcp" => Tcp(TcpRouteKey),
        "udp" => Udp(UdpRouteKey),
        _ => Http(HttpRouteKey),
    }

    Frontend by "/key/protocol" {
        "tcp" => Tcp(TcpFrontend),
        "udp" => Udp(UdpFrontend),
        _ => Http(HttpFrontend),
    }

    FrontendCreate by "/key/protocol" {
        "tcp" => Tcp(TcpFrontendWrite),
        "udp" => Udp(UdpFrontendWrite),
        _ => Http(HttpFrontendWrite),
    }
}

names! { HttpProtocol, "HTTP protocol" { Http = "http", Https = "https", } }
names! { TcpProtocol, "TCP protocol" { Tcp = "tcp", } }
names! { UdpProtocol, "UDP protocol" { Udp = "udp", } }
names! { PathKind, "kind of path" {
    Prefix = "prefix", Regex = "regex", Equals = "equals",
    RegexPath = "regex_path", EqualsPath = "equals_path",
} }
names! { PredicateKind, "kind of header predicate" { Exact = "exact", Regex = "regex", Present = "present", } }
names! { RedirectPolicy, "redirect policy" {
    Forward = "forward", Permanent = "permanent", Found = "found", SeeOther = "see_other",
    TemporaryRedirect = "temporary_redirect", PermanentRedirect = "permanent_redirect",
    Unauthorized = "unauthorized", SilentClose = "silent_close", Answer = "answer",
} }
names! { RedirectScheme, "redirect scheme" { Same = "same", Http = "http", Https = "https", } }
names! { HeaderSide, "side of a header" { Request = "request", Response = "response", Both = "both", } }
names! { Position, "position" { Pre = "pre", Tree = "tree", Post = "post", } }

/// The statuses that a frontend can answer by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct AnswerStatus(u16);

impl AnswerStatus {
    pub const ALL: [u16; 4] = [403, 404, 500, 503];

    pub const fn get(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for AnswerStatus {
    type Error = Malformed;

    fn try_from(status: u16) -> Result<Self, Malformed> {
        let known = Self::ALL.contains(&status).then_some(Self(status));
        known.ok_or(Malformed("one of 403, 404, 500 and 503"))
    }
}

impl<'de> Deserialize<'de> for AnswerStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        u16::deserialize(deserializer)?
            .try_into()
            .map_err(D::Error::custom)
    }
}

// Backend clusters and backends.

objects! {
    #[serde(deny_unknown_fields)]
    StatusRange {
        start: Ranged<100, 599>,
        end: Ranged<100, 599>,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    HealthCheckTls {
        optional server_name: String,
        optional verification: TlsVerification,
        optional ca_certificates: Vec<String>,
    }

    #[serde(deny_unknown_fields)]
    HealthCheckWrite {
        /// Absent: [`HealthCheckMode::Http`].
        optional mode: HealthCheckMode,
        uri: String,
        optional port: Port,
        optional method: HealthCheckMethod,
        optional interval_seconds: Ranged<1, 86400>,
        optional timeout_seconds: Ranged<1, 86400>,
        optional healthy_threshold: Ranged<1, 1000>,
        optional unhealthy_threshold: Ranged<1, 1000>,
        optional accepted_statuses: Vec<StatusRange>,
        optional tls: HealthCheckTls,
        optional alpn: Alpn,
        /// Sent with `SetProtectedHealthCheck`, only when every worker supports it.
        optional headers: Vec<HealthCheckHeaderWrite>,
    }

    #[serde(deny_unknown_fields)]
    HealthCheckHeaderWrite {
        name: HeaderName,
        secret_ref: SecretReference,
    }

    HealthCheck {
        mode: HealthCheckMode,
        uri: String,
        optional port: Port,
        optional method: HealthCheckMethod,
        optional interval_seconds: Ranged<1, 86400>,
        optional timeout_seconds: Ranged<1, 86400>,
        optional healthy_threshold: Ranged<1, 1000>,
        optional unhealthy_threshold: Ranged<1, 1000>,
        optional accepted_statuses: Vec<StatusRange>,
        optional tls: HealthCheckTlsState,
        optional alpn: Alpn,
        optional headers: Vec<HealthCheckHeader>,
    }

    #[derive(Default)]
    HealthCheckTlsState {
        optional server_name: String,
        optional verification: TlsVerification,
        optional ca_certificates_count: u32,
    }

    HealthCheckHeader {
        name: String,
        /// Keyed by the main process of this Sōzu, which never gives the key. It compares neither
        /// with another instance nor with a local secret.
        fingerprint: String,
    }

    #[serde(deny_unknown_fields)]
    LoadBalancing {
        algorithm: Algorithm,
        optional metric: LoadMetric,
        optional affinity_header: String,
        optional affinity_cookie: String,
        optional shard: Shard,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    Shard {
        optional percent: Ranged<1, 100>,
        optional min_backends: NonZeroU16,
        optional mode: ShardMode,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    BackendClusterLimits {
        optional max_connections_per_ip: u64,
        optional max_connections_per_subnet: u64,
        optional max_connections_per_backend: u32,
        optional max_connection_attempts: u32,
        optional retry_after_seconds: u32,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    FailureHandling {
        optional fail_open: bool,
        optional error_limit: NonZeroU32,
        optional on_error: OnError,
        optional observe: Observe,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    UdpBackendClusterSettings {
        optional affinity: UdpAffinity,
        optional responses: u32,
        optional requests: u32,
        optional send_proxy_protocol: bool,
        optional proxy_protocol_every_datagram: bool,
        optional health: UdpHealth,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    UdpHealth {
        optional mode: UdpHealthMode,
        optional tcp_port: Port,
        optional rise: NonZeroU32,
        optional fall: NonZeroU32,
        optional fail_open: bool,
        optional probe_payload_base64: String,
        optional interval_seconds: NonZeroU32,
        optional timeout_seconds: NonZeroU32,
    }

    #[serde(deny_unknown_fields)]
    HttpsRedirect {
        enabled: bool,
        optional port: Port,
    }

    /// The whole object: a health check that is absent here is removed.
    #[serde(deny_unknown_fields)]
    BackendClusterWrite {
        load_balancing: LoadBalancing,
        optional sticky_session: bool,
        optional https_redirect: HttpsRedirect,
        either proxy_protocol: ProxyProtocol,
        optional http2: bool,
        /// Answer templates by status.
        optional answers: BTreeMap<String, String>,
        optional limits: BackendClusterLimits,
        optional failure_handling: FailureHandling,
        optional udp: UdpBackendClusterSettings,
        optional basic_auth: BasicAuthWrite,
        optional health_check: HealthCheckWrite,
    }

    #[serde(deny_unknown_fields)]
    BasicAuthWrite {
        optional realm: String,
        entries: Vec<BasicAuthEntryWrite>,
    }

    #[serde(deny_unknown_fields)]
    BasicAuthEntryWrite {
        username: String,
        secret_ref: SecretReference,
    }

    BackendCluster {
        backend_cluster_id: BackendClusterId,
        load_balancing: LoadBalancing,
        optional sticky_session: bool,
        optional https_redirect: HttpsRedirect,
        either proxy_protocol: ProxyProtocol,
        optional http2: bool,
        optional answers: BTreeMap<String, String>,
        optional limits: BackendClusterLimits,
        optional failure_handling: FailureHandling,
        optional udp: UdpBackendClusterSettings,
        optional basic_auth: BasicAuth,
        nullable health_check: HealthCheck,
        backend_count: u32,
        frontend_count: u32,
        unmapped_fields: Vec<String>,
        etag: Etag,
    }

    BasicAuth {
        optional realm: String,
        entries: Vec<BasicAuthEntry>,
        /// `None` when an entry has no salt: a digest of it could be guessed.
        nullable credentials_digest: Digest,
        /// Entries that no request can match. Sōzu accepts and stores them.
        malformed_entries: u32,
    }

    BasicAuthEntry {
        username: String,
        /// The secret that the connector proved to be the password. `None`: not proven.
        nullable secret_ref: SecretReference,
    }

    /// The whole object. `backend_id` and `address` must give the `backend_key` of the URL.
    #[serde(deny_unknown_fields)]
    BackendWrite {
        backend_id: BackendId,
        address: SocketAddress,
        optional weight: Ranged<0, 2147483647>,
        optional sticky_id: String,
        optional backup: bool,
        optional max_connections: u32,
    }

    Backend {
        backend_key: BackendKey,
        backend_cluster_id: BackendClusterId,
        transport: Transport,
        backend_id: BackendId,
        address: SocketAddress,
        optional weight: Ranged<0, 2147483647>,
        optional sticky_id: String,
        optional backup: bool,
        optional max_connections: u32,
        etag: Etag,
    }

    /// What goes with a backend cluster when it is deleted. Sōzu keeps one that shares a frontend
    /// with others, and then there is no such answer.
    DeletionEffects {
        backend_cluster_id: BackendClusterId,
        observed_at: Timestamp,
        frontends: Vec<FrontendEffect>,
        backends: Vec<BackendEffect>,
        /// Made by [`effects_digest`](crate::canonical::effects_digest).
        effects_digest: Digest,
    }

    FrontendEffect {
        frontend_id: FrontendId,
        key: RouteKey,
        etag: Etag,
    }

    BackendEffect {
        backend_key: BackendKey,
        backend_id: String,
        address: SocketAddress,
        etag: Etag,
    }
}

names! { TlsVerification, "TLS verification" {
    SystemRoots = "system_roots", CaCertificates = "ca_certificates", None = "none",
} }
names! { HealthCheckMode, "health check mode" { Http = "http", Tcp = "tcp", } }
names! { HealthCheckMethod, "health check method" { Get = "GET", Head = "HEAD", } }
names! { Algorithm, "load balancing algorithm" {
    RoundRobin = "round_robin", Random = "random", LeastLoaded = "least_loaded",
    PowerOfTwo = "power_of_two", Hrw = "hrw", Maglev = "maglev",
} }
names! { LoadMetric, "load metric" {
    Connections = "connections", Requests = "requests", ConnectionTime = "connection_time",
} }
names! { ShardMode, "shard mode" { Fallback = "fallback", Strict = "strict", } }
names! { OnError, "action on error" { Backoff = "backoff", MarkDown = "mark_down", } }
names! { Observe, "observed layer" { Connect = "connect", Layer4 = "layer4", Layer7 = "layer7", } }
names! { UdpAffinity, "UDP affinity" { SourceIp = "source_ip", SourceIpPort = "source_ip_port", } }
names! { UdpHealthMode, "UDP health mode" { Off = "off", TcpProbe = "tcp_probe", UdpProbe = "udp_probe", } }
names! { ProxyProtocol, "PROXY protocol" { Expect = "expect", Send = "send", Relay = "relay", } }
names! { Transport, "transport" { Tcp = "tcp", Unix = "unix", } }

// Certificates, limits and the whole state.

objects! {
    /// The certificate, its chain and its key come from the local secret.
    #[serde(deny_unknown_fields)]
    CertificateWrite {
        secret_ref: SecretReference,
        expected_fingerprint: Fingerprint,
        /// Overrides the names of the certificate.
        optional served_names: Vec<String>,
        optional expires_at_override: Timestamp,
    }

    /// Metadata only. No field ever holds a private key.
    Certificate {
        /// `None` when no HTTPS listener has this address any more.
        nullable listener_id: ListenerId,
        address: SocketAddress,
        fingerprint: Fingerprint,
        /// The secret that the connector proved to be this certificate with this chain.
        nullable secret_ref: SecretReference,
        served_names: Vec<String>,
        optional subject: String,
        optional issuer: String,
        not_before: Timestamp,
        not_after: Timestamp,
        optional chain_length: u32,
        workers: Vec<CertificateInWorker>,
    }

    CertificateInWorker {
        worker_id: u32,
        nullable present: bool,
    }

    Limit {
        limit_name: LimitName,
        readable: bool,
        /// The value that every worker has. `None`: they differ, or it cannot be read.
        nullable value: u64,
        workers: Vec<LimitInWorker>,
        optional ipv4_prefix: Ranged<0, 32>,
        optional ipv6_prefix: Ranged<0, 128>,
        runtime_only: True,
    }

    LimitInWorker {
        worker_id: u32,
        nullable value: u64,
    }

    Limits {
        observed_at: Timestamp,
        limits: Vec<Limit>,
    }

    #[serde(deny_unknown_fields)]
    LimitWrite {
        value: u32,
    }

    /// What a read could not give.
    Gap {
        code: GapCode,
        detail: String,
        optional resources: Vec<String>,
    }

    /// `None` means not given, and a gap says why. It never means empty.
    InstanceState {
        member: String,
        boot_id: BootId,
        sozu: SozuIdentity,
        observed_at: Timestamp,
        consistency: Consistency,
        /// Equal under one `incarnation`: no order that changes the state came in between.
        epoch: String,
        nullable listeners: Vec<Listener>,
        nullable frontends: Vec<Frontend>,
        nullable backend_clusters: Vec<BackendCluster>,
        nullable backends: Vec<Backend>,
        nullable certificates: Vec<Certificate>,
        nullable limits: Vec<Limit>,
        gaps: Vec<Gap>,
    }
}

names! { LimitName, "limit" {
    MaxConnectionsPerIp = "max-connections-per-ip",
    MaxConnectionsPerSubnet = "max-connections-per-subnet",
    /// It has no query verb.
    MaxConnectionAttempts = "max-connection-attempts",
} }
names! { GapCode, "gap" {
    FrontendArrivalOrder = "frontend-arrival-order",
    CertificateExpiryOverride = "certificate-expiry-override",
    CertificateInsertionOrder = "certificate-insertion-order",
    MaxConnectionAttempts = "max-connection-attempts",
    LoggingLevel = "logging-level",
    MetricsConfiguration = "metrics-configuration",
    WorkerListeners = "worker-listeners",
    ClusterlessFrontendsInWorkers = "clusterless-frontends-in-workers",
    CertificatesNotAuthorized = "certificates-not-authorized",
    /// A section waits for every worker, and one did not answer in time.
    WorkersNotAnswering = "workers-not-answering",
    ResponseTooLarge = "response-too-large",
    /// An object of Sōzu has an identifier that this API cannot hold, so its whole section is
    /// `None`: a list without it would say that it does not exist.
    ObjectsNotRepresentable = "objects-not-representable",
} }
names! { Consistency, "consistency" {
    /// No order that changes the state passed during the read.
    Stable = "stable",
    /// One did.
    Torn = "torn",
    /// A section could not be given, and is `None`.
    Partial = "partial",
} }

/// The constant `true` of the schemas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct True;

impl Serialize for True {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(true)
    }
}

impl<'de> Deserialize<'de> for True {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let is_true = bool::deserialize(deserializer)?;
        is_true
            .then_some(Self)
            .ok_or_else(|| D::Error::custom(Malformed("`true`")))
    }
}

// Metrics and events.

objects! {
    SingleMetric {
        kind: SingleMetricKind,
        value: i64,
    }

    Percentiles {
        kind: PercentilesKind,
        samples: u64,
        optional sum: u64,
        p50: u64,
        optional p90: u64,
        p99: u64,
        optional p99_9: u64,
        optional p99_99: u64,
        optional p99_999: u64,
        optional max: u64,
    }

    BackendClusterMetrics {
        backend_cluster_id: BackendClusterId,
        metrics: BTreeMap<String, MetricValue>,
        backends: Vec<BackendMetrics>,
    }

    BackendMetrics {
        backend_id: String,
        metrics: BTreeMap<String, MetricValue>,
    }

    Metrics {
        observed_at: Timestamp,
        main: BTreeMap<String, MetricValue>,
        workers: Vec<WorkerMetrics>,
        either next_page_token: String,
    }

    WorkerMetrics {
        worker_id: u32,
        result: WorkerResult,
        nullable metrics: BTreeMap<String, MetricValue>,
        optional backend_clusters: Vec<BackendClusterMetrics>,
    }

    /// The `data` of an `event: backend-state` message.
    BackendStateEvent {
        kind: BackendStateKind,
        worker_id: u32,
        nullable backend_cluster_id: BackendClusterId,
        nullable backend_id: String,
        nullable address: SocketAddress,
        optional tags: BTreeMap<String, Vec<String>>,
        sequence: u64,
        occurred_at: Timestamp,
    }

    /// The `data` of an `event: gap` message. After it, read the state.
    EventGap {
        reason: EventGapReason,
        nullable lost: u64,
        observed_at: Timestamp,
        action: EventGapAction,
    }
}

shapes! {
    MetricValue by "/kind" {
        "percentiles" => Percentiles(Percentiles),
        _ => Single(SingleMetric),
    }
}

names! { SingleMetricKind, "kind of metric" { Gauge = "gauge", Count = "count", TimeMs = "time_ms", } }
names! { PercentilesKind, "kind of metric" { Percentiles = "percentiles", } }
names! { WorkerResult, "result of a worker" { Ok = "ok", Failure = "failure", NoAnswer = "no_answer", } }
names! { BackendStateKind, "kind of event" {
    BackendDown = "backend_down", BackendUp = "backend_up",
    NoAvailableBackends = "no_available_backends",
    BackendClusterRecovered = "backend_cluster_recovered",
    HealthCheckHealthy = "health_check_healthy", HealthCheckUnhealthy = "health_check_unhealthy",
} }
names! { EventGapReason, "reason of a gap" {
    SequenceJump = "sequence_jump", SozuDisconnected = "sozu_disconnected",
    PublisherRestarted = "publisher_restarted", BufferOverflow = "buffer_overflow",
    ConnectorRestarted = "connector_restarted",
} }
names! { EventGapAction, "action after a gap" { RereadState = "reread_state", } }

// Operations and problems.

objects! {
    WorkerOutcome {
        worker_id: u32,
        result: WorkerResult,
        optional message: String,
    }

    /// What one order to Sōzu did.
    CommandOutcome {
        index: u32,
        verb: Verb,
        result: Outcome,
        applied: Applied,
        main_state: MainState,
        optional message: String,
        /// Empty when the main process refused the order before any worker.
        workers: Vec<WorkerOutcome>,
        /// How many did not answer in time. Sōzu gives their number, not their identifiers.
        workers_silent: u32,
        optional duration_ms: u64,
    }

    Operation {
        operation_id: OperationId,
        boot_id: BootId,
        /// The one that the connector saw just before the first order.
        incarnation: u64,
        idempotency_key: String,
        optional request_id: String,
        either desired_revision: String,
        nullable deadline: Timestamp,
        subject: String,
        action: String,
        resource: OperationResource,
        state: OperationState,
        nullable result: Outcome,
        /// Of the orders that left, the least certain one.
        nullable applied: Applied,
        nullable main_state: MainState,
        /// `false`: the object already was as asked, so no command left.
        nullable changed: bool,
        next_step: NextStep,
        created_at: Timestamp,
        nullable finished_at: Timestamp,
        commands: Vec<CommandOutcome>,
    }

    OperationResource {
        #[serde(rename = "type")]
        kind: InstanceResource,
        id: String,
    }

    /// RFC 9457.
    Problem {
        #[serde(rename = "type")]
        kind: String,
        title: String,
        status: Ranged<400, 599>,
        optional detail: String,
        optional instance: String,
        code: ProblemCode,
        request_id: String,
        retry: Retry,
        optional errors: Vec<FieldError>,
        /// A code of a [`Refusal`](crate::biscuit::Refusal).
        optional authorization_code: String,
        optional expected_id: String,
        optional operation: Operation,
    }

    Retry {
        allowed: bool,
        how: RetryHow,
        either after_seconds: Ranged<0, 3600>,
    }

    FieldError {
        /// RFC 6901, in the body.
        pointer: String,
        detail: String,
    }
}

names! { InstanceResource, "type of resource" {
    Instance = "instance", Listener = "listener", Frontend = "frontend",
    BackendCluster = "backend-cluster", Backend = "backend", Certificate = "certificate",
    Limit = "limit",
} }
names! {
    /// The verbs of the command socket that the connector may send to change something.
    Verb, "verb" {
        AddCluster = "AddCluster",
        RemoveCluster = "RemoveCluster",
        SetHealthCheck = "SetHealthCheck",
        SetProtectedHealthCheck = "SetProtectedHealthCheck",
        RemoveHealthCheck = "RemoveHealthCheck",
        AddHttpFrontend = "AddHttpFrontend",
        AddHttpsFrontend = "AddHttpsFrontend",
        AddHttpFrontendWithHeaderPredicates = "AddHttpFrontendWithHeaderPredicates",
        AddHttpsFrontendWithHeaderPredicates = "AddHttpsFrontendWithHeaderPredicates",
        AddHttpFrontendWithSilentClose = "AddHttpFrontendWithSilentClose",
        AddHttpsFrontendWithSilentClose = "AddHttpsFrontendWithSilentClose",
        AddHttpFrontendWithAnswer = "AddHttpFrontendWithAnswer",
        AddHttpsFrontendWithAnswer = "AddHttpsFrontendWithAnswer",
        AddHttpFrontendWithExtendedRedirect = "AddHttpFrontendWithExtendedRedirect",
        AddHttpsFrontendWithExtendedRedirect = "AddHttpsFrontendWithExtendedRedirect",
        AddHttpFrontendWithPriority = "AddHttpFrontendWithPriority",
        AddHttpsFrontendWithPriority = "AddHttpsFrontendWithPriority",
        ReplaceHttpFrontend = "ReplaceHttpFrontend",
        ReplaceHttpsFrontend = "ReplaceHttpsFrontend",
        RemoveHttpFrontend = "RemoveHttpFrontend",
        RemoveHttpsFrontend = "RemoveHttpsFrontend",
        RemoveHttpFrontendWithHeaderPredicates = "RemoveHttpFrontendWithHeaderPredicates",
        RemoveHttpsFrontendWithHeaderPredicates = "RemoveHttpsFrontendWithHeaderPredicates",
        AddTcpFrontend = "AddTcpFrontend",
        RemoveTcpFrontend = "RemoveTcpFrontend",
        AddUdpFrontend = "AddUdpFrontend",
        RemoveUdpFrontend = "RemoveUdpFrontend",
        AddBackend = "AddBackend",
        RemoveBackend = "RemoveBackend",
        AddCertificate = "AddCertificate",
        ReplaceCertificate = "ReplaceCertificate",
        RemoveCertificate = "RemoveCertificate",
        AddHttpListener = "AddHttpListener",
        AddHttpsListener = "AddHttpsListener",
        AddHttpsListenerWithClientAuth = "AddHttpsListenerWithClientAuth",
        AddTcpListener = "AddTcpListener",
        AddUdpListener = "AddUdpListener",
        UpdateHttpListener = "UpdateHttpListener",
        UpdateHttpsListener = "UpdateHttpsListener",
        UpdateHttpsListenerWithClientAuth = "UpdateHttpsListenerWithClientAuth",
        UpdateTcpListener = "UpdateTcpListener",
        UpdateUdpListener = "UpdateUdpListener",
        RemoveListener = "RemoveListener",
        ActivateListener = "ActivateListener",
        DeactivateListener = "DeactivateListener",
        SetMaxConnectionsPerIp = "SetMaxConnectionsPerIp",
        SetMaxConnectionsPerSubnet = "SetMaxConnectionsPerSubnet",
        SetMaxConnectionAttempts = "SetMaxConnectionAttempts",
        SoftStop = "SoftStop",
        HardStop = "HardStop",
        UpgradeMain = "UpgradeMain",
        UpgradeWorker = "UpgradeWorker",
        SaveState = "SaveState",
        LoadState = "LoadState",
        ReloadConfiguration = "ReloadConfiguration",
        CloseSessions = "CloseSessions",
    }
}
names! { Outcome, "outcome" {
    Ok = "ok",
    Failure = "failure",
    /// An order left and its end was not seen: neither a failure nor a success.
    Unknown = "unknown",
    /// No order left.
    NotSent = "not_sent",
} }
names! { Applied, "application by the workers" {
    AllWorkers = "all_workers", SomeWorkers = "some_workers", NoWorker = "no_worker",
    Unknown = "unknown",
} }
names! { MainState, "state of the main process" {
    Changed = "changed",
    Unchanged = "unchanged",
    /// No worker accepted the order, and Sōzu took it back.
    Reverted = "reverted",
    /// A worker refused or did not answer, and the main process keeps the order.
    Kept = "kept",
    Unknown = "unknown",
} }
names! { OperationState, "state of an operation" { Queued = "queued", Running = "running", Done = "done", } }
names! { NextStep, "next step" {
    Wait = "wait", None = "none", RetrySameKey = "retry_same_key", FixRequest = "fix_request",
    RereadState = "reread_state", Stop = "stop",
} }
names! { RetryHow, "way to retry" {
    Never = "never", SameKey = "same_key", AfterReread = "after_reread", NewRequest = "new_request",
} }
names! { ProblemCode, "problem" {
    InvalidRequest = "invalid-request",
    Unauthenticated = "unauthenticated",
    Forbidden = "forbidden",
    NotFound = "not-found",
    MethodNotAllowed = "method-not-allowed",
    AlreadyExists = "already-exists",
    PreconditionFailed = "precondition-failed",
    UnexpectedEffects = "unexpected-effects",
    ResourceInUse = "resource-in-use",
    UnmappedFields = "unmapped-fields",
    ListingChanged = "listing-changed",
    BodyTooLarge = "body-too-large",
    UnsupportedMediaType = "unsupported-media-type",
    RefusedBySozu = "refused-by-sozu",
    UnsupportedOperation = "unsupported-operation",
    UnsupportedCapability = "unsupported-capability",
    SecretUnavailable = "secret-unavailable",
    FingerprintMismatch = "fingerprint-mismatch",
    IdentifierMismatch = "identifier-mismatch",
    IdempotencyKeyReused = "idempotency-key-reused",
    IdempotencyKeyMissing = "idempotency-key-missing",
    IdempotencyInProgress = "idempotency-in-progress",
    TooManyRequests = "too-many-requests",
    QueueFull = "queue-full",
    InstanceUnreachable = "instance-unreachable",
    InstanceBusy = "instance-busy",
    WorkersDiverged = "workers-diverged",
    WorkersNotAnswering = "workers-not-answering",
    ResponseTooLarge = "response-too-large",
    /// What [`GapCode::ObjectsNotRepresentable`] is to the whole state, for a listing.
    ObjectsNotRepresentable = "objects-not-representable",
    UnknownOutcome = "unknown-outcome",
    DeadlineExceeded = "deadline-exceeded",
    AuthorizationUnavailable = "authorization-unavailable",
    PrivilegedDisabled = "privileged-disabled",
    EventsUnavailable = "events-unavailable",
    ShuttingDown = "shutting-down",
    InternalError = "internal-error",
} }

// The privileged scope and the revocation list.

objects! {
    #[serde(deny_unknown_fields)]
    MainLifecycle {
        command: MainCommand,
        expected_incarnation: u64,
    }

    #[serde(deny_unknown_fields)]
    WorkerUpgrade {
        command: WorkerCommand,
        worker_id: u32,
        expected_incarnation: u64,
    }

    #[serde(deny_unknown_fields)]
    StateExportRequest {
        target: LocalName,
    }

    #[serde(deny_unknown_fields)]
    StateImportRequest {
        source: LocalName,
        expected_sha256: Sha256Hex,
    }

    /// Always the configuration file that Sōzu runs with.
    #[serde(deny_unknown_fields)]
    ReloadRequest {
        expected_incarnation: u64,
    }

    #[serde(deny_unknown_fields)]
    SessionClosureRequest {
        backend_cluster_id: BackendClusterId,
        optional backend_key: BackendKey,
    }

    #[serde(deny_unknown_fields)]
    RevocationListWrite {
        list: SignedList,
    }

    RevocationListStatus {
        serial: u64,
        received_at: Timestamp,
        freshness: Freshness,
    }
}

shapes! {
    LifecycleRequest by "/command" {
        "upgrade_worker" => Worker(WorkerUpgrade),
        _ => Main(MainLifecycle),
    }
}

names! { MainCommand, "command" {
    SoftStop = "soft_stop", HardStop = "hard_stop", UpgradeMain = "upgrade_main",
} }
names! { WorkerCommand, "command" { UpgradeWorker = "upgrade_worker", } }
names! {
    /// The age of a revocation list. Writes need a fresh one.
    Freshness, "freshness" { Fresh = "fresh", Stale = "stale", }
}
