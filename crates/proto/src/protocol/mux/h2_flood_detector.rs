//! H2 flood/abuse detection for [`super::h2::ConnectionH2`] — the CVE-2023-44487
//! (Rapid Reset), CVE-2024-27316 (CONTINUATION flood) and CVE-2025-8671
//! ("MadeYouReset") mitigations, plus the PING/SETTINGS/empty-DATA/stream-0
//! WINDOW_UPDATE rate limits and the general glitch counter.
//!
//! Groups [`H2FloodConfig`] (the CVE-tagged thresholds), [`H2FloodViolation`]
//! (what a tripped threshold reports back) and [`H2FloodDetector`] (the
//! counters themselves) behind the same closed-API shape
//! [`super::hpack_state::HpackState`], [`super::h2_flow_control::H2FlowControl`]
//! and [`super::h2_stream_table::H2StreamTable`] established in the three
//! prior extraction steps. Every `H2FloodDetector` field is private to this
//! module; `ConnectionH2` reaches them only through the accessor/mutator
//! methods declared below — `check_flood_or_return!` and the per-frame
//! `record_*` calls in `h2.rs` are the only way counters move.
//!
//! `H2FloodConfig` follows the same "closed API" shape: its fields are
//! private and [`H2FloodConfig::new`] is the only way to build one, even
//! though the type itself is `pub` because `crates/proto/src/http.rs` and
//! `crates/proto/src/https.rs` hand it their listener configuration.
//! `MAX_HEADER_LIST_SIZE` (the compile-time default for
//! `H2FloodConfig::max_header_list_size`) is not declared here but in
//! `kawa::h2::settings` (`crates/kawa/src/protocol/h2/settings.rs`), which
//! `h2.rs` re-exports: `kawa::h2::converter` and `pkawa.rs` also use it, as a general
//! HPACK encode/decode safety ceiling, independent of any one connection's
//! configured value. This module reaches it via
//! `super::h2::MAX_HEADER_LIST_SIZE`, same as `pkawa.rs` does.
//!
//! The fields were `pub` until sozu-proxy/sozu#1418, and that is exactly what
//! went wrong: `crates/proto/src/http.rs`/`crates/proto/src/https.rs` built `H2FloodConfig` with
//! a raw struct literal and never called `H2FloodConfig::new`, so the `.max(1)`
//! clamp below was bypassed on the only production path that carries
//! operator-configured thresholds — only `Default::default()`'s compile-time
//! constants, which never needed validation, went through it. An operator
//! setting a threshold to zero got it unclamped, and since `check_flood`
//! compares `count > threshold`, the first event that counter saw was already
//! a violation — for `max_header_list_size`/`max_header_fields`, which are
//! also the HPACK decode budget, that is every request on the listener; for a
//! per-window or lifetime frame counter, the first client that sends the frame
//! it counts. Private fields make that literal a compile error instead of a
//! comment, which is what the three sibling extractions
//! (`hpack_state`, `h2_flow_control`, `h2_stream_table`) already did for their
//! own invariants.
//!
//! This module owns exactly what `check_flood` polices:
//!
//! - Per-window rate counters (`rst_stream_count`, `ping_count`,
//!   `settings_count`, `empty_data_count`, `window_update_stream0_count`,
//!   `glitch_count`), half-decayed by [`H2FloodDetector::check_flood`] every
//!   [`FLOOD_WINDOW_DURATION`] rather than reset to zero, so a
//!   burst-then-wait attacker cannot escape by timing a pause exactly at the
//!   window edge.
//! - Connection-lifetime RST counters (`total_rst_received_lifetime`,
//!   `total_abusive_rst_received_lifetime`, `total_rst_streams_emitted_lifetime`).
//!   Each trips only once it exceeds both its configured floor and a share of
//!   `streams_opened` — the streams a backend answered, see that field — so a
//!   long-lived connection never accumulates benign cancels toward a fixed
//!   ceiling. The two pre-response counters share one ratio — more resets
//!   before a response than `streams_opened`, i.e. more than half of all
//!   backend-routed streams reset before their response — and cap a peer that stays
//!   under the per-window threshold forever. The received-RST counter's ratio
//!   counts the resets outside the pre-response count — after a response
//!   started, or of a stream already gone — against `streams_opened`; a
//!   stream reset after its response is counted in `streams_opened` before
//!   the check, so cancelling answered streams never exceeds it.
//! - Never-decaying PING and SETTINGS lifetime ceilings
//!   (`total_ping_received_lifetime`, `total_settings_received_lifetime`).
//! - The stream-0 WINDOW_UPDATE credit (`window_update_stream0_credit`): each
//!   DATA frame the proxy sends entitles the peer to two connection-level
//!   WINDOW_UPDATEs that are not counted, so only unsolicited ones reach the
//!   per-window threshold.
//! - The per-header-block CONTINUATION accounting (`continuation_count`,
//!   `accumulated_header_size`), reset by [`H2FloodDetector::reset_continuation`]
//!   once a block completes.
//! - The soft stream-refusal state ([`H2FloodDetector::refuses_new_streams`]):
//!   before the pre-response cap trips, the connection refuses new client
//!   streams with `REFUSED_STREAM` (RFC 9113 §8.7) and keeps serving the open
//!   ones. It reads the counters above and moves none of them.
//!
//! ## Clock
//!
//! The detector reads none. Its one constructor and every check take `now`,
//! which `ConnectionH2` gives from its snapshot (LIFECYCLE.md invariant 20).
//!
//! ## Determinism — there is none to fix, because there is no collection
//!
//! Enumerated by reading every field, not by grepping `.iter()/.keys()/
//! .values()/.drain()` (which is what missed the two leaks the prior two
//! extractions each found — both were a bare `for (&k, &v) in &map` loop).
//! `H2FloodDetector` holds no map, set, or `Vec` at all: every field is a
//! scalar counter (`u32`/`u64`), a `Copy` config struct, or a single
//! `Instant`. `check_flood`'s `.or_else()` chain — which counter is checked,
//! and therefore which violation is reported first when several are
//! simultaneously over threshold — is a fixed sequence written directly into
//! the source text, not an iteration over anything whose order could vary
//! between two runs of the same binary. There is nothing here for a
//! `BTreeMap` conversion to fix, unlike `h2_flow_control::H2FlowControl`'s
//! `pending_window_updates` or `h2_stream_table::H2StreamTable`'s
//! `stream_last_activity_at`/`stream_fc_stalled_since`.
//!
//! ## Security counters — every increment is an unmodified relocation
//!
//! This module implements the CVE-2023-44487 (Rapid Reset), CVE-2024-27316
//! (CONTINUATION flood) and CVE-2025-8671 (MadeYouReset) mitigations, plus
//! the PING/SETTINGS/empty-DATA/stream-0-WINDOW_UPDATE rate limits. Every
//! counter's increment operator moved verbatim — same `+=` vs
//! `.saturating_add(...)` choice per field as before this extraction, not
//! normalized to one or the other — and every threshold comparison in
//! `check_flood` is character-for-character the same `count > threshold`
//! check against the same field and the same [`H2FloodConfig`] value. (Two
//! later, deliberate changes depart from that relocation: the three RST caps
//! compare against the streams a backend answered as well as their floor, and stream-0
//! WINDOW_UPDATEs answering sent DATA spend credit instead of counting.) The
//! `record_*` methods below (`record_glitch`, `record_continuation_frame`,
//! `record_empty_data_frame`, `record_rst_stream_window`,
//! `record_settings_frame`, `record_ping_frame`,
//! `record_window_update_stream0`) are new only in the sense that they give
//! the previously-inline `self.flood_detector.<field> += 1` (or
//! `.saturating_add`) sequences a name; the arithmetic inside each is the
//! same statement that used to sit at the `h2.rs` call site, now paired with
//! the same before/after `debug_assert!` that call site carried (or, for
//! `record_glitch`'s five call sites, a new symmetric one — those five
//! previously had no before/after assert at all, unlike every sibling
//! counter; adding it only makes `record_glitch` consistent with its
//! siblings and cannot change release behaviour, since `debug_assert!`
//! compiles to nothing outside debug/test builds).
//! `H2FloodConfig::new`'s `.max(1)` clamp (every threshold is at least 1, so
//! a zero-threshold misconfiguration cannot make the detector trip on the
//! very first frame) is unchanged in what it computes; sozu-proxy/sozu#1418
//! only changed who reaches it, by making the constructor the sole entry.

use std::time::Instant;

use super::{h2::MAX_HEADER_LIST_SIZE, parser::H2Error};

// ── Flood Detection Thresholds (CVE mitigations) ────────────────────────────

/// Default maximum RST_STREAM frames per window (CVE-2023-44487 Rapid Reset +
/// CVE-2019-9514).
///
/// The window half-decays, so a threshold `T` admits a burst of `T` and a
/// sustained rate of about `T/2` per second. 2000 is above nghttp2's burst of
/// 1000 (`NGHTTP2_DEFAULT_STREAM_RESET_BURST`, `lib/nghttp2_session.h`, rate
/// 33/s): one browser tab closing cancels up to `h2_max_concurrent_streams`
/// (100) streams at once, and several tabs share one coalesced connection.
/// The Rapid Reset signature itself — resets before the response starts — is
/// bounded much earlier by [`DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME`].
const DEFAULT_MAX_RST_STREAM_PER_WINDOW: u32 = 2000;
/// Floor of the connection-lifetime cap on RST_STREAM frames received
/// (CVE-2023-44487 Rapid Reset).
///
/// The cap trips once the count exceeds this floor AND the resets received
/// after a response started or on a stream already gone exceed the streams a
/// backend answered on the connection (`H2FloodDetector`'s `streams_opened`).
/// Pre-response resets are left to
/// [`DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME`], and a stream reset after its
/// response started counts as answered before the check, so a client that
/// cancels answered streams never trips it.
const DEFAULT_MAX_RST_STREAM_LIFETIME: u64 = 200_000;
/// Floor of the cap on RST_STREAM frames received BEFORE the backend
/// response started — the cheap-for-client / expensive-for-us resets that
/// characterise Rapid Reset (CVE-2023-44487).
///
/// The cap trips once the count exceeds this floor AND pre-response resets
/// outnumber the streams a backend answered on the connection — more than
/// half of the backend-routed streams reset before their response: the shape of Envoy's premature-reset
/// guard (`ConnectionManagerImpl::maybeDrainDueToPrematureResets`,
/// `source/common/http/conn_manager_impl.cc`, which closes a connection once
/// at least half of its streams, and at least 250 of 500, were reset
/// prematurely). A browser that cancels prefetches or an SPA that aborts
/// requests while navigating stays far below half; a Rapid Reset client,
/// which resets every stream it opens, trips just past the floor.
const DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME: u64 = 1000;
/// Floor of the cap on **peer-provoked** RST_STREAM frames the server emits
/// (CVE-2025-8671 — "MadeYouReset"). Distinct from
/// [`DEFAULT_MAX_RST_STREAM_LIFETIME`] which caps *received* RSTs
/// (CVE-2023-44487 Rapid Reset).
///
/// MadeYouReset has the server talk itself into flooding: the attacker sends
/// legitimate-looking frames that force the server to emit RST_STREAM (content
/// -length mismatch, header parse error, rejected priority, zero-increment
/// `WINDOW_UPDATE` on an open stream, …). Each forced RST costs the server a
/// header-decode, kawa buffer setup and frame serialisation; uncapped, it
/// becomes the same class of DoS as Rapid Reset but with a flipped emission
/// direction.
///
/// Only resets the peer provoked count — never one Sōzu decides on its own
/// (idle reaper `CANCEL`, `REFUSED_STREAM` from its own concurrency limit or
/// buffer pool, `STREAM_CLOSED` for DATA on a closed stream, converter
/// `INTERNAL_ERROR` on a backend failure). The cap trips once the count
/// exceeds this floor AND pre-response resets outnumber the streams a backend
/// answered, the same shape as
/// [`DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME`]. hyper's `h2` caps the same
/// class at a flat 1024 per connection (`DEFAULT_LOCAL_RESET_COUNT_MAX`,
/// `src/proto/mod.rs`); a MadeYouReset client provokes one reset per stream
/// and trips here just past the floor.
const DEFAULT_MAX_RST_STREAM_EMITTED_LIFETIME: u64 = 10_000;
/// Default maximum PING frames per window (CVE-2019-9512 Ping Flood)
const DEFAULT_MAX_PING_PER_WINDOW: u32 = 2000;
/// Absolute lifetime cap on PING frames received on a single connection.
/// Mirrors DEFAULT_MAX_RST_STREAM_LIFETIME — generous for legitimate
/// keep-alives but trips on sustained low-rate abuse (CVE-2019-9512).
const DEFAULT_MAX_PING_LIFETIME: u32 = 200_000;
/// Default maximum SETTINGS frames per window (CVE-2019-9515 Settings Flood)
const DEFAULT_MAX_SETTINGS_PER_WINDOW: u32 = 1000;
/// Absolute lifetime cap on SETTINGS frames received on a single connection.
/// Mirrors DEFAULT_MAX_RST_STREAM_LIFETIME — generous for legitimate
/// renegotiations but trips on sustained low-rate abuse (CVE-2019-9515).
const DEFAULT_MAX_SETTINGS_LIFETIME: u32 = 200_000;
/// Default maximum empty DATA frames per window (CVE-2019-9518 Empty Frames)
const DEFAULT_MAX_EMPTY_DATA_PER_WINDOW: u32 = 2000;
/// Default maximum **unsolicited** connection-level (stream 0) WINDOW_UPDATE
/// frames per sliding window — those not answering DATA the proxy sent.
/// Non-zero stream-0 WINDOW_UPDATE frames are otherwise uncounted by the
/// generic glitch detector — a peer could burn proxy CPU by sending millions
/// of legal-looking stream-0 WINDOW_UPDATEs.
///
/// A peer returns connection credit as it consumes DATA, at whatever cadence
/// it likes (RFC 9113 §6.9): one per DATA frame, one per half window, … A
/// flat per-second count therefore trips on any download fast enough —
/// a peer with a 64 KiB window acking every 32 KiB at a few MB/s, or a Sōzu
/// in front acking every 8 MiB of its 16 MiB window on a fast link. Each DATA
/// frame the proxy sends instead earns
/// [`WINDOW_UPDATE_STREAM0_CREDIT_PER_DATA_FRAME`] stream-0 updates that are
/// not counted; only the excess reaches this threshold. Envoy bounds the same
/// frame the same way (`max_inbound_window_update_frames_per_data_frame_sent`,
/// `api/envoy/config/core/v3/protocol.proto`).
const DEFAULT_MAX_WINDOW_UPDATE_STREAM0_PER_WINDOW: u32 = 2000;
/// Stream-0 WINDOW_UPDATE frames each DATA frame the proxy sends entitles the
/// peer to without counting toward
/// [`DEFAULT_MAX_WINDOW_UPDATE_STREAM0_PER_WINDOW`].
///
/// One is enough for a peer that acknowledges every frame; Envoy notes that
/// implementations estimating bandwidth need at least two
/// (`max_inbound_window_update_frames_per_data_frame_sent`,
/// `api/envoy/config/core/v3/protocol.proto`).
const WINDOW_UPDATE_STREAM0_CREDIT_PER_DATA_FRAME: u64 = 2;
/// Default maximum CONTINUATION frames per header block (CVE-2024-27316)
const DEFAULT_MAX_CONTINUATION_FRAMES: u32 = 20;
/// Default maximum HPACK dynamic table size (SETTINGS_HEADER_TABLE_SIZE)
/// accepted from the peer. 64 KB is well above the RFC default of 4 KB
/// while preventing a malicious peer from advertising up to 4 GB.
const DEFAULT_MAX_HEADER_TABLE_SIZE: u32 = 65536;
/// Default maximum number of materialized header fields per request/response —
/// HPACK fields plus expanded cookie crumbs (RFC 9113 §8.2.3). Bounds the HPACK
/// indexed-reference "header bomb": each 1-byte indexed reference materializes a
/// `Pair` of per-entry bookkeeping, so an attacker amplifies wire bytes into
/// allocation. RFC 9113 §6.5.2's +32-octet/field accounting alone caps this at
/// ~2048 fields for a 64 KB list; this explicit count cap is the tighter,
/// upstream-matching defense (cf. nginx `max_headers`, Apache `LimitRequestFields`).
const DEFAULT_MAX_HEADER_FIELDS: u32 = 128;
/// Default share, in percent, of the pre-response RST_STREAM cap's floor
/// ([`DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME`]) at which a connection starts
/// refusing new client streams with `REFUSED_STREAM` instead of waiting for
/// the cap itself, which ends the connection with
/// `GOAWAY(ENHANCE_YOUR_CALM)` and every stream on it.
///
/// A refused stream did no work, so RFC 9113 §8.7 lets the client retry it.
/// `0` disables the soft state; `100` or more has the same effect, since the
/// cap itself trips first.
///
/// The per-window RST_STREAM rate ([`DEFAULT_MAX_RST_STREAM_PER_WINDOW`]) has
/// no soft threshold. It counts every reset, answered streams included, and
/// with its half-decay a client sustaining half the rate never reaches the
/// limit: a soft threshold there would refuse streams of clients the limit
/// never cuts off.
const DEFAULT_STREAM_REFUSAL_PERCENT: u32 = 50;
/// Duration of the sliding window for rate-based flood counters
const FLOOD_WINDOW_DURATION: std::time::Duration = std::time::Duration::from_secs(1);
/// Default maximum general anomaly count before triggering ENHANCE_YOUR_CALM.
///
/// Half-decaying like the other rate counters: a burst of 2000 or about 1000
/// per second sustained. Stream-close races are routine on a busy
/// connection — a `WINDOW_UPDATE` or `RST_STREAM` crossing the response's
/// `END_STREAM`, the DATA a client had in flight on a stream Sōzu reset —
/// and one cancelled upload with its full 64 KiB stream window in flight
/// is about four of them in 16 KiB frames, more in smaller ones. nghttp2
/// budgets glitches at a 10 000 burst and 330 per second
/// (`NGHTTP2_DEFAULT_GLITCH_BURST` / `_RATE`, `lib/nghttp2_session.h`).
const DEFAULT_MAX_GLITCH_COUNT: u32 = 2000;

/// Configurable thresholds for H2 flood detection.
///
/// All values have safe defaults matching the compile-time constants.
/// When configured via listener config, `None` values fall back to these defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H2FloodConfig {
    /// Maximum RST_STREAM frames per second window (CVE-2023-44487, CVE-2019-9514)
    max_rst_stream_per_window: u32,
    /// Maximum PING frames per second window (CVE-2019-9512)
    max_ping_per_window: u32,
    /// Maximum SETTINGS frames per second window (CVE-2019-9515)
    max_settings_per_window: u32,
    /// Maximum empty DATA frames per second window (CVE-2019-9518)
    max_empty_data_per_window: u32,
    /// Maximum unsolicited connection-level (stream 0) WINDOW_UPDATE frames
    /// per sliding window — those beyond the credit DATA frames sent earn
    /// ([`WINDOW_UPDATE_STREAM0_CREDIT_PER_DATA_FRAME`] each). Caps the CPU
    /// cost of a peer sending a flood of non-zero stream-0 WINDOW_UPDATEs —
    /// each is individually legal so the generic glitch counter does not trip,
    /// yet millions per connection still burn server CPU parsing and updating
    /// the flow window.
    max_window_update_stream0_per_window: u32,
    /// Maximum CONTINUATION frames per header block (CVE-2024-27316)
    max_continuation_frames: u32,
    /// Maximum accumulated protocol anomalies before ENHANCE_YOUR_CALM
    max_glitch_count: u32,
    /// Floor of the connection-lifetime cap on RST_STREAM frames received
    /// (CVE-2023-44487): trips when the count exceeds this floor and the
    /// resets received after a response started or on a stream already gone
    /// exceed the streams a backend answered on the connection.
    max_rst_stream_lifetime: u64,
    /// Floor of the cap on "abusive" (pre-response-start) RST_STREAM frames —
    /// the Rapid Reset signature (CVE-2023-44487): trips when the count
    /// exceeds this floor and pre-response resets outnumber the streams a
    /// backend answered.
    max_rst_stream_abusive_lifetime: u64,
    /// Floor of the cap on **peer-provoked** RST_STREAM frames the server
    /// emits (CVE-2025-8671 "MadeYouReset"): trips when the count exceeds
    /// this floor and pre-response resets outnumber the streams a backend
    /// answered. Resets Sōzu decides on
    /// its own and graceful `NoError` cancels are not counted.
    max_rst_stream_emitted_lifetime: u64,
    /// Maximum accumulated HPACK-decoded header list size per request
    /// (SETTINGS_MAX_HEADER_LIST_SIZE, RFC 9113 §6.5.2).
    max_header_list_size: u32,
    /// Maximum HPACK dynamic table size (SETTINGS_HEADER_TABLE_SIZE) accepted
    /// from the peer. Caps the value the peer advertises in SETTINGS frames to
    /// prevent unbounded HPACK encoder memory growth.
    max_header_table_size: u32,
    /// Maximum number of materialized header fields, enforced per HEADERS block
    /// and (independently) per trailers block — HPACK fields plus expanded
    /// cookie crumbs (RFC 9113 §8.2.3). Bounds the HPACK indexed-reference
    /// header bomb, where many 1-byte indexed references each materialize a
    /// `Pair` of per-entry bookkeeping.
    max_header_fields: u32,
    /// Share, in percent, of the pre-response cap's floor at which new client
    /// streams are refused with `REFUSED_STREAM` (see
    /// [`H2FloodDetector::refuses_new_streams`]). Not clamped: `0`
    /// disables the soft state, and `100` or more never engages it before
    /// the limit itself trips.
    stream_refusal_percent: u32,
}

impl Default for H2FloodConfig {
    fn default() -> Self {
        Self {
            max_rst_stream_per_window: DEFAULT_MAX_RST_STREAM_PER_WINDOW,
            max_ping_per_window: DEFAULT_MAX_PING_PER_WINDOW,
            max_settings_per_window: DEFAULT_MAX_SETTINGS_PER_WINDOW,
            max_empty_data_per_window: DEFAULT_MAX_EMPTY_DATA_PER_WINDOW,
            max_window_update_stream0_per_window: DEFAULT_MAX_WINDOW_UPDATE_STREAM0_PER_WINDOW,
            max_continuation_frames: DEFAULT_MAX_CONTINUATION_FRAMES,
            max_glitch_count: DEFAULT_MAX_GLITCH_COUNT,
            max_rst_stream_lifetime: DEFAULT_MAX_RST_STREAM_LIFETIME,
            max_rst_stream_abusive_lifetime: DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME,
            max_rst_stream_emitted_lifetime: DEFAULT_MAX_RST_STREAM_EMITTED_LIFETIME,
            max_header_list_size: MAX_HEADER_LIST_SIZE as u32,
            max_header_table_size: DEFAULT_MAX_HEADER_TABLE_SIZE,
            max_header_fields: DEFAULT_MAX_HEADER_FIELDS,
            stream_refusal_percent: DEFAULT_STREAM_REFUSAL_PERCENT,
        }
    }
}

impl H2FloodConfig {
    /// Create a validated config, clamping all thresholds to at least 1.
    /// Zero thresholds would cause immediate flood detection on any frame.
    ///
    /// With [`Self::from_optional`], this is the **only** way to build an
    /// `H2FloodConfig`: the fields above are private, so the clamp below cannot
    /// be routed around by a raw struct literal the way `crates/proto/src/http.rs` and
    /// `crates/proto/src/https.rs` used to route around it (sozu-proxy/sozu#1418).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        max_rst_stream_per_window: u32,
        max_ping_per_window: u32,
        max_settings_per_window: u32,
        max_empty_data_per_window: u32,
        max_window_update_stream0_per_window: u32,
        max_continuation_frames: u32,
        max_glitch_count: u32,
        max_rst_stream_lifetime: u64,
        max_rst_stream_abusive_lifetime: u64,
        max_rst_stream_emitted_lifetime: u64,
        max_header_list_size: u32,
        max_header_table_size: u32,
        max_header_fields: u32,
        stream_refusal_percent: u32,
    ) -> Self {
        let config = Self {
            max_rst_stream_per_window: max_rst_stream_per_window.max(1),
            max_ping_per_window: max_ping_per_window.max(1),
            max_settings_per_window: max_settings_per_window.max(1),
            max_empty_data_per_window: max_empty_data_per_window.max(1),
            max_window_update_stream0_per_window: max_window_update_stream0_per_window.max(1),
            max_continuation_frames: max_continuation_frames.max(1),
            max_glitch_count: max_glitch_count.max(1),
            max_rst_stream_lifetime: max_rst_stream_lifetime.max(1),
            max_rst_stream_abusive_lifetime: max_rst_stream_abusive_lifetime.max(1),
            max_rst_stream_emitted_lifetime: max_rst_stream_emitted_lifetime.max(1),
            max_header_list_size: max_header_list_size.max(1),
            max_header_table_size: max_header_table_size.max(1),
            max_header_fields: max_header_fields.max(1),
            // Not clamped: every value has a meaning, `0` included.
            stream_refusal_percent,
        };
        // Post-condition: every threshold is clamped to at least 1. A zero
        // threshold would make `check_flood`/`record_rst_*` trip on the very
        // first frame (count > 0 > threshold), turning a legitimate connection
        // into an immediate GOAWAY. This is the central invariant the clamps
        // above exist to enforce — assert it rather than trusting the `.max(1)`
        // chain stays correct under future edits.
        debug_assert!(
            config.max_rst_stream_per_window >= 1
                && config.max_ping_per_window >= 1
                && config.max_settings_per_window >= 1
                && config.max_empty_data_per_window >= 1
                && config.max_window_update_stream0_per_window >= 1
                && config.max_continuation_frames >= 1
                && config.max_glitch_count >= 1,
            "every u32 flood threshold must be clamped to >= 1"
        );
        debug_assert!(
            config.max_rst_stream_lifetime >= 1
                && config.max_rst_stream_abusive_lifetime >= 1
                && config.max_rst_stream_emitted_lifetime >= 1
                && config.max_header_list_size >= 1
                && config.max_header_table_size >= 1
                && config.max_header_fields >= 1,
            "every lifetime/size flood threshold must be clamped to >= 1"
        );
        config
    }

    /// Build a validated config from a listener's per-knob overrides: each
    /// `None` takes the compile-time default, then [`Self::new`] clamps.
    /// Mirrors [`super::h2::H2ConnectionConfig::from_optional`], which the
    /// adjacent `get_h2_connection_config` already uses for the connection
    /// knobs read out of the very same listener config.
    ///
    /// This is what `crates/proto/src/http.rs` and `crates/proto/src/https.rs` call. They used to
    /// spell the same `unwrap_or(default)` table into a raw struct literal,
    /// which skipped `new` and therefore skipped the clamp on the one
    /// production path that carries operator-set thresholds
    /// (sozu-proxy/sozu#1418). A zero that survives to here does not disable a
    /// check, it makes the first event its counter sees a violation, and how
    /// far that reaches depends on the knob: `max_header_list_size` and
    /// `max_header_fields` are also the HPACK decode budget
    /// `kawa::h2::headers::decode_head` enforces, so `0` refuses every
    /// request on the listener with `ENHANCE_YOUR_CALM` — per stream for a
    /// header block that fits one HEADERS frame, and as a connection
    /// `GOAWAY` for one that spans CONTINUATION frames, where
    /// `H2FloodDetector::record_continuation_frame` lifts
    /// `accumulated_header_size` above the zero threshold and
    /// `check_flood_or_return!` (`crates/proto/src/protocol/mux/h2.rs`) fires.
    /// `max_rst_stream_per_window = 0` (and every other per-window or
    /// lifetime frame counter) is inert until a client actually sends the
    /// frame it counts — `check_flood` compares `count > threshold`, and
    /// `0 > 0` is false.
    ///
    /// Every door that STATES a listener configuration now rejects an
    /// out-of-range knob outright — the configuration file and
    /// `sozu listener <protocol> add` via `ConfigError::H2ThresholdBelowMinimum`
    /// (`crates/command/src/config.rs`), `UpdateHttp(s)Listener` and a raw protobuf
    /// `Add{Http,Https}Listener` via `crates/command/src/state.rs`'s four
    /// `validate_h2_flood_knobs_*` — so the operator is told which key to fix
    /// rather than having their stated value silently rewritten. The clamp
    /// reached through here is the backstop for the one path that deliberately
    /// does NOT reject: replay of a state file saved before those gates
    /// existed, where dropping the listener would be a worse outcome than
    /// clamping one threshold (`crates/bin/src/command/requests.rs`'s
    /// `RequestOrigin::Replayed`).
    #[allow(clippy::too_many_arguments)]
    pub fn from_optional(
        max_rst_stream_per_window: Option<u32>,
        max_ping_per_window: Option<u32>,
        max_settings_per_window: Option<u32>,
        max_empty_data_per_window: Option<u32>,
        max_window_update_stream0_per_window: Option<u32>,
        max_continuation_frames: Option<u32>,
        max_glitch_count: Option<u32>,
        max_rst_stream_lifetime: Option<u64>,
        max_rst_stream_abusive_lifetime: Option<u64>,
        max_rst_stream_emitted_lifetime: Option<u64>,
        max_header_list_size: Option<u32>,
        max_header_table_size: Option<u32>,
        max_header_fields: Option<u32>,
        stream_refusal_percent: Option<u32>,
    ) -> Self {
        let defaults = Self::default();
        Self::new(
            max_rst_stream_per_window.unwrap_or(defaults.max_rst_stream_per_window),
            max_ping_per_window.unwrap_or(defaults.max_ping_per_window),
            max_settings_per_window.unwrap_or(defaults.max_settings_per_window),
            max_empty_data_per_window.unwrap_or(defaults.max_empty_data_per_window),
            max_window_update_stream0_per_window
                .unwrap_or(defaults.max_window_update_stream0_per_window),
            max_continuation_frames.unwrap_or(defaults.max_continuation_frames),
            max_glitch_count.unwrap_or(defaults.max_glitch_count),
            max_rst_stream_lifetime.unwrap_or(defaults.max_rst_stream_lifetime),
            max_rst_stream_abusive_lifetime.unwrap_or(defaults.max_rst_stream_abusive_lifetime),
            max_rst_stream_emitted_lifetime.unwrap_or(defaults.max_rst_stream_emitted_lifetime),
            max_header_list_size.unwrap_or(defaults.max_header_list_size),
            max_header_table_size.unwrap_or(defaults.max_header_table_size),
            max_header_fields.unwrap_or(defaults.max_header_fields),
            stream_refusal_percent.unwrap_or(defaults.stream_refusal_percent),
        )
    }

    /// Maximum RST_STREAM frames per rate window (CVE-2023-44487, CVE-2019-9514).
    pub fn max_rst_stream_per_window(&self) -> u32 {
        self.max_rst_stream_per_window
    }

    /// Maximum PING frames per rate window (CVE-2019-9512).
    pub fn max_ping_per_window(&self) -> u32 {
        self.max_ping_per_window
    }

    /// Maximum SETTINGS frames per rate window (CVE-2019-9515).
    pub fn max_settings_per_window(&self) -> u32 {
        self.max_settings_per_window
    }

    /// Maximum empty DATA frames per rate window (CVE-2019-9518).
    pub fn max_empty_data_per_window(&self) -> u32 {
        self.max_empty_data_per_window
    }

    /// Maximum unsolicited connection-level (stream 0) WINDOW_UPDATE frames
    /// per rate window.
    pub fn max_window_update_stream0_per_window(&self) -> u32 {
        self.max_window_update_stream0_per_window
    }

    /// Maximum CONTINUATION frames per header block (CVE-2024-27316).
    pub fn max_continuation_frames(&self) -> u32 {
        self.max_continuation_frames
    }

    /// Maximum accumulated protocol anomalies before ENHANCE_YOUR_CALM.
    pub fn max_glitch_count(&self) -> u32 {
        self.max_glitch_count
    }

    /// Floor of the lifetime cap on RST_STREAM frames received (CVE-2023-44487).
    pub fn max_rst_stream_lifetime(&self) -> u64 {
        self.max_rst_stream_lifetime
    }

    /// Floor of the cap on pre-response-start RST_STREAM frames (CVE-2023-44487).
    pub fn max_rst_stream_abusive_lifetime(&self) -> u64 {
        self.max_rst_stream_abusive_lifetime
    }

    /// Floor of the cap on peer-provoked server-emitted RST_STREAM frames
    /// (CVE-2025-8671).
    pub fn max_rst_stream_emitted_lifetime(&self) -> u64 {
        self.max_rst_stream_emitted_lifetime
    }

    /// Maximum accumulated HPACK-decoded header list size (RFC 9113 §6.5.2).
    pub fn max_header_list_size(&self) -> u32 {
        self.max_header_list_size
    }

    /// Maximum HPACK dynamic table size accepted from the peer.
    pub fn max_header_table_size(&self) -> u32 {
        self.max_header_table_size
    }

    /// Maximum number of materialized header fields per HEADERS/trailers block.
    pub fn max_header_fields(&self) -> u32 {
        self.max_header_fields
    }

    /// Share, in percent, of the pre-response cap's floor at which new client
    /// streams are refused; `0` disables the soft state.
    pub fn stream_refusal_percent(&self) -> u32 {
        self.stream_refusal_percent
    }
}

/// Detail of a flood-threshold violation returned by
/// [`H2FloodDetector::check_flood`] and [`H2FloodDetector::record_rst_lifetime`].
///
/// Carrying `(reason, count, threshold)` lets the caller emit a session-scoped
/// log line with full context — the detector itself is connection-agnostic and
/// never logs.
#[derive(Debug, Clone, PartialEq)]
pub struct H2FloodViolation {
    /// HTTP/2 error code to emit on the GOAWAY.
    pub error: H2Error,
    /// Human-readable name of the counter that tripped (e.g. `"RST_STREAM"`).
    pub reason: &'static str,
    /// Statsd metric key emitted by [`super::h2::ConnectionH2::handle_flood_violation`].
    /// Carried alongside `reason` so a single field maps to both the log line
    /// and the dashboard counter — adding a new violation kind requires
    /// choosing both at the construction site, preventing drift.
    pub metric_key: &'static str,
    /// Observed counter value at the moment of detection.
    pub count: u64,
    /// Configured ceiling that was crossed.
    pub threshold: u64,
}

/// Tracks per-connection frame rates to detect and mitigate H2 flood attacks.
///
/// Monitors RST_STREAM (CVE-2023-44487), PING (CVE-2019-9512), SETTINGS (CVE-2019-9515),
/// empty DATA (CVE-2019-9518), and CONTINUATION (CVE-2024-27316) flood patterns.
/// When any counter exceeds its threshold, `check_flood()` returns the violation
/// detail so callers can log with connection context before sending GOAWAY.
///
/// Thresholds are configurable via [`H2FloodConfig`], with safe defaults matching
/// the original compile-time constants.
#[derive(Debug)]
pub(super) struct H2FloodDetector {
    /// RST_STREAM frames received in current window (CVE-2023-44487 + CVE-2019-9514)
    rst_stream_count: u32,
    /// Lifetime RST_STREAM frames received on this connection.
    ///
    /// Never decays, but only trips while the resets outside
    /// [`Self::total_abusive_rst_received_lifetime`] — after a response
    /// started, or of a stream already gone — also exceed
    /// [`Self::streams_opened`].
    total_rst_received_lifetime: u64,
    /// Lifetime RST_STREAM frames received that targeted a stream whose
    /// backend response had not yet started, on a frontend connection. These
    /// are the "Rapid Reset" signature — cheap for the attacker, expensive
    /// for the proxy — and trip once they exceed the configured floor while,
    /// together with [`Self::total_rst_streams_emitted_lifetime`], they exceed
    /// [`Self::streams_opened`].
    total_abusive_rst_received_lifetime: u64,
    /// Lifetime RST_STREAM frames **emitted by the server** that the peer
    /// provoked (CVE-2025-8671 "MadeYouReset" mitigation): content-length
    /// mismatch, header parse error, oversized header block, priority
    /// rejection, zero-increment or overflowing WINDOW_UPDATE on an open
    /// stream. Resets Sōzu decides on its own are never recorded here. Trips
    /// once it exceeds the configured floor while, together with
    /// [`Self::total_abusive_rst_received_lifetime`], it exceeds
    /// [`Self::streams_opened`].
    total_rst_streams_emitted_lifetime: u64,
    /// The denominator the three RST caps above compare against. On a
    /// frontend connection, the answered streams that were routed to a
    /// backend — answered by it, or answered 502/503/504 by Sōzu after a
    /// backend was selected and failed or while every backend of the cluster
    /// was failing — counted when the stream completes,
    /// or when the client resets it after the response started (before the
    /// reset is checked against the caps); on a backend connection, the
    /// streams Sōzu opened (see `routed_to_a_backend` in
    /// `crates/proto/src/protocol/mux/h2.rs`).
    ///
    /// A frontend stream Sōzu refuses, answers without routing it, or sees
    /// reset before any response does not count: the peer opens those for
    /// free, so counting them would let filler streams dilute the ratio a
    /// Rapid Reset or MadeYouReset client must stay under. Excluding the
    /// streams reset before a response is also what makes
    /// `pre-response resets > streams_opened` the 50 % line.
    streams_opened: u64,
    /// Stream-0 WINDOW_UPDATE frames the peer may still send without counting
    /// toward [`Self::window_update_stream0_count`]: each DATA frame the proxy
    /// sends adds [`WINDOW_UPDATE_STREAM0_CREDIT_PER_DATA_FRAME`], each
    /// stream-0 WINDOW_UPDATE received spends one. Clamped to
    /// [`Self::window_update_stream0_credit_cap`].
    window_update_stream0_credit: u64,
    /// DATA frames sent recently: incremented per DATA frame, halved at each
    /// window roll like the rate counters. Sizes the credit cap.
    data_frames_recent: u64,
    /// PING frames received in current window (CVE-2019-9512)
    ping_count: u32,
    /// Lifetime PING frames received on this connection.
    ///
    /// Never decays — provides an absolute ceiling that the half-decaying
    /// per-window counter cannot, preventing sustained low-rate PING abuse.
    total_ping_received_lifetime: u32,
    /// SETTINGS frames received in current window (CVE-2019-9515)
    settings_count: u32,
    /// Lifetime SETTINGS frames received on this connection.
    ///
    /// Never decays — provides an absolute ceiling that the half-decaying
    /// per-window counter cannot, preventing sustained low-rate SETTINGS abuse.
    total_settings_received_lifetime: u32,
    /// Empty DATA frames received in current window (CVE-2019-9518)
    empty_data_count: u32,
    /// Unsolicited connection-level (stream 0) WINDOW_UPDATE frames received
    /// in current sliding window — those [`Self::window_update_stream0_credit`]
    /// did not cover. Half-decays with [`Self::maybe_reset_window`] like other
    /// rate counters. Increments on non-zero stream-0 WINDOW_UPDATEs only —
    /// zero-increment frames short-circuit into GOAWAY(PROTOCOL_ERROR) per
    /// RFC 9113 §6.9 before reaching this counter.
    window_update_stream0_count: u32,
    /// CONTINUATION frames received for current header block (CVE-2024-27316)
    continuation_count: u32,
    /// Total accumulated header block size across CONTINUATION frames
    accumulated_header_size: u32,
    /// General anomaly counter
    glitch_count: u32,
    /// When the peer last reset a stream before its response — the
    /// caller's clock, as handed to [`Self::record_rst_received`]. The
    /// pre-response branch of [`Self::refuses_new_streams`] holds only within
    /// one [`FLOOD_WINDOW_DURATION`] of it: the pre-response count never
    /// decays, and the answered streams that would rebalance it cannot grow
    /// while every new stream is refused, so without this the refusal would
    /// outlive the resets that caused it.
    last_pre_response_rst_at: Option<Instant>,
    /// Window start for rate-based counters.
    ///
    /// Private: the detector never samples the clock itself, so this field is
    /// only ever advanced from a `now` the caller supplies to
    /// [`Self::check_flood`]. Exposing it would let a caller reset the window
    /// against a clock the connection is not reading, which is exactly the
    /// dual-clock hazard the injected `now` removes.
    window_start: Instant,
    /// Configurable thresholds for flood detection
    config: H2FloodConfig,
}

impl H2FloodDetector {
    /// `now` is the caller's clock snapshot — the detector never samples the
    /// clock itself. It seeds the first rate window, which
    /// [`Self::check_flood`] then advances from the `now` it is handed.
    pub(super) fn new(config: H2FloodConfig, now: Instant) -> Self {
        // Pre-condition: thresholds are already validated (clamped to >= 1 by
        // `H2FloodConfig::new`, the only constructor — `H2FloodConfig`'s fields
        // are private, so no caller can assemble one with a struct literal).
        // A zero threshold would make the first event its counter sees a
        // violation. The assertion outlived the hole it was written for
        // (sozu-proxy/sozu#1418: `get_h2_flood_config` WAS that raw struct
        // literal) and is kept as the debug-build tripwire for any future
        // construction path inside this module.
        //
        // It covers all thirteen fields, not the five it used to: `impl
        // Default` above is still an in-module struct literal, so a future
        // `DEFAULT_MAX_HEADER_LIST_SIZE = 0` would otherwise pass unnoticed —
        // and that is the worst of the thirteen, since `max_header_list_size`
        // is also the HPACK decode budget and `0` refuses every request.
        debug_assert!(
            config.max_rst_stream_per_window >= 1
                && config.max_ping_per_window >= 1
                && config.max_settings_per_window >= 1
                && config.max_empty_data_per_window >= 1
                && config.max_window_update_stream0_per_window >= 1
                && config.max_continuation_frames >= 1
                && config.max_glitch_count >= 1,
            "flood detector must be constructed with validated (>= 1) per-window thresholds"
        );
        debug_assert!(
            config.max_rst_stream_lifetime >= 1
                && config.max_rst_stream_abusive_lifetime >= 1
                && config.max_rst_stream_emitted_lifetime >= 1
                && config.max_header_list_size >= 1
                && config.max_header_table_size >= 1
                && config.max_header_fields >= 1,
            "flood detector must be constructed with validated (>= 1) lifetime/size thresholds"
        );
        let detector = Self {
            rst_stream_count: 0,
            total_rst_received_lifetime: 0,
            total_abusive_rst_received_lifetime: 0,
            total_rst_streams_emitted_lifetime: 0,
            streams_opened: 0,
            window_update_stream0_credit: 0,
            data_frames_recent: 0,
            ping_count: 0,
            total_ping_received_lifetime: 0,
            settings_count: 0,
            total_settings_received_lifetime: 0,
            empty_data_count: 0,
            window_update_stream0_count: 0,
            continuation_count: 0,
            accumulated_header_size: 0,
            glitch_count: 0,
            last_pre_response_rst_at: None,
            window_start: now,
            config,
        };
        detector.debug_assert_invariants();
        detector
    }

    /// Judge the peer by the limits of another listener from now on. What was counted
    /// stays: it is about the peer, whoever it serves.
    ///
    /// A limit that this count has reached already is not for this connection: its next
    /// frame would end the request of a session that did nothing. It keeps the one that it
    /// was within so far.
    ///
    /// The limit on the size of a header list stays too. The peer was told it
    /// (`SETTINGS_MAX_HEADER_LIST_SIZE`, RFC 9113 §6.5.2), and may use all of it.
    pub(super) fn adopt_limits(&mut self, config: H2FloodConfig) {
        fn limit<T: Ord>(count: T, so_far: T, next: T) -> T {
            if count < next { next } else { so_far.max(next) }
        }
        debug_assert!(
            self.continuation_count == 0 && self.accumulated_header_size == 0,
            "no header block goes from a session to another"
        );
        let so_far = self.config;
        self.config = H2FloodConfig {
            max_rst_stream_per_window: limit(
                self.rst_stream_count,
                so_far.max_rst_stream_per_window,
                config.max_rst_stream_per_window,
            ),
            max_ping_per_window: limit(
                self.ping_count,
                so_far.max_ping_per_window,
                config.max_ping_per_window,
            ),
            max_settings_per_window: limit(
                self.settings_count,
                so_far.max_settings_per_window,
                config.max_settings_per_window,
            ),
            max_empty_data_per_window: limit(
                self.empty_data_count,
                so_far.max_empty_data_per_window,
                config.max_empty_data_per_window,
            ),
            max_window_update_stream0_per_window: limit(
                self.window_update_stream0_count,
                so_far.max_window_update_stream0_per_window,
                config.max_window_update_stream0_per_window,
            ),
            max_glitch_count: limit(
                self.glitch_count,
                so_far.max_glitch_count,
                config.max_glitch_count,
            ),
            max_rst_stream_lifetime: limit(
                self.total_rst_received_lifetime,
                so_far.max_rst_stream_lifetime,
                config.max_rst_stream_lifetime,
            ),
            max_rst_stream_abusive_lifetime: limit(
                self.total_abusive_rst_received_lifetime,
                so_far.max_rst_stream_abusive_lifetime,
                config.max_rst_stream_abusive_lifetime,
            ),
            max_rst_stream_emitted_lifetime: limit(
                self.total_rst_streams_emitted_lifetime,
                so_far.max_rst_stream_emitted_lifetime,
                config.max_rst_stream_emitted_lifetime,
            ),
            max_header_list_size: so_far.max_header_list_size,
            ..config
        };
        self.debug_assert_invariants();
    }

    /// Current configured thresholds — a cheap `Copy` out, not a reference,
    /// so callers cannot smuggle a `&mut` in through it. Backs the SETTINGS
    /// `SETTINGS_HEADER_TABLE_SIZE` cap, the `pkawa::handle_header` budget
    /// arguments, and the CONTINUATION accumulated-size log/GOAWAY check.
    pub(super) fn config(&self) -> H2FloodConfig {
        self.config
    }

    /// Total accumulated header block size across CONTINUATION frames for the
    /// block currently in progress (CVE-2024-27316).
    pub(super) fn accumulated_header_size(&self) -> u32 {
        self.accumulated_header_size
    }

    /// Lifetime RST_STREAM frames received on this connection — read by the
    /// `MUX-H2` session log line (`log_context!`/`log_context_stream!`).
    pub(super) fn total_rst_received_lifetime(&self) -> u64 {
        self.total_rst_received_lifetime
    }

    /// Lifetime RST_STREAM frames emitted by the server on this connection
    /// (CVE-2025-8671) — read by the `MUX-H2` session log line.
    pub(super) fn total_rst_streams_emitted_lifetime(&self) -> u64 {
        self.total_rst_streams_emitted_lifetime
    }

    /// Record one stream toward the RST caps' denominator — on a frontend
    /// connection a stream a backend answered, on a backend connection one
    /// Sōzu opened (see [`Self::streams_opened`]).
    pub(super) fn record_stream_opened(&mut self) {
        let before = self.streams_opened;
        self.streams_opened = self.streams_opened.saturating_add(1);
        debug_assert!(
            self.streams_opened > before || before == u64::MAX,
            "streams-opened counter must advance (or already be saturated)"
        );
        self.debug_assert_invariants();
    }

    /// Credit the peer for `frames` DATA frames the proxy just sent: each
    /// entitles it to [`WINDOW_UPDATE_STREAM0_CREDIT_PER_DATA_FRAME`]
    /// connection-level WINDOW_UPDATEs that do not count toward the
    /// per-window flood threshold.
    ///
    /// The stored credit is capped at [`Self::window_update_stream0_credit_cap`]
    /// so a long download cannot bank credit for a later flood; a peer only
    /// ever owes updates for the DATA still in flight.
    pub(super) fn record_data_frames_sent(&mut self, frames: u64) {
        let before = self.window_update_stream0_credit;
        self.data_frames_recent = self.data_frames_recent.saturating_add(frames);
        let cap = self.window_update_stream0_credit_cap();
        self.window_update_stream0_credit = self
            .window_update_stream0_credit
            .saturating_add(frames.saturating_mul(WINDOW_UPDATE_STREAM0_CREDIT_PER_DATA_FRAME))
            .min(cap);
        debug_assert!(
            self.window_update_stream0_credit >= before.min(cap),
            "sending DATA must never take credit away below the cap"
        );
        debug_assert!(
            self.window_update_stream0_credit <= cap,
            "the stored stream-0 WINDOW_UPDATE credit must stay within its cap"
        );
        self.debug_assert_invariants();
    }

    /// Ceiling on the stored stream-0 WINDOW_UPDATE credit:
    /// [`WINDOW_UPDATE_STREAM0_CREDIT_PER_DATA_FRAME`] times the configured
    /// per-window threshold plus the DATA frames sent recently. The recent
    /// part covers every update a peer can still owe for DATA in flight,
    /// however fast the download; it halves at each window roll, so once the
    /// download stops the credit falls back to the per-window part instead of
    /// staying banked for a later flood.
    fn window_update_stream0_credit_cap(&self) -> u64 {
        u64::from(self.config.max_window_update_stream0_per_window)
            .saturating_add(self.data_frames_recent)
            .saturating_mul(WINDOW_UPDATE_STREAM0_CREDIT_PER_DATA_FRAME)
    }

    /// True once `count` exceeds `floor` and `ratio_count` exceeds
    /// `streams_opened`. Shared by the three RST caps: the floor keeps a
    /// short connection from tripping on a handful of resets, the ratio keeps
    /// a long one from accumulating benign resets toward a fixed ceiling.
    fn exceeds_floor_and_ratio(
        count: u64,
        floor: u64,
        ratio_count: u64,
        streams_opened: u64,
    ) -> bool {
        count > floor && ratio_count > streams_opened
    }

    /// Streams reset before a response, whichever side sent the RST: the
    /// pre-response resets the peer sent plus the resets it provoked Sōzu
    /// into. Both pre-response caps trip once this one count exceeds the
    /// streams a backend answered. Those exclude the streams reset before
    /// their response, so `resets > answered` is `resets > half of all
    /// streams` — the same 50 % line as Envoy's premature-reset guard — and a
    /// peer cannot reset every stream by splitting the resets between the two
    /// kinds.
    fn pre_response_resets(&self) -> u64 {
        self.total_abusive_rst_received_lifetime
            .saturating_add(self.total_rst_streams_emitted_lifetime)
    }

    /// Account one RST_STREAM received, in the order the caps need: when
    /// `answered` — a frontend stream routed to a backend whose response
    /// started — the stream first counts toward [`Self::streams_opened`],
    /// then the reset goes through [`Self::record_rst_lifetime`]. Counting the
    /// stream after the check would leave each check one answered stream
    /// short, and a client that cancels every stream after its response
    /// would trip the received-RST cap just past its floor.
    ///
    /// `now` is the caller's clock snapshot; a pre-response reset stamps it
    /// for [`Self::refuses_new_streams`].
    pub(super) fn record_rst_received(
        &mut self,
        response_started: bool,
        answered: bool,
        now: Instant,
    ) -> Option<H2FloodViolation> {
        debug_assert!(
            response_started || !answered,
            "a stream reset before its response is never an answered one"
        );
        if answered {
            self.record_stream_opened();
        }
        if !response_started {
            self.last_pre_response_rst_at = Some(now);
        }
        debug_assert!(
            response_started || self.last_pre_response_rst_at == Some(now),
            "a pre-response reset must stamp the soft-refusal clock"
        );
        self.record_rst_lifetime(response_started)
    }

    /// Whether a new client stream must be refused with `REFUSED_STREAM`
    /// instead of opened: the soft state below the pre-response cap
    /// (CVE-2023-44487).
    ///
    /// It holds while all three hold:
    ///
    /// - the pre-response reset count is past `stream_refusal_percent` of the
    ///   cap's floor;
    /// - pre-response resets already outnumber the answered streams — the
    ///   cap's own ratio, so a client that would never trip the cap is never
    ///   refused;
    /// - the peer reset a stream before its response within the last
    ///   [`FLOOD_WINDOW_DURATION`]. The count never decays, and the answered
    ///   streams that would rebalance the ratio cannot grow while every new
    ///   stream is refused, so this is what ends the refusal once the client
    ///   stops.
    ///
    /// The caller resets the stream as a local decision, which the
    /// provoked-RST cap does not see. Once the peer acknowledged Sōzu's
    /// SETTINGS, the refusal counts one glitch, like every other stream
    /// refusal: the glitch budget bounds a peer that keeps opening streams it
    /// is refused. A peer that keeps resetting streams still moves toward the
    /// cap, which ends the connection unchanged. The
    /// per-window RST_STREAM rate and the PING, SETTINGS, empty DATA,
    /// CONTINUATION and stream-0 WINDOW_UPDATE floods have no soft state —
    /// see [`DEFAULT_STREAM_REFUSAL_PERCENT`].
    pub(super) fn refuses_new_streams(&self, now: Instant) -> bool {
        let percent = u128::from(self.config.stream_refusal_percent);
        if percent == 0 {
            return false;
        }
        let recent = self
            .last_pre_response_rst_at
            .is_some_and(|at| now.saturating_duration_since(at) < FLOOD_WINDOW_DURATION);
        // `count > percent% of floor`, in integers.
        let past_soft_floor = u128::from(self.total_abusive_rst_received_lifetime) * 100
            > u128::from(self.config.max_rst_stream_abusive_lifetime) * percent;
        let refuses = recent && past_soft_floor && self.pre_response_resets() > self.streams_opened;
        // Pair: a refusal needs pre-response resets on record, and the clock
        // that ends it.
        debug_assert!(
            !refuses || self.total_abusive_rst_received_lifetime > 0,
            "a refusal needs at least one pre-response reset"
        );
        debug_assert!(
            !refuses || self.last_pre_response_rst_at.is_some(),
            "a refusal needs the time of the last pre-response reset"
        );
        refuses
    }

    /// Increment the lifetime RST_STREAM counters and return a
    /// [`H2FloodViolation`] if either the global or the abusive
    /// (pre-response-start) cap has been exceeded.
    ///
    /// `response_started` indicates whether the backend response had already
    /// begun when the RST arrived; `false` is the cheap-for-client /
    /// expensive-for-us Rapid Reset signature (CVE-2023-44487). The caller
    /// passes `true` for every reset a backend sends on a backend connection:
    /// Sōzu opened that stream, so the reset costs the backend, not Sōzu.
    ///
    /// The global cap trips once the count exceeds `max_rst_stream_lifetime`
    /// while the resets outside the pre-response count — after a response
    /// started, or of a stream already gone — exceed the streams a backend
    /// answered; the abusive one once it exceeds
    /// `max_rst_stream_abusive_lifetime` while the pre-response resets exceed
    /// the answered streams.
    fn record_rst_lifetime(&mut self, response_started: bool) -> Option<H2FloodViolation> {
        let total_before = self.total_rst_received_lifetime;
        let abusive_before = self.total_abusive_rst_received_lifetime;
        self.total_rst_received_lifetime = self.total_rst_received_lifetime.saturating_add(1);
        if !response_started {
            self.total_abusive_rst_received_lifetime =
                self.total_abusive_rst_received_lifetime.saturating_add(1);
        }
        // Monotonicity: the global lifetime counter advances by one per call
        // (until saturation), and the abusive sub-counter advances iff the RST
        // arrived before the backend response started. The abusive counter can
        // never exceed the global one — every abusive RST is also a received RST.
        debug_assert!(
            self.total_rst_received_lifetime >= total_before,
            "lifetime RST counter must be monotonic non-decreasing"
        );
        debug_assert_eq!(
            self.total_abusive_rst_received_lifetime > abusive_before,
            !response_started,
            "abusive RST counter advances iff the RST is pre-response-start"
        );
        debug_assert!(
            self.total_abusive_rst_received_lifetime <= self.total_rst_received_lifetime,
            "abusive RST count is a subset of total received RST count"
        );
        self.debug_assert_invariants();
        // Pre-response resets are the abusive cap's business below; counting
        // them here too would let a few of them push a client that cancels
        // its answered streams past the answered-stream count.
        if Self::exceeds_floor_and_ratio(
            self.total_rst_received_lifetime,
            self.config.max_rst_stream_lifetime,
            self.total_rst_received_lifetime
                .saturating_sub(self.total_abusive_rst_received_lifetime),
            self.streams_opened,
        ) {
            return Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                reason: "Rapid Reset: lifetime RST_STREAM",
                metric_key: "h2.flood.violation.rst_stream_lifetime",
                count: self.total_rst_received_lifetime,
                threshold: self.config.max_rst_stream_lifetime,
            });
        }
        if Self::exceeds_floor_and_ratio(
            self.total_abusive_rst_received_lifetime,
            self.config.max_rst_stream_abusive_lifetime,
            self.pre_response_resets(),
            self.streams_opened,
        ) {
            return Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                reason: "Rapid Reset: lifetime pre-response RST_STREAM",
                metric_key: "h2.flood.violation.rst_stream_pre_response_lifetime",
                count: self.total_abusive_rst_received_lifetime,
                threshold: self.config.max_rst_stream_abusive_lifetime,
            });
        }
        None
    }

    /// Increment the lifetime **peer-provoked** server-emitted RST_STREAM
    /// counter and return a [`H2FloodViolation`] once it exceeds
    /// `max_rst_stream_emitted_lifetime` while the pre-response resets exceed
    /// the streams a backend answered.
    ///
    /// The only caller is `ConnectionH2::account_emitted_rst`, for a
    /// non-`NoError` reset whose origin is `RstOrigin::PeerProvoked`: a frame
    /// the peer crafted coerced the server into the reset (CVE-2025-8671
    /// "MadeYouReset"). Resets Sōzu decides on its own never reach here.
    pub(super) fn record_rst_emitted(&mut self) -> Option<H2FloodViolation> {
        let before = self.total_rst_streams_emitted_lifetime;
        self.total_rst_streams_emitted_lifetime =
            self.total_rst_streams_emitted_lifetime.saturating_add(1);
        // Monotonic: the emitted-RST counter never decays (the cap scales with
        // the streams a backend answered instead), so each call strictly advances it
        // until u64 saturation.
        debug_assert!(
            self.total_rst_streams_emitted_lifetime > before || before == u64::MAX,
            "emitted-RST lifetime counter must advance (or already be saturated)"
        );
        self.debug_assert_invariants();
        if Self::exceeds_floor_and_ratio(
            self.total_rst_streams_emitted_lifetime,
            self.config.max_rst_stream_emitted_lifetime,
            self.pre_response_resets(),
            self.streams_opened,
        ) {
            return Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                reason: "MadeYouReset: lifetime server-emitted RST_STREAM",
                metric_key: "h2.flood.violation.rst_stream_emitted_lifetime",
                count: self.total_rst_streams_emitted_lifetime,
                threshold: self.config.max_rst_stream_emitted_lifetime,
            });
        }
        None
    }

    /// CVE-2023-44487 Rapid Reset + CVE-2019-9514: record one inbound
    /// RST_STREAM toward the per-window rate counter. The never-decaying
    /// lifetime ceilings are tracked separately by [`Self::record_rst_lifetime`].
    pub(super) fn record_rst_stream_window(&mut self) {
        let before = self.rst_stream_count;
        self.rst_stream_count += 1;
        debug_assert_eq!(
            self.rst_stream_count,
            before + 1,
            "per-window RST_STREAM counter must advance by exactly one per inbound RST"
        );
        self.debug_assert_invariants();
    }

    /// CVE-2019-9512: record one non-ACK PING frame toward both the
    /// per-window rate counter and the never-decaying lifetime counter.
    pub(super) fn record_ping_frame(&mut self) {
        let count_before = self.ping_count;
        let lifetime_before = self.total_ping_received_lifetime;
        self.ping_count += 1;
        self.total_ping_received_lifetime = self.total_ping_received_lifetime.saturating_add(1);
        debug_assert_eq!(
            self.ping_count,
            count_before + 1,
            "per-window PING counter must advance by one per non-ACK PING"
        );
        debug_assert!(
            self.total_ping_received_lifetime > lifetime_before || lifetime_before == u32::MAX,
            "lifetime PING counter must advance (or already be saturated)"
        );
        self.debug_assert_invariants();
    }

    /// CVE-2019-9515: record one non-ACK SETTINGS frame toward both the
    /// per-window rate counter and the never-decaying lifetime counter.
    pub(super) fn record_settings_frame(&mut self) {
        let count_before = self.settings_count;
        let lifetime_before = self.total_settings_received_lifetime;
        self.settings_count += 1;
        self.total_settings_received_lifetime =
            self.total_settings_received_lifetime.saturating_add(1);
        debug_assert_eq!(
            self.settings_count,
            count_before + 1,
            "per-window SETTINGS counter must advance by one per non-ACK SETTINGS"
        );
        debug_assert!(
            self.total_settings_received_lifetime > lifetime_before || lifetime_before == u32::MAX,
            "lifetime SETTINGS counter must advance (or already be saturated)"
        );
        self.debug_assert_invariants();
    }

    /// CVE-2019-9518: record one empty (no payload, no END_STREAM) DATA frame
    /// toward the per-window rate counter.
    pub(super) fn record_empty_data_frame(&mut self) {
        let before = self.empty_data_count;
        self.empty_data_count += 1;
        debug_assert_eq!(
            self.empty_data_count,
            before + 1,
            "empty-DATA flood counter must advance by exactly one per empty frame"
        );
        self.debug_assert_invariants();
    }

    /// Record one non-zero connection-level (stream 0) WINDOW_UPDATE, before
    /// the arithmetic cost of applying it to the connection window is paid.
    ///
    /// An update that answers DATA the proxy sent spends one unit of
    /// [`Self::window_update_stream0_credit`] and is not counted; only an
    /// unsolicited one advances the per-window rate counter.
    pub(super) fn record_window_update_stream0(&mut self) {
        let count_before = self.window_update_stream0_count;
        let credit_before = self.window_update_stream0_credit;
        if self.window_update_stream0_credit > 0 {
            self.window_update_stream0_credit -= 1;
        } else {
            self.window_update_stream0_count = self.window_update_stream0_count.saturating_add(1);
        }
        // Pair: exactly one of the two moves — credit spent, or the frame
        // counted — never both, never neither.
        debug_assert_eq!(
            credit_before > 0,
            self.window_update_stream0_credit < credit_before,
            "a credited stream-0 WINDOW_UPDATE must spend exactly one unit of credit"
        );
        debug_assert_eq!(
            credit_before == 0,
            self.window_update_stream0_count > count_before || count_before == u32::MAX,
            "an unsolicited stream-0 WINDOW_UPDATE must advance the flood counter"
        );
        self.debug_assert_invariants();
    }

    /// The glitch counter, for tests that pin what counts as a glitch.
    #[cfg(test)]
    pub(super) fn glitch_count(&self) -> u32 {
        self.glitch_count
    }

    /// Record one general protocol anomaly that does not fit a specific flood
    /// pattern (a frame on a closed stream, an unknown SETTINGS identifier, a
    /// zero-increment WINDOW_UPDATE on an already-closed stream, ...) toward
    /// the cumulative, half-decaying glitch counter.
    pub(super) fn record_glitch(&mut self) {
        let before = self.glitch_count;
        self.glitch_count += 1;
        debug_assert!(
            self.glitch_count > before || before == u32::MAX,
            "glitch counter must advance (or already be saturated)"
        );
        self.debug_assert_invariants();
    }

    /// CVE-2024-27316: record one CONTINUATION frame toward the per-block
    /// count and accumulated header-block size. `payload_len` is the frame's
    /// own payload length (RFC 9113 §6.10).
    pub(super) fn record_continuation_frame(&mut self, payload_len: u32) {
        let cont_count_before = self.continuation_count;
        let acc_size_before = self.accumulated_header_size;
        self.continuation_count += 1;
        self.accumulated_header_size = self.accumulated_header_size.saturating_add(payload_len);
        // Per-block CONTINUATION accounting must grow monotonically within a
        // header block: each frame bumps the count by one and the
        // accumulated size by the frame's payload (never shrinks mid-block).
        // `reset_continuation` is the only thing allowed to zero these — and
        // only once the block is complete.
        debug_assert_eq!(
            self.continuation_count,
            cont_count_before + 1,
            "CONTINUATION per-block counter must advance by one per frame"
        );
        debug_assert!(
            self.accumulated_header_size >= acc_size_before,
            "accumulated header size must not shrink within a header block"
        );
        self.debug_assert_invariants();
    }

    /// Seed [`Self::accumulated_header_size`] from the first HEADERS frame's
    /// own field-block fragment length, but ONLY the very first time a block
    /// starts (`continuation_count == 0`). A re-entry from
    /// `H2State::ContinuationFrame` (the accumulated block replayed through
    /// `handle_frame(Frame::Headers)` once assembly completes) must not stomp
    /// a running total a CONTINUATION frame may already have advanced.
    pub(super) fn begin_header_block_if_new(&mut self, initial_fragment_len: u32) {
        if self.continuation_count == 0 {
            self.accumulated_header_size = initial_fragment_len;
        }
        self.debug_assert_invariants();
    }

    /// Half-decay rate-based counters if the current window has expired.
    /// Uses half-window decay instead of full reset to catch burst-then-wait attacks.
    ///
    /// `now` is the caller's snapshot rather than a fresh `Instant::now()`, so
    /// a window cannot decay part-way through a pass: a burst that arrives in
    /// one pass is weighed in full against the window that was open when the
    /// pass started. That is the fail-closed direction.
    fn maybe_reset_window(&mut self, now: Instant) {
        if now.saturating_duration_since(self.window_start) >= FLOOD_WINDOW_DURATION {
            let (rst_before, ping_before, settings_before) =
                (self.rst_stream_count, self.ping_count, self.settings_count);
            let (empty_before, wu0_before, glitch_before) = (
                self.empty_data_count,
                self.window_update_stream0_count,
                self.glitch_count,
            );
            self.rst_stream_count /= 2;
            self.ping_count /= 2;
            self.settings_count /= 2;
            self.empty_data_count /= 2;
            self.window_update_stream0_count /= 2;
            self.data_frames_recent /= 2;
            self.window_update_stream0_credit = self
                .window_update_stream0_credit
                .min(self.window_update_stream0_credit_cap());
            self.glitch_count /= 2;
            self.window_start = now;
            // Half-decay invariant: each rate-based counter is exactly halved
            // (integer division), never increased. Catching burst-then-wait
            // attacks relies on the counter shrinking but not vanishing — a
            // full reset would let a patient attacker reset to zero each window.
            debug_assert_eq!(self.rst_stream_count, rst_before / 2, "RST count halves");
            debug_assert_eq!(self.ping_count, ping_before / 2, "PING count halves");
            debug_assert_eq!(
                self.settings_count,
                settings_before / 2,
                "SETTINGS count halves"
            );
            debug_assert_eq!(
                self.empty_data_count,
                empty_before / 2,
                "empty-DATA count halves"
            );
            debug_assert_eq!(
                self.window_update_stream0_count,
                wu0_before / 2,
                "stream-0 WINDOW_UPDATE count halves"
            );
            debug_assert_eq!(self.glitch_count, glitch_before / 2, "glitch count halves");
            // The lifetime counters are deliberately NOT touched here — they are
            // the never-decaying ceilings. Guard against a future edit decaying
            // them by accident.
            debug_assert!(
                now.saturating_duration_since(self.window_start) < FLOOD_WINDOW_DURATION,
                "window_start must be refreshed to the caller's now after decay"
            );
        }
        self.debug_assert_invariants();
    }

    /// Check all flood counters. Returns a [`H2FloodViolation`] when a threshold
    /// is exceeded; the caller is responsible for logging with session context
    /// and escalating to GOAWAY.
    ///
    /// `now` is the caller's clock snapshot — in production
    /// `ConnectionH2::now`, refreshed by `Mux` once per pass. The detector
    /// never reads the clock itself, so the ten `check_flood_or_return!` sites
    /// in `h2.rs` all weigh a burst against one instant.
    pub(super) fn check_flood(&mut self, now: Instant) -> Option<H2FloodViolation> {
        self.maybe_reset_window(now);

        fn flag(
            reason: &'static str,
            metric_key: &'static str,
            count: u32,
            threshold: u32,
        ) -> Option<H2FloodViolation> {
            if count > threshold {
                Some(H2FloodViolation {
                    error: H2Error::EnhanceYourCalm,
                    reason,
                    metric_key,
                    count: count as u64,
                    threshold: threshold as u64,
                })
            } else {
                None
            }
        }

        let violation = flag(
            "RST_STREAM",
            "h2.flood.violation.rst_stream_window",
            self.rst_stream_count,
            self.config.max_rst_stream_per_window,
        )
        .or_else(|| {
            flag(
                "PING",
                "h2.flood.violation.ping_window",
                self.ping_count,
                self.config.max_ping_per_window,
            )
        })
        .or_else(|| {
            flag(
                "PING lifetime",
                "h2.flood.violation.ping_lifetime",
                self.total_ping_received_lifetime,
                DEFAULT_MAX_PING_LIFETIME,
            )
        })
        .or_else(|| {
            flag(
                "SETTINGS",
                "h2.flood.violation.settings_window",
                self.settings_count,
                self.config.max_settings_per_window,
            )
        })
        .or_else(|| {
            flag(
                "SETTINGS lifetime",
                "h2.flood.violation.settings_lifetime",
                self.total_settings_received_lifetime,
                DEFAULT_MAX_SETTINGS_LIFETIME,
            )
        })
        .or_else(|| {
            flag(
                "empty DATA",
                "h2.flood.violation.empty_data_window",
                self.empty_data_count,
                self.config.max_empty_data_per_window,
            )
        })
        .or_else(|| {
            flag(
                "CONTINUATION",
                "h2.flood.violation.continuation_per_block",
                self.continuation_count,
                self.config.max_continuation_frames,
            )
        })
        .or_else(|| {
            flag(
                "WINDOW_UPDATE stream 0",
                "h2.flood.violation.window_update_stream0_window",
                self.window_update_stream0_count,
                self.config.max_window_update_stream0_per_window,
            )
        })
        .or_else(|| {
            flag(
                "accumulated header size",
                "h2.flood.violation.header_size_per_block",
                self.accumulated_header_size,
                self.config.max_header_list_size,
            )
        })
        .or_else(|| {
            flag(
                "glitch",
                "h2.flood.violation.glitch_window",
                self.glitch_count,
                self.config.max_glitch_count,
            )
        });
        // Post-condition: any reported violation is well-formed — every H2
        // flood escalation is an ENHANCE_YOUR_CALM connection error, and the
        // observed count strictly exceeds the threshold it tripped (the `flag`
        // helper and the lifetime checks all use strict `>`). A violation whose
        // count <= threshold would be a false positive terminating a healthy
        // connection.
        debug_assert!(
            violation
                .as_ref()
                .is_none_or(|v| v.error == H2Error::EnhanceYourCalm && v.count > v.threshold),
            "a flood violation must be EnhanceYourCalm with count strictly above threshold"
        );
        violation
    }

    /// Reset CONTINUATION-specific counters when a header block is complete.
    pub(super) fn reset_continuation(&mut self) {
        self.continuation_count = 0;
        self.accumulated_header_size = 0;
        // Post-condition: both CONTINUATION-block accumulators are cleared so
        // the next header block starts from zero (CVE-2024-27316 per-block
        // accounting must not leak across blocks).
        debug_assert_eq!(
            self.continuation_count, 0,
            "continuation_count must be zero after a block completes"
        );
        debug_assert_eq!(
            self.accumulated_header_size, 0,
            "accumulated_header_size must be zero after a block completes"
        );
        self.debug_assert_invariants();
    }

    // ---- invariants ----------------------------------------------------------

    /// TigerStyle invariant sweep. A single full check of every structural
    /// invariant this type must preserve, asserted at the END of every public
    /// mutating method via [`debug_assert_invariants`](Self::debug_assert_invariants)
    /// — exactly the pattern `h2_flow_control::H2FlowControl`,
    /// `h2_stream_table::H2StreamTable` and `protocol::udp::manager::UdpManager`
    /// use. Compiled out entirely in release (`#[cfg(debug_assertions)]`); on
    /// in every test/e2e/fuzz/dev build. Must never change runtime behavior —
    /// it only reads.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        // The abusive (pre-response-start) lifetime RST counter is a subset
        // of the total lifetime RST counter — `record_rst_lifetime` only ever
        // advances both together or the total alone, never the abusive
        // counter alone.
        debug_assert!(
            self.total_abusive_rst_received_lifetime <= self.total_rst_received_lifetime,
            "abusive RST count is a subset of total received RST count"
        );
    }

    /// Run the full [`check_invariants`](Self::check_invariants) sweep, but
    /// only in debug builds — a thin wrapper so call sites read as one line
    /// and the whole sweep is dead-stripped in release.
    #[inline]
    fn debug_assert_invariants(&self) {
        #[cfg(debug_assertions)]
        self.check_invariants();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── H2FloodDetector ──────────────────────────────────────────────────

    /// Default thresholds except the pre-response floor and the soft-refusal
    /// percentage.
    fn soft_refusal_config(abusive_floor: u64, percent: Option<u32>) -> H2FloodConfig {
        H2FloodConfig::from_optional(
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(abusive_floor),
            None,
            None,
            None,
            None,
            percent,
        )
    }

    /// Past half the pre-response floor, with more pre-response resets than
    /// answered streams, new streams are refused and no cap trips.
    #[test]
    fn test_soft_refusal_engages_past_half_the_pre_response_floor() {
        let base = Instant::now();
        let mut detector = H2FloodDetector::new(soft_refusal_config(100, None), base);
        for n in 1..=50 {
            assert!(detector.record_rst_received(false, false, base).is_none());
            assert!(
                !detector.refuses_new_streams(base),
                "{n} pre-response resets are not past half the floor"
            );
        }
        assert!(detector.record_rst_received(false, false, base).is_none());
        assert!(
            detector.refuses_new_streams(base),
            "51 pre-response resets are past half the floor of 100"
        );
    }

    /// The pre-response count never decays and refused streams cannot raise
    /// the answered count, so the refusal ends one window after the last
    /// pre-response reset instead.
    #[test]
    fn test_soft_refusal_lifts_once_pre_response_resets_stop() {
        let base = Instant::now();
        let mut detector = H2FloodDetector::new(soft_refusal_config(100, None), base);
        for _ in 0..60 {
            assert!(detector.record_rst_received(false, false, base).is_none());
        }
        assert!(detector.refuses_new_streams(base), "premise: refusing");
        let later = base + FLOOD_WINDOW_DURATION;
        assert!(
            !detector.refuses_new_streams(later),
            "one window without a pre-response reset ends the refusal"
        );
        assert!(detector.record_rst_received(false, false, later).is_none());
        assert!(
            detector.refuses_new_streams(later),
            "a new pre-response reset past the soft threshold refuses again"
        );
    }

    /// A client whose pre-response resets stay at or under its answered
    /// streams never trips the cap, so it is never refused either, however
    /// many resets it sends.
    #[test]
    fn test_soft_refusal_follows_the_pre_response_ratio() {
        let base = Instant::now();
        let mut detector = H2FloodDetector::new(soft_refusal_config(100, None), base);
        for _ in 0..90 {
            detector.record_stream_opened();
        }
        for _ in 0..90 {
            assert!(detector.record_rst_received(false, false, base).is_none());
        }
        assert!(
            !detector.refuses_new_streams(base),
            "90 pre-response resets against 90 answered streams are not refused"
        );
        assert!(detector.record_rst_received(false, false, base).is_none());
        assert!(
            detector.refuses_new_streams(base),
            "one more pre-response reset than answered streams is"
        );
    }

    /// While new streams are refused, a peer that keeps resetting streams
    /// still reaches the pre-response cap, which ends the connection exactly
    /// as without the soft state, and the RST_STREAM rate limit, which has no
    /// soft state, trips as before.
    #[test]
    fn test_soft_refusal_leaves_the_hard_limit_unchanged() {
        let base = Instant::now();
        let floor = 100;
        let mut detector = H2FloodDetector::new(soft_refusal_config(floor, None), base);
        let mut tripped_at = None;
        for n in 1..=floor + 1 {
            if let Some(violation) = detector.record_rst_received(false, false, base) {
                assert_eq!(violation.error, H2Error::EnhanceYourCalm);
                assert_eq!(
                    violation.metric_key,
                    "h2.flood.violation.rst_stream_pre_response_lifetime"
                );
                tripped_at = Some(n);
                break;
            }
            if n > floor / 2 {
                assert!(detector.refuses_new_streams(base), "refusing at {n}");
            }
        }
        assert_eq!(
            tripped_at,
            Some(floor + 1),
            "the pre-response cap trips just past its floor, soft state or not"
        );

        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);
        for _ in 0..=config.max_rst_stream_per_window() {
            detector.record_rst_stream_window();
        }
        assert!(
            matches!(
                detector.check_flood(base),
                Some(H2FloodViolation {
                    error: H2Error::EnhanceYourCalm,
                    metric_key: "h2.flood.violation.rst_stream_window",
                    ..
                })
            ),
            "the RST_STREAM rate limit still trips past its threshold"
        );
    }

    /// `0` disables the soft state, and `100` never engages it before the
    /// cap itself: a peer at the very edge of the cap is not refused.
    #[test]
    fn test_soft_refusal_disabled_at_zero_and_inert_at_hundred() {
        let base = Instant::now();
        for percent in [0, 100, 250] {
            let mut detector = H2FloodDetector::new(soft_refusal_config(100, Some(percent)), base);
            for _ in 0..100 {
                assert!(detector.record_rst_received(false, false, base).is_none());
            }
            assert!(
                !detector.refuses_new_streams(base),
                "percent {percent} must not refuse below the cap"
            );
        }
    }

    /// The RST_STREAM rate has no soft state: a client at the edge of the rate
    /// limit, whose resets all follow a response, is not refused.
    #[test]
    fn test_soft_refusal_ignores_the_rst_rate() {
        let base = Instant::now();
        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);
        for _ in 0..config.max_rst_stream_per_window() {
            detector.record_rst_stream_window();
            assert!(detector.record_rst_received(true, true, base).is_none());
        }
        assert!(
            detector.check_flood(base).is_none(),
            "premise: at the rate limit"
        );
        assert!(
            !detector.refuses_new_streams(base),
            "resets after a response, however fast, are not refused"
        );
    }

    #[test]
    fn test_flood_detector_no_flood_below_threshold() {
        let base = Instant::now();
        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);

        // All counters at zero -> no flood
        assert!(detector.check_flood(base).is_none());

        // Increment each counter to exactly the threshold (not exceeding)
        detector.rst_stream_count = config.max_rst_stream_per_window;
        detector.ping_count = config.max_ping_per_window;
        detector.settings_count = config.max_settings_per_window;
        detector.empty_data_count = config.max_empty_data_per_window;
        detector.continuation_count = config.max_continuation_frames;
        detector.glitch_count = config.max_glitch_count;
        // At threshold but not exceeding -> no flood
        assert!(detector.check_flood(base).is_none());
    }

    #[test]
    fn test_flood_detector_detects_rapid_reset() {
        let base = Instant::now();
        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);

        detector.rst_stream_count = config.max_rst_stream_per_window + 1;
        assert!(matches!(
            detector.check_flood(base),
            Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                ..
            })
        ));
    }

    #[test]
    fn test_flood_detector_detects_ping_flood() {
        let base = Instant::now();
        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);

        detector.ping_count = config.max_ping_per_window + 1;
        assert!(matches!(
            detector.check_flood(base),
            Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                ..
            })
        ));
    }

    #[test]
    fn test_flood_detector_detects_settings_flood() {
        let base = Instant::now();
        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);

        detector.settings_count = config.max_settings_per_window + 1;
        assert!(matches!(
            detector.check_flood(base),
            Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                ..
            })
        ));
    }

    #[test]
    fn test_flood_detector_detects_empty_data_flood() {
        let base = Instant::now();
        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);

        detector.empty_data_count = config.max_empty_data_per_window + 1;
        assert!(matches!(
            detector.check_flood(base),
            Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                ..
            })
        ));
    }

    #[test]
    fn test_flood_detector_detects_continuation_flood() {
        let base = Instant::now();
        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);

        detector.continuation_count = config.max_continuation_frames + 1;
        assert!(matches!(
            detector.check_flood(base),
            Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                ..
            })
        ));
    }

    #[test]
    fn test_flood_detector_detects_header_size_flood() {
        let base = Instant::now();
        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);

        detector.accumulated_header_size = MAX_HEADER_LIST_SIZE as u32 + 1;
        assert!(matches!(
            detector.check_flood(base),
            Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                ..
            })
        ));
    }

    #[test]
    fn test_flood_detector_detects_glitch_flood() {
        let base = Instant::now();
        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);

        detector.glitch_count = config.max_glitch_count + 1;
        assert!(matches!(
            detector.check_flood(base),
            Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                ..
            })
        ));
    }

    #[test]
    fn test_flood_detector_custom_thresholds() {
        let base = Instant::now();
        let config = H2FloodConfig {
            max_rst_stream_per_window: 5,
            max_ping_per_window: 10,
            max_settings_per_window: 3,
            max_empty_data_per_window: 8,
            max_continuation_frames: 2,
            max_glitch_count: 15,
            ..H2FloodConfig::default()
        };
        let mut detector = H2FloodDetector::new(config, base);

        // Below custom threshold -> no flood
        detector.rst_stream_count = 5;
        assert!(detector.check_flood(base).is_none());

        // Above custom threshold -> flood
        detector.rst_stream_count = 6;
        assert!(matches!(
            detector.check_flood(base),
            Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                ..
            })
        ));
    }

    #[test]
    fn test_flood_detector_reset_continuation() {
        let base = Instant::now();
        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);

        detector.continuation_count = 15;
        detector.accumulated_header_size = 30000;

        detector.reset_continuation();

        assert_eq!(detector.continuation_count, 0);
        assert_eq!(detector.accumulated_header_size, 0);
    }

    #[test]
    fn test_flood_detector_half_decay_on_window_expiry() {
        let base = Instant::now();
        let config = H2FloodConfig::default();
        let mut detector = H2FloodDetector::new(config, base);

        detector.rst_stream_count = 80;
        detector.ping_count = 60;
        detector.settings_count = 40;
        detector.empty_data_count = 20;
        detector.window_update_stream0_count = 90;
        detector.glitch_count = 50;

        // Expiry is expressed as the instant the caller hands in, not by
        // back-dating the detector's own window: the detector no longer reads
        // a clock, so `base + FLOOD_WINDOW_DURATION` IS the next window.
        // No sleep, no wall-clock dependency.
        //
        // To SEE THIS RED: in `maybe_reset_window`, change the guard to
        // `> FLOOD_WINDOW_DURATION` (strict). The boundary instant then no
        // longer expires the window, nothing decays, and all six asserts
        // below fail with the undecayed values (80/60/40/20/90/50).
        let _ = detector.check_flood(base + FLOOD_WINDOW_DURATION);

        assert_eq!(detector.rst_stream_count, 40);
        assert_eq!(detector.ping_count, 30);
        assert_eq!(detector.settings_count, 20);
        assert_eq!(detector.empty_data_count, 10);
        assert_eq!(detector.window_update_stream0_count, 45);
        assert_eq!(detector.glitch_count, 25);
    }

    #[test]
    fn test_flood_detector_window_update_stream0_trips_at_threshold() {
        let base = Instant::now();
        let config = H2FloodConfig {
            max_window_update_stream0_per_window: 5,
            ..H2FloodConfig::default()
        };
        let mut detector = H2FloodDetector::new(config, base);

        // At threshold — no flood yet (strict greater-than, matches existing counters).
        detector.window_update_stream0_count = 5;
        assert!(detector.check_flood(base).is_none());

        // Above threshold — flood with the correct violation reason + metric key.
        detector.window_update_stream0_count = 6;
        let violation = detector
            .check_flood(base)
            .expect("WINDOW_UPDATE stream-0 flood must trip above threshold");
        assert_eq!(violation.error, H2Error::EnhanceYourCalm);
        assert_eq!(violation.reason, "WINDOW_UPDATE stream 0");
        assert_eq!(
            violation.metric_key,
            "h2.flood.violation.window_update_stream0_window"
        );
        assert_eq!(violation.count, 6);
        assert_eq!(violation.threshold, 5);
    }

    #[test]
    fn test_flood_detector_window_update_stream0_honours_default() {
        // Default threshold must match the documented constant so operators
        // can reason about behaviour without reading code.
        let detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        assert_eq!(
            detector.config.max_window_update_stream0_per_window,
            DEFAULT_MAX_WINDOW_UPDATE_STREAM0_PER_WINDOW
        );
        assert_eq!(detector.window_update_stream0_count, 0);
    }

    #[test]
    fn test_flood_detector_decay_prevents_flood() {
        let base = Instant::now();
        let config = H2FloodConfig {
            max_rst_stream_per_window: 10,
            ..H2FloodConfig::default()
        };
        let mut detector = H2FloodDetector::new(config, base);

        // Set counter just above threshold
        detector.rst_stream_count = 12;

        // Without decay -> flood
        assert!(matches!(
            detector.check_flood(base),
            Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                ..
            })
        ));

        // Reset and cross into the next window via the injected instant.
        detector.rst_stream_count = 12;

        // After decay: 12/2 = 6, which is below threshold 10 -> no flood.
        //
        // To SEE THIS RED: make `maybe_reset_window` take `Instant::now()`
        // instead of its `now` parameter. The injected future instant is then
        // ignored, the window never expires, the count stays 12 > 10 and this
        // assert trips on the flood it should have decayed away.
        assert!(detector.check_flood(base + FLOOD_WINDOW_DURATION).is_none());
    }

    /// The PING and the SETTINGS frames of a connection are also counted over its
    /// whole life, 200,000 of each at most: the end of a window halves the counts
    /// of that window, and forgives nothing of those two.
    ///
    /// TO SEE THIS RED: change `DEFAULT_MAX_PING_LIFETIME` or
    /// `DEFAULT_MAX_SETTINGS_LIFETIME`, or halve the two counts in
    /// `H2FloodDetector::maybe_reset_window` with the others.
    #[test]
    fn test_flood_detector_ping_and_settings_lifetime_caps_do_not_decay() {
        const LIFETIME: u32 = 200_000;
        // Below the rate that ends a connection, for either frame.
        const PER_WINDOW: u32 = 400;
        let ping: fn(&mut H2FloodDetector) = H2FloodDetector::record_ping_frame;
        for (record, reason) in [
            (ping, "PING lifetime"),
            (H2FloodDetector::record_settings_frame, "SETTINGS lifetime"),
        ] {
            let mut now = Instant::now();
            let mut detector = H2FloodDetector::new(H2FloodConfig::default(), now);
            for received in 1..=LIFETIME {
                record(&mut detector);
                assert!(
                    detector.check_flood(now).is_none(),
                    "{reason}: {received} frames are allowed"
                );
                if received % PER_WINDOW == 0 {
                    now += FLOOD_WINDOW_DURATION;
                }
            }
            now += 1000 * FLOOD_WINDOW_DURATION;
            assert!(
                detector.check_flood(now).is_none(),
                "{reason}: still allowed"
            );

            record(&mut detector);
            let violation = detector.check_flood(now).expect("one frame too many");
            assert_eq!(violation.error, H2Error::EnhanceYourCalm);
            assert_eq!(
                (violation.reason, violation.count, violation.threshold),
                (reason, u64::from(LIFETIME) + 1, u64::from(LIFETIME))
            );
        }
    }

    #[test]
    fn test_flood_detector_lifetime_rst_cap_triggers_enhance_your_calm() {
        // CVE-2023-44487 Rapid Reset: a patient attacker that stays under
        // the half-decaying per-window threshold must still be stopped by
        // the lifetime cap. Simulate a response-started RST (no abusive
        // counter bump) so only the lifetime ceiling is tested.
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        for _ in 0..DEFAULT_MAX_RST_STREAM_LIFETIME {
            assert!(detector.record_rst_lifetime(true).is_none());
        }
        assert_eq!(
            detector.total_rst_received_lifetime,
            DEFAULT_MAX_RST_STREAM_LIFETIME
        );
        assert_eq!(detector.total_abusive_rst_received_lifetime, 0);
        // Next RST crosses the ceiling.
        assert!(matches!(
            detector.record_rst_lifetime(true),
            Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                ..
            })
        ));
    }

    #[test]
    fn test_flood_detector_abusive_rst_cap_triggers_first() {
        // Pre-response-start RSTs have a much lower ceiling; they trip
        // well before the generic lifetime cap.
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        for _ in 0..DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME {
            assert!(detector.record_rst_lifetime(false).is_none());
        }
        assert_eq!(
            detector.total_abusive_rst_received_lifetime,
            DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME
        );
        assert!(matches!(
            detector.record_rst_lifetime(false),
            Some(H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                ..
            })
        ));
    }

    #[test]
    fn test_flood_detector_emitted_rst_below_threshold_is_clean() {
        // Server may legitimately RST some streams (protocol errors,
        // client-side abuse caught by other mitigations). Staying at the
        // threshold must not trip the ceiling.
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        for _ in 0..DEFAULT_MAX_RST_STREAM_EMITTED_LIFETIME {
            assert!(detector.record_rst_emitted().is_none());
        }
        assert_eq!(
            detector.total_rst_streams_emitted_lifetime,
            DEFAULT_MAX_RST_STREAM_EMITTED_LIFETIME
        );
    }

    #[test]
    fn test_flood_detector_emitted_rst_cap_triggers_made_you_reset() {
        // CVE-2025-8671 MadeYouReset: unbounded server-emitted RST_STREAM is
        // a DoS vector equivalent to Rapid Reset with the emission direction
        // flipped. Crossing the ceiling must surface a EnhanceYourCalm
        // violation so the caller can GOAWAY.
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        for _ in 0..DEFAULT_MAX_RST_STREAM_EMITTED_LIFETIME {
            assert!(detector.record_rst_emitted().is_none());
        }
        let violation = detector
            .record_rst_emitted()
            .expect("emitting past the cap should produce a violation");
        assert!(matches!(
            violation,
            H2FloodViolation {
                error: H2Error::EnhanceYourCalm,
                reason: "MadeYouReset: lifetime server-emitted RST_STREAM",
                ..
            }
        ));
        assert_eq!(violation.count, DEFAULT_MAX_RST_STREAM_EMITTED_LIFETIME + 1);
        assert_eq!(violation.threshold, DEFAULT_MAX_RST_STREAM_EMITTED_LIFETIME);
    }

    #[test]
    fn test_flood_detector_emitted_rst_counter_does_not_decay() {
        let base = Instant::now();
        // Unlike the windowed rst_stream_count, the emitted lifetime counter
        // is strictly monotonic — a patient attacker cannot reset it by
        // waiting out a window. maybe_reset_window must NOT touch it.
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), base);
        for _ in 0..10 {
            detector.record_rst_emitted();
        }
        // Force a window reset through the injected instant.
        //
        // To SEE THIS RED: add `self.total_rst_streams_emitted_lifetime /= 2;`
        // to the decay block in `maybe_reset_window`. The counter halves to 5
        // and this assert fails — which is the MadeYouReset ceiling (CVE-2025-8671)
        // becoming evadable by waiting out a window.
        let _ = detector.check_flood(base + FLOOD_WINDOW_DURATION);
        assert_eq!(detector.total_rst_streams_emitted_lifetime, 10);
    }

    /// Every violation kind must carry a metric_key under the agreed
    /// `h2.flood.violation.*` namespace, and the keys must be unique. The
    /// statsd counter at `ConnectionH2::handle_flood_violation` reads
    /// `violation.metric_key` directly — drift between the construction site
    /// and the metric name would silently lose alerting on a CVE mitigation.
    #[test]
    fn test_flood_violation_metric_keys_are_unique_and_namespaced() {
        // Helper: run `record_rst_lifetime` until it trips, returning the metric_key.
        fn key_from_rst_lifetime(response_started: bool) -> &'static str {
            let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
            loop {
                if let Some(v) = detector.record_rst_lifetime(response_started) {
                    return v.metric_key;
                }
            }
        }

        // Helper: run `record_rst_emitted` until it trips, returning the metric_key.
        fn key_from_rst_emitted() -> &'static str {
            let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
            loop {
                if let Some(v) = detector.record_rst_emitted() {
                    return v.metric_key;
                }
            }
        }

        // Helper: drive a single `check_flood` counter past its threshold.
        // A nested `fn` cannot capture, so it takes its own snapshot; seeding
        // the window and checking it at the same instant means no decay can
        // interfere with the threshold this helper is probing.
        fn key_from_check_flood(setup: impl FnOnce(&mut H2FloodDetector)) -> &'static str {
            let now = Instant::now();
            let mut detector = H2FloodDetector::new(H2FloodConfig::default(), now);
            setup(&mut detector);
            detector
                .check_flood(now)
                .expect("setup should always trip a flood")
                .metric_key
        }

        let keys: [&'static str; 13] = [
            // Lifetime methods on the detector itself.
            key_from_rst_lifetime(true),
            key_from_rst_lifetime(false),
            key_from_rst_emitted(),
            // `check_flood` arms.
            key_from_check_flood(|d| d.rst_stream_count = u32::MAX),
            key_from_check_flood(|d| d.ping_count = u32::MAX),
            key_from_check_flood(|d| d.total_ping_received_lifetime = u32::MAX),
            key_from_check_flood(|d| d.settings_count = u32::MAX),
            key_from_check_flood(|d| d.total_settings_received_lifetime = u32::MAX),
            key_from_check_flood(|d| d.empty_data_count = u32::MAX),
            key_from_check_flood(|d| d.continuation_count = u32::MAX),
            key_from_check_flood(|d| d.window_update_stream0_count = u32::MAX),
            key_from_check_flood(|d| d.accumulated_header_size = u32::MAX),
            key_from_check_flood(|d| d.glitch_count = u32::MAX),
        ];

        for key in keys {
            assert!(
                key.starts_with("h2.flood.violation."),
                "metric key {key} is missing the h2.flood.violation. prefix",
            );
        }
        let mut deduped = keys.to_vec();
        deduped.sort_unstable();
        deduped.dedup();
        assert_eq!(
            deduped.len(),
            keys.len(),
            "metric keys must be unique across violation kinds; collisions: {keys:?}",
        );
        let mut published = crate::metrics::names::h2::FLOOD_VIOLATION_KEYS.to_vec();
        published.sort_unstable();
        assert_eq!(
            deduped, published,
            "names::h2::FLOOD_VIOLATION_KEYS (read by `sozu top`) must list exactly the emitted keys",
        );
    }

    #[test]
    fn test_flood_detector_response_started_rst_not_abusive() {
        // When the backend response has begun, the RST is cheap for us
        // too — it only bumps the generic lifetime counter.
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        for _ in 0..(DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME + 100) {
            assert!(detector.record_rst_lifetime(true).is_none());
        }
        assert_eq!(detector.total_abusive_rst_received_lifetime, 0);
        assert_eq!(
            detector.total_rst_received_lifetime,
            DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME + 100
        );
    }

    // ── RST caps scale with the streams a backend answered ──────────────────────────

    /// A long-lived connection that cancels a minority of its streams before
    /// the response — browser prefetches, an SPA aborting requests — never
    /// reaches the pre-response cap, however many cancels accumulate.
    ///
    /// TO SEE THIS RED: in `H2FloodDetector::record_rst_lifetime`, compare
    /// `total_abusive_rst_received_lifetime` against the floor alone
    /// (`> self.config.max_rst_stream_abusive_lifetime`). The 1001st cancel
    /// then trips although only a tenth of the streams were cancelled.
    #[test]
    fn test_flood_detector_minority_pre_response_cancels_never_trip() {
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        for stream in 0..100_000u64 {
            detector.record_stream_opened();
            if stream % 10 == 0 {
                assert!(
                    detector.record_rst_lifetime(false).is_none(),
                    "cancel #{} of {} streams must not trip",
                    detector.total_abusive_rst_received_lifetime,
                    detector.streams_opened
                );
            }
        }
        assert_eq!(detector.total_abusive_rst_received_lifetime, 10_000);
    }

    /// The Rapid Reset client resets every stream it opens: half of the
    /// streams is reached at once, so the cap trips right past the floor.
    #[test]
    fn test_flood_detector_rapid_reset_trips_just_past_the_floor() {
        // A stream reset before its response is never answered, so it never
        // counts toward `streams_opened`.
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        for _ in 0..DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME {
            assert!(detector.record_rst_lifetime(false).is_none());
        }
        let violation = detector
            .record_rst_lifetime(false)
            .expect("a reset of every opened stream must trip past the floor");
        assert_eq!(
            violation.metric_key,
            "h2.flood.violation.rst_stream_pre_response_lifetime"
        );
        assert_eq!(violation.count, DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME + 1);
    }

    /// Past the floor, the pre-response cap holds at half of all streams:
    /// `streams_opened` counts the answered ones and excludes the reset
    /// ones, so more resets than answered streams is more than half.
    #[test]
    fn test_flood_detector_pre_response_cap_is_half_of_streams_opened() {
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        for _ in 0..5000 {
            detector.record_stream_opened();
        }
        for _ in 0..5000 {
            assert!(detector.record_rst_lifetime(false).is_none());
        }
        assert!(
            detector.record_rst_lifetime(false).is_some(),
            "5001 pre-response resets beside 5000 answered streams is more than half"
        );
    }

    /// Forty percent of streams cancelled before their response, over a
    /// connection long enough to pass the floor many times, never trips;
    /// sixty percent does.
    #[test]
    fn test_flood_detector_pre_response_cap_trips_only_above_half() {
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        for round in 0..10_000 {
            for _ in 0..3 {
                detector.record_stream_opened();
            }
            for _ in 0..2 {
                assert!(
                    detector.record_rst_lifetime(false).is_none(),
                    "40% pre-response cancels must not trip (round {round})"
                );
            }
        }

        let mut flood = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        let mut tripped = false;
        for _ in 0..10_000 {
            for _ in 0..2 {
                flood.record_stream_opened();
            }
            for _ in 0..3 {
                tripped |= flood.record_rst_lifetime(false).is_some();
            }
        }
        assert!(tripped, "60% pre-response cancels must trip past the floor");
    }

    /// Peer-provoked emitted resets follow the same shape: a minority over a
    /// long connection never trips, one per stream trips past the floor.
    ///
    /// TO SEE THIS RED: in `H2FloodDetector::record_rst_emitted`, compare
    /// against the floor alone; the 10 001st provoked reset trips although it
    /// is one in twenty streams.
    #[test]
    fn test_flood_detector_emitted_cap_scales_with_streams_opened() {
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        for stream in 0..400_000u64 {
            detector.record_stream_opened();
            if stream % 20 == 0 {
                assert!(detector.record_rst_emitted().is_none());
            }
        }
        assert_eq!(detector.total_rst_streams_emitted_lifetime, 20_000);

        let mut flood = H2FloodDetector::new(H2FloodConfig::default(), Instant::now());
        for _ in 0..DEFAULT_MAX_RST_STREAM_EMITTED_LIFETIME {
            assert!(flood.record_rst_emitted().is_none());
        }
        assert!(
            flood.record_rst_emitted().is_some(),
            "one provoked reset per opened stream must trip past the floor"
        );
    }

    /// Pre-response resets the peer sends and resets it provokes Sōzu into
    /// are one budget: a peer that resets every stream before its response,
    /// half one way and half the other, trips the cap.
    #[test]
    fn test_flood_detector_pre_response_caps_share_one_count() {
        let config = H2FloodConfig {
            max_rst_stream_abusive_lifetime: 10,
            max_rst_stream_emitted_lifetime: 10,
            ..H2FloodConfig::default()
        };
        let mut detector = H2FloodDetector::new(config, Instant::now());
        for _ in 0..100 {
            detector.record_stream_opened();
        }
        let mut tripped = false;
        for _ in 0..60 {
            tripped |= detector.record_rst_lifetime(false).is_some();
            tripped |= detector.record_rst_emitted().is_some();
        }
        assert!(
            tripped,
            "120 pre-response resets beside 100 answered streams is more than half"
        );
    }

    // ── stream-0 WINDOW_UPDATE credit ───────────────────────────────────

    /// A peer returning connection credit for every DATA frame it receives
    /// sends one stream-0 WINDOW_UPDATE per frame, inside one window, as
    /// fast as the download goes. None of them is counted.
    ///
    /// TO SEE THIS RED: in `H2FloodDetector::record_window_update_stream0`,
    /// always advance `window_update_stream0_count`. The 2001st update trips.
    #[test]
    fn test_flood_detector_window_updates_answering_data_are_not_counted() {
        let now = Instant::now();
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), now);
        // 64 MiB in 16 KiB frames, acknowledged one frame at a time.
        for _ in 0..4096 {
            detector.record_data_frames_sent(1);
            detector.record_window_update_stream0();
            assert!(detector.check_flood(now).is_none());
        }
        assert_eq!(detector.window_update_stream0_count, 0);
    }

    /// A peer acknowledging every half of a 1 MiB window sends one update
    /// per 32 frames of 16 KiB: at any throughput, all are credited. A Sōzu
    /// in front, at one per half of its 16 MiB window, sends fewer still.
    #[test]
    fn test_flood_detector_chained_proxy_window_updates_are_not_counted() {
        let now = Instant::now();
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), now);
        for _ in 0..10_000 {
            detector.record_data_frames_sent(32);
            detector.record_window_update_stream0();
        }
        assert!(detector.check_flood(now).is_none());
        assert_eq!(detector.window_update_stream0_count, 0);
    }

    /// With no DATA sent, every stream-0 WINDOW_UPDATE is unsolicited and the
    /// per-window threshold still trips on the flood.
    #[test]
    fn test_flood_detector_unsolicited_window_updates_still_trip() {
        let now = Instant::now();
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), now);
        for _ in 0..DEFAULT_MAX_WINDOW_UPDATE_STREAM0_PER_WINDOW {
            detector.record_window_update_stream0();
            assert!(detector.check_flood(now).is_none());
        }
        detector.record_window_update_stream0();
        let violation = detector
            .check_flood(now)
            .expect("an unsolicited stream-0 WINDOW_UPDATE flood must trip");
        assert_eq!(
            violation.metric_key,
            "h2.flood.violation.window_update_stream0_window"
        );
    }

    /// Credit is bounded by the DATA actually sent: once spent, the excess is
    /// counted again.
    #[test]
    fn test_flood_detector_window_update_credit_is_spent_once() {
        let now = Instant::now();
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), now);
        detector.record_data_frames_sent(10);
        for _ in 0..(10 * WINDOW_UPDATE_STREAM0_CREDIT_PER_DATA_FRAME) {
            detector.record_window_update_stream0();
        }
        assert_eq!(detector.window_update_stream0_count, 0);
        assert_eq!(detector.window_update_stream0_credit, 0);
        detector.record_window_update_stream0();
        assert_eq!(detector.window_update_stream0_count, 1);
    }

    /// A long download cannot bank credit for a later flood: once the DATA
    /// stops, the credit falls back to twice the per-window threshold within
    /// a few windows, and updates past it count again.
    #[test]
    fn test_flood_detector_window_update_credit_is_capped() {
        let now = Instant::now();
        let mut detector = H2FloodDetector::new(H2FloodConfig::default(), now);
        detector.record_data_frames_sent(1_000_000);
        assert_eq!(detector.window_update_stream0_credit, 2_000_000);
        let mut at = now;
        for _ in 0..32 {
            at += FLOOD_WINDOW_DURATION;
            assert!(detector.check_flood(at).is_none());
        }
        let floor = u64::from(DEFAULT_MAX_WINDOW_UPDATE_STREAM0_PER_WINDOW)
            * WINDOW_UPDATE_STREAM0_CREDIT_PER_DATA_FRAME;
        assert_eq!(detector.window_update_stream0_credit, floor);
        for _ in 0..floor {
            detector.record_window_update_stream0();
        }
        assert_eq!(detector.window_update_stream0_count, 0);
        detector.record_window_update_stream0();
        assert_eq!(detector.window_update_stream0_count, 1);
    }

    /// A fast download with the peer's acknowledgements lagging a full
    /// window behind is not counted, even at a low threshold: the cap grows
    /// with the DATA in flight.
    #[test]
    fn test_flood_detector_window_update_credit_covers_data_in_flight() {
        let now = Instant::now();
        let config = H2FloodConfig {
            max_window_update_stream0_per_window: 100,
            ..H2FloodConfig::default()
        };
        let mut detector = H2FloodDetector::new(config, now);
        // 15 MiB of 16 KiB frames sent before the first update arrives.
        detector.record_data_frames_sent(960);
        for _ in 0..960 {
            detector.record_window_update_stream0();
        }
        assert!(detector.check_flood(now).is_none());
        assert_eq!(detector.window_update_stream0_count, 0);
    }

    // ── H2FloodConfig ──────────────────────────────────────────────────

    #[test]
    fn test_flood_config_default_values() {
        let config = H2FloodConfig::default();
        assert_eq!(config.max_rst_stream_per_window, 2000);
        assert_eq!(config.max_ping_per_window, 2000);
        assert_eq!(config.max_settings_per_window, 1000);
        assert_eq!(config.max_empty_data_per_window, 2000);
        assert_eq!(config.max_window_update_stream0_per_window, 2000);
        // Memory bounds, deliberately not scaled with the rate thresholds.
        assert_eq!(config.max_continuation_frames, 20);
        assert_eq!(config.max_header_fields, 128);
        assert_eq!(config.max_glitch_count, 2000);
        assert_eq!(config.max_rst_stream_lifetime, 200_000);
        assert_eq!(config.max_rst_stream_abusive_lifetime, 1000);
        assert_eq!(config.max_rst_stream_emitted_lifetime, 10_000);
        assert_eq!(config.max_header_list_size, MAX_HEADER_LIST_SIZE as u32);
    }

    #[test]
    fn test_flood_config_default_matches_constants() {
        let config = H2FloodConfig::default();
        assert_eq!(
            config.max_rst_stream_per_window,
            DEFAULT_MAX_RST_STREAM_PER_WINDOW
        );
        assert_eq!(config.max_ping_per_window, DEFAULT_MAX_PING_PER_WINDOW);
        assert_eq!(
            config.max_settings_per_window,
            DEFAULT_MAX_SETTINGS_PER_WINDOW
        );
        assert_eq!(
            config.max_empty_data_per_window,
            DEFAULT_MAX_EMPTY_DATA_PER_WINDOW
        );
        assert_eq!(
            config.max_continuation_frames,
            DEFAULT_MAX_CONTINUATION_FRAMES
        );
        assert_eq!(config.max_glitch_count, DEFAULT_MAX_GLITCH_COUNT);
    }

    #[test]
    fn test_flood_config_equality() {
        let config_a = H2FloodConfig::default();
        let config_b = H2FloodConfig::default();
        assert_eq!(config_a, config_b);

        let config_c = H2FloodConfig {
            max_rst_stream_per_window: 1,
            ..H2FloodConfig::default()
        };
        assert_ne!(config_a, config_c);
    }

    /// An unset knob keeps the compile-time default, exactly as the
    /// `unwrap_or(defaults.<field>)` table `crates/proto/src/http.rs` and
    /// `crates/proto/src/https.rs` used to carry did.
    #[test]
    fn test_flood_config_from_optional_all_none_is_default() {
        let config = H2FloodConfig::from_optional(
            None, None, None, None, None, None, None, None, None, None, None, None, None, None,
        );
        assert_eq!(config, H2FloodConfig::default());
    }

    /// `from_optional` takes fourteen same-typed positional arguments, so a
    /// transposed pair compiles silently and would quietly apply one operator
    /// knob's value to a different CVE's threshold. Fourteen distinct values,
    /// each asserted against its own field, is what makes that a test failure
    /// instead of a production surprise.
    #[test]
    fn test_flood_config_from_optional_maps_each_knob_to_its_own_field() {
        let config = H2FloodConfig::from_optional(
            Some(11),
            Some(12),
            Some(13),
            Some(14),
            Some(15),
            Some(16),
            Some(17),
            Some(18),
            Some(19),
            Some(20),
            Some(21),
            Some(22),
            Some(23),
            Some(24),
        );
        assert_eq!(config.max_rst_stream_per_window, 11);
        assert_eq!(config.max_ping_per_window, 12);
        assert_eq!(config.max_settings_per_window, 13);
        assert_eq!(config.max_empty_data_per_window, 14);
        assert_eq!(config.max_window_update_stream0_per_window, 15);
        assert_eq!(config.max_continuation_frames, 16);
        assert_eq!(config.max_glitch_count, 17);
        assert_eq!(config.max_rst_stream_lifetime, 18);
        assert_eq!(config.max_rst_stream_abusive_lifetime, 19);
        assert_eq!(config.max_rst_stream_emitted_lifetime, 20);
        assert_eq!(config.max_header_list_size, 21);
        assert_eq!(config.max_header_table_size, 22);
        assert_eq!(config.max_header_fields, 23);
        assert_eq!(config.stream_refusal_percent, 24);
    }

    /// Regression for sozu-proxy/sozu#1418: a zero that reached the runtime
    /// without passing config load must be clamped, not carried. `check_flood`
    /// compares `count > threshold`, so a zero per-window threshold trips on
    /// the first counted frame of every connection.
    #[test]
    fn test_flood_config_from_optional_clamps_every_zero_to_one() {
        let config = H2FloodConfig::from_optional(
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
        );
        assert_eq!(config.max_rst_stream_per_window, 1);
        assert_eq!(config.max_ping_per_window, 1);
        assert_eq!(config.max_settings_per_window, 1);
        assert_eq!(config.max_empty_data_per_window, 1);
        assert_eq!(config.max_window_update_stream0_per_window, 1);
        assert_eq!(config.max_continuation_frames, 1);
        assert_eq!(config.max_glitch_count, 1);
        assert_eq!(config.max_rst_stream_lifetime, 1);
        assert_eq!(config.max_rst_stream_abusive_lifetime, 1);
        assert_eq!(config.max_rst_stream_emitted_lifetime, 1);
        assert_eq!(config.max_header_list_size, 1);
        assert_eq!(config.max_header_table_size, 1);
        assert_eq!(config.max_header_fields, 1);
        // The one knob a zero does not clamp: it disables the soft refusal.
        assert_eq!(config.stream_refusal_percent, 0);
    }

    /// Every accessor reads back its own field — the same transposition guard
    /// as above, on the read side that `h2.rs` uses.
    #[test]
    fn test_flood_config_accessors_read_their_own_field() {
        let config = H2FloodConfig::from_optional(
            Some(11),
            Some(12),
            Some(13),
            Some(14),
            Some(15),
            Some(16),
            Some(17),
            Some(18),
            Some(19),
            Some(20),
            Some(21),
            Some(22),
            Some(23),
            Some(24),
        );
        assert_eq!(config.max_rst_stream_per_window(), 11);
        assert_eq!(config.max_ping_per_window(), 12);
        assert_eq!(config.max_settings_per_window(), 13);
        assert_eq!(config.max_empty_data_per_window(), 14);
        assert_eq!(config.max_window_update_stream0_per_window(), 15);
        assert_eq!(config.max_continuation_frames(), 16);
        assert_eq!(config.max_glitch_count(), 17);
        assert_eq!(config.max_rst_stream_lifetime(), 18);
        assert_eq!(config.max_rst_stream_abusive_lifetime(), 19);
        assert_eq!(config.max_rst_stream_emitted_lifetime(), 20);
        assert_eq!(config.max_header_list_size(), 21);
        assert_eq!(config.max_header_table_size(), 22);
        assert_eq!(config.max_header_fields(), 23);
        assert_eq!(config.stream_refusal_percent(), 24);
    }

    /// The limits of another listener judge what was counted so far. Each one that the
    /// peer has reached already stays as it was, and so does the one that it was told.
    ///
    /// TO SEE THIS RED: in `H2FloodDetector::adopt_limits`, take every limit of the new
    /// listener, or compare one of them with the count of another.
    #[test]
    fn the_limits_of_another_listener_keep_the_counts() {
        /// The limits that have a count, each one apart from the others.
        const COUNTED: [u32; 9] = [0, 1, 2, 3, 4, 5, 20, 7, 8];
        fn limits(first: u32) -> H2FloodConfig {
            let wide = |nth: usize| Some(u64::from(first + COUNTED[nth]));
            H2FloodConfig::from_optional(
                Some(first),
                Some(first + 1),
                Some(first + 2),
                Some(first + 3),
                Some(first + 4),
                Some(first + 9),
                Some(first + 5),
                wide(6),
                wide(7),
                wide(8),
                Some(first + 10),
                Some(first + 11),
                Some(first + 12),
                Some(first + 13),
            )
        }
        let now = Instant::now();
        let (so_far, next) = (limits(100), limits(50));
        // Each count in turn has reached its next limit, the others are just below.
        for reached in std::iter::once(None).chain((0..COUNTED.len()).map(Some)) {
            let mut detector = H2FloodDetector::new(so_far, now);
            let count = |nth| 50 + COUNTED[nth] - u32::from(reached != Some(nth));
            detector.rst_stream_count = count(0);
            detector.ping_count = count(1);
            detector.settings_count = count(2);
            detector.empty_data_count = count(3);
            detector.window_update_stream0_count = count(4);
            detector.glitch_count = count(5);
            detector.total_rst_received_lifetime = count(6).into();
            detector.total_abusive_rst_received_lifetime = count(7).into();
            detector.total_rst_streams_emitted_lifetime = count(8).into();

            detector.adopt_limits(next);

            let kept = |nth| match reached == Some(nth) {
                true => 100 + COUNTED[nth],
                false => 50 + COUNTED[nth],
            };
            let expected = H2FloodConfig {
                max_rst_stream_per_window: kept(0),
                max_ping_per_window: kept(1),
                max_settings_per_window: kept(2),
                max_empty_data_per_window: kept(3),
                max_window_update_stream0_per_window: kept(4),
                max_glitch_count: kept(5),
                max_rst_stream_lifetime: kept(6).into(),
                max_rst_stream_abusive_lifetime: kept(7).into(),
                max_rst_stream_emitted_lifetime: kept(8).into(),
                max_header_list_size: so_far.max_header_list_size,
                ..next
            };
            assert_eq!(detector.config(), expected, "{reached:?} is reached");
            assert_eq!(detector.ping_count, count(1), "the count stays");
            assert!(detector.check_flood(now).is_none(), "{reached:?}");
        }
    }
}
