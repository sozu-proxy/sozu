//! Reads a field block (RFC 9113 §8) into a message: its head
//! ([`decode_head`]) or its trailers ([`decode_trailers`]).
//!
//! The block is decoded with the HPACK decoder of the connection, and each
//! field is checked before it is stored: HTTP/2 carries names and values of
//! any length and content, and what HTTP/1.1 cannot carry would let a peer
//! forge fields or a request for the next hop (CWE-93, CWE-444). The message
//! is framed as `kawa::h1` frames one, so that either converter can write it.
//!
//! Nothing is logged or counted. A [`FieldBlockError`] says why a block is
//! refused, and [`FieldBlockReport::rejected`] which fields were. A block is
//! decoded to its end even once refused, because the next blocks of the
//! connection refer to the entries it adds to the HPACK table (RFC 9113 §4.3).
//! What follows a refusal (RST_STREAM, GOAWAY) is up to the caller.

use std::{borrow::Cow, io::Write, str::from_utf8};

use super::{
    converter::is_connection_specific_header,
    hpack::{Decoder, DecoderError},
    parser::H2Error,
    settings::HEADER_FIELD_SIZE_OVERHEAD,
};
use crate::{
    field::{compare_no_case, is_tchar, trim_ows},
    h1::ParserCallbacks,
    repr::Slice,
    AsBuffer, Block, BodySize, Buffer, Flags, Kawa, Kind, Pair, ParsingPhase, StatusLine, Store,
    Version,
};

/// The size a field block may take once decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldBlockLimits {
    /// `SETTINGS_MAX_HEADER_LIST_SIZE`: the length of each name and value,
    /// plus [`HEADER_FIELD_SIZE_OVERHEAD`] per field (RFC 9113 §6.5.2).
    pub max_list_size: usize,
    /// The number of fields. Each cookie of a `cookie` field counts for one.
    pub max_fields: usize,
}

/// Why a field block is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldBlockError {
    /// The block does not decode (RFC 7541). It is an error of the
    /// connection, whose HPACK table is lost (RFC 9113 §4.3).
    Hpack(DecoderError),
    /// The list reached `size` bytes, more than
    /// [`FieldBlockLimits::max_list_size`].
    ListTooLarge { size: usize, max: usize },
    /// The block reached `count` fields, more than
    /// [`FieldBlockLimits::max_fields`].
    TooManyFields { count: usize, max: usize },
    /// A field is refused, for the reason in [`FieldBlockReport::rejected`],
    /// a pseudo-header is missing, or a trailer block does not end the stream.
    Malformed,
    /// The method is `CONNECT`.
    Connect,
    /// `:path` is neither in origin form nor, for an `OPTIONS`, `*`.
    InvalidPathForm,
    /// The request carries more than one `host`.
    SeveralHosts,
    /// `host` names another origin than `:authority` (RFC 9113 §8.3.1).
    HostNotAuthority,
    /// `:status` is 101, which HTTP/2 does not have (RFC 9113 §8.6).
    SwitchingProtocols,
    /// An interim response ends the stream (RFC 9113 §8.1).
    InterimEndsStream,
    /// The head ends the stream and declares a body of `length` bytes
    /// (RFC 9113 §8.1.1).
    MissingBody { length: usize },
}

impl FieldBlockError {
    /// The error to answer with.
    pub fn code(&self) -> H2Error {
        match self {
            FieldBlockError::Hpack(_) => H2Error::CompressionError,
            FieldBlockError::ListTooLarge { .. } | FieldBlockError::TooManyFields { .. } => {
                H2Error::EnhanceYourCalm
            }
            FieldBlockError::Malformed
            | FieldBlockError::Connect
            | FieldBlockError::InvalidPathForm
            | FieldBlockError::SeveralHosts
            | FieldBlockError::HostNotAuthority
            | FieldBlockError::SwitchingProtocols
            | FieldBlockError::InterimEndsStream
            | FieldBlockError::MissingBody { .. } => H2Error::ProtocolError,
        }
    }

    /// Whether the whole connection is in error, not only the stream.
    pub fn is_connection_error(&self) -> bool {
        matches!(self, FieldBlockError::Hpack(_))
    }
}

/// What a field block tells beside the message it is read into.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FieldBlockReport {
    /// Why fields were refused, in the order of the block. The block is refused
    /// with them.
    pub rejected: Vec<RejectReason>,
    /// The urgency and the incremental flag of the `priority` field of a
    /// request (RFC 9218), read even from a refused block. The last one wins.
    pub priority: Option<(u8, bool)>,
    /// A `content-length` was removed from a 1xx or a 204 response, which must
    /// not carry one (RFC 9110 §8.6).
    pub content_length_elided: bool,
}

/// Store the value of a request pseudo-header, or remember why it is refused.
/// `:authority` expands it by hand, because its refusal must also be known once
/// the block is decoded (see [`record_rejected_request`]).
macro_rules! store_or_reject {
    ($field:expr, $regular:expr, $kawa:expr, $value:expr, $invalid:expr, $rejected:expr) => {
        match store_pseudo_header(&$field, $regular, $kawa, &$value) {
            Ok(s) => $field = s,
            Err(reason) => {
                $rejected.push(reason);
                *$invalid = true;
            }
        }
    };
}

/// Returns true if the header name contains any uppercase ASCII letter (A-Z).
/// RFC 9113 section 8.2 requires all header field names to be lowercase in HTTP/2.
#[cfg(test)]
fn has_uppercase_ascii(name: &[u8]) -> bool {
    name.iter().any(|b| b.is_ascii_uppercase())
}

/// Returns true if the header name contains any byte that is not a valid
/// lowercase HTTP token character. In HTTP/2, field names must be lowercase
/// tokens (RFC 9113 §8.2, RFC 9110 §5.6.2). Non-token bytes — CTLs (`\r\n`),
/// space, and separators like `:` — flow verbatim through H1 serialization
/// and enable request smuggling (CWE-93, CWE-444).
fn has_invalid_name_byte(name: &[u8]) -> bool {
    name.iter().any(|&b| b.is_ascii_uppercase() || !is_tchar(b))
}

/// Returns true if the TE header has a value other than "trailers".
/// RFC 9113 section 8.2.2: the only acceptable value for TE in HTTP/2 is "trailers".
fn is_invalid_te_value(value: &[u8]) -> bool {
    !compare_no_case(value, b"trailers")
}

/// Strip the ``:port`` suffix (if any) from an ``authority``/``host`` value.
///
/// This does not validate that the remaining segment is a legal host — it is only
/// used for the RFC 9113 §8.3.1 equivalence check between a literal ``host``
/// header and the ``:authority`` pseudo-header when both are present.
fn strip_port(value: &[u8]) -> &[u8] {
    let in_len = value.len();
    // Do not strip port from IPv6 literals (e.g., [::1]:8080)
    if value.contains(&b'[') {
        // Bracketed IPv6: look for "]:port"
        let stripped = match value.iter().rposition(|&b| b == b']') {
            Some(bracket) => {
                if value.get(bracket + 1) == Some(&b':')
                    && bracket + 2 < value.len()
                    && value[bracket + 2..].iter().all(|b| b.is_ascii_digit())
                {
                    &value[..bracket + 1]
                } else {
                    value
                }
            }
            None => value,
        };
        // Stripping only ever removes a trailing `:port` suffix — the result
        // is a prefix of the input and never longer than what we started with.
        debug_assert!(
            stripped.len() <= in_len,
            "strip_port must not grow its input (IPv6 path)"
        );
        debug_assert!(
            stripped.as_ptr() == value.as_ptr(),
            "strip_port returns a prefix of value (shares its start)"
        );
        return stripped;
    }
    let stripped = match value.iter().rposition(|&b| b == b':') {
        Some(i) if i + 1 < value.len() && value[i + 1..].iter().all(|b| b.is_ascii_digit()) => {
            &value[..i]
        }
        _ => value,
    };
    // A stripped value is strictly shorter (we dropped at least `:` + 1 digit);
    // an unstripped value is byte-identical. Either way it is a prefix.
    debug_assert!(
        stripped.len() <= in_len,
        "strip_port must not grow its input"
    );
    debug_assert!(
        stripped.len() == in_len || stripped.len() + 2 <= in_len,
        "a real port strip removes at least a colon and one digit"
    );
    stripped
}

/// Case-insensitively compare a literal ``host`` header value to an
/// ``:authority`` pseudo-header value, respecting port semantics.
///
/// RFC 9113 §8.3.1: when both are present they must identify the same origin.
/// Per RFC 6454 §5, different explicit ports mean different origins.
/// When only one side carries a port (implicit default), compare hostnames only.
fn host_matches_authority(host: &[u8], authority: &[u8]) -> bool {
    // Fast path: exact case-insensitive match (covers identical port or both absent)
    if compare_no_case(host, authority) {
        return true;
    }
    // If both have explicit ports but differ, the origins differ.
    let host_stripped = strip_port(host);
    let auth_stripped = strip_port(authority);
    // strip_port only ever drops a trailing `:port` suffix, so the stripped
    // forms are no longer than their inputs; len inequality is the port flag.
    debug_assert!(
        host_stripped.len() <= host.len(),
        "stripped host cannot grow"
    );
    debug_assert!(
        auth_stripped.len() <= authority.len(),
        "stripped authority cannot grow"
    );
    let host_has_port = host_stripped.len() != host.len();
    let auth_has_port = auth_stripped.len() != authority.len();
    if host_has_port && auth_has_port {
        // Both have explicit ports but the full values differ → different origins.
        return false;
    }
    // One side has a port, the other doesn't (implicit default) → compare hostnames.
    compare_no_case(host_stripped, auth_stripped)
}

/// Like `has_invalid_value_byte` but also rejects HTAB (0x09), which is
/// allowed in regular header values (RFC 9110 §5.5) but not in pseudo-header
/// values that end up in the H1 request-line (RFC 9112 §3).
fn has_invalid_pseudo_value_byte(value: &[u8]) -> bool {
    value.iter().any(|&b| matches!(b, 0x00..=0x1F | 0x7F))
}

/// Returns true if the value contains any byte forbidden in HTTP field values
/// (RFC 9110 §5.5 + RFC 9113 §8.2.1): NUL, CR, LF, DEL, and other C0 controls.
/// HTAB (0x09) and visible ASCII (0x20..=0x7E) plus obs-text (0x80..=0xFF) are allowed.
///
/// Without this check, HPACK-decoded bytes containing `\r\n` flow verbatim through
/// kawa's H1 serializer and reach backends as injected headers — request smuggling
/// (CWE-93, CWE-444) on H2→H1 traffic.
#[cfg(test)]
fn has_invalid_value_byte(value: &[u8]) -> bool {
    value
        .iter()
        .any(|&b| matches!(b, 0x00..=0x08 | 0x0A..=0x1F | 0x7F))
}

/// Why a field is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// Header name contains an invalid byte (uppercase, CTL, separator, space).
    /// CWE-93 — turns into request smuggling once the H1 serializer emits the
    /// raw bytes on the wire.
    InvalidNameByte,
    /// Connection-specific header that MUST NOT appear in HTTP/2
    /// (RFC 9113 §8.2.2): `connection`, `proxy-connection`, `transfer-encoding`,
    /// `upgrade`, `keep-alive`.
    ConnectionSpecificHeader,
    /// `te` header with any value other than `trailers` (RFC 9113 §8.2.2).
    TeNotTrailers,
    /// CR or LF byte in a field value — request-smuggling vector
    /// (CWE-444). NUL is reported separately via `NulInValue`.
    CrlfInValue,
    /// NUL byte (0x00) in a field value. Distinct from CR/LF for triage:
    /// many smuggling toolchains pad with NULs first.
    NulInValue,
    /// Pseudo-header value contains a CTL or DEL byte that would corrupt the
    /// H1 request line (RFC 9112 §3 — pseudo values are stricter than regular
    /// field values: HTAB is also forbidden). Or a `host` that takes the place
    /// of `:authority` contains one, or has whitespace around it.
    OversizedPseudoValue,
    /// `:method` value contains a non-token byte (RFC 9110 §9 method = token).
    /// Distinct from name-byte rejection because the byte is in the *value*,
    /// not the name.
    InvalidMethod,
    /// `:method` is `CONNECT`. A message is not a tunnel: a CONNECT that
    /// follows RFC 9113 §8.5 (no `:scheme`, no `:path`) and one that carries
    /// them, which that section makes malformed, are refused alike.
    ConnectMethod,
    /// `:scheme` value is not exactly `http` or `https` (RFC 9113 §8.3.1).
    InvalidScheme,
    /// `:path` value contains a `#` (fragment, RFC 9112 §3.2) or a space (SP, outside
    /// the RFC 9113 §8.3.1 grammar and a splitter of the H1 request line).
    InvalidPath,
    /// `:status` value is not exactly three ASCII digits (RFC 9113 §8.3.2).
    InvalidStatus,
    /// Two `content-length` headers with disagreeing values, or a
    /// `transfer-encoding`/`content-length` conflict surfaced via the same
    /// validation hook.
    ClTeConflict,
    /// `content-length` value is missing, empty, or contains non-digit bytes —
    /// already disagrees with itself before any second header arrives.
    DuplicateCl,
    /// A pseudo-header arrived twice (`:method` after `:method`, etc. —
    /// RFC 9113 §8.3 requires uniqueness).
    DuplicatePseudo,
    /// A pseudo-header arrived AFTER a regular header (RFC 9113 §8.3 requires
    /// pseudos to precede all regular fields).
    PseudoAfterRegular,
    /// A `:`-prefixed name that is not one of the known request/response
    /// pseudo-headers (RFC 9113 §8.3 — no extension pseudos accepted here).
    UnknownPseudo,
    /// A pseudo-header arrived with a zero-length value (RFC 9113 §8.3.1
    /// forbids empty `:path`/`:method`/`:authority`/`:scheme`/`:status`).
    EmptyPseudo,
    /// The HPACK block's accounted size (name + value + the RFC 9113 §6.5.2
    /// 32-octet/field overhead) exceeded `SETTINGS_MAX_HEADER_LIST_SIZE` — the
    /// indexed-reference "header bomb" byte budget.
    HeaderListOverBudget,
    /// The block's materialized header-field count (cookie crumbs counted
    /// individually, RFC 9113 §8.2.3) exceeded [`FieldBlockLimits::max_fields`].
    TooManyHeaderFields,
}

/// Why the field `name: value` cannot be part of a message, if it cannot.
/// Order matters: a field has one reason, the first that holds.
fn classify_invalid_h2_header(name: &[u8], value: &[u8]) -> Option<RejectReason> {
    if name.is_empty() {
        // An empty name has no byte to point at: it is a name issue as well.
        return Some(RejectReason::InvalidNameByte);
    }
    if name[0] != b':' && has_invalid_name_byte(name) {
        return Some(RejectReason::InvalidNameByte);
    }
    if is_connection_specific_header(name) {
        return Some(RejectReason::ConnectionSpecificHeader);
    }
    if compare_no_case(name, b"te") && is_invalid_te_value(value) {
        return Some(RejectReason::TeNotTrailers);
    }
    if let Some(reason) = classify_invalid_value_byte(value) {
        return Some(reason);
    }
    None
}

/// Sub-classify which forbidden value byte caused a rejection. Distinguishes
/// NUL from CR/LF/other-CTL because the two have different threat profiles
/// (NUL → C string truncation, CR/LF → smuggling).
fn classify_invalid_value_byte(value: &[u8]) -> Option<RejectReason> {
    let mut saw_crlf = false;
    let mut saw_nul = false;
    for &b in value {
        match b {
            0x00 => saw_nul = true,
            0x0A | 0x0D => saw_crlf = true,
            0x01..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F => {
                return Some(RejectReason::CrlfInValue);
            }
            _ => {}
        }
    }
    // CR/LF takes precedence over NUL when both are present (more dangerous
    // smuggling vector), but the result is non-None iff at least one forbidden
    // byte was seen — never the other way around.
    let result = if saw_crlf {
        Some(RejectReason::CrlfInValue)
    } else if saw_nul {
        Some(RejectReason::NulInValue)
    } else {
        None
    };
    debug_assert!(
        result.is_some() == (saw_crlf || saw_nul),
        "classify must reject iff a CR/LF or NUL byte was observed"
    );
    debug_assert!(
        !(saw_crlf && result != Some(RejectReason::CrlfInValue)),
        "CR/LF must classify as CrlfInValue even when NUL is also present"
    );
    result
}

/// Whether [`classify_invalid_h2_header`] refuses the field.
#[cfg(test)]
fn is_invalid_h2_header(name: &[u8], value: &[u8]) -> bool {
    classify_invalid_h2_header(name, value).is_some()
}

/// Validate and set Content-Length, returning false if it conflicts with a prior value
/// (RFC 9110 §8.6: multiple disagreeing Content-Length values are malformed).
fn set_content_length(body_size: &mut BodySize, length: usize) -> bool {
    let before = *body_size;
    let accepted = match *body_size {
        BodySize::Length(existing) if existing != length => false,
        _ => {
            *body_size = BodySize::Length(length);
            true
        }
    };
    // On rejection the prior framing must be untouched; on acceptance the body
    // size must now equal the value we were asked to record (RFC 9110 §8.6
    // forbids a second, disagreeing Content-Length).
    debug_assert!(
        accepted || *body_size == before,
        "rejected content-length must leave body_size unchanged"
    );
    debug_assert!(
        !accepted || *body_size == BodySize::Length(length),
        "accepted content-length must set body_size to exactly Length(length)"
    );
    accepted
}

/// Leave in a refused request its method, its authority and its path, for the
/// access log of the caller, and put the message in error.
///
/// The stores are the `Store::Slice`s `store_pseudo_header` wrote into
/// `kawa.storage`, or `Store::Empty` for a pseudo-header that was absent or
/// refused: nothing is copied, and nothing is allocated. `uri` stays
/// `Store::Empty`, which tells a refused HTTP/2 request from an HTTP/1.1 one.
/// Every value stored here has passed `has_invalid_pseudo_value_byte` (and
/// `:method` `is_tchar`), so none carries a control byte into a log line.
///
/// The caller passes `Store::Empty` for an authority that was not validated.
/// `:method` and `:path` keep the first value stored, as `kawa::h1` leaves in a
/// refused request what it parsed.
///
/// The blocks already pushed are dropped: they are never forwarded.
fn record_rejected_request<T: AsBuffer>(
    kawa: &mut Kawa<T>,
    method: Store,
    authority: Store,
    path: Store,
) {
    debug_assert!(
        matches!(kawa.kind, Kind::Request),
        "only a request line is recorded for a rejected H2 field block"
    );
    kawa.blocks.clear();
    kawa.out.clear();
    kawa.detached.status_line = StatusLine::Request {
        version: Version::V20,
        method,
        uri: Store::Empty,
        authority,
        path,
    };
    kawa.parsing_phase
        .error("H2 request headers rejected".into());
    debug_assert!(
        kawa.is_error() && kawa.is_completed(),
        "a rejected H2 request front must be in error with nothing queued"
    );
}

/// Store a pseudo-header value into kawa storage.
///
/// Returns `Ok(Store::Slice)` on success, or `Err(RejectReason)` describing
/// which validity rule the pseudo violated.
///
/// Reasons:
/// - `DuplicatePseudo` — `dest` is already populated (RFC 9113 §8.3 uniqueness)
/// - `PseudoAfterRegular` — a regular header arrived first (RFC 9113 §8.3 ordering)
/// - `EmptyPseudo` — zero-length value (RFC 9113 §8.3.1 forbids empty pseudos)
/// - `OversizedPseudoValue` — CTL/DEL byte that would corrupt the H1 request
///   line. Empty values are rejected before storing because
///   `Store::Slice { len: 0 }` is NOT `Store::is_empty()`, so the presence
///   checks after the decode loop would silently accept a zero-length pseudo.
fn store_pseudo_header<T: AsBuffer>(
    dest: &Store,
    regular_headers: bool,
    kawa: &mut Kawa<T>,
    value: &[u8],
) -> Result<Store, RejectReason> {
    if !dest.is_empty() {
        return Err(RejectReason::DuplicatePseudo);
    }
    if regular_headers {
        return Err(RejectReason::PseudoAfterRegular);
    }
    if value.is_empty() {
        return Err(RejectReason::EmptyPseudo);
    }
    if has_invalid_pseudo_value_byte(value) {
        return Err(RejectReason::OversizedPseudoValue);
    }
    let start = kawa.storage.end as u32;
    let end_before = kawa.storage.end;
    if kawa.storage.write_all(value).is_err() {
        // Storage exhaustion: a pseudo whose bytes don't fit is oversized for
        // the buffer of the message.
        return Err(RejectReason::OversizedPseudoValue);
    }
    // A successful write_all is all-or-nothing: storage advanced by exactly the
    // value length, so the slice we are about to mint lies fully inside the
    // written region (start..end). Reaching here also means the value is
    // non-empty (the guard above rejected `value.is_empty()`).
    debug_assert_eq!(
        kawa.storage.end,
        end_before + value.len(),
        "pseudo store must advance storage.end by exactly value.len()"
    );
    debug_assert!(
        start as usize + value.len() <= kawa.storage.end,
        "pseudo slice must stay within the written storage region"
    );
    debug_assert!(
        !value.is_empty(),
        "empty pseudo value must already be rejected"
    );
    Ok(Store::Slice(Slice {
        start,
        len: value.len() as u32,
    }))
}

/// Store the `host` of a request without an `:authority`, whose place it takes.
///
/// It has to be what an `:authority` is (`store_pseudo_header`). Whitespace around
/// it is refused (RFC 9113 §8.2.1), as `host_matches_authority` does beside an
/// `:authority`, although it is removed from the value of any other field.
fn store_lone_host<T: AsBuffer>(kawa: &mut Kawa<T>, host: &[u8]) -> Result<Store, RejectReason> {
    if trim_ows(host).len() != host.len() {
        return Err(RejectReason::OversizedPseudoValue);
    }
    store_pseudo_header(&Store::Empty, false, kawa, host)
}

/// Whether a `content-length` field is stored among the blocks of `kawa`.
///
/// Read by `write_regular_header` alone, and only for a `content-length` whose
/// value is the body length already recorded: a linear scan paid by a message
/// that repeats the field, never by one that carries it once.
fn has_content_length<T: AsBuffer>(kawa: &Kawa<T>) -> bool {
    kawa.header(b"content-length").is_some()
}

/// Write a regular (non-pseudo) header into kawa storage and push a `Block::Header`.
///
/// The value is stored without its leading and trailing SP / HTAB
/// (`trim_ows`), the optional whitespace kawa's HTTP/1.1 parser already
/// strips around a field value (RFC 9112 §5). RFC 9113 §8.2.1 forbids that
/// whitespace in an HTTP/2 field value; stored raw, it would make a reader of
/// the message see `1 ` where the HTTP/1.1 parser and a next hop that trims see
/// `1`. Inner whitespace is kept, and a value made only of whitespace is stored
/// empty, as HTTP/1.1 stores it.
///
/// Also handles `content-length` validation: if the header is `content-length`, its
/// value is parsed and checked for consistency with any previously seen value.
/// A `content-length` that repeats the length of the one already stored is
/// accepted and not stored again (RFC 9110 §8.6), so a message never carries
/// the field twice.
///
/// Returns `Ok(())` on success, or `Err(RejectReason)` describing which validity
/// rule failed:
///
/// - `DuplicateCl` — `content-length` empty / non-digit / parse failure
/// - `ClTeConflict` — second `content-length` disagrees with the first one
/// - `OversizedPseudoValue` — kawa storage write failed (buffer exhausted)
fn write_regular_header<T: AsBuffer>(
    kawa: &mut Kawa<T>,
    key: &[u8],
    value: &[u8],
) -> Result<(), RejectReason> {
    let is_content_length = compare_no_case(key, b"content-length");
    if is_content_length {
        // RFC 9110 §8.6: Content-Length is 1*DIGIT. `usize::from_str` would
        // accept leading whitespace, a leading `+`, or trailing garbage — all
        // of which create a parser-divergence vector against backends. Require
        // every byte to be an ASCII digit before parsing. The value is judged
        // as it arrived, not trimmed: a padded Content-Length stays refused,
        // stricter than HTTP/1.1 and never forwarded.
        if value.is_empty() || !value.iter().all(|b| b.is_ascii_digit()) {
            return Err(RejectReason::DuplicateCl);
        }
        let Some(length) = from_utf8(value).ok().and_then(|v| v.parse::<usize>().ok()) else {
            return Err(RejectReason::DuplicateCl);
        };
        // RFC 9110 §8.6: a recipient may take a Content-Length repeated with
        // one value as that value once. A repeat of the field already stored
        // for this block is accepted and not stored again, so the message
        // carries one `Content-Length`, as it does on the HTTP/1.1 path, where
        // kawa elides the repeat. Stored twice, both lines reached an HTTP/1.1
        // backend, which may refuse a repeated Content-Length or read the pair
        // as a list. The stored field is looked up, not inferred from the body
        // size: a length with no field behind it stores this one, as before.
        if kawa.body_size == BodySize::Length(length) && has_content_length(kawa) {
            return Ok(());
        }
        if !set_content_length(&mut kawa.body_size, length) {
            return Err(RejectReason::ClTeConflict);
        }
        // Pair of the early return above: the field stored below is the one
        // the body is framed by.
        debug_assert_eq!(
            kawa.body_size,
            BodySize::Length(length),
            "a content-length about to be stored must be the body length"
        );
    }
    let stored = trim_ows(value);
    // Pair assertion: the stored value is a sub-slice of what arrived, and it
    // keeps no leading or trailing whitespace a predicate could trip on.
    debug_assert!(
        stored.len() <= value.len(),
        "trimming must never grow a field value"
    );
    debug_assert_eq!(
        trim_ows(stored).len(),
        stored.len(),
        "a stored field value must carry no leading or trailing SP / HTAB"
    );
    let len_key = key.len() as u32;
    let len_val = stored.len() as u32;
    let start = kawa.storage.end as u32;
    let end_before_val = kawa.storage.end;
    if kawa.storage.write_all(stored).is_err() {
        return Err(RejectReason::OversizedPseudoValue);
    }
    // All-or-nothing write_all: storage.end advanced by exactly the stored length.
    debug_assert_eq!(
        kawa.storage.end,
        end_before_val + stored.len(),
        "regular header value write must advance storage.end by the trimmed value length"
    );
    let val = Store::Slice(Slice {
        start,
        len: len_val,
    });
    let end_before_key = kawa.storage.end;
    if kawa.storage.write_all(key).is_err() {
        return Err(RejectReason::OversizedPseudoValue);
    }
    // The key was appended immediately after the value, so it starts at
    // `start + len_val` and the two slices tile [start, end) contiguously
    // with no gap and no overlap.
    debug_assert_eq!(
        kawa.storage.end,
        end_before_key + key.len(),
        "regular header key write must advance storage.end by key.len()"
    );
    debug_assert_eq!(
        end_before_key as u32,
        start + len_val,
        "key must begin exactly where the value ended (contiguous, no gap)"
    );
    let key = Store::Slice(Slice {
        start: start + len_val,
        len: len_key,
    });
    debug_assert!(
        (start + len_val + len_key) as usize <= kawa.storage.end,
        "key+val slices must stay within the written storage region"
    );
    kawa.push_block(Block::Header(Pair { key, val }));
    // Post-condition: however many times a block sends `content-length`, the
    // message stores it once.
    debug_assert!(
        !is_content_length
            || kawa
                .header_lines()
                .filter(|(key, _)| compare_no_case(key, b"content-length"))
                .count()
                == 1,
        "a stored content-length must be the only one"
    );
    Ok(())
}

/// Parse an RFC 9218 `priority` header value into (urgency, incremental).
///
/// The structured field format is: `u=N, i` or `u=N` or just `i`.
/// - `u=N`: urgency, integer 0-7 (default 3 per RFC 9218 section 4)
/// - `i`: incremental flag (default false)
///
/// Values outside the valid range are clamped (urgency to 0-7).
/// Malformed tokens are silently ignored, falling back to defaults.
///
/// The payload of a PRIORITY_UPDATE frame (RFC 9218 §7.1) has the same format.
pub fn parse_rfc9218_priority(value: &[u8]) -> (u8, bool) {
    let mut urgency: u8 = 3; // RFC 9218 §4: default urgency
    let mut incremental = false;

    for token in value.split(|&b| b == b',') {
        let token = trim_ows(token);
        if token.is_empty() {
            continue;
        }
        if token.len() >= 3 && token[0] == b'u' && token[1] == b'=' {
            // Parse `u=N` where N may be a multi-digit value (clamped to 0-7)
            let parsed = from_utf8(&token[2..])
                .ok()
                .and_then(|s| s.parse::<u8>().ok());
            if let Some(n) = parsed {
                urgency = n.min(7);
                // The `.min(7)` clamp is the only writer of `urgency` after
                // the default; it can never leave the RFC 9218 §4 range.
                debug_assert!(urgency <= 7, "clamped urgency must stay within 0..=7");
            }
        } else if token == b"i" || token == b"i=?1" {
            incremental = true;
        } else if token == b"i=?0" {
            incremental = false;
        }
    }

    // RFC 9218 §4: urgency is a 3-bit field (0..=7). The default (3) and the
    // clamped parse path are the only writers, so this always holds: a caller
    // may index one bucket per urgency with it.
    debug_assert!(
        urgency <= 7,
        "parse_rfc9218_priority must yield an urgency within the RFC 9218 range"
    );
    (urgency, incremental)
}

/// Run the HPACK decoder while tracking the cumulative decoded header-list size
/// against [`FieldBlockLimits::max_list_size`] (RFC 9113 §6.5.2 SETTINGS_MAX_HEADER_LIST_SIZE).
///
/// `per_header` is invoked for every successfully decoded `(name, value)` pair
/// that fits within the budget; it may set its `&mut bool` argument to mark the
/// stream as carrying invalid headers, in which case subsequent pairs are still
/// decoded (to keep HPACK dynamic-table state in sync) but skipped.
///
/// Returns the final value of the `invalid_headers` flag so the caller can
/// combine it with kind-specific validity checks (e.g. mandatory pseudo-headers).
fn decode_headers_with_budget<F>(
    decoder: &mut Decoder,
    input: &[u8],
    limits: FieldBlockLimits,
    rejected: &mut Vec<RejectReason>,
    mut per_header: F,
) -> Result<bool, FieldBlockError>
where
    F: FnMut(Cow<[u8]>, Cow<[u8]>, &mut bool, &mut usize, &mut Vec<RejectReason>),
{
    let FieldBlockLimits {
        max_list_size: max_decoded_bytes,
        max_fields: max_header_fields,
    } = limits;
    let mut invalid_headers = false;
    let mut budget_exceeded = false;
    let mut field_limit_exceeded = false;
    let mut field_count: usize = 0;
    let mut decoded_bytes: usize = 0;
    let decode_status = decoder.decode_with_cb(input, |k, v| {
        if invalid_headers || budget_exceeded || field_limit_exceeded {
            return;
        }
        let bytes_before = decoded_bytes;
        // RFC 9113 §6.5.2: the size accounted against SETTINGS_MAX_HEADER_LIST_SIZE
        // is the name + value octets PLUS a 32-octet per-field overhead. The
        // overhead is what bounds the field count under a fixed byte budget;
        // omitting it lets an HPACK indexed-reference bomb (thousands of 1-byte
        // indexed references) materialize ~33× more fields than the limit intends.
        decoded_bytes = decoded_bytes
            .saturating_add(k.len())
            .saturating_add(v.len())
            .saturating_add(HEADER_FIELD_SIZE_OVERHEAD);
        // The running header-list size only ever grows as pairs are admitted;
        // it must never shrink between callbacks (RFC 9113 §6.5.2 accounting).
        debug_assert!(
            decoded_bytes >= bytes_before,
            "decoded header-list size must be monotonic non-decreasing"
        );
        if decoded_bytes > max_decoded_bytes {
            budget_exceeded = true;
            return;
        }
        // We only reach per_header for pairs that fit the budget; the running
        // total stays at or below the negotiated MAX_HEADER_LIST_SIZE here.
        debug_assert!(
            decoded_bytes <= max_decoded_bytes,
            "admitted pairs must keep the running size within the budget"
        );
        // Cap the COUNT of materialized header fields (cf. nginx `max_headers`,
        // Apache `LimitRequestFields`): the bomb's real cost is one `Pair` of
        // per-entry bookkeeping per field, not the decoded byte size.
        field_count += 1;
        if field_count > max_header_fields {
            field_limit_exceeded = true;
            return;
        }
        if let Some(reason) = classify_invalid_h2_header(&k, &v) {
            rejected.push(reason);
            invalid_headers = true;
            return;
        }
        per_header(k, v, &mut invalid_headers, &mut field_count, rejected);
        // The cookie branch (RFC 9113 §8.2.3) expands one HPACK field into many
        // jar crumbs and bumps `field_count` for each crumb beyond the first
        // (the first crumb is already counted by the `field_count += 1` above,
        // so a cookie costs exactly N); re-check after the call so a crumb-packed
        // cookie header cannot blow past the cap.
        if field_count > max_header_fields {
            field_limit_exceeded = true;
        }
    });
    if let Err(error) = decode_status {
        return Err(FieldBlockError::Hpack(error));
    }
    // budget_exceeded is set exactly when the running total crossed the cap; if
    // it stayed clear the whole decode fit inside MAX_HEADER_LIST_SIZE.
    debug_assert!(
        budget_exceeded || decoded_bytes <= max_decoded_bytes,
        "a non-overflowing decode must end at or below the budget"
    );
    if budget_exceeded {
        rejected.push(RejectReason::HeaderListOverBudget);
        return Err(FieldBlockError::ListTooLarge {
            size: decoded_bytes,
            max: max_decoded_bytes,
        });
    }
    if field_limit_exceeded {
        rejected.push(RejectReason::TooManyHeaderFields);
        return Err(FieldBlockError::TooManyFields {
            count: field_count,
            max: max_header_fields,
        });
    }
    // Reaching the Ok branch means we neither errored nor overflowed the budget,
    // so the final accounted size is within the negotiated cap.
    debug_assert!(
        decoded_bytes <= max_decoded_bytes,
        "successful decode must report a header-list size within the budget"
    );
    Ok(invalid_headers)
}

/// Read the field block of a request or of a response into `kawa`, a message in
/// its initial phase, as its head.
///
/// `callbacks` is called once the block is accepted, before the message is
/// framed, as the parser of `kawa::h1` calls it. A message that goes on
/// (`end_stream` is false) with no `Content-Length` is chunked: the converter of
/// `kawa::h1` can then write its body, and its trailers.
///
/// A refused head leaves no block behind: its start line may never have been
/// set, and a converter has no way to write it. A refused request keeps its
/// method, its authority and its path in its start line, for an access log.
pub fn decode_head<T, C>(
    decoder: &mut Decoder,
    kawa: &mut Kawa<T>,
    input: &[u8],
    end_stream: bool,
    limits: FieldBlockLimits,
    callbacks: &mut C,
) -> (FieldBlockReport, Result<(), FieldBlockError>)
where
    T: AsBuffer,
    C: ParserCallbacks<T>,
{
    debug_assert!(kawa.is_initial(), "a message has one head");
    let mut report = FieldBlockReport::default();
    let status = read_head(
        decoder,
        kawa,
        input,
        end_stream,
        limits,
        callbacks,
        &mut report,
    );
    if status.is_err() {
        kawa.blocks.clear();
    }
    // Pair assertion: a refused field refuses its block, whatever the rest of
    // the block holds.
    debug_assert!(
        report.rejected.is_empty() || status.is_err(),
        "a head with a refused field must be refused"
    );
    (report, status)
}

fn read_head<T, C>(
    decoder: &mut Decoder,
    kawa: &mut Kawa<T>,
    input: &[u8],
    end_stream: bool,
    limits: FieldBlockLimits,
    callbacks: &mut C,
    report: &mut FieldBlockReport,
) -> Result<(), FieldBlockError>
where
    T: AsBuffer,
    C: ParserCallbacks<T>,
{
    let FieldBlockReport {
        rejected,
        priority,
        content_length_elided,
    } = report;
    kawa.push_block(Block::StatusLine);
    kawa.detached.status_line = match kawa.kind {
        Kind::Request => {
            let mut method = Store::Empty;
            let mut authority = Store::Empty;
            let mut path = Store::Empty;
            let mut scheme = Store::Empty;
            let mut regular_headers = false;
            let mut cookies_added = false;
            // RFC 9113 §8.3.1: a literal ``host`` header may appear, but if it
            // does it MUST identify the same origin as ``:authority``, or take
            // its place when there is none. We defer both to after the decode
            // loop and drop the literal header so the H1 serializer emits
            // exactly one ``Host:`` line from the authority.
            let mut host_value: Option<Vec<u8>> = None;
            let mut host_conflict = false;
            // Set when an `:authority` field was refused, including a second
            // one: the first value is then still stored, but a request naming
            // two authorities has no validated one. Read only on rejection,
            // by `record_rejected_request`'s caller.
            let mut authority_refused = false;
            let invalid_headers = decode_headers_with_budget(
                decoder,
                input,
                limits,
                rejected,
                |k, v, invalid_headers, field_count, rejected| {
                    if k.as_ref() == b":method" {
                        // RFC 9110 §9: method = token. Validate every byte is
                        // a tchar — spaces, delimiters, and CTLs in the method
                        // reach the H1 request line and can smuggle extra path
                        // segments or headers to backends.
                        if !v.iter().all(|&b| is_tchar(b)) {
                            rejected.push(RejectReason::InvalidMethod);
                            *invalid_headers = true;
                            return;
                        }
                        store_or_reject!(
                            method,
                            regular_headers,
                            kawa,
                            v,
                            invalid_headers,
                            rejected
                        );
                    } else if k.as_ref() == b":scheme" {
                        // RFC 9113 §8.3.1: the HPACK lowercase rule means a
                        // valid :scheme arrives exactly as "http" or "https".
                        // Anything else is a smuggling / SSRF vector.
                        if v.as_ref() != b"http" && v.as_ref() != b"https" {
                            rejected.push(RejectReason::InvalidScheme);
                            *invalid_headers = true;
                            return;
                        }
                        store_or_reject!(
                            scheme,
                            regular_headers,
                            kawa,
                            v,
                            invalid_headers,
                            rejected
                        );
                    } else if k.as_ref() == b":path" {
                        // RFC 9112 §3.2: fragment identifiers (`#`) are
                        // prohibited in request-targets. A space (SP) is
                        // too: RFC 9113 §8.3.1 makes `:path` an RFC 3986
                        // `path-absolute [ "?" query ]`, which has none, and
                        // the H1 converter copies `:path` verbatim between
                        // the two SPs of the backend request line. A backend
                        // that splits that line on whitespace would then
                        // serve `/private` for a `:path` of `/private ` that a
                        // proxy routed with its trailing space, past the rule
                        // that guards `/private`.
                        if v.iter().any(|&b| b == b'#' || b == b' ') {
                            rejected.push(RejectReason::InvalidPath);
                            *invalid_headers = true;
                            return;
                        }
                        store_or_reject!(path, regular_headers, kawa, v, invalid_headers, rejected);
                    } else if k.as_ref() == b":authority" {
                        // `store_or_reject!` expanded by hand: the refusal
                        // must also be remembered, see `authority_refused`.
                        match store_pseudo_header(&authority, regular_headers, kawa, &v) {
                            Ok(s) => authority = s,
                            Err(reason) => {
                                rejected.push(reason);
                                *invalid_headers = true;
                                authority_refused = true;
                            }
                        }
                    } else if k.starts_with(b":") {
                        rejected.push(RejectReason::UnknownPseudo);
                        *invalid_headers = true;
                    } else if compare_no_case(&k, b"cookie") {
                        regular_headers = true;
                        // RFC 9113 §8.2.3: When converting H2 to H1, multiple cookie
                        // header fields MUST be concatenated into a single octet string
                        // using "; " as separator. We store each cookie-pair in the
                        // detached jar (same as the H1 parser) so that:
                        //  1. H1BlockConverter emits a single "Cookie: k1=v1; k2=v2" header
                        //  2. H2BlockConverter re-encodes each as a separate HPACK header
                        //  3. the callback finds each cookie by its name
                        let mut first_crumb = true;
                        for cookie_pair in v.split(|&b| b == b';') {
                            let trimmed = trim_ows(cookie_pair);
                            if trimmed.is_empty() {
                                continue;
                            }
                            // Split on first '=' to separate cookie name and value
                            let (cookie_key, cookie_val) =
                                match trimmed.iter().position(|&b| b == b'=') {
                                    Some(eq_pos) => (&trimmed[..eq_pos], &trimmed[eq_pos + 1..]),
                                    None => (trimmed, &b""[..]),
                                };
                            // RFC 6265 §4.2.1 + RFC 9110 §5.5: cookie-name and
                            // cookie-value must not contain CTLs. Without this
                            // check, a crafted cookie can smuggle headers
                            // through kawa's H1 serializer. Validate BEFORE the
                            // field-count gate so a malformed crumb is still
                            // rejected as CrlfInValue/NulInValue rather than
                            // masked by the count cap.
                            if let Some(reason) = classify_invalid_value_byte(cookie_key)
                                .or_else(|| classify_invalid_value_byte(cookie_val))
                            {
                                rejected.push(reason);
                                *invalid_headers = true;
                                return;
                            }
                            // RFC 9113 §8.2.3 lets one HPACK cookie field expand
                            // into many crumbs, each materialized as a jar Pair.
                            // Count every crumb against the field cap and bail the
                            // moment it is crossed — BEFORE materializing the
                            // over-cap crumb (storage + jar Pair), so a crumb-packed
                            // cookie cannot amplify allocation (cf. Apache
                            // CVE-2026-49975 counting crumbs against
                            // LimitRequestFields). The outer `field_count += 1` in
                            // `decode_headers_with_budget` already counted the first
                            // crumb of this cookie HPACK field, so only crumbs 2..N
                            // add here — a cookie costs exactly N, not N+1.
                            if first_crumb {
                                first_crumb = false;
                            } else {
                                *field_count += 1;
                                if *field_count > limits.max_fields {
                                    return;
                                }
                            }
                            let key_start = kawa.storage.end as u32;
                            if kawa.storage.write_all(cookie_key).is_err() {
                                rejected.push(RejectReason::OversizedPseudoValue);
                                *invalid_headers = true;
                                return;
                            }
                            let key_len = cookie_key.len() as u32;
                            let val_start = kawa.storage.end as u32;
                            if kawa.storage.write_all(cookie_val).is_err() {
                                rejected.push(RejectReason::OversizedPseudoValue);
                                *invalid_headers = true;
                                return;
                            }
                            let val_len = cookie_val.len() as u32;
                            if !cookies_added {
                                kawa.push_block(Block::Cookies);
                                cookies_added = true;
                            }
                            kawa.detached.jar.push_back(Pair {
                                key: Store::Slice(Slice {
                                    start: key_start,
                                    len: key_len,
                                }),
                                val: Store::Slice(Slice {
                                    start: val_start,
                                    len: val_len,
                                }),
                            });
                        }
                    } else if compare_no_case(&k, b"host") {
                        // RFC 9113 §8.3.1: a literal ``host`` header is tolerated
                        // but only if it matches ``:authority``, when there is
                        // one. We buffer the value here and reconcile after the
                        // decode loop — at which point authority is known
                        // regardless of order.
                        regular_headers = true;
                        if let Some(reason) = classify_invalid_value_byte(&v) {
                            rejected.push(reason);
                            *invalid_headers = true;
                            return;
                        }
                        match host_value {
                            Some(ref existing) if existing.as_slice() != v.as_ref() => {
                                // Multiple disagreeing `host` headers are
                                // malformed (RFC 9110 §7.2 / §5.3.1) — reject.
                                host_conflict = true;
                            }
                            Some(_) => {
                                // Duplicate identical `host:` headers are
                                // also malformed per RFC 9110 §7.2 ("a
                                // server MUST respond with a 400
                                // (Bad Request) status code to any HTTP/1.1
                                // request message that lacks a Host header
                                // field and to any request message that
                                // contains more than one Host header field
                                // value or has any Host header field value
                                // that is not a valid URI authority"). The
                                // identical-value short-circuit was lenient
                                // because two equal `host` values produce
                                // the same wire shape after normalisation,
                                // but the spec is strict on COUNT not on
                                // VALUE. Reject so request smuggling that
                                // relies on duplicate headers cannot hide
                                // behind value equality.
                                host_conflict = true;
                            }
                            None => host_value = Some(v.to_vec()),
                        }
                    } else {
                        regular_headers = true;
                        if let Err(reason) = write_regular_header(kawa, &k, &v) {
                            rejected.push(reason);
                            *invalid_headers = true;
                            return;
                        }
                        if compare_no_case(&k, b"priority") {
                            *priority = Some(parse_rfc9218_priority(&v));
                        }
                    }
                },
            );
            // Every refusal below breaks out of this block instead of
            // returning, so the one exit after it can record what was decoded
            // for the access log (`record_rejected_request`).
            let rejection: Option<FieldBlockError> = 'validate: {
                let invalid_headers = match invalid_headers {
                    Ok(invalid) => invalid,
                    Err(error) => break 'validate Some(error),
                };
                // RFC 9113 §8.5: a CONNECT request carries neither `:scheme`
                // nor `:path`. One that did passed the presence gate below as
                // an ordinary request and reached an HTTP/1.1 backend as
                // `CONNECT / HTTP/1.1`, its answer relayed as an ordinary
                // response. A message is not a tunnel, so every CONNECT is
                // refused here, the well-formed one included. Compared without
                // case. The refusal waits for the whole block, so that the
                // request keeps the authority and the path it carried, and a
                // block already refused for another field keeps that reason
                // alone.
                if !invalid_headers
                    && method
                        .data_opt(kawa.storage.buffer())
                        .is_some_and(|method| compare_no_case(method, b"CONNECT"))
                {
                    rejected.push(RejectReason::ConnectMethod);
                    break 'validate Some(FieldBlockError::Connect);
                }
                // Post-decode :path form validation (deferred because :method may
                // arrive after :path in HPACK — RFC 9113 does not mandate ordering).
                // RFC 9112 §3.2 / RFC 9113 §8.3.1: for http/https URIs we accept
                // origin-form (starts with `/`) and — only when the method is
                // OPTIONS — asterisk-form (`*`).
                if let Some(path_data) = path.data_opt(kawa.storage.buffer()) {
                    let is_asterisk = path_data == b"*";
                    let starts_with_slash = path_data.first() == Some(&b'/');
                    let method_is_options = method
                        .data_opt(kawa.storage.buffer())
                        .is_some_and(|m| m == b"OPTIONS");
                    if !(starts_with_slash || (is_asterisk && method_is_options)) {
                        break 'validate Some(FieldBlockError::InvalidPathForm);
                    }
                }
                // RFC 9113 §8.3.1 requires `:method`, `:scheme` and `:path` to be present
                // and non-empty. `:authority` may be absent, for `host` to take its place
                // below: a request with neither goes nowhere, and is refused as its
                // HTTP/1.1 counterpart is.
                // Note: Store::is_empty() only matches Store::Empty — a pseudo-header stored
                // with an empty value yields Store::Slice { len: 0 } which is_empty() misses.
                // HPACK never produces zero-length pseudo-header values for valid requests, so
                // is_empty() is sufficient here; store_pseudo_header already rejects duplicates.
                // Note: a CONNECT request (RFC 9113 §8.5) carries only :method and
                // :authority, but every CONNECT was refused above
                // (`RejectReason::ConnectMethod`) and never reaches this gate.
                if invalid_headers
                    || method.is_empty()
                    || (authority.is_empty() && host_value.is_none())
                    || path.is_empty()
                    || scheme.is_empty()
                {
                    break 'validate Some(FieldBlockError::Malformed);
                }
                // RFC 9113 §8.3.1: if a literal ``host`` header appears, it must
                // match ``:authority`` (modulo optional port) and be deduplicated
                // so the H1 serializer emits exactly one ``Host:`` line. Mismatches
                // are request-smuggling vectors and are rejected as PROTOCOL_ERROR.
                if host_conflict {
                    break 'validate Some(FieldBlockError::SeveralHosts);
                }
                match (&host_value, authority.data_opt(kawa.storage.buffer())) {
                    // Match — drop it. kawa's H1 serializer emits Host: from
                    // :authority on its own.
                    (Some(host), Some(authority)) if host_matches_authority(host, authority) => {}
                    (Some(_), Some(_)) => {
                        break 'validate Some(FieldBlockError::HostNotAuthority);
                    }
                    // An intermediary that makes its request from an HTTP/1.1 one
                    // in origin form leaves `:authority` out and forwards `Host`:
                    // RFC 7540 §8.1.2.3 asked for it, and HAProxy does so. `host`
                    // is then the authority, held to all that is asked of
                    // `:authority`. Last of the checks, so that a refused request
                    // never logs it.
                    (Some(host), None) => match store_lone_host(kawa, host) {
                        Ok(host) => authority = host,
                        Err(reason) => {
                            rejected.push(reason);
                            break 'validate Some(FieldBlockError::Malformed);
                        }
                    },
                    (None, _) => {}
                }
                None
            };
            if let Some(error) = rejection {
                // The authority is logged only if it was validated: refused
                // (a second `:authority` included) or disputed by a `host`
                // field, it is not, whatever made the request fail first.
                let origin_disputed = authority_refused
                    || host_conflict
                    || host_value.as_deref().is_some_and(|host| {
                        !host_matches_authority(
                            host,
                            authority.data_opt(kawa.storage.buffer()).unwrap_or(&[]),
                        )
                    });
                let authority = if origin_disputed {
                    Store::Empty
                } else {
                    authority
                };
                record_rejected_request(kawa, method, authority, path);
                return Err(error);
            }
            // The three mandatory request pseudo-headers passed the presence gate
            // above (RFC 9113 §8.3.1), and the authority came from `:authority` or
            // from `host`; none may be Store::Empty at this point.
            // `store_pseudo_header` already enforced uniqueness and the
            // pseudo-before-regular ordering, so a populated quartet here is the
            // proof the request line is well-formed before we mint it.
            debug_assert!(
                !method.is_empty()
                    && !authority.is_empty()
                    && !path.is_empty()
                    && !scheme.is_empty(),
                "a request must have a method, an authority, a path and a scheme after validation"
            );
            StatusLine::Request {
                version: Version::V20,
                method,
                uri: path.clone(),
                authority,
                path,
            }
        }
        Kind::Response => {
            let mut code = 0;
            let mut status = Store::Empty;
            let mut regular_headers = false;
            let invalid_headers = decode_headers_with_budget(
                decoder,
                input,
                limits,
                rejected,
                |k, v, invalid_headers, _field_count, rejected| {
                    if k.as_ref() == b":status" {
                        // RFC 9113 §8.3.2 / RFC 9110 §15: :status is exactly
                        // three ASCII digits. `u16::from_str` would accept
                        // `+200`, ` 200`, `00200` etc., all of which diverge
                        // from the backend's H1 parser.
                        if v.len() != 3 || !v.iter().all(|b| b.is_ascii_digit()) {
                            rejected.push(RejectReason::InvalidStatus);
                            *invalid_headers = true;
                            return;
                        }
                        match store_pseudo_header(&status, regular_headers, kawa, &v) {
                            Ok(s) => {
                                status = s;
                                // The three-digit ASCII guard above proves each
                                // byte is in b'0'..=b'9', so this hand-rolled
                                // base-10 decode lands in 0..=999 with no
                                // overflow of the u16 accumulator.
                                debug_assert!(
                                    v.len() == 3 && v.iter().all(|b| b.is_ascii_digit()),
                                    ":status reaching the decode must be three ASCII digits"
                                );
                                code = (v[0] - b'0') as u16 * 100
                                    + (v[1] - b'0') as u16 * 10
                                    + (v[2] - b'0') as u16;
                                debug_assert!(
                                    code <= 999,
                                    "decoded :status code must be in 0..=999"
                                );
                            }
                            Err(reason) => {
                                rejected.push(reason);
                                *invalid_headers = true;
                            }
                        }
                    } else if k.starts_with(b":") {
                        rejected.push(RejectReason::UnknownPseudo);
                        *invalid_headers = true;
                    } else {
                        regular_headers = true;
                        if let Err(reason) = write_regular_header(kawa, &k, &v) {
                            rejected.push(reason);
                            *invalid_headers = true;
                        }
                    }
                },
            );
            if invalid_headers? || status.is_empty() {
                return Err(FieldBlockError::Malformed);
            }
            // RFC 9113 §8.6: HTTP/2 removes support for the 101 (Switching
            // Protocols) status code, so a response carrying it is malformed
            // (§8.1.1), rather than an upgrade an HTTP/1.1 client would attempt.
            if code == 101 {
                rejected.push(RejectReason::InvalidStatus);
                return Err(FieldBlockError::SwitchingProtocols);
            }
            // RFC 9113 §8.1: a HEADERS frame with END_STREAM that carries an
            // informational status is malformed. Forwarded, it left the client
            // waiting for a response the backend had already given up on.
            if end_stream && (100..200).contains(&code) {
                rejected.push(RejectReason::InvalidStatus);
                return Err(FieldBlockError::InterimEndsStream);
            }
            // Past the validity gate, :status was exactly three ASCII digits
            // (the in-loop guard rejected anything else), so the decimal `code`
            // is in 0..=999 and `status` is a stored, non-empty slice. A code
            // under 100 has no meaning, but its digits are those of a status:
            // what to make of it is up to the caller.
            debug_assert!(
                code <= 999,
                "response :status code must be a three-digit value"
            );
            debug_assert!(
                !status.is_empty(),
                "validated response must carry a non-empty :status pseudo"
            );
            StatusLine::Response {
                version: Version::V20,
                code,
                status,
                reason: Store::Static(b"FromH2"),
            }
        }
    };

    // everything has been parsed
    kawa.storage.head = kawa.storage.end;

    callbacks.on_headers(kawa);

    // A response with no content by definition (RFC 9110 §6.4.1): a 1xx, a
    // 204, a 304, or a response to HEAD, which the callback, that knows the
    // request, has already marked `Terminated`.
    let (interim, no_content_length_allowed) = match kawa.detached.status_line {
        StatusLine::Response { code, .. } if matches!(kawa.kind, Kind::Response) => (
            (100..200).contains(&code),
            (100..200).contains(&code) || code == 204,
        ),
        _ => (false, false),
    };
    let no_content = matches!(kawa.kind, Kind::Response)
        && (no_content_length_allowed
            || kawa.parsing_phase == ParsingPhase::Terminated
            || matches!(
                kawa.detached.status_line,
                StatusLine::Response { code: 304, .. }
            ));
    // RFC 9110 §8.6: a server MUST NOT send Content-Length in a 1xx or a 204
    // response, so a backend's is removed; a 304 or a response to HEAD keeps
    // it, as it states the length of the selected representation.
    if no_content_length_allowed {
        let buffer = kawa.storage.buffer();
        for block in kawa.blocks.iter_mut() {
            match block {
                Block::Header(pair)
                    if pair
                        .key
                        .data_opt(buffer)
                        .is_some_and(|key| compare_no_case(key, b"content-length")) =>
                {
                    pair.elide();
                    *content_length_elided = true;
                }
                _ => {}
            }
        }
        kawa.body_size = BodySize::Empty;
    }

    if end_stream {
        // RFC 9113 §8.1.1: when END_STREAM is set on HEADERS, no DATA frames
        // follow, so the payload length is 0. A non-zero Content-Length is a
        // stream error (PROTOCOL_ERROR). A response with no content is
        // excluded, as RFC 9113 §8.1.1 lets it carry a non-zero one: on a 304
        // or a response to HEAD, Content-Length states the length of the
        // selected representation (RFC 9110 §8.6) and is forwarded. A 1xx or a
        // 204 has none left (removed above).
        match kawa.body_size {
            BodySize::Length(length) if length > 0 && !no_content => {
                return Err(FieldBlockError::MissingBody { length });
            }
            _ => {}
        }
        if let BodySize::Empty = kawa.body_size {
            // RFC 9110 §8.6: Do not inject Content-Length: 0 into a response
            // with no content: a 1xx or a 204 MUST NOT carry the field, and on
            // a 304 or a response to HEAD it would state that the selected
            // representation is empty. Only inject for requests and other
            // responses.
            if !no_content {
                kawa.body_size = BodySize::Length(0);
                kawa.push_block(Block::Header(Pair {
                    key: Store::Static(b"Content-Length"),
                    val: Store::Static(b"0"),
                }));
            }
        }
    }

    // If body will follow (!end_stream) and no Content-Length was declared,
    // inject Transfer-Encoding: chunked so the H1 backend can frame the body.
    // The H2 converter filters this header (connection-specific per RFC 9113 §8.2.2).
    //
    // Note on H2→H1 trailers (RFC 9110 §6.5): when the H2 peer declares a
    // Content-Length (`body_size == BodySize::Length(_)`) and later sends a
    // trailer HEADERS frame, the H1 backend cannot receive those trailers —
    // HTTP/1.1 only carries trailers with chunked transfer-coding. In that
    // case the caller must drop them before an H1 converter reads them (no
    // Transfer-Encoding can be retro-fitted once the request line and headers
    // have already gone out on the wire). Peers that require trailer delivery
    // should omit Content-Length; the branch below then upgrades the framing to
    // chunked, and `H2BlockConverter` passes the trailer block through intact.
    //
    // A response with no content gains no framing at all: its head is the
    // whole H1 message (RFC 9112 §6.3 rule 1), and a server MUST NOT send
    // Transfer-Encoding in a 1xx or a 204 (RFC 9112 §6.1).
    if !end_stream && kawa.body_size == BodySize::Empty && !no_content {
        kawa.body_size = BodySize::Chunked;
        kawa.push_block(Block::Header(Pair {
            key: Store::Static(b"Transfer-Encoding"),
            val: Store::Static(b"chunked"),
        }));
    }

    kawa.push_block(Block::Flags(Flags {
        end_body: end_stream,
        end_chunk: false,
        end_header: true,
        end_stream,
    }));

    if !end_stream && no_content {
        // A 1xx is interim: like kawa's H1 parser, it is complete at its
        // head, and the final response follows on the same stream
        // (RFC 9113 §8.1), once the caller has reset the message.
        //
        // A 204, a 304 or a response to HEAD whose HEADERS frame lacks
        // END_STREAM is not complete yet: the stream stays open until the
        // backend ends it, with an empty DATA frame or a trailer section
        // (RFC 9113 §5.1, §8.1), and its END_STREAM is what the client
        // receives. Released at its head, the backend stream would be reset
        // with frames still in flight on it, and an H2 client stream would
        // never see END_STREAM.
        kawa.parsing_phase = if interim {
            ParsingPhase::Terminated
        } else {
            ParsingPhase::Body
        };
        return Ok(());
    }

    // A message that ends its stream here is complete, whatever framing it
    // declares: a 204 declares none, and the `Content-Length` of a 304 or of a
    // response to HEAD describes a body that never comes. Read from its
    // framing, the phase waited for that body: an H1 client got no further
    // response on its connection, and the stream of an H2 client was reset
    // when the backend closed.
    if end_stream || kawa.parsing_phase == ParsingPhase::Terminated {
        kawa.parsing_phase = ParsingPhase::Terminated;
        return Ok(());
    }

    // A stream that still expects a body (`!end_stream`) must have had its
    // framing resolved to a concrete length or chunked encoding above — the
    // `BodySize::Empty` upgrade-to-chunked branch guarantees we never enter the
    // phase mapping with an unframed body when more bytes are coming.
    debug_assert!(
        kawa.body_size != BodySize::Empty,
        "a continuing stream must have a resolved body framing before phasing"
    );
    kawa.parsing_phase = match kawa.body_size {
        BodySize::Chunked => ParsingPhase::Chunks { first: true },
        // An empty body does not end the stream: like the 204 above, the
        // response waits for the backend's END_STREAM, or an H2 client stream,
        // retired once this head has left, would never see its own. A request
        // is not retired there: its END_STREAM still goes out behind its head.
        BodySize::Length(0) if kawa.kind == Kind::Request => ParsingPhase::Terminated,
        BodySize::Length(_) => ParsingPhase::Body,
        BodySize::Empty => ParsingPhase::Chunks { first: true },
    };
    // The phase we just selected must be consistent with the framing: a
    // length-framed body lands in Body/Terminated, never mid-chunk.
    debug_assert!(
        !matches!(kawa.body_size, BodySize::Length(n) if n > 0)
            || kawa.parsing_phase == ParsingPhase::Body,
        "a non-empty Content-Length body must transition to ParsingPhase::Body"
    );
    Ok(())
}

/// Keep `bytes` in `storage` when it has room for all of them, or in an
/// allocation of their own.
///
/// [`FieldBlockLimits::max_list_size`] bounds what is kept that way.
fn store_or_own<T: AsBuffer>(storage: &mut Buffer<T>, bytes: &[u8]) -> Store {
    let start = storage.end;
    // Asked before the write, which would leave the bytes that fit behind.
    if bytes.len() > storage.available_space() || storage.write_all(bytes).is_err() {
        return Store::from_slice(bytes);
    }
    debug_assert_eq!(
        storage.end,
        start + bytes.len(),
        "a store must advance the end of the buffer by what it keeps"
    );
    Store::Slice(Slice {
        start: start as u32,
        len: bytes.len() as u32,
    })
}

/// Read the field block that follows the body of `kawa` as its trailers.
///
/// `elide` is asked for each valid field, by its name in lower case and by its
/// value as it would be kept, whether to leave it out of the message: a trailer
/// must not carry a field that routes, authenticates or frames the message (RFC
/// 9110 §6.5.1), and which ones the caller handles in a head is its business. A
/// field left out still counts against `limits`, and the fields HTTP/2 forbids
/// (RFC 9113 §8.2.2) are refused before `elide` is asked.
///
/// The fields are kept for a message framed by `Content-Length` too. HTTP/1.1
/// carries trailers only with the chunked coding (RFC 9112 §7.1), so the caller
/// drops them before it writes such a message with the converter of
/// `kawa::h1`.
pub fn decode_trailers<T, F>(
    decoder: &mut Decoder,
    kawa: &mut Kawa<T>,
    input: &[u8],
    end_stream: bool,
    limits: FieldBlockLimits,
    mut elide: F,
) -> (FieldBlockReport, Result<(), FieldBlockError>)
where
    T: AsBuffer,
    F: FnMut(Kind, &[u8], &[u8]) -> bool,
{
    let mut report = FieldBlockReport::default();
    let status = read_trailers(
        decoder,
        kawa,
        input,
        end_stream,
        limits,
        &mut elide,
        &mut report.rejected,
    );
    debug_assert!(
        report.rejected.is_empty() || status.is_err(),
        "a trailer block with a refused field must be refused"
    );
    (report, status)
}

fn read_trailers<T, F>(
    decoder: &mut Decoder,
    kawa: &mut Kawa<T>,
    input: &[u8],
    end_stream: bool,
    limits: FieldBlockLimits,
    elide: &mut F,
    rejected: &mut Vec<RejectReason>,
) -> Result<(), FieldBlockError>
where
    T: AsBuffer,
    F: FnMut(Kind, &[u8], &[u8]) -> bool,
{
    let FieldBlockLimits {
        max_list_size: max_decoded,
        max_fields: max_header_fields,
    } = limits;
    // Where the trailer fields start, for the end-of-body marker queued in
    // front of them once the block is accepted.
    let first_trailer_block = kawa.blocks.len();
    // A trailer block ends the stream (RFC 9113 §8.1). One that does not is
    // refused below, once decoded: the refusal costs the stream only, and the
    // connection's later blocks refer to the entries this one adds to the
    // HPACK table (RFC 9113 §4.3).
    let mut invalid_trailers = !end_stream;
    let mut budget_exceeded = false;
    let mut field_limit_exceeded = false;
    let mut field_count: usize = 0;
    let mut decoded_bytes: usize = 0;
    let decode_status = decoder.decode_with_cb(input, |k, v| {
        if invalid_trailers || budget_exceeded || field_limit_exceeded {
            return;
        }
        let bytes_before = decoded_bytes;
        // RFC 9113 §6.5.2: count name + value octets plus the 32-octet
        // per-field overhead, matching the HEADERS path.
        decoded_bytes = decoded_bytes
            .saturating_add(k.len())
            .saturating_add(v.len())
            .saturating_add(HEADER_FIELD_SIZE_OVERHEAD);
        debug_assert!(
            decoded_bytes >= bytes_before,
            "decoded trailer size must be monotonic non-decreasing"
        );
        if decoded_bytes > max_decoded {
            budget_exceeded = true;
            return;
        }
        // Admitted trailers keep the running total within the budget.
        debug_assert!(
            decoded_bytes <= max_decoded,
            "admitted trailers must stay within the trailer budget"
        );
        field_count += 1;
        if field_count > max_header_fields {
            field_limit_exceeded = true;
            return;
        }
        // RFC 9113 §8.1: Trailers MUST NOT contain pseudo-header fields.
        if k.starts_with(b":") {
            rejected.push(RejectReason::UnknownPseudo);
            invalid_trailers = true;
            return;
        }
        // Reuse the same validation policy as the main header path: reject
        // invalid name bytes (CTLs, separators, uppercase), connection-specific
        // fields (RFC 9113 §8.2.2), invalid TE values, and forbidden value
        // bytes (RFC 9110 §5.5). Without this, crafted trailer names can
        // smuggle H1 lines through kawa's serializer.
        if let Some(reason) = classify_invalid_h2_header(&k, &v) {
            rejected.push(reason);
            invalid_trailers = true;
            return;
        }
        // Stored without its leading and trailing SP / HTAB, as
        // `write_regular_header` stores a header value and kawa's HTTP/1.1
        // parser stores a chunked trailer value (RFC 9113 §8.2.1).
        let value = trim_ows(&v);
        debug_assert!(
            value.len() <= v.len() && trim_ows(value).len() == value.len(),
            "a stored trailer value is the received one without surrounding SP / HTAB"
        );
        // The names are in lower case here: `classify_invalid_h2_header` refuses
        // any other. Asked after the count, so that a field left out counts.
        if elide(kawa.kind, &k, value) {
            return;
        }
        // The body may fill the buffer while the peer it goes to does not read:
        // a trailer has to be kept all the same, for its frame is consumed.
        let key = store_or_own(&mut kawa.storage, &k);
        let val = store_or_own(&mut kawa.storage, value);
        kawa.push_block(Block::Header(Pair { key, val }));
    });

    if let Err(error) = decode_status {
        return Err(FieldBlockError::Hpack(error));
    }
    if budget_exceeded {
        rejected.push(RejectReason::HeaderListOverBudget);
        return Err(FieldBlockError::ListTooLarge {
            size: decoded_bytes,
            max: max_decoded,
        });
    }
    if field_limit_exceeded {
        rejected.push(RejectReason::TooManyHeaderFields);
        return Err(FieldBlockError::TooManyFields {
            count: field_count,
            max: max_header_fields,
        });
    }
    if invalid_trailers {
        return Err(FieldBlockError::Malformed);
    }
    // Reaching here means the trailer block decoded cleanly, never overflowed
    // the budget, and carried no invalid field — the three rejection
    // gates above already returned on the negative space.
    debug_assert!(
        !budget_exceeded && !invalid_trailers && decoded_bytes <= max_decoded,
        "an accepted trailer block must fit the budget and pass validation"
    );
    // The trailer block ends the body. Mark it before the trailer fields, as
    // kawa's H1 parser does on a zero-size chunk: kawa's H1 serializer writes
    // the last chunk `0\r\n` for this block on a chunked message (RFC 9112
    // §7.1), so the fields follow it instead of standing where a backend or
    // an H1 client reads a chunk-size line, and a block with no field left
    // still ends the body with `0\r\n\r\n`. Queued only once the block is
    // accepted, so a refused one adds no marker. `H2BlockConverter` ignores it.
    kawa.blocks.insert(
        first_trailer_block,
        Block::Flags(Flags {
            end_body: true,
            end_chunk: false,
            end_header: false,
            end_stream: false,
        }),
    );

    kawa.push_block(Block::Flags(Flags {
        end_body: false,
        end_chunk: false,
        end_header: true,
        end_stream: true,
    }));
    // Everything has been parsed: a buffer is not to shift past what is left to
    // parse, and the trailers it holds may be written in several times.
    kawa.storage.head = kawa.storage.end;
    kawa.parsing_phase = ParsingPhase::Terminated;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        h1,
        h2::{hpack::Encoder, settings::MAX_HEADER_LIST_SIZE},
        Chunk, ChunkHeader, OutBlock,
    };

    struct Storage(Vec<u8>);

    impl AsBuffer for Storage {
        fn as_buffer(&self) -> &[u8] {
            &self.0
        }
        fn as_mut_buffer(&mut self) -> &mut [u8] {
            &mut self.0
        }
    }

    /// Hands out the storage of a message, as the pool of a proxy does.
    struct Pool;

    impl Pool {
        fn checkout(&mut self) -> Storage {
            Storage(vec![0; 1 << 20])
        }
    }

    type Message = Kawa<Storage>;

    fn make_kawa(kind: Kind) -> Message {
        make_kawa_from(&mut Pool, kind)
    }

    fn make_kawa_from(pool: &mut Pool, kind: Kind) -> Message {
        Kawa::new(kind, Buffer::new(pool.checkout()))
    }

    /// The default header list size, and no limit on the number of fields.
    const NO_FIELD_LIMIT: FieldBlockLimits = FieldBlockLimits {
        max_list_size: MAX_HEADER_LIST_SIZE,
        max_fields: usize::MAX,
    };

    /// What a refusal costs: the error to answer with, and whether the
    /// connection is in error.
    type Verdict = Result<(), (H2Error, bool)>;

    fn verdict(status: Result<(), FieldBlockError>) -> Verdict {
        status.map_err(|error| (error.code(), error.is_connection_error()))
    }

    fn encode<'a>(fields: impl IntoIterator<Item = (&'a [u8], &'a [u8])>) -> Vec<u8> {
        let mut encoder = Encoder::new();
        let mut encoded = Vec::new();
        for field in fields {
            encoder.encode_header_into(field, &mut encoded);
        }
        encoded
    }

    /// What `decode_head` made of a field block: its report, its verdict, and
    /// the message.
    type DecodedBlock = (FieldBlockReport, Verdict, Message);

    /// Encode `fields` and decode them as the head of a `kind` message, whether
    /// the block is accepted or refused.
    fn decode_block_within(
        kind: Kind,
        fields: &[(&[u8], &[u8])],
        end_stream: bool,
        limits: FieldBlockLimits,
    ) -> DecodedBlock {
        decode_block_into(make_kawa(kind), fields, end_stream, limits)
    }

    fn decode_block_into(
        mut kawa: Message,
        fields: &[(&[u8], &[u8])],
        end_stream: bool,
        limits: FieldBlockLimits,
    ) -> DecodedBlock {
        let (report, status) = decode_head(
            &mut Decoder::new(),
            &mut kawa,
            &encode(fields.iter().copied()),
            end_stream,
            limits,
            &mut h1::NoCallbacks,
        );
        (report, verdict(status), kawa)
    }

    fn decode_block(kind: Kind, fields: &[(&[u8], &[u8])], end_stream: bool) -> DecodedBlock {
        decode_block_within(kind, fields, end_stream, NO_FIELD_LIMIT)
    }

    fn decode_request_headers(headers: &[(&[u8], &[u8])], end_stream: bool) -> Message {
        let mut kawa = make_kawa(Kind::Request);
        struct CountCalls(usize);
        impl ParserCallbacks<Storage> for CountCalls {
            fn on_headers(&mut self, _kawa: &mut Message) {
                self.0 += 1;
            }
        }
        let mut callbacks = CountCalls(0);
        let (_, result) = decode_head(
            &mut Decoder::new(),
            &mut kawa,
            &encode(headers.iter().copied()),
            end_stream,
            NO_FIELD_LIMIT,
            &mut callbacks,
        );
        assert!(result.is_ok(), "decode_head failed: {:?}", result.err());
        assert_eq!(callbacks.0, 1, "the callback sees each head once");
        kawa
    }

    fn try_decode_request_capped(
        headers: &[(Vec<u8>, Vec<u8>)],
        max_list_size: usize,
        max_fields: usize,
    ) -> Result<Message, (H2Error, bool)> {
        let fields: Vec<_> = headers
            .iter()
            .map(|(name, value)| (name.as_slice(), value.as_slice()))
            .collect();
        let limits = FieldBlockLimits {
            max_list_size,
            max_fields,
        };
        let (_, result, kawa) = decode_block_within(Kind::Request, &fields, true, limits);
        result.map(|()| kawa)
    }

    fn try_decode_request_headers(
        pool: &mut Pool,
        headers: &[(&[u8], &[u8])],
        end_stream: bool,
    ) -> Verdict {
        let kawa = make_kawa_from(pool, Kind::Request);
        decode_block_into(kawa, headers, end_stream, NO_FIELD_LIMIT).1
    }

    fn try_decode_response_headers(
        pool: &mut Pool,
        headers: &[(&[u8], &[u8])],
        end_stream: bool,
    ) -> Verdict {
        let kawa = make_kawa_from(pool, Kind::Response);
        decode_block_into(kawa, headers, end_stream, NO_FIELD_LIMIT).1
    }

    /// Hand `block` to the decoder as a frame of a backend response.
    fn decode_response_block(
        decoder: &mut Decoder,
        kawa: &mut Message,
        block: &[u8],
        end_stream: bool,
    ) -> Verdict {
        let limits = FieldBlockLimits {
            max_list_size: 65_536,
            max_fields: 100,
        };
        let (_, status) = if kawa.is_initial() {
            let callbacks = &mut h1::NoCallbacks;
            decode_head(decoder, kawa, block, end_stream, limits, callbacks)
        } else {
            decode_trailers(decoder, kawa, block, end_stream, limits, |_, _, _| false)
        };
        verdict(status)
    }

    /// A kawa of `kind` past its head.
    fn kawa_past_headers(kind: Kind) -> Message {
        let mut kawa = make_kawa(kind);
        kawa.push_block(Block::StatusLine);
        kawa
    }

    /// Decode `fields` as the trailers of `kawa`, and return the verdict, the
    /// report and the names kept.
    fn run_trailer(
        kawa: &mut Message,
        fields: &[(&[u8], &[u8])],
    ) -> (Verdict, FieldBlockReport, Vec<Vec<u8>>) {
        let (report, status) = decode_trailers(
            &mut Decoder::new(),
            kawa,
            &encode(fields.iter().copied()),
            true,
            NO_FIELD_LIMIT,
            |_, _, _| false,
        );
        let kept = stored_fields(kawa).into_iter().map(|(name, _)| name);
        (verdict(status), report, kept.collect())
    }

    /// Decode `fields` as the trailers of a chunked `kind` message that holds
    /// one `hello` chunk, and return what the converter of `h1` writes for it.
    fn h1_body_after_trailer(kind: Kind, fields: &[(&[u8], &[u8])]) -> String {
        let mut kawa = make_kawa(kind);
        kawa.body_size = BodySize::Chunked;
        kawa.push_block(Block::ChunkHeader(ChunkHeader {
            length: Store::Static(b"5"),
        }));
        kawa.push_block(Block::Chunk(Chunk {
            data: Store::Static(b"hello"),
        }));
        kawa.push_block(Block::Flags(Flags {
            end_body: false,
            end_chunk: true,
            end_header: false,
            end_stream: false,
        }));
        let (result, ..) = run_trailer(&mut kawa, fields);
        assert!(result.is_ok(), "decode_trailers failed: {:?}", result.err());
        h1_head(&mut kawa)
    }

    // ── parse_rfc9218_priority ────────────────────────────────────────────

    #[test]
    fn test_parse_rfc9218_priority_defaults() {
        // Empty value -> RFC 9218 §4 defaults: urgency 3, incremental false
        let (u, i) = parse_rfc9218_priority(b"");
        assert_eq!(u, 3);
        assert!(!i);
    }

    #[test]
    fn test_parse_rfc9218_priority_urgency_only() {
        assert_eq!(parse_rfc9218_priority(b"u=0"), (0, false));
        assert_eq!(parse_rfc9218_priority(b"u=3"), (3, false));
        assert_eq!(parse_rfc9218_priority(b"u=7"), (7, false));
    }

    #[test]
    fn test_parse_rfc9218_priority_urgency_clamped() {
        // Values > 7 are clamped to 7
        assert_eq!(parse_rfc9218_priority(b"u=9"), (7, false));
        assert_eq!(parse_rfc9218_priority(b"u=255"), (7, false));
    }

    #[test]
    fn test_parse_rfc9218_priority_incremental_only() {
        // Just "i" -> default urgency 3, incremental true
        assert_eq!(parse_rfc9218_priority(b"i"), (3, true));
    }

    #[test]
    fn test_parse_rfc9218_priority_incremental_boolean_form() {
        assert_eq!(parse_rfc9218_priority(b"i=?1"), (3, true));
        assert_eq!(parse_rfc9218_priority(b"i=?0"), (3, false));
    }

    #[test]
    fn test_parse_rfc9218_priority_combined() {
        assert_eq!(parse_rfc9218_priority(b"u=3, i"), (3, true));
        assert_eq!(parse_rfc9218_priority(b"u=0, i"), (0, true));
        assert_eq!(parse_rfc9218_priority(b"u=7, i=?1"), (7, true));
        assert_eq!(parse_rfc9218_priority(b"u=5, i=?0"), (5, false));
    }

    #[test]
    fn test_parse_rfc9218_priority_whitespace_tolerance() {
        // OWS around tokens should be trimmed
        assert_eq!(parse_rfc9218_priority(b"u=3,  i"), (3, true));
        assert_eq!(parse_rfc9218_priority(b" u=3 , i "), (3, true));
        assert_eq!(parse_rfc9218_priority(b"\tu=2\t,\ti\t"), (2, true));
    }

    #[test]
    fn test_parse_rfc9218_priority_malformed_ignored() {
        // Unknown tokens are silently ignored
        assert_eq!(parse_rfc9218_priority(b"x=5"), (3, false));
        assert_eq!(parse_rfc9218_priority(b"u=3, x=5"), (3, false));
        // "u=" with non-numeric value: parse fails, urgency stays default
        assert_eq!(parse_rfc9218_priority(b"u=abc"), (3, false));
    }

    #[test]
    fn test_parse_rfc9218_priority_order_independent() {
        // "i" before "u=N" should work
        assert_eq!(parse_rfc9218_priority(b"i, u=1"), (1, true));
    }

    /// The last `i` is the one that counts (RFC 8941 §3.2), and a parameter that
    /// is not known says nothing of it.
    #[test]
    fn the_last_incremental_of_a_priority_counts() {
        assert_eq!(parse_rfc9218_priority(b"i, i=?0"), (3, false));
        assert_eq!(parse_rfc9218_priority(b"i=?0, i"), (3, true));
        assert_eq!(parse_rfc9218_priority(b"i, x=5"), (3, true));
    }

    // ── is_connection_specific_header ─────────────────────────────────────

    #[test]
    fn test_is_connection_specific_header_positive() {
        assert!(is_connection_specific_header(b"connection"));
        assert!(is_connection_specific_header(b"Connection"));
        assert!(is_connection_specific_header(b"proxy-connection"));
        assert!(is_connection_specific_header(b"Proxy-Connection"));
        assert!(is_connection_specific_header(b"transfer-encoding"));
        assert!(is_connection_specific_header(b"Transfer-Encoding"));
        assert!(is_connection_specific_header(b"upgrade"));
        assert!(is_connection_specific_header(b"Upgrade"));
        assert!(is_connection_specific_header(b"keep-alive"));
        assert!(is_connection_specific_header(b"Keep-Alive"));
    }

    #[test]
    fn test_is_connection_specific_header_negative() {
        assert!(!is_connection_specific_header(b"content-type"));
        assert!(!is_connection_specific_header(b"accept"));
        assert!(!is_connection_specific_header(b"host"));
        assert!(!is_connection_specific_header(b"te"));
        assert!(!is_connection_specific_header(b"cookie"));
        assert!(!is_connection_specific_header(b""));
    }

    // ── is_invalid_h2_header ─────────────────────────────────────────────

    #[test]
    fn test_is_invalid_h2_header_uppercase_name() {
        assert!(is_invalid_h2_header(b"Content-Type", b"text/html"));
        assert!(is_invalid_h2_header(b"X-Custom", b"value"));
    }

    #[test]
    fn test_is_invalid_h2_header_connection_specific() {
        assert!(is_invalid_h2_header(b"connection", b"close"));
        assert!(is_invalid_h2_header(b"transfer-encoding", b"chunked"));
        assert!(is_invalid_h2_header(b"upgrade", b"h2c"));
        assert!(is_invalid_h2_header(b"keep-alive", b"timeout=5"));
        assert!(is_invalid_h2_header(b"proxy-connection", b"keep-alive"));
    }

    #[test]
    fn test_is_invalid_h2_header_te_trailers_ok() {
        // TE: trailers is the only valid TE value in HTTP/2
        assert!(!is_invalid_h2_header(b"te", b"trailers"));
        assert!(!is_invalid_h2_header(b"te", b"Trailers")); // case insensitive
    }

    #[test]
    fn test_is_invalid_h2_header_te_other_invalid() {
        assert!(is_invalid_h2_header(b"te", b"gzip"));
        assert!(is_invalid_h2_header(b"te", b"deflate"));
        assert!(is_invalid_h2_header(b"te", b"chunked"));
    }

    #[test]
    fn test_is_invalid_h2_header_valid() {
        assert!(!is_invalid_h2_header(b"content-type", b"text/html"));
        assert!(!is_invalid_h2_header(b"accept", b"*/*"));
        assert!(!is_invalid_h2_header(b"x-custom", b"value"));
    }

    // ── has_uppercase_ascii ──────────────────────────────────────────────

    #[test]
    fn test_has_uppercase_ascii() {
        assert!(has_uppercase_ascii(b"Content-Type"));
        assert!(has_uppercase_ascii(b"X"));
        assert!(!has_uppercase_ascii(b"content-type"));
        assert!(!has_uppercase_ascii(b""));
        assert!(!has_uppercase_ascii(b"123-header"));
    }

    // ── trim_ows ─────────────────────────────────────────────────────────

    #[test]
    fn test_trim_ows() {
        assert_eq!(trim_ows(b"  hello  "), b"hello");
        assert_eq!(trim_ows(b"\thello\t"), b"hello");
        assert_eq!(trim_ows(b" \t hello \t "), b"hello");
        assert_eq!(trim_ows(b"hello"), b"hello");
        assert_eq!(trim_ows(b""), b"" as &[u8]);
        assert_eq!(trim_ows(b"   "), b"" as &[u8]);
    }

    #[test]
    fn test_store_pseudo_header_rejects_duplicate() {
        let mut kawa = make_kawa(Kind::Request);

        // First store succeeds
        let dest = Store::Empty;
        let result = store_pseudo_header(&dest, false, &mut kawa, b"GET");
        assert!(result.is_ok());

        // Second store with non-empty dest fails (duplicate pseudo-header)
        let dest = result.unwrap();
        let result = store_pseudo_header(&dest, false, &mut kawa, b"POST");
        assert!(result.is_err());
    }

    #[test]
    fn test_store_pseudo_header_rejects_after_regular_headers() {
        let mut kawa = make_kawa(Kind::Request);

        let dest = Store::Empty;
        // regular_headers = true means regular headers have already appeared
        let result = store_pseudo_header(&dest, true, &mut kawa, b"GET");
        assert!(result.is_err());
    }

    // ── is_connection_specific_header (additional case sensitivity) ────

    #[test]
    fn test_is_connection_specific_header_mixed_case() {
        // Verify case-insensitive matching for various mixed-case forms
        assert!(is_connection_specific_header(b"CONNECTION"));
        assert!(is_connection_specific_header(b"CoNnEcTiOn"));
        assert!(is_connection_specific_header(b"PROXY-CONNECTION"));
        assert!(is_connection_specific_header(b"Proxy-connection"));
        assert!(is_connection_specific_header(b"TRANSFER-ENCODING"));
        assert!(is_connection_specific_header(b"transfer-Encoding"));
        assert!(is_connection_specific_header(b"UPGRADE"));
        assert!(is_connection_specific_header(b"KEEP-ALIVE"));
        assert!(is_connection_specific_header(b"Keep-alive"));
    }

    #[test]
    fn test_is_connection_specific_header_partial_match() {
        // Substrings or superstrings must not match
        assert!(!is_connection_specific_header(b"connection-extra"));
        assert!(!is_connection_specific_header(b"my-connection"));
        assert!(!is_connection_specific_header(b"upgrade-insecure-requests"));
        assert!(!is_connection_specific_header(b"keep-alive-timeout"));
        assert!(!is_connection_specific_header(b"x-keep-alive"));
    }

    // ── is_invalid_te_value ─────────────────────────────────────────────

    #[test]
    fn test_is_invalid_te_value_trailers_ok() {
        assert!(!is_invalid_te_value(b"trailers"));
        assert!(!is_invalid_te_value(b"Trailers"));
        assert!(!is_invalid_te_value(b"TRAILERS"));
    }

    #[test]
    fn test_is_invalid_te_value_other_rejected() {
        assert!(is_invalid_te_value(b"gzip"));
        assert!(is_invalid_te_value(b"deflate"));
        assert!(is_invalid_te_value(b"chunked"));
        assert!(is_invalid_te_value(b"compress"));
        assert!(is_invalid_te_value(b""));
        assert!(is_invalid_te_value(b"trailers, gzip"));
    }

    // ── is_invalid_h2_header (additional edge cases) ──────────────────

    #[test]
    fn test_is_invalid_h2_header_empty_name() {
        // Empty header name is invalid per RFC 9113 §8.2.1 (field names MUST be non-empty)
        assert!(is_invalid_h2_header(b"", b""));
    }

    #[test]
    fn test_is_invalid_h2_header_single_uppercase() {
        // Even a single uppercase letter makes it invalid
        assert!(is_invalid_h2_header(b"X", b""));
        assert!(is_invalid_h2_header(b"hostA", b"value"));
    }

    // ── has_uppercase_ascii (additional) ───────────────────────────────

    #[test]
    fn test_has_uppercase_ascii_non_ascii_bytes() {
        // Non-ASCII bytes (128+) are not uppercase ASCII
        assert!(!has_uppercase_ascii(&[0x80, 0xFF, 0xC0]));
        assert!(!has_uppercase_ascii(b"\xc3\xa9")); // UTF-8 for 'e' with accent
    }

    #[test]
    fn test_has_uppercase_ascii_mixed_with_numbers() {
        assert!(!has_uppercase_ascii(b"content-type-2"));
        assert!(has_uppercase_ascii(b"content-Type-2"));
    }

    // ── trim_ows (additional) ─────────────────────────────────────────

    #[test]
    fn test_trim_ows_single_char() {
        assert_eq!(trim_ows(b"x"), b"x");
        assert_eq!(trim_ows(b" "), b"" as &[u8]);
        assert_eq!(trim_ows(b"\t"), b"" as &[u8]);
    }

    #[test]
    fn test_trim_ows_preserves_internal_whitespace() {
        assert_eq!(trim_ows(b"  hello world  "), b"hello world");
        assert_eq!(trim_ows(b"\ta\tb\t"), b"a\tb");
    }

    // ── decode_head: HPACK "bomb" budget caps ──────────────────────────

    fn base_request_pseudo() -> Vec<(Vec<u8>, Vec<u8>)> {
        vec![
            (b":method".to_vec(), b"GET".to_vec()),
            (b":scheme".to_vec(), b"https".to_vec()),
            (b":path".to_vec(), b"/".to_vec()),
            (b":authority".to_vec(), b"example.com".to_vec()),
        ]
    }

    #[test]
    fn test_h2_header_field_count_cap_rejects_bomb() {
        // HPACK indexed-reference bomb: thousands of 1-byte indexed references
        // each materialize one Pair of per-entry bookkeeping. Cap the COUNT of
        // header fields (nginx `max_headers` / Apache `LimitRequestFields`
        // equivalent), independent of decoded byte size.
        let mut headers = base_request_pseudo();
        for _ in 0..200 {
            headers.push((b"x-bomb".to_vec(), b"".to_vec()));
        }
        let result = try_decode_request_capped(&headers, usize::MAX, 128);
        assert!(
            matches!(result, Err((H2Error::EnhanceYourCalm, _))),
            "expected EnhanceYourCalm for >128 header fields, got {:?}",
            result.map(|_| ())
        );
    }

    #[test]
    fn test_h2_header_list_size_includes_32_octet_overhead() {
        // RFC 9113 §6.5.2: SETTINGS_MAX_HEADER_LIST_SIZE counts name + value
        // octets PLUS a 32-octet overhead per field. These headers' raw bytes
        // are far under the limit, but the per-field overhead pushes the
        // accounted size over it — without the +32 the bomb slips through.
        let mut headers = base_request_pseudo();
        for _ in 0..120 {
            headers.push((b"a".to_vec(), b"".to_vec())); // 1 raw octet, 33 with overhead
        }
        let result = try_decode_request_capped(&headers, 4096, usize::MAX);
        assert!(
            matches!(result, Err((H2Error::EnhanceYourCalm, _))),
            "expected EnhanceYourCalm once 32-octet/field overhead is counted, got {:?}",
            result.map(|_| ())
        );
    }

    #[test]
    fn test_h2_cookie_crumb_count_cap_rejects_bomb() {
        // RFC 9113 §8.2.3 cookie-crumb vector: one HPACK cookie field expands
        // into many jar Pairs. Crumbs must count against the field cap
        // (cf. Apache CVE-2026-49975 counting crumbs against LimitRequestFields).
        let mut headers = base_request_pseudo();
        let mut cookie = Vec::new();
        for i in 0..200 {
            if i > 0 {
                cookie.extend_from_slice(b"; ");
            }
            cookie.extend_from_slice(b"a=1");
        }
        headers.push((b"cookie".to_vec(), cookie));
        let result = try_decode_request_capped(&headers, usize::MAX, 128);
        assert!(
            matches!(result, Err((H2Error::EnhanceYourCalm, _))),
            "expected EnhanceYourCalm for >128 cookie crumbs, got {:?}",
            result.map(|_| ())
        );
    }

    #[test]
    fn test_h2_cookie_crumb_count_exact_n_boundary() {
        // L2 exact-N semantics: a cookie HPACK field costs exactly N (its crumb
        // count), NOT N+1. With 4 pseudo-headers + a cap of 4 + 128 = 132, a lone
        // cookie of 128 crumbs costs exactly 128 → total 132 → ACCEPTED; 129
        // crumbs → total 133 → REJECTED. Under the old N+1 count the 128-crumb
        // cookie would have cost 129 (total 133) and been wrongly rejected — so
        // this pins the exact-N boundary and guards against a silent regression
        // back to N+1 (or to an under-count below the materialized Pair count).
        let cap: usize = 4 + 128;

        let build = |crumbs: usize| -> Vec<(Vec<u8>, Vec<u8>)> {
            let mut headers = base_request_pseudo();
            let mut cookie = Vec::new();
            for i in 0..crumbs {
                if i > 0 {
                    cookie.extend_from_slice(b"; ");
                }
                cookie.extend_from_slice(b"a=1");
            }
            headers.push((b"cookie".to_vec(), cookie));
            headers
        };

        // Exactly at the cap: 128 crumbs (total field count 132) → accepted.
        let at_cap = build(128);
        let result = try_decode_request_capped(&at_cap, usize::MAX, cap);
        assert!(
            result.is_ok(),
            "128-crumb cookie must pass under exact-N (cap {cap}), got {:?}",
            result.err()
        );

        // One past the cap: 129 crumbs (total field count 133) → rejected.
        let over_cap = build(129);
        let result = try_decode_request_capped(&over_cap, usize::MAX, cap);
        assert!(
            matches!(result, Err((H2Error::EnhanceYourCalm, _))),
            "129-crumb cookie must reject under exact-N (cap {cap}), got {:?}",
            result.map(|_| ())
        );
    }

    #[test]
    fn test_h2_legit_request_within_caps_accepted() {
        // A normal request with a handful of headers and a 3-crumb cookie must
        // pass cleanly under the default caps.
        let mut headers = base_request_pseudo();
        headers.push((b"user-agent".to_vec(), b"curl/8".to_vec()));
        headers.push((b"accept".to_vec(), b"*/*".to_vec()));
        headers.push((b"cookie".to_vec(), b"a=1; b=2; c=3".to_vec()));
        let kawa = try_decode_request_capped(&headers, MAX_HEADER_LIST_SIZE, 128)
            .expect("legit request must be accepted");
        assert_eq!(kawa.detached.jar.len(), 3);
    }

    #[test]
    fn test_h2_cookies_stored_in_jar() {
        // RFC 9113 §8.2.3: H2 cookies should be stored in detached.jar
        // so H1 converter concatenates them into a single Cookie header.
        let kawa = decode_request_headers(
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"cookie", b"a=1; b=2; c=3"),
            ],
            true,
        );

        // All three cookies should be in the jar
        assert_eq!(kawa.detached.jar.len(), 3);
        let buf = kawa.storage.buffer();
        assert_eq!(kawa.detached.jar[0].key.data(buf), b"a");
        assert_eq!(kawa.detached.jar[0].val.data(buf), b"1");
        assert_eq!(kawa.detached.jar[1].key.data(buf), b"b");
        assert_eq!(kawa.detached.jar[1].val.data(buf), b"2");
        assert_eq!(kawa.detached.jar[2].key.data(buf), b"c");
        assert_eq!(kawa.detached.jar[2].val.data(buf), b"3");

        // Should have exactly one Block::Cookies in the blocks
        let cookie_blocks: Vec<_> = kawa
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Cookies))
            .collect();
        assert_eq!(cookie_blocks.len(), 1);
    }

    #[test]
    fn test_h2_multiple_cookie_headers_merged_in_jar() {
        // Multiple separate cookie HPACK headers should all go to the same jar
        let kawa = decode_request_headers(
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"cookie", b"a=1"),
                (b"cookie", b"b=2"),
                (b"cookie", b"c=3"),
            ],
            true,
        );

        assert_eq!(kawa.detached.jar.len(), 3);
        let buf = kawa.storage.buffer();
        assert_eq!(kawa.detached.jar[0].key.data(buf), b"a");
        assert_eq!(kawa.detached.jar[0].val.data(buf), b"1");
        assert_eq!(kawa.detached.jar[1].key.data(buf), b"b");
        assert_eq!(kawa.detached.jar[1].val.data(buf), b"2");
        assert_eq!(kawa.detached.jar[2].key.data(buf), b"c");
        assert_eq!(kawa.detached.jar[2].val.data(buf), b"3");

        // Still only one Block::Cookies marker
        let cookie_blocks: Vec<_> = kawa
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Cookies))
            .collect();
        assert_eq!(cookie_blocks.len(), 1);
    }

    #[test]
    fn test_h2_cookie_empty_value() {
        // Cookie with empty value after '=' (e.g., intercom-session=)
        let kawa = decode_request_headers(
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"cookie", b"session=; PHPSESSID=abc123"),
            ],
            true,
        );

        assert_eq!(kawa.detached.jar.len(), 2);
        let buf = kawa.storage.buffer();
        assert_eq!(kawa.detached.jar[0].key.data(buf), b"session");
        assert_eq!(kawa.detached.jar[0].val.data(buf), b"");
        assert_eq!(kawa.detached.jar[1].key.data(buf), b"PHPSESSID");
        assert_eq!(kawa.detached.jar[1].val.data(buf), b"abc123");
    }

    #[test]
    fn test_h2_cookie_without_equals() {
        // Cookie without '=' (bare name, no value)
        let kawa = decode_request_headers(
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"cookie", b"bare_name"),
            ],
            true,
        );

        assert_eq!(kawa.detached.jar.len(), 1);
        let buf = kawa.storage.buffer();
        assert_eq!(kawa.detached.jar[0].key.data(buf), b"bare_name");
        assert_eq!(kawa.detached.jar[0].val.data(buf), b"");
    }

    // ── has_invalid_value_byte / CTL rejection ───────────────────────────

    #[test]
    fn test_has_invalid_value_byte_ctl_and_del() {
        // RFC 9110 §5.5 / RFC 9113 §8.2.1: CR, LF, NUL, other C0 CTLs, DEL
        // are forbidden in field values.
        assert!(has_invalid_value_byte(b"a\rb"));
        assert!(has_invalid_value_byte(b"a\nb"));
        assert!(has_invalid_value_byte(b"a\r\nb"));
        assert!(has_invalid_value_byte(b"a\x00b"));
        assert!(has_invalid_value_byte(b"a\x01b"));
        assert!(has_invalid_value_byte(b"a\x7fb"));
        assert!(has_invalid_value_byte(b"a\x1fb"));
    }

    #[test]
    fn test_has_invalid_value_byte_permits_tab_sp_vchar() {
        // HTAB and visible ASCII (SP..=~) are permitted.
        assert!(!has_invalid_value_byte(b"a\tb"));
        assert!(!has_invalid_value_byte(b"a b"));
        assert!(!has_invalid_value_byte(b"normal-value"));
        // obs-text (0x80..=0xFF) is permitted by the value ABNF
        assert!(!has_invalid_value_byte(&[0x80, 0xFF]));
        // Empty slice is allowed by this helper (empty-check is done elsewhere)
        assert!(!has_invalid_value_byte(b""));
    }

    #[test]
    fn test_is_invalid_h2_header_rejects_ctl_in_value() {
        assert!(is_invalid_h2_header(b"x-evil", b"a\r\nb"));
        assert!(is_invalid_h2_header(b"x-evil", b"a\nb"));
        assert!(is_invalid_h2_header(b"x-evil", b"a\rb"));
        assert!(is_invalid_h2_header(b"x-evil", b"a\x00b"));
        assert!(is_invalid_h2_header(b"x-evil", b"a\x7fb"));
        assert!(is_invalid_h2_header(b"x-evil", b"a\x01b"));
        assert!(!is_invalid_h2_header(b"x-evil", b"a\tb"));
        assert!(!is_invalid_h2_header(b"x-evil", b"a b"));
    }

    // ── store_pseudo_header: empty & CTL rejection ────────────────────────

    #[test]
    fn test_store_pseudo_header_rejects_empty_value() {
        let mut kawa = make_kawa(Kind::Request);
        // RFC 9113 §8.3.1: pseudo-header values MUST NOT be empty.
        let result = store_pseudo_header(&Store::Empty, false, &mut kawa, b"");
        assert!(result.is_err());
    }

    #[test]
    fn test_store_pseudo_header_rejects_ctl_in_value() {
        let mut kawa = make_kawa(Kind::Request);
        let result = store_pseudo_header(&Store::Empty, false, &mut kawa, b"/foo\r\n");
        assert!(result.is_err());
        let result = store_pseudo_header(&Store::Empty, false, &mut kawa, b"a\x00b");
        assert!(result.is_err());
    }

    #[test]
    fn test_handle_header_rejects_crlf_in_regular_header_value() {
        let mut pool = Pool;
        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"x-evil", b"normal\r\nX-Smuggled: yes"),
            ],
            true,
        );
        assert!(err.is_err(), "CRLF-laden header value must be rejected");
    }

    #[test]
    fn test_handle_header_rejects_empty_path() {
        let mut pool = Pool;
        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b""),
                (b":authority", b"example.com"),
            ],
            true,
        );
        assert!(err.is_err(), "empty :path must be rejected");
    }

    #[test]
    fn test_handle_header_rejects_non_origin_form_path() {
        let mut pool = Pool;
        // absolute-form path (no leading `/`) must be rejected for non-OPTIONS
        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"http://attacker/"),
                (b":authority", b"example.com"),
            ],
            true,
        );
        assert!(err.is_err());

        // bare `*` is only valid for OPTIONS
        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"*"),
                (b":authority", b"example.com"),
            ],
            true,
        );
        assert!(err.is_err());
    }

    #[test]
    fn test_handle_header_rejects_space_and_fragment_in_path() {
        let mut pool = Pool;
        // A space would land between the two SPs of the H1 request line, so
        // `GET /private  HTTP/1.1` reaches the backend for a `:path` the
        // router matched with its trailing space. Refused wherever it sits,
        // like `#`.
        for path in [
            &b"/private "[..],
            b"/private  ",
            b"/open /private",
            b"/open?q=a b",
            b" /private",
            b"/private#x",
        ] {
            let result = try_decode_request_headers(
                &mut pool,
                &[
                    (b":method", b"GET"),
                    (b":scheme", b"https"),
                    (b":path", path),
                    (b":authority", b"example.com"),
                ],
                true,
            );
            assert_eq!(
                result,
                Err((H2Error::ProtocolError, false)),
                ":path {:?} must be a stream PROTOCOL_ERROR",
                String::from_utf8_lossy(path)
            );
        }

        // The same paths without the space, or with it percent-encoded, are
        // still accepted.
        for path in [&b"/private"[..], b"/open%20x", b"/open?q=a+b"] {
            let result = try_decode_request_headers(
                &mut pool,
                &[
                    (b":method", b"GET"),
                    (b":scheme", b"https"),
                    (b":path", path),
                    (b":authority", b"example.com"),
                ],
                true,
            );
            assert!(
                result.is_ok(),
                ":path {:?} must be accepted, got {result:?}",
                String::from_utf8_lossy(path)
            );
        }
    }

    #[test]
    fn test_handle_header_accepts_options_asterisk() {
        let mut pool = Pool;
        let ok = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"OPTIONS"),
                (b":scheme", b"https"),
                (b":path", b"*"),
                (b":authority", b"example.com"),
            ],
            true,
        );
        assert!(ok.is_ok(), "OPTIONS * must be accepted, got {ok:?}");
    }

    #[test]
    fn test_handle_header_rejects_bad_scheme() {
        let mut pool = Pool;
        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"javascript"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
            ],
            true,
        );
        assert!(err.is_err());

        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"file"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
            ],
            true,
        );
        assert!(err.is_err());
    }

    #[test]
    fn test_handle_header_rejects_crlf_in_path_and_authority() {
        let mut pool = Pool;
        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/foo\r\nHost: attacker"),
                (b":authority", b"example.com"),
            ],
            true,
        );
        assert!(err.is_err(), "CRLF in :path must be rejected");

        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com\r\nX: y"),
            ],
            true,
        );
        assert!(err.is_err(), "CRLF in :authority must be rejected");
    }

    #[test]
    fn test_handle_header_rejects_bad_status() {
        let mut pool = Pool;
        for bad in [&b"20"[..], b"abc", b"+200", b" 200", b"00200", b"2000"] {
            let err = try_decode_response_headers(
                &mut pool,
                &[(b":status", bad), (b"content-type", b"text/html")],
                true,
            );
            assert!(err.is_err(), ":status {bad:?} must be rejected");
        }
    }

    /// Three digits make a `:status` (RFC 9113 §8.3.2). A code under 100 has no
    /// meaning (RFC 9110 §15), and what to make of it is up to the caller.
    #[test]
    fn a_status_under_100_is_read_as_it_is() {
        for (status, code) in [(&b"099"[..], 99), (b"000", 0), (b"100", 100), (b"999", 999)] {
            let (_, verdict, kawa) = decode_block(Kind::Response, &[(b":status", status)], false);
            assert_eq!(verdict, Ok(()), "{status:?}");
            assert!(
                matches!(
                    kawa.detached.status_line,
                    StatusLine::Response { code: read, .. } if read == code
                ),
                "{status:?}"
            );
        }
    }

    /// The callback may have elided fields already when the `content-length` of
    /// a response that must not carry one is looked for.
    #[test]
    fn a_callback_may_elide_the_fields_of_a_response_without_content() {
        struct ElideAll;
        impl ParserCallbacks<Storage> for ElideAll {
            fn on_headers(&mut self, kawa: &mut Message) {
                for block in &mut kawa.blocks {
                    if let Block::Header(pair) = block {
                        pair.elide();
                    }
                }
            }
        }
        let fields: [(&[u8], &[u8]); 3] = [
            (b":status", b"204"),
            (b"x-a", b"1"),
            (b"content-length", b"5"),
        ];
        let mut kawa = make_kawa(Kind::Response);
        let (report, status) = decode_head(
            &mut Decoder::new(),
            &mut kawa,
            &encode(fields),
            true,
            NO_FIELD_LIMIT,
            &mut ElideAll,
        );
        assert_eq!(status, Ok(()));
        assert!(!report.content_length_elided, "nothing was left to remove");
        assert_eq!(stored_fields(&kawa), []);
    }

    #[test]
    fn test_handle_header_rejects_empty_status() {
        let mut pool = Pool;
        // Response pseudo-header emptiness could slip through
        // if the three-digit guard were removed. Locks in `v.len() != 3` as
        // the rejection gate for an empty :status (HPACK allows zero-length
        // field values, so this must be enforced explicitly). A server
        // emitting :status = "" would otherwise produce a malformed H1
        // response ("HTTP/1.1  FromH2") on the backend side.
        let err = try_decode_response_headers(
            &mut pool,
            &[(b":status", b""), (b"content-type", b"text/html")],
            true,
        );
        assert!(err.is_err(), "empty :status must be rejected");
    }

    #[test]
    fn test_handle_header_rejects_missing_status() {
        let mut pool = Pool;
        // RFC 9113 §8.3.2: response HEADERS MUST contain :status. If no
        // :status pseudo-header is present at all, the post-loop
        // `status.is_empty()` check of `read_head` is the
        // backstop that converts the absence into a stream-level
        // PROTOCOL_ERROR. Without this test, silently-downgraded-to-H1
        // responses with no status line could slip through.
        let err = try_decode_response_headers(&mut pool, &[(b"content-type", b"text/html")], true);
        assert!(err.is_err(), "response without :status must be rejected");
    }

    #[test]
    fn test_handle_header_rejects_ctl_in_cookie_value() {
        let mut pool = Pool;
        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"cookie", b"a=1\r\nX-Smuggled: yes"),
            ],
            true,
        );
        assert!(err.is_err(), "CRLF in cookie value must be rejected");
    }

    #[test]
    fn test_handle_header_rejects_ctl_in_cookie_key() {
        let mut pool = Pool;
        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"cookie", b"a\rb=1"),
            ],
            true,
        );
        assert!(err.is_err(), "CR in cookie key must be rejected");
    }

    // ── write_regular_header: Content-Length digit-only parse ─────────────

    #[test]
    fn test_write_regular_header_content_length_digit_only() {
        // RFC 9113 §8.1.1: Content-Length value MUST be a non-empty sequence
        // of ASCII digits. write_regular_header must reject every non-digit
        // variant before calling usize::from_str so no parser-divergence path
        // reaches the backend.

        let reject_cases: &[(&[u8], &str)] = &[
            (b"", "empty"),
            (b" 42", "leading whitespace"),
            (b"42 ", "trailing whitespace"),
            (b"+42", "unary plus"),
            (b"-42", "negative sign"),
            (b"4\xFF2", "non-ASCII byte"),
            (b"0x10", "non-digit hex chars"),
        ];
        for (val, label) in reject_cases {
            let mut kawa = make_kawa(Kind::Request);
            let result = write_regular_header(&mut kawa, b"content-length", val);
            assert!(
                matches!(result, Err(RejectReason::DuplicateCl)),
                "content-length {label:?} ({val:?}) must yield DuplicateCl, got {result:?}",
            );
        }

        // Valid: a plain digit string must be accepted and set BodySize::Length.
        let mut kawa = make_kawa(Kind::Request);
        let result = write_regular_header(&mut kawa, b"content-length", b"42");
        assert!(
            result.is_ok(),
            "valid content-length '42' was rejected: {result:?}"
        );
        assert_eq!(
            kawa.body_size,
            BodySize::Length(42),
            "body_size must be Length(42) after parsing '42'",
        );
    }

    // ── field values: leading / trailing SP / HTAB (RFC 9113 §8.2.1) ─────

    /// The `(name, value)` of every header a decoded block stored, and the
    /// HTTP/1.1 head kawa serializes from it — what a predicate, the
    /// Basic-auth check and an H1 peer read.
    type StoredBlock = (Vec<(Vec<u8>, Vec<u8>)>, String);

    /// Decode `headers` as a `kind` field block (END_STREAM set) through
    /// `decode_head`, then serialize it for an HTTP/1.1 peer.
    fn stored_block(kind: Kind, headers: &[(&[u8], &[u8])]) -> StoredBlock {
        let (_events, result, mut kawa) = decode_block(kind, headers, true);
        assert!(result.is_ok(), "decode_head failed: {:?}", result.err());
        (stored_fields(&kawa), h1_head(&mut kawa))
    }

    /// The `(name, value)` of every header `kawa` stores and has not elided.
    fn stored_fields(kawa: &Message) -> Vec<(Vec<u8>, Vec<u8>)> {
        let buffer = kawa.storage.buffer();
        kawa.blocks
            .iter()
            .filter_map(|block| match block {
                Block::Header(pair) if !pair.is_elided() => Some((
                    pair.key.data(buffer).to_vec(),
                    pair.val.data(buffer).to_vec(),
                )),
                _ => None,
            })
            .collect()
    }

    /// The HTTP/1.1 head kawa serializes from the blocks of `kawa`.
    fn h1_head(kawa: &mut Message) -> String {
        String::from_utf8(h1_bytes(kawa)).expect("the serialized head must be UTF-8")
    }

    fn h1_bytes(kawa: &mut Message) -> Vec<u8> {
        kawa.prepare(&mut h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        kawa.out
            .iter()
            .flat_map(|block| match block {
                OutBlock::Store(store) => store.data(buffer).to_vec(),
                OutBlock::Delimiter => Vec::new(),
            })
            .collect()
    }

    /// The first stored value of `name`.
    fn stored_value(stored: &[(Vec<u8>, Vec<u8>)], name: &[u8]) -> Option<Vec<u8>> {
        stored
            .iter()
            .find(|(key, _)| key.as_slice() == name)
            .map(|(_, value)| value.to_owned())
    }

    fn request_with(
        name: &'static [u8],
        value: &'static [u8],
    ) -> [(&'static [u8], &'static [u8]); 5] {
        [
            (b":method", b"GET"),
            (b":scheme", b"https"),
            (b":path", b"/"),
            (b":authority", b"example.com"),
            (name, value),
        ]
    }

    /// RFC 9113 §8.2.1: an HTTP/2 field value that starts or ends with SP or
    /// HTAB is malformed. Stored raw, `x-debug: 1 ` missed a frontend whose
    /// predicate is `exact X-Debug=1` and reached a backend that trims it to
    /// `1`, while kawa's HTTP/1.1 parser stores `1` for the same line. Every
    /// padding is stored, and forwarded to an H1 peer, as `1`; whitespace
    /// inside a value is kept.
    ///
    /// TO SEE THIS RED: store `value` instead of `trim_ows(value)` in
    /// `write_regular_header`.
    #[test]
    fn a_padded_header_value_is_stored_and_forwarded_trimmed() {
        let cases: [(&'static [u8], &[u8]); 9] = [
            (b" 1", b"1"),
            (b"1 ", b"1"),
            (b"\t1", b"1"),
            (b"1\t", b"1"),
            (b" 1 ", b"1"),
            (b" \t1\t ", b"1"),
            (b"1", b"1"),
            (b"a b", b"a b"),
            (b" a\tb ", b"a\tb"),
        ];
        for (sent, expected) in cases {
            let (stored, head) = stored_block(Kind::Request, &request_with(b"x-debug", sent));
            assert_eq!(
                stored_value(&stored, b"x-debug").as_deref(),
                Some(expected),
                "x-debug sent as {sent:?}"
            );
            let line = format!("\r\nx-debug: {}\r\n", String::from_utf8_lossy(expected));
            assert!(
                head.contains(&line),
                "x-debug sent as {sent:?} must reach an H1 peer as {line:?}, got {head:?}"
            );
        }
    }

    /// A value made only of SP / HTAB is stored empty, as kawa's HTTP/1.1
    /// parser stores `X-Empty: \t` — the header stays (it is not elided, so
    /// a `present` predicate still holds) and an H1 peer receives
    /// `x-empty: `, exactly as for an HPACK field sent with an empty value.
    ///
    /// TO SEE THIS RED: store `value` instead of `trim_ows(value)` in
    /// `write_regular_header`.
    #[test]
    fn a_whitespace_only_header_value_is_stored_empty() {
        for sent in [&b""[..], b" ", b"\t", b" \t "] {
            let (stored, head) = stored_block(Kind::Request, &request_with(b"x-empty", sent));
            assert_eq!(
                stored_value(&stored, b"x-empty").as_deref(),
                Some(&b""[..]),
                "x-empty sent as {sent:?}"
            );
            assert!(
                head.contains("\r\nx-empty: \r\n"),
                "x-empty sent as {sent:?} must reach an H1 peer empty, got {head:?}"
            );
        }
    }

    /// An H2 backend's response values come through `write_regular_header`
    /// too, and are trimmed the same way rather than refused: a sloppy
    /// backend keeps working, and the client reads what an H1 backend's
    /// identical response would give it.
    ///
    /// TO SEE THIS RED: store `value` instead of `trim_ows(value)` in
    /// `write_regular_header`.
    #[test]
    fn a_padded_response_header_value_is_stored_trimmed() {
        let (stored, head) = stored_block(
            Kind::Response,
            &[(b":status", b"200"), (b"x-backend", b" \tv 1\t ")],
        );
        assert_eq!(
            stored_value(&stored, b"x-backend").as_deref(),
            Some(&b"v 1"[..])
        );
        assert!(head.contains("\r\nx-backend: v 1\r\n"), "got {head:?}");
    }

    /// A trailer value is stored without its surrounding SP / HTAB as well,
    /// in both directions, as kawa's HTTP/1.1 parser stores a chunked
    /// trailer value.
    ///
    /// TO SEE THIS RED: store `v` instead of `trim_ows(&v)` in the decode
    /// closure of `decode_trailers`.
    #[test]
    fn a_padded_trailer_value_is_stored_trimmed() {
        for kind in [Kind::Request, Kind::Response] {
            let mut kawa = kawa_past_headers(kind);
            let (result, _events, kept) = run_trailer(
                &mut kawa,
                &[(b"x-checksum", b" abc\t"), (b"x-inner", b"a b")],
            );
            assert_eq!(result, Ok(()), "{kind:?}");
            assert_eq!(kept, vec![b"x-checksum".to_vec(), b"x-inner".to_vec()]);
            let buffer = kawa.storage.buffer();
            let values: Vec<&[u8]> = kawa
                .blocks
                .iter()
                .filter_map(|block| match block {
                    Block::Header(pair) => Some(pair.val.data(buffer)),
                    _ => None,
                })
                .collect();
            assert_eq!(values, vec![&b"abc"[..], &b"a b"[..]], "{kind:?}");
        }
    }

    /// Non-regression: the fields whose padded value was refused before the
    /// values were trimmed stay refused, stricter than HTTP/1.1 and never
    /// forwarded — `content-length` and `te` are judged as they arrived, and
    /// a padded `host` still disagrees with `:authority`.
    #[test]
    fn padded_values_refused_before_trimming_stay_refused() {
        let mut pool = Pool;
        for (name, value) in [
            (&b"content-length"[..], &b" 0"[..]),
            (b"content-length", b"0\t"),
            (b"te", b" trailers"),
            (b"host", b"example.com "),
        ] {
            assert_eq!(
                try_decode_request_headers(&mut pool, &request_with(name, value), true),
                Err((H2Error::ProtocolError, false)),
                "{} sent as {value:?}",
                String::from_utf8_lossy(name)
            );
        }
    }

    /// RFC 9113 §8.6: HTTP/2 has no 101 (Switching Protocols), so a backend
    /// response carrying it is malformed, a stream error (PROTOCOL_ERROR),
    /// with or without END_STREAM; another 1xx stays an interim response.
    ///
    /// TO SEE THIS RED: drop the `code == 101` check of `decode_head`.
    #[test]
    fn a_101_response_is_a_stream_protocol_error() {
        let mut pool = Pool;
        for end_stream in [false, true] {
            assert_eq!(
                try_decode_response_headers(&mut pool, &[(b":status", b"101")], end_stream),
                Err((H2Error::ProtocolError, false)),
                "end_stream={end_stream}"
            );
        }
        assert_eq!(
            try_decode_response_headers(&mut pool, &[(b":status", b"103")], false),
            Ok(())
        );
    }

    /// RFC 9113 §8.1: an interim response never ends the stream, so a 1xx
    /// that carries END_STREAM is malformed, a stream error (PROTOCOL_ERROR).
    ///
    /// TO SEE THIS RED: drop the check of `end_stream` on a 1xx in
    /// `decode_head`.
    #[test]
    fn an_interim_response_that_ends_the_stream_is_a_stream_protocol_error() {
        let mut pool = Pool;
        for status in [&b"100"[..], b"102", b"103", b"199"] {
            for (end_stream, expected) in [
                (false, Ok(())),
                (true, Err((H2Error::ProtocolError, false))),
            ] {
                assert_eq!(
                    try_decode_response_headers(&mut pool, &[(b":status", status)], end_stream),
                    expected,
                    "{} end_stream={end_stream}",
                    String::from_utf8_lossy(status)
                );
            }
        }
    }

    /// An H1 frontend may write while an interim head is still queued in front
    /// of a refused one. The blocks of the latter reached its converter with
    /// no status line, which it cannot write: the worker panicked.
    #[test]
    fn a_refused_head_leaves_no_block_behind() {
        for (block, end_stream, expected) in [
            (
                &b"\x88\xff\xff\xff\xff\xff\xff"[..],
                false,
                (H2Error::CompressionError, true),
            ),
            (b"\x08\x03abc", false, (H2Error::ProtocolError, false)),
            (b"\x08\x03103", true, (H2Error::ProtocolError, false)),
            (b"\x88\x0f\x0d\x015", true, (H2Error::ProtocolError, false)),
        ] {
            let mut kawa = make_kawa(Kind::Response);
            let mut decoder = Decoder::new();
            assert_eq!(
                decode_response_block(&mut decoder, &mut kawa, block, end_stream),
                Err(expected),
                "{block:x?}"
            );
            assert!(kawa.blocks.is_empty(), "{block:x?}");
            kawa.prepare(&mut h1::BlockConverter);
            assert!(kawa.out.is_empty(), "{block:x?}");
        }
    }

    /// RFC 9113 §4.3: a trailer block refused because it does not end the
    /// stream is decoded all the same. The connection outlives the stream,
    /// and its next blocks name the entries this one added.
    ///
    /// TO SEE THIS RED: refuse the block at the top of `decode_trailers`.
    #[test]
    fn a_trailer_block_that_does_not_end_the_stream_is_decoded_before_it_is_refused() {
        let mut decoder = Decoder::new();
        let mut kawa = make_kawa(Kind::Response);
        assert_eq!(
            decode_response_block(&mut decoder, &mut kawa, b"\x88", false),
            Ok(())
        );
        assert_eq!(
            decode_response_block(&mut decoder, &mut kawa, b"\x40\x03x-a\x01b", false),
            Err((H2Error::ProtocolError, false))
        );
        // `x-a: b`, by the index it took in the dynamic table.
        let mut next = make_kawa(Kind::Response);
        assert_eq!(
            decode_response_block(&mut decoder, &mut next, b"\x88\xbe", true),
            Ok(())
        );
        let buf = next.storage.buffer();
        assert!(next.blocks.iter().any(|block| matches!(
            block,
            Block::Header(Pair { key, val }) if key.data(buf) == b"x-a" && val.data(buf) == b"b"
        )));
    }

    #[test]
    fn test_handle_header_rejects_bad_content_length() {
        let mut pool = Pool;
        // RFC 9110 §8.6 / RFC 9113 §8.1.1: Content-Length is 1*DIGIT.
        // Whitespace, sign, trailing garbage, and non-ASCII must be rejected
        // to avoid parser-divergence against backends.
        for bad in [
            &b" 42"[..], // leading whitespace
            b"+42",      // unary plus
            b"42 ",      // trailing whitespace
            b"-1",       // negative sign
            b"",         // empty
            b"0x10",     // non-digit chars
            b"4\xFF2",   // non-ASCII byte (RFC 9113 §8.1.1: must be digits only)
        ] {
            let err = try_decode_request_headers(
                &mut pool,
                &[
                    (b":method", b"POST"),
                    (b":scheme", b"https"),
                    (b":path", b"/"),
                    (b":authority", b"example.com"),
                    (b"content-length", bad),
                ],
                true,
            );
            assert!(err.is_err(), "content-length {bad:?} must be rejected");
        }

        // Sanity: a clean digit string is accepted.
        let ok = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"POST"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"content-length", b"42"),
            ],
            false,
        );
        assert!(ok.is_ok(), "valid content-length must be accepted: {ok:?}");
    }

    /// The repeat is recognised by the field already stored, not by the body
    /// length alone: a `content-length` equal to a length that no stored
    /// field states is stored, so the message never loses the field that
    /// frames it.
    ///
    /// TO SEE THIS RED: drop `&& has_content_length(kawa)` from
    /// `write_regular_header`. The field is then taken for a repeat and
    /// dropped: `left` holds `x-other` alone.
    #[test]
    fn a_content_length_matching_a_length_without_a_field_is_stored() {
        let mut kawa = make_kawa(Kind::Request);
        // Another field is stored: only a `content-length` makes a repeat.
        assert_eq!(write_regular_header(&mut kawa, b"x-other", b"5"), Ok(()));
        kawa.body_size = BodySize::Length(5);
        assert!(
            !has_content_length(&kawa),
            "premise: no content-length is stored"
        );

        assert_eq!(
            write_regular_header(&mut kawa, b"content-length", b"5"),
            Ok(())
        );
        assert_eq!(
            stored_fields(&kawa),
            [
                (b"x-other".to_vec(), b"5".to_vec()),
                (b"content-length".to_vec(), b"5".to_vec())
            ]
        );
        assert!(has_content_length(&kawa));

        // And from there on it is a repeat.
        assert_eq!(
            write_regular_header(&mut kawa, b"Content-Length", b"5"),
            Ok(())
        );
        assert_eq!(stored_fields(&kawa).len(), 2);
    }

    // ── decode_trailers: CTL rejection ─────────────────────────────────────

    #[test]
    fn test_handle_trailer_rejects_ctl_in_value() {
        let mut kawa = make_kawa(Kind::Request);
        kawa.push_block(Block::StatusLine);
        kawa.detached.status_line = StatusLine::Request {
            version: Version::V20,
            method: Store::Static(b"GET"),
            uri: Store::Static(b"/"),
            authority: Store::Static(b"example.com"),
            path: Store::Static(b"/"),
        };
        // HPACK-encode a trailer with LF in the value.
        let mut encoder = Encoder::new();
        let mut encoded = Vec::new();
        encoder.encode_header_into((&b"x-trailer"[..], &b"val\nsmuggled"[..]), &mut encoded);
        let mut decoder = Decoder::new();
        let (_, err) = decode_trailers(
            &mut decoder,
            &mut kawa,
            &encoded,
            true,
            NO_FIELD_LIMIT,
            |_, _, _| false,
        );
        assert!(err.is_err(), "LF in trailer value must be rejected");
    }

    #[test]
    fn test_h2_cookie_value_with_equals() {
        // Cookie value containing '=' (e.g., base64-encoded token)
        let kawa = decode_request_headers(
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"cookie", b"token=abc=def=="),
            ],
            true,
        );

        assert_eq!(kawa.detached.jar.len(), 1);
        let buf = kawa.storage.buffer();
        assert_eq!(kawa.detached.jar[0].key.data(buf), b"token");
        // Split on FIRST '=' only, so value includes trailing '='
        assert_eq!(kawa.detached.jar[0].val.data(buf), b"abc=def==");
    }

    // ── host vs :authority reconciliation (RFC 9113 §8.3.1) ───────────

    #[test]
    fn test_strip_port_and_host_authority_match() {
        assert_eq!(strip_port(b"example.com"), b"example.com");
        assert_eq!(strip_port(b"example.com:8443"), b"example.com");
        assert_eq!(strip_port(b"example.com:abc"), b"example.com:abc");
        // IPv6 bracketed literals
        assert_eq!(strip_port(b"[::1]:8443"), b"[::1]");
        assert_eq!(strip_port(b"[::1]"), b"[::1]");
        assert_eq!(strip_port(b"[::1]:"), b"[::1]:");
        // Trailing colon with empty port must NOT strip (not a valid port)
        assert_eq!(strip_port(b"example.com:"), b"example.com:");

        // Both without port
        assert!(host_matches_authority(b"example.com", b"example.com"));
        // Case insensitive, same port
        assert!(host_matches_authority(b"Example.COM:80", b"example.com:80"));
        // Case insensitive, no port
        assert!(host_matches_authority(b"Example.com", b"example.com"));
        // Same explicit port
        assert!(host_matches_authority(b"example.com:80", b"example.com:80"));
        // One has port, one implicit
        assert!(host_matches_authority(b"example.com:80", b"example.com"));
        assert!(host_matches_authority(b"example.com", b"example.com:443"));
        // Different explicit ports → different origins (RFC 6454 §5)
        assert!(!host_matches_authority(
            b"example.com:80",
            b"example.com:443"
        ));
        assert!(!host_matches_authority(b"evil.com", b"example.com"));
        assert!(!host_matches_authority(b"example.com.evil", b"example.com"));
    }

    /// An IPv6 address has colons of its own: only what follows its closing
    /// bracket is a port, however long the address is.
    #[test]
    fn the_port_of_an_ipv6_address_is_not_part_of_it() {
        let address = b"[2001:db8::1]";
        assert_eq!(strip_port(b"[2001:db8::1]:8443"), address);
        assert!(host_matches_authority(b"[2001:db8::1]:8443", address));
        assert!(!host_matches_authority(b"[2001:db8::2]:8443", address));
    }

    /// RFC 3986 §3.2.3: a port is made of digits. One is enough, and with
    /// anything else among them, what follows the colon is no port.
    #[test]
    fn a_port_is_one_digit_or_more_and_nothing_else() {
        for host in ["example.com", "[::1]"] {
            for port in [":8", ":80", ":8443"] {
                let value = format!("{host}{port}");
                assert_eq!(strip_port(value.as_bytes()), host.as_bytes(), "{value}");
            }
            for no_port in [":", ":x", ":x8", ":8x", ":80x80"] {
                let value = format!("{host}{no_port}");
                assert_eq!(strip_port(value.as_bytes()), value.as_bytes(), "{value}");
            }
        }
        // The port of an address in brackets comes right behind them.
        assert_eq!(strip_port(b"[::1]x:80"), b"[::1]x:80");
    }

    #[test]
    fn test_handle_header_host_matches_authority_is_deduplicated() {
        let kawa = decode_request_headers(
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"host", b"Example.com"),
            ],
            true,
        );
        // Literal ``host`` must not be emitted as a regular Header block —
        // kawa's H1 converter serialises Host: from :authority on its own.
        let buf = kawa.storage.buffer();
        for block in kawa.blocks.iter() {
            if let Block::Header(pair) = block {
                assert!(
                    !compare_no_case(pair.key.data(buf), b"host"),
                    "literal host header must be dropped when it matches :authority"
                );
            }
        }
    }

    /// RFC 9113 §8.3.1 does not ask for `:authority`, and RFC 7540 §8.1.2.3 had
    /// the intermediaries leave it out of a request made from an HTTP/1.1 one in
    /// origin form. HAProxy does: `host` then says where the request goes.
    ///
    /// REVERT: ask for `:authority` in the presence gate of `read_head`, as for the
    /// three other pseudo-headers. The first request is refused.
    #[test]
    fn a_host_takes_the_place_of_a_missing_authority() {
        let request = |hosts: &[&'static [u8]]| {
            let mut fields = vec![REQUEST[0], REQUEST[1], REQUEST[2], (b"x-a", b"b")];
            assert!(fields.iter().all(|(name, _)| *name != b":authority"));
            fields.extend(hosts.iter().map(|host| (&b"host"[..], *host)));
            fields
        };
        let mut kawa = decode_request_headers(&request(&[b"Example.com:8443"]), true);
        assert_eq!(kawa.header(b"host"), None, "the authority says it");
        assert_eq!(
            h1_head(&mut kawa),
            "GET / HTTP/1.1\r\nHost: Example.com:8443\r\nx-a: b\r\nContent-Length: 0\r\n\r\n"
        );

        let refused = |reason| (vec![reason], FieldBlockError::Malformed);
        for (hosts, error) in [
            (&[][..], (vec![], FieldBlockError::Malformed)),
            (&[&b"a"[..], b"a"], (vec![], FieldBlockError::SeveralHosts)),
            (&[b""], refused(RejectReason::EmptyPseudo)),
            (&[b" a"], refused(RejectReason::OversizedPseudoValue)),
            (&[b"a\tb"], refused(RejectReason::OversizedPseudoValue)),
            (&[b"a\r\nb: c"], refused(RejectReason::CrlfInValue)),
        ] {
            let found = head_error(Kind::Request, &request(hosts), true, NO_FIELD_LIMIT);
            assert_eq!(found, error, "{hosts:?}");
        }
    }

    #[test]
    fn test_handle_header_host_mismatch_rejected() {
        let mut pool = Pool;
        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"host", b"evil.com"),
            ],
            true,
        );
        assert!(
            matches!(err, Err((H2Error::ProtocolError, _))),
            "host != :authority must yield PROTOCOL_ERROR, got {err:?}"
        );
    }

    #[test]
    fn test_handle_header_multiple_disagreeing_host_rejected() {
        let mut pool = Pool;
        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"host", b"example.com"),
                (b"host", b"evil.com"),
            ],
            true,
        );
        assert!(
            matches!(err, Err((H2Error::ProtocolError, _))),
            "disagreeing host headers must yield PROTOCOL_ERROR, got {err:?}"
        );
    }

    #[test]
    fn test_handle_header_host_with_port_matches_authority() {
        let kawa = decode_request_headers(
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"host", b"example.com:8443"),
            ],
            true,
        );
        let buf = kawa.storage.buffer();
        for block in kawa.blocks.iter() {
            if let Block::Header(pair) = block {
                assert!(
                    !compare_no_case(pair.key.data(buf), b"host"),
                    "literal host header must be dropped (port-stripped match)"
                );
            }
        }
    }

    #[test]
    fn test_handle_header_host_crlf_rejected() {
        let mut pool = Pool;
        let err = try_decode_request_headers(
            &mut pool,
            &[
                (b":method", b"GET"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
                (b"host", b"example.com\r\nX-Smuggled: yes"),
            ],
            true,
        );
        assert!(err.is_err(), "CRLF in host header must be rejected");
    }

    // ── H2→H1 trailer / Transfer-Encoding invariants ──────────────────────

    /// H2 request without END_STREAM and without Content-Length MUST gain
    /// `Transfer-Encoding: chunked` so the H1 backend can frame the body
    /// and any subsequent trailer HEADERS frame.
    #[test]
    fn test_h2_to_h1_body_without_content_length_forces_chunked() {
        let kawa = decode_request_headers(
            &[
                (b":method", b"POST"),
                (b":scheme", b"https"),
                (b":path", b"/upload"),
                (b":authority", b"example.com"),
            ],
            false, // body follows
        );
        assert_eq!(kawa.body_size, BodySize::Chunked);
        let buf = kawa.storage.buffer();
        let has_te_chunked = kawa.blocks.iter().any(|b| {
            matches!(b, Block::Header(Pair { key, val })
                if key.data(buf).eq_ignore_ascii_case(b"Transfer-Encoding")
                    && val.data(buf).eq_ignore_ascii_case(b"chunked"))
        });
        assert!(
            has_te_chunked,
            "H2→H1 chunked body must emit Transfer-Encoding: chunked for trailer support"
        );
    }

    /// The buffer of a message has to hold its head. Whichever field is the first
    /// not to fit, the head is refused for it alone, and only its stream is in
    /// error.
    ///
    /// TO SEE THIS RED: in `read_head`, leave out one of the two refusals of a
    /// cookie that does not fit.
    #[test]
    fn a_head_larger_than_its_buffer_is_refused() {
        let with_host = {
            let mut fields = request_with(b"cookie", b"a=b; cd").to_vec();
            fields.remove(3);
            fields.extend([(&b"x-a"[..], &b"1"[..]), (b"host", b"example.com")]);
            fields
        };
        for (kind, fields) in [
            (Kind::Request, &request_with(b"cookie", b"a=b; cd=ef")[..]),
            // The last cookie has no value: its name is the last to fit.
            (Kind::Request, &request_with(b"cookie", b"a=b; cd")),
            (Kind::Request, &with_host),
            (
                Kind::Response,
                &[(b":status", b"200"), (b"x-a", b"1"), (b"x-empty", b"")],
            ),
        ] {
            let decode_in = |room: usize| {
                let kawa = Kawa::new(kind, Buffer::new(Storage(vec![0; room])));
                decode_block_into(kawa, fields, true, NO_FIELD_LIMIT)
            };
            let (_, result, mut kawa) = decode_in(1024);
            assert_eq!(result, Ok(()), "{fields:?}");
            let size = kawa.storage.end;
            let head = h1_bytes(&mut kawa);

            for room in 0..size {
                let (report, result, kawa) = decode_in(room);
                assert_eq!(
                    (report.rejected, result),
                    (
                        vec![RejectReason::OversizedPseudoValue],
                        Err((H2Error::ProtocolError, false))
                    ),
                    "room for {room} bytes out of {size}: {fields:?}"
                );
                assert!(kawa.blocks.is_empty());
            }
            let (_, result, mut kawa) = decode_in(size);
            assert_eq!((result, h1_bytes(&mut kawa)), (Ok(()), head));
        }
    }

    /// The body of a message may fill its buffer while the peer it goes to does
    /// not read. The trailers behind it are kept whatever room is left, and are
    /// written whole however little the peer reads at a time.
    ///
    /// TO SEE THIS RED: have `store_or_own` write what fits and refuse the
    /// block for the rest, or keep a part of a field in the buffer.
    #[test]
    fn trailers_are_kept_whatever_room_the_body_leaves() {
        let fields: [(&[u8], &[u8]); 3] = [
            (b"grpc-status", b"0"),
            (b"grpc-message", b" all is well "),
            (b"x-empty", b""),
        ];
        let kept = fields.map(|(name, value)| (name.to_owned(), trim_ows(value).to_owned()));
        let size: usize = kept
            .iter()
            .map(|(name, value)| name.len() + value.len())
            .sum();
        let body = b"0123456789abcdef".repeat(4);
        for room in 0..=size + 1 {
            let mut kawa: Message = Kawa::new(
                Kind::Response,
                Buffer::new(Storage(vec![0; body.len() + room])),
            );
            kawa.storage.write_all(&body).expect("the body fits");
            kawa.storage.head = kawa.storage.end;
            kawa.body_size = BodySize::Chunked;
            kawa.push_block(Block::ChunkHeader(ChunkHeader {
                length: Store::Static(b"40"),
            }));
            kawa.push_block(Block::Chunk(Chunk {
                data: Store::Slice(Slice {
                    start: 0,
                    len: body.len() as u32,
                }),
            }));
            kawa.push_block(Block::Flags(Flags {
                end_body: false,
                end_chunk: true,
                end_header: false,
                end_stream: false,
            }));

            let (result, report, _) = run_trailer(&mut kawa, &fields);
            assert_eq!(result, Ok(()), "room for {room} bytes");
            assert_eq!(report, FieldBlockReport::default());
            assert!(kawa.is_terminated());
            assert_eq!(stored_fields(&kawa), kept, "room for {room} bytes");
            assert_eq!(
                &kawa.storage.buffer()[..body.len()],
                body,
                "the body is untouched"
            );
            // What the buffer holds past the body is what the fields refer to:
            // a name or a value is there whole or not at all.
            let in_buffer: usize = kawa
                .blocks
                .iter()
                .filter_map(|block| match block {
                    Block::Header(pair) => Some([&pair.key, &pair.val]),
                    _ => None,
                })
                .flatten()
                .filter(|store| matches!(store, Store::Slice(_)))
                .map(Store::len)
                .sum();
            assert_eq!(kawa.storage.end, body.len() + in_buffer);
            assert_eq!(in_buffer == size, room >= size, "room for {room} bytes");

            kawa.prepare(&mut h1::BlockConverter);
            let mut written = Vec::new();
            while !kawa.is_completed() {
                // The buffer moves its bytes to its start as they are consumed.
                let step: Vec<u8> = kawa
                    .as_io_slice()
                    .iter()
                    .flat_map(|slice| slice.to_vec())
                    .take(7)
                    .collect();
                assert!(!step.is_empty(), "a message to write holds bytes");
                written.extend_from_slice(&step);
                kawa.consume(step.len());
            }
            let mut expected = b"40\r\n".to_vec();
            expected.extend_from_slice(&body);
            expected.extend_from_slice(
                b"\r\n0\r\ngrpc-status: 0\r\ngrpc-message: all is well\r\nx-empty: \r\n\r\n",
            );
            assert_eq!(
                String::from_utf8_lossy(&written),
                String::from_utf8_lossy(&expected),
                "room for {room} bytes"
            );
        }
    }

    /// A trailer block ends a chunked body with the last chunk `0\r\n`
    /// before its fields (RFC 9112 §7.1), in both directions an H2 peer
    /// sends trailers to an H1 one: a request towards an H1 backend and a
    /// response from an H2 backend towards an H1 client. Without it the
    /// first trailer field stands where the H1 peer reads a chunk-size line.
    ///
    /// TO SEE THIS RED: remove the `end_body` `Flags` block `decode_trailers`
    /// queues before the trailer fields.
    #[test]
    fn handle_trailer_follows_the_last_chunk_on_h1() {
        for kind in [Kind::Request, Kind::Response] {
            assert_eq!(
                h1_body_after_trailer(kind, &[(b"grpc-status", b"0")]),
                "5\r\nhello\r\n0\r\ngrpc-status: 0\r\n\r\n",
                "{kind:?}: the trailer section must follow the last chunk"
            );
        }
    }

    /// H2 request declaring Content-Length keeps the Length framing: the
    /// H1 backend cannot receive trailers in this case (RFC 9110 §6.5 —
    /// trailers require chunked transfer-coding), and we document that
    /// the caller must drop trailers rather than retro-fit Transfer-Encoding
    /// once the request headers have already gone out on the wire.
    #[test]
    fn test_h2_to_h1_body_with_content_length_keeps_length_framing() {
        let kawa = decode_request_headers(
            &[
                (b":method", b"POST"),
                (b":scheme", b"https"),
                (b":path", b"/upload"),
                (b":authority", b"example.com"),
                (b"content-length", b"42"),
            ],
            false,
        );
        assert_eq!(kawa.body_size, BodySize::Length(42));
        let buf = kawa.storage.buffer();
        let has_te = kawa.blocks.iter().any(|b| {
            matches!(b, Block::Header(Pair { key, .. })
                if key.data(buf).eq_ignore_ascii_case(b"Transfer-Encoding"))
        });
        assert!(
            !has_te,
            "Transfer-Encoding must not be retro-fitted when Content-Length was declared"
        );
    }

    // ── What a refusal tells its caller ───────────────────────────────────

    const REQUEST: [(&[u8], &[u8]); 4] = [
        (b":method", b"GET"),
        (b":scheme", b"https"),
        (b":path", b"/"),
        (b":authority", b"example.com"),
    ];

    /// `REQUEST` with `value` for the pseudo-header `name`.
    fn request_line_with(name: &[u8], value: &'static [u8]) -> Vec<(&'static [u8], &'static [u8])> {
        let mut fields = REQUEST.to_vec();
        for field in &mut fields {
            if field.0 == name {
                field.1 = value;
            }
        }
        fields
    }

    fn head_error(
        kind: Kind,
        fields: &[(&[u8], &[u8])],
        end_stream: bool,
        limits: FieldBlockLimits,
    ) -> (Vec<RejectReason>, FieldBlockError) {
        let mut kawa = make_kawa(kind);
        let (report, status) = decode_head(
            &mut Decoder::new(),
            &mut kawa,
            &encode(fields.iter().copied()),
            end_stream,
            limits,
            &mut h1::NoCallbacks,
        );
        assert!(kawa.blocks.is_empty(), "a refused head leaves no block");
        (report.rejected, status.expect_err("the head is refused"))
    }

    /// Each way to refuse a head has its own error, and the reason of a refused
    /// field is told beside it, once.
    #[test]
    fn a_refused_head_says_why() {
        type Case = (
            &'static str,
            Kind,
            bool,
            Vec<(&'static [u8], &'static [u8])>,
            Vec<RejectReason>,
            FieldBlockError,
        );
        let request = |extra: &[(&'static [u8], &'static [u8])]| {
            let mut fields = REQUEST.to_vec();
            fields.extend_from_slice(extra);
            fields
        };
        let cases: Vec<Case> = vec![
            (
                "CONNECT",
                Kind::Request,
                true,
                request_line_with(b":method", b"CONNECT"),
                vec![RejectReason::ConnectMethod],
                FieldBlockError::Connect,
            ),
            (
                "CONNECT with no path",
                Kind::Request,
                true,
                vec![
                    (b":method", b"connect"),
                    (b":authority", b"example.com:443"),
                ],
                vec![RejectReason::ConnectMethod],
                FieldBlockError::Connect,
            ),
            (
                "CONNECT refused for another field",
                Kind::Request,
                true,
                vec![(b":method", b"CONNECT"), (b":protocol", b"websocket")],
                vec![RejectReason::UnknownPseudo],
                FieldBlockError::Malformed,
            ),
            (
                "path in absolute form",
                Kind::Request,
                true,
                request_line_with(b":path", b"http://example.com/"),
                vec![],
                FieldBlockError::InvalidPathForm,
            ),
            (
                "* without OPTIONS",
                Kind::Request,
                true,
                request_line_with(b":path", b"*"),
                vec![],
                FieldBlockError::InvalidPathForm,
            ),
            (
                "pseudo-header missing",
                Kind::Request,
                true,
                REQUEST[..3].to_vec(),
                vec![],
                FieldBlockError::Malformed,
            ),
            (
                "two equal hosts",
                Kind::Request,
                true,
                request(&[(b"host", b"example.com"), (b"host", b"example.com")]),
                vec![],
                FieldBlockError::SeveralHosts,
            ),
            (
                "another host",
                Kind::Request,
                true,
                request(&[(b"host", b"example.org")]),
                vec![],
                FieldBlockError::HostNotAuthority,
            ),
            (
                "two lengths",
                Kind::Request,
                false,
                request(&[(b"content-length", b"1"), (b"content-length", b"2")]),
                vec![RejectReason::ClTeConflict],
                FieldBlockError::Malformed,
            ),
            (
                "a length and no body",
                Kind::Request,
                true,
                request(&[(b"content-length", b"3")]),
                vec![],
                FieldBlockError::MissingBody { length: 3 },
            ),
            (
                "101",
                Kind::Response,
                false,
                vec![(b":status", b"101")],
                vec![RejectReason::InvalidStatus],
                FieldBlockError::SwitchingProtocols,
            ),
            (
                "interim response that ends the stream",
                Kind::Response,
                true,
                vec![(b":status", b"103")],
                vec![RejectReason::InvalidStatus],
                FieldBlockError::InterimEndsStream,
            ),
            (
                "no status",
                Kind::Response,
                true,
                vec![(b"x-a", b"b")],
                vec![],
                FieldBlockError::Malformed,
            ),
        ];
        for (label, kind, end_stream, fields, rejected, error) in cases {
            assert_eq!(
                head_error(kind, &fields, end_stream, NO_FIELD_LIMIT),
                (rejected, error),
                "{label}"
            );
            assert_eq!(error.code(), H2Error::ProtocolError, "{label}");
            assert!(!error.is_connection_error(), "{label}");
        }
    }

    /// The name of a field is in lower case (RFC 9113 §8.2.1), and no
    /// pseudo-header is defined under another spelling (§8.3).
    ///
    /// REVERT: in `read_head`, compare these five names with `compare_no_case`
    /// again. `a refused head leaves no block`: the first one is accepted.
    #[test]
    fn a_pseudo_header_in_capitals_is_unknown() {
        let unknown = (
            vec![RejectReason::UnknownPseudo],
            FieldBlockError::Malformed,
        );
        for (at, name) in [b":METHOD".as_slice(), b":Scheme", b":patH", b":Authority"]
            .into_iter()
            .enumerate()
        {
            let mut fields = REQUEST.to_vec();
            assert!(fields[at].0.eq_ignore_ascii_case(name));
            fields[at].0 = name;
            let error = head_error(Kind::Request, &fields, true, NO_FIELD_LIMIT);
            assert_eq!(error, unknown, "{name:?}");
        }
        let fields: [(&[u8], &[u8]); 1] = [(b":Status", b"200")];
        let error = head_error(Kind::Response, &fields, true, NO_FIELD_LIMIT);
        assert_eq!(error, unknown);
    }

    /// A field name is a token (RFC 9110 §5.6.2) in lower case (RFC 9113 §8.2.1).
    /// Over HTTP/1.1 any other byte could end the name, or the line.
    ///
    /// TO SEE THIS RED: in `has_invalid_name_byte`, look for upper-case letters
    /// alone.
    #[test]
    fn a_field_name_is_a_token_in_lower_case() {
        const TOKEN: &[u8] = b"!#$%&'*+-.^_`|~0123456789abcdefghijklmnopqrstuvwxyz";
        let malformed = (
            vec![RejectReason::InvalidNameByte],
            FieldBlockError::Malformed,
        );
        for byte in 0..=u8::MAX {
            let name = [b'x', byte, b'y'];
            let field: (&[u8], &[u8]) = (&name, b"1");
            let request: Vec<_> = REQUEST.iter().copied().chain([field]).collect();
            let response = [(&b":status"[..], &b"200"[..]), field];
            for (kind, head) in [
                (Kind::Request, &request[..]),
                (Kind::Response, &response[..]),
            ] {
                let mut past_head = kawa_past_headers(kind);
                if TOKEN.contains(&byte) {
                    let (_, result, kawa) = decode_block(kind, head, false);
                    assert_eq!(result, Ok(()), "{byte:#04x}");
                    assert_eq!(
                        stored_value(&stored_fields(&kawa), &name).as_deref(),
                        Some(&b"1"[..]),
                        "{byte:#04x}"
                    );
                    let (result, _, kept) = run_trailer(&mut past_head, &[field]);
                    assert_eq!((result, kept), (Ok(()), vec![name.to_vec()]), "{byte:#04x}");
                } else {
                    let error = head_error(kind, head, false, NO_FIELD_LIMIT);
                    assert_eq!(error, malformed, "{byte:#04x}");
                    let (result, report, kept) = run_trailer(&mut past_head, &[field]);
                    assert_eq!(
                        (result, report.rejected, kept),
                        (
                            Err((H2Error::ProtocolError, false)),
                            malformed.0.clone(),
                            vec![]
                        ),
                        "{byte:#04x}"
                    );
                }
            }
        }
    }

    /// `:method` is a token (RFC 9110 §9.1), in either case. A space in it would
    /// begin the target of an HTTP/1.1 request line.
    ///
    /// TO SEE THIS RED: in `read_head`, drop the check that each byte of a
    /// `:method` is one of a token.
    #[test]
    fn a_method_is_a_token() {
        const TOKEN: &[u8] =
            b"!#$%&'*+-.^_`|~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        for byte in 0..=u8::MAX {
            let method = [b'G', byte, b'T'];
            let mut fields: Vec<(&[u8], &[u8])> = REQUEST.to_vec();
            fields[0].1 = &method;
            if TOKEN.contains(&byte) {
                let (_, result, mut kawa) = decode_block(Kind::Request, &fields, true);
                assert_eq!(result, Ok(()), "{byte:#04x}");
                let line = [&method, &b" / HTTP/1.1\r\n"[..]].concat();
                assert!(h1_bytes(&mut kawa).starts_with(&line), "{byte:#04x}");
            } else {
                let (reasons, error) = head_error(Kind::Request, &fields, true, NO_FIELD_LIMIT);
                assert_eq!(
                    (reasons.len(), error),
                    (1, FieldBlockError::Malformed),
                    "{byte:#04x}"
                );
            }
        }
    }

    /// A value may hold a tab (RFC 9110 §5.5). That of a pseudo-header may not:
    /// it becomes part of a request line, which some servers cut at a tab as
    /// they do at a space (RFC 9112 §3).
    ///
    /// TO SEE THIS RED: in `has_invalid_pseudo_value_byte`, leave out 0x09.
    #[test]
    fn a_tab_is_refused_in_a_pseudo_header_alone() {
        for (at, value, reason) in [
            (0, &b"G\tT"[..], RejectReason::InvalidMethod),
            (1, b"https\t", RejectReason::InvalidScheme),
            (2, b"/a\tb", RejectReason::OversizedPseudoValue),
            (3, b"example\t.com", RejectReason::OversizedPseudoValue),
        ] {
            let mut fields = REQUEST.to_vec();
            fields[at].1 = value;
            assert_eq!(
                head_error(Kind::Request, &fields, true, NO_FIELD_LIMIT),
                (vec![reason], FieldBlockError::Malformed),
                "{value:?}"
            );
        }
        let (_, result, kawa) = decode_block(Kind::Request, &request_with(b"x-a", b"a\tb"), true);
        assert_eq!(result, Ok(()));
        assert_eq!(
            stored_value(&stored_fields(&kawa), b"x-a").as_deref(),
            Some(&b"a\tb"[..])
        );
    }

    /// `:status` is the only pseudo-header of a response (RFC 9113 §8.3.2). One
    /// that is unknown, or that a request alone may have, is refused wherever it
    /// stands, and so is a second `:status`.
    ///
    /// TO SEE THIS RED: in `read_head`, take out the branch that refuses the
    /// pseudo-headers of a response other than `:status`.
    #[test]
    fn a_response_has_no_other_pseudo_header_than_its_status() {
        const STATUS: (&[u8], &[u8]) = (b":status", b"200");
        let error = |fields: &[(&[u8], &[u8])]| {
            let (reasons, error) = head_error(Kind::Response, fields, false, NO_FIELD_LIMIT);
            assert_eq!(error, FieldBlockError::Malformed, "{fields:?}");
            assert_eq!(error.code(), H2Error::ProtocolError);
            assert!(!error.is_connection_error());
            reasons
        };
        for (name, value) in [
            (&b":method"[..], &b"GET"[..]),
            (b":scheme", b"https"),
            (b":authority", b"example.com"),
            (b":path", b"/"),
            (b":protocol", b"websocket"),
            (b":unknown", b"1"),
            (b":", b"1"),
        ] {
            let other = (name, value);
            for fields in [
                &[STATUS, other][..],
                &[other, STATUS],
                &[STATUS, (b"x-a", b"1"), other],
            ] {
                assert_eq!(error(fields), [RejectReason::UnknownPseudo], "{fields:?}");
            }
            assert_eq!(error(&[other]), [RejectReason::UnknownPseudo], "{name:?}");
        }
        assert_eq!(error(&[STATUS, STATUS]), [RejectReason::DuplicatePseudo]);
        let request = [&REQUEST[..], &[STATUS]].concat();
        assert_eq!(
            head_error(Kind::Request, &request, true, NO_FIELD_LIMIT),
            (
                vec![RejectReason::UnknownPseudo],
                FieldBlockError::Malformed
            ),
            "nor has a request one"
        );
    }

    /// A length that the machine cannot hold is not cut to one that it can: the
    /// next reader would find another end to the body.
    ///
    /// TO SEE THIS RED: in `write_regular_header`, take `usize::MAX` for the
    /// lengths above it.
    #[test]
    fn a_length_too_large_for_an_integer_is_refused() {
        let largest = usize::MAX.to_string();
        // One more is the number of the values an integer can take.
        let one_more = (usize::MAX as u128 + 1).to_string();
        let zeros = "0".repeat(100);
        for (length, expected) in [
            (largest.to_owned(), Some(usize::MAX)),
            (format!("{zeros}{largest}"), Some(usize::MAX)),
            (one_more.to_owned(), None),
            (format!("{zeros}{one_more}"), None),
            (format!("{largest}0"), None),
            ("9".repeat(1000), None),
        ] {
            let field: (&[u8], &[u8]) = (b"content-length", length.as_bytes());
            let request: Vec<_> = REQUEST.iter().copied().chain([field]).collect();
            let response = [(&b":status"[..], &b"200"[..]), field];
            for (kind, fields) in [
                (Kind::Request, &request[..]),
                (Kind::Response, &response[..]),
            ] {
                if let Some(expected) = expected {
                    let (_, result, kawa) = decode_block(kind, fields, false);
                    assert_eq!(result, Ok(()), "{length}");
                    assert_eq!(kawa.body_size, BodySize::Length(expected), "{length}");
                } else {
                    assert_eq!(
                        head_error(kind, fields, false, NO_FIELD_LIMIT),
                        (vec![RejectReason::DuplicateCl], FieldBlockError::Malformed),
                        "{length}"
                    );
                }
            }
        }
    }

    /// A path that holds a space or a fragment is refused, and it is not kept for
    /// the access log.
    #[test]
    fn a_path_with_a_space_or_a_fragment_is_told() {
        for path in [&b"/a b"[..], b"/a ", b"/a#b"] {
            let fields = request_line_with(b":path", path);
            assert_eq!(
                head_error(Kind::Request, &fields, true, NO_FIELD_LIMIT),
                (vec![RejectReason::InvalidPath], FieldBlockError::Malformed)
            );
            let (_, _, kawa) = decode_block(Kind::Request, &fields, true);
            assert!(matches!(
                kawa.detached.status_line,
                StatusLine::Request {
                    path: Store::Empty,
                    ..
                }
            ));
        }
    }

    /// A request without a method is no CONNECT, and no OPTIONS that could ask
    /// for `*`.
    #[test]
    fn a_request_without_a_method_is_malformed() {
        for (path, error) in [
            (&b"/"[..], FieldBlockError::Malformed),
            (b"*", FieldBlockError::InvalidPathForm),
        ] {
            let mut fields = request_line_with(b":path", path);
            fields.retain(|(name, _)| *name != b":method");
            assert_eq!(
                head_error(Kind::Request, &fields, true, NO_FIELD_LIMIT),
                (vec![], error)
            );
        }
    }

    /// No pseudo-header follows a field (RFC 9113 §8.3), `cookie` and `host`
    /// included, which are not stored with the others.
    #[test]
    fn no_pseudo_header_follows_a_field() {
        let refused = (
            vec![RejectReason::PseudoAfterRegular],
            FieldBlockError::Malformed,
        );
        for field in [
            (&b"cookie"[..], &b"a=1"[..]),
            (b"host", b"example.com"),
            (b"x-a", b"1"),
        ] {
            let mut fields = REQUEST.to_vec();
            fields.insert(3, field);
            let error = head_error(Kind::Request, &fields, true, NO_FIELD_LIMIT);
            assert_eq!(error, refused, "{field:?}");
        }
        let fields = [(&b"x-a"[..], &b"1"[..]), (b":status", b"200")];
        let error = head_error(Kind::Response, &fields, true, NO_FIELD_LIMIT);
        assert_eq!(error, refused);
    }

    /// A status is three digits (RFC 9110 §15), and nothing a parser of numbers
    /// would take as well.
    #[test]
    fn a_status_that_is_not_three_digits_is_told() {
        for status in [&b"20"[..], b"2000", b"0200", b"+20", b"2 0", b"20x"] {
            assert_eq!(
                head_error(
                    Kind::Response,
                    &[(b":status", status)],
                    true,
                    NO_FIELD_LIMIT
                ),
                (
                    vec![RejectReason::InvalidStatus],
                    FieldBlockError::Malformed
                ),
                "{status:?}"
            );
        }
    }

    /// The field that passes the limit is only counted: what it holds is no
    /// reason of its own.
    #[test]
    fn a_field_past_the_limit_is_not_looked_at() {
        let mut fields = REQUEST.to_vec();
        fields.push((b"x-a", b"\r\n"));
        let limits = FieldBlockLimits {
            max_fields: 4,
            ..NO_FIELD_LIMIT
        };
        assert_eq!(
            head_error(Kind::Request, &fields, true, limits),
            (
                vec![RejectReason::TooManyHeaderFields],
                FieldBlockError::TooManyFields { count: 5, max: 4 }
            )
        );
    }

    /// The crumb of a cookie that passes the limit is not stored, and those
    /// behind it are not read.
    #[test]
    fn the_crumbs_past_the_limit_are_not_stored() {
        let mut fields = REQUEST.to_vec();
        fields.push((b"cookie", b"a=1; b=2; c=3; d=4; e=5"));
        let limits = FieldBlockLimits {
            max_fields: 6,
            ..NO_FIELD_LIMIT
        };
        assert_eq!(
            head_error(Kind::Request, &fields, true, limits),
            (
                vec![RejectReason::TooManyHeaderFields],
                FieldBlockError::TooManyFields { count: 7, max: 6 }
            )
        );
        let (_, _, kawa) = decode_block_within(Kind::Request, &fields, true, limits);
        assert_eq!(kawa.detached.jar.len(), 2);
    }

    /// Only 100 to 199 are interim (RFC 9110 §15.2). Such a response is whole with
    /// its head, but does not end its stream, and it has no length. Those next to
    /// them are ordinary: 099, which has no meaning, is read as it is.
    #[test]
    fn a_response_is_interim_from_100_to_199() {
        for (status, interim) in [
            (&b"099"[..], false),
            (b"100", true),
            (b"199", true),
            (b"200", false),
        ] {
            let fields = [(&b":status"[..], status), (b"content-length", b"5")];
            let (report, result, kawa) = decode_block(Kind::Response, &fields, false);
            assert_eq!(result, Ok(()), "{status:?}");
            assert_eq!(report.content_length_elided, interim, "{status:?}");
            assert_eq!(kawa.is_terminated(), interim, "{status:?}");
            let body = if interim {
                BodySize::Empty
            } else {
                BodySize::Length(5)
            };
            assert_eq!(kawa.body_size, body, "{status:?}");

            let (_, result, _) = decode_block(Kind::Response, &fields[..1], true);
            let expected = if interim {
                Err((H2Error::ProtocolError, false))
            } else {
                Ok(())
            };
            assert_eq!(result, expected, "{status:?}");
        }
    }

    /// The callback knows that a request was a HEAD, and marks its response as whole.
    /// The stream still goes on until the backend ends it, except behind an interim
    /// response, which is whole with its head.
    #[test]
    fn a_response_to_head_waits_for_the_end_of_its_stream() {
        struct ToHead;
        impl ParserCallbacks<Storage> for ToHead {
            fn on_headers(&mut self, kawa: &mut Message) {
                kawa.parsing_phase = ParsingPhase::Terminated;
            }
        }
        for (status, phase) in [
            (&b"099"[..], ParsingPhase::Body),
            (b"100", ParsingPhase::Terminated),
            (b"199", ParsingPhase::Terminated),
            (b"200", ParsingPhase::Body),
        ] {
            let mut kawa = make_kawa(Kind::Response);
            let (_, result) = decode_head(
                &mut Decoder::new(),
                &mut kawa,
                &encode([(&b":status"[..], status)]),
                false,
                NO_FIELD_LIMIT,
                &mut ToHead,
            );
            assert_eq!((result, kawa.parsing_phase), (Ok(()), phase), "{status:?}");
        }
    }

    /// A message whose head ends its stream has a body of length 0, unless it can
    /// have none. HTTP/2 carries no reason phrase (RFC 9113 §8.3.2), so a response
    /// gets one for HTTP/1.1.
    #[test]
    fn a_head_that_ends_its_stream_has_a_length_of_zero() {
        let (_, result, kawa) = decode_block(Kind::Request, &REQUEST, true);
        assert_eq!((result, kawa.body_size), (Ok(()), BodySize::Length(0)));
        for (status, body, head) in [
            (
                &b"200"[..],
                BodySize::Length(0),
                "HTTP/1.1 200 FromH2\r\nContent-Length: 0\r\n\r\n",
            ),
            (b"204", BodySize::Empty, "HTTP/1.1 204 FromH2\r\n\r\n"),
            (b"304", BodySize::Empty, "HTTP/1.1 304 FromH2\r\n\r\n"),
        ] {
            let (_, result, mut kawa) = decode_block(Kind::Response, &[(b":status", status)], true);
            assert_eq!((result, kawa.body_size), (Ok(()), body), "{status:?}");
            assert_eq!(h1_head(&mut kawa), head);
        }
    }

    /// The limits hold for a head and for trailers, and the error tells how far
    /// the block went. A block exactly at its limits is accepted.
    #[test]
    fn the_limits_of_a_field_block_are_exact() {
        // `x: ` weighs 1 + 0 + 32 bytes.
        let field: (&[u8], &[u8]) = (b"x", b"");
        let head = |count: usize| {
            let mut fields: Vec<(&[u8], &[u8])> = vec![(b":status", b"200")];
            fields.resize(1 + count, field);
            fields
        };
        // `:status: 200` weighs 7 + 3 + 32.
        let limits = FieldBlockLimits {
            max_list_size: 42 + 33 * 3,
            max_fields: 4,
        };
        let (_, result, _) = decode_block_within(Kind::Response, &head(3), true, limits);
        assert_eq!(result, Ok(()));
        assert_eq!(
            head_error(Kind::Response, &head(4), true, limits),
            (
                vec![RejectReason::HeaderListOverBudget],
                FieldBlockError::ListTooLarge {
                    size: 42 + 33 * 4,
                    max: limits.max_list_size
                }
            )
        );
        let limits = FieldBlockLimits {
            max_list_size: usize::MAX,
            ..limits
        };
        assert_eq!(
            head_error(Kind::Response, &head(4), true, limits),
            (
                vec![RejectReason::TooManyHeaderFields],
                FieldBlockError::TooManyFields { count: 5, max: 4 }
            )
        );

        let trailers = |count: usize, limits: FieldBlockLimits| {
            let (report, status) = decode_trailers(
                &mut Decoder::new(),
                &mut kawa_past_headers(Kind::Request),
                &encode(vec![field; count]),
                true,
                limits,
                |_, _, _| false,
            );
            (report.rejected, status)
        };
        assert_eq!(trailers(4, limits), (vec![], Ok(())));
        let too_many = FieldBlockError::TooManyFields { count: 5, max: 4 };
        assert_eq!(
            trailers(5, limits),
            (vec![RejectReason::TooManyHeaderFields], Err(too_many))
        );
        assert_eq!(too_many.code(), H2Error::EnhanceYourCalm);
        let limits = FieldBlockLimits {
            max_list_size: 33 * 2,
            ..limits
        };
        assert_eq!(trailers(2, limits), (vec![], Ok(())));
        let too_large = FieldBlockError::ListTooLarge {
            size: 33 * 3,
            max: 33 * 2,
        };
        assert_eq!(
            trailers(3, limits),
            (vec![RejectReason::HeaderListOverBudget], Err(too_large))
        );
        assert_eq!(too_large.code(), H2Error::EnhanceYourCalm);
    }

    /// The trailers behind the one that passed a limit are only decoded, for the
    /// HPACK table: the error tells where the block passed it.
    #[test]
    fn a_limit_is_told_where_the_trailers_passed_it() {
        let too_many = FieldBlockError::TooManyFields { count: 5, max: 4 };
        let too_large = FieldBlockError::ListTooLarge { size: 99, max: 66 };
        for (max_fields, max_list_size, expected) in
            [(4, usize::MAX, too_many), (usize::MAX, 66, too_large)]
        {
            // `x: ` weighs 1 + 0 + 32 bytes.
            let (report, status) = decode_trailers(
                &mut Decoder::new(),
                &mut kawa_past_headers(Kind::Request),
                &encode([(&b"x"[..], &b""[..]); 9]),
                true,
                FieldBlockLimits {
                    max_list_size,
                    max_fields,
                },
                |_, _, _| false,
            );
            assert_eq!(status, Err(expected));
            assert_eq!(report.rejected.len(), 1);
        }
    }

    /// A block that does not decode is an error of the connection, in a head
    /// and in trailers.
    #[test]
    fn a_block_that_does_not_decode_is_a_connection_error() {
        // An index past the static table, with an empty dynamic one.
        let block = b"\xbe";
        let (_, head) = decode_head(
            &mut Decoder::new(),
            &mut make_kawa(Kind::Request),
            block,
            true,
            NO_FIELD_LIMIT,
            &mut h1::NoCallbacks,
        );
        let (_, trailers) = decode_trailers(
            &mut Decoder::new(),
            &mut kawa_past_headers(Kind::Request),
            block,
            true,
            NO_FIELD_LIMIT,
            |_, _, _| false,
        );
        for status in [head, trailers] {
            assert!(
                matches!(status, Err(FieldBlockError::Hpack(_))),
                "{status:?}"
            );
            assert_eq!(verdict(status), Err((H2Error::CompressionError, true)));
        }
    }

    /// A refused request keeps in its start line what an access log names, but
    /// not an authority that `host` disputes.
    #[test]
    fn a_refused_request_keeps_its_method_and_its_path() {
        for (extra, authority) in [
            ((&b"te"[..], &b"gzip"[..]), Some(&b"example.com"[..])),
            ((b":authority", b"example.org"), None),
            ((b"host", b"example.org"), None),
        ] {
            let mut fields = REQUEST.to_vec();
            fields.push(extra);
            let (_, result, kawa) = decode_block(Kind::Request, &fields, true);
            assert_eq!(result, Err((H2Error::ProtocolError, false)));
            assert!(kawa.is_error());
            let buffer = kawa.storage.buffer();
            match &kawa.detached.status_line {
                StatusLine::Request {
                    method,
                    uri,
                    authority: kept,
                    path,
                    ..
                } => {
                    assert_eq!(method.data_opt(buffer), Some(&b"GET"[..]));
                    assert_eq!(path.data_opt(buffer), Some(&b"/"[..]));
                    assert_eq!(kept.data_opt(buffer), authority);
                    assert!(uri.is_empty());
                }
                line => panic!("the refused request line is recorded, got {line:?}"),
            }
        }
    }

    /// The last `priority` of a request is reported, even when the request is
    /// refused for a later field.
    #[test]
    fn the_priority_of_a_request_is_reported() {
        let priority = |extra: &[(&'static [u8], &'static [u8])]| {
            let mut fields = REQUEST.to_vec();
            fields.extend_from_slice(extra);
            let (report, result, _) = decode_block(Kind::Request, &fields, true);
            (report.priority, result.is_ok())
        };
        assert_eq!(priority(&[]), (None, true));
        assert_eq!(
            priority(&[(b"priority", b"u=1, i")]),
            (Some((1, true)), true)
        );
        assert_eq!(
            priority(&[(b"priority", b"u=1, i"), (b"priority", b"u=5")]),
            (Some((5, false)), true)
        );
        assert_eq!(
            priority(&[(b"priority", b"u=1"), (b"te", b"gzip")]),
            (Some((1, false)), false)
        );
    }

    /// A `content-length: 0` ends a request with its head, even though its stream
    /// goes on. A response waits for the end of its stream.
    #[test]
    fn a_request_of_length_zero_is_whole_with_its_head() {
        const LENGTH: (&[u8], &[u8]) = (b"content-length", b"0");
        let request: Vec<_> = REQUEST.iter().copied().chain([LENGTH]).collect();
        let (_, result, kawa) = decode_block(Kind::Request, &request, false);
        assert_eq!((result, kawa.is_terminated()), (Ok(()), true));

        let response = [(&b":status"[..], &b"200"[..]), LENGTH];
        let (_, result, kawa) = decode_block(Kind::Response, &response, false);
        assert_eq!((result, kawa.is_terminated()), (Ok(()), false));
    }

    /// A 1xx or a 204 loses its `content-length`, and the report says so. A 304
    /// keeps its own.
    #[test]
    fn a_response_with_no_content_loses_its_length() {
        for (status, elided) in [
            (&b"103"[..], true),
            (b"204", true),
            (b"304", false),
            (b"200", false),
        ] {
            let fields = [(&b":status"[..], status), (b"content-length", b"0")];
            let (report, result, kawa) = decode_block(Kind::Response, &fields, false);
            assert_eq!(result, Ok(()));
            assert_eq!(report.content_length_elided, elided, "{status:?}");
            assert_eq!(
                stored_value(&stored_fields(&kawa), b"content-length").is_none(),
                elided,
                "{status:?}"
            );
        }
    }

    /// `elide` leaves a trailer field out of the message. It is asked for the
    /// valid fields only, by their name and their value, with the side of the
    /// message.
    #[test]
    fn a_trailer_field_is_left_out_when_the_caller_says_so() {
        let mut asked = Vec::new();
        let mut kawa = kawa_past_headers(Kind::Request);
        let limits = FieldBlockLimits {
            max_fields: 2,
            ..NO_FIELD_LIMIT
        };
        let mut decode = |fields: &[(&[u8], &[u8])], kawa: &mut Message| {
            let (report, status) = decode_trailers(
                &mut Decoder::new(),
                kawa,
                &encode(fields.iter().copied()),
                true,
                limits,
                |kind, name, value| {
                    asked.push((kind, name.to_vec(), value.to_vec()));
                    name == b"host" || value == b"out"
                },
            );
            assert_eq!(report.priority, None);
            status
        };
        assert_eq!(
            decode(&[(b"host", b"a"), (b"x-sum", b"1")], &mut kawa),
            Ok(())
        );
        assert_eq!(stored_fields(&kawa), [(b"x-sum".to_vec(), b"1".to_vec())]);
        // The value is the one that would be kept, without the space around it.
        let mut kawa = kawa_past_headers(Kind::Request);
        assert_eq!(
            decode(&[(b"x-sum", b" out\t"), (b"x-sum", b" in ")], &mut kawa),
            Ok(())
        );
        assert_eq!(stored_fields(&kawa), [(b"x-sum".to_vec(), b"in".to_vec())]);
        // A field left out still counts.
        assert_eq!(
            decode(
                &[(b"host", b"a"), (b"host", b"b"), (b"x-sum", b"1")],
                &mut kawa_past_headers(Kind::Request)
            ),
            Err(FieldBlockError::TooManyFields { count: 3, max: 2 })
        );
        // What HTTP/2 forbids is refused, not left out.
        assert_eq!(
            decode(
                &[(b"connection", b"close")],
                &mut kawa_past_headers(Kind::Response)
            ),
            Err(FieldBlockError::Malformed)
        );
        let expected = [
            ("host", "a"),
            ("x-sum", "1"),
            ("x-sum", "out"),
            ("x-sum", "in"),
            ("host", "a"),
            ("host", "b"),
        ];
        assert_eq!(
            asked,
            expected.map(|(name, value)| (
                Kind::Request,
                name.as_bytes().to_vec(),
                value.as_bytes().to_vec()
            ))
        );
    }

    /// The first field that is refused in a trailer section is the one that is
    /// told. Those behind it are only decoded.
    #[test]
    fn a_trailer_section_is_refused_for_one_reason() {
        let fields: [(&[u8], &[u8]); 2] = [(b":path", b"/"), (b"te", b"gzip")];
        let mut kawa = kawa_past_headers(Kind::Request);
        let (verdict, report, kept) = run_trailer(&mut kawa, &fields);
        assert_eq!(verdict, Err((H2Error::ProtocolError, false)));
        assert_eq!(report.rejected, [RejectReason::UnknownPseudo]);
        assert!(kept.is_empty());
    }

    /// A `content-length` repeated with one value is stored once, before the
    /// body it announces, as `kawa::h1` stores it.
    #[test]
    fn a_repeated_length_is_stored_once() {
        let mut fields = REQUEST.to_vec();
        fields.extend_from_slice(&[(b"content-length", b"5"), (b"content-length", b"5")]);
        let (report, result, kawa) = decode_block(Kind::Request, &fields, false);
        assert_eq!(result, Ok(()));
        assert_eq!(report, FieldBlockReport::default());
        assert_eq!(kawa.body_size, BodySize::Length(5));
        assert_eq!(
            stored_fields(&kawa),
            [(b"content-length".to_vec(), b"5".to_vec())]
        );
    }

    /// Whatever the bytes of a block, a refused head leaves no block, and an
    /// accepted one is written by the converter of `h1` as a head that the
    /// parser of `h1` reads back with the same fields.
    #[test]
    fn any_block_is_refused_or_reads_back_over_http1() {
        fn check(kind: Kind, fields: &[(Vec<u8>, Vec<u8>)], end_stream: bool) {
            let fields: Vec<_> = fields
                .iter()
                .map(|(name, value)| (name.as_slice(), value.as_slice()))
                .collect();
            let (report, result, mut kawa) = decode_block(kind, &fields, end_stream);
            if result.is_err() {
                assert!(kawa.blocks.is_empty());
                return;
            }
            assert!(report.rejected.is_empty());
            // The parser of `h1` takes `Host` and `Cookie` out of the fields,
            // even in a response, where they mean nothing.
            let mut stored = stored_fields(&kawa);
            stored.retain(|(name, _)| name != b"host" && name != b"cookie");
            let cookies = kawa.detached.jar.len();
            let written = h1_bytes(&mut kawa);
            let mut read = make_kawa(kind);
            read.storage.write_all(&written).unwrap();
            h1::parse(&mut read, &mut h1::NoCallbacks);
            // Without this feature the parser of `h1` refuses an octet over 0x7F, which
            // HTTP allows in a value (RFC 9110 §5.5).
            if !cfg!(feature = "tolerant-parsing") && !written.is_ascii() {
                assert!(read.is_error());
                return;
            }
            assert!(!read.is_error(), "{}", String::from_utf8_lossy(&written));
            assert!(read.is_main_phase() || read.is_terminated());
            let fields = stored_fields(&read);
            assert_eq!(fields, stored, "{}", String::from_utf8_lossy(&written));
            if kind == Kind::Request {
                assert_eq!(read.detached.jar.len(), cookies);
            }
        }

        // A small generator (xorshift), so that each run checks the same blocks.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        let names: [&[u8]; 14] = [
            b":method",
            b":path",
            b":status",
            b":authority",
            b"host",
            b"cookie",
            b"x-a",
            b"X-A",
            b"te",
            b"content-length",
            b"connection",
            b"",
            b"x\r\n",
            b"priority",
        ];
        let values: [&[u8]; 16] = [
            b"GET",
            b"/",
            b"/a b",
            b"200",
            b"example.com",
            b"a=1; b=2",
            b"",
            b" padded\t",
            b"5",
            b"x\r\ny: z",
            b"\0",
            b"trailers",
            b"*",
            b"103",
            b"u=1",
            b"caf\xc3\xa9",
        ];
        for _ in 0..20_000 {
            let kind = if next(2) == 0 {
                Kind::Request
            } else {
                Kind::Response
            };
            let mut fields: Vec<(Vec<u8>, Vec<u8>)> = match kind {
                Kind::Request => REQUEST
                    .iter()
                    .map(|(name, value)| (name.to_vec(), value.to_vec()))
                    .collect(),
                Kind::Response => vec![(b":status".to_vec(), b"200".to_vec())],
            };
            for _ in 0..next(4) {
                fields.push((
                    names[next(names.len())].to_vec(),
                    values[next(values.len())].to_vec(),
                ));
            }
            if next(8) == 0 {
                let removed = next(fields.len());
                fields.remove(removed);
            }
            check(kind, &fields, next(2) == 0);
        }
    }
}
