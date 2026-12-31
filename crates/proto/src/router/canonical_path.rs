//! The canonical form of a request path, the readings a backend may apply
//! to it ([`kawa::path`]), and the router's divergence check.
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
//! bytes a backend receives are unchanged. When the raw target selects a rule
//! and some reading would change it, the router looks the request up again
//! under every reading of the target — a [`Decoding`] of its escapes followed
//! by a [`Reading`] of its segments: its canonical forms, the partial
//! normalizations a backend may apply instead, the same after a backend
//! decodes more escapes than the canonical form does, and the same once a
//! WHATWG URL parser has read its separators and dot segments ([`Stage`]) —
//! and refuses the request when any of them selects another rule than the
//! raw target, no rule at all included ([`RouterError::PathDivergence`],
//! answered 400). A raw target that selects no rule is answered 404 and never
//! forwarded, so no reading of it reaches a backend and it is not checked.
//! Every request therefore gets either the route it got before, or a 400.
//! Forwarding a canonical form
//! instead, or refusing every non-canonical target, would break legitimate
//! clients on every host with one frontend (a `//` from string concatenation,
//! an object-store key holding `/./` or `%2F`, a signed URL); routing on the
//! canonical form while forwarding the raw one would open the reverse bypass,
//! a protected `/admin/../public/x` served literally by a backend that does not
//! normalize.
//!
//! # The readings
//!
//! [`kawa::path`] defines them, with the canonical form they start from. A
//! target that does not start with `/` has none. The mux refuses any such
//! target but `*`, an empty one and a bare query first
//! ([`kawa::target::is_routable`]), and
//! [`Router::lookup_with_headers`] looks a target that starts with `?`
//! (`http://h?x` hands the router `?x`) up as `/` followed by it, the path RFC
//! 3986 §6.2.3 reads. The query is carried through every reading unchanged, so
//! `EQUALS` and `REGEX` rules, which read it, keep their meaning.
//!
//! No reading drops an authority. A backend that reads `//a/admin/s` or
//! `/%2Fa/admin/s` as `/admin/s`, `a` being an authority to it, is not covered:
//! such a target is refused only when a reading of it selects another rule than
//! the target itself, as `//admin/s` does once its slashes are merged on a host
//! whose `/` frontend routes it (on a host without one, it is answered 404).
//!
//! # Cost
//!
//! A target the raw lookup routes nowhere costs that lookup alone: it is
//! answered 404 whatever its readings select, so a request for a host the
//! listener does not serve, or for a path no frontend of a host covers, pays
//! nothing for the check, however long and irregular its target. An HTTP/2
//! client can resend a long target for a few bytes through its HPACK table, so
//! this keeps such requests from costing the worker up to
//! [`MAX_CHECK_LOOKUPS`] lookups each for nothing it serves. A routed target
//! pays what follows, whoever sends it.
//!
//! A routed target every reading leaves unchanged ([`is_stable`]) costs one
//! scan, the scan of the canonical form with `\` among the bytes it stops on.
//! Any other routed target is looked up once per form it has not already been
//! looked up under, at most [`MAX_CHECK_LOOKUPS`] times, 34: five readings
//! after each of four decodings as sent, and fourteen forms at
//! [`Stage::UrlPath`] when it runs, where the two decodings that write no
//! separator leave two distinct readings each instead of five. A decoding that
//! decodes nothing in the target that the decoding before it keeps, and that
//! reads no installed pattern differently, is skipped before its forms are
//! computed, so a target holding no escape of a reserved or non-ASCII byte and
//! no `\` takes the lookups and allocations of the canonical form alone. A
//! target holding `%20` or `%C3%A9` takes one lookup more, its readings after
//! [`Decoding::Escapes`] being read alike ([`read_alike`]): a backend that
//! decodes it serves a path another pattern may claim.
//! `crates/lib/benches/router_lookup.rs` measures each case.
//!
//! # Configured patterns
//!
//! A `PREFIX` or `EQUALS` pattern keeps its configured bytes for the raw
//! match, for the state key and for removal. In each lookup of the check it is
//! read under the same decoding and reading as the request, at the same
//! stage, through a form computed once when its rule is added
//! ([`PatternForms`]). An `EQUALS` pattern is a whole path and is read as a
//! target. A `PREFIX` pattern is a byte prefix
//! whose last segment may be partial: it is decoded first, then its complete
//! segments, up to and including the last `/` of the decoded pattern, get
//! the whole reading, and the partial last one is kept as decoded, so `/.`
//! (every dotfile) and `/a/..` stay as written while `/a/./` reads `/a/`,
//! `/.%67it` reads `/.git` and `/a%2F..%2F` reads `/` once `%2F` is
//! decoded. A `PREFIX` pattern holding a `?` or `#` has a complete path span
//! and is read as a target.
//!
//! While a router holds a pattern some reading rewrites (`/%61dmin`, `/a//b`,
//! `/.%67it`, `/%40admin`, `/a%2Fb`, `/a\b`), every routed request of that
//! listener runs the check, stable targets included: otherwise `/admin/x`,
//! stable, would keep reaching the `/` frontend that the operator meant
//! `/%61dmin` to shadow. While it holds one [`Stage::UrlPath`] reads
//! differently from the target as sent (`/a\b`, `/a/../b`), that stage runs for
//! every request the check runs for. A `REGEX` or `REGEX_PATH` pattern is
//! matched as written in every lookup.

use std::borrow::Cow;

use kawa::path::{
    Decoding, Reading, Stage, decodings_that_read, is_stable, read_alike, read_at, read_prefix,
    stage_reads, url_form, url_pattern,
};

use super::{PathRule, RequestHeaders, Router, RouterError, pattern_trie::InlineTrieMatches};
use crate::protocol::http::parser::Method;

/// The lookups of one stage: one per reading after each decoding.
const STAGE_SLOTS: usize = Decoding::ALL.len() * Reading::ALL.len();

/// The index of `(stage, decoding, reading)`, in the order the divergence
/// check runs them.
fn slot(stage: Stage, decoding: Decoding, reading: Reading) -> usize {
    stage.index() * STAGE_SLOTS + decoding.index() * Reading::ALL.len() + reading.index()
}

/// The `(stage, decoding, reading)` at `slot`.
fn unslot(slot: usize) -> (Stage, Decoding, Reading) {
    let within = slot % STAGE_SLOTS;
    (
        Stage::ALL[slot / STAGE_SLOTS],
        Decoding::ALL[within / Reading::ALL.len()],
        Reading::ALL[within % Reading::ALL.len()],
    )
}

/// The lookups of every stage, one per reading after each decoding: the
/// slots a form of the target, and of a pattern, is looked up at.
const SLOTS: usize = Stage::ALL.len() * STAGE_SLOTS;

/// The decodings that write no separator, [`Decoding::Unreserved`] and
/// [`Decoding::Escapes`]: at [`Stage::UrlPath`], each leaves two distinct
/// readings of a target instead of five.
const DECODINGS_WRITING_NO_SEPARATOR: usize = 2;

/// The most lookups the divergence check adds to one request, beside the raw
/// one: 34. Twenty at [`Stage::AsSent`], five readings after each of four
/// decodings, and fourteen at [`Stage::UrlPath`]: what that stage leaves
/// holds no dot segment, the target and every pattern alike, so after each
/// of the two decodings that write no separator the two canonical forms read
/// it as merging slashes does and removing dot segments as decoding does, two
/// lookups instead of five; five after each of the two decodings that write
/// `/`. A lookup whose form an earlier one already had is skipped unless an
/// installed pattern tells the two apart, and [`Stage::UrlPath`] runs only
/// for the targets [`stage_reads`] names, or while a rule of the listener
/// holds a pattern it rewrites: any other target is looked up at most twenty
/// times.
///
/// The tests hold each term: `table_of_partial_readings` counts the
/// decodings that write no separator from [`Decoding::writes`] and reaches
/// the bound with one target, and `stage_forms_match_the_reference` and
/// `pattern_forms_match_the_reference` check, on every target and pattern
/// they enumerate, that the stage leaves two readings after those decodings.
pub const MAX_CHECK_LOOKUPS: usize = STAGE_SLOTS
    + DECODINGS_WRITING_NO_SEPARATOR * 2
    + (Decoding::ALL.len() - DECODINGS_WRITING_NO_SEPARATOR) * Reading::ALL.len();

/// The readings of one installed `PREFIX`, `EQUALS` or `EQUALS_PATH` pattern, computed when
/// its rule is added and dropped with it. It holds nothing for a pattern every
/// reading leaves as configured, which is every stable one and every `REGEX`
/// or `REGEX_PATH` pattern, so most rules carry no allocation.
#[derive(Clone, Debug, Default)]
pub struct PatternForms(Option<Box<Forms>>);

/// The forms of a pattern some reading rewrites.
#[derive(Clone, Debug)]
struct Forms {
    /// The pattern under each `(stage, decoding, reading)`, at its [`slot`].
    read: [Box<[u8]>; SLOTS],
    /// Per stage and decoding, at `stage * Decoding::ALL.len() + decoding`:
    /// whether some reading after it reads the pattern differently than after
    /// the decoding before it, or, for [`Decoding::Unreserved`], than as
    /// configured.
    deepened: [bool; Stage::ALL.len() * Decoding::ALL.len()],
    /// Whether [`Stage::UrlPath`] reads the pattern differently from
    /// [`Stage::AsSent`] under some reading after some decoding: a pattern
    /// holding a `\` or a dot segment.
    staged: bool,
}

impl PatternForms {
    pub(super) fn of(rule: &PathRule) -> Self {
        let (pattern, prefix) = match rule {
            PathRule::Prefix(pattern) => (pattern.as_bytes(), true),
            PathRule::Equals(pattern) | PathRule::EqualsPath(pattern) => {
                (pattern.as_bytes(), false)
            }
            PathRule::Regex(_) | PathRule::RegexPath(_) => return Self::default(),
        };
        // No reading changes a stable path, read as a target or as a prefix:
        // its complete segments are canonical, and neither they nor its last
        // segment hold an escape or a `\` to read. A dot segment makes a path
        // not canonical, so no stage changes it either.
        if is_stable(pattern) {
            return Self::default();
        }
        let url = url_pattern(pattern, prefix);
        let read: [Box<[u8]>; SLOTS] = std::array::from_fn(|at| {
            let (stage, decoding, reading) = unslot(at);
            let staged: &[u8] = match stage {
                Stage::AsSent => pattern,
                Stage::UrlPath => &url,
            };
            let form = if prefix {
                read_prefix(staged, decoding, reading)
            } else {
                read_at(staged, decoding, reading)
            };
            form.into_owned().into_boxed_slice()
        });
        let deepened = std::array::from_fn(|at| {
            let stage = Stage::ALL[at / Decoding::ALL.len()];
            let level = at % Decoding::ALL.len();
            Reading::ALL.into_iter().any(|reading| {
                let form = &*read[slot(stage, Decoding::ALL[level], reading)];
                match level.checked_sub(1) {
                    None => form != pattern,
                    Some(before) => form != &*read[slot(stage, Decoding::ALL[before], reading)],
                }
            })
        });
        let staged = (0..STAGE_SLOTS).any(|at| read[at] != read[at + STAGE_SLOTS]);
        if deepened.iter().any(|&deepened| deepened) {
            Self(Some(Box::new(Forms {
                read,
                deepened,
                staged,
            })))
        } else {
            debug_assert!(read.iter().all(|form| **form == *pattern));
            Self::default()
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

    /// The pattern under `reading` after `decoding` at `stage`; `None` when
    /// it reads as configured.
    fn under(&self, stage: Stage, decoding: Decoding, reading: Reading) -> Option<&[u8]> {
        self.0
            .as_ref()
            .map(|forms| &*forms.read[slot(stage, decoding, reading)])
    }
}

/// What the installed patterns ask of the divergence check, kept by the
/// router's add and remove methods from each rule's [`PatternForms`].
#[derive(Clone, Debug)]
pub(super) struct PatternCensus {
    /// How many installed rules carry a pattern some reading rewrites. While
    /// it is not zero, every request of the listener runs the check.
    rewritten: usize,
    /// Per stage and decoding, how many installed rules carry a pattern that
    /// decoding reads differently from the decoding before it
    /// ([`Forms::deepened`]). A decoding that reads the target as the one
    /// before it does is skipped only when this is zero.
    deepened: [usize; Stage::ALL.len() * Decoding::ALL.len()],
    /// How many installed rules carry a pattern [`Stage::UrlPath`] reads
    /// differently from [`Stage::AsSent`] ([`Forms::staged`]). While it is
    /// not zero, the check runs [`Stage::UrlPath`] for every target it runs
    /// for.
    staged: usize,
    /// For each pair of pattern slots, how many installed rules carry a
    /// pattern the two read differently. A reading whose form of the target
    /// repeats an earlier one's is skipped only when no pattern tells them
    /// apart. Boxed: 12.8 kB, in every router.
    told_apart: Box<[[usize; SLOTS]; SLOTS]>,
}

impl Default for PatternCensus {
    fn default() -> Self {
        Self {
            rewritten: 0,
            deepened: [0; Stage::ALL.len() * Decoding::ALL.len()],
            staged: 0,
            told_apart: Box::new([[0; SLOTS]; SLOTS]),
        }
    }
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
        if all.staged {
            step(&mut self.staged);
        }
        for (counter, &deepened) in self.deepened.iter_mut().zip(all.deepened.iter()) {
            if deepened {
                step(counter);
            }
        }
        for (row, left) in self.told_apart.iter_mut().zip(all.read.iter()) {
            for (counter, right) in row.iter_mut().zip(all.read.iter()) {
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

    /// Whether some installed pattern is read differently after `decoding`
    /// than after the decoding before it, at `stage`.
    fn deepened_by(&self, stage: Stage, decoding: Decoding) -> bool {
        self.deepened[stage.index() * Decoding::ALL.len() + decoding.index()] > 0
    }

    /// Whether some installed pattern is read differently at
    /// [`Stage::UrlPath`] than at [`Stage::AsSent`].
    fn any_staged(&self) -> bool {
        self.staged > 0
    }

    /// Whether some installed pattern is read differently at the two slots.
    fn tells_slots_apart(&self, left: usize, right: usize) -> bool {
        self.told_apart[left][right] > 0
    }
}

impl PathRule {
    /// `matches`, with a `PREFIX`, `EQUALS` or `EQUALS_PATH` pattern read
    /// under `reading` after `decoding` at `stage` through its precomputed
    /// `forms`. A `REGEX` or `REGEX_PATH` pattern is matched as written, and
    /// records its timing sample, in every lookup.
    pub(super) fn matches_read(
        &self,
        forms: &PatternForms,
        path: &[u8],
        stage: Stage,
        decoding: Decoding,
        reading: Reading,
    ) -> super::PathRuleResult {
        match (self, forms.under(stage, decoding, reading)) {
            (PathRule::Prefix(_), Some(form)) => super::match_prefix(form, path),
            (PathRule::Equals(_), Some(form)) => super::match_equals(form, path),
            // The query of a target is carried through every reading
            // unchanged, so the read path still ends at the first `?`.
            (PathRule::EqualsPath(_), Some(form)) => {
                super::match_equals(form, super::split_query(path).0)
            }
            _ => self.matches(path),
        }
    }
}

// The lookups the divergence check made on this thread, for the tests that
// hold its cost.
#[cfg(test)]
thread_local! {
    static CHECK_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Router {
    /// Refuse the request when a reading of `path` selects another rule than
    /// `path` itself (`raw`, the rule the raw lookup selected), or no rule.
    ///
    /// Only called for a target that selects a rule: one that selects none
    /// is answered 404 without being forwarded, so no reading of it can reach
    /// a backend (`Router::lookup_with_headers`).
    ///
    /// [`Stage::UrlPath`] runs for the targets [`stage_reads`] names, and for
    /// every target while an installed pattern is read differently there.
    /// Within a stage, a decoding that reads neither the target as the stage
    /// leaves it nor any installed pattern differently from the decoding
    /// before it is skipped: each of its lookups would repeat one already
    /// made, or the raw one.
    /// After a decoding every reading of which reads the target alike
    /// ([`read_alike`]), the form is computed once and its lookup is not
    /// repeated, unless an installed pattern tells two of those readings
    /// apart.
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
        raw: &PathRule,
    ) -> Result<(), RouterError> {
        debug_assert!(
            self.patterns.any_rewritten() || !is_stable(path),
            "the check runs for an unstable target or a rewritten pattern",
        );
        // The target as each stage leaves it, `None` for a stage that does
        // not run.
        let staged = Stage::ALL.map(|stage| match stage {
            Stage::AsSent => Some(Cow::Borrowed(path)),
            Stage::UrlPath => (path.first() == Some(&b'/')
                && (stage_reads(path, stage) || self.patterns.any_staged()))
            .then(|| url_form(path))
            .map(|form| {
                if form == path {
                    Cow::Borrowed(path)
                } else {
                    Cow::Owned(form)
                }
            }),
        });
        let runs = Stage::ALL.map(|stage| {
            let Some(target) = &staged[stage.index()] else {
                return [false; Decoding::ALL.len()];
            };
            let mut read_in_target = decodings_that_read(target);
            // A stage that changed the target is looked up under the
            // canonical form of what it left, canonical or not.
            read_in_target[Decoding::Unreserved.index()] |= **target != *path;
            Decoding::ALL.map(|decoding| {
                read_in_target[decoding.index()] || self.patterns.deepened_by(stage, decoding)
            })
        });
        // The form every reading after a decoding reads alike, computed once
        // for the five: `/files/my%20file.txt` after `Escapes`.
        let alike = Stage::ALL.map(|stage| {
            Decoding::ALL.map(|decoding| match &staged[stage.index()] {
                Some(target) if runs[stage.index()][decoding.index()] => {
                    read_alike(target, decoding)
                }
                _ => None,
            })
        });
        let mut looked_up: [Option<(usize, Cow<'_, [u8]>)>; SLOTS] = std::array::from_fn(|_| None);
        let mut lookups = 0;
        for stage in Stage::ALL {
            let Some(target) = &staged[stage.index()] else {
                continue;
            };
            for decoding in Decoding::ALL {
                if !runs[stage.index()][decoding.index()] {
                    continue;
                }
                for reading in Reading::ALL {
                    let at = slot(stage, decoding, reading);
                    let form = match &alike[stage.index()][decoding.index()] {
                        Some(form) => Cow::Borrowed(&**form),
                        None => read_at(target, decoding, reading),
                    };
                    // The same form of the target, and no installed pattern
                    // the two slots read differently: the lookup would
                    // repeat that one.
                    if looked_up[..at]
                        .iter()
                        .flatten()
                        .any(|(earlier, earlier_form)| {
                            *earlier_form == form && !self.patterns.tells_slots_apart(*earlier, at)
                        })
                    {
                        continue;
                    }
                    lookups += 1;
                    #[cfg(test)]
                    CHECK_LOOKUPS.with(|count| count.set(count.get() + 1));
                    let selected = self
                        .select(
                            hostname,
                            &form,
                            method,
                            headers,
                            super::Patterns::Read(stage, decoding, reading),
                            &mut InlineTrieMatches::new(),
                        )
                        .map(|selected| selected.rule());
                    if !selected.is_some_and(|rule| std::ptr::eq(rule, raw)) {
                        return Err(RouterError::PathDivergence {
                            method: method.to_owned(),
                            host_bytes: hostname.len(),
                            path_bytes: path.len(),
                        });
                    }
                    looked_up[at] = Some((at, form));
                }
            }
        }
        debug_assert!(
            (1..=MAX_CHECK_LOOKUPS).contains(&lookups),
            "the check runs between one lookup and the bound",
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use kawa::path::is_canonical;

    use super::*;
    use crate::router::{DomainRule, MethodRule, Route, anchored_regex};

    const A: Reading = Reading::AfterSlashMerge;
    const B: Reading = Reading::BeforeSlashMerge;
    const PARTIAL: [Reading; 3] = [
        Reading::Decoded,
        Reading::SlashesMerged,
        Reading::DotSegmentsRemoved,
    ];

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
                    String::from_utf8_lossy(&read_at(
                        target.as_bytes(),
                        Decoding::Unreserved,
                        reading
                    )),
                    expected,
                    "{target:?} under {reading:?}",
                );
            }
        }
        // The terms of the bound: the decodings that write no separator, the
        // first ones, which `stage_forms_match_the_reference` and
        // `pattern_forms_match_the_reference` read at `UrlPath`.
        let writing_no_separator: Vec<Decoding> = Decoding::ALL
            .into_iter()
            .filter(|decoding| {
                decoding.writes(b'/').is_none()
                    && decoding.writes(b'\\').is_none()
                    && !decoding.reads_backslash()
            })
            .collect();
        assert_eq!(
            writing_no_separator,
            Decoding::ALL[..DECODINGS_WRITING_NO_SEPARATOR]
        );
        assert_eq!(
            writing_no_separator,
            [Decoding::Unreserved, Decoding::Escapes]
        );
        // One target reaching the bound: twenty distinct forms at `AsSent`
        // and fourteen at `UrlPath`, none repeating another.
        let target = EVERY_LOOKUP_DISTINCT.as_bytes();
        assert_eq!(decodings_that_read(target), [true; 4]);
        assert!(
            Stage::ALL
                .into_iter()
                .all(|stage| stage_reads(target, stage))
        );
        let mut forms: Vec<Vec<u8>> = Vec::new();
        for at in 0..SLOTS {
            let (stage, decoding, reading) = unslot(at);
            assert_eq!(
                slot(stage, decoding, reading),
                at,
                "{stage:?} {decoding:?} {reading:?}"
            );
            let staged = match stage {
                Stage::AsSent => target.to_owned(),
                Stage::UrlPath => url_form(target),
            };
            let form = read_at(&staged, decoding, reading).into_owned();
            if !forms.contains(&form) {
                forms.push(form);
            }
        }
        assert_eq!(forms.len(), MAX_CHECK_LOOKUPS);
        assert_eq!(MAX_CHECK_LOOKUPS, 34);
        for (index, reading) in Reading::ALL.into_iter().enumerate() {
            assert_eq!(reading.index(), index, "{reading:?} indexes the tables");
        }
        for (index, decoding) in Decoding::ALL.into_iter().enumerate() {
            assert_eq!(decoding.index(), index, "{decoding:?} indexes the tables");
        }
        for (index, stage) in Stage::ALL.into_iter().enumerate() {
            assert_eq!(stage.index(), index, "{stage:?} indexes the tables");
        }
    }

    /// A target with [`MAX_CHECK_LOOKUPS`] distinct forms, each of which
    /// selects the rule the raw target selects on the route table of
    /// [`a_lookup_allocates_what_the_raw_lookup_did`]: the most the check can
    /// cost. `crates/lib/benches/router_lookup.rs` measures it too.
    const EVERY_LOOKUP_DISTINCT: &str =
        "/\\h/%61//../b//./c/%40/q%2Fq/../x%2F%2F..%2Fy/z%5C%5C..%5Cw";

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

    /// What a backend decoding as `decoding` writes for an escape of `value`,
    /// restated from the documentation of [`Decoding`]; `None` keeps the
    /// escape.
    fn reference_writes(value: u8, decoding: Decoding) -> Option<u8> {
        let depth = match decoding {
            Decoding::Unreserved => 0,
            Decoding::Escapes => 1,
            Decoding::EncodedSlash => 2,
            Decoding::Backslash => 3,
        };
        match value {
            _ if value.is_ascii_alphanumeric() || b"-._~".contains(&value) => Some(value),
            0x00 | b'%' | b'?' | b'#' => None,
            b'/' => (depth >= 2).then_some(b'/'),
            b'\\' => (depth >= 3).then_some(b'/'),
            _ => (depth >= 1).then_some(value),
        }
    }

    /// The escapes of a span as `decoding` reads them, restated
    /// independently of the implementation: a list of units instead of byte
    /// offsets. Under [`Decoding::Unreserved`] this is step 1 of the
    /// canonical form.
    fn reference_decode(span: &[u8], decoding: Decoding) -> Vec<u8> {
        let hex = |at: usize| span.get(at).and_then(|&byte| char::from(byte).to_digit(16));
        let mut units: Vec<Unit> = Vec::new();
        let mut at = 0;
        while at < span.len() {
            let (Some(high), Some(low), b'%') = (hex(at + 1), hex(at + 2), span[at]) else {
                units.push(Unit::Byte(match span[at] {
                    b'\\' if decoding == Decoding::Backslash => b'/',
                    other => other,
                }));
                at += 1;
                continue;
            };
            let value = (high * 16 + low) as u8;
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
            units.push(match reference_writes(value, decoding) {
                Some(byte) if !completes => Unit::Byte(byte),
                _ => Unit::Escape(value),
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

    /// A target as `reading` reads it after `decoding`, restated
    /// independently of the implementation.
    fn reference(target: &[u8], decoding: Decoding, reading: Reading) -> Vec<u8> {
        if target.first() != Some(&b'/') {
            return target.to_owned();
        }
        let end = target
            .iter()
            .position(|&byte| byte == b'?' || byte == b'#')
            .unwrap_or(target.len());
        let (span, rest) = target.split_at(end);
        let mut form = reference_segments(reference_decode(span, decoding), reading);
        form.extend_from_slice(rest);
        form
    }

    /// A `PREFIX` pattern as `reading` reads it after `decoding`, restated:
    /// its segments are the decoded pattern cut at every `/`; every one but
    /// the last is complete and read, the last one may be cut short by the
    /// prefix and is kept as decoded. A pattern with a `?` or `#` ends its
    /// path span, so its last segment is complete.
    fn reference_prefix(pattern: &[u8], decoding: Decoding, reading: Reading) -> Vec<u8> {
        if pattern.first() != Some(&b'/')
            || pattern.iter().any(|&byte| byte == b'?' || byte == b'#')
        {
            return reference(pattern, decoding, reading);
        }
        let decoded = reference_decode(pattern, decoding);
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

    /// `target` as `stage` leaves it, restated with [`pipeline::whatwg`],
    /// which parses a path as Node's `URL` does: [`Stage::UrlPath`] parses
    /// the path alone. `None` for a stage that reads nothing in the target,
    /// one that is not an origin-form path.
    fn reference_stage(target: &[u8], stage: Stage) -> Option<Vec<u8>> {
        if stage == Stage::AsSent {
            return Some(target.to_owned());
        }
        if target.first() != Some(&b'/') {
            return None;
        }
        let end = target
            .iter()
            .position(|&byte| byte == b'?' || byte == b'#')
            .unwrap_or(target.len());
        let (span, rest) = target.split_at(end);
        let mut form = pipeline::whatwg(span);
        form.extend_from_slice(rest);
        Some(form)
    }

    /// A `PREFIX` (`prefix`) or `EQUALS` pattern as `reading` reads it after
    /// `decoding` at `stage`, restated: past [`Stage::AsSent`], an `EQUALS`
    /// pattern is first parsed as a target is, and a `PREFIX` one up to its
    /// last separator, the partial segment after it kept as written.
    fn reference_pattern(
        pattern: &[u8],
        prefix: bool,
        stage: Stage,
        decoding: Decoding,
        reading: Reading,
    ) -> Vec<u8> {
        let staged = if stage == Stage::AsSent || pattern.first() != Some(&b'/') {
            pattern.to_owned()
        } else if prefix && !pattern.iter().any(|&byte| byte == b'?' || byte == b'#') {
            let cut = pattern
                .iter()
                .rposition(|byte| matches!(byte, b'/' | b'\\'))
                .expect("a leading `/`")
                + 1;
            let mut form = pipeline::whatwg(&pattern[..cut]);
            form.extend_from_slice(&pattern[cut..]);
            form
        } else {
            reference_stage(pattern, Stage::UrlPath).expect("a path")
        };
        if prefix {
            reference_prefix(&staged, decoding, reading)
        } else {
            reference(&staged, decoding, reading)
        }
    }

    /// The stages the check runs for `target`, restated from
    /// [`stage_reads`]: every target at [`Stage::AsSent`]; an origin-form
    /// one at [`Stage::UrlPath`] when it holds a `\`, a dot segment beside
    /// an escaped `/` or `\`, or when `staged`, a rule installed beside it
    /// holds a pattern that stage reads differently.
    fn reference_runs(target: &[u8], staged: bool) -> [bool; Stage::ALL.len()] {
        let span = &target[..target
            .iter()
            .position(|&byte| byte == b'?' || byte == b'#')
            .unwrap_or(target.len())];
        let lower = span.to_ascii_lowercase();
        let escaped_separator = lower
            .windows(3)
            .any(|escape| escape == b"%2f" || escape == b"%5c");
        let dot_segment = lower.split(|&byte| byte == b'/').any(|segment| {
            matches!(
                segment,
                b"." | b".." | b"%2e" | b".%2e" | b"%2e." | b"%2e%2e"
            )
        });
        let origin = target.first() == Some(&b'/');
        [
            true,
            origin && (span.contains(&b'\\') || (dot_segment && escaped_separator) || staged),
        ]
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

    /// What [`check_readings`] saw.
    #[derive(Debug, Default)]
    struct Enumerated {
        non_canonical: usize,
        canonical_unstable: usize,
        orders_differ: usize,
        /// Per decoding, the targets it reads differently from the decoding
        /// before it.
        deepened: [usize; Decoding::ALL.len()],
    }

    /// Every target of up to `length` units of `alphabet`: each of its forms
    /// is the reference one, a form borrows exactly when no reading after its
    /// decoding changes the target, a decoding [`decodings_that_read`] skips
    /// reads it as the one before it does, and the canonical forms after each
    /// decoding are fixed points of that decoding.
    fn check_readings(alphabet: &[&str], length: usize) -> Enumerated {
        let mut seen = Enumerated::default();
        for target in targets(alphabet, length) {
            let target = target.as_bytes();
            let shown = String::from_utf8_lossy(target);
            let read_in_target = decodings_that_read(target);
            let mut stable = true;
            for decoding in Decoding::ALL {
                let unchanged = match decoding {
                    Decoding::Unreserved => is_canonical(target),
                    _ => is_stable(target),
                };
                let mut deepened = false;
                for reading in Reading::ALL {
                    let form = read_at(target, decoding, reading);
                    assert_eq!(
                        String::from_utf8_lossy(&form),
                        String::from_utf8_lossy(&reference(target, decoding, reading)),
                        "{shown:?} under {reading:?} after {decoding:?}",
                    );
                    assert_eq!(
                        matches!(form, Cow::Borrowed(_)),
                        unchanged,
                        "{shown:?} under {reading:?} after {decoding:?}",
                    );
                    stable &= *form == *target;
                    // The decoding before this one, or the target itself
                    // before the first one.
                    let before = match decoding.index().checked_sub(1) {
                        None => Cow::Borrowed(target),
                        Some(before) => read_at(target, Decoding::ALL[before], reading),
                    };
                    deepened |= form != before;
                }
                // A decoding the scan does not mark reads the target as the
                // one before it does, under every reading.
                assert!(
                    read_in_target[decoding.index()] || !deepened,
                    "{shown:?} is read differently after {decoding:?}",
                );
                seen.deepened[decoding.index()] += usize::from(deepened);
                for reading in [A, B] {
                    let form = read_at(target, decoding, reading).into_owned();
                    assert!(
                        is_canonical(&form),
                        "the form of {shown:?} under {reading:?} after {decoding:?} is canonical",
                    );
                    for again in Reading::ALL {
                        assert_eq!(
                            read_at(&form, decoding, again),
                            form.as_slice(),
                            "the form of {shown:?} under {reading:?} after {decoding:?} \
                             is a fixed point under {again:?}",
                        );
                    }
                    if decoding == Decoding::Backslash {
                        assert!(is_stable(&form), "{shown:?} under {reading:?}");
                    }
                }
                // The orders only part on an empty segment before a `..`.
                let after = read_at(target, decoding, A);
                let before = read_at(target, decoding, B);
                if after != before {
                    seen.orders_differ += 1;
                    let span = read_at(
                        &target[..memchr::memchr2(b'?', b'#', target).unwrap_or(target.len())],
                        decoding,
                        Reading::Decoded,
                    );
                    assert!(
                        span.windows(2).any(|pair| pair == b"//")
                            && span.windows(3).any(|triple| triple == b"/.."),
                        "{shown:?} after {decoding:?}: {:?} vs {:?}",
                        String::from_utf8_lossy(&after),
                        String::from_utf8_lossy(&before),
                    );
                }
            }
            // `is_stable` is exact: no form of a stable target differs from
            // it, and some form of every other one does.
            assert_eq!(is_stable(target), stable, "is_stable({shown:?})");
            if !is_canonical(target) {
                seen.non_canonical += 1;
            } else if !stable {
                seen.canonical_unstable += 1;
            }
        }
        seen
    }

    /// Exhaustive over every byte string of up to five bytes after `/` drawn
    /// from the bytes the canonical form cares about, and of up to four drawn
    /// from those the decodings after it care about.
    #[test]
    fn readings_match_the_reference_and_canonical_forms_are_idempotent() {
        let alphabet = ["/", ".", "%", "2", "e", "f", "6", "1", "a", "F", "?", "#"];
        let seen = check_readings(&alphabet, 5);
        assert!(
            seen.non_canonical > 10_000,
            "the enumeration reaches non-canonical targets"
        );
        assert!(
            seen.orders_differ > 0,
            "the enumeration reaches targets the orders read differently"
        );
        let alphabet = [
            "/", ".", "%", "2", "F", "f", "5", "C", "c", "4", "0", "\\", "?",
        ];
        let seen = check_readings(&alphabet, 4);
        eprintln!("decodings: {seen:?}");
        assert!(seen.canonical_unstable > 1_000, "{seen:?}");
        assert!(seen.deepened.iter().all(|&count| count > 0), "{seen:?}");
    }

    /// [`read_alike`] only saves computing equal forms: when it answers,
    /// every reading after that decoding is that form, borrowed exactly when
    /// [`read_at`] borrows, over the targets of the two alphabets above and
    /// of one holding the escapes of ordinary traffic.
    #[test]
    fn readings_read_alike_are_the_readings() {
        let mut alike = [0; Decoding::ALL.len()];
        for (alphabet, length) in [
            (
                &["/", ".", "%", "2", "e", "f", "6", "1", "a", "F", "?", "#"][..],
                5,
            ),
            (
                &[
                    "/", ".", "%", "2", "F", "f", "5", "C", "c", "4", "0", "\\", "?",
                ][..],
                4,
            ),
            (
                &["/", "a", "%20", "%C3", "%2F", "%5C", "\\", "%2e", ".", "?"][..],
                4,
            ),
        ] {
            for target in targets(alphabet, length) {
                let target = target.as_bytes();
                let shown = String::from_utf8_lossy(target);
                for decoding in Decoding::ALL {
                    let Some(form) = read_alike(target, decoding) else {
                        continue;
                    };
                    alike[decoding.index()] += usize::from(matches!(form, Cow::Owned(_)));
                    for reading in Reading::ALL {
                        let read = read_at(target, decoding, reading);
                        assert_eq!(
                            String::from_utf8_lossy(&form),
                            String::from_utf8_lossy(&read),
                            "{shown:?} under {reading:?} after {decoding:?}",
                        );
                        assert_eq!(
                            matches!(form, Cow::Borrowed(_)),
                            matches!(read, Cow::Borrowed(_)),
                            "{shown:?} under {reading:?} after {decoding:?}",
                        );
                    }
                }
            }
        }
        assert!(alike.iter().all(|&count| count > 0), "{alike:?}");
    }

    /// Every `PREFIX` and `EQUALS` pattern of up to `length` units: its
    /// stored forms are the reference ones under every reading after every
    /// decoding at every stage, it carries none exactly when all of them
    /// leave it as configured, it marks a decoding at a stage exactly when
    /// some reading after it reads the pattern differently than after the
    /// decoding before it, and it is staged exactly when [`Stage::UrlPath`]
    /// reads it differently from [`Stage::AsSent`]. The rewritten patterns
    /// and the staged ones, counted.
    fn check_pattern_forms(units: &[&str], length: usize) -> (usize, usize) {
        let (mut stored, mut staged) = (0, 0);
        for pattern in targets(units, length) {
            for (rule, prefix) in [
                (PathRule::Prefix(pattern.clone()), true),
                (PathRule::Equals(pattern.clone()), false),
            ] {
                let forms = PatternForms::of(&rule);
                let want: Vec<Vec<u8>> = (0..SLOTS)
                    .map(|at| {
                        let (stage, decoding, reading) = unslot(at);
                        reference_pattern(pattern.as_bytes(), prefix, stage, decoding, reading)
                    })
                    .collect();
                // What the bound counts on: past `AsSent`, no reading after a
                // decoding that writes no separator tells the canonical forms
                // from slashes merged, nor decoded from dot segments removed.
                for decoding in [Decoding::Unreserved, Decoding::Escapes] {
                    let at = |reading| &want[slot(Stage::UrlPath, decoding, reading)];
                    assert!(
                        at(A) == at(B)
                            && at(A) == at(Reading::SlashesMerged)
                            && at(Reading::Decoded) == at(Reading::DotSegmentsRemoved),
                        "{rule:?} after {decoding:?}",
                    );
                }
                for (at, want) in want.iter().enumerate() {
                    let (stage, decoding, reading) = unslot(at);
                    assert_eq!(
                        String::from_utf8_lossy(
                            forms
                                .under(stage, decoding, reading)
                                .unwrap_or(pattern.as_bytes())
                        ),
                        String::from_utf8_lossy(want),
                        "{rule:?} under {reading:?} after {decoding:?} at {stage:?}",
                    );
                }
                let as_configured = want.iter().all(|form| form == pattern.as_bytes());
                assert_eq!(forms.is_as_configured(), as_configured, "{rule:?}");
                let deepened: [bool; 2 * Decoding::ALL.len()] = std::array::from_fn(|at| {
                    let stage = Stage::ALL[at / Decoding::ALL.len()];
                    let level = at % Decoding::ALL.len();
                    Reading::ALL.into_iter().any(|reading| {
                        let form = &want[slot(stage, Decoding::ALL[level], reading)];
                        match level.checked_sub(1) {
                            None => form != pattern.as_bytes(),
                            Some(before) => {
                                form != &want[slot(stage, Decoding::ALL[before], reading)]
                            }
                        }
                    })
                });
                assert_eq!(
                    forms.0.as_ref().map_or([false; 8], |forms| forms.deepened),
                    deepened,
                    "{rule:?}",
                );
                let read_apart = (0..STAGE_SLOTS).any(|at| want[at] != want[at + STAGE_SLOTS]);
                assert_eq!(
                    forms.0.as_ref().is_some_and(|forms| forms.staged),
                    read_apart,
                    "{rule:?}",
                );
                stored += usize::from(!as_configured);
                staged += usize::from(read_apart);
            }
        }
        (stored, staged)
    }

    #[test]
    fn pattern_forms_match_the_reference() {
        let units = ["/", ".", "..", "%2e", "%61", "a", "%67it", "?"];
        let (stored, staged) = check_pattern_forms(&units, 5);
        assert!(
            stored > 1_000 && staged > 1_000,
            "the enumeration reaches rewritten and staged patterns"
        );
        let units = ["/", "..", "a", "%2F", "%2f", "%5C", "\\", "%40", "%25", "?"];
        let (stored, staged) = check_pattern_forms(&units, 4);
        assert!(
            stored > 1_000 && staged > 1_000,
            "the enumeration reaches rewritten and staged patterns"
        );
    }

    /// [`url_form`] is the reference form ([`reference_stage`]) of every
    /// target of up to five units at [`Stage::UrlPath`], and [`stage_reads`]
    /// names the targets its documentation does ([`reference_runs`]).
    #[test]
    fn stage_forms_match_the_reference() {
        let units = ["/", "\\", ".", "..", "%2e", "%2E", "%2F", "%5c", "a", "?"];
        let mut changed = 0;
        for target in targets(&units, 5) {
            let bytes = target.as_bytes();
            let form = url_form(bytes);
            assert_eq!(
                String::from_utf8_lossy(&form),
                String::from_utf8_lossy(
                    &reference_stage(bytes, Stage::UrlPath).expect("an origin-form path")
                ),
                "{target:?}",
            );
            // What the bound counts on: no dot segment is left, so a decoding
            // that writes no separator leaves five readings two.
            for decoding in [Decoding::Unreserved, Decoding::Escapes] {
                let at = |reading| read_at(&form, decoding, reading);
                assert!(
                    at(A) == at(B)
                        && at(A) == at(Reading::SlashesMerged)
                        && at(Reading::Decoded) == at(Reading::DotSegmentsRemoved),
                    "{target:?} after {decoding:?}",
                );
            }
            changed += usize::from(form != bytes);
            let runs = reference_runs(bytes, false);
            for stage in Stage::ALL {
                assert_eq!(
                    stage_reads(bytes, stage),
                    runs[stage.index()],
                    "{target:?} at {stage:?}"
                );
            }
        }
        assert!(changed > 10_000, "{changed}");
    }

    #[derive(Clone, Copy, Debug)]
    enum Kind {
        Prefix,
        Equals,
        Regex,
        RegexPath,
        EqualsPath,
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
            Kind::EqualsPath => PathRule::EqualsPath(pattern.to_owned()),
        }
    }

    /// A router holding `rules` at `position`, in that order; with `read_as`,
    /// every `PREFIX`, `EQUALS` and `EQUALS_PATH` pattern is replaced by its reference form
    /// under that reading after that decoding at that stage.
    fn build_router(
        rules: &[(Kind, &str, &str)],
        position: Position,
        read_as: Option<(Stage, Decoding, Reading)>,
    ) -> Router {
        let mut router = Router::new();
        let any_method = MethodRule::new(None);
        for &(kind, pattern, cluster) in rules {
            let pattern = match (kind, read_as) {
                (
                    Kind::Prefix | Kind::Equals | Kind::EqualsPath,
                    Some((stage, decoding, reading)),
                ) => String::from_utf8(reference_pattern(
                    pattern.as_bytes(),
                    matches!(kind, Kind::Prefix),
                    stage,
                    decoding,
                    reading,
                ))
                .expect("UTF-8"),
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
                super::super::Selected::Listed(rule) => cluster_of(&rule.route),
                super::super::Selected::Tree(_, route) => cluster_of(route),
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

    /// Whether some pattern installed in `router` is read differently by the
    /// two readings after [`Decoding::Unreserved`] at [`Stage::AsSent`].
    fn told_apart(router: &Router, left: Reading, right: Reading) -> bool {
        router.patterns.tells_slots_apart(
            slot(Stage::AsSent, Decoding::Unreserved, left),
            slot(Stage::AsSent, Decoding::Unreserved, right),
        )
    }

    /// The slots of `target` (a reading after a decoding at a stage) that
    /// select another rule than the raw target, each looked up on the router
    /// whose patterns are written as that slot reads them: the documented
    /// decision, computed without the divergence check, and without skipping
    /// a decoding or a form already looked up. A backend that decodes every
    /// escape but `%2F` and `%5C` and dispatches on the decoded bytes by
    /// prefix is the `(AsSent, Escapes, Decoded)` router. The slots of the
    /// stages `runs` names, then those of the others.
    fn crossing(
        router: &Router,
        slot_routers: &[(usize, Router)],
        target: &str,
        runs: [bool; Stage::ALL.len()],
    ) -> (Vec<usize>, Vec<usize>) {
        let raw = raw_selection(router, target);
        let mut crossed = (Vec::new(), Vec::new());
        for (at, slot_router) in slot_routers {
            let (stage, decoding, reading) = unslot(*at);
            let Some(staged) = reference_stage(target.as_bytes(), stage) else {
                continue;
            };
            let form = String::from_utf8(reference(&staged, decoding, reading)).expect("UTF-8");
            if raw_selection(slot_router, &form) != raw {
                if runs[stage.index()] {
                    crossed.0.push(*at);
                } else {
                    crossed.1.push(*at);
                }
            }
        }
        crossed
    }

    /// What [`check_every_target`] saw.
    #[derive(Debug, Default)]
    struct Outcome {
        refused: usize,
        /// Targets served although some reading changes them.
        served_unstable: usize,
        /// Per stage and slot within it, the targets that slot refuses and
        /// neither canonical reading after the same decoding at the same
        /// stage refuses.
        beyond_canonical: [[usize; STAGE_SLOTS]; Stage::ALL.len()],
        /// Per stage and slot within it, the targets it alone refuses.
        only: [[usize; STAGE_SLOTS]; Stage::ALL.len()],
        /// Per decoding, the targets it refuses at [`Stage::AsSent`] and no
        /// decoding before it does: what that decoding adds.
        first_decoding: [usize; Decoding::ALL.len()],
        /// Per stage, the targets it refuses and no stage before it does:
        /// what that stage adds.
        first_stage: [usize; Stage::ALL.len()],
        /// Targets a partial reading after some decoding refuses and neither
        /// canonical one after it does, while that decoding leaves the
        /// segments of the target as they are: a partial reading of such a
        /// target selects among fewer rules than the canonical one, never
        /// another winner.
        canonical_beyond: usize,
    }

    impl Outcome {
        fn add(&mut self, other: &Outcome) {
            self.refused += other.refused;
            self.canonical_beyond += other.canonical_beyond;
            self.served_unstable += other.served_unstable;
            for stage in 0..Stage::ALL.len() {
                for index in 0..STAGE_SLOTS {
                    self.beyond_canonical[stage][index] += other.beyond_canonical[stage][index];
                    self.only[stage][index] += other.only[stage][index];
                }
                self.first_stage[stage] += other.first_stage[stage];
            }
            for index in 0..Decoding::ALL.len() {
                self.first_decoding[index] += other.first_decoding[index];
            }
        }
    }

    /// Exhaustive over every target of up to `length` units, for `rules` at
    /// `position`: the answer is the raw route or a refusal, a refusal
    /// exactly when a reading after a decoding at a stage the check runs
    /// selects another rule, and no stage the check skips would have refused
    /// a target it serves.
    fn check_every_target(
        rules: &[(Kind, &str, &str)],
        position: Position,
        units: &[&str],
        length: usize,
    ) -> Outcome {
        let router = build_router(rules, position, None);
        let slot_routers: Vec<(usize, Router)> = (0..SLOTS)
            .map(|at| (at, build_router(rules, position, Some(unslot(at)))))
            .collect();
        let staged = rules.iter().any(|&(kind, pattern, _)| {
            matches!(kind, Kind::Prefix | Kind::Equals | Kind::EqualsPath)
                && (0..STAGE_SLOTS).any(|at| {
                    let (_, decoding, reading) = unslot(at);
                    let prefix = matches!(kind, Kind::Prefix);
                    let pattern = pattern.as_bytes();
                    reference_pattern(pattern, prefix, Stage::AsSent, decoding, reading)
                        != reference_pattern(pattern, prefix, Stage::UrlPath, decoding, reading)
                })
        });
        let mut outcome = Outcome::default();
        for target in targets(units, length) {
            let runs = reference_runs(target.as_bytes(), staged);
            let got = lookup(&router, &target);
            let (crossed, skipped) = crossing(&router, &slot_routers, &target, runs);
            let want = if crossed.is_empty() {
                Ok(raw_selection(&router, &target))
            } else {
                Err(())
            };
            assert_eq!(got, want, "{target:?} with {rules:?} at {position:?}");
            // A stage is skipped only where it would refuse nothing the
            // stages that run do not refuse already.
            assert!(
                !crossed.is_empty() || skipped.is_empty(),
                "{target:?} with {rules:?} at {position:?}: skipped {:?}",
                skipped.iter().map(|&at| unslot(at)).collect::<Vec<_>>(),
            );
            match got {
                // The invariant: every request gets today's route or a 400.
                Ok(route) => {
                    assert_eq!(route, raw_selection(&router, &target), "{target:?}");
                    if !is_stable(target.as_bytes()) {
                        outcome.served_unstable += 1;
                    }
                }
                Err(()) => outcome.refused += 1,
            }
            if let [only] = crossed[..] {
                outcome.only[only / STAGE_SLOTS][only % STAGE_SLOTS] += 1;
            }
            if let Some(&first) = crossed.first() {
                let (stage, decoding, _) = unslot(first);
                outcome.first_stage[stage.index()] += 1;
                if stage == Stage::AsSent {
                    outcome.first_decoding[decoding.index()] += 1;
                }
            }
            for stage in Stage::ALL {
                let Some(staged) = reference_stage(target.as_bytes(), stage) else {
                    continue;
                };
                for decoding in Decoding::ALL {
                    let canonical = [slot(stage, decoding, A), slot(stage, decoding, B)];
                    if canonical.iter().any(|at| crossed.contains(at)) {
                        continue;
                    }
                    let after: Vec<usize> = crossed
                        .iter()
                        .copied()
                        .filter(|&at| {
                            let (at_stage, at_decoding, _) = unslot(at);
                            at_stage == stage && at_decoding == decoding
                        })
                        .collect();
                    let decoded = reference(&staged, decoding, Reading::Decoded);
                    if !after.is_empty()
                        && [A, B]
                            .into_iter()
                            .all(|reading| reference(&staged, decoding, reading) == decoded)
                    {
                        outcome.canonical_beyond += 1;
                    }
                    for at in after {
                        outcome.beyond_canonical[stage.index()][at % STAGE_SLOTS] += 1;
                    }
                }
            }
        }
        outcome
    }

    const UNITS: [&str; 8] = ["/", ".", "..", "%61", "a", "%2e", "x", "?"];

    fn protected_kinds() -> [(Kind, &'static str); 5] {
        [
            (Kind::Prefix, "/a"),
            (Kind::Equals, "/a"),
            (Kind::Regex, "/a(/.*)?"),
            (Kind::RegexPath, "/a(/.*)?"),
            (Kind::EqualsPath, "/a"),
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
                    outcome.served_unstable > 0,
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
                total.beyond_canonical[Stage::AsSent.index()]
                    [slot(Stage::AsSent, Decoding::Unreserved, reading)]
                    > 0,
                "{reading:?} refuses a target both canonical forms serve",
            );
        }
    }

    /// The units the decodings past the canonical form read: encoded
    /// separators in either case, a raw `\`, the escape of a reserved
    /// character and its raw spelling, and a double-encoded `/`.
    const SEPARATOR_UNITS: [&str; 9] = ["/", "..", "a", "@", "%2f", "%5C", "\\", "%40", "%252F"];

    /// [`every_target_gets_its_raw_route_or_a_refusal`], with the reference
    /// model reading as backends that decode reserved escapes, `%2F`, and
    /// `%5C` and `\` too: every decoding refuses something no decoding before
    /// it refuses.
    #[test]
    fn every_target_gets_its_raw_route_or_a_refusal_under_every_decoding() {
        let mut total = Outcome::default();
        for protected in ["/a", "/@"] {
            let regex = format!("{protected}(/.*)?");
            for (kind, pattern) in [
                (Kind::Prefix, protected),
                (Kind::Equals, protected),
                (Kind::Regex, regex.as_str()),
                (Kind::RegexPath, regex.as_str()),
                (Kind::EqualsPath, protected),
            ] {
                for position in [Position::Pre, Position::Tree, Position::Post] {
                    let rules = [(kind, pattern, "protected"), (Kind::Prefix, "/", "open")];
                    let outcome = check_every_target(&rules, position, &SEPARATOR_UNITS, 4);
                    assert!(
                        outcome.refused > 0 && outcome.served_unstable > 0,
                        "{kind:?} {pattern:?} at {position:?}: {outcome:?}"
                    );
                    total.add(&outcome);
                }
            }
        }
        eprintln!("protected kinds beside `/`, every decoding: {total:?}");
        assert_eq!(total.canonical_beyond, 0);
        for decoding in [
            Decoding::Escapes,
            Decoding::EncodedSlash,
            Decoding::Backslash,
        ] {
            assert!(
                total.first_decoding[decoding.index()] > 0,
                "{decoding:?} refuses a target no decoding before it refuses",
            );
        }
    }

    /// A `PREFIX` or `EQUALS` pattern holding `%2F`, `%5C` or `\` is read
    /// like a target: neither bypassable through another spelling of its
    /// separator nor failing open on the spelling a decoding backend serves.
    #[test]
    fn separator_patterns_get_their_raw_route_or_a_refusal() {
        let units = ["/", "a", "b", "%2F", "%5c", "\\", ".."];
        let mut total = Outcome::default();
        for pattern in ["/a%2Fb", "/a%5Cb", "/a\\b"] {
            for kind in [Kind::Prefix, Kind::Equals, Kind::EqualsPath] {
                for position in [Position::Pre, Position::Tree, Position::Post] {
                    let rules = [(kind, pattern, "protected"), (Kind::Prefix, "/", "open")];
                    total.add(&check_every_target(&rules, position, &units, 4));
                    let router = build_router(&rules, position, None);
                    assert_eq!(router.patterns.rewritten, 1, "{pattern:?}");
                    // As configured, it keeps its route.
                    assert_eq!(
                        lookup(&router, pattern),
                        Ok(Some("protected".to_owned())),
                        "{kind:?} {pattern:?} at {position:?}",
                    );
                    // The spelling a decoding backend serves for it, and
                    // another spelling of its separator, are refused.
                    for target in ["/a/b", "/a%2fb", "/a%5Cb", "/a\\b", "/a%2Fb"] {
                        if target != pattern {
                            assert_eq!(
                                lookup(&router, target),
                                Err(()),
                                "{target:?} beside {kind:?} {pattern:?} at {position:?}",
                            );
                        }
                    }
                    assert_eq!(lookup(&router, "/b"), Ok(Some("open".to_owned())));
                }
            }
        }
        eprintln!("separator patterns beside `/`: {total:?}");
        assert!(total.refused > 0);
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
        assert!(total.refused > 0 && total.served_unstable > 0);
        assert_eq!(total.canonical_beyond, 0);
    }

    /// A configured pattern that is not canonical itself must not fail open:
    /// the canonical `/a/x` the operator meant `/%61` to cover is refused,
    /// never served by the open `/` frontend.
    #[test]
    fn a_non_canonical_pattern_does_not_fail_open() {
        for kind in [Kind::Prefix, Kind::Equals, Kind::EqualsPath] {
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
        assert!(!told_apart(&router, A, Reading::Decoded));
        assert!(router.add_tree_rule(HOST.as_bytes(), &doubled, &any_method, &route));
        assert!(router.add_pre_rule(&DomainRule::Any, &doubled, &any_method, &route));
        assert!(told_apart(&router, A, Reading::Decoded));
        assert!(!told_apart(&router, A, B));
        assert!(router.remove_pre_rule(&DomainRule::Any, &doubled, &any_method));
        assert!(!router.remove_pre_rule(&DomainRule::Any, &doubled, &any_method));
        assert!(told_apart(&router, A, Reading::Decoded));
        assert!(router.remove_tree_rule(HOST.as_bytes(), &doubled, &any_method));
        assert!(!told_apart(&router, A, Reading::Decoded));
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

    /// A host without a catch-all frontend: a spelling that reached a
    /// frontend its canonical form leaves is refused. One that reached no
    /// frontend stays unrouted, answered 404 and never forwarded, whatever
    /// its readings select: `//api/x` reads `/api/x`, but no backend sees it.
    #[test]
    fn a_host_without_a_catch_all_refuses_spellings_that_cross_its_edge() {
        let rules = [(Kind::Prefix, "/api", "api")];
        let router = build_router(&rules, Position::Tree, None);
        assert_eq!(lookup(&router, "/x"), Ok(None));
        assert_eq!(lookup(&router, "//x"), Ok(None));
        assert_eq!(lookup(&router, "/api/./x"), Ok(Some("api".to_owned())));
        assert_eq!(lookup(&router, "//api/x"), Ok(None));
        assert_eq!(lookup(&router, "/api/../x"), Err(()));
    }

    /// A target that selects no rule costs no lookup of the check: for a
    /// host the router does not hold, and for a path no rule of a host it
    /// holds covers, as sent and under every reading, also on a router
    /// holding a pattern some reading rewrites (where every routed target is
    /// checked, stable ones included). Such a target is answered 404 and
    /// never forwarded, so no reading of it can reach a backend; the check
    /// could only turn that 404 into a 400. Pair assertions: a routed target
    /// with the same shape is still checked, and still refused when a
    /// reading of it selects another rule.
    ///
    /// TO SEE THIS RED: in `Router::lookup_with_headers`
    /// (`crates/proto/src/router/mod.rs`), run the check whatever the raw lookup
    /// selected, as before (`raw` an `Option`, compared with
    /// `std::ptr::eq` on `map_or(std::ptr::null(), ..)`). The first case
    /// fails, measured: [`EVERY_LOOKUP_DISTINCT`] sent to `unknown.example`
    /// costs 34 lookups ([`MAX_CHECK_LOOKUPS`]), all of them selecting
    /// nothing, where 0 is expected. With that change alone,
    /// `a_host_without_a_catch_all_refuses_spellings_that_cross_its_edge`
    /// fails too: `//api/x` is refused.
    #[test]
    fn a_target_that_selects_no_rule_is_not_checked() {
        let routed_and_rewritten = |with_rewritten_pattern: bool| {
            let mut router = Router::new();
            let any_method = MethodRule::new(None);
            for path in ["/admin", "/api"] {
                assert!(router.add_tree_rule(
                    HOST.as_bytes(),
                    &PathRule::Prefix(path.to_owned()),
                    &any_method,
                    &Route::ClusterId(path.into()),
                ));
            }
            if with_rewritten_pattern {
                assert!(router.add_tree_rule(
                    b"other.example",
                    &PathRule::Prefix("/%61pi".to_owned()),
                    &any_method,
                    &Route::ClusterId("encoded".into()),
                ));
            }
            assert_eq!(router.patterns.any_rewritten(), with_rewritten_pattern);
            router
        };
        // (rewritten pattern installed, host, target, answer, checked)
        type Case = (
            bool,
            &'static str,
            &'static str,
            Result<Option<String>, ()>,
            bool,
        );
        let cases: [Case; 8] = [
            (
                false,
                "unknown.example",
                EVERY_LOOKUP_DISTINCT,
                Ok(None),
                false,
            ),
            (true, "unknown.example", "/x", Ok(None), false),
            (false, HOST, "/static/./x//y", Ok(None), false),
            // Its readings select `/admin`: refused before, unrouted now.
            (false, HOST, "//admin/x", Ok(None), false),
            (true, HOST, "/static/x", Ok(None), false),
            // Pairs: routed, so checked.
            (
                false,
                HOST,
                "/admin/./x",
                Ok(Some("/admin".to_owned())),
                true,
            ),
            (true, HOST, "/admin/x", Ok(Some("/admin".to_owned())), true),
            (false, HOST, "/admin/../api/x", Err(()), true),
        ];
        for (with_rewritten_pattern, host, target, answer, checked) in cases {
            let router = routed_and_rewritten(with_rewritten_pattern);
            let before = CHECK_LOOKUPS.with(std::cell::Cell::get);
            assert_eq!(
                lookup_as(
                    &router,
                    host,
                    target,
                    &Method::Get,
                    &super::super::NoHeaders
                ),
                answer,
                "{host} {target:?}"
            );
            let lookups = CHECK_LOOKUPS.with(std::cell::Cell::get) - before;
            if checked {
                assert!(
                    lookups >= 1,
                    "{host} {target:?}: a routed target is checked"
                );
            } else {
                assert_eq!(lookups, 0, "{host} {target:?}: check lookups");
            }
        }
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

    /// A `PREFIX` pattern is left as configured when its complete segments
    /// are canonical and no decoding reads an escape or a `\` in it; an
    /// `EQUALS` pattern is a whole path.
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
            "/x?/../",
            // Escapes no decoding reads.
            "/%25",
            "/%2561dmin",
            "/%252F",
            "/a%00",
            "/a%3F",
            "/a%23",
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
            // `/%2F.` reads `/.` once `%2F` is decoded.
            "/%2F.",
            "/a%2Fb",
            "/a%5Cb",
            "/a\\b",
            "/%40admin",
            "/%C3%A1rea",
            "/a%3fb",
        ] {
            assert_eq!(count(Kind::Prefix, pattern), 1, "PREFIX {pattern:?}");
        }
        for pattern in [
            "/.",
            "/a/..",
            "/a/./b",
            "/%61",
            "/a%2Fb",
            "/a\\b",
            "/%40admin",
        ] {
            assert_eq!(count(Kind::Equals, pattern), 1, "EQUALS {pattern:?}");
            assert_eq!(
                count(Kind::EqualsPath, pattern),
                1,
                "EQUALS_PATH {pattern:?}"
            );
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
            assert!(told_apart(
                &router,
                Reading::Decoded,
                Reading::SlashesMerged
            ));
            assert!(!told_apart(&router, A, B));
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
    /// (`crates/proto/src/router/mod.rs`) return `(hostname, HostnameForm::Relative)`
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

    /// A host with one catch-all frontend forwards every spelling, encoded
    /// and backslash separators included: no reading leaves the frontend.
    #[test]
    fn a_single_catch_all_frontend_serves_every_spelling() {
        let rules = [(Kind::Prefix, "/", "open")];
        let router = build_router(&rules, Position::Tree, None);
        for target in [
            "//a/./b",
            "/%61/x",
            "/a/../../b",
            "/%2e%2E/",
            "/x?/../y",
            "/files/a%2Fb.txt",
            "/files/a%2fb.txt",
            "/x%2F..%2F..%2Fy",
            "/a%5Cb",
            "/x%5c..%5c..%5cy",
            "/a\\b",
            "/x\\..\\..\\y",
            "/%40admin/x",
            "/%C3%A1rea/x",
            "/%252F",
        ] {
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

    /// Escapes of reserved characters and of bytes above 0x7F are read by
    /// [`Decoding::Escapes`]: `/%40admin/x` and `/%C3%A1rea/x`, which Go and
    /// Python decode to `/@admin/x` and `/área/x`, are refused beside a
    /// protected `/@admin` or `/área` instead of being served by `/`, in
    /// either hex case; the raw spellings keep their frontend, and a
    /// double-encoded spelling stays opaque.
    #[test]
    fn escapes_of_reserved_and_non_ascii_bytes_are_read() {
        for (protected, decoded, refused, served) in [
            (
                "/@admin",
                "/@admin/x",
                ["/%40admin/x", "/%40admin", "/%40admin/../x"],
                "/%2540admin/x",
            ),
            (
                "/\u{e1}rea",
                "/\u{e1}rea/x",
                ["/%C3%A1rea/x", "/%c3%a1rea/x", "/%c3%A1rea/x"],
                "/%25C3%25A1rea/x",
            ),
        ] {
            for position in [Position::Pre, Position::Tree, Position::Post] {
                let rules = [
                    (Kind::Prefix, protected, "protected"),
                    (Kind::Prefix, "/", "open"),
                ];
                let router = build_router(&rules, position, None);
                for target in refused {
                    assert_eq!(
                        lookup(&router, target),
                        Err(()),
                        "{target:?} at {position:?}"
                    );
                }
                assert_eq!(
                    lookup(&router, decoded),
                    Ok(Some("protected".to_owned())),
                    "{decoded:?} at {position:?}"
                );
                assert_eq!(
                    lookup(&router, served),
                    Ok(Some("open".to_owned())),
                    "{served:?} at {position:?}"
                );
            }
        }
    }

    /// A pattern written with the escape (`path = "/%40admin"`) is read like
    /// its raw spelling: `/@admin/x`, which a decoding backend serves under
    /// it, is refused instead of served by `/`, and so is another hex case of
    /// an escape it holds. Beside a rule written with the raw spelling, one
    /// spelling is served by its own rule, the one that wins when a decoding
    /// reads the two rules alike, and the other is refused: neither is ever
    /// served by the other rule, nor by `/`.
    #[test]
    fn a_pattern_written_with_an_escape_is_read_like_its_raw_spelling() {
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [
                (Kind::Prefix, "/%40admin", "encoded"),
                (Kind::Prefix, "/%C3%A1rea", "encoded"),
                (Kind::Prefix, "/", "open"),
            ];
            let router = build_router(&rules, position, None);
            for target in ["/%40admin/x", "/%C3%A1rea/x"] {
                assert_eq!(
                    lookup(&router, target),
                    Ok(Some("encoded".to_owned())),
                    "{target:?} at {position:?}"
                );
            }
            for target in ["/@admin/x", "/\u{e1}rea/x", "/%c3%a1rea/x"] {
                assert_eq!(
                    lookup(&router, target),
                    Err(()),
                    "{target:?} at {position:?}"
                );
            }
            assert_eq!(lookup(&router, "/b"), Ok(Some("open".to_owned())));

            for rules in [
                [
                    (Kind::Prefix, "/%40admin", "encoded"),
                    (Kind::Prefix, "/@admin", "raw"),
                    (Kind::Prefix, "/", "open"),
                ],
                [
                    (Kind::Prefix, "/@admin", "raw"),
                    (Kind::Prefix, "/%40admin", "encoded"),
                    (Kind::Prefix, "/", "open"),
                ],
            ] {
                let router = build_router(&rules, position, None);
                let encoded = lookup(&router, "/%40admin/x");
                let raw = lookup(&router, "/@admin/x");
                assert!(
                    matches!(
                        (encoded.as_ref(), raw.as_ref()),
                        (Ok(Some(cluster)), Err(())) if cluster == "encoded"
                    ) || matches!(
                        (encoded.as_ref(), raw.as_ref()),
                        (Err(()), Ok(Some(cluster))) if cluster == "raw"
                    ),
                    "{rules:?} at {position:?}: {encoded:?} and {raw:?}",
                );
            }
        }
    }

    /// The requests of the finding: an encoded or backslash separator whose
    /// decoded reading enters a frontend the raw target does not select, or
    /// leaves the one it does select, is refused; one that stays inside its
    /// frontend is served, and a double-encoded one stays opaque.
    #[test]
    fn separators_a_decoding_backend_reads_are_checked() {
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [
                (Kind::Prefix, "/admin", "admin"),
                (Kind::Prefix, "/internal", "internal"),
                (Kind::Prefix, "/api", "api"),
                (Kind::Prefix, "/", "open"),
            ];
            let router = build_router(&rules, position, None);
            for protected in ["admin", "internal"] {
                for target in [
                    format!("/%2F{protected}/secret.txt"),
                    format!("/x%2F..%2F{protected}/secret.txt"),
                    format!("/x%2f..%2f{protected}/secret.txt"),
                    format!("/%5C{protected}/secret.txt"),
                    format!("/x%5C..%5C{protected}/secret.txt"),
                    format!("/x%5c..%5c{protected}/secret.txt"),
                    format!("/x\\..\\{protected}/secret.txt"),
                    format!("/\\{protected}/secret.txt"),
                    // A WHATWG URL parser reads `\` as `/` and removes the
                    // dot segment before anything decodes the escape, so
                    // `..` takes the whole first segment with it.
                    format!("/a%2Fa/..\\{protected}/secret.txt"),
                    format!("/a%2Fa\\..\\{protected}/secret.txt"),
                    format!("/a%5Ca/..\\{protected}/secret.txt"),
                    format!("/a%5Ca\\..\\{protected}/secret.txt"),
                    // Read by a partial reading only: decoded with slashes
                    // merged, `/admin/../x`.
                    format!("/%2F{protected}/../x"),
                    // Entering it from another frontend.
                    format!("/api/a%2F..%2F..%2F{protected}/x"),
                    // Leaving it: answered 400 instead of the frontend's own
                    // answer.
                    format!("/{protected}%2F..%2Fx"),
                    format!("/{protected}\\..\\x"),
                ] {
                    assert_eq!(
                        lookup(&router, &target),
                        Err(()),
                        "{target:?} at {position:?}"
                    );
                }
                for target in [
                    format!("/{protected}/secret.txt"),
                    format!("/{protected}%2Fsecret.txt"),
                    format!("/{protected}/a\\b"),
                ] {
                    assert_eq!(
                        lookup(&router, &target),
                        Ok(Some(protected.to_owned())),
                        "{target:?} at {position:?}"
                    );
                }
                assert_eq!(
                    lookup(&router, &format!("/%252F{protected}/secret.txt")),
                    Ok(Some("open".to_owned())),
                    "double-encoded at {position:?}"
                );
            }
            for (target, cluster) in [
                ("/files/a%2Fb.txt", "open"),
                ("/files/a%5Cb.txt", "open"),
                ("/files/a\\b.txt", "open"),
                ("/api/items/a%2Fb", "api"),
                ("/api/items/a%2fb", "api"),
                ("/api/items/a%5Cb", "api"),
                ("/api/items/a\\b", "api"),
                ("/api%2Fitems", "api"),
            ] {
                assert_eq!(
                    lookup(&router, target),
                    Ok(Some(cluster.to_owned())),
                    "{target:?} at {position:?}"
                );
            }
        }
    }

    /// A WHATWG URL parser reads `\` as `/` and removes dot segments before
    /// anything decodes an escape, which no decoding does alone: it reads
    /// `/p\..\admin%2F..` as `/admin%2F..`, which the byte prefix `/admin`
    /// matches, where every decoding that reads `\` decodes `%2F` too and
    /// reads `/`. What the URL stage moves under `/admin` is refused, and
    /// what it leaves outside is served.
    #[test]
    fn a_url_parser_reads_separators_before_escapes() {
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [
                (Kind::Prefix, "/admin", "admin"),
                (Kind::Prefix, "/", "open"),
            ];
            let router = build_router(&rules, position, None);
            for target in [
                "/p\\..\\admin%2F..",
                "/p\\..\\admin%2Fx",
                // Parsed, decoded, then normalized again: `/x%2F..%2Fadmin`,
                // `/x/../admin`, `/admin`.
                "/a%2Fa/../x%2F..%2Fadmin/secret.txt",
            ] {
                assert_eq!(
                    lookup(&router, target),
                    Err(()),
                    "{target:?} at {position:?}"
                );
            }
            for target in ["/files/a\\b.txt", "/\\cdn\\img.png", "/a%2Fb/../c"] {
                assert_eq!(
                    lookup(&router, target),
                    Ok(Some("open".to_owned())),
                    "{target:?} at {position:?}"
                );
            }
        }
    }

    /// A backend that parses the target as a URL reference with an authority
    /// (`new URL(target, base)`, Go's `url.Parse`, Python's `urlsplit`) reads
    /// two leading separators as the start of an authority, `//a/admin/x` as
    /// `/admin/x`, and one that decodes before it parses reads
    /// `/%2Fa/admin/x` the same way, and so does one that decodes between two
    /// parses. No reading drops an authority, so each
    /// row below is the answer the router of the fix for non-canonical
    /// spellings gave (06132a3b7, measured there), not an answer of the
    /// decodings: slash merging refuses the spellings whose merged path names
    /// `/admin` itself, and nothing else of the class. `doc/configure.md`
    /// lists the limit.
    #[test]
    fn an_authority_in_the_path_gets_the_answer_it_got_before() {
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [
                (Kind::Prefix, "/admin", "admin"),
                (Kind::Prefix, "/", "open"),
            ];
            let router = build_router(&rules, position, None);
            for target in [
                "//a/admin/secret.txt",
                "/\\a/admin/secret.txt",
                "///a/admin/secret.txt",
                "//cdn/admin/logo.png",
                "//cdn/img.png",
                "//a/a//../admin/secret.txt",
                "//a/admin%2Fx/../secret.txt",
                "//a\\a/admin/secret.txt",
                "/%2Fa/admin/secret.txt",
                "/%5Ca/admin/secret.txt",
                // Parsed, normalized, decoded and parsed again: `/admin/`.
                "/a//..%2Fadmin/%2F..",
            ] {
                assert_eq!(
                    lookup(&router, target),
                    Ok(Some("open".to_owned())),
                    "{target:?} at {position:?}"
                );
            }
            for target in ["//admin/secret.txt", "//../admin/secret.txt"] {
                assert_eq!(
                    lookup(&router, target),
                    Err(()),
                    "{target:?} at {position:?}"
                );
            }
        }
    }

    /// A limit, not an answer of the decodings. A backend that decodes every
    /// escape but `%2F` and `%5C`, reads a raw `\` as `/`, and merges
    /// slashes before it removes dot segments (`posixpath.normpath` after
    /// such a decoding, a model: no server known to read a path so was run)
    /// reads each target of the first list as `/admin`. No decoding keeps
    /// `%2F` or `%5C` encoded while it reads a raw `\` as a separator, and
    /// [`Stage::UrlPath`] removes dot segments before slashes are merged, so
    /// each is forwarded to `/`, the answer the router of the fix for
    /// non-canonical spellings gave too (06132a3b7, measured there);
    /// `doc/configure.md` lists the limit. A stage that rewrites the raw `\`
    /// alone and keeps every escape, read under the five readings, would
    /// close it. Without the raw `\`, slash merging refuses the target, as
    /// before; without the empty segment, [`Stage::UrlPath`] does.
    #[test]
    fn a_raw_backslash_beside_a_kept_escape_gets_the_answer_it_got_before() {
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [
                (Kind::Prefix, "/admin", "admin"),
                (Kind::Prefix, "/", "open"),
            ];
            let router = build_router(&rules, position, None);
            for target in [
                "/a%2Fa//..\\admin",
                "/a%2Fa/\\../admin",
                "/a%5Ca//..\\admin",
                "/a%2Fa\\\\../admin",
            ] {
                assert_eq!(
                    lookup(&router, target),
                    Ok(Some("open".to_owned())),
                    "{target:?} at {position:?}"
                );
            }
            for target in ["/a%2Fa//../admin", "/a%2Fa/..\\admin"] {
                assert_eq!(
                    lookup(&router, target),
                    Err(()),
                    "{target:?} at {position:?}"
                );
            }
        }
    }

    /// A limit, not an answer of the decodings. A backend that decodes `%5C`
    /// and reads it as `/` while it keeps `%2F` encoded reads
    /// `/a%2Fa%5C../admin` as `/admin`, and one that removes dot segments
    /// before it reads a raw `\` as `/` reads `/a\a/../\admin` as `//admin`,
    /// `/admin` once slashes are merged (models, `posixpath.normpath` after
    /// the first decoding and before the second reading, run on Python 3.12;
    /// no server known to read a path so was run). No decoding reads
    /// `%5C` as a separator while it keeps `%2F` ([`Decoding::writes`]), and
    /// every reading of a raw `\` as `/` comes before dot segments are
    /// removed, so each is forwarded to `/`; `doc/configure.md` lists the
    /// limit.
    #[test]
    fn backslash_readings_no_decoding_makes_are_forwarded() {
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [
                (Kind::Prefix, "/admin", "admin"),
                (Kind::Prefix, "/", "open"),
            ];
            let router = build_router(&rules, position, None);
            for target in ["/a%2Fa%5C../admin", "/a\\a/../\\admin"] {
                assert_eq!(
                    lookup(&router, target),
                    Ok(Some("open".to_owned())),
                    "{target:?} at {position:?}"
                );
            }
        }
    }

    /// The class of the WHATWG finding, every target of up to seven units: an
    /// escaped separator inside a segment the parser removes whole, and a `\`
    /// that the decodings keeping that escape read as a byte. Some of these
    /// targets only [`Stage::UrlPath`] refuses.
    #[test]
    fn url_stages_refuse_what_no_decoding_refuses() {
        let units = ["x", "%2f", "\\", "..", "a"];
        let rules = [
            (Kind::Prefix, "/a", "protected"),
            (Kind::Prefix, "/", "open"),
        ];
        let outcome = check_every_target(&rules, Position::Tree, &units, 7);
        eprintln!("the WHATWG class beside `/`: {outcome:?}");
        assert_eq!(outcome.canonical_beyond, 0);
        assert!(
            outcome.first_stage[Stage::UrlPath.index()] > 0,
            "{outcome:?}"
        );
    }

    /// The path real backends serve for a request target, restated apart from
    /// [`Decoding`], [`Reading`] and every other part of the implementation:
    /// the oracle of [`no_pipeline_serves_a_protected_path_from_another_rule`].
    mod pipeline {
        /// Every `%XX` escape decoded, `%2F` as `/` and `%5C` as `\`, and a
        /// `%` not followed by two hex digits kept: `decodeURIComponent`,
        /// Python's `unquote`, Go's `url.PathUnescape`.
        pub(super) fn decode(path: &[u8]) -> Vec<u8> {
            let hex = |at: usize| path.get(at).and_then(|&byte| char::from(byte).to_digit(16));
            let mut out = Vec::with_capacity(path.len());
            let mut at = 0;
            while at < path.len() {
                if let (b'%', Some(high), Some(low)) = (path[at], hex(at + 1), hex(at + 2)) {
                    out.push((high * 16 + low) as u8);
                    at += 3;
                } else {
                    out.push(path[at]);
                    at += 1;
                }
            }
            out
        }

        /// Runs of `/` merged and dot segments removed, `\` a byte like any
        /// other: Go's `path.Clean`, and Python's `posixpath.normpath` but for
        /// a leading `//`, which it keeps.
        pub(super) fn normalize(path: &[u8]) -> Vec<u8> {
            let mut stack: Vec<&[u8]> = Vec::new();
            for segment in path.split(|&byte| byte == b'/') {
                match segment {
                    b"" | b"." => {}
                    b".." => {
                        stack.pop();
                    }
                    other => stack.push(other),
                }
            }
            let mut out = vec![b'/'];
            out.extend(stack.join(&b'/'));
            out
        }

        /// Every `\` read as `/`, as IIS is documented to do once it has
        /// decoded the path (not run).
        pub(super) fn backslash(mut path: Vec<u8>) -> Vec<u8> {
            for byte in &mut path {
                if *byte == b'\\' {
                    *byte = b'/';
                }
            }
            path
        }

        /// The `pathname` a WHATWG URL parser gives an `http:` URL, as Node's
        /// `URL` does: `\` is a separator; a segment `.` or `%2e` is dropped,
        /// and `..`, `.%2e`, `%2e.` or `%2e%2e` drops the segment before it
        /// too, the hex digit in either case, and either one leaves an empty
        /// last segment when it ends the path; empty segments and every
        /// escape are kept.
        pub(super) fn whatwg(target: &[u8]) -> Vec<u8> {
            let separator = |byte: &u8| matches!(byte, b'/' | b'\\');
            assert!(target.first().is_some_and(separator), "an origin-form path");
            let segments: Vec<&[u8]> = target[1..].split(separator).collect();
            let last = segments.len() - 1;
            let mut stack: Vec<&[u8]> = Vec::new();
            for (index, segment) in segments.into_iter().enumerate() {
                match segment.to_ascii_lowercase().as_slice() {
                    b"." | b"%2e" => {}
                    b".." | b".%2e" | b"%2e." | b"%2e%2e" => {
                        stack.pop();
                    }
                    _ => {
                        stack.push(segment);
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

        /// A backend's reading of a target: the path it serves, `None` when
        /// it refuses the target.
        pub(super) type Pipeline = fn(&[u8]) -> Option<Vec<u8>>;

        /// The pipelines, each with its name.
        pub(super) fn all() -> [(&'static str, Pipeline); 4] {
            [
                ("decoded, then normalized (Python, Go)", |target| {
                    Some(normalize(&decode(target)))
                }),
                (
                    "decoded, `\\` as `/`, then normalized (IIS, documented)",
                    |target| Some(normalize(&backslash(decode(target)))),
                ),
                ("URL of the path alone, then decoded", |target| {
                    Some(decode(&whatwg(target)))
                }),
                (
                    "URL of the path alone, decoded, then normalized",
                    |target| Some(normalize(&decode(&whatwg(target)))),
                ),
            ]
        }
    }

    /// The units of the WHATWG finding: a separator, its two escapes, a raw
    /// `\`, both dot segments, a segment and the protected name.
    const PIPELINE_UNITS: [&str; 8] = ["/", "%2F", "%5C", "\\", "..", ".", "a", "admin"];

    /// Every target of up to `length` units after `/`, walked depth first
    /// rather than collected: there are 2.4 million of up to seven units.
    fn walk(units: &[&str], length: usize, target: &mut String, visit: &mut dyn FnMut(&str)) {
        visit(target);
        if length == 0 {
            return;
        }
        for unit in units {
            let end = target.len();
            target.push_str(unit);
            walk(units, length - 1, target, visit);
            target.truncate(end);
        }
    }

    /// What [`check_pipelines`] counted.
    #[derive(Debug, Default)]
    struct Pipelines {
        enumerated: usize,
        /// Per pipeline, the targets it serves under `/admin` and the raw
        /// target does not select `/admin`.
        crossing: [usize; 4],
        /// The targets a pipeline serves under `/admin` and the router routes
        /// to `/` without a 400, with the names of those pipelines.
        survivors: Vec<(String, Vec<&'static str>)>,
    }

    /// Every target of up to `length` units of [`PIPELINE_UNITS`] beside a
    /// protected `PREFIX /admin` and an open `PREFIX /` at `position`.
    fn check_pipelines(position: Position, length: usize) -> Pipelines {
        let rules = [
            (Kind::Prefix, "/admin", "admin"),
            (Kind::Prefix, "/", "open"),
        ];
        let router = build_router(&rules, position, None);
        let pipelines = pipeline::all();
        let mut seen = Pipelines::default();
        walk(
            &PIPELINE_UNITS,
            length,
            &mut "/".to_owned(),
            &mut |target| {
                seen.enumerated += 1;
                if target.starts_with("/admin") {
                    return;
                }
                let under: Vec<usize> = (0..pipelines.len())
                    .filter(|&index| {
                        pipelines[index].1(target.as_bytes())
                            .is_some_and(|path| path.starts_with(b"/admin"))
                    })
                    .collect();
                if under.is_empty() {
                    return;
                }
                for &index in &under {
                    seen.crossing[index] += 1;
                }
                if lookup(&router, target) == Ok(Some("open".to_owned())) {
                    let names = under.iter().map(|&index| pipelines[index].0).collect();
                    seen.survivors.push((target.to_owned(), names));
                }
            },
        );
        seen
    }

    /// No target that a backend pipeline modelled apart from the readings
    /// ([`pipeline`]) serves under a protected `/admin` is routed to the open
    /// `/` without a 400: every target of up to six units of
    /// [`PIPELINE_UNITS`] in the trie, of up to five in the pre and post
    /// lists, and, as rows, the classes that take more units: the WHATWG
    /// finding at seven, and a target parsed, decoded and normalized again at
    /// eleven.
    #[test]
    fn no_pipeline_serves_a_protected_path_from_another_rule() {
        for (position, length) in [(Position::Tree, 6), (Position::Pre, 5), (Position::Post, 5)] {
            let seen = check_pipelines(position, length);
            eprintln!(
                "{position:?}, up to {length} units: {} targets, {:?} crossing, {} survivors",
                seen.enumerated,
                seen.crossing,
                seen.survivors.len()
            );
            assert!(seen.crossing.iter().all(|&count| count > 0), "{seen:?}");
            assert!(
                seen.survivors.is_empty(),
                "{position:?}: {:#?}",
                seen.survivors
            );
        }
        let pipelines = pipeline::all();
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [
                (Kind::Prefix, "/admin", "admin"),
                (Kind::Prefix, "/", "open"),
            ];
            let router = build_router(&rules, position, None);
            for target in [
                "/a%2Fa/..\\admin/secret.txt",
                "/a%2Fa\\..\\admin/secret.txt",
                "/a%5Ca/..\\admin/secret.txt",
                "/a%5Ca\\..\\admin/secret.txt",
                "/a%2Fa/../x%2F..%2Fadmin/secret.txt",
            ] {
                assert!(
                    pipelines.iter().any(|(_, read)| {
                        read(target.as_bytes()).is_some_and(|path| path.starts_with(b"/admin"))
                    }),
                    "{target:?} is served under `/admin`",
                );
                assert_eq!(
                    lookup(&router, target),
                    Err(()),
                    "{target:?} at {position:?}"
                );
            }
        }
    }

    /// The empty path of `http://h?x`, which kawa hands over as `?x`, is
    /// looked up as `/?x` (RFC 3986 §6.2.3): beside a frontend whose `path`
    /// is omitted, it reaches the protected `/` the backend serves it under.
    /// A route not found still names the path as sent. An empty path, which
    /// neither kawa (it writes `/`) nor the HTTP/2 decoder (it refuses an
    /// empty `:path`) hands over, keeps matching only the omitted path.
    #[test]
    fn a_bare_query_is_looked_up_under_the_root() {
        for position in [Position::Pre, Position::Tree, Position::Post] {
            let rules = [(Kind::Prefix, "/", "protected"), (Kind::Prefix, "", "open")];
            let router = build_router(&rules, position, None);
            for target in ["?x", "?/../admin/secret.txt", "?", "/", "/x"] {
                assert_eq!(
                    lookup(&router, target),
                    Ok(Some("protected".to_owned())),
                    "{target:?} at {position:?}"
                );
            }
            assert_eq!(lookup(&router, ""), Ok(Some("open".to_owned())));
        }
        let router = build_router(&[(Kind::Prefix, "/admin", "admin")], Position::Tree, None);
        match router.lookup(HOST, "?x", &Method::Get) {
            Err(RouterError::RouteNotFound { path, .. }) => assert_eq!(path, "?x"),
            other => panic!("?x: {other:?}"),
        }
    }

    /// The allocations of one lookup on the route table of
    /// `crates/lib/benches/router_lookup.rs`, counted per thread by
    /// `crate::test_allocations`, and the lookups of the check, counted by
    /// `CHECK_LOOKUPS`. A stable target allocates what the raw lookup
    /// allocated before the divergence check existed (2, measured on
    /// 118e2aede with that bench's counting allocator), on a listener holding
    /// a pattern some reading rewrites too, and so does a raw byte above
    /// 0x7F; a target holding a dot segment and a doubled slash and no escape
    /// costs what it cost before the decodings past the canonical form (15,
    /// measured on 06132a3b7), and no URL stage runs for it. An escape the
    /// canonical form keeps and `Escapes` decodes (`%20`, `%C3%A9`) costs one
    /// lookup and one allocation more, its five readings being read alike
    /// ([`read_alike`]). A raw `\` costs one lookup and two allocations
    /// more: its readings after `Backslash`, read alike, and the form
    /// [`Stage::UrlPath`] leaves, whose lookup repeats theirs. The target
    /// whose twenty readings at [`Stage::AsSent`] are all distinct holds a
    /// dot segment beside `%2F`, so [`Stage::UrlPath`] computes its forms
    /// too, every one a repeat: twenty lookups and 67 allocations.
    /// [`EVERY_LOOKUP_DISTINCT`] costs the bound, [`MAX_CHECK_LOOKUPS`]
    /// lookups, and 67 allocations. `//cdn/img.png`, two leading slashes
    /// whose readings all agree, costs what it cost before the decodings past
    /// the canonical form (two lookups and 10 allocations, measured on
    /// 06132a3b7): the lookups of its two distinct forms, `/cdn/img.png` and
    /// the target as sent. A dot segment written `%2e`, in a target holding no
    /// run of `/` and no dot segment written `.`, costs one allocation more
    /// than before (16, where 06132a3b7 made 15, measured there): the decoded
    /// copy [`read_alike`] makes before it finds that the readings differ.
    /// The path of almost 16 KiB of the bench, [`EVERY_LOOKUP_DISTINCT`]
    /// followed by a unit repeated, costs the bound and 67 allocations (5
    /// lookups and 10 allocations on 06132a3b7, measured there). Every count
    /// is exact: the allocations are counted on this thread only.
    #[test]
    fn a_lookup_allocates_what_the_raw_lookup_did() {
        const RAW_LOOKUP_ALLOCATIONS: usize = 2;
        const NON_CANONICAL_LOOKUP_ALLOCATIONS: usize = 15;
        const ESCAPED_LOOKUP_ALLOCATIONS: usize = 3;
        const BACKSLASH_LOOKUP_ALLOCATIONS: usize = 4;
        const TWENTY_LOOKUP_ALLOCATIONS: usize = 67;
        const EVERY_LOOKUP_ALLOCATIONS: usize = 67;
        const DOUBLE_SLASH_LOOKUP_ALLOCATIONS: usize = 10;
        const ESCAPED_DOT_LOOKUP_ALLOCATIONS: usize = 16;
        const LONG_LOOKUP_ALLOCATIONS: usize = 67;
        // The "long_separators_and_dots" path of the bench.
        const LONG_UNIT: &str = "/a%2Fb%5Cc\\d/./e//..";
        let mut long = String::from(EVERY_LOOKUP_DISTINCT);
        while long.len() + LONG_UNIT.len() <= 16 * 1024 {
            long.push_str(LONG_UNIT);
        }
        let route_table = |with_rewritten_pattern: bool| {
            let mut router = Router::new();
            let any_method = MethodRule::new(None);
            for i in 0..1000 {
                assert!(router.add_tree_rule(
                    format!("app-{i}.example.com").as_bytes(),
                    &PathRule::Prefix("/".to_owned()),
                    &any_method,
                    &Route::ClusterId(format!("app-{i}").into()),
                ));
            }
            for path in ["/", "/admin", "/internal", "/api", "/static"] {
                assert!(router.add_tree_rule(
                    HOST.as_bytes(),
                    &PathRule::Prefix(path.to_owned()),
                    &any_method,
                    &Route::ClusterId(path.into()),
                ));
            }
            if with_rewritten_pattern {
                assert!(router.add_tree_rule(
                    b"app-0.example.com",
                    &PathRule::Prefix("/%61pi".to_owned()),
                    &any_method,
                    &Route::ClusterId("encoded".into()),
                ));
            }
            router
        };
        // (route table, target, allocations, lookups of the check) per request.
        for (router, target, budget, check_lookups) in [
            (
                route_table(false),
                "/static/js/app.min.js?v=3",
                RAW_LOOKUP_ALLOCATIONS,
                0,
            ),
            (
                route_table(false),
                "/static/./js//app.min.js?v=3",
                NON_CANONICAL_LOOKUP_ALLOCATIONS,
                4,
            ),
            (
                route_table(true),
                "/static/js/app.min.js?v=3",
                RAW_LOOKUP_ALLOCATIONS,
                1,
            ),
            (
                route_table(false),
                "/files/my%20file.txt",
                ESCAPED_LOOKUP_ALLOCATIONS,
                1,
            ),
            (
                route_table(false),
                "/caf%C3%A9/menu",
                ESCAPED_LOOKUP_ALLOCATIONS,
                1,
            ),
            (
                route_table(false),
                "/caf\u{e9}/menu",
                RAW_LOOKUP_ALLOCATIONS,
                0,
            ),
            (
                route_table(false),
                "/files/a\\b.txt",
                BACKSLASH_LOOKUP_ALLOCATIONS,
                1,
            ),
            (
                route_table(false),
                "/static/%61//../b//./c/%40%2F%5C",
                TWENTY_LOOKUP_ALLOCATIONS,
                20,
            ),
            (
                route_table(false),
                EVERY_LOOKUP_DISTINCT,
                EVERY_LOOKUP_ALLOCATIONS,
                MAX_CHECK_LOOKUPS,
            ),
            (
                route_table(false),
                "//cdn/img.png",
                DOUBLE_SLASH_LOOKUP_ALLOCATIONS,
                2,
            ),
            (
                route_table(false),
                "/static/%2e/js/app.min.js?v=3",
                ESCAPED_DOT_LOOKUP_ALLOCATIONS,
                2,
            ),
            (
                route_table(false),
                long.as_str(),
                LONG_LOOKUP_ALLOCATIONS,
                MAX_CHECK_LOOKUPS,
            ),
        ] {
            let requests = 100;
            let before = crate::test_allocations::allocations();
            let lookups_before = CHECK_LOOKUPS.with(std::cell::Cell::get);
            for _ in 0..requests {
                let routed = router.lookup(HOST, target, &Method::Get);
                assert!(routed.is_ok(), "{target:?} routes");
                std::hint::black_box(routed.ok());
            }
            let allocations = crate::test_allocations::allocations() - before;
            let lookups = CHECK_LOOKUPS.with(std::cell::Cell::get) - lookups_before;
            eprintln!(
                "{target:?}: {allocations} allocations and {lookups} check lookups over {requests} requests"
            );
            assert_eq!(
                allocations,
                budget * requests,
                "{target:?}: {allocations} allocations over {requests} requests",
            );
            assert_eq!(lookups, check_lookups * requests, "{target:?}");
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
    /// (`crates/proto/src/router/mod.rs`), uncount every rule the `retain` sees with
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
    /// `DomainRule::yields_to_relative_twin` (`crates/proto/src/router/mod.rs`),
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
