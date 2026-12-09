//! The canonical form of a request path, the readings a backend may apply
//! to it, and the router's divergence check.
//!
//! Path rules match the request-target as it arrived, byte for byte, and a
//! backend usually does not: it decodes `%61` into `a`, merges `//` and
//! resolves `/./` and `/../` before it looks the path up. A request whose
//! raw target selects one frontend while the path the backend serves belongs
//! to another one skips that other frontend's `required_auth` and deny
//! policy — `/%61dmin/secret.txt` routed to an open `/` frontend while a
//! normalizing backend serves `/admin/secret.txt` (Envoy CVE-2019-9901 is the
//! same class).
//!
//! The router keeps routing on the raw target, so captures, rewrites and the
//! bytes a backend receives are unchanged. When the target is not already
//! canonical, it looks the request up again under every [`Reading`] of the
//! target — its two canonical forms, and the partial normalizations a
//! backend may apply instead — and refuses the request when any of them
//! selects another rule than the raw target, no rule at all included
//! ([`RouterError::PathDivergence`], answered 400). Every request therefore
//! gets either the route it got before, or a 400. Forwarding a canonical form
//! instead, or refusing every non-canonical target, would break legitimate
//! clients on every host with one frontend (a `//` from string concatenation,
//! an object-store key holding `/./`, a signed URL); routing on the canonical
//! form while forwarding the raw one would open the reverse bypass, a
//! protected `/admin/../public/x` served literally by a backend that does not
//! normalize.
//!
//! # The canonical form
//!
//! It is computed on the path span, the target up to its first `?` or `#`;
//! the rest is carried unchanged, so `EQUALS` and `REGEX` rules, which read
//! the query, keep their meaning. A target that does not start with `/` is
//! canonical: `*`, an empty target, and what follows the authority of an
//! absolute-form target that has no path (`http://h?x` hands the router
//! `?x`). Any other one never reaches the router: the mux refuses it first
//! ([`is_routable`]). Following RFC 3986 §6.2.2 and §5.2.4, in this order:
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
//! `%2F`, `%5C`, `%00`, a raw `\`, a `;params` segment parameter, the case of
//! the path and every byte above 0x7F are opaque: never decoded, never
//! interpreted as a separator. So is an escape of any other reserved
//! character or of a byte above 0x7F: with `/` open and `/@admin` protected,
//! `/%40admin/x` is canonical here and served by `/`, while Go and Python
//! decode it to `/@admin/x`; `/%C3%A1rea` and `/área` are the same case. A
//! path value holding a reserved or non-ASCII character is protected by the
//! router under its literal spelling only, and needs the same protection in
//! the backend until those escapes are read too.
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
//! decoded and dot segments removed, runs of `/` kept. Every reading leaves a
//! canonical target unchanged, so a canonical target still costs one scan.
//! A non-canonical target is looked up once per reading whose form it has
//! not already been looked up under, at most [`MAX_CHECK_LOOKUPS`] times.
//!
//! # Configured patterns
//!
//! A `PREFIX` or `EQUALS` pattern keeps its configured bytes for the raw
//! match, for the state key and for removal. In each lookup of the check it is
//! read under the same reading as the request, through a form computed once
//! when its rule is added ([`PatternForms`]). An `EQUALS` pattern is a whole
//! path and is read as a target. A `PREFIX` pattern is a byte prefix whose
//! last segment may be partial: its complete segments, up to and including
//! its last `/`, get the whole reading, and the partial last one only has its
//! escapes normalized, so `/.` (every dotfile) and `/a/..` stay as written
//! while `/a/./` reads `/a/` and `/.%67it` reads `/.git`. A `PREFIX` pattern
//! holding a `?` or `#` has a complete path span and is read as a target.
//!
//! While a router holds a pattern some reading rewrites (`/%61dmin`, `/a//b`,
//! `/.%67it`), every request of that listener runs the check, canonical
//! targets included: otherwise `/admin/x`, canonical, would keep reaching the
//! `/` frontend that the operator meant `/%61dmin` to shadow. A `REGEX` or
//! `REGEX_PATH` pattern is matched as written in every lookup.

use std::borrow::Cow;

use super::{PathRule, RequestHeaders, Router, RouterError, pattern_trie::InlineTrieMatches};
use crate::protocol::http::parser::Method;

/// How a backend reads a request path before it serves it. The divergence
/// check looks a non-canonical target up under each one.
///
/// The discriminants index [`Reading::ALL`], [`PatternForms`] and
/// [`PatternCensus`].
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
    /// Every reading, in the order the divergence check runs them: the two
    /// canonical forms first.
    pub const ALL: [Reading; 5] = [
        Reading::AfterSlashMerge,
        Reading::BeforeSlashMerge,
        Reading::Decoded,
        Reading::SlashesMerged,
        Reading::DotSegmentsRemoved,
    ];

    fn index(self) -> usize {
        self as usize
    }
}

/// The most lookups the divergence check adds to one request, beside the raw
/// one: one per reading, fewer when two readings read the target, and every
/// installed pattern, alike.
pub const MAX_CHECK_LOOKUPS: usize = Reading::ALL.len();

const UPPER_HEX: &[u8; 16] = b"0123456789ABCDEF";

/// RFC 3986 §2.3 unreserved characters.
fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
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

/// Whether a request may be routed on `path` at all: a path that starts with
/// `/`, an empty path, a bare query (`http://h?k=v` hands the router `?k=v`),
/// or the `*` of `OPTIONS *`. Any other first byte is what is left when kawa
/// ends an absolute-form authority at `#`, or, with `tolerant-http1-parser`,
/// at a byte above 0x9F: `GET http://h#/../admin/x` leaves `#/../admin/x`,
/// though `HttpContext::on_request_headers`
/// (`lib/src/protocol/kawa_h1/editor.rs`) refuses a target holding `#` before
/// routing. No reading applies to such a path, a frontend whose `path`
/// is omitted matches it, and the target is forwarded as sent, so
/// `Router::route_from_request` (`lib/src/protocol/mux/router.rs`) refuses it
/// like a divergent path.
pub fn is_routable(path: &[u8], method: &Method) -> bool {
    match path.first() {
        None | Some(b'/' | b'?') => true,
        _ => path == b"*" && *method == Method::Options,
    }
}

/// Whether `target` is its own canonical form under both canonical readings,
/// and so left unchanged by every [`Reading`]. One forward scan of the path
/// span, no allocation: this is the whole cost of the divergence check for a
/// canonical target.
///
/// It is exact, not conservative — [`read`] borrows exactly when this answers
/// `true` — because a target wrongly declared canonical would skip the check
/// altogether. Dots count only as whole segments, so `/.well-known`, `/..x`
/// and `/a.b` are canonical.
pub fn is_canonical(target: &[u8]) -> bool {
    if target.first() != Some(&b'/') {
        return true;
    }
    let mut literal_percent = None;
    let mut at = 0;
    while at < target.len() {
        let byte = target[at];
        if !STOPS[usize::from(byte)] {
            at += 1;
            continue;
        }
        match byte {
            b'?' | b'#' => return true,
            b'/' if target.get(at + 1) == Some(&b'/') || is_dot_segment_at(target, at + 1) => {
                return false;
            }
            b'%' => match escape_at(target, at) {
                Some(decoded) => {
                    // Nothing changed before `at`, so the target up to `at` is
                    // also the canonical form's prefix.
                    let kept = !is_unreserved(decoded)
                        || completes_a_literal_escape(&target[..at], literal_percent, decoded);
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

/// Step 1 of the canonical form: decode unreserved escapes, upper-case the
/// hex digits of every escape that stays. It never writes nor removes a `/`:
/// `%2F` is reserved, so it is kept.
fn normalize_escapes(span: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(span.len());
    let mut literal_percent = None;
    let mut at = 0;
    while at < span.len() {
        let byte = span[at];
        if byte == b'%' {
            if let Some(decoded) = escape_at(span, at) {
                if is_unreserved(decoded)
                    && !completes_a_literal_escape(&out, literal_percent, decoded)
                {
                    out.push(decoded);
                } else {
                    out.extend_from_slice(&[
                        b'%',
                        UPPER_HEX[usize::from(decoded >> 4)],
                        UPPER_HEX[usize::from(decoded & 0xF)],
                    ]);
                }
                at += 3;
                continue;
            }
            literal_percent = Some(out.len());
        }
        out.push(byte);
        at += 1;
    }
    debug_assert!(
        out.len() <= span.len(),
        "normalizing escapes never grows a path"
    );
    debug_assert_eq!(out.first(), span.first(), "the leading `/` is kept");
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

/// What `reading` does to a path span once its escapes are normalized:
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

/// `target` as `reading` reads it, borrowed when `target` is canonical: no
/// reading changes a canonical target. A partial reading may leave a
/// non-canonical target as it is (`//a` decoded only), and still owns it.
pub fn read(target: &[u8], reading: Reading) -> Cow<'_, [u8]> {
    if is_canonical(target) {
        return Cow::Borrowed(target);
    }
    let span_end = memchr::memchr2(b'?', b'#', target).unwrap_or(target.len());
    let (span, rest) = target.split_at(span_end);
    let mut form = resolve(normalize_escapes(span), reading);
    form.extend_from_slice(rest);
    // The scan is exact: a target it refused is never its own canonical form.
    debug_assert!(
        form != target
            || !matches!(
                reading,
                Reading::AfterSlashMerge | Reading::BeforeSlashMerge
            ),
        "a non-canonical target must change under a canonical reading",
    );
    debug_assert!(form.len() <= target.len(), "a reading never grows a target");
    Cow::Owned(form)
}

/// A `PREFIX` pattern as `reading` reads it: its complete segments, up to and
/// including its last `/`, get the whole reading, and its last segment, which
/// a byte prefix may cut short, only has its escapes normalized. A pattern
/// with a `?` or `#` has a complete path span and is read as a target.
fn read_prefix(pattern: &[u8], reading: Reading) -> Cow<'_, [u8]> {
    if pattern.first() != Some(&b'/') || memchr::memchr2(b'?', b'#', pattern).is_some() {
        return read(pattern, reading);
    }
    let decoded = normalize_escapes(pattern);
    // `decoded` keeps the leading `/` and every other `/` of the pattern.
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

/// The readings of one installed `PREFIX` or `EQUALS` pattern, computed when
/// its rule is added and dropped with it. It holds nothing for a pattern every
/// reading leaves as configured, which is every canonical one and every
/// `REGEX` or `REGEX_PATH` pattern, so most rules carry no allocation.
#[derive(Clone, Debug, Default)]
pub struct PatternForms(Option<Box<[Box<[u8]>; MAX_CHECK_LOOKUPS]>>);

impl PatternForms {
    pub(super) fn of(rule: &PathRule) -> Self {
        let (pattern, prefix) = match rule {
            PathRule::Prefix(pattern) => (pattern.as_bytes(), true),
            PathRule::Equals(pattern) => (pattern.as_bytes(), false),
            PathRule::Regex(_) | PathRule::RegexPath(_) => return Self::default(),
        };
        // No reading changes a canonical path, read as a target or as a
        // prefix: its complete segments are canonical and its last segment
        // holds no escape to normalize.
        if is_canonical(pattern) {
            return Self::default();
        }
        let forms = Reading::ALL.map(|reading| {
            let form = if prefix {
                read_prefix(pattern, reading)
            } else {
                read(pattern, reading)
            };
            form.into_owned().into_boxed_slice()
        });
        if forms.iter().all(|form| **form == *pattern) {
            Self::default()
        } else {
            Self(Some(Box::new(forms)))
        }
    }

    /// Whether every reading leaves the pattern as configured.
    #[cfg(test)]
    fn is_as_configured(&self) -> bool {
        self.0.is_none()
    }

    /// Whether some reading rewrites the pattern: while a rule carrying it is
    /// installed, every request of the listener runs the divergence check.
    pub(super) fn is_rewritten(&self) -> bool {
        self.0.is_some()
    }

    /// The pattern under `reading`; `None` when it reads as configured.
    fn under(&self, reading: Reading) -> Option<&[u8]> {
        self.0.as_ref().map(|forms| &*forms[reading.index()])
    }
}

/// What the installed patterns ask of the divergence check, kept by the
/// router's add and remove methods from each rule's [`PatternForms`].
#[derive(Clone, Debug, Default)]
pub(super) struct PatternCensus {
    /// How many installed rules carry a pattern some reading rewrites. While
    /// it is not zero, every request of the listener runs the check.
    rewritten: usize,
    /// For each pair of readings, how many installed rules carry a pattern
    /// the two read differently. A reading whose form of the target repeats
    /// an earlier one's is skipped only when no pattern tells them apart.
    told_apart: [[usize; MAX_CHECK_LOOKUPS]; MAX_CHECK_LOOKUPS],
}

impl PatternCensus {
    pub(super) fn add(&mut self, forms: &PatternForms) {
        self.count(forms, true);
    }

    pub(super) fn remove(&mut self, forms: &PatternForms) {
        self.count(forms, false);
    }

    fn count(&mut self, forms: &PatternForms, added: bool) {
        let Some(all) = &forms.0 else {
            return;
        };
        let step = |counter: &mut usize| {
            if added {
                *counter += 1;
            } else {
                debug_assert!(*counter > 0, "a removed pattern was counted when added");
                *counter = counter.saturating_sub(1);
            }
        };
        step(&mut self.rewritten);
        for (row, left) in self.told_apart.iter_mut().zip(all.iter()) {
            for (counter, right) in row.iter_mut().zip(all.iter()) {
                if left != right {
                    step(counter);
                }
            }
        }
    }

    /// Whether some installed pattern is rewritten by a reading.
    pub(super) fn any_rewritten(&self) -> bool {
        self.rewritten > 0
    }

    fn tells_apart(&self, left: Reading, right: Reading) -> bool {
        self.told_apart[left.index()][right.index()] > 0
    }
}

impl PathRule {
    /// `matches`, with a `PREFIX` or `EQUALS` pattern read under `reading`
    /// through its precomputed `forms`. A `REGEX` or `REGEX_PATH` pattern is
    /// matched as written, and records its timing sample, in every lookup.
    pub(super) fn matches_read(
        &self,
        forms: &PatternForms,
        path: &[u8],
        reading: Reading,
    ) -> super::PathRuleResult {
        match (self, forms.under(reading)) {
            (PathRule::Prefix(_), Some(form)) => super::match_prefix(form, path),
            (PathRule::Equals(_), Some(form)) => super::match_equals(form, path),
            _ => self.matches(path),
        }
    }
}

impl Router {
    /// Refuse the request when a reading of `path` selects another rule than
    /// `path` itself (`raw`, the rule the raw lookup selected).
    ///
    /// Rules are compared by address: every rule lives in exactly one slot of
    /// the pre list, of one trie leaf or of the post list, and `self` is
    /// borrowed across every lookup, so two selections name the same rule
    /// exactly when their `PathRule`s are the same object — two rules equal
    /// by value, or sharing a cluster, still differ.
    pub(super) fn refuse_divergent_path(
        &self,
        hostname: &[u8],
        path: &[u8],
        method: &Method,
        headers: &dyn RequestHeaders,
        raw: Option<&PathRule>,
    ) -> Result<(), RouterError> {
        debug_assert!(
            self.patterns.any_rewritten() || !is_canonical(path),
            "the check runs for a non-canonical target or a rewritten pattern",
        );
        let mut looked_up: [Option<(Reading, Cow<'_, [u8]>)>; MAX_CHECK_LOOKUPS] =
            Default::default();
        let mut lookups = 0;
        for (index, reading) in Reading::ALL.into_iter().enumerate() {
            let form = read(path, reading);
            // The same form of the target, and no installed pattern the two
            // readings read differently: the lookup would repeat that one.
            if looked_up[..index]
                .iter()
                .flatten()
                .any(|(earlier, earlier_form)| {
                    *earlier_form == form && !self.patterns.tells_apart(*earlier, reading)
                })
            {
                continue;
            }
            lookups += 1;
            let selected = self
                .select(
                    hostname,
                    &form,
                    method,
                    headers,
                    super::Patterns::Read(reading),
                    &mut InlineTrieMatches::new(),
                )
                .map(|selected| selected.rule());
            if !std::ptr::eq(
                selected.map_or(std::ptr::null(), |rule| rule as *const PathRule),
                raw.map_or(std::ptr::null(), |rule| rule as *const PathRule),
            ) {
                return Err(RouterError::PathDivergence {
                    method: method.to_owned(),
                    host_bytes: hostname.len(),
                    path_bytes: path.len(),
                });
            }
            looked_up[index] = Some((reading, form));
        }
        debug_assert!(
            (1..=MAX_CHECK_LOOKUPS).contains(&lookups),
            "the check runs between one lookup and one per reading",
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::{DomainRule, MethodRule, Route, anchored_regex};

    const A: Reading = Reading::AfterSlashMerge;
    const B: Reading = Reading::BeforeSlashMerge;
    const PARTIAL: [Reading; 3] = [
        Reading::Decoded,
        Reading::SlashesMerged,
        Reading::DotSegmentsRemoved,
    ];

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

    #[test]
    fn table_of_canonical_forms() {
        for &(target, after, before) in TABLE {
            for (reading, expected) in [(A, after), (B, before)] {
                let form = read(target, reading);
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

    /// `(target, decoded, decoded and slashes merged, decoded and dot
    /// segments removed)`, for targets that are not canonical.
    const PARTIAL_TABLE: &[(&str, &str, &str, &str)] = &[
        ("/%61dmin/../x", "/admin/../x", "/admin/../x", "/x"),
        ("/%61dmin/x/../..", "/admin/x/../..", "/admin/x/../..", "/"),
        ("//admin/../x", "//admin/../x", "/admin/../x", "//x"),
        ("/x/..//admin", "/x/..//admin", "/x/../admin", "//admin"),
        ("/a//b", "/a//b", "/a/b", "/a//b"),
        ("/%61/./b%2f", "/a/./b%2F", "/a/./b%2F", "/a/b%2F"),
        ("/%61//../b//./c", "/a//../b//./c", "/a/../b/./c", "/a/b//c"),
        ("/%61?/../%61", "/a?/../%61", "/a?/../%61", "/a?/../%61"),
        // The rows of the table in `doc/configure.md`.
        (
            "/%2e/admin/secret.txt",
            "/./admin/secret.txt",
            "/./admin/secret.txt",
            "/admin/secret.txt",
        ),
        (
            "/x/../admin/secret.txt",
            "/x/../admin/secret.txt",
            "/x/../admin/secret.txt",
            "/admin/secret.txt",
        ),
        ("/a//../admin", "/a//../admin", "/a/../admin", "/a/admin"),
        (
            "/a/..?x=/../y",
            "/a/..?x=/../y",
            "/a/..?x=/../y",
            "/?x=/../y",
        ),
    ];

    #[test]
    fn table_of_partial_readings() {
        for &(target, decoded, merged, resolved) in PARTIAL_TABLE {
            assert!(!is_canonical(target.as_bytes()), "{target:?}");
            for (reading, expected) in PARTIAL.into_iter().zip([decoded, merged, resolved]) {
                assert_eq!(
                    String::from_utf8_lossy(&read(target.as_bytes(), reading)),
                    expected,
                    "{target:?} under {reading:?}",
                );
            }
        }
        // The one target reaching the bound: five readings, five forms.
        let forms: Vec<_> = Reading::ALL
            .iter()
            .map(|&reading| read(b"/%61//../b//./c", reading).into_owned())
            .collect();
        for (index, form) in forms.iter().enumerate() {
            assert!(!forms[..index].contains(form), "{forms:?}");
        }
        assert_eq!(MAX_CHECK_LOOKUPS, 5);
        for (index, reading) in Reading::ALL.into_iter().enumerate() {
            assert_eq!(reading.index(), index, "{reading:?} indexes the tables");
        }
    }

    /// The rendering of one unit of [`reference`]: a byte, or an escape kept
    /// with upper-case hex digits.
    enum Unit {
        Byte(u8),
        Escape(u8),
    }

    impl Unit {
        fn width(&self) -> usize {
            match self {
                Unit::Byte(_) => 1,
                Unit::Escape(_) => 3,
            }
        }
    }

    /// Step 1 restated independently of the implementation: a list of units
    /// instead of byte offsets.
    fn reference_decode(span: &[u8]) -> Vec<u8> {
        let hex = |at: usize| span.get(at).and_then(|&byte| char::from(byte).to_digit(16));
        let mut units: Vec<Unit> = Vec::new();
        let mut at = 0;
        while at < span.len() {
            let (Some(high), Some(low), b'%') = (hex(at + 1), hex(at + 2), span[at]) else {
                units.push(Unit::Byte(span[at]));
                at += 1;
                continue;
            };
            let value = (high * 16 + low) as u8;
            let unreserved = value.is_ascii_alphanumeric() || b"-._~".contains(&value);
            // A decoded hex digit must not complete an escape with a literal
            // `%` before it: whatever follows the last literal `%` is empty,
            // or one hex-digit byte.
            let completes = value.is_ascii_hexdigit()
                && units
                    .iter()
                    .rposition(|unit| matches!(unit, Unit::Byte(b'%')))
                    .is_some_and(|percent| {
                        let after = &units[percent + 1..];
                        let width: usize = after.iter().map(Unit::width).sum();
                        width == 0
                            || (width == 1
                                && matches!(after[0], Unit::Byte(byte) if byte.is_ascii_hexdigit()))
                    });
            units.push(if unreserved && !completes {
                Unit::Byte(value)
            } else {
                Unit::Escape(value)
            });
            at += 3;
        }
        let mut path = Vec::new();
        for unit in &units {
            match *unit {
                Unit::Byte(byte) => path.push(byte),
                Unit::Escape(value) => path.extend(format!("%{value:02X}").bytes()),
            }
        }
        path
    }

    fn reference_merge(path: Vec<u8>) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        for byte in path {
            if !(byte == b'/' && out.last() == Some(&b'/')) {
                out.push(byte);
            }
        }
        out
    }

    /// Dot segments removed with a stack of segments instead of RFC 3986
    /// §5.2.4's buffer moves.
    fn reference_resolve(path: Vec<u8>) -> Vec<u8> {
        let segments: Vec<&[u8]> = path[1..].split(|&byte| byte == b'/').collect();
        let last = segments.len() - 1;
        let mut stack: Vec<&[u8]> = Vec::new();
        for (index, segment) in segments.iter().enumerate() {
            match *segment {
                b"." => {}
                b".." => {
                    stack.pop();
                }
                other => {
                    stack.push(other);
                    continue;
                }
            }
            if index == last {
                stack.push(b"");
            }
        }
        let mut out = vec![b'/'];
        out.extend(stack.join(&b'/'));
        out
    }

    /// A decoded span as `reading` reads it.
    fn reference_segments(decoded: Vec<u8>, reading: Reading) -> Vec<u8> {
        match reading {
            Reading::AfterSlashMerge => reference_resolve(reference_merge(decoded)),
            Reading::BeforeSlashMerge => reference_merge(reference_resolve(decoded)),
            Reading::Decoded => decoded,
            Reading::SlashesMerged => reference_merge(decoded),
            Reading::DotSegmentsRemoved => reference_resolve(decoded),
        }
    }

    /// A target as `reading` reads it, restated independently of the
    /// implementation.
    fn reference(target: &[u8], reading: Reading) -> Vec<u8> {
        if target.first() != Some(&b'/') {
            return target.to_owned();
        }
        let end = target
            .iter()
            .position(|&byte| byte == b'?' || byte == b'#')
            .unwrap_or(target.len());
        let (span, rest) = target.split_at(end);
        let mut form = reference_segments(reference_decode(span), reading);
        form.extend_from_slice(rest);
        form
    }

    /// A `PREFIX` pattern as `reading` reads it, restated: its segments are
    /// the decoded pattern cut at every `/`; every one but the last is
    /// complete and read, the last one may be cut short by the prefix and is
    /// kept as decoded. A pattern with a `?` or `#` ends its path span, so
    /// its last segment is complete.
    fn reference_prefix(pattern: &[u8], reading: Reading) -> Vec<u8> {
        if pattern.first() != Some(&b'/')
            || pattern.iter().any(|&byte| byte == b'?' || byte == b'#')
        {
            return reference(pattern, reading);
        }
        let decoded = reference_decode(pattern);
        let mut segments: Vec<&[u8]> = decoded[1..].split(|&byte| byte == b'/').collect();
        let partial = segments.pop().expect("split yields one segment at least");
        let mut complete = vec![b'/'];
        for segment in segments {
            complete.extend_from_slice(segment);
            complete.push(b'/');
        }
        let mut form = reference_segments(complete, reading);
        form.extend_from_slice(partial);
        form
    }

    /// Every target of up to `length` bytes after a leading `/`, over
    /// `alphabet`.
    fn targets(alphabet: &[&str], length: usize) -> Vec<String> {
        let mut all = vec!["/".to_owned()];
        let mut frontier = all.clone();
        for _ in 0..length {
            frontier = frontier
                .iter()
                .flat_map(|prefix| alphabet.iter().map(move |unit| format!("{prefix}{unit}")))
                .collect();
            all.extend(frontier.iter().cloned());
        }
        all
    }

    /// Exhaustive over every byte string of up to five bytes after `/` drawn
    /// from the bytes the canonical form cares about.
    #[test]
    fn readings_match_the_reference_and_canonical_forms_are_idempotent() {
        let alphabet = ["/", ".", "%", "2", "e", "f", "6", "1", "a", "F", "?", "#"];
        let mut non_canonical = 0;
        let mut orders_differ = 0;
        for target in targets(&alphabet, 5) {
            let target = target.as_bytes();
            let shown = String::from_utf8_lossy(target);
            for reading in Reading::ALL {
                let form = read(target, reading);
                assert_eq!(
                    String::from_utf8_lossy(&form),
                    String::from_utf8_lossy(&reference(target, reading)),
                    "{shown:?} under {reading:?}",
                );
                // Every reading borrows exactly the canonical targets.
                assert_eq!(
                    matches!(form, Cow::Borrowed(_)),
                    is_canonical(target),
                    "{shown:?} under {reading:?}",
                );
            }
            for reading in [A, B] {
                let form = read(target, reading);
                assert!(
                    is_canonical(&form),
                    "the form of {shown:?} under {reading:?} is canonical"
                );
                for again in Reading::ALL {
                    assert!(
                        matches!(read(&form, again), Cow::Borrowed(_)),
                        "the form of {shown:?} under {reading:?} is stable under {again:?}",
                    );
                }
            }
            if !is_canonical(target) {
                non_canonical += 1;
            }
            // The orders only part on an empty segment before a `..`.
            let after = read(target, A);
            let before = read(target, B);
            if after != before {
                orders_differ += 1;
                let span = normalize_escapes(
                    &target[..memchr::memchr2(b'?', b'#', target).unwrap_or(target.len())],
                );
                assert!(
                    span.windows(2).any(|pair| pair == b"//")
                        && span.windows(3).any(|triple| triple == b"/.."),
                    "{shown:?}: {:?} vs {:?}",
                    String::from_utf8_lossy(&after),
                    String::from_utf8_lossy(&before),
                );
            }
        }
        assert!(
            non_canonical > 10_000,
            "the enumeration reaches non-canonical targets"
        );
        assert!(
            orders_differ > 0,
            "the enumeration reaches targets the orders read differently"
        );
    }

    /// Every `PREFIX` and `EQUALS` pattern of up to five units: its stored
    /// forms are the reference's, and it carries none exactly when every
    /// reading leaves it as configured.
    #[test]
    fn pattern_forms_match_the_reference() {
        let units = ["/", ".", "..", "%2e", "%61", "a", "%67it", "?"];
        let mut stored = 0;
        for pattern in targets(&units, 5) {
            for (rule, prefix) in [
                (PathRule::Prefix(pattern.clone()), true),
                (PathRule::Equals(pattern.clone()), false),
            ] {
                let forms = PatternForms::of(&rule);
                let mut as_configured = true;
                for reading in Reading::ALL {
                    let want = if prefix {
                        reference_prefix(pattern.as_bytes(), reading)
                    } else {
                        reference(pattern.as_bytes(), reading)
                    };
                    as_configured &= want == pattern.as_bytes();
                    assert_eq!(
                        String::from_utf8_lossy(forms.under(reading).unwrap_or(pattern.as_bytes())),
                        String::from_utf8_lossy(&want),
                        "{rule:?} under {reading:?}",
                    );
                }
                assert_eq!(forms.is_as_configured(), as_configured, "{rule:?}");
                stored += usize::from(!as_configured);
            }
        }
        assert!(stored > 1_000, "the enumeration reaches rewritten patterns");
    }

    #[derive(Clone, Copy, Debug)]
    enum Kind {
        Prefix,
        Equals,
        Regex,
        RegexPath,
    }

    #[derive(Clone, Copy, Debug)]
    enum Position {
        Pre,
        Tree,
        Post,
    }

    const HOST: &str = "lolcatho.st";

    fn rule(kind: Kind, pattern: &str) -> PathRule {
        match kind {
            Kind::Prefix => PathRule::Prefix(pattern.to_owned()),
            Kind::Equals => PathRule::Equals(pattern.to_owned()),
            Kind::Regex => PathRule::Regex(anchored_regex(pattern).expect("a valid regex")),
            Kind::RegexPath => PathRule::RegexPath(anchored_regex(pattern).expect("a valid regex")),
        }
    }

    /// A router holding `rules` at `position`, in that order; with `reading`,
    /// every `PREFIX` and `EQUALS` pattern is replaced by its reference form
    /// under it.
    fn build_router(
        rules: &[(Kind, &str, &str)],
        position: Position,
        reading: Option<Reading>,
    ) -> Router {
        let mut router = Router::new();
        let any_method = MethodRule::new(None);
        for &(kind, pattern, cluster) in rules {
            let pattern = match (kind, reading) {
                (Kind::Prefix, Some(reading)) => {
                    String::from_utf8(reference_prefix(pattern.as_bytes(), reading)).expect("ASCII")
                }
                (Kind::Equals, Some(reading)) => {
                    String::from_utf8(reference(pattern.as_bytes(), reading)).expect("ASCII")
                }
                _ => pattern.to_owned(),
            };
            let path_rule = rule(kind, &pattern);
            let route = Route::ClusterId(cluster.into());
            let added = match position {
                Position::Pre => {
                    router.add_pre_rule(&DomainRule::Any, &path_rule, &any_method, &route)
                }
                Position::Tree => {
                    router.add_tree_rule(HOST.as_bytes(), &path_rule, &any_method, &route)
                }
                Position::Post => {
                    router.add_post_rule(&DomainRule::Any, &path_rule, &any_method, &route)
                }
            };
            assert!(added, "{pattern:?} is added");
        }
        router
    }

    fn cluster_of(route: &Route) -> String {
        match route {
            Route::ClusterId(cluster) => cluster.to_string(),
            other => panic!("the test routes name clusters, got {other:?}"),
        }
    }

    /// The rule the raw target selects, by its cluster: the selection the
    /// router made before the divergence check existed.
    fn raw_selection(router: &Router, target: &str) -> Option<String> {
        router
            .select(
                HOST.as_bytes(),
                target.as_bytes(),
                &Method::Get,
                &super::super::NoHeaders,
                super::super::Patterns::AsConfigured,
                &mut InlineTrieMatches::new(),
            )
            .map(|selected| match selected {
                super::super::Selected::Listed((_, _, _, _, route, _))
                | super::super::Selected::Tree(_, route) => cluster_of(route),
            })
    }

    /// What `lookup` answers: a cluster, `None` for no route, `Err` for a
    /// refused divergence.
    fn lookup(router: &Router, target: &str) -> Result<Option<String>, ()> {
        lookup_as(router, HOST, target, &Method::Get, &super::super::NoHeaders)
    }

    /// [`lookup`] for another host, method or set of request headers.
    fn lookup_as(
        router: &Router,
        host: &str,
        target: &str,
        method: &Method,
        headers: &dyn RequestHeaders,
    ) -> Result<Option<String>, ()> {
        match router.lookup_with_headers(host, target, method, headers) {
            Ok(route) => Ok(Some(
                route
                    .cluster_id
                    .as_deref()
                    .expect("a cluster route")
                    .to_owned(),
            )),
            Err(RouterError::RouteNotFound { .. }) => Ok(None),
            Err(RouterError::PathDivergence { .. }) => Err(()),
            Err(other) => panic!("{target:?}: unexpected {other}"),
        }
    }

    /// The readings of `target` that select another rule than the raw
    /// target, each looked up on the router whose patterns are written as
    /// that reading reads them: the documented decision, computed without
    /// the divergence check. A backend that dispatches on the decoded bytes
    /// by prefix is the `Decoded` router.
    fn crossing(
        router: &Router,
        reading_routers: &[(Reading, Router)],
        target: &str,
    ) -> Vec<Reading> {
        let raw = raw_selection(router, target);
        reading_routers
            .iter()
            .filter(|(reading, reading_router)| {
                let form =
                    String::from_utf8(reference(target.as_bytes(), *reading)).expect("ASCII");
                raw_selection(reading_router, &form) != raw
            })
            .map(|(reading, _)| *reading)
            .collect()
    }

    /// What [`check_every_target`] saw.
    #[derive(Debug, Default)]
    struct Outcome {
        refused: usize,
        served_non_canonical: usize,
        /// Per partial reading, the targets it refuses that neither canonical
        /// reading refuses.
        beyond_canonical: [usize; MAX_CHECK_LOOKUPS],
        /// Per reading, the targets it alone refuses.
        only: [usize; MAX_CHECK_LOOKUPS],
        /// Canonical targets a partial reading refuses and neither canonical
        /// one does: a partial reading of a canonical target selects among
        /// fewer rules than the canonical one, never another winner.
        canonical_beyond: usize,
    }

    impl Outcome {
        fn add(&mut self, other: &Outcome) {
            self.refused += other.refused;
            self.canonical_beyond += other.canonical_beyond;
            self.served_non_canonical += other.served_non_canonical;
            for index in 0..MAX_CHECK_LOOKUPS {
                self.beyond_canonical[index] += other.beyond_canonical[index];
                self.only[index] += other.only[index];
            }
        }
    }

    /// Exhaustive over every target of up to `length` units, for `rules` at
    /// `position`: the answer is the raw route or a refusal, and a refusal
    /// exactly when a reading selects another rule.
    fn check_every_target(
        rules: &[(Kind, &str, &str)],
        position: Position,
        units: &[&str],
        length: usize,
    ) -> Outcome {
        let router = build_router(rules, position, None);
        let reading_routers =
            Reading::ALL.map(|reading| (reading, build_router(rules, position, Some(reading))));
        let mut outcome = Outcome::default();
        for target in targets(units, length) {
            let got = lookup(&router, &target);
            let crossed = crossing(&router, &reading_routers, &target);
            let want = if crossed.is_empty() {
                Ok(raw_selection(&router, &target))
            } else {
                Err(())
            };
            assert_eq!(got, want, "{target:?} with {rules:?} at {position:?}");
            match got {
                // The invariant: every request gets today's route or a 400.
                Ok(route) => {
                    assert_eq!(route, raw_selection(&router, &target), "{target:?}");
                    if !is_canonical(target.as_bytes()) {
                        outcome.served_non_canonical += 1;
                    }
                }
                Err(()) => outcome.refused += 1,
            }
            if let [only] = crossed[..] {
                outcome.only[only.index()] += 1;
            }
            if !crossed.contains(&A) && !crossed.contains(&B) {
                if !crossed.is_empty() && is_canonical(target.as_bytes()) {
                    outcome.canonical_beyond += 1;
                }
                for reading in crossed {
                    outcome.beyond_canonical[reading.index()] += 1;
                }
            }
        }
        outcome
    }

    const UNITS: [&str; 8] = ["/", ".", "..", "%61", "a", "%2e", "x", "?"];

    fn protected_kinds() -> [(Kind, &'static str); 4] {
        [
            (Kind::Prefix, "/a"),
            (Kind::Equals, "/a"),
            (Kind::Regex, "/a(/.*)?"),
            (Kind::RegexPath, "/a(/.*)?"),
        ]
    }

    #[test]
    fn every_target_gets_its_raw_route_or_a_refusal() {
        let mut total = Outcome::default();
        for (kind, pattern) in protected_kinds() {
            for position in [Position::Pre, Position::Tree, Position::Post] {
                let rules = [(kind, pattern, "protected"), (Kind::Prefix, "/", "open")];
                let outcome = check_every_target(&rules, position, &UNITS, 5);
                assert!(
                    outcome.refused > 0,
                    "{kind:?} at {position:?} refuses something"
                );
                assert!(
                    outcome.served_non_canonical > 0,
                    "{kind:?} at {position:?} serves a non-canonical target"
                );
                total.add(&outcome);
            }
        }
        eprintln!("protected kinds beside `/`: {total:?}");
        assert_eq!(total.canonical_beyond, 0);
        // Each partial reading that adds anything is reached; the counts are
        // reported, not pinned.
        for reading in [Reading::Decoded, Reading::SlashesMerged] {
            assert!(
                total.beyond_canonical[reading.index()] > 0,
                "{reading:?} refuses a target both canonical forms serve",
            );
        }
    }

    /// Patterns whose last segment is partial, beside an open `/` in both
    /// declaration orders.
    #[test]
    fn partial_segment_prefixes_get_their_raw_route_or_a_refusal() {
        let units = ["/", ".", "..", "a", "%2e", "%67it", "git", "x"];
        let mut total = Outcome::default();
        for pattern in ["/.", "/..", "/a/.", "/a/..", "/.%67it", "/.g"] {
            for position in [Position::Pre, Position::Tree, Position::Post] {
                let partial = (Kind::Prefix, pattern, "partial");
                let open = (Kind::Prefix, "/", "open");
                for rules in [[partial, open], [open, partial]] {
                    total.add(&check_every_target(&rules, position, &units, 4));
                }
            }
        }
        eprintln!("partial-segment prefixes beside `/`: {total:?}");
        assert!(total.refused > 0 && total.served_non_canonical > 0);
        assert_eq!(total.canonical_beyond, 0);
    }

    /// A configured pattern that is not canonical itself must not fail open:
    /// the canonical `/a/x` the operator meant `/%61` to cover is refused,
    /// never served by the open `/` frontend.
    #[test]
    fn a_non_canonical_pattern_does_not_fail_open() {
        for kind in [Kind::Prefix, Kind::Equals] {
            for position in [Position::Pre, Position::Tree, Position::Post] {
                let rules = [(kind, "/%61", "protected"), (Kind::Prefix, "/", "open")];
                check_every_target(&rules, position, &UNITS, 5);
                let router = build_router(&rules, position, None);
                assert_eq!(router.patterns.rewritten, 1);
                assert_eq!(lookup(&router, "/a"), Err(()), "{kind:?} at {position:?}");
                assert_eq!(
                    lookup(&router, "/%61"),
                    Ok(Some("protected".to_owned())),
                    "{kind:?} at {position:?}",
                );
                assert_eq!(lookup(&router, "/b"), Ok(Some("open".to_owned())));
            }
        }
    }

    #[test]
    fn the_non_canonical_pattern_count_follows_add_and_remove() {
        let any_method = MethodRule::new(None);
        let route = Route::ClusterId("protected".into());
        let encoded = PathRule::Prefix("/%61".to_owned());
        let plain = PathRule::Prefix("/b".to_owned());
        let mut router = Router::new();
        assert!(router.add_tree_rule(HOST.as_bytes(), &encoded, &any_method, &route));
        assert!(!router.add_tree_rule(HOST.as_bytes(), &encoded, &any_method, &route));
        assert!(router.add_tree_rule(HOST.as_bytes(), &plain, &any_method, &route));
        assert!(router.add_pre_rule(&DomainRule::Any, &encoded, &any_method, &route));
        assert!(!router.add_pre_rule(&DomainRule::Any, &encoded, &any_method, &route));
        assert!(router.add_post_rule(&DomainRule::Any, &encoded, &any_method, &route));
        assert_eq!(router.patterns.rewritten, 3);
        assert!(router.remove_tree_rule(HOST.as_bytes(), &encoded, &any_method));
        assert!(router.remove_pre_rule(&DomainRule::Any, &encoded, &any_method));
        assert!(!router.remove_pre_rule(&DomainRule::Any, &encoded, &any_method));
        assert_eq!(router.patterns.rewritten, 1);
        assert!(router.remove_post_rule(&DomainRule::Any, &encoded, &any_method));
        assert_eq!(router.patterns.rewritten, 0);
        // With no non-canonical pattern left, a canonical target is served
        // without the check.
        assert_eq!(lookup(&router, "/b"), Ok(Some("protected".to_owned())));
        // `/a//b` tells the readings that merge slashes from those that keep
        // them, and the count follows it in and out again.
        let doubled = PathRule::Prefix("/a//b".to_owned());
        assert!(!router.patterns.tells_apart(A, Reading::Decoded));
        assert!(router.add_tree_rule(HOST.as_bytes(), &doubled, &any_method, &route));
        assert!(router.add_pre_rule(&DomainRule::Any, &doubled, &any_method, &route));
        assert!(router.patterns.tells_apart(A, Reading::Decoded));
        assert!(!router.patterns.tells_apart(A, B));
        assert!(router.remove_pre_rule(&DomainRule::Any, &doubled, &any_method));
        assert!(!router.remove_pre_rule(&DomainRule::Any, &doubled, &any_method));
        assert!(router.patterns.tells_apart(A, Reading::Decoded));
        assert!(router.remove_tree_rule(HOST.as_bytes(), &doubled, &any_method));
        assert!(!router.patterns.tells_apart(A, Reading::Decoded));
        assert_eq!(router.patterns.rewritten, 0);
    }

    /// Rules are told apart by identity, not by cluster: the report's
    /// configuration puts `/` and the protected `/admin` on one cluster.
    #[test]
    fn rules_of_one_cluster_still_diverge() {
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [(Kind::Prefix, "/admin", "app"), (Kind::Prefix, "/", "app")];
            let router = build_router(&rules, position, None);
            for target in [
                "/%61dmin/secret.txt",
                "//admin/secret.txt",
                "/./admin/secret.txt",
                "/x/../admin/secret.txt",
                "/%2e/admin/secret.txt",
                // The reverse direction: raw `/admin`, canonical `/public`.
                "/admin/../public/x",
            ] {
                assert_eq!(
                    lookup(&router, target),
                    Err(()),
                    "{target:?} at {position:?}"
                );
            }
            for target in ["/admin/secret.txt", "/%2561dmin/secret.txt", "//public/./x"] {
                assert_eq!(
                    lookup(&router, target),
                    Ok(Some("app".to_owned())),
                    "{target:?}"
                );
            }
        }
    }

    /// A host without a catch-all frontend: a spelling that reached no
    /// frontend, or reached one its canonical form leaves, is refused.
    #[test]
    fn a_host_without_a_catch_all_refuses_spellings_that_cross_its_edge() {
        let rules = [(Kind::Prefix, "/api", "api")];
        let router = build_router(&rules, Position::Tree, None);
        assert_eq!(lookup(&router, "/x"), Ok(None));
        assert_eq!(lookup(&router, "//x"), Ok(None));
        assert_eq!(lookup(&router, "/api/./x"), Ok(Some("api".to_owned())));
        assert_eq!(lookup(&router, "//api/x"), Err(()));
        assert_eq!(lookup(&router, "/api/../x"), Err(()));
    }

    /// A `PREFIX` pattern is a byte prefix: its last segment may be partial,
    /// and `/.` (every dotfile) is not the dot segment `/.` of a path. It must
    /// neither take every request of the listener off the fast path nor
    /// collide with `/` in the canonical lookups.
    #[test]
    fn a_partial_dot_segment_prefix_keeps_its_meaning() {
        let open = (Kind::Prefix, "/", "open");
        let dot = (Kind::Prefix, "/.", "dot");
        for rules in [[open, dot], [dot, open]] {
            for position in [Position::Pre, Position::Tree, Position::Post] {
                let router = build_router(&rules, position, None);
                assert_eq!(
                    lookup(&router, "/index.html"),
                    Ok(Some("open".to_owned())),
                    "{rules:?} at {position:?}",
                );
                for target in ["/.git/x", "/.well-known/x"] {
                    let raw = raw_selection(&router, target);
                    if matches!(position, Position::Tree) {
                        assert_eq!(raw.as_deref(), Some("dot"), "the longest prefix wins");
                    }
                    assert_eq!(
                        lookup(&router, target),
                        Ok(raw),
                        "{target:?} with {rules:?} at {position:?}",
                    );
                }
            }
        }
    }

    /// `/a/.` and `/a/..` as `PREFIX` beside an open `/`. Both patterns are
    /// canonical, so a canonical target skips the check: `/a/.x` and `/a/..x`
    /// keep the rule they start with byte for byte. A target whose `.` or
    /// `..` is a whole segment is checked, and its readings leave the pattern
    /// (`/a/./x` reads `/a/x`, `/a/../admin/x` reads `/admin/x`): refused
    /// when the raw target selected the pattern, served when it did not.
    #[test]
    fn partial_segment_prefixes_beside_an_open_root() {
        // `(pattern, target, answer when the pattern outranks `/`)`.
        type Row = (&'static str, &'static str, Result<Option<&'static str>, ()>);
        let table: [Row; 8] = [
            ("/a/.", "/a/.x", Ok(Some("dot"))),
            ("/a/.", "/a/..x", Ok(Some("dot"))),
            ("/a/.", "/a/./x", Err(())),
            ("/a/.", "/a/../admin/x", Err(())),
            ("/a/..", "/a/.x", Ok(Some("open"))),
            ("/a/..", "/a/..x", Ok(Some("dot"))),
            ("/a/..", "/a/./x", Ok(Some("open"))),
            ("/a/..", "/a/../admin/x", Err(())),
        ];
        for (pattern, target, answer) in table {
            let dot = (Kind::Prefix, pattern, "dot");
            let open = (Kind::Prefix, "/", "open");
            let want = answer.map(|cluster| cluster.map(str::to_owned));
            for position in [Position::Pre, Position::Tree, Position::Post] {
                for (rules, dot_outranks) in [
                    ([dot, open], true),
                    // The trie takes the longest prefix whatever the order; a
                    // list takes the first match, so `/` takes everything.
                    ([open, dot], matches!(position, Position::Tree)),
                ] {
                    let router = build_router(&rules, position, None);
                    let expected = if dot_outranks {
                        want.clone()
                    } else {
                        Ok(Some("open".to_owned()))
                    };
                    assert_eq!(
                        lookup(&router, target),
                        expected,
                        "{target:?} with {rules:?} at {position:?}",
                    );
                }
            }
        }
    }

    /// A `PREFIX` pattern is canonical when its complete segments are and its
    /// last, partial one holds no escape to normalize; an `EQUALS` pattern is
    /// a whole path.
    #[test]
    fn which_patterns_take_the_listener_off_the_fast_path() {
        let count = |kind, pattern| {
            build_router(&[(kind, pattern, "rule")], Position::Tree, None)
                .patterns
                .rewritten
        };
        for pattern in [
            "/.",
            "/..",
            "/a/.",
            "/a/..",
            "/.well-known",
            "/a/",
            "/%2F.",
            "/x?/../",
        ] {
            assert_eq!(count(Kind::Prefix, pattern), 0, "PREFIX {pattern:?}");
        }
        for pattern in [
            "/.%67it",
            "/a/./b",
            "/a//b",
            "/%61",
            "/a/./",
            "/%2e%2e/x",
            "/a/..?x",
        ] {
            assert_eq!(count(Kind::Prefix, pattern), 1, "PREFIX {pattern:?}");
        }
        for pattern in ["/.", "/a/..", "/a/./b", "/%61"] {
            assert_eq!(count(Kind::Equals, pattern), 1, "EQUALS {pattern:?}");
        }
    }

    /// A backend that applies part of the canonical form only — decodes
    /// escapes without resolving dot segments, or merges slashes without
    /// resolving them — reads a path the canonical forms do not: the request
    /// is refused when that reading selects another rule.
    #[test]
    fn partial_readings_cross_what_the_canonical_forms_do_not() {
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [
                (Kind::Prefix, "/admin", "admin"),
                (Kind::Prefix, "/", "open"),
            ];
            let router = build_router(&rules, position, None);
            for target in [
                // Escapes decoded only: `/admin/x/../..`, `/admin/../x`.
                "/%61dmin/x/../..",
                "/%61dmin/../x",
                // Slashes merged only: `/admin/../x`.
                "//admin/../x",
            ] {
                assert_eq!(
                    lookup(&router, target),
                    Err(()),
                    "{target:?} at {position:?}"
                );
            }
            for target in ["//x/./y", "/static/./js//app.min.js", "/%61pi/../x"] {
                assert_eq!(
                    lookup(&router, target),
                    Ok(Some("open".to_owned())),
                    "{target:?} at {position:?}",
                );
            }
        }
    }

    /// Two readings that read the target alike are one lookup only while no
    /// pattern tells them apart. `/api/v1/..` decoded only and decoded with
    /// slashes merged is `/api/v1/..` both times, but the pattern `/api//v1`
    /// is `/api//v1` and `/api/v1`: the second lookup selects it.
    #[test]
    fn a_pattern_that_tells_two_readings_apart_keeps_both_lookups() {
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [
                (Kind::Prefix, "/api//v1", "v1"),
                (Kind::Prefix, "/", "open"),
            ];
            let router = build_router(&rules, position, None);
            assert!(
                router
                    .patterns
                    .tells_apart(Reading::Decoded, Reading::SlashesMerged)
            );
            assert!(!router.patterns.tells_apart(A, B));
            assert_eq!(lookup(&router, "/api/v1/.."), Err(()), "at {position:?}");
            assert_eq!(lookup(&router, "/api//v1/x"), Ok(Some("v1".to_owned())));
            assert_eq!(lookup(&router, "/x/../y"), Ok(Some("open".to_owned())));
        }
    }

    /// The divergence check compares whole selections: a method-scoped rule,
    /// a header predicate, a wildcard hostname and a regex hostname are all
    /// read by every lookup of the check.
    #[test]
    fn the_check_reads_methods_headers_and_hostname_patterns() {
        use super::super::{HeaderMatchKind, HeaderPredicate, HeaderRules, NoHeaders};
        let any_method = MethodRule::new(None);
        let open = Route::ClusterId("open".into());
        let protected = Route::ClusterId("protected".into());
        let admin = PathRule::Prefix("/admin".to_owned());
        let root = PathRule::Prefix("/".to_owned());

        // A rule scoped to POST: a GET is served by `/` under every form.
        let mut router = Router::new();
        let post_only = MethodRule::new(Some("POST".to_owned()));
        assert!(router.add_tree_rule(HOST.as_bytes(), &admin, &post_only, &protected));
        assert!(router.add_tree_rule(HOST.as_bytes(), &root, &any_method, &open));
        let get = |target| lookup_as(&router, HOST, target, &Method::Get, &NoHeaders);
        let post = |target| lookup_as(&router, HOST, target, &Method::Post, &NoHeaders);
        assert_eq!(get("/%61dmin/x"), Ok(Some("open".to_owned())));
        assert_eq!(post("/%61dmin/x"), Err(()));
        assert_eq!(post("/admin/x"), Ok(Some("protected".to_owned())));

        // A rule that needs a header: refused only for a request carrying it.
        let mut router = Router::new();
        let headers = HeaderRules::from_config(&[HeaderPredicate {
            name: "X-Role".to_owned(),
            kind: HeaderMatchKind::Exact as i32,
            value: Some("admin".to_owned()),
        }])
        .expect("a valid predicate");
        assert!(router.add_tree_rule_with_headers(
            HOST.as_bytes(),
            &admin,
            &any_method,
            &headers,
            &protected
        ));
        assert!(router.add_tree_rule(HOST.as_bytes(), &root, &any_method, &open));
        struct Role;
        impl RequestHeaders for Role {
            fn header(&self, name: &[u8]) -> Option<&[u8]> {
                name.eq_ignore_ascii_case(b"x-role")
                    .then_some(b"admin".as_slice())
            }
        }
        assert_eq!(
            lookup_as(&router, HOST, "/%61dmin/x", &Method::Get, &NoHeaders),
            Ok(Some("open".to_owned())),
        );
        assert_eq!(
            lookup_as(&router, HOST, "/%61dmin/x", &Method::Get, &Role),
            Err(())
        );

        // A wildcard and a regex hostname.
        for (pattern, host) in [
            (&b"*.example.com"[..], "a.example.com"),
            (&b"/app-[0-9]+/.example.com"[..], "app-7.example.com"),
        ] {
            let mut router = Router::new();
            assert!(router.add_tree_rule(pattern, &admin, &any_method, &protected));
            assert!(router.add_tree_rule(pattern, &root, &any_method, &open));
            let at = |target| lookup_as(&router, host, target, &Method::Get, &NoHeaders);
            for target in ["/%61dmin/x", "//admin/x", "/x/../admin/x", "/%61dmin/../x"] {
                assert_eq!(at(target), Err(()), "{target:?} on {host:?}");
            }
            assert_eq!(at("/admin/x"), Ok(Some("protected".to_owned())));
            assert_eq!(at("//x/./y"), Ok(Some("open".to_owned())));
        }
    }

    /// Add `path` for `hostname` at `position`, for every method, the way a
    /// frontend declared with that hostname is added.
    fn add_at(
        router: &mut Router,
        position: Position,
        hostname: &str,
        path: &PathRule,
        route: &Route,
    ) -> bool {
        let any_method = MethodRule::new(None);
        match position {
            Position::Pre => router.add_pre_rule(&domain(hostname), path, &any_method, route),
            Position::Tree => router.add_tree_rule(hostname.as_bytes(), path, &any_method, route),
            Position::Post => router.add_post_rule(&domain(hostname), path, &any_method, route),
        }
    }

    /// Remove what [`add_at`] added.
    fn remove_at(router: &mut Router, position: Position, hostname: &str, path: &PathRule) -> bool {
        let any_method = MethodRule::new(None);
        match position {
            Position::Pre => router.remove_pre_rule(&domain(hostname), path, &any_method),
            Position::Tree => router.remove_tree_rule(hostname.as_bytes(), path, &any_method),
            Position::Post => router.remove_post_rule(&domain(hostname), path, &any_method),
        }
    }

    fn domain(hostname: &str) -> DomainRule {
        hostname.parse().expect("a valid hostname")
    }

    /// A request in absolute form, `Host: admin.example.com.`, is checked
    /// against the frontends of `admin.example.com` under every reading, as
    /// its raw path is routed: `Router::lookup_with_headers` removes the
    /// trailing dot once, before the raw lookup and the readings alike.
    /// Beside an open `/`, a protected `/admin` and a catch-all `*` the
    /// dotted host used to fall through to, a spelling that crosses into
    /// `/admin` is refused and one that stays under `/` is served, at every
    /// position.
    ///
    /// To SEE THIS RED: hand `refuse_divergent_path` the hostname as
    /// received (`hostname.as_bytes()`) in `Router::lookup_with_headers`:
    /// the readings of the dotted host select the catch-all, and
    /// `/x/../public/x` is refused. Or make `split_absolute_form`
    /// (`lib/src/router/mod.rs`) return `(hostname, HostnameForm::Relative)`
    /// unconditionally: the dotted host reaches the catch-all under every
    /// reading, and `/x/../admin/secret.txt` is served by it.
    #[test]
    fn an_absolute_form_host_is_checked_against_its_own_frontends() {
        use super::super::NoHeaders;
        let admin = PathRule::Prefix("/admin".to_owned());
        let root = PathRule::Prefix("/".to_owned());
        let protected = Route::ClusterId("protected".into());
        let open = Route::ClusterId("open".into());
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let mut router = Router::new();
            // `/admin` first: the pre and post lists answer in declaration
            // order.
            for (path, route) in [(&admin, &protected), (&root, &open)] {
                assert!(
                    add_at(&mut router, position, "admin.example.com", path, route),
                    "{position:?}"
                );
            }
            assert!(router.add_post_rule(
                &DomainRule::Any,
                &root,
                &MethodRule::new(None),
                &Route::ClusterId("catch-all".into()),
            ));
            for authority in [
                "admin.example.com",
                "admin.example.com.",
                "ADMIN.EXAMPLE.COM.",
            ] {
                let at = |target| lookup_as(&router, authority, target, &Method::Get, &NoHeaders);
                let case = format!("{authority} at {position:?}");
                assert_eq!(at("/x/../admin/secret.txt"), Err(()), "{case}");
                assert_eq!(at("/%61dmin/secret.txt"), Err(()), "{case}");
                assert_eq!(
                    at("/admin/secret.txt"),
                    Ok(Some("protected".to_owned())),
                    "{case}"
                );
                assert_eq!(at("/x/../public/x"), Ok(Some("open".to_owned())), "{case}");
            }
        }
    }

    /// A host with one catch-all frontend forwards every spelling.
    #[test]
    fn a_single_catch_all_frontend_serves_every_spelling() {
        let rules = [(Kind::Prefix, "/", "open")];
        let router = build_router(&rules, Position::Tree, None);
        for target in ["//a/./b", "/%61/x", "/a/../../b", "/%2e%2E/", "/x?/../y"] {
            assert_eq!(
                lookup(&router, target),
                Ok(Some("open".to_owned())),
                "{target:?}"
            );
        }
    }

    /// The router matches whatever path it is handed, and a frontend whose
    /// `path` is omitted (`PREFIX ""`) matches a path that does not start with
    /// `/`: `#/../admin/secret.txt`, what kawa leaves of
    /// `GET http://lolcatho.st#/../admin/secret.txt`, is served by the open
    /// frontend beside a protected `/admin`, and no reading applies to it.
    /// That is why the mux refuses such a path before the lookup
    /// ([`is_routable`]).
    #[test]
    fn an_omitted_path_frontend_matches_a_path_without_a_leading_slash() {
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [
                (Kind::Prefix, "/admin", "protected"),
                (Kind::Prefix, "", "open"),
            ];
            let router = build_router(&rules, position, None);
            for target in ["#/../admin/secret.txt", "~/../admin/x", "\u{e1}/../admin/x"] {
                assert!(is_canonical(target.as_bytes()), "{target:?}");
                assert_eq!(
                    lookup(&router, target),
                    Ok(Some("open".to_owned())),
                    "{target:?} at {position:?}"
                );
            }
        }
    }

    /// What [`is_routable`] lets through: a path that starts with `/`, an
    /// empty path, a bare query and the `*` of `OPTIONS *`; nothing else, `*`
    /// under another method included.
    #[test]
    fn only_a_path_that_starts_with_a_slash_is_routable() {
        for (path, method, routable) in [
            ("/", Method::Get, true),
            ("/admin/secret.txt", Method::Get, true),
            ("//admin/secret.txt", Method::Get, true),
            ("", Method::Get, true),
            ("?k=v", Method::Get, true),
            ("?/../admin/secret.txt", Method::Get, true),
            ("*", Method::Options, true),
            ("*", Method::Get, false),
            ("**", Method::Options, false),
            ("*/admin", Method::Options, false),
            ("#/../admin/secret.txt", Method::Get, false),
            ("#/../admin/secret.txt", Method::Options, false),
            ("#", Method::Get, false),
            ("~/../admin/x", Method::Get, false),
            ("\u{e1}/../admin/x", Method::Get, false),
            ("admin/x", Method::Get, false),
        ] {
            assert_eq!(
                is_routable(path.as_bytes(), &method),
                routable,
                "{path:?} under {method:?}"
            );
        }
    }

    /// Escapes of reserved characters and of bytes above 0x7F are opaque to
    /// every reading: `/%40admin/x` and `/%C3%A1rea/x` are canonical and
    /// served by `/`, while Go and Python decode them to `/@admin/x` and
    /// `/área/x`, which the protected frontend would have matched. Today's
    /// answer, pinned: reading those escapes is a separate change, which turns
    /// these rows into refusals.
    #[test]
    fn escapes_of_reserved_and_non_ascii_bytes_stay_opaque() {
        for (protected, decoded, target) in [
            ("/@admin", "/@admin/x", "/%40admin/x"),
            ("/área", "/área/x", "/%C3%A1rea/x"),
        ] {
            let rules = [
                (Kind::Prefix, "/", "open"),
                (Kind::Prefix, protected, "protected"),
            ];
            let router = build_router(&rules, Position::Tree, None);
            assert!(is_canonical(target.as_bytes()), "{target:?}");
            assert_eq!(
                lookup(&router, target),
                Ok(Some("open".to_owned())),
                "{target:?}"
            );
            assert_eq!(
                lookup(&router, decoded),
                Ok(Some("protected".to_owned())),
                "{decoded:?}"
            );
        }
    }

    /// The same rule added twice and removed once leaves nothing counted,
    /// whatever the shape of its hostname and in the pre and post lists too:
    /// the second add is a duplicate refused before anything is counted, so
    /// the listener is back on the fast path.
    #[test]
    fn a_rule_added_twice_and_removed_once_is_not_counted() {
        let any_method = MethodRule::new(None);
        let route = Route::ClusterId("protected".into());
        let encoded = PathRule::Prefix("/%61dmin".to_owned());
        for hostname in [
            "lolcatho.st",
            "*.lolcatho.st",
            "/app-[0-9]+/.lolcatho.st",
            "/test[0-9]/.lolcatho.st",
        ] {
            let mut router = Router::new();
            let first = router.add_tree_rule(hostname.as_bytes(), &encoded, &any_method, &route);
            let second = router.add_tree_rule(hostname.as_bytes(), &encoded, &any_method, &route);
            assert!(first, "{hostname}");
            assert!(!second, "{hostname}: the same rule was added twice");
            assert!(router.patterns.any_rewritten(), "{hostname}");
            assert!(
                router.remove_tree_rule(hostname.as_bytes(), &encoded, &any_method),
                "{hostname}"
            );
            assert!(
                !router.patterns.any_rewritten(),
                "{hostname}: still off the fast path after one remove"
            );
        }
        for position in [Position::Pre, Position::Post] {
            let mut router = Router::new();
            let add = |router: &mut Router| match position {
                Position::Pre => {
                    router.add_pre_rule(&DomainRule::Any, &encoded, &any_method, &route)
                }
                _ => router.add_post_rule(&DomainRule::Any, &encoded, &any_method, &route),
            };
            assert!(add(&mut router), "{position:?}");
            assert!(
                !add(&mut router),
                "{position:?}: the same rule was added twice"
            );
            assert!(router.patterns.any_rewritten(), "{position:?}");
            let removed = match position {
                Position::Pre => router.remove_pre_rule(&DomainRule::Any, &encoded, &any_method),
                _ => router.remove_post_rule(&DomainRule::Any, &encoded, &any_method),
            };
            assert!(removed, "{position:?}");
            assert!(
                !router.patterns.any_rewritten(),
                "{position:?}: still off the fast path after one remove"
            );
        }
    }

    /// `admin.example.com` and `admin.example.com.` are two frontends, so a
    /// rewritten pattern declared under both is two rules, counted twice:
    /// on one trie leaf, which records the declared spelling, and in the pre
    /// and post lists, whose identity holds it. Removing one twin, once or
    /// twice, uncounts it alone: the listener stays on the check while the
    /// other is installed and refuses the canonical spelling of its pattern,
    /// and leaves it once both are gone.
    ///
    /// To SEE THIS RED: in `Router::remove_tree_rule_with_headers`
    /// (`lib/src/router/mod.rs`), uncount every rule the `retain` sees with
    /// the removed path, method and headers, whatever its form: the count
    /// reads 0 with the kept twin installed, and `/admin/x` is served by `/`.
    #[test]
    fn twins_of_a_rewritten_pattern_are_counted_and_removed_one_by_one() {
        use super::super::NoHeaders;
        let encoded = PathRule::Prefix("/%61dmin".to_owned());
        let root = PathRule::Prefix("/".to_owned());
        let protected = Route::ClusterId("protected".into());
        let open = Route::ClusterId("open".into());
        for position in [Position::Pre, Position::Tree, Position::Post] {
            for (kept, removed) in [
                ("admin.example.com", "admin.example.com."),
                ("admin.example.com.", "admin.example.com"),
            ] {
                let case = format!("{position:?}, kept {kept}");
                let mut router = Router::new();
                for hostname in [kept, removed] {
                    assert!(
                        add_at(&mut router, position, hostname, &encoded, &protected),
                        "{case}: {hostname}"
                    );
                    assert!(
                        !add_at(&mut router, position, hostname, &encoded, &protected),
                        "{case}: {hostname} added twice"
                    );
                }
                assert!(add_at(&mut router, position, kept, &root, &open), "{case}");
                assert_eq!(router.patterns.rewritten, 2, "{case}");

                assert!(
                    remove_at(&mut router, position, removed, &encoded),
                    "{case}"
                );
                assert_eq!(router.patterns.rewritten, 1, "{case}: {kept} stays");
                // Removing it again finds nothing, here or on its twin.
                let _ = remove_at(&mut router, position, removed, &encoded);
                assert_eq!(router.patterns.rewritten, 1, "{case}: {kept} stays");
                for authority in ["admin.example.com", "admin.example.com."] {
                    let at =
                        |target| lookup_as(&router, authority, target, &Method::Get, &NoHeaders);
                    assert_eq!(at("/admin/x"), Err(()), "{case}: {authority}");
                    assert_eq!(
                        at("/%61dmin/x"),
                        Ok(Some("protected".to_owned())),
                        "{case}: {authority}"
                    );
                }

                assert!(remove_at(&mut router, position, kept, &encoded), "{case}");
                assert_eq!(router.patterns.rewritten, 0, "{case}");
                for authority in ["admin.example.com", "admin.example.com."] {
                    assert_eq!(
                        lookup_as(&router, authority, "/admin/x", &Method::Get, &NoHeaders),
                        Ok(Some("open".to_owned())),
                        "{case}: {authority}"
                    );
                }
            }
        }
    }

    /// A rule declared with the dot yields to its twin declared without it
    /// under each reading as that twin is read: beside a protected
    /// `admin.example.com` on `/%61dmin` and an open `admin.example.com.` on
    /// `/`, the canonical `/admin/x` is refused, as
    /// `a_non_canonical_pattern_does_not_fail_open` refuses it without twins,
    /// in either declaration order and at every position.
    ///
    /// To SEE THIS RED: compare the twin's pattern as configured in
    /// `DomainRule::yields_to_relative_twin` (`lib/src/router/mod.rs`),
    /// `p.matches(path)`: with the dotted rule declared first in the pre or
    /// post list, `/admin/x` is served by it under every reading.
    #[test]
    fn a_dotted_twin_yields_under_each_reading_as_its_twin_is_read() {
        use super::super::NoHeaders;
        let encoded = PathRule::Prefix("/%61dmin".to_owned());
        let root = PathRule::Prefix("/".to_owned());
        let protected = Route::ClusterId("protected".into());
        let open = Route::ClusterId("open".into());
        let relative = ("admin.example.com", &encoded, &protected);
        let absolute = ("admin.example.com.", &root, &open);
        for position in [Position::Pre, Position::Tree, Position::Post] {
            for order in [[relative, absolute], [absolute, relative]] {
                let case = format!("{position:?}, {} first", order[0].0);
                let mut router = Router::new();
                for (hostname, path, route) in order {
                    assert!(
                        add_at(&mut router, position, hostname, path, route),
                        "{case}"
                    );
                }
                for authority in ["admin.example.com", "admin.example.com."] {
                    let at =
                        |target| lookup_as(&router, authority, target, &Method::Get, &NoHeaders);
                    assert_eq!(at("/admin/x"), Err(()), "{case}: {authority}");
                    assert_eq!(
                        at("/%61dmin/x"),
                        Ok(Some("protected".to_owned())),
                        "{case}: {authority}"
                    );
                    assert_eq!(at("/b"), Ok(Some("open".to_owned())), "{case}: {authority}");
                }
            }
        }
    }

    /// Adding a rule that a reading rewrites warns once, with the kind and
    /// length of its pattern and never its bytes: every request of the
    /// listener runs the check from then on. A canonical rule says nothing.
    #[test]
    fn a_rewritten_pattern_warns_when_it_is_added() {
        const SENTINEL: &str = "REWRITTEN_PATTERN_SENTINEL";
        let pattern = format!("/%61dmin/{SENTINEL}");
        let bytes = pattern.len();
        let output = crate::capture_test_logs(move || {
            let mut router = Router::new();
            let any_method = MethodRule::new(None);
            let route = Route::ClusterId("protected".into());
            let canonical = PathRule::Prefix(format!("/admin/{SENTINEL}"));
            let rewritten = PathRule::Prefix(pattern);
            assert!(router.add_tree_rule(HOST.as_bytes(), &canonical, &any_method, &route));
            assert!(router.add_tree_rule(HOST.as_bytes(), &rewritten, &any_method, &route));
        });
        assert!(
            !output.contains(SENTINEL),
            "the warning leaked the pattern: {output}"
        );
        assert_eq!(
            output.matches("path divergence check").count(),
            1,
            "one warning, for the rewritten rule only: {output}"
        );
        assert!(output.contains(&format!("path_bytes={bytes}")), "{output}");
        assert!(output.contains("path_kind=prefix"), "{output}");
    }
}
