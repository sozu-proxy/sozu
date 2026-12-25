//! What a server may read in the path of a request target.
//!
//! Two servers given the same target do not always serve the same path. One
//! decodes `%61` into `a`, merges `//` and resolves `/./` and `/../` before it
//! looks the path up, and another does not. An intermediary that takes a decision
//! on a path, such as the policy to apply to it, has to know the paths its backend
//! may read in the target it forwards: decided on the raw target alone,
//! `/%61dmin/secret.txt` is not under `/admin` (Envoy CVE-2019-9901 is the same
//! class).
//!
//! [`read_at`] gives one reading of a target: a [`Decoding`] of its escapes
//! followed by a [`Reading`] of its segments. [`url_form`] gives what a WHATWG URL
//! parser leaves of the target before that ([`Stage`]). [`is_stable`] tells, in one
//! scan, that every reading leaves the target as it is. [`read_prefix`] and
//! [`url_pattern`] read the same way a pattern that paths are compared with.
//!
//! # The canonical form
//!
//! It is computed on the path span, the target up to its first `?` or `#`;
//! the rest is carried unchanged. A target that does not start with `/` is
//! canonical: `*`, an empty target, and what follows the authority of an
//! absolute-form target that has no path ([`crate::target::is_routable`]).
//! Following RFC 3986 §6.2.2 and §5.2.4, in this order:
//!
//! 1. a percent-escape of an unreserved character (ALPHA, DIGIT, `-`, `.`,
//!    `_`, `~`) is decoded, hex digits in either case; every other escape is
//!    kept with its hex digits upper-cased, so `%2f` becomes `%2F`. Decoding
//!    happens once: `%2561` stays `%2561`. A `%` not followed by two hex
//!    digits (`%zz`, a trailing `%4`) is kept literally, and an escape of a
//!    hex digit right behind such a literal `%` (`%%341`) is kept rather than
//!    decoded, because decoding it would spell an escape (`%41`) that was not
//!    in the target, and the form would no longer be its own canonical form;
//! 2. dot segments are removed, a `..` above the root stays at `/`, and runs
//!    of `/` are merged.
//!
//! The canonical form keeps `%2F`, `%5C`, a raw `\` and the escape of every
//! other reserved character or byte above 0x7F as they are; the decodings
//! below read them. A `;params` segment parameter, the case of the path and
//! every raw byte above 0x7F are opaque to every reading: never decoded,
//! never read as a separator.
//!
//! Backends disagree on the order of the two halves of step 2 when a path
//! holds both an empty segment and a dot segment: nginx, Go's `path.Clean`
//! and Python's `posixpath.normpath` merge slashes first and read
//! `/a//../admin` as `/admin`; a WHATWG URL parser applies RFC 3986 §5.2.4 to
//! the empty segment and reads it as `/a/admin`. Neither order alone is
//! enough, so both are readings of their own.
//!
//! # Partial readings
//!
//! A backend may also apply part of the canonical form only, and serve a path
//! neither canonical form names: one that decodes escapes and dispatches on
//! the decoded bytes reads `/%61dmin/../x` as `/admin/../x`, where both
//! canonical forms read `/x`. Three more readings stand for those backends:
//! escapes decoded only; escapes decoded and runs of `/` merged; escapes
//! decoded and dot segments removed, runs of `/` kept.
//!
//! # Decodings
//!
//! A backend may decode more escapes than step 1 does before it reads the
//! segments, and each of the five readings above follows each of four
//! [`Decoding`]s, every one decoding what the one before it does and more:
//!
//! 1. [`Decoding::Unreserved`]: step 1 of the canonical form;
//! 2. [`Decoding::Escapes`]: every escape but `%2F`, `%5C` and the opaque
//!    ones below, as Go's `ServeMux` does segment by segment, and a backend
//!    that keeps an encoded slash undecoded (Apache `AllowEncodedSlashes
//!    NoDecode`), both by their documentation. `/%40admin/x` reads `/@admin/x`,
//!    and `/%C3%A1rea/x` reads `/área/x`;
//! 3. [`Decoding::EncodedSlash`]: also `%2F` as `/`, as Python's `unquote`
//!    and Go's `URL.Path` do (Python 3.12 and Go 1.27, run), and nginx by its
//!    documentation: `/x%2F..%2Fadmin/s` reads `/x/../admin/s`, then
//!    `/admin/s`;
//! 4. [`Decoding::Backslash`]: also `%5C` and a raw `\` as `/`, as IIS does
//!    by its documentation: `/x\..\admin/s` reads `/admin/s`.
//!
//! Four escapes are opaque to every decoding. `%00`, because a backend either
//! refuses it or reads it as the end of a C string, and truncation is not a
//! reading here. `%25`, so a target is decoded exactly once: `%252F` stays
//! `%252F` and `%2561` stays `%2561`, and a form never holds a `%` that was
//! not written as one; a backend that decodes twice is not covered. `%3F` and
//! `%23`, because the backend reads the `?` or `#` they encode as a byte of a
//! segment, while the form would end its path span there and hold a query that
//! was not sent.
//!
//! # URL stage
//!
//! A WHATWG URL parser (Node's `URL`, run on Node 26) reads `\` as `/` and
//! removes dot segments, `.`, `..` and their `%2e` spellings in either case,
//! before anything decodes an escape, and keeps every escape, `%2F` and `%5C`
//! among them: `decodeURIComponent` decodes them afterwards, `%5C` as a `\`
//! that is not a separator. A `..` therefore takes with it, whole, a
//! segment that every decoding above splits: `/a%2Fa/..\admin/s` is
//! `/admin/s` to Node, while each decoding reads `a%2Fa` as two segments,
//! `/a/admin/s`, or keeps `..\admin` as one. What such a parser leaves of the
//! path is therefore a target of its own ([`url_form`]), to read in turn under
//! every reading after every decoding: a backend that parses, decodes and
//! normalizes again reads `/a%2Fa/../x%2F..%2Fadmin/s` as `/admin/s`. This
//! only adds something for a target holding a raw `\`, or a dot segment beside
//! an escape of `/` or `\` ([`stage_reads`]). Without either, the parser removes
//! the dot segments the readings remove, and decoding an escape that writes no
//! separator commutes with that.
//!
//! No reading drops an authority. A server that parses the target as a URL
//! reference with one (`new URL(target, base)`, Go's `url.Parse`, Python's
//! `urlsplit`) reads `//a/admin/s` as `/admin/s`, and one that decodes before it
//! parses reads `/%2Fa/admin/s` the same way: no reading here says so.

use std::borrow::Cow;

/// How a backend reads the segments of a request path, once its escapes are
/// decoded by a [`Decoding`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// The canonical form, runs of `/` merged before dot segments are
    /// removed: nginx, Go's `path.Clean`, Python's `posixpath.normpath`.
    /// `/a//../admin` is `/admin`.
    AfterSlashMerge,
    /// The canonical form, dot segments removed as RFC 3986 §5.2.4 does,
    /// empty segments included, before runs of `/` are merged: WHATWG URL
    /// parsers. `/a//../admin` is `/a/admin`.
    BeforeSlashMerge,
    /// Escapes decoded, nothing else: a backend that decodes and dispatches.
    /// `/%61dmin/../x` is `/admin/../x`.
    Decoded,
    /// Escapes decoded and runs of `/` merged, dot segments kept.
    /// `//admin/../x` is `/admin/../x`.
    SlashesMerged,
    /// Escapes decoded and dot segments removed as RFC 3986 §5.2.4 does,
    /// runs of `/` kept. `/x/..//admin` is `//admin`.
    DotSegmentsRemoved,
}

impl Reading {
    /// Every reading, the two canonical forms first.
    pub const ALL: [Reading; 5] = [
        Reading::AfterSlashMerge,
        Reading::BeforeSlashMerge,
        Reading::Decoded,
        Reading::SlashesMerged,
        Reading::DotSegmentsRemoved,
    ];

    /// The place of this reading in [`Reading::ALL`].
    pub fn index(self) -> usize {
        self as usize
    }
}

/// Which escapes a backend decodes before it reads the segments of a path.
/// Each decoding decodes every escape the one before it does, and more; four
/// escapes stay encoded under all of them: `%00`, `%25`, `%3F` and `%23`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decoding {
    /// Escapes of unreserved characters: step 1 of the canonical form.
    /// `/%61dmin` is `/admin`, `/%40admin` stays `/%40admin`.
    Unreserved,
    /// Every escape but `%2F`, `%5C` and the opaque ones: Go's `ServeMux`,
    /// segment by segment, or Apache with `AllowEncodedSlashes NoDecode`, by
    /// their documentation. `/%40admin` is `/@admin`, `/%C3%A1rea` is
    /// `/área`, `/a%2Fb` stays `/a%2Fb`.
    Escapes,
    /// Also `%2F` as `/`: Python's `unquote` and Go's `URL.Path` (run), nginx
    /// (by its documentation). `/x%2F..%2Fadmin` is `/x/../admin`.
    EncodedSlash,
    /// Also `%5C` and a raw `\` as `/`: IIS, by its documentation. A WHATWG
    /// URL parser reads a raw `\` as `/` before it decodes anything, which is
    /// [`Stage::UrlPath`]. `/x\..\admin` is `/x/../admin`.
    Backslash,
}

impl Decoding {
    /// Every decoding, each one after those it decodes more than.
    pub const ALL: [Decoding; 4] = [
        Decoding::Unreserved,
        Decoding::Escapes,
        Decoding::EncodedSlash,
        Decoding::Backslash,
    ];

    /// The place of this decoding in [`Decoding::ALL`].
    pub fn index(self) -> usize {
        self as usize
    }

    /// The byte this decoding writes for an escape of `decoded`, or `None`
    /// when it keeps the escape. An escape it keeps is kept by every decoding
    /// before it, and an escape a decoding before it writes it writes too.
    pub fn writes(self, decoded: u8) -> Option<u8> {
        if is_unreserved(decoded) {
            return Some(decoded);
        }
        if is_opaque(decoded) {
            return None;
        }
        match (self, decoded) {
            (Decoding::Unreserved, _) => None,
            (Decoding::Escapes, b'/' | b'\\') | (Decoding::EncodedSlash, b'\\') => None,
            (Decoding::EncodedSlash, b'/') | (Decoding::Backslash, b'/' | b'\\') => Some(b'/'),
            (_, other) => Some(other),
        }
    }

    /// Whether this decoding reads a raw `\` as `/`.
    pub fn reads_backslash(self) -> bool {
        self == Decoding::Backslash
    }
}

/// What a backend does to a request target before it decodes its escapes:
/// nothing, or what a WHATWG URL parser (Node's `URL`, a browser) does, which
/// reads `\` as `/` and removes dot segments, `%2e` included, while it keeps
/// every escape, `%2F` and `%5C` among them. [`url_form`] is what it leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The target as sent.
    AsSent,
    /// The path parsed alone, as `new URL("http://h" + target)` does: `\` is a
    /// separator; a segment `.` or `%2e` is dropped, and `..`, `.%2e`, `%2e.`
    /// or `%2e%2e` drops the segment before it too, whole, escapes and all;
    /// either one leaves an empty last segment when it ends the path, and
    /// empty segments are kept. `/a%2Fa/..\admin` is `/admin`, where every
    /// decoding either splits `a%2Fa` in two or keeps `..\admin` whole.
    UrlPath,
}

impl Stage {
    /// Every stage.
    pub const ALL: [Stage; 2] = [Stage::AsSent, Stage::UrlPath];

    /// The place of this stage in [`Stage::ALL`].
    pub fn index(self) -> usize {
        self as usize
    }
}

const UPPER_HEX: &[u8; 16] = b"0123456789ABCDEF";

/// RFC 3986 §2.3 unreserved characters.
fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

/// The bytes whose escape no [`Decoding`] decodes: `%00`, which a backend
/// refuses or reads as the end of a C string; `%25`, so a target is decoded
/// exactly once and a form never holds a `%` that was not written as one;
/// `%3F` and `%23`, which would end the path span of the form where a backend
/// reads a byte of a segment.
fn is_opaque(byte: u8) -> bool {
    matches!(byte, 0x00 | b'%' | b'?' | b'#')
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The byte the escape at `at` encodes, or `None` when `bytes[at]` is a `%`
/// not followed by two hex digits.
fn escape_at(bytes: &[u8], at: usize) -> Option<u8> {
    debug_assert_eq!(bytes.get(at), Some(&b'%'), "an escape starts on a `%`");
    let high = hex_value(*bytes.get(at + 1)?)?;
    let low = hex_value(*bytes.get(at + 2)?)?;
    Some(high << 4 | low)
}

/// Whether an escape of `decoded` written right after `prefix` must be kept
/// rather than decoded: `decoded` is a hex digit and `prefix` ends with a
/// literal `%` (at `literal_percent`), alone or followed by one hex digit, so
/// the decoded byte would complete an escape that was not in the target.
fn completes_a_literal_escape(prefix: &[u8], literal_percent: Option<usize>, decoded: u8) -> bool {
    decoded.is_ascii_hexdigit()
        && literal_percent.is_some_and(|at| {
            debug_assert_eq!(prefix.get(at), Some(&b'%'), "a literal `%` is recorded");
            prefix.len() == at + 1 || (prefix.len() == at + 2 && prefix[at + 1].is_ascii_hexdigit())
        })
}

/// Whether the bytes from `at` are a dot segment (`.` or `..`) ended by `/`,
/// `?`, `#` or the end of the target. `bytes[at]` is the byte after a `/`.
fn is_dot_segment_at(bytes: &[u8], at: usize) -> bool {
    let ends_segment = |index: usize| matches!(bytes.get(index), None | Some(b'/' | b'?' | b'#'));
    match bytes.get(at) {
        Some(b'.') => {
            ends_segment(at + 1) || (bytes.get(at + 1) == Some(&b'.') && ends_segment(at + 2))
        }
        _ => false,
    }
}

/// The bytes [`is_canonical`] has to look at: every other byte is canonical
/// wherever it stands, and is skipped with one load from this table.
const STOPS: [bool; 256] = {
    let mut stops = [false; 256];
    stops[b'/' as usize] = true;
    stops[b'%' as usize] = true;
    stops[b'?' as usize] = true;
    stops[b'#' as usize] = true;
    stops
};

/// The bytes [`is_stable`] has to look at: those of [`STOPS`], and `\`, which
/// [`Decoding::Backslash`] reads as `/`.
const STABLE_STOPS: [bool; 256] = {
    let mut stops = STOPS;
    stops[b'\\' as usize] = true;
    stops
};

/// Whether `target` is its own canonical form under both canonical readings,
/// and so left unchanged by every [`Reading`] after
/// [`Decoding::Unreserved`]. One forward scan of the path span, no
/// allocation.
///
/// It is exact, not conservative — [`read_at`] borrows under
/// [`Decoding::Unreserved`] exactly when this answers `true` — because a
/// caller skips those readings of a target declared canonical.
/// Dots count only as whole segments, so `/.well-known`, `/..x` and `/a.b`
/// are canonical. `/a%2Fb`, `/%40` and `/a\b` are canonical too, and not
/// stable ([`is_stable`]).
pub fn is_canonical(target: &[u8]) -> bool {
    is_fixed_point::<false>(target)
}

/// Whether every reading after every decoding leaves `target` unchanged: it
/// is its own canonical form, holds no `\`, and holds no escape but those of
/// the opaque bytes (`%00`, `%25`, `%3F`, `%23`, upper-case hex digits) and
/// those a literal `%` right before them keeps. One forward scan of the path
/// span, no allocation.
///
/// It is exact, not conservative — [`read_at`] borrows under a decoding
/// other than [`Decoding::Unreserved`] exactly when this answers `true` —
/// because a caller skips every reading of a target declared stable.
pub fn is_stable(target: &[u8]) -> bool {
    is_fixed_point::<true>(target)
}

/// [`is_canonical`] (`EVERY_DECODING` false) and [`is_stable`] (true): one
/// scan that stops on the bytes of [`STOPS`], and on `\` too for every
/// decoding.
fn is_fixed_point<const EVERY_DECODING: bool>(target: &[u8]) -> bool {
    if target.first() != Some(&b'/') {
        return true;
    }
    let stops = if EVERY_DECODING {
        &STABLE_STOPS
    } else {
        &STOPS
    };
    let mut literal_percent = None;
    let mut at = 0;
    while at < target.len() {
        let byte = target[at];
        if !stops[usize::from(byte)] {
            at += 1;
            continue;
        }
        match byte {
            b'?' | b'#' => return true,
            b'/' if target.get(at + 1) == Some(&b'/') || is_dot_segment_at(target, at + 1) => {
                return false;
            }
            b'\\' if EVERY_DECODING => return false,
            b'%' => match escape_at(target, at) {
                Some(decoded) => {
                    // Nothing changed before `at`, so the target up to `at` is
                    // also the form's prefix. An escape every decoding keeps
                    // is the escape of an opaque byte; `Unreserved` keeps
                    // every escape of a byte that is not unreserved.
                    let kept =
                        (if EVERY_DECODING {
                            is_opaque(decoded)
                        } else {
                            !is_unreserved(decoded)
                        }) || completes_a_literal_escape(&target[..at], literal_percent, decoded);
                    if !kept || target[at + 1..at + 3].iter().any(u8::is_ascii_lowercase) {
                        return false;
                    }
                    at += 3;
                    continue;
                }
                None => literal_percent = Some(at),
            },
            _ => {}
        }
        at += 1;
    }
    true
}

/// Per decoding, whether it may read `target` differently from the decoding
/// before it: [`Decoding::Unreserved`] when the target is not canonical, each
/// other one when the target holds an escape, or a `\`, that it decodes and
/// the one before it keeps. A decoding marked `false` reads the target
/// exactly as the one before it does, under every reading. In the order of
/// [`Decoding::ALL`].
pub fn decodings_that_read(target: &[u8]) -> [bool; Decoding::ALL.len()] {
    let mut read = [false; Decoding::ALL.len()];
    if target.first() != Some(&b'/') {
        return read;
    }
    read[Decoding::Unreserved.index()] = !is_canonical(target);
    let span = &target[..memchr::memchr2(b'?', b'#', target).unwrap_or(target.len())];
    // A `%` is never a hex digit, so every `%` of the span is where the
    // decoder looks for an escape, as it walks the span left to right. An
    // escape `Unreserved` decodes is already counted by `is_canonical`: the
    // decodings after it read it alike.
    for at in memchr::memchr2_iter(b'%', b'\\', span) {
        let first = if span[at] == b'\\' {
            Some(Decoding::Backslash)
        } else {
            escape_at(span, at).and_then(|decoded| {
                Decoding::ALL
                    .into_iter()
                    .find(|decoding| decoding.writes(decoded).is_some())
            })
        };
        if let Some(first) = first.filter(|&first| first != Decoding::Unreserved) {
            read[first.index()] = true;
        }
    }
    debug_assert!(
        read[Decoding::Unreserved.index()] || is_canonical(target),
        "a target that is not canonical is read by the canonical form",
    );
    read
}

/// The escapes of a path span as `decoding` reads them: each escape it
/// decodes is written as the byte it writes, the hex digits of every escape
/// it keeps are upper-cased, and with [`Decoding::Backslash`] a raw `\` is a
/// `/`. Under [`Decoding::Unreserved`] this is step 1 of the canonical form,
/// which never writes nor removes a `/`: `%2F` is reserved, so it is kept.
fn decode(span: &[u8], decoding: Decoding) -> Vec<u8> {
    let mut out = Vec::with_capacity(span.len());
    let mut literal_percent = None;
    let mut at = 0;
    while at < span.len() {
        let byte = span[at];
        if byte == b'%' {
            if let Some(decoded) = escape_at(span, at) {
                match decoding.writes(decoded) {
                    Some(written)
                        if !completes_a_literal_escape(&out, literal_percent, decoded) =>
                    {
                        out.push(written);
                    }
                    _ => out.extend_from_slice(&[
                        b'%',
                        UPPER_HEX[usize::from(decoded >> 4)],
                        UPPER_HEX[usize::from(decoded & 0xF)],
                    ]),
                }
                at += 3;
                continue;
            }
            literal_percent = Some(out.len());
        }
        out.push(if byte == b'\\' && decoding.reads_backslash() {
            b'/'
        } else {
            byte
        });
        at += 1;
    }
    debug_assert!(out.len() <= span.len(), "decoding never grows a path");
    debug_assert_eq!(out.first(), span.first(), "the leading `/` is kept");
    debug_assert!(
        decoding != Decoding::Unreserved
            || out.iter().filter(|&&b| b == b'/').count()
                == span.iter().filter(|&&b| b == b'/').count(),
        "the canonical form neither writes nor removes a `/`",
    );
    out
}

/// Merge every run of `/` into one, in place.
fn merge_slashes(path: &mut Vec<u8>) {
    path.dedup_by(|current, previous| *current == b'/' && *previous == b'/');
    debug_assert!(
        !path.windows(2).any(|pair| pair == b"//"),
        "no run of `/` survives a merge",
    );
}

/// RFC 3986 §5.2.4 `remove_dot_segments`, on an absolute path: every step
/// below leaves the remaining input starting with `/`, so rules A and D of
/// the RFC never apply.
fn remove_dot_segments(path: &[u8]) -> Vec<u8> {
    debug_assert_eq!(
        path.first(),
        Some(&b'/'),
        "only an absolute path is resolved"
    );
    let pop_last_segment = |out: &mut Vec<u8>| {
        let cut = out.iter().rposition(|&byte| byte == b'/').unwrap_or(0);
        out.truncate(cut);
    };
    let mut out = Vec::with_capacity(path.len());
    let mut at = 0;
    while at < path.len() {
        let input = &path[at..];
        debug_assert_eq!(
            input.first(),
            Some(&b'/'),
            "the input always starts with `/`"
        );
        if input.starts_with(b"/./") {
            at += 2;
        } else if input == b"/." {
            out.push(b'/');
            break;
        } else if input.starts_with(b"/../") {
            at += 3;
            pop_last_segment(&mut out);
        } else if input == b"/.." {
            pop_last_segment(&mut out);
            out.push(b'/');
            break;
        } else {
            let end = input[1..]
                .iter()
                .position(|&byte| byte == b'/')
                .map_or(input.len(), |slash| slash + 1);
            out.extend_from_slice(&input[..end]);
            at += end;
        }
    }
    debug_assert_eq!(out.first(), Some(&b'/'), "a resolved path stays absolute");
    debug_assert!(
        out.len() <= path.len(),
        "removing dot segments never grows a path"
    );
    out
}

/// What `reading` does to a path span once its escapes are decoded:
/// merge runs of `/` and remove dot segments, in its order, or one of the two,
/// or nothing.
fn resolve(mut decoded: Vec<u8>, reading: Reading) -> Vec<u8> {
    match reading {
        Reading::AfterSlashMerge => {
            merge_slashes(&mut decoded);
            remove_dot_segments(&decoded)
        }
        Reading::BeforeSlashMerge => {
            let mut resolved = remove_dot_segments(&decoded);
            merge_slashes(&mut resolved);
            resolved
        }
        Reading::Decoded => decoded,
        Reading::SlashesMerged => {
            merge_slashes(&mut decoded);
            decoded
        }
        Reading::DotSegmentsRemoved => remove_dot_segments(&decoded),
    }
}

/// `target` as `reading` reads it after `decoding`, borrowed when no reading
/// after that decoding can change it: when it is canonical under
/// [`Decoding::Unreserved`], when it is stable ([`is_stable`]) under the
/// others. A reading may leave a target it does not borrow as it is (`/a%2Fb`
/// under [`Decoding::Escapes`]), and still owns it.
pub fn read_at(target: &[u8], decoding: Decoding, reading: Reading) -> Cow<'_, [u8]> {
    let unchanged = match decoding {
        Decoding::Unreserved => is_canonical(target),
        _ => is_stable(target),
    };
    if unchanged {
        return Cow::Borrowed(target);
    }
    let span_end = memchr::memchr2(b'?', b'#', target).unwrap_or(target.len());
    let (span, rest) = target.split_at(span_end);
    let mut form = resolve(decode(span, decoding), reading);
    form.extend_from_slice(rest);
    // The scans are exact: a target `is_canonical` refused changes under the
    // canonical form, and one `is_stable` refused changes under the
    // canonical readings after the widest decoding.
    debug_assert!(
        form != target
            || !matches!(
                reading,
                Reading::AfterSlashMerge | Reading::BeforeSlashMerge
            )
            || !matches!(decoding, Decoding::Unreserved | Decoding::Backslash),
        "a target that is not a fixed point must change under a canonical reading",
    );
    debug_assert!(form.len() <= target.len(), "a reading never grows a target");
    Cow::Owned(form)
}

/// `target` as every [`Reading`] reads it after `decoding`, computed once,
/// when they all read it alike: borrowed when [`read_at`] borrows, and
/// decoded once when the decoded path span holds no run of `/` and no dot
/// segment, which merging slashes and removing dot segments then leave as
/// they are. A run of `/` or a dot segment of the span itself is still there
/// once decoded, so such a target is answered before anything is decoded.
/// `None` otherwise: the readings may differ, and are computed one by one.
pub fn read_alike(target: &[u8], decoding: Decoding) -> Option<Cow<'_, [u8]>> {
    let unchanged = match decoding {
        Decoding::Unreserved => is_canonical(target),
        _ => is_stable(target),
    };
    if unchanged {
        return Some(Cow::Borrowed(target));
    }
    let span_end = memchr::memchr2(b'?', b'#', target).unwrap_or(target.len());
    let (span, rest) = target.split_at(span_end);
    let resolves = |path: &[u8]| {
        memchr::memchr_iter(b'/', path)
            .any(|at| path.get(at + 1) == Some(&b'/') || is_dot_segment_at(path, at + 1))
    };
    if resolves(span) {
        return None;
    }
    // A `/` the decoding writes for `%2F`, `%5C` or `\`, or a `.` for `%2E`,
    // may still make one.
    let mut form = decode(span, decoding);
    if resolves(&form) {
        return None;
    }
    form.extend_from_slice(rest);
    Some(Cow::Owned(form))
}

/// How many dots a path segment spells, each a `.` or a `%2e` in either case,
/// when it spells nothing else: 1 or 2 for a dot segment as a WHATWG URL
/// parser reads one, 0 for any other segment.
fn url_dots(segment: &[u8]) -> usize {
    let mut dots = 0;
    let mut rest = segment;
    while let Some(after) = match rest {
        [] => None,
        [b'.', after @ ..] => Some(after),
        [b'%', b'2', b'e' | b'E', after @ ..] => Some(after),
        _ => return 0,
    } {
        rest = after;
        dots += 1;
    }
    if dots <= 2 {
        dots
    } else {
        0
    }
}

/// Whether `stage` may read `target` otherwise than the readings at
/// [`Stage::AsSent`] do: a caller can leave out a stage that does not.
/// [`Stage::UrlPath`]: the path span holds a raw `\`, which the parser reads
/// as `/` before anything decodes an escape, or a dot segment and an escape
/// of `/` or `\`, where the parser removes a segment whole that a decoding
/// first splits at the separator it decodes. Without either, a WHATWG URL
/// parser removes the dot segments the readings at [`Stage::AsSent`] remove,
/// and decoding an escape that writes no separator commutes with removing
/// them.
pub fn stage_reads(target: &[u8], stage: Stage) -> bool {
    if target.first() != Some(&b'/') {
        return stage == Stage::AsSent;
    }
    let span = &target[..memchr::memchr2(b'?', b'#', target).unwrap_or(target.len())];
    match stage {
        Stage::AsSent => true,
        Stage::UrlPath => {
            memchr::memchr(b'\\', span).is_some()
                || (memchr::memchr_iter(b'%', span)
                    .any(|at| matches!(escape_at(span, at), Some(b'/' | b'\\')))
                    && span
                        .split(|&byte| byte == b'/')
                        .any(|segment| url_dots(segment) > 0))
        }
    }
}

/// The path span of `target` as a WHATWG URL parser reads it, its query and
/// fragment carried unchanged: each separator, `/` or `\`, written as `/`,
/// dot segments removed as [`Stage::UrlPath`] says, empty segments and every
/// escape kept. `target` starts with `/`.
pub fn url_form(target: &[u8]) -> Vec<u8> {
    debug_assert_eq!(target.first(), Some(&b'/'), "an origin-form target");
    let is_separator = |byte: &u8| matches!(byte, b'/' | b'\\');
    let span_end = memchr::memchr2(b'?', b'#', target).unwrap_or(target.len());
    let (span, rest) = target.split_at(span_end);
    let mut form = Vec::with_capacity(target.len());
    form.push(b'/');
    // The serialization of a list of segments: `/` and each one, `/` before
    // every one but the first.
    let mut segments = 0;
    let push = |form: &mut Vec<u8>, segments: &mut usize, segment: &[u8]| {
        if *segments > 0 {
            form.push(b'/');
        }
        form.extend_from_slice(segment);
        *segments += 1;
    };
    let mut parts = span[1..].split(is_separator).peekable();
    while let Some(segment) = parts.next() {
        let dots = url_dots(segment);
        if dots == 0 {
            push(&mut form, &mut segments, segment);
            continue;
        }
        if dots == 2 && segments > 0 {
            // A segment holds no `/`, so the last one starts after the last
            // `/` of the form, or after the leading one.
            let cut = if segments == 1 {
                1
            } else {
                form.iter().rposition(|&byte| byte == b'/').unwrap_or(1)
            };
            form.truncate(cut);
            segments -= 1;
        }
        if parts.peek().is_none() {
            push(&mut form, &mut segments, b"");
        }
    }
    debug_assert!(
        !form.contains(&b'\\') || rest.contains(&b'\\'),
        "a URL path writes every separator as `/`",
    );
    form.extend_from_slice(rest);
    form
}

/// A pattern that paths are compared with, as [`Stage::UrlPath`] leaves it. A
/// whole path, and a prefix (`prefix`) holding a `?` or `#`, is read as a
/// target; any other prefix up to its last separator, its partial last segment
/// kept as written.
pub fn url_pattern(pattern: &[u8], prefix: bool) -> Cow<'_, [u8]> {
    if pattern.first() != Some(&b'/') {
        return Cow::Borrowed(pattern);
    }
    let form = if prefix && memchr::memchr2(b'?', b'#', pattern).is_none() {
        let cut = pattern
            .iter()
            .rposition(|byte| matches!(byte, b'/' | b'\\'))
            .map_or(1, |separator| separator + 1);
        let (head, tail) = pattern.split_at(cut);
        let mut form = url_form(head);
        form.extend_from_slice(tail);
        form
    } else {
        url_form(pattern)
    };
    if form == pattern {
        Cow::Borrowed(pattern)
    } else {
        Cow::Owned(form)
    }
}

/// A pattern that paths start with, as `reading` reads it after `decoding`:
/// decoded first,
/// then its complete segments, up to and including the last `/` of the
/// decoded pattern, get the whole reading, and its last segment, which a byte
/// prefix may cut short, is kept as decoded. A pattern with a `?` or `#` has
/// a complete path span and is read as a target.
pub fn read_prefix(pattern: &[u8], decoding: Decoding, reading: Reading) -> Cow<'_, [u8]> {
    if pattern.first() != Some(&b'/') || memchr::memchr2(b'?', b'#', pattern).is_some() {
        return read_at(pattern, decoding, reading);
    }
    let decoded = decode(pattern, decoding);
    // `decoded` keeps the leading `/`, every other `/` of the pattern, and
    // the `/` a decoding writes for a separator.
    let cut = decoded
        .iter()
        .rposition(|&byte| byte == b'/')
        .map_or(0, |slash| slash + 1);
    let (head, tail) = decoded.split_at(cut);
    let mut form = resolve(head.to_owned(), reading);
    debug_assert_eq!(
        form.last(),
        Some(&b'/'),
        "complete segments read as complete segments"
    );
    form.extend_from_slice(tail);
    if form == pattern {
        Cow::Borrowed(pattern)
    } else {
        Cow::Owned(form)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Reading = Reading::AfterSlashMerge;
    const B: Reading = Reading::BeforeSlashMerge;

    /// `(target, form under AfterSlashMerge, form under BeforeSlashMerge)`; a
    /// `None` form means the target is its own canonical form.
    type Row = (&'static [u8], Option<&'static [u8]>, Option<&'static [u8]>);

    const TABLE: &[Row] = &[
        // The request lines of the 2026-12-06 report.
        (
            b"/%61dmin/secret.txt",
            Some(b"/admin/secret.txt"),
            Some(b"/admin/secret.txt"),
        ),
        (
            b"//admin/secret.txt",
            Some(b"/admin/secret.txt"),
            Some(b"/admin/secret.txt"),
        ),
        (
            b"/./admin/secret.txt",
            Some(b"/admin/secret.txt"),
            Some(b"/admin/secret.txt"),
        ),
        (
            b"/x/../admin/secret.txt",
            Some(b"/admin/secret.txt"),
            Some(b"/admin/secret.txt"),
        ),
        (
            b"/%2e/admin/secret.txt",
            Some(b"/admin/secret.txt"),
            Some(b"/admin/secret.txt"),
        ),
        (
            b"/%69nternal/data.txt",
            Some(b"/internal/data.txt"),
            Some(b"/internal/data.txt"),
        ),
        // Decoded once: the double-encoded spelling is canonical.
        (b"/%2561dmin/secret.txt", None, None),
        // Escapes: hex case, reserved and opaque bytes.
        (b"/%2E%2e/admin", Some(b"/admin"), Some(b"/admin")),
        (b"/a/%2E%2e/admin", Some(b"/admin"), Some(b"/admin")),
        (b"/%41%7e", Some(b"/A~"), Some(b"/A~")),
        (b"/a%2fb", Some(b"/a%2Fb"), Some(b"/a%2Fb")),
        (b"/a%2Fb", None, None),
        (b"/a%2F..%2Fadmin", None, None),
        (b"/a%5cb", Some(b"/a%5Cb"), Some(b"/a%5Cb")),
        (b"/a%5Cb", None, None),
        (b"/a\\..\\b", None, None),
        (b"/a%00b", None, None),
        (b"/%C3%A9", None, None),
        (b"/%c3%a9", Some(b"/%C3%A9"), Some(b"/%C3%A9")),
        ("/é/../a".as_bytes(), Some(b"/a"), Some(b"/a")),
        ("/é".as_bytes(), None, None),
        (b"/admin;jsessionid=1/secret", None, None),
        (b"/..;/admin", None, None),
        (b"/a;x=1/../b", Some(b"/b"), Some(b"/b")),
        // Malformed escapes stay literal, and nothing completes them.
        (b"/%zz", None, None),
        (b"/%4", None, None),
        (b"/%", None, None),
        (b"/%%341", None, None),
        (b"/%%34%31", Some(b"/%%341"), Some(b"/%%341")),
        (b"/%4%31", None, None),
        (b"/%%61", None, None),
        (b"/%%6", None, None),
        (b"/%%%67", Some(b"/%%g"), Some(b"/%%g")),
        // Slashes and dot segments.
        (b"/a///b", Some(b"/a/b"), Some(b"/a/b")),
        (b"//", Some(b"/"), Some(b"/")),
        (b"/..", Some(b"/"), Some(b"/")),
        (b"/../..//a", Some(b"/a"), Some(b"/a")),
        (b"/a/.", Some(b"/a/"), Some(b"/a/")),
        (b"/a/b/..", Some(b"/a/"), Some(b"/a/")),
        (b"/.well-known/x", None, None),
        (b"/..x/a.b/...", None, None),
        // The two orders disagree on an empty segment before `..`.
        (
            b"/public//../secret",
            Some(b"/secret"),
            Some(b"/public/secret"),
        ),
        (b"/a//../admin", Some(b"/admin"), Some(b"/a/admin")),
        (b"/x//../admin/s", Some(b"/admin/s"), Some(b"/x/admin/s")),
        // Query and fragment are carried unchanged.
        (b"/a?/../x", None, None),
        (b"/a#/../x", None, None),
        (b"/a/..?x/../y", Some(b"/?x/../y"), Some(b"/?x/../y")),
        (b"/%61?%61", Some(b"/a?%61"), Some(b"/a?%61")),
        (b"/a/.#", Some(b"/a/#"), Some(b"/a/#")),
        // Not an origin-form path: canonical, never touched.
        (b"*", None, None),
        (b"?/admin", None, None),
        (b"", None, None),
        (b"a/../b", None, None),
    ];

    /// A caller keeps an entry for each of them, at its place.
    #[test]
    fn each_reading_has_a_place_of_its_own() {
        assert_eq!(Reading::ALL.map(Reading::index), [0, 1, 2, 3, 4]);
        assert_eq!(Decoding::ALL.map(Decoding::index), [0, 1, 2, 3]);
        assert_eq!(Stage::ALL.map(Stage::index), [0, 1]);
    }

    #[test]
    fn table_of_canonical_forms() {
        for &(target, after, before) in TABLE {
            for (reading, expected) in [(A, after), (B, before)] {
                let form = read_at(target, Decoding::Unreserved, reading);
                match expected {
                    None => assert!(
                        matches!(form, Cow::Borrowed(borrowed) if std::ptr::eq(borrowed, target)),
                        "{:?} must borrow under {reading:?}, got {:?}",
                        String::from_utf8_lossy(target),
                        String::from_utf8_lossy(&form),
                    ),
                    Some(expected) => {
                        assert!(
                            matches!(form, Cow::Owned(_)),
                            "{:?} is not canonical under {reading:?}",
                            String::from_utf8_lossy(target),
                        );
                        assert_eq!(
                            String::from_utf8_lossy(&form),
                            String::from_utf8_lossy(expected),
                            "canonical form of {:?} under {reading:?}",
                            String::from_utf8_lossy(target),
                        );
                    }
                }
            }
            assert_eq!(
                is_canonical(target),
                after.is_none() && before.is_none(),
                "is_canonical({:?})",
                String::from_utf8_lossy(target),
            );
        }
    }

    /// `(target, form under both canonical readings after
    /// [`Decoding::Escapes`], after [`Decoding::EncodedSlash`], after
    /// [`Decoding::Backslash`])`.
    type DecodingRow = (&'static str, &'static str, &'static str, &'static str);

    const DECODING_TABLE: &[DecodingRow] = &[
        // Encoded and backslash separators.
        (
            "/%2Fadmin/secret.txt",
            "/%2Fadmin/secret.txt",
            "/admin/secret.txt",
            "/admin/secret.txt",
        ),
        (
            "/x%2F..%2Fadmin/secret.txt",
            "/x%2F..%2Fadmin/secret.txt",
            "/admin/secret.txt",
            "/admin/secret.txt",
        ),
        (
            "/x%2f..%2fadmin/secret.txt",
            "/x%2F..%2Fadmin/secret.txt",
            "/admin/secret.txt",
            "/admin/secret.txt",
        ),
        (
            "/%5Cadmin/secret.txt",
            "/%5Cadmin/secret.txt",
            "/%5Cadmin/secret.txt",
            "/admin/secret.txt",
        ),
        (
            "/x%5c..%5cadmin/secret.txt",
            "/x%5C..%5Cadmin/secret.txt",
            "/x%5C..%5Cadmin/secret.txt",
            "/admin/secret.txt",
        ),
        (
            "/x\\..\\admin/secret.txt",
            "/x\\..\\admin/secret.txt",
            "/x\\..\\admin/secret.txt",
            "/admin/secret.txt",
        ),
        (
            "/\\admin/secret.txt",
            "/\\admin/secret.txt",
            "/\\admin/secret.txt",
            "/admin/secret.txt",
        ),
        ("/a%2F%2E%2E%2Fb", "/a%2F..%2Fb", "/b", "/b"),
        (
            "/files/a%2Fb.txt",
            "/files/a%2Fb.txt",
            "/files/a/b.txt",
            "/files/a/b.txt",
        ),
        ("/%%2F", "/%%2F", "/%/", "/%/"),
        // Reserved and non-ASCII bytes, hex digits in either case.
        ("/%40admin/x", "/@admin/x", "/@admin/x", "/@admin/x"),
        (
            "/%C3%A1rea/x",
            "/\u{e1}rea/x",
            "/\u{e1}rea/x",
            "/\u{e1}rea/x",
        ),
        (
            "/%c3%A1rea/x",
            "/\u{e1}rea/x",
            "/\u{e1}rea/x",
            "/\u{e1}rea/x",
        ),
        ("/a%3Bx/../b", "/b", "/b", "/b"),
        ("/a%20b", "/a b", "/a b", "/a b"),
        // Opaque to every decoding: stable once their hex is upper-case.
        (
            "/%252Fadmin/secret.txt",
            "/%252Fadmin/secret.txt",
            "/%252Fadmin/secret.txt",
            "/%252Fadmin/secret.txt",
        ),
        ("/%255C", "/%255C", "/%255C", "/%255C"),
        ("/a%00b", "/a%00b", "/a%00b", "/a%00b"),
        ("/a%3Fb/../c", "/c", "/c", "/c"),
        ("/a%3Fb", "/a%3Fb", "/a%3Fb", "/a%3Fb"),
        ("/a%3fb", "/a%3Fb", "/a%3Fb", "/a%3Fb"),
        ("/a%23b", "/a%23b", "/a%23b", "/a%23b"),
        (
            "/admin;x/secret.txt",
            "/admin;x/secret.txt",
            "/admin;x/secret.txt",
            "/admin;x/secret.txt",
        ),
        (
            "/\u{e1}rea/x",
            "/\u{e1}rea/x",
            "/\u{e1}rea/x",
            "/\u{e1}rea/x",
        ),
        // A decoded byte never completes an escape with a literal `%`.
        ("/%%34%31", "/%%341", "/%%341", "/%%341"),
        ("/%%32%46", "/%%32F", "/%%32F", "/%%32F"),
    ];

    /// The decodings past the canonical form, under both canonical readings,
    /// and the targets they all leave as sent ([`is_stable`]).
    #[test]
    fn table_of_decodings() {
        for &(target, escapes, encoded_slash, backslash) in DECODING_TABLE {
            for (decoding, expected) in [
                (Decoding::Escapes, escapes),
                (Decoding::EncodedSlash, encoded_slash),
                (Decoding::Backslash, backslash),
            ] {
                for reading in [A, B] {
                    assert_eq!(
                        String::from_utf8_lossy(&read_at(target.as_bytes(), decoding, reading)),
                        expected,
                        "{target:?} under {reading:?} after {decoding:?}",
                    );
                }
            }
            let stable = [escapes, encoded_slash, backslash]
                .iter()
                .all(|&form| form == target)
                && is_canonical(target.as_bytes());
            assert_eq!(
                is_stable(target.as_bytes()),
                stable,
                "is_stable({target:?})"
            );
        }
        for (target, canonical, stable) in [
            ("/a%2Fb", true, false),
            ("/a%5Cb", true, false),
            ("/a\\b", true, false),
            ("/%40", true, false),
            ("/%C3%A9", true, false),
            ("/%25", true, true),
            ("/%2561dmin", true, true),
            ("/a%2fb", false, false),
            ("/%61", false, false),
            ("/a?%2F\\", true, true),
            ("?\\", true, true),
        ] {
            assert_eq!(is_canonical(target.as_bytes()), canonical, "{target:?}");
            assert_eq!(is_stable(target.as_bytes()), stable, "{target:?}");
        }
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    /// `(target, decoded, decoded and slashes merged, decoded and dot segments
    /// removed)`: a server may do only half of what the canonical form does.
    #[test]
    fn a_partial_reading_does_one_half_of_the_canonical_form() {
        for (target, decoded, merged, resolved) in [
            ("/%61dmin/../x", "/admin/../x", "/admin/../x", "/x"),
            ("//admin/../x", "//admin/../x", "/admin/../x", "//x"),
            ("/x/..//admin", "/x/..//admin", "/x/../admin", "//admin"),
            ("/%61//../b//./c", "/a//../b//./c", "/a/../b/./c", "/a/b//c"),
            ("/%61?/../%61", "/a?/../%61", "/a?/../%61", "/a?/../%61"),
            // `%g1` is no escape, so nothing keeps the `1` encoded.
            ("/%g%31", "/%g1", "/%g1", "/%g1"),
        ] {
            for (reading, expected) in [
                (Reading::Decoded, decoded),
                (Reading::SlashesMerged, merged),
                (Reading::DotSegmentsRemoved, resolved),
            ] {
                let form = read_at(target.as_bytes(), Decoding::Unreserved, reading);
                assert_eq!(text(&form), expected, "{target:?} under {reading:?}");
            }
        }
    }

    /// `(target, path that `new URL("http://h" + target)` reads)`, run on Node
    /// 22 for the rows without a query.
    #[test]
    fn table_of_url_forms() {
        for (target, form) in [
            ("/", "/"),
            ("/a/b", "/a/b"),
            ("/a//b/", "/a//b/"),
            ("/a\\b", "/a/b"),
            ("/\\admin/s", "//admin/s"),
            ("/x\\..\\admin/s", "/admin/s"),
            // Dot segments, in every spelling, take the segment before them
            // whole.
            ("/a/./b", "/a/b"),
            ("/a/%2e/b", "/a/b"),
            ("/a/../b", "/b"),
            ("/a/%2E%2e/b", "/b"),
            ("/a/.%2e/b", "/b"),
            ("/a/%2e./b", "/b"),
            ("/a%2Fa/..\\admin/s", "/admin/s"),
            ("/a%2Fa/../x%2F..%2Fadmin/s", "/x%2F..%2Fadmin/s"),
            // An empty segment is a segment.
            ("/a//../b", "/a/b"),
            ("//../b", "/b"),
            ("/a/b/c/../../d", "/a/d"),
            // One that ends the path leaves an empty last segment.
            ("/a/.", "/a/"),
            ("/a/b/..", "/a/"),
            ("/a/..", "/"),
            ("/..", "/"),
            ("/../..", "/"),
            ("/../../a", "/a"),
            // No other segment is one of them, and no escape is decoded.
            ("/.../..a/.%2ea", "/.../..a/.%2ea"),
            ("/%61/%2F/%5c", "/%61/%2F/%5c"),
            // What follows the path is carried.
            ("/a/../b?x=\\/../y", "/b?x=\\/../y"),
            ("/a\\b#\\..", "/a/b#\\.."),
        ] {
            assert_eq!(text(&url_form(target.as_bytes())), form, "{target:?}");
        }
    }

    /// The check of the README of kawa, "Reading a request target": a policy
    /// that skips [`url_form`] lets this target through.
    #[test]
    fn a_target_may_reach_a_prefix_through_its_url_form_alone() {
        let is_admin = |path: &[u8]| {
            Decoding::ALL.iter().any(|&decoding| {
                Reading::ALL
                    .iter()
                    .any(|&reading| read_at(path, decoding, reading).starts_with(b"/admin"))
            })
        };
        let target = b"/a%2Fa/..\\admin";
        assert!(!is_admin(target), "no reading of the target itself");
        assert!(is_admin(&url_form(target)));
    }

    /// The last segment of a prefix may be cut short, so it is only decoded.
    #[test]
    fn the_last_segment_of_a_prefix_is_kept() {
        for (pattern, decoding, prefix, path) in [
            ("/.", Decoding::Unreserved, "/.", "/"),
            ("/a/..", Decoding::Unreserved, "/a/..", "/"),
            ("/a/./", Decoding::Unreserved, "/a/", "/a/"),
            ("/a//b", Decoding::Unreserved, "/a/b", "/a/b"),
            ("/.%67it", Decoding::Unreserved, "/.git", "/.git"),
            ("/a%2F..%2F", Decoding::Escapes, "/a%2F..%2F", "/a%2F..%2F"),
            ("/a%2F..%2F", Decoding::EncodedSlash, "/", "/"),
            ("/a%2F..", Decoding::EncodedSlash, "/a/..", "/"),
            ("/a\\..\\b", Decoding::Backslash, "/b", "/b"),
            // It ends before a query, so it is whole.
            ("/a/..?x", Decoding::Unreserved, "/?x", "/?x"),
            ("a/../b", Decoding::Unreserved, "a/../b", "a/../b"),
        ] {
            for reading in [A, B] {
                let read = read_prefix(pattern.as_bytes(), decoding, reading);
                assert_eq!(text(&read), prefix, "{pattern:?} after {decoding:?}");
                let read = read_at(pattern.as_bytes(), decoding, reading);
                assert_eq!(text(&read), path, "{pattern:?} after {decoding:?}");
            }
        }
        for (pattern, prefix, path) in [
            ("/a/..", "/a/..", "/"),
            ("/a/../b", "/b", "/b"),
            ("/a\\..", "/a/..", "/"),
            ("/a\\b/%2e", "/a/b/%2e", "/a/b/"),
            ("/a/..?x", "/?x", "/?x"),
            ("a/../b", "a/../b", "a/../b"),
        ] {
            let pattern = pattern.as_bytes();
            assert_eq!(text(&url_pattern(pattern, true)), prefix);
            assert_eq!(text(&url_pattern(pattern, false)), path);
        }
    }

    /// Over every target of a few units, what a caller skips is what it would
    /// have repeated: the scans tell exactly which targets no reading changes,
    /// which decodings read a target like the one before, and which targets a
    /// URL parser reads like any server. Each canonical form is its own.
    #[test]
    fn what_a_scan_lets_a_caller_skip_changes_nothing() {
        let mut targets = vec!["/".to_owned(), "/a/".to_owned()];
        let mut from = 0;
        for _ in 0..3 {
            let to = targets.len();
            for at in from..to {
                for unit in [
                    "/", ".", "..", "a", "%", "4", "1", "%2e", "%2F", "%2f", "%5C", "\\", "%40",
                    "%34", "%25", "%c3", "%00", "?", "#", ";",
                ] {
                    targets.push(format!("{}{unit}", targets[at]));
                }
            }
            from = to;
        }
        // A parser removes whole a segment that a decoding splits.
        targets.extend(["/a%2Fa/..", "/a%5Ca/..", "/a%5ca/%2e./b"].map(str::to_owned));
        // Targets that do not start with `/`: no reading applies.
        targets.extend(["", "*", "?/../a", "#//", "a//b", "%2F"].map(str::to_owned));
        let mut skipped = [0; 4];
        for target in &targets {
            let bytes = target.as_bytes();
            let readings = |target: &[u8], decoding| {
                Reading::ALL.map(|reading| read_at(target, decoding, reading).into_owned())
            };
            let unread = || Reading::ALL.map(|_| bytes.to_owned());
            let forms = Decoding::ALL.map(|decoding| readings(bytes, decoding));
            let stable = forms.iter().all(|forms| *forms == unread());
            assert_eq!(is_stable(bytes), stable, "{target:?}");
            assert_eq!(is_canonical(bytes), forms[0] == unread(), "{target:?}");
            let read = decodings_that_read(bytes);
            assert_eq!(read[0], !is_canonical(bytes), "{target:?}");
            let mut before = unread();
            for (decoding, forms) in Decoding::ALL.into_iter().zip(forms) {
                if !read[decoding.index()] {
                    assert_eq!(forms, before, "{target:?} after {decoding:?}");
                    skipped[0] += 1;
                }
                for reading in [A, B] {
                    let form = &forms[reading.index()];
                    let again = readings(form, decoding);
                    assert!(again.iter().all(|again| again == form), "{target:?}");
                }
                if let Some(alike) = read_alike(bytes, decoding) {
                    assert!(forms.iter().all(|form| *form == *alike), "{target:?}");
                    skipped[1] += 1;
                } else {
                    assert!(forms.iter().any(|form| *form != forms[0]), "{target:?}");
                }
                before = forms;
            }
            assert!(stage_reads(bytes, Stage::AsSent), "{target:?}");
            if bytes.first() != Some(&b'/') {
                assert!(stable && !stage_reads(bytes, Stage::UrlPath), "{target:?}");
                continue;
            }
            let url = url_form(bytes);
            assert_eq!(text(&url_form(&url)), text(&url), "{target:?}");
            if !stage_reads(bytes, Stage::UrlPath) {
                for decoding in Decoding::ALL {
                    // Each reading of what the parser leaves is one that the
                    // same decoding of the target as sent gave already.
                    let sent = readings(bytes, decoding);
                    for (form, reading) in readings(&url, decoding).iter().zip(Reading::ALL) {
                        assert!(
                            sent.contains(form),
                            "{target:?} under {reading:?} after {decoding:?}"
                        );
                    }
                }
                skipped[2] += 1;
            }
            skipped[3] += usize::from(stable);
        }
        assert!(skipped.iter().all(|&count| count > 100), "{skipped:?}");
    }

    /// `read_alike` and `stage_reads` spare their caller the lookups that would
    /// say nothing new. To spare fewer of them is right too, only slower: here
    /// are some that they must spare.
    #[test]
    fn a_target_is_not_looked_up_for_nothing() {
        // Canonical, so borrowed, though a wider decoding reads it otherwise.
        let target = b"/a%40b";
        let alike = read_alike(target, Decoding::Unreserved);
        assert!(matches!(alike, Some(Cow::Borrowed(_))));
        let alike = read_alike(target, Decoding::Escapes).expect("one form");
        assert_eq!(text(&alike), "/a@b");
        // It takes a dot segment, and an escape of a separator.
        for target in ["/a%2Fb", "/a/../b", "/a/%2e%2e/b%40"] {
            assert!(!stage_reads(target.as_bytes(), Stage::UrlPath), "{target}");
        }
        assert!(stage_reads(b"/a%2Fb/..", Stage::UrlPath));
    }

    /// Only a path is read in several ways: neither a target that does not start
    /// with `/`, nor what follows a `?` or a `#`, is worth a second look.
    #[test]
    fn nothing_but_the_path_is_looked_up_again() {
        for target in [
            "a%2Fb/..\\%40",
            "%40/%2F/..",
            "/a?%40%2F\\/..",
            "/a#%40%2F\\/..",
        ] {
            let bytes = target.as_bytes();
            let read = decodings_that_read(bytes);
            assert_eq!(read, [false; Decoding::ALL.len()], "{target}");
            assert!(!stage_reads(bytes, Stage::UrlPath), "{target}");
        }
    }

    /// A `#` ends the path of a prefix as a `?` does, so its last segment is
    /// whole. A pattern that reads as it is written is borrowed.
    #[test]
    fn a_prefix_is_whole_up_to_its_query_or_fragment() {
        for (pattern, form) in [("/a/..?x", "/?x"), ("/a/..#x", "/#x")] {
            let read = url_pattern(pattern.as_bytes(), true);
            assert_eq!(text(&read), form, "{pattern:?}");
            for reading in [A, B] {
                let read = read_prefix(pattern.as_bytes(), Decoding::Unreserved, reading);
                assert_eq!(text(&read), form, "{pattern:?} under {reading:?}");
            }
        }
        for pattern in ["/", "/a/b", "/a/.b", "/a?x", "/a#x"] {
            let pattern = pattern.as_bytes();
            let read = read_prefix(pattern, Decoding::Unreserved, A);
            for form in [
                url_pattern(pattern, true),
                url_pattern(pattern, false),
                read,
            ] {
                assert!(matches!(form, Cow::Borrowed(form) if form == pattern));
            }
        }
    }

    /// A target that no reading changes is only scanned, and one with a run of
    /// `/` or a dot segment is not decoded to learn that its readings differ.
    #[test]
    fn a_scan_allocates_nothing() {
        use crate::test_allocations::allocations;

        let before = allocations();
        for target in ["/", "/a/b.c/.d?x=%2F..", "/%2561dmin", "*", ""] {
            let target = target.as_bytes();
            assert!(is_stable(target) && !stage_reads(target, Stage::UrlPath));
            for decoding in Decoding::ALL {
                assert!(read_alike(target, decoding).is_some());
                assert!(matches!(read_at(target, decoding, A), Cow::Borrowed(_)));
            }
        }
        for target in ["/a//%40", "/a/../%40", "/%40/."] {
            assert!(read_alike(target.as_bytes(), Decoding::Escapes).is_none());
        }
        assert_eq!(allocations(), before);
    }
}
