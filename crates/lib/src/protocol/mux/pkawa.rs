//! HPACK decode + pseudo-header validation + RFC 9218 priority parsing.
//!
//! Lifts decoded HPACK blocks into the Kawa request/response shape used by
//! the rest of the stack, enforces pseudo-header ordering, the per-stream
//! trailer budget, and emits the rejection metrics surfaced in
//! `doc/configure.md`. Owns the priority extraction path consumed by the H2
//! `Prioriser`.

use std::{borrow::Cow, io::Write, str::from_utf8};

use kawa::{
    Block, BodySize, Flags, Kind, Pair, ParsingPhase, StatusLine, Store, Version,
    h1::ParserCallbacks, repr::Slice,
};
use sozu_command::logging::ansi_palette;

use crate::{
    pool::Checkout,
    protocol::{
        http::{
            editor::{TRAILER_FORBIDDEN_FIELDS, TRAILER_SPOOF_VECTOR_HEADERS},
            parser::compare_no_case,
        },
        mux::{
            GenericHttpStream, StreamId,
            h2::MetricEvent,
            h2_scheduler::Prioriser,
            parser::{H2Error, PriorityPart},
        },
    },
};

/// Module-level prefix used on every log line emitted from the pkawa H2
/// converter. Pkawa operates on raw HPACK blocks without direct session
/// context, so a single `MUX-PKAWA` label is used, colored bold bright-white
/// (uniform across every protocol) when the logger supports ANSI.
macro_rules! log_module_context {
    () => {{
        let (open, reset, _, _, _) = ansi_palette();
        format!("{open}MUX-PKAWA{reset}\t >>>", open = open, reset = reset)
    }};
}

/// QW7 helper: dispatch a request pseudo-header (`:method`, `:scheme`,
/// `:path`) through `store_pseudo_header`, recording the per-reason
/// rejection metric and flipping `invalid_headers` on failure. The three
/// call sites in `handle_header` differ only by the destination
/// identifier; the macro keeps the dispatch shape uniform so a future
/// pseudo-header inherits both the reject metric and the invalid-flag
/// plumbing automatically. `:authority` expands it by hand, because its
/// refusal must also be remembered for the access log (see
/// `record_rejected_request`).
macro_rules! store_or_reject {
    ($field:expr, $regular:expr, $kawa:expr, $value:expr, $invalid:expr, $events:expr) => {
        match store_pseudo_header(&$field, $regular, $kawa, &$value) {
            Ok(s) => $field = s,
            Err(reason) => {
                metric_reject(reason, $events);
                *$invalid = true;
            }
        }
    };
}

/// Per-trailer-block byte cap (trailer carve-out). HEADERS and trailers
/// run independent budget counters against
/// `SETTINGS_MAX_HEADER_LIST_SIZE`, so without a tighter trailer-only
/// ceiling the effective per-stream cap doubles. Real-world gRPC trailer
/// blocks observed in production are 1–4 KB; 8 KiB leaves comfortable
/// headroom while denying a peer the chance to spend a second
/// `MAX_HEADER_LIST_SIZE` worth of bytes after the request HEADERS were
/// already accepted. True cumulative-per-stream tracking is a follow-up
/// (it requires adding a `Stream::cumulative_header_bytes` field plumbed
/// through every HEADERS / CONTINUATION / trailer entry point).
pub const MAX_TRAILER_BYTES: usize = 8 * 1024;

/// Returns true if the header name contains any uppercase ASCII letter (A-Z).
/// RFC 9113 section 8.2 requires all header field names to be lowercase in HTTP/2.
#[cfg(test)]
fn has_uppercase_ascii(name: &[u8]) -> bool {
    name.iter().any(|b| b.is_ascii_uppercase())
}

/// Returns true if the byte is a valid HTTP token character (tchar per RFC 9110 §5.6.2).
/// ```text
/// tchar = "!" / "#" / "$" / "%" / "&" / "'" / "*" / "+" / "-" / "." /
///         DIGIT / "^" / "_" / "`" / ALPHA / "|" / "~"
/// ```
fn is_tchar(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'^'
            | b'_'
            | b'`'
            | b'a'..=b'z'
            | b'|'
            | b'~'
    )
}

/// Returns true if the header name contains any byte that is not a valid
/// lowercase HTTP token character. In HTTP/2, field names must be lowercase
/// tokens (RFC 9113 §8.2, RFC 9110 §5.6.2). Non-token bytes — CTLs (`\r\n`),
/// space, and separators like `:` — flow verbatim through H1 serialization
/// and enable request smuggling (CWE-93, CWE-444).
fn has_invalid_name_byte(name: &[u8]) -> bool {
    name.iter().any(|&b| b.is_ascii_uppercase() || !is_tchar(b))
}

/// Returns true if the header name is a connection-specific header field
/// that MUST NOT appear in HTTP/2 (RFC 9113 section 8.2.2).
pub(super) fn is_connection_specific_header(name: &[u8]) -> bool {
    match name.first() {
        Some(b'c' | b'C') => compare_no_case(name, b"connection"),
        Some(b'p' | b'P') => compare_no_case(name, b"proxy-connection"),
        Some(b't' | b'T') => compare_no_case(name, b"transfer-encoding"),
        Some(b'u' | b'U') => compare_no_case(name, b"upgrade"),
        Some(b'k' | b'K') => compare_no_case(name, b"keep-alive"),
        _ => false,
    }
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

/// Bounded enumeration of reasons a single HPACK header may be rejected by the
/// H2 → H1 converter. Each variant maps 1:1 to a metric label suffix exposed
/// as `h2.headers.rejected.<reason>` so SOC dashboards can break down rejection
/// pressure by root cause without unbounded cardinality.
///
/// New variants must update the corresponding row in `doc/configure.md`
/// (HTTP/2 header validation subsection).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RejectReason {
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
    /// field values: HTAB is also forbidden).
    OversizedPseudoValue,
    /// `:method` value contains a non-token byte (RFC 9110 §9 method = token).
    /// Distinct from name-byte rejection because the byte is in the *value*,
    /// not the name.
    InvalidMethod,
    /// `:method` is `CONNECT`. Sōzu sets up no tunnel and sends
    /// `SETTINGS_ENABLE_CONNECT_PROTOCOL` as 0, so no CONNECT is served: one
    /// that follows RFC 9113 §8.5 (no `:scheme`, no `:path`) and one that
    /// carries them, which that section makes malformed, are refused alike.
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
    /// indexed-reference "header bomb" byte budget. Stream-level
    /// `RST_STREAM(ENHANCE_YOUR_CALM)`.
    HeaderListOverBudget,
    /// The block's materialized header-field count (cookie crumbs counted
    /// individually, RFC 9113 §8.2.3) exceeded `h2_max_header_fields` — the
    /// per-block field-count cap. Stream-level `RST_STREAM(ENHANCE_YOUR_CALM)`.
    TooManyHeaderFields,
}

/// Compile-time mapping from `(prefix, RejectReason)` to a static metric key.
///
/// Same `concat!`-based pattern as `h2_error_metric_key!` in `mux/h2.rs`:
/// the literal is materialised at compile time so the statsd drain can store
/// it as `&'static str` without a per-rejection allocation. Adding a new
/// `RejectReason` variant fails the build inside this match — the metric
/// breakdown stays in lock-step with the bounded enum (and with
/// `doc/configure.md`'s HTTP/2 header validation table).
macro_rules! reject_metric_key {
    ($prefix:literal, $reason:expr) => {
        match $reason {
            RejectReason::InvalidNameByte => concat!($prefix, ".invalid_name_byte"),
            RejectReason::ConnectionSpecificHeader => {
                concat!($prefix, ".connection_specific_header")
            }
            RejectReason::TeNotTrailers => concat!($prefix, ".te_not_trailers"),
            RejectReason::CrlfInValue => concat!($prefix, ".crlf_in_value"),
            RejectReason::NulInValue => concat!($prefix, ".nul_in_value"),
            RejectReason::OversizedPseudoValue => concat!($prefix, ".oversized_pseudo_value"),
            RejectReason::InvalidMethod => concat!($prefix, ".invalid_method"),
            RejectReason::ConnectMethod => concat!($prefix, ".connect_method"),
            RejectReason::InvalidScheme => concat!($prefix, ".invalid_scheme"),
            RejectReason::InvalidPath => concat!($prefix, ".invalid_path"),
            RejectReason::InvalidStatus => concat!($prefix, ".invalid_status"),
            RejectReason::ClTeConflict => concat!($prefix, ".cl_te_conflict"),
            RejectReason::DuplicateCl => concat!($prefix, ".duplicate_cl"),
            RejectReason::DuplicatePseudo => concat!($prefix, ".duplicate_pseudo"),
            RejectReason::PseudoAfterRegular => concat!($prefix, ".pseudo_after_regular"),
            RejectReason::UnknownPseudo => concat!($prefix, ".unknown_pseudo"),
            RejectReason::EmptyPseudo => concat!($prefix, ".empty_pseudo"),
            RejectReason::HeaderListOverBudget => concat!($prefix, ".header_list_size"),
            RejectReason::TooManyHeaderFields => concat!($prefix, ".header_fields"),
        }
    };
}

/// Increment the per-reason counter `h2.headers.rejected.<reason>` and the
/// per-rejection-event counter `h2.headers.rejected.total`. The total is the
/// coarse roll-up dashboards alert on; the per-reason counter is the breakdown
/// SOC uses to triage. Emitting both per call (rather than total once per
/// request) keeps the totals in lockstep with the breakdown — easier to
/// reconcile when a single request piles up several rejections.
fn metric_reject(reason: RejectReason, events: &mut Vec<MetricEvent>) {
    events.push(MetricEvent::HeaderRejected {
        reason_key: reject_metric_key!("h2.headers.rejected", reason),
    });
}

/// Classify a header rejected by `is_invalid_h2_header`. Splits the original
/// boolean check into the bounded `RejectReason` enum so the caller can emit
/// the exact per-reason counter. Order matches `is_invalid_h2_header` so the
/// observable validation policy is unchanged.
fn classify_invalid_h2_header(name: &[u8], value: &[u8]) -> Option<RejectReason> {
    if name.is_empty() {
        // An empty name has no further byte to point at — bucket under
        // `invalid_name_byte`; the original check treated it as a name issue.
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

/// Thin wrapper kept for tests and any code path that just needs the boolean.
/// New code should call `classify_invalid_h2_header` to surface the exact
/// rejection reason for the per-reason counter.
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

/// Keep, on a request `handle_header` refused, the pseudo-headers decoded
/// before the refusal, for the access log alone (sozu-proxy/sozu#1566).
///
/// `Stream::generate_access_log` (`crates/lib/src/protocol/mux/stream.rs`) reads
/// them back through `rejected_request_line`, which requires the front to
/// be in error and to hold a `StatusLine::Request`. The stores are the
/// `Store::Slice`s `store_pseudo_header` wrote into `kawa.storage`, or
/// `Store::Empty` for a pseudo-header that was absent or refused: nothing
/// is copied, and nothing is allocated. `uri` stays `Store::Empty`, which
/// is how `rejected_request_line` tells an H2 line from an H1 one without
/// re-parsing it. Every pseudo value stored here has passed
/// `has_invalid_pseudo_value_byte` (and `:method` `is_tchar`), so none
/// carries a control byte into the log line, whose formatter escapes
/// nothing.
///
/// The caller passes `Store::Empty` for an authority that was not
/// validated. `:method` and `:path` keep the first value stored, as the H1
/// rejection path logs what was parsed.
///
/// The blocks already pushed are dropped, as `forcefully_terminate_answer`
/// (`crates/lib/src/protocol/mux/answers.rs`) drops them on the back buffer: they
/// are never forwarded, and an empty queue keeps `Stream::is_quiesced`
/// answering what it answered before this front was marked in error.
fn record_rejected_request(
    kawa: &mut GenericHttpStream,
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
/// which validity rule the pseudo violated. Callers should set
/// `invalid_headers = true` and increment the per-reason counter on `Err`.
///
/// Reasons:
/// - `DuplicatePseudo` — `dest` is already populated (RFC 9113 §8.3 uniqueness)
/// - `PseudoAfterRegular` — a regular header arrived first (RFC 9113 §8.3 ordering)
/// - `EmptyPseudo` — zero-length value (RFC 9113 §8.3.1 forbids empty pseudos)
/// - `OversizedPseudoValue` — CTL/DEL byte that would corrupt the H1 request
///   line. Empty values are rejected before storing because
///   `Store::Slice { len: 0 }` is NOT `Store::is_empty()`, so the presence
///   checks after the decode loop would silently accept a zero-length pseudo.
fn store_pseudo_header(
    dest: &Store,
    regular_headers: bool,
    kawa: &mut GenericHttpStream,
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
        // Storage exhaustion: report as `oversized_pseudo_value` since a
        // pseudo whose bytes don't fit is functionally an oversized payload
        // for the configured buffer pool. Keeps the counter cardinality
        // bounded without inventing a transport-failure reason.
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

/// Whether a `content-length` field is stored among the blocks of `kawa`.
///
/// Read by `write_regular_header` alone, and only for a `content-length` whose
/// value is the body length already recorded: a linear scan paid by a message
/// that repeats the field, never by one that carries it once.
fn has_content_length(kawa: &GenericHttpStream) -> bool {
    let buffer = kawa.storage.buffer();
    kawa.blocks.iter().any(|block| {
        matches!(
            block,
            Block::Header(pair) if compare_no_case(pair.key.data(buffer), b"content-length")
        )
    })
}

/// Write a regular (non-pseudo) header into kawa storage and push a `Block::Header`.
///
/// The value is stored without its leading and trailing SP / HTAB
/// (`trim_ows`), the optional whitespace kawa's HTTP/1.1 parser already
/// strips around a field value (RFC 9112 §5). RFC 9113 §8.2.1 forbids that
/// whitespace in an HTTP/2 field value; stored raw, it made a header
/// predicate (`HeaderRule::matches`, `crates/lib/src/router/mod.rs`), the Basic-auth
/// check and every other reader of the block see `1 ` where the HTTP/1.1
/// path and a backend that trims see `1`. Inner whitespace is kept, and a
/// value made only of whitespace is stored empty, as HTTP/1.1 stores it.
/// Request and response blocks both come here, so an H2 backend's response
/// values are trimmed the same way.
///
/// Also handles `content-length` validation: if the header is `content-length`, its
/// value is parsed and checked for consistency with any previously seen value.
/// A `content-length` that repeats the length of the one already stored is
/// accepted and not stored again (RFC 9110 §8.6), so a message never carries
/// the field twice.
///
/// Returns `Ok(())` on success, or `Err(RejectReason)` describing which validity
/// rule failed (caller should set `invalid_headers = true` and emit the
/// matching counter):
///
/// - `DuplicateCl` — `content-length` empty / non-digit / parse failure
/// - `ClTeConflict` — second `content-length` disagrees with the first one
/// - `OversizedPseudoValue` — kawa storage write failed (buffer exhausted)
fn write_regular_header(
    kawa: &mut GenericHttpStream,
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
        !is_content_length || {
            let buffer = kawa.storage.buffer();
            kawa.blocks
                .iter()
                .filter(|block| {
                    matches!(
                        block,
                        Block::Header(pair)
                            if compare_no_case(pair.key.data(buffer), b"content-length")
                    )
                })
                .count()
                == 1
        },
        "a stored content-length must be the only one"
    );
    Ok(())
}

/// Trims leading and trailing OWS (SP / HTAB per RFC 9110 §5.6.3) from a byte slice.
fn trim_ows(input: &[u8]) -> &[u8] {
    let start = input
        .iter()
        .position(|&b| b != b' ' && b != b'\t')
        .unwrap_or(input.len());
    let end = input
        .iter()
        .rposition(|&b| b != b' ' && b != b'\t')
        .map_or(start, |p| p + 1);
    &input[start..end]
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
/// Re-used by the RFC 9218 §7.1 PRIORITY_UPDATE frame handler
/// (`h2::ConnectionH2::handle_priority_update_frame`) to decode the
/// priority field value payload — same wire format as the request header.
pub(super) fn parse_rfc9218_priority(value: &[u8]) -> (u8, bool) {
    let mut urgency: u8 = 3; // RFC 9218 §4: default urgency
    let mut incremental = false;

    for token in value.split(|&b| b == b',') {
        let token = trim_ows(token);
        if token.is_empty() {
            continue;
        }
        if token.len() >= 3 && token[0] == b'u' && token[1] == b'=' {
            // Parse `u=N` where N may be a multi-digit value (clamped to 0-7)
            if let Ok(s) = std::str::from_utf8(&token[2..])
                && let Ok(n) = s.parse::<u8>()
            {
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
    // clamped parse path are the only writers, so this always holds — the
    // Prioriser downstream relies on it for its urgency-bucket array indexing.
    debug_assert!(
        urgency <= 7,
        "parse_rfc9218_priority must yield an urgency within the RFC 9218 range"
    );
    (urgency, incremental)
}

/// Run the HPACK decoder while tracking the cumulative decoded header-list size
/// against `max_decoded_bytes` (RFC 9113 §6.5.2 SETTINGS_MAX_HEADER_LIST_SIZE).
///
/// `per_header` is invoked for every successfully decoded `(name, value)` pair
/// that fits within the budget; it may set its `&mut bool` argument to mark the
/// stream as carrying invalid headers, in which case subsequent pairs are still
/// decoded (to keep HPACK dynamic-table state in sync) but skipped.
///
/// Returns the final value of the `invalid_headers` flag so the caller can
/// combine it with kind-specific validity checks (e.g. mandatory pseudo-headers).
fn decode_headers_with_budget<F>(
    decoder: &mut crate::protocol::mux::hpack::Decoder,
    input: &[u8],
    max_decoded_bytes: usize,
    max_header_fields: u32,
    events: &mut Vec<MetricEvent>,
    mut per_header: F,
) -> Result<bool, (H2Error, bool)>
where
    F: FnMut(Cow<[u8]>, Cow<[u8]>, &mut bool, &mut usize, &mut Vec<MetricEvent>),
{
    let max_header_fields = max_header_fields as usize;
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
            .saturating_add(crate::protocol::mux::h2::HEADER_FIELD_SIZE_OVERHEAD);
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
            metric_reject(reason, events);
            invalid_headers = true;
            return;
        }
        per_header(k, v, &mut invalid_headers, &mut field_count, events);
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
        error!("{} INVALID FRAGMENT: {:?}", log_module_context!(), error);
        return Err((H2Error::CompressionError, true));
    }
    // budget_exceeded is set exactly when the running total crossed the cap; if
    // it stayed clear the whole decode fit inside MAX_HEADER_LIST_SIZE.
    debug_assert!(
        budget_exceeded || decoded_bytes <= max_decoded_bytes,
        "a non-overflowing decode must end at or below the budget"
    );
    if budget_exceeded {
        metric_reject(RejectReason::HeaderListOverBudget, events);
        error!(
            "{} HPACK decoded header size {} exceeds MAX_HEADER_LIST_SIZE {}",
            log_module_context!(),
            decoded_bytes,
            max_decoded_bytes
        );
        return Err((H2Error::EnhanceYourCalm, false));
    }
    if field_limit_exceeded {
        metric_reject(RejectReason::TooManyHeaderFields, events);
        error!(
            "{} HPACK header field count {} exceeds max_header_fields {}",
            log_module_context!(),
            field_count,
            max_header_fields
        );
        return Err((H2Error::EnhanceYourCalm, false));
    }
    // Reaching the Ok branch means we neither errored nor overflowed the budget,
    // so the final accounted size is within the negotiated cap.
    debug_assert!(
        decoded_bytes <= max_decoded_bytes,
        "successful decode must report a header-list size within the budget"
    );
    Ok(invalid_headers)
}

/// Decode a HEADERS field block into `kawa`: the head of a message when
/// `kawa` is in its initial phase, its trailers otherwise.
///
/// A refused head leaves no block behind. Its status line may never have been
/// set, and an H1 frontend writes while an interim head is still queued in
/// front of the refused one (`shared::reopen_behind_interim_head`,
/// `crates/lib/src/protocol/mux/shared.rs`): the blocks left would reach a
/// converter that has no way to write them.
#[allow(clippy::too_many_arguments)]
pub fn handle_header<C>(
    decoder: &mut crate::protocol::mux::hpack::Decoder,
    prioriser: &mut Prioriser,
    stream_id: StreamId,
    kawa: &mut GenericHttpStream,
    input: &[u8],
    end_stream: bool,
    callbacks: &mut C,
    max_header_list_size: u32,
    max_header_fields: u32,
    elide_x_real_ip: bool,
) -> (Vec<MetricEvent>, Result<(), (H2Error, bool)>)
where
    C: ParserCallbacks<Checkout>,
{
    let is_head = kawa.is_initial();
    let (events, status) = decode_field_block(
        decoder,
        prioriser,
        stream_id,
        kawa,
        input,
        end_stream,
        callbacks,
        max_header_list_size,
        max_header_fields,
        elide_x_real_ip,
    );
    if is_head && status.is_err() {
        kawa.blocks.clear();
    }
    (events, status)
}

#[allow(clippy::too_many_arguments)]
fn decode_field_block<C>(
    decoder: &mut crate::protocol::mux::hpack::Decoder,
    prioriser: &mut Prioriser,
    stream_id: StreamId,
    kawa: &mut GenericHttpStream,
    input: &[u8],
    end_stream: bool,
    callbacks: &mut C,
    max_header_list_size: u32,
    max_header_fields: u32,
    elide_x_real_ip: bool,
) -> (Vec<MetricEvent>, Result<(), (H2Error, bool)>)
where
    C: ParserCallbacks<Checkout>,
{
    // Owned here and returned, rather than taken as an eleventh parameter:
    // this function already carries ten and an
    // `#[allow(clippy::too_many_arguments)]`, and #1341 rejected a twelfth
    // parameter for exactly that reason. The return type already crosses the
    // boundary, so the events travel on something that was already there. An
    // empty `Vec` does not allocate, so the path that rejects nothing — the
    // common one — costs nothing.
    let mut events: Vec<MetricEvent> = Vec::new();
    if !kawa.is_initial() {
        let status = handle_trailer(
            kawa,
            input,
            end_stream,
            decoder,
            max_header_list_size,
            max_header_fields,
            elide_x_real_ip,
            &mut events,
        );
        return (events, status);
    }
    kawa.push_block(Block::StatusLine);
    let max_decoded_bytes = max_header_list_size as usize;
    kawa.detached.status_line = match kawa.kind {
        Kind::Request => {
            let mut method = Store::Empty;
            let mut authority = Store::Empty;
            let mut path = Store::Empty;
            let mut scheme = Store::Empty;
            let mut regular_headers = false;
            let mut cookies_added = false;
            // RFC 9113 §8.3.1: a literal ``host`` header may appear, but if it
            // does it MUST identify the same origin as ``:authority``. We defer
            // the comparison to after the decode loop (authority may arrive in
            // any order) and drop the literal header so the H1 serializer emits
            // exactly one ``Host:`` line from the authority pseudo-header.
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
                max_decoded_bytes,
                max_header_fields,
                &mut events,
                |k, v, invalid_headers, field_count, events| {
                    if compare_no_case(&k, b":method") {
                        // RFC 9110 §9: method = token. Validate every byte is
                        // a tchar — spaces, delimiters, and CTLs in the method
                        // reach the H1 request line and can smuggle extra path
                        // segments or headers to backends.
                        if !v.iter().all(|&b| is_tchar(b)) {
                            metric_reject(RejectReason::InvalidMethod, events);
                            *invalid_headers = true;
                            return;
                        }
                        store_or_reject!(method, regular_headers, kawa, v, invalid_headers, events);
                    } else if compare_no_case(&k, b":scheme") {
                        // RFC 9113 §8.3.1: the HPACK lowercase rule means a
                        // valid :scheme arrives exactly as "http" or "https".
                        // Anything else is a smuggling / SSRF vector.
                        if v.as_ref() != b"http" && v.as_ref() != b"https" {
                            metric_reject(RejectReason::InvalidScheme, events);
                            *invalid_headers = true;
                            return;
                        }
                        store_or_reject!(scheme, regular_headers, kawa, v, invalid_headers, events);
                    } else if compare_no_case(&k, b":path") {
                        // RFC 9112 §3.2: fragment identifiers (`#`) are
                        // prohibited in request-targets. A space (SP) is
                        // too: RFC 9113 §8.3.1 makes `:path` an RFC 3986
                        // `path-absolute [ "?" query ]`, which has none, and
                        // the H1 converter copies `:path` verbatim between
                        // the two SPs of the backend request line. A backend
                        // that splits that line on whitespace would then
                        // serve `/private` for a `:path` of `/private ` that
                        // the router matched with its trailing space, past an
                        // `EQUALS` or `REGEX_PATH` rule guarding `/private`.
                        if v.iter().any(|&b| b == b'#' || b == b' ') {
                            metric_reject(RejectReason::InvalidPath, events);
                            *invalid_headers = true;
                            return;
                        }
                        store_or_reject!(path, regular_headers, kawa, v, invalid_headers, events);
                    } else if compare_no_case(&k, b":authority") {
                        // `store_or_reject!` expanded by hand: the refusal
                        // must also be remembered, see `authority_refused`.
                        match store_pseudo_header(&authority, regular_headers, kawa, &v) {
                            Ok(s) => authority = s,
                            Err(reason) => {
                                metric_reject(reason, events);
                                *invalid_headers = true;
                                authority_refused = true;
                            }
                        }
                    } else if k.starts_with(b":") {
                        metric_reject(RejectReason::UnknownPseudo, events);
                        *invalid_headers = true;
                    } else if compare_no_case(&k, b"cookie") {
                        regular_headers = true;
                        // RFC 9113 §8.2.3: When converting H2 to H1, multiple cookie
                        // header fields MUST be concatenated into a single octet string
                        // using "; " as separator. We store each cookie-pair in the
                        // detached jar (same as the H1 parser) so that:
                        //  1. H1BlockConverter emits a single "Cookie: k1=v1; k2=v2" header
                        //  2. H2BlockConverter re-encodes each as a separate HPACK header
                        //  3. HttpContext::on_request_headers can find sticky session cookies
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
                                metric_reject(reason, events);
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
                                if *field_count > max_header_fields as usize {
                                    return;
                                }
                            }
                            let key_start = kawa.storage.end as u32;
                            if kawa.storage.write_all(cookie_key).is_err() {
                                metric_reject(RejectReason::OversizedPseudoValue, events);
                                *invalid_headers = true;
                                return;
                            }
                            let key_len = cookie_key.len() as u32;
                            let val_start = kawa.storage.end as u32;
                            if kawa.storage.write_all(cookie_val).is_err() {
                                metric_reject(RejectReason::OversizedPseudoValue, events);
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
                        // but only if it matches ``:authority``. We buffer the
                        // value here and reconcile after the decode loop — at
                        // which point authority is known regardless of order.
                        regular_headers = true;
                        if let Some(reason) = classify_invalid_value_byte(&v) {
                            metric_reject(reason, events);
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
                            metric_reject(reason, events);
                            *invalid_headers = true;
                            return;
                        }
                        if compare_no_case(&k, b"priority") {
                            let (urgency, incremental) = parse_rfc9218_priority(&v);
                            prioriser.push_priority(
                                stream_id,
                                PriorityPart::Rfc9218 {
                                    urgency,
                                    incremental,
                                },
                            );
                        }
                    }
                },
            );
            // Every refusal below breaks out of this block instead of
            // returning, so the one exit after it can record what was decoded
            // for the access log (`record_rejected_request`).
            let rejection: Option<(H2Error, bool)> = 'validate: {
                // `?` cannot early-return the tuple this function now answers
                // with, so the exit is explicit and carries the events
                // accumulated so far.
                let invalid_headers = match invalid_headers {
                    Ok(invalid) => invalid,
                    Err(error) => break 'validate Some(error),
                };
                // RFC 9113 §8.5: a CONNECT request carries neither `:scheme`
                // nor `:path`. One that did passed the presence gate below as
                // an ordinary request and reached an HTTP/1.1 backend as
                // `CONNECT / HTTP/1.1`, its answer relayed as an ordinary
                // response. Sōzu sets up no tunnel, so every CONNECT is
                // refused here, the well-formed one included: it used to be
                // refused below for its missing pseudo-headers, without a
                // counter of its own. Compared without case, as the H1 side
                // does (`HttpContext::on_request_headers`,
                // `crates/lib/src/protocol/kawa_h1/editor.rs`). The refusal waits
                // for the whole block, so that the access log of the request
                // keeps the authority and the path it carried, and a block
                // already refused for another field keeps that reason alone.
                if !invalid_headers
                    && method
                        .data_opt(kawa.storage.buffer())
                        .is_some_and(|method| compare_no_case(method, b"CONNECT"))
                {
                    metric_reject(RejectReason::ConnectMethod, &mut events);
                    warn!(
                        "{} rejecting request: the CONNECT method is not supported",
                        log_module_context!()
                    );
                    break 'validate Some((H2Error::ProtocolError, false));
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
                        break 'validate Some((H2Error::ProtocolError, false));
                    }
                }
                // RFC 9113 §8.3.1 requires all four pseudo-headers to be present and non-empty.
                // Note: Store::is_empty() only matches Store::Empty — a pseudo-header stored
                // with an empty value yields Store::Slice { len: 0 } which is_empty() misses.
                // HPACK never produces zero-length pseudo-header values for valid requests, so
                // is_empty() is sufficient here; store_pseudo_header already rejects duplicates.
                // Note: a CONNECT request (RFC 9113 §8.5) carries only :method and
                // :authority, but Sōzu sets up no tunnel and sends
                // SETTINGS_ENABLE_CONNECT_PROTOCOL as 0: every CONNECT was refused
                // above (`RejectReason::ConnectMethod`) and never reaches this gate.
                if invalid_headers
                    || method.is_empty()
                    || authority.is_empty()
                    || path.is_empty()
                    || scheme.is_empty()
                {
                    error!("{} INVALID HEADERS", log_module_context!());
                    break 'validate Some((H2Error::ProtocolError, false));
                }
                // RFC 9113 §8.3.1: if a literal ``host`` header appears, it must
                // match ``:authority`` (modulo optional port) and be deduplicated
                // so the H1 serializer emits exactly one ``Host:`` line. Mismatches
                // are request-smuggling vectors and are rejected as PROTOCOL_ERROR.
                if host_conflict {
                    error!(
                        "{} H2 host header: multiple disagreeing values",
                        log_module_context!()
                    );
                    break 'validate Some((H2Error::ProtocolError, false));
                }
                if let Some(ref host) = host_value {
                    let authority_bytes = authority.data_opt(kawa.storage.buffer()).unwrap_or(&[]);
                    if !host_matches_authority(host, authority_bytes) {
                        error!(
                            "{} H2 host header does not match :authority",
                            log_module_context!()
                        );
                        break 'validate Some((H2Error::ProtocolError, false));
                    }
                    // Match — drop it. kawa's H1 serializer emits Host: from
                    // :authority on its own.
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
                return (events, Err(error));
            }
            // All four mandatory request pseudo-headers passed the presence gate
            // above (RFC 9113 §8.3.1); none may be Store::Empty at this point.
            // `store_pseudo_header` already enforced uniqueness and the
            // pseudo-before-regular ordering, so a populated quartet here is the
            // proof the request line is well-formed before we mint it.
            debug_assert!(
                !method.is_empty()
                    && !authority.is_empty()
                    && !path.is_empty()
                    && !scheme.is_empty(),
                "all four request pseudo-headers must be present after validation"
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
                max_decoded_bytes,
                max_header_fields,
                &mut events,
                |k, v, invalid_headers, _field_count, events| {
                    if compare_no_case(&k, b":status") {
                        // RFC 9113 §8.3.2 / RFC 9110 §15: :status is exactly
                        // three ASCII digits. `u16::from_str` would accept
                        // `+200`, ` 200`, `00200` etc., all of which diverge
                        // from the backend's H1 parser.
                        if v.len() != 3 || !v.iter().all(|b| b.is_ascii_digit()) {
                            metric_reject(RejectReason::InvalidStatus, events);
                            *invalid_headers = true;
                            return;
                        }
                        match store_pseudo_header(&status, regular_headers, kawa, &v) {
                            Ok(s) => {
                                status = s;
                                // The three-digit ASCII guard above proves each
                                // byte is in b'0'..=b'9', so this hand-rolled
                                // base-10 decode lands in 100..=999 with no
                                // overflow of the u16 accumulator.
                                debug_assert!(
                                    v.len() == 3 && v.iter().all(|b| b.is_ascii_digit()),
                                    ":status reaching the decode must be three ASCII digits"
                                );
                                code = (v[0] - b'0') as u16 * 100
                                    + (v[1] - b'0') as u16 * 10
                                    + (v[2] - b'0') as u16;
                                debug_assert!(
                                    (100..=999).contains(&code),
                                    "decoded :status code must be in 100..=999"
                                );
                            }
                            Err(reason) => {
                                metric_reject(reason, events);
                                *invalid_headers = true;
                            }
                        }
                    } else if k.starts_with(b":") {
                        metric_reject(RejectReason::UnknownPseudo, events);
                        *invalid_headers = true;
                    } else {
                        regular_headers = true;
                        if let Err(reason) = write_regular_header(kawa, &k, &v) {
                            metric_reject(reason, events);
                            *invalid_headers = true;
                        }
                    }
                },
            );
            let invalid_headers = match invalid_headers {
                Ok(invalid) => invalid,
                Err(error) => return (events, Err(error)),
            };
            if invalid_headers || status.is_empty() {
                error!("{} INVALID HEADERS", log_module_context!());
                return (events, Err((H2Error::ProtocolError, false)));
            }
            // RFC 9113 §8.6: HTTP/2 removes support for the 101 (Switching
            // Protocols) status code, so a response carrying it is malformed
            // (§8.1.1): a stream error, answered 502 to the client, rather
            // than an upgrade the H1 frontend would attempt.
            if code == 101 {
                error!(
                    "{} :status 101 in an H2 response (RFC 9113 §8.6)",
                    log_module_context!()
                );
                metric_reject(RejectReason::InvalidStatus, &mut events);
                return (events, Err((H2Error::ProtocolError, false)));
            }
            // RFC 9113 §8.1: a HEADERS frame with END_STREAM that carries an
            // informational status is malformed. Forwarded, it left the client
            // waiting for a response the backend had already given up on.
            if end_stream && (100..200).contains(&code) {
                error!(
                    "{} END_STREAM on an informational response (RFC 9113 §8.1)",
                    log_module_context!()
                );
                metric_reject(RejectReason::InvalidStatus, &mut events);
                return (events, Err((H2Error::ProtocolError, false)));
            }
            // Past the validity gate, :status was exactly three ASCII digits
            // (the in-loop guard rejected anything else), so the decimal `code`
            // is in 100..=999 and `status` is a stored, non-empty slice.
            debug_assert!(
                (100..=999).contains(&code),
                "response :status code must be a three-digit value in 100..=999"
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
    debug!(
        "{} index: {}/{}/{}",
        log_module_context!(),
        kawa.storage.start,
        kawa.storage.head,
        kawa.storage.end
    );

    callbacks.on_headers(kawa);

    // A response with no content by definition (RFC 9110 §6.4.1): a 1xx, a
    // 204, a 304, or a response to HEAD, which
    // `HttpContext::on_response_headers` has already marked `Terminated`.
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
        let mut elided = false;
        for block in kawa.blocks.iter_mut() {
            if let Block::Header(pair) = block
                && compare_no_case(pair.key.data(buffer), b"content-length")
            {
                pair.elide();
                elided = true;
            }
        }
        if elided {
            debug!(
                "{} content-length removed from a 1xx or 204 response (RFC 9110 §8.6)",
                log_module_context!()
            );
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
        if let BodySize::Length(n) = kawa.body_size
            && n > 0
            && !no_content
        {
            error!(
                "{} END_STREAM with non-zero Content-Length: {} (RFC 9113 §8.1.1)",
                log_module_context!(),
                n
            );
            return (events, Err((H2Error::ProtocolError, false)));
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
    // case the H1 write path drops them (`drop_length_framed_trailers`,
    // `h1.rs`; no Transfer-Encoding can be retro-fitted once the request line
    // and headers have already gone out on the wire). Peers that require
    // trailer delivery should omit Content-Length; the branch below then
    // upgrades the framing to chunked and H2BlockConverter on the back side
    // passes the trailer block through intact.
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
        // (RFC 9113 §8.1), which `ConnectionH2::handle_1xx_reset` reopens.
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
        return (events, Ok(()));
    }

    // A message that ends its stream here is complete, whatever framing it
    // declares: a 204 declares none, and the `Content-Length` of a 304 or of a
    // response to HEAD describes a body that never comes. Read from its
    // framing, the phase waited for that body: an H1 client got no further
    // response on its connection, and the stream of an H2 client was reset
    // when the backend closed.
    if end_stream || kawa.parsing_phase == ParsingPhase::Terminated {
        kawa.parsing_phase = ParsingPhase::Terminated;
        return (events, Ok(()));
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
    (events, Ok(()))
}

/// Decode an H2 trailer HEADERS frame and append the validated trailer
/// pairs to `kawa.blocks`.
///
/// The shared `HttpContext::on_request_headers` callback that handles
/// elision on **initial** HEADERS frames is **not** invoked here, so any
/// listener-scoped header rewrites must be plumbed in explicitly.
///
/// ── Spoof-vector elision per RFC 9110 §6.5 ──
///
/// RFC 9110 §6.5 forbids trailers from carrying fields that affect
/// "message framing, message routing, or response semantics." sōzu
/// handles seven client-attribution headers on the initial HEADERS pass
/// (`HttpContext::on_request_headers` in
/// `crates/lib/src/protocol/kawa_h1/editor.rs`; the router also injects
/// `X-Forwarded-Host` on a host rewrite), listed once in
/// `TRAILER_SPOOF_VECTOR_HEADERS` (same file) so the H1 trailer path
/// (`HttpContext::filter_request_trailers`) drops exactly the same names:
///   * `X-Real-IP` is replaced by the post-PROXY-v2 peer IP when
///     `send_x_real_ip = true` and stripped client-side when
///     `elide_x_real_ip = true`.
///   * `X-Forwarded-For` has the peer IP appended.
///   * `Forwarded` (RFC 7239) has a `proto=…;for=…;by=…` clause appended.
///   * `X-Request-Id` is preserved verbatim (de-facto correlation
///     header used by Envoy/HAProxy/most LBs).
///   * `X-Forwarded-Proto`, `X-Forwarded-Port` and `X-Forwarded-Host` are
///     synthesised (`both`, `x_forwarded`) or removed (`rfc7239`)
///     according to the listener's `forwarded_headers` mode.
///
/// A naive H2 client could otherwise smuggle any of those by sending
/// them as a trailer block: an H2 backend that merges trailers into
/// its header view (gRPC-style, or anything that uses
/// `headers::extend(trailers.iter())`) would observe an attacker-
/// controlled value. The seven elisions below run **unconditionally** —
/// the spec already prohibits them, the operator gains no observability
/// or routing signal from a trailer-side copy, and forwarding them is
/// strictly a spoof vector.
///
/// ── Forbidden-field elision per RFC 9110 §6.5.1 ──
///
/// A request trailer field named in `TRAILER_FORBIDDEN_FIELDS`
/// (`crates/lib/src/protocol/kawa_h1/editor.rs`) — framing, routing, request
/// modifiers, authentication and content-processing fields — is elided as
/// well, and counted in `h2.trailer.forbidden_field_elided`, the list and the
/// rule `HttpContext::filter_request_trailers` applies to an H1 chunked
/// trailer section (sozu-proxy/sozu#1714). The connection-specific names that
/// list shares with RFC 9113 §8.2.2 never get that far:
/// `classify_invalid_h2_header` refuses them first as a malformed field
/// block. A response trailer keeps these fields, as on H1. The elision runs
/// in the frontend decode, before a backend is chosen, so the set of
/// trailer fields left for an H1 or an H2 backend is the same.
///
/// `elide_x_real_ip` is kept as an explicit parameter for symmetry
/// with the initial-HEADERS path's listener flag, but the trailer-side
/// elision of `x-real-ip` no longer depends on it — the listener flag
/// only governs whether sōzu *injects* an `X-Real-IP` header on the
/// forward, never whether it filters one off the wire.
#[allow(clippy::too_many_arguments)]
pub fn handle_trailer(
    kawa: &mut GenericHttpStream,
    input: &[u8],
    end_stream: bool,
    decoder: &mut crate::protocol::mux::hpack::Decoder,
    max_header_list_size: u32,
    max_header_fields: u32,
    elide_x_real_ip: bool,
    events: &mut Vec<MetricEvent>,
) -> Result<(), (H2Error, bool)> {
    // Acknowledge the parameter; dropping it would force a callsite
    // change. The elision below covers x-real-ip unconditionally so
    // the listener flag is no longer a gate for trailer-side defence.
    let _ = elide_x_real_ip;
    // Where the trailer fields start, for the end-of-body marker queued in
    // front of them once the block is accepted.
    let first_trailer_block = kawa.blocks.len();
    let max_header_fields = max_header_fields as usize;
    // A trailer block ends the stream (RFC 9113 §8.1). One that does not is
    // refused below, once decoded: the refusal costs the stream only, and the
    // connection's later blocks refer to the entries this one adds to the
    // HPACK table (RFC 9113 §4.3).
    let mut invalid_trailers = !end_stream;
    let mut budget_exceeded = false;
    let mut field_limit_exceeded = false;
    let mut field_count: usize = 0;
    let mut decoded_bytes: usize = 0;
    // HEADERS and trailers each tracked an independent `decoded_bytes`
    // counter against `max_header_list_size`, so the
    // effective per-stream budget was `2 × MAX_HEADER_LIST_SIZE`
    // (~128 KiB at the default). True per-stream cumulative tracking
    // would require plumbing a shared counter through the `Stream`
    // struct; in the interim, cap trailer-only budget at `MAX_TRAILER_BYTES`
    // — well above legitimate gRPC trailer sizes (1-4 KB observed in the
    // wild, RFC 9110 §6.5 imposes no minimum) and an order of magnitude
    // tighter than the HEADERS cap.
    let max_decoded = (max_header_list_size as usize).min(MAX_TRAILER_BYTES);
    // The trailer carve-out can only tighten the budget, never relax it below
    // the negotiated MAX_HEADER_LIST_SIZE.
    debug_assert!(
        max_decoded <= max_header_list_size as usize && max_decoded <= MAX_TRAILER_BYTES,
        "trailer budget is the min of MAX_HEADER_LIST_SIZE and the carve-out cap"
    );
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
            .saturating_add(crate::protocol::mux::h2::HEADER_FIELD_SIZE_OVERHEAD);
        debug_assert!(
            decoded_bytes >= bytes_before,
            "decoded trailer size must be monotonic non-decreasing"
        );
        if decoded_bytes > max_decoded {
            budget_exceeded = true;
            return;
        }
        // Admitted trailers keep the running total within the carve-out cap.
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
            metric_reject(RejectReason::UnknownPseudo, events);
            invalid_trailers = true;
            return;
        }
        // Reuse the same validation policy as the main header path: reject
        // invalid name bytes (CTLs, separators, uppercase), connection-specific
        // fields (RFC 9113 §8.2.2), invalid TE values, and forbidden value
        // bytes (RFC 9110 §5.5). Without this, crafted trailer names can
        // smuggle H1 lines through kawa's serializer.
        if let Some(reason) = classify_invalid_h2_header(&k, &v) {
            metric_reject(reason, events);
            invalid_trailers = true;
            return;
        }
        // ── Spoof-vector elision per RFC 9110 §6.5 ──
        //
        // RFC 9110 §6.5 forbids trailers from carrying message-routing
        // semantics. The client-attribution headers of
        // `TRAILER_SPOOF_VECTOR_HEADERS` (`crates/lib/src/protocol/kawa_h1/editor.rs`,
        // shared with the H1 trailer path) are the ones sōzu manages on the
        // initial-HEADERS pass; depending on the listener's
        // `forwarded_headers` mode it synthesises, extends, removes or passes
        // each one through as sent (`none` touches no forwarding header, and
        // `x_forwarded` leaves `Forwarded` alone). Whatever the mode, a
        // trailer copy never went through that pass, so admitting them as
        // trailers would let a naive H2 client smuggle a spoofed value to a
        // backend that merges trailers into its header view. Drop them
        // unconditionally — keys are already lower-case here
        // (`classify_invalid_h2_header` rejects any uppercase byte per
        // RFC 9113 §8.2.2), so a byte-equality check is sufficient.
        // `incr!` records the rejection so dashboards observe the
        // attempted smuggle without spamming logs.
        if TRAILER_SPOOF_VECTOR_HEADERS.contains(&k.as_ref()) {
            events.push(MetricEvent::TrailerSpoofVectorElided);
            return;
        }
        // ── Forbidden-field elision per RFC 9110 §6.5.1 ──
        //
        // The request-side names of `TRAILER_FORBIDDEN_FIELDS`
        // (`crates/lib/src/protocol/kawa_h1/editor.rs`, shared with the H1 trailer
        // path): a trailer copy of `content-length`, `host`, `authorization`,
        // `cookie`, a conditional or a content-processing field never went
        // through the header-block handling, and RFC 7230 §4.1.2 has a
        // recipient ignore it. Checked after `classify_invalid_h2_header`,
        // so the connection-specific names both lists hold keep their
        // RFC 9113 §8.2.2 stream error, and after the field count, so an
        // elided field still counts against `max_header_fields`. Keys are
        // lower-case here, as for the spoof vectors above. Responses are
        // left alone, as `HttpContext::filter_request_trailers` leaves them.
        if matches!(kawa.kind, Kind::Request) && TRAILER_FORBIDDEN_FIELDS.contains(&k.as_ref()) {
            events.push(MetricEvent::TrailerForbiddenFieldElided);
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
        let start = kawa.storage.end as u32;
        let end_before = kawa.storage.end;
        if kawa.storage.write_all(&k).is_err() || kawa.storage.write_all(value).is_err() {
            metric_reject(RejectReason::OversizedPseudoValue, events);
            invalid_trailers = true;
            return;
        }
        // Both writes succeeded, so storage.end advanced by exactly key+value
        // and the two slices tile [start, end) contiguously (key first, then
        // value at `start + len_key`).
        debug_assert_eq!(
            kawa.storage.end,
            end_before + k.len() + value.len(),
            "trailer write must advance storage.end by key.len() + the trimmed value length"
        );
        let len_key = k.len() as u32;
        let len_val = value.len() as u32;
        debug_assert!(
            (start + len_key + len_val) as usize <= kawa.storage.end,
            "trailer key+val slices must stay within the written storage region"
        );
        let key = Store::Slice(Slice {
            start,
            len: len_key,
        });
        let val = Store::Slice(Slice {
            start: start + len_key,
            len: len_val,
        });
        kawa.push_block(Block::Header(Pair { key, val }));
    });

    if let Err(error) = decode_status {
        error!("{} INVALID FRAGMENT: {:?}", log_module_context!(), error);
        return Err((H2Error::CompressionError, true));
    }
    if budget_exceeded {
        metric_reject(RejectReason::HeaderListOverBudget, events);
        error!(
            "{} HPACK decoded trailer size {} exceeds MAX_HEADER_LIST_SIZE {}",
            log_module_context!(),
            decoded_bytes,
            max_decoded
        );
        return Err((H2Error::EnhanceYourCalm, false));
    }
    if field_limit_exceeded {
        metric_reject(RejectReason::TooManyHeaderFields, events);
        error!(
            "{} HPACK trailer field count {} exceeds max_header_fields {}",
            log_module_context!(),
            field_count,
            max_header_fields
        );
        return Err((H2Error::EnhanceYourCalm, false));
    }
    if invalid_trailers {
        error!("{} INVALID TRAILERS", log_module_context!());
        return Err((H2Error::ProtocolError, false));
    }
    // Reaching here means the trailer block decoded cleanly, never overflowed
    // the carve-out budget, and carried no invalid field — the three rejection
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

    // A message framed by Content-Length keeps its trailer block here, for
    // every peer: `H2BlockConverter` forwards it to an H2 peer, and the H1
    // write path drops it (`drop_length_framed_trailers`, `h1.rs`), because
    // HTTP/1.1 carries trailers only with chunked coding (RFC 9112 §7.1).
    kawa.push_block(Block::Flags(Flags {
        end_body: false,
        end_chunk: false,
        end_header: true,
        end_stream: true,
    }));
    kawa.parsing_phase = ParsingPhase::Terminated;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read a process-local counter by raw key, treating an absent key as 0.
    fn proxy_counter(key: &str) -> i64 {
        use sozu_command::proto::command::filtered_metrics::Inner;
        crate::metrics::METRICS.with(|metrics| {
            metrics
                .borrow_mut()
                .dump_local_proxy_metrics()
                .get(key)
                .and_then(|fm| fm.inner.as_ref())
                .and_then(|inner| match inner {
                    Inner::Count(v) => Some(*v),
                    _ => None,
                })
                .unwrap_or(0)
        })
    }

    /// A header rejection is RETURNED, not recorded.
    ///
    /// `metric_reject` is the single emission point for all 23 rejection call
    /// sites in this module, so it is the one place where pkawa could reach
    /// the worker-local `METRICS` aggregator behind its caller's back. It is
    /// also invisible from the outside: a rejection that both emits directly
    /// AND returns an event double-counts, and one that emits directly and
    /// returns nothing looks identical to a correct one on the dashboard.
    ///
    /// To SEE THIS RED: put `incr!(names::h2::HEADERS_REJECTED_TOTAL);` back
    /// at the top of `metric_reject` (with `use crate::metrics::names;`). The
    /// first assertion fails with `left: <before + 1>, right: <before>` —
    /// pkawa writing the registry its caller is supposed to own.
    #[test]
    fn a_header_rejection_is_returned_not_recorded() {
        let before = proxy_counter(crate::metrics::names::h2::HEADERS_REJECTED_TOTAL);

        let mut events = Vec::new();
        metric_reject(RejectReason::InvalidMethod, &mut events);

        assert_eq!(
            proxy_counter(crate::metrics::names::h2::HEADERS_REJECTED_TOTAL),
            before,
            "pkawa must not write METRICS: the rejection travels back to \
             `ConnectionH2` as a MetricEvent and its shell records it"
        );
        assert_eq!(events.len(), 1, "exactly one event per rejection");
        assert!(
            matches!(events[0], MetricEvent::HeaderRejected { .. }),
            "and it carries the per-reason key alongside the roll-up, got {:?}",
            events[0]
        );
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

    // ── store_pseudo_header ──────────────────────────────────────────────

    /// Create a `GenericHttpStream` backed by a pool `Checkout` for testing.
    fn make_generic_kawa(pool: &mut crate::pool::Pool, kind: Kind) -> GenericHttpStream {
        let checkout = pool.checkout().expect("pool checkout should succeed");
        kawa::Kawa::new(kind, kawa::Buffer::new(checkout))
    }

    #[test]
    fn test_store_pseudo_header_rejects_duplicate() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = make_generic_kawa(&mut pool, Kind::Request);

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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = make_generic_kawa(&mut pool, Kind::Request);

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

    // ── handle_header: cookie jar population ─────────────────────────────

    /// Helper: HPACK-encode a set of headers and call `handle_header`, returning the kawa stream.
    fn decode_request_headers(
        pool: &mut crate::pool::Pool,
        headers: &[(&[u8], &[u8])],
        end_stream: bool,
    ) -> GenericHttpStream {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for &(name, value) in headers {
            encoder.encode_header_into((name, value), &mut encoded);
        }

        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut prioriser = Prioriser::default();
        let mut kawa = make_generic_kawa(pool, Kind::Request);

        struct NoOpCallbacks;
        impl kawa::h1::ParserCallbacks<crate::pool::Checkout> for NoOpCallbacks {
            fn on_headers(&mut self, _kawa: &mut GenericHttpStream) {}
        }
        let mut callbacks = NoOpCallbacks;

        let (_events, result) = handle_header(
            &mut decoder,
            &mut prioriser,
            1,
            &mut kawa,
            &encoded,
            end_stream,
            &mut callbacks,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
        );
        assert!(result.is_ok(), "handle_header failed: {:?}", result.err());
        kawa
    }

    // ── handle_header: HPACK "bomb" budget caps ──────────────────────────

    fn base_request_pseudo() -> Vec<(Vec<u8>, Vec<u8>)> {
        vec![
            (b":method".to_vec(), b"GET".to_vec()),
            (b":scheme".to_vec(), b"https".to_vec()),
            (b":path".to_vec(), b"/".to_vec()),
            (b":authority".to_vec(), b"example.com".to_vec()),
        ]
    }

    /// HPACK-encode owned headers and run `handle_header` with explicit budget
    /// caps, returning the raw result so limit enforcement can be asserted.
    fn try_decode_request_capped(
        pool: &mut crate::pool::Pool,
        headers: &[(Vec<u8>, Vec<u8>)],
        max_header_list_size: u32,
        max_header_fields: u32,
    ) -> Result<GenericHttpStream, (H2Error, bool)> {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for (name, value) in headers {
            encoder.encode_header_into((name.as_slice(), value.as_slice()), &mut encoded);
        }
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut prioriser = Prioriser::default();
        let mut kawa = make_generic_kawa(pool, Kind::Request);
        struct NoOpCallbacks;
        impl kawa::h1::ParserCallbacks<crate::pool::Checkout> for NoOpCallbacks {
            fn on_headers(&mut self, _kawa: &mut GenericHttpStream) {}
        }
        let mut callbacks = NoOpCallbacks;
        handle_header(
            &mut decoder,
            &mut prioriser,
            1,
            &mut kawa,
            &encoded,
            true,
            &mut callbacks,
            max_header_list_size,
            max_header_fields,
            false,
        )
        .1
        .map(|()| kawa)
    }

    #[test]
    fn test_h2_header_field_count_cap_rejects_bomb() {
        // HPACK indexed-reference bomb: thousands of 1-byte indexed references
        // each materialize one Pair of per-entry bookkeeping. Cap the COUNT of
        // header fields (nginx `max_headers` / Apache `LimitRequestFields`
        // equivalent), independent of decoded byte size.
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 1 << 20);
        let mut headers = base_request_pseudo();
        for _ in 0..200 {
            headers.push((b"x-bomb".to_vec(), b"".to_vec()));
        }
        let result = try_decode_request_capped(&mut pool, &headers, u32::MAX, 128);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 1 << 20);
        let mut headers = base_request_pseudo();
        for _ in 0..120 {
            headers.push((b"a".to_vec(), b"".to_vec())); // 1 raw octet, 33 with overhead
        }
        let result = try_decode_request_capped(&mut pool, &headers, 4096, u32::MAX);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 1 << 20);
        let mut headers = base_request_pseudo();
        let mut cookie = Vec::new();
        for i in 0..200 {
            if i > 0 {
                cookie.extend_from_slice(b"; ");
            }
            cookie.extend_from_slice(b"a=1");
        }
        headers.push((b"cookie".to_vec(), cookie));
        let result = try_decode_request_capped(&mut pool, &headers, u32::MAX, 128);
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
        let cap: u32 = 4 + 128;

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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 1 << 20);
        let at_cap = build(128);
        let result = try_decode_request_capped(&mut pool, &at_cap, u32::MAX, cap);
        assert!(
            result.is_ok(),
            "128-crumb cookie must pass under exact-N (cap {cap}), got {:?}",
            result.err()
        );

        // One past the cap: 129 crumbs (total field count 133) → rejected.
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 1 << 20);
        let over_cap = build(129);
        let result = try_decode_request_capped(&mut pool, &over_cap, u32::MAX, cap);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut headers = base_request_pseudo();
        headers.push((b"user-agent".to_vec(), b"curl/8".to_vec()));
        headers.push((b"accept".to_vec(), b"*/*".to_vec()));
        headers.push((b"cookie".to_vec(), b"a=1; b=2; c=3".to_vec()));
        let kawa = try_decode_request_capped(
            &mut pool,
            &headers,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            128,
        )
        .expect("legit request must be accepted");
        assert_eq!(kawa.detached.jar.len(), 3);
    }

    #[test]
    fn test_h2_cookies_stored_in_jar() {
        // RFC 9113 §8.2.3: H2 cookies should be stored in detached.jar
        // so H1 converter concatenates them into a single Cookie header.
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_request_headers(
            &mut pool,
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_request_headers(
            &mut pool,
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_request_headers(
            &mut pool,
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_request_headers(
            &mut pool,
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = make_generic_kawa(&mut pool, Kind::Request);
        // RFC 9113 §8.3.1: pseudo-header values MUST NOT be empty.
        let result = store_pseudo_header(&Store::Empty, false, &mut kawa, b"");
        assert!(result.is_err());
    }

    #[test]
    fn test_store_pseudo_header_rejects_ctl_in_value() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = make_generic_kawa(&mut pool, Kind::Request);
        let result = store_pseudo_header(&Store::Empty, false, &mut kawa, b"/foo\r\n");
        assert!(result.is_err());
        let result = store_pseudo_header(&Store::Empty, false, &mut kawa, b"a\x00b");
        assert!(result.is_err());
    }

    // ── handle_header: request pseudo-header & CTL/smuggling rejection ────

    /// HPACK-encode a header list and call `handle_header`, returning the
    /// resulting `Result` so callers can assert on rejections.
    fn try_decode_request_headers(
        pool: &mut crate::pool::Pool,
        headers: &[(&[u8], &[u8])],
        end_stream: bool,
    ) -> Result<(), (H2Error, bool)> {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for &(name, value) in headers {
            encoder.encode_header_into((name, value), &mut encoded);
        }
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut prioriser = Prioriser::default();
        let mut kawa = make_generic_kawa(pool, Kind::Request);
        struct NoOpCallbacks;
        impl kawa::h1::ParserCallbacks<crate::pool::Checkout> for NoOpCallbacks {
            fn on_headers(&mut self, _kawa: &mut GenericHttpStream) {}
        }
        let mut callbacks = NoOpCallbacks;
        handle_header(
            &mut decoder,
            &mut prioriser,
            1,
            &mut kawa,
            &encoded,
            end_stream,
            &mut callbacks,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
        )
        .1
    }

    fn try_decode_response_headers(
        pool: &mut crate::pool::Pool,
        headers: &[(&[u8], &[u8])],
        end_stream: bool,
    ) -> Result<(), (H2Error, bool)> {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for &(name, value) in headers {
            encoder.encode_header_into((name, value), &mut encoded);
        }
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut prioriser = Prioriser::default();
        let mut kawa = make_generic_kawa(pool, Kind::Response);
        struct NoOpCallbacks;
        impl kawa::h1::ParserCallbacks<crate::pool::Checkout> for NoOpCallbacks {
            fn on_headers(&mut self, _kawa: &mut GenericHttpStream) {}
        }
        let mut callbacks = NoOpCallbacks;
        handle_header(
            &mut decoder,
            &mut prioriser,
            1,
            &mut kawa,
            &encoded,
            end_stream,
            &mut callbacks,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
        )
        .1
    }

    #[test]
    fn test_handle_header_rejects_crlf_in_regular_header_value() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for bad in [&b"20"[..], b"abc", b"+200", b" 200", b"00200", b"2000"] {
            let err = try_decode_response_headers(
                &mut pool,
                &[(b":status", bad), (b"content-type", b"text/html")],
                true,
            );
            assert!(err.is_err(), ":status {bad:?} must be rejected");
        }
    }

    #[test]
    fn test_handle_header_rejects_empty_status() {
        // Response pseudo-header emptiness could slip through
        // if the three-digit guard were removed. Locks in `v.len() != 3` as
        // the rejection gate for an empty :status (HPACK allows zero-length
        // field values, so this must be enforced explicitly). A server
        // emitting :status = "" would otherwise produce a malformed H1
        // response ("HTTP/1.1  FromH2") on the backend side.
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let err = try_decode_response_headers(
            &mut pool,
            &[(b":status", b""), (b"content-type", b"text/html")],
            true,
        );
        assert!(err.is_err(), "empty :status must be rejected");
    }

    #[test]
    fn test_handle_header_rejects_missing_status() {
        // RFC 9113 §8.3.2: response HEADERS MUST contain :status. If no
        // :status pseudo-header is present at all, the post-loop
        // `status.is_empty()` check (line 851 of the production path) is the
        // backstop that converts the absence into a stream-level
        // PROTOCOL_ERROR. Without this test, silently-downgraded-to-H1
        // responses with no status line could slip through.
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let err = try_decode_response_headers(&mut pool, &[(b"content-type", b"text/html")], true);
        assert!(err.is_err(), "response without :status must be rejected");
    }

    #[test]
    fn test_handle_header_rejects_ctl_in_cookie_value() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);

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
            let mut kawa = make_generic_kawa(&mut pool, Kind::Request);
            let result = write_regular_header(&mut kawa, b"content-length", val);
            assert!(
                matches!(result, Err(RejectReason::DuplicateCl)),
                "content-length {label:?} ({val:?}) must yield DuplicateCl, got {result:?}",
            );
        }

        // Valid: a plain digit string must be accepted and set BodySize::Length.
        let mut kawa = make_generic_kawa(&mut pool, Kind::Request);
        let result = write_regular_header(&mut kawa, b"content-length", b"42");
        assert!(
            result.is_ok(),
            "valid content-length '42' was rejected: {result:?}"
        );
        assert_eq!(
            kawa.body_size,
            kawa::BodySize::Length(42),
            "body_size must be Length(42) after parsing '42'",
        );
    }

    // ── field values: leading / trailing SP / HTAB (RFC 9113 §8.2.1) ─────

    /// The `(name, value)` of every header a decoded block stored, and the
    /// HTTP/1.1 head kawa serializes from it — what a predicate, the
    /// Basic-auth check and an H1 peer read.
    type StoredBlock = (Vec<(Vec<u8>, Vec<u8>)>, String);

    /// Decode `headers` as a `kind` field block (END_STREAM set) through
    /// `handle_header`, then serialize it for an HTTP/1.1 peer.
    fn stored_block(
        pool: &mut crate::pool::Pool,
        kind: Kind,
        headers: &[(&[u8], &[u8])],
    ) -> StoredBlock {
        let (_events, result, mut kawa) = decode_block(pool, kind, headers, true);
        assert!(result.is_ok(), "handle_header failed: {:?}", result.err());
        (stored_fields(&kawa), h1_head(&mut kawa))
    }

    /// What `handle_header` made of a field block: the metric events it
    /// returned, its verdict, and the message it left in kawa.
    type DecodedBlock = (
        Vec<MetricEvent>,
        Result<(), (H2Error, bool)>,
        GenericHttpStream,
    );

    /// HPACK-encode `headers` and decode them as a `kind` field block through
    /// `handle_header`, whether the block is accepted or refused.
    fn decode_block(
        pool: &mut crate::pool::Pool,
        kind: Kind,
        headers: &[(&[u8], &[u8])],
        end_stream: bool,
    ) -> DecodedBlock {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for &(name, value) in headers {
            encoder.encode_header_into((name, value), &mut encoded);
        }
        let mut kawa = make_generic_kawa(pool, kind);
        struct NoOpCallbacks;
        impl kawa::h1::ParserCallbacks<crate::pool::Checkout> for NoOpCallbacks {
            fn on_headers(&mut self, _kawa: &mut GenericHttpStream) {}
        }
        let (events, result) = handle_header(
            &mut crate::protocol::mux::hpack::Decoder::new(),
            &mut Prioriser::default(),
            1,
            &mut kawa,
            &encoded,
            end_stream,
            &mut NoOpCallbacks,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
        );
        (events, result, kawa)
    }

    /// The `(name, value)` of every header `kawa` stores and has not elided.
    fn stored_fields(kawa: &GenericHttpStream) -> Vec<(Vec<u8>, Vec<u8>)> {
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
    fn h1_head(kawa: &mut GenericHttpStream) -> String {
        kawa.prepare(&mut kawa::h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let head: Vec<u8> = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect();
        String::from_utf8(head).expect("the serialized head must be UTF-8")
    }

    /// The first stored value of `name`, as `FrontRequestHeaders::header`
    /// (`crates/lib/src/protocol/mux/router.rs`) hands it to a header predicate.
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
            let (stored, head) =
                stored_block(&mut pool, Kind::Request, &request_with(b"x-debug", sent));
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for sent in [&b""[..], b" ", b"\t", b" \t "] {
            let (stored, head) =
                stored_block(&mut pool, Kind::Request, &request_with(b"x-empty", sent));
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

    /// The Basic-auth check (`decode_basic_credentials`,
    /// `crates/lib/src/protocol/mux/auth.rs`) reads the stored value and assumes the
    /// parser removed the whitespace around it. A trailing SP or a leading
    /// HTAB used to refuse, over HTTP/2 only, a credential HTTP/1.1 accepts.
    ///
    /// TO SEE THIS RED: store `value` instead of `trim_ows(value)` in
    /// `write_regular_header`.
    #[test]
    fn a_padded_authorization_value_authenticates_as_on_http1() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for sent in [
            &b"Basic YWRtaW46c2VjcmV0"[..],
            b"Basic YWRtaW46c2VjcmV0 ",
            b"\tBasic YWRtaW46c2VjcmV0",
            b" Basic YWRtaW46c2VjcmV0\t",
        ] {
            let (stored, _) = stored_block(
                &mut pool,
                Kind::Request,
                &request_with(b"authorization", sent),
            );
            let value = stored_value(&stored, b"authorization").expect("authorization is stored");
            let credentials = crate::protocol::mux::auth::decode_basic_credentials(&value);
            assert_eq!(
                credentials.map(|(username, _)| username).as_deref(),
                Some("admin"),
                "authorization sent as {sent:?}"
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let (stored, head) = stored_block(
            &mut pool,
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
    /// closure of `handle_trailer`.
    #[test]
    fn a_padded_trailer_value_is_stored_trimmed() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for kind in [Kind::Request, Kind::Response] {
            let mut kawa = kawa_past_headers(&mut pool, kind);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
    /// TO SEE THIS RED: drop the `code == 101` check of `handle_header`.
    #[test]
    fn a_101_response_is_a_stream_protocol_error() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
    /// `handle_header`.
    #[test]
    fn an_interim_response_that_ends_the_stream_is_a_stream_protocol_error() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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

    /// Hand `block` to [`handle_header`] as a frame of a backend response.
    fn decode_response_block(
        decoder: &mut crate::protocol::mux::hpack::Decoder,
        kawa: &mut GenericHttpStream,
        block: &[u8],
        end_stream: bool,
    ) -> Result<(), (H2Error, bool)> {
        handle_header(
            decoder,
            &mut Prioriser::default(),
            1,
            kawa,
            block,
            end_stream,
            &mut kawa::h1::NoCallbacks,
            65_536,
            100,
            false,
        )
        .1
    }

    /// An H1 frontend may write while an interim head is still queued in front
    /// of a refused one. The blocks of the latter reached its converter with
    /// no status line, which it cannot write: the worker panicked.
    #[test]
    fn a_refused_head_leaves_no_block_behind() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
            let mut kawa =
                GenericHttpStream::new(Kind::Response, kawa::Buffer::new(pool.checkout().unwrap()));
            let mut decoder = crate::protocol::mux::hpack::Decoder::new();
            assert_eq!(
                decode_response_block(&mut decoder, &mut kawa, block, end_stream),
                Err(expected),
                "{block:x?}"
            );
            assert!(kawa.blocks.is_empty(), "{block:x?}");
            kawa.prepare(&mut kawa::h1::BlockConverter);
            assert!(kawa.out.is_empty(), "{block:x?}");
        }
    }

    /// RFC 9113 §4.3: a trailer block refused because it does not end the
    /// stream is decoded all the same. The connection outlives the stream,
    /// and its next blocks name the entries this one added.
    ///
    /// TO SEE THIS RED: refuse the block at the top of `handle_trailer`.
    #[test]
    fn a_trailer_block_that_does_not_end_the_stream_is_decoded_before_it_is_refused() {
        let mut pool = crate::pool::Pool::with_capacity(2, 2, 4096);
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut kawa = make_generic_kawa(&mut pool, Kind::Response);
        assert_eq!(
            decode_response_block(&mut decoder, &mut kawa, b"\x88", false),
            Ok(())
        );
        assert_eq!(
            decode_response_block(&mut decoder, &mut kawa, b"\x40\x03x-a\x01b", false),
            Err((H2Error::ProtocolError, false))
        );
        // `x-a: b`, by the index it took in the dynamic table.
        let mut next = make_generic_kawa(&mut pool, Kind::Response);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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

    // ── CONNECT is refused ────────────────────────────────────────────────

    /// The fields of a block, as `decode_block` takes them.
    type Fields = [(&'static [u8], &'static [u8])];

    /// The reason keys of the header rejections among `events`.
    fn rejection_keys(events: &[MetricEvent]) -> Vec<&'static str> {
        events
            .iter()
            .filter_map(|event| match event {
                MetricEvent::HeaderRejected { reason_key } => Some(*reason_key),
                _ => None,
            })
            .collect()
    }

    /// Sōzu sets up no tunnel. A CONNECT that carried `:scheme` and `:path`,
    /// which RFC 9113 §8.5 forbids, passed the presence gate as an ordinary
    /// request and reached an HTTP/1.1 backend as `CONNECT / HTTP/1.1`. Every
    /// CONNECT is refused once its block is decoded, in any case of the
    /// method, counted under its own reason, and what it carried is kept for
    /// the access log: its method, its authority, and its path when it has
    /// one.
    ///
    /// TO SEE THIS RED: delete the CONNECT clause of `handle_header`, the one
    /// that counts `RejectReason::ConnectMethod`. The first row is then
    /// accepted: `left: Ok(())`, `right: Err((ProtocolError, false))`.
    #[test]
    fn a_connect_request_is_refused_whatever_its_pseudo_headers() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        // (label, fields, path the access log keeps)
        let cases: [(&str, &Fields, Option<&[u8]>); 5] = [
            (
                "four pseudo-headers",
                &[
                    (b":method", b"CONNECT"),
                    (b":scheme", b"https"),
                    (b":path", b"/"),
                    (b":authority", b"example.com:443"),
                ],
                Some(b"/"),
            ),
            (
                "RFC 9113 §8.5 form",
                &[
                    (b":method", b"CONNECT"),
                    (b":authority", b"example.com:443"),
                ],
                None,
            ),
            (
                "lowercase",
                &[
                    (b":method", b"connect"),
                    (b":scheme", b"https"),
                    (b":path", b"/"),
                    (b":authority", b"example.com:443"),
                ],
                Some(b"/"),
            ),
            (
                "method last",
                &[
                    (b":authority", b"example.com:443"),
                    (b":scheme", b"https"),
                    (b":path", b"/chat"),
                    (b":method", b"CONNECT"),
                    (b"x-after", b"1"),
                ],
                Some(b"/chat"),
            ),
            (
                "path that is not in origin form",
                &[
                    (b":method", b"CONNECT"),
                    (b":scheme", b"https"),
                    (b":path", b"example.com:443"),
                    (b":authority", b"example.com:443"),
                ],
                Some(b"example.com:443"),
            ),
        ];
        for (label, headers, logged_path) in cases {
            for end_stream in [false, true] {
                let (events, result, kawa) =
                    decode_block(&mut pool, Kind::Request, headers, end_stream);
                assert_eq!(
                    result,
                    Err((H2Error::ProtocolError, false)),
                    "{label}, END_STREAM {end_stream}: a CONNECT is a stream error"
                );
                assert_eq!(
                    rejection_keys(&events),
                    ["h2.headers.rejected.connect_method"],
                    "{label}, END_STREAM {end_stream}"
                );
                let StatusLine::Request {
                    method,
                    authority,
                    path,
                    ..
                } = &kawa.detached.status_line
                else {
                    panic!(
                        "{label}: the refused request line is recorded, got {:?}",
                        kawa.detached.status_line
                    );
                };
                let buffer = kawa.storage.buffer();
                assert!(
                    method
                        .data_opt(buffer)
                        .is_some_and(|method| method.eq_ignore_ascii_case(b"CONNECT")),
                    "{label}: the access log names the refused method"
                );
                assert_eq!(
                    authority.data_opt(buffer),
                    Some(&b"example.com:443"[..]),
                    "{label}: the access log keeps the authority"
                );
                assert_eq!(
                    path.data_opt(buffer),
                    logged_path,
                    "{label}: the access log keeps the path"
                );
                assert!(
                    kawa.is_error() && kawa.blocks.is_empty(),
                    "{label}: nothing of a refused CONNECT is left to forward"
                );
            }
        }
    }

    /// Non-regression for the CONNECT clause: it judges the whole method, and
    /// the method alone. A method that only starts with, or is a prefix of,
    /// `CONNECT` is a token like any other, and `CONNECT` in a path or in a
    /// field value is not a method.
    #[test]
    fn a_method_that_is_not_connect_is_still_accepted() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for method in [&b"GET"[..], b"CONNECTX", b"CONNEC", b"XCONNECT"] {
            let (events, result, mut kawa) = decode_block(
                &mut pool,
                Kind::Request,
                &[
                    (b":method", method),
                    (b":scheme", b"https"),
                    (b":path", b"/CONNECT"),
                    (b":authority", b"example.com"),
                    (b"x-method", b"CONNECT"),
                ],
                true,
            );
            let method = String::from_utf8_lossy(method);
            assert_eq!(result, Ok(()), "method {method}");
            assert_eq!(rejection_keys(&events), [""; 0], "method {method}");
            let head = h1_head(&mut kawa);
            assert!(
                head.starts_with(&format!("{method} /CONNECT HTTP/1.1\r\n")),
                "method {method}: forwarded as sent, got {head:?}"
            );
        }
    }

    /// A block already refused for one of its fields keeps that reason
    /// alone: it is not counted as a CONNECT on top of it. That holds for a
    /// field read before `:method` and for one read after it, and for an
    /// extended CONNECT (RFC 8441), whose `:protocol` Sōzu does not know.
    ///
    /// TO SEE THIS RED: drop `!invalid_headers &&` from the CONNECT clause of
    /// `handle_header`. Every row then carries two reasons, its own and
    /// `h2.headers.rejected.connect_method`.
    #[test]
    fn a_connect_refused_for_another_field_keeps_one_reason() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let cases: [(&str, &Fields, &str); 4] = [
            (
                "second :method",
                &[(b":method", b"CONNECT"), (b":method", b"GET")],
                "h2.headers.rejected.duplicate_pseudo",
            ),
            (
                "pseudo-header after a regular field",
                &[
                    (b":method", b"CONNECT"),
                    (b"x-first", b"1"),
                    (b":authority", b"example.com:443"),
                ],
                "h2.headers.rejected.pseudo_after_regular",
            ),
            (
                "scheme refused before the method is read",
                &[(b":scheme", b"ftp"), (b":method", b"CONNECT")],
                "h2.headers.rejected.invalid_scheme",
            ),
            (
                "extended (RFC 8441)",
                &[
                    (b":method", b"CONNECT"),
                    (b":protocol", b"websocket"),
                    (b":scheme", b"https"),
                    (b":path", b"/chat"),
                    (b":authority", b"example.com"),
                ],
                "h2.headers.rejected.unknown_pseudo",
            ),
        ];
        for (label, headers, reason) in cases {
            let (events, result, _kawa) = decode_block(&mut pool, Kind::Request, headers, true);
            assert_eq!(result, Err((H2Error::ProtocolError, false)), "{label}");
            assert_eq!(rejection_keys(&events), [reason], "{label}");
        }
    }

    // ── content-length repeated with one value ────────────────────────────

    /// RFC 9110 §8.6: a recipient may take a Content-Length repeated with one
    /// value as that value once. Each `content-length` field of a block was
    /// stored, so `content-length: 5` sent twice reached an HTTP/1.1 backend
    /// as two `content-length: 5` lines, which a backend may refuse or read
    /// as the list `5, 5`. The repeat is accepted and not stored: one line
    /// reaches the backend, as on the HTTP/1.1 path, where kawa elides it.
    ///
    /// TO SEE THIS RED: delete the `has_content_length` early return of
    /// `write_regular_header`. The second field is then stored like the
    /// first, and the function's own post-condition stops the test: `a
    /// stored content-length must be the only one`.
    #[test]
    fn a_repeated_content_length_is_stored_once() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        const CL: &[u8] = b"content-length";
        // (label, kind, END_STREAM, regular fields, value stored, length)
        type Case = (
            &'static str,
            Kind,
            bool,
            &'static [(&'static [u8], &'static [u8])],
            &'static str,
            usize,
        );
        let cases: [Case; 7] = [
            (
                "twice",
                Kind::Request,
                false,
                &[(CL, b"5"), (CL, b"5")],
                "5",
                5,
            ),
            (
                "three times",
                Kind::Request,
                false,
                &[(CL, b"5"), (CL, b"5"), (CL, b"5")],
                "5",
                5,
            ),
            (
                "around another field",
                Kind::Request,
                false,
                &[(CL, b"5"), (b"x-between", b"1"), (CL, b"5")],
                "5",
                5,
            ),
            (
                "another spelling of the length",
                Kind::Request,
                false,
                &[(CL, b"5"), (CL, b"05")],
                "5",
                5,
            ),
            (
                "zero with END_STREAM",
                Kind::Request,
                true,
                &[(CL, b"0"), (CL, b"0")],
                "0",
                0,
            ),
            (
                "response",
                Kind::Response,
                false,
                &[(CL, b"5"), (CL, b"5")],
                "5",
                5,
            ),
            ("once", Kind::Request, false, &[(CL, b"5")], "5", 5),
        ];
        for (label, kind, end_stream, fields, value, length) in cases {
            let mut headers: Vec<(&[u8], &[u8])> = match kind {
                Kind::Request => vec![
                    (b":method", b"POST"),
                    (b":scheme", b"https"),
                    (b":path", b"/"),
                    (b":authority", b"example.com"),
                ],
                Kind::Response => vec![(b":status", b"200")],
            };
            headers.extend_from_slice(fields);
            let (events, result, mut kawa) = decode_block(&mut pool, kind, &headers, end_stream);
            assert_eq!(result, Ok(()), "{label}");
            assert_eq!(rejection_keys(&events), [""; 0], "{label}");
            assert_eq!(kawa.body_size, BodySize::Length(length), "{label}");
            let stored: Vec<_> = stored_fields(&kawa)
                .into_iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(CL))
                .collect();
            assert_eq!(stored.len(), 1, "{label}: stored {stored:?}");
            assert_eq!(stored[0].1, value.as_bytes(), "{label}");
            let head = h1_head(&mut kawa).to_ascii_lowercase();
            assert_eq!(
                head.matches("content-length:").count(),
                1,
                "{label}: an HTTP/1.1 peer receives one Content-Length, got {head:?}"
            );
            assert!(
                head.contains(&format!("\r\ncontent-length: {value}\r\n")),
                "{label}: got {head:?}"
            );
        }
    }

    /// Non-regression: a Content-Length repeated with another value is still
    /// refused, in either order and after an accepted repeat.
    #[test]
    fn a_content_length_repeated_with_another_value_is_still_refused() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        const CL: &[u8] = b"content-length";
        let cases: [&[(&[u8], &[u8])]; 3] = [
            &[(CL, b"5"), (CL, b"6")],
            &[(CL, b"6"), (CL, b"5")],
            &[(CL, b"5"), (CL, b"5"), (CL, b"6")],
        ];
        for fields in cases {
            let mut headers: Vec<(&[u8], &[u8])> = vec![
                (b":method", b"POST"),
                (b":scheme", b"https"),
                (b":path", b"/"),
                (b":authority", b"example.com"),
            ];
            headers.extend_from_slice(fields);
            let (events, result, _kawa) = decode_block(&mut pool, Kind::Request, &headers, false);
            assert_eq!(
                result,
                Err((H2Error::ProtocolError, false)),
                "fields {fields:?}"
            );
            assert_eq!(rejection_keys(&events).len(), 1, "fields {fields:?}");
        }
    }

    /// Non-regression: a repeat is judged like a first field. One that is not
    /// `1*DIGIT` is refused, even when it would read as the length already
    /// stored once trimmed or stripped of a sign.
    #[test]
    fn a_repeated_content_length_that_is_not_digits_is_still_refused() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        for repeat in [&b" 5"[..], b"5 ", b"5\t", b"+5", b""] {
            let (events, result, _kawa) = decode_block(
                &mut pool,
                Kind::Request,
                &[
                    (b":method", b"POST"),
                    (b":scheme", b"https"),
                    (b":path", b"/"),
                    (b":authority", b"example.com"),
                    (b"content-length", b"5"),
                    (b"content-length", repeat),
                ],
                false,
            );
            assert_eq!(
                result,
                Err((H2Error::ProtocolError, false)),
                "repeat {repeat:?}"
            );
            assert_eq!(
                rejection_keys(&events),
                ["h2.headers.rejected.duplicate_cl"],
                "repeat {repeat:?}"
            );
        }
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = make_generic_kawa(&mut pool, Kind::Request);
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

    // ── handle_trailer: CTL rejection ─────────────────────────────────────

    #[test]
    fn test_handle_trailer_rejects_ctl_in_value() {
        use kawa::Buffer;
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let checkout = pool.checkout().expect("checkout");
        let mut kawa: GenericHttpStream = kawa::Kawa::new(Kind::Request, Buffer::new(checkout));
        // Fake: move out of the initial phase so handle_header routes to
        // handle_trailer. Easiest: push a StatusLine and move the head.
        kawa.push_block(Block::StatusLine);
        kawa.detached.status_line = StatusLine::Request {
            version: Version::V20,
            method: Store::Static(b"GET"),
            uri: Store::Static(b"/"),
            authority: Store::Static(b"example.com"),
            path: Store::Static(b"/"),
        };
        // HPACK-encode a trailer with LF in the value.
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        encoder.encode_header_into((&b"x-trailer"[..], &b"val\nsmuggled"[..]), &mut encoded);
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let err = handle_trailer(
            &mut kawa,
            &encoded,
            true,
            &mut decoder,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
            &mut Vec::new(),
        );
        assert!(err.is_err(), "LF in trailer value must be rejected");
    }

    // ── handle_trailer: forbidden-field elision (sozu-proxy/sozu#1714) ────

    /// A kawa of `kind` past its initial HEADERS, so `handle_header` would
    /// route the next field block to `handle_trailer`.
    fn kawa_past_headers(pool: &mut crate::pool::Pool, kind: Kind) -> GenericHttpStream {
        use kawa::Buffer;
        let checkout = pool.checkout().expect("checkout");
        let mut kawa: GenericHttpStream = kawa::Kawa::new(kind, Buffer::new(checkout));
        kawa.push_block(Block::StatusLine);
        kawa
    }

    /// What `run_trailer` observed: the result of `handle_trailer`, the
    /// metric events it recorded and the trailer names it kept.
    type TrailerRun = (Result<(), (H2Error, bool)>, Vec<MetricEvent>, Vec<Vec<u8>>);

    /// Run `handle_trailer` over `fields`, HPACK-encoded.
    fn run_trailer(kawa: &mut GenericHttpStream, fields: &[(&[u8], &[u8])]) -> TrailerRun {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for (name, value) in fields {
            encoder.encode_header_into((*name, *value), &mut encoded);
        }
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut events = Vec::new();
        let result = handle_trailer(
            kawa,
            &encoded,
            true,
            &mut decoder,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
            &mut events,
        );
        let buf = kawa.storage.buffer();
        let kept = kawa
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Header(Pair { key, .. }) => Some(key.data(buf).to_vec()),
                _ => None,
            })
            .collect();
        (result, events, kept)
    }

    /// Every request trailer field named in `TRAILER_FORBIDDEN_FIELDS` is
    /// elided and counted, and the other fields are kept, whatever backend
    /// the request goes to: the kawa filtered here is what both the H1
    /// serializer and `H2BlockConverter` read.
    ///
    /// TO SEE THIS RED: drop the `TRAILER_FORBIDDEN_FIELDS` check from the
    /// decode closure of `handle_trailer`.
    #[test]
    fn test_handle_trailer_elides_forbidden_request_fields() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
        // Every forbidden name that `classify_invalid_h2_header` does not
        // already refuse as connection-specific (RFC 9113 §8.2.2).
        let connection_specific: [&[u8]; 6] = [
            b"connection",
            b"keep-alive",
            b"proxy-connection",
            b"transfer-encoding",
            b"upgrade",
            b"te",
        ];
        let forbidden: Vec<&[u8]> = TRAILER_FORBIDDEN_FIELDS
            .iter()
            .copied()
            .filter(|name| !connection_specific.contains(name))
            .collect();
        assert_eq!(
            forbidden.len(),
            TRAILER_FORBIDDEN_FIELDS.len() - connection_specific.len()
        );
        let mut fields: Vec<(&[u8], &[u8])> = vec![(b"x-checksum", b"abc123")];
        fields.extend(forbidden.iter().map(|name| (*name, &b"forged"[..])));
        fields.push((b"grpc-status", b"0"));

        let (result, events, kept) = run_trailer(&mut kawa, &fields);

        assert!(
            result.is_ok(),
            "forbidden fields are elided, not refused: {result:?}"
        );
        assert_eq!(
            kept,
            vec![b"x-checksum".to_vec(), b"grpc-status".to_vec()],
            "only the fields outside TRAILER_FORBIDDEN_FIELDS reach the backend"
        );
        let elided = events
            .iter()
            .filter(|event| matches!(event, MetricEvent::TrailerForbiddenFieldElided))
            .count();
        assert_eq!(elided, forbidden.len(), "one increment per elided field");
        assert_eq!(events.len(), forbidden.len(), "no other metric event");
        assert!(matches!(kawa.parsing_phase, ParsingPhase::Terminated));
    }

    /// The connection-specific names `TRAILER_FORBIDDEN_FIELDS` shares with
    /// RFC 9113 §8.2.2 keep their stream error instead of being elided.
    #[test]
    fn test_handle_trailer_still_refuses_connection_specific_fields() {
        // `te` carries `x` here, not `trailers`, the one value RFC 9113
        // §8.2.2 allows.
        for name in [
            &b"connection"[..],
            b"keep-alive",
            b"proxy-connection",
            b"transfer-encoding",
            b"upgrade",
            b"te",
        ] {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
            let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
            let (result, events, _) = run_trailer(&mut kawa, &[(name, b"x")]);
            assert!(
                matches!(result, Err((H2Error::ProtocolError, false))),
                "{} must stay a malformed trailer: {result:?}",
                String::from_utf8_lossy(name)
            );
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, MetricEvent::TrailerForbiddenFieldElided)),
                "a refused field is not counted as elided"
            );
        }
    }

    /// `te: trailers` is the one `te` value RFC 9113 §8.2.2 allows, so it
    /// passes `classify_invalid_h2_header`; as a request trailer it is then
    /// elided and counted like any other name of `TRAILER_FORBIDDEN_FIELDS`.
    ///
    /// TO SEE THIS RED: drop the `TRAILER_FORBIDDEN_FIELDS` check from the
    /// decode closure of `handle_trailer`.
    #[test]
    fn test_handle_trailer_elides_te_trailers() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
        let (result, events, kept) =
            run_trailer(&mut kawa, &[(b"te", b"trailers"), (b"grpc-status", b"0")]);
        assert!(
            result.is_ok(),
            "`te: trailers` is elided, not refused: {result:?}"
        );
        assert_eq!(kept, vec![b"grpc-status".to_vec()]);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(
            events[0],
            MetricEvent::TrailerForbiddenFieldElided
        ));
    }

    /// An elided field still counts against `max_header_fields`, as on H1:
    /// three fields, two of them forbidden, against a bound of two, are
    /// refused with ENHANCE_YOUR_CALM.
    ///
    /// TO SEE THIS RED: in `handle_trailer`, move the forbidden-field check
    /// above the `field_count` increment.
    #[test]
    fn test_handle_trailer_elided_fields_count_against_the_bound() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for field in [
            (&b"authorization"[..], &b"Bearer forged"[..]),
            (b"cookie", b"session=forged"),
            (b"grpc-status", b"0"),
        ] {
            encoder.encode_header_into(field, &mut encoded);
        }
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut events = Vec::new();
        let result = handle_trailer(
            &mut kawa,
            &encoded,
            true,
            &mut decoder,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            2,
            false,
            &mut events,
        );
        assert!(
            matches!(result, Err((H2Error::EnhanceYourCalm, false))),
            "the third field goes over the bound of two: {result:?}"
        );
    }

    /// The name of a forbidden trailer field may come from the HPACK dynamic
    /// table rather than a literal: `authorization` is inserted by an earlier
    /// field block on the same connection, and the trailer block names it by
    /// index 62 (the first dynamic entry, RFC 7541 §2.3.3). It is still
    /// elided and counted.
    ///
    /// TO SEE THIS RED: drop the `TRAILER_FORBIDDEN_FIELDS` check from the
    /// decode closure of `handle_trailer`.
    #[test]
    fn test_handle_trailer_elides_a_forbidden_name_from_the_dynamic_table() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        // Literal with incremental indexing, new name: adds
        // `authorization: prime` to the dynamic table at index 62.
        let mut prime = vec![0x40, 13];
        prime.extend_from_slice(b"authorization");
        prime.push(5);
        prime.extend_from_slice(b"prime");
        decoder
            .decode_with_cb(&prime, |_, _| {})
            .expect("the priming block decodes");
        // Literal with incremental indexing, name indexed at 62, then a
        // literal without indexing for `grpc-status: 0`.
        let mut trailers = vec![0x40 | 62, 6];
        trailers.extend_from_slice(b"forged");
        trailers.extend_from_slice(&[0x00, 11]);
        trailers.extend_from_slice(b"grpc-status");
        trailers.extend_from_slice(&[1, b'0']);
        let mut events = Vec::new();
        let result = handle_trailer(
            &mut kawa,
            &trailers,
            true,
            &mut decoder,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
            &mut events,
        );
        assert!(result.is_ok(), "{result:?}");
        let buf = kawa.storage.buffer();
        let kept: Vec<Vec<u8>> = kawa
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Header(Pair { key, .. }) => Some(key.data(buf).to_vec()),
                _ => None,
            })
            .collect();
        assert_eq!(kept, vec![b"grpc-status".to_vec()]);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(
            events[0],
            MetricEvent::TrailerForbiddenFieldElided
        ));
    }

    /// A response trailer is left alone, as `HttpContext::filter_request_trailers`
    /// leaves H1 response trailers alone.
    #[test]
    fn test_handle_trailer_keeps_forbidden_names_in_responses() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 16384);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Response);
        let (result, events, kept) = run_trailer(
            &mut kawa,
            &[
                (b"content-type", b"application/grpc"),
                (b"grpc-status", b"0"),
            ],
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            kept,
            vec![b"content-type".to_vec(), b"grpc-status".to_vec()]
        );
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn test_h2_cookie_value_with_equals() {
        // Cookie value containing '=' (e.g., base64-encoded token)
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_request_headers(
            &mut pool,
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

    #[test]
    fn test_handle_header_host_matches_authority_is_deduplicated() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_request_headers(
            &mut pool,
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

    #[test]
    fn test_handle_header_host_mismatch_rejected() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_request_headers(
            &mut pool,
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_request_headers(
            &mut pool,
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
    // ── handle_trailer: spoof-vector elision per RFC 9110 §6.5 ───────────

    /// Helper: HPACK-encode a set of trailer pairs and run them through
    /// `handle_trailer`. Returns the kawa stream so the caller can
    /// inspect which trailer headers landed in `kawa.blocks`.
    fn decode_trailer(
        pool: &mut crate::pool::Pool,
        trailers: &[(&[u8], &[u8])],
    ) -> GenericHttpStream {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for &(name, value) in trailers {
            encoder.encode_header_into((name, value), &mut encoded);
        }

        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut kawa = make_generic_kawa(pool, Kind::Request);

        let result = handle_trailer(
            &mut kawa,
            &encoded,
            true, // end_stream
            &mut decoder,
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false, // elide_x_real_ip — listener flag, not the trailer-side gate
            &mut Vec::new(),
        );
        assert!(result.is_ok(), "handle_trailer failed: {:?}", result.err());
        kawa
    }

    /// Returns the lowercased trailer keys that survived the elision filter.
    fn surviving_trailer_keys(kawa: &GenericHttpStream) -> Vec<Vec<u8>> {
        let buf = kawa.storage.buffer();
        kawa.blocks
            .iter()
            .filter_map(|b| match b {
                Block::Header(Pair { key, .. }) => Some(key.data(buf).to_vec()),
                _ => None,
            })
            .collect()
    }

    /// RFC 9110 §6.5 forbids trailers from carrying message-routing
    /// fields. The initial-HEADERS path rewrites four client-attribution
    /// headers (`X-Real-IP`, `X-Forwarded-For`, `Forwarded`,
    /// `X-Request-Id`). An H2 client must not be able to smuggle a
    /// spoofed copy as a trailer, since H2 backends that merge trailers
    /// into their header view would observe the attacker-controlled
    /// value. Drop them unconditionally.
    #[test]
    fn handle_trailer_elides_spoof_vector_headers() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_trailer(
            &mut pool,
            &[
                (b"x-real-ip", b"1.2.3.4"),
                (b"x-forwarded-for", b"5.6.7.8"),
                (b"forwarded", b"for=9.10.11.12"),
                (b"x-request-id", b"attacker-correlation-id"),
                (b"x-trailer-keep", b"please-keep-me"),
            ],
        );
        let surviving = surviving_trailer_keys(&kawa);
        assert_eq!(
            surviving,
            vec![b"x-trailer-keep".to_vec()],
            "only non-spoof trailers must survive the RFC 9110 §6.5 elision"
        );
    }

    /// Each spoof-vector header must be dropped on its own, so a
    /// single-trailer attempt cannot bypass the filter just because the
    /// others are absent. The names come from the list shared with the H1
    /// trailer path (`TRAILER_SPOOF_VECTOR_HEADERS`,
    /// `crates/lib/src/protocol/kawa_h1/editor.rs`, sozu-proxy/sozu#1689).
    /// `x-forwarded-proto`, `-port` and `-host` are the rest of the
    /// `X-Forwarded-*` family the initial-HEADERS pass manages:
    /// `forwarded_headers = "rfc7239"` removes them there, and `both` /
    /// `x_forwarded` synthesise them, so a trailer copy is the same spoof
    /// vector in every mode (sozu#322).
    ///
    /// TO SEE THIS RED: drop `x-forwarded-proto` from
    /// `TRAILER_SPOOF_VECTOR_HEADERS`, or restore a name-by-name `matches!`
    /// in `handle_trailer` that omits it.
    #[test]
    fn handle_trailer_drops_each_spoof_header_individually() {
        for name in TRAILER_SPOOF_VECTOR_HEADERS {
            let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
            let kawa = decode_trailer(&mut pool, &[(name, b"v")]);
            let surviving = surviving_trailer_keys(&kawa);
            assert!(
                surviving.is_empty(),
                "trailer with only {} should leave no surviving block",
                std::str::from_utf8(name).unwrap()
            );
        }
    }

    /// Sanity: an unrelated trailer (e.g. `grpc-status`) is still kept.
    /// Without this we'd be silently breaking gRPC semantics.
    #[test]
    fn handle_trailer_keeps_grpc_status() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_trailer(&mut pool, &[(b"grpc-status", b"0")]);
        let surviving = surviving_trailer_keys(&kawa);
        assert_eq!(surviving, vec![b"grpc-status".to_vec()]);
    }

    /// Run `handle_trailer` over `fields` on a chunked `kind` kawa that holds
    /// one `hello` chunk, framed as `handle_data` frames a DATA frame for H1,
    /// and return what kawa's H1 serializer writes for it.
    fn h1_body_after_trailer(kind: Kind, fields: &[(&[u8], &[u8])]) -> String {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = make_generic_kawa(&mut pool, kind);
        kawa.body_size = BodySize::Chunked;
        kawa.push_block(Block::ChunkHeader(kawa::ChunkHeader {
            length: Store::Static(b"5"),
        }));
        kawa.push_block(Block::Chunk(kawa::Chunk {
            data: Store::Static(b"hello"),
        }));
        kawa.push_block(Block::Flags(Flags {
            end_body: false,
            end_chunk: true,
            end_header: false,
            end_stream: false,
        }));
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut encoded = Vec::new();
        for &(name, value) in fields {
            encoder.encode_header_into((name, value), &mut encoded);
        }
        let result = handle_trailer(
            &mut kawa,
            &encoded,
            true,
            &mut crate::protocol::mux::hpack::Decoder::new(),
            crate::protocol::mux::h2::MAX_HEADER_LIST_SIZE as u32,
            u32::MAX,
            false,
            &mut Vec::new(),
        );
        assert!(result.is_ok(), "handle_trailer failed: {:?}", result.err());

        kawa.prepare(&mut kawa::h1::BlockConverter);
        let buffer = kawa.storage.buffer();
        let serialized: Vec<u8> = kawa
            .out
            .iter()
            .flat_map(|block| match block {
                kawa::OutBlock::Store(store) => store.data(buffer).to_vec(),
                kawa::OutBlock::Delimiter => Vec::new(),
            })
            .collect();
        String::from_utf8(serialized).expect("the serialized body must be UTF-8")
    }

    /// A trailer block ends a chunked body with the last chunk `0\r\n`
    /// before its fields (RFC 9112 §7.1), in both directions an H2 peer
    /// sends trailers to an H1 one: a request towards an H1 backend and a
    /// response from an H2 backend towards an H1 client. Without it the
    /// first trailer field stands where the H1 peer reads a chunk-size line.
    ///
    /// TO SEE THIS RED: remove the `end_body` `Flags` block `handle_trailer`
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

    /// A trailer block with no field left, every one elided, still ends the
    /// chunked body with `0\r\n\r\n`. Without the last chunk the H1 peer
    /// read `5\r\nhello\r\n\r\n`, a body that never ends, and waited for
    /// the next chunk.
    ///
    /// TO SEE THIS RED: remove the `end_body` `Flags` block `handle_trailer`
    /// queues before the trailer fields.
    #[test]
    fn handle_trailer_with_every_field_elided_ends_the_chunked_body_on_h1() {
        for kind in [Kind::Request, Kind::Response] {
            assert_eq!(
                h1_body_after_trailer(kind, &[(b"x-real-ip", b"1.2.3.4")]),
                "5\r\nhello\r\n0\r\n\r\n",
                "{kind:?}: an emptied trailer block must still end the body"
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
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let kawa = decode_request_headers(
            &mut pool,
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

    /// A trailer block on a Content-Length-framed message is filtered and
    /// kept like any other: the spoof-vector and forbidden-field elisions
    /// run and are counted, and the remaining fields stay queued for an H2
    /// peer. Only the H1 write path drops the block
    /// (`drop_length_framed_trailers`, `h1.rs`).
    ///
    /// TO SEE THIS RED: return from the decode closure of `handle_trailer`
    /// before the elision checks when `body_size` is `BodySize::Length`.
    #[test]
    fn handle_trailer_filters_and_keeps_a_length_framed_block() {
        let mut pool = crate::pool::Pool::with_capacity(1, 1, 4096);
        let mut kawa = kawa_past_headers(&mut pool, Kind::Request);
        kawa.body_size = BodySize::Length(5);

        let (result, events, kept) = run_trailer(
            &mut kawa,
            &[
                (b"content-length", b"6666"),
                (b"x-forwarded-for", b"5.6.7.8"),
                (b"grpc-status", b"0"),
            ],
        );

        assert!(result.is_ok(), "handle_trailer failed: {:?}", result.err());
        assert_eq!(kept, vec![b"grpc-status".to_vec()]);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, MetricEvent::TrailerForbiddenFieldElided)),
            "the forbidden-field elision must be counted: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, MetricEvent::TrailerSpoofVectorElided)),
            "the spoof-vector elision must be counted: {events:?}"
        );
    }
}
