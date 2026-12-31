//! Application state for `sozu top`.
//!
//! Pure data — no I/O, no rendering. The render loop reads `App` to draw a
//! frame; the transport threads push `Snapshot`s and `TopEvent`s that
//! `App::ingest_*` folds into the ring buffers, rate calculator, threshold
//! table, and pulse tracker.
//!
//! Three derived state primitives:
//!
//! - [`SparkRing`] — fixed-capacity VecDeque for sparkline samples (60 by
//!   default, one per second of history at the default `--refresh-ms = 1000`).
//! - [`RateCalculator`] — turns Sōzu's cumulative `Count` metrics into
//!   per-second deltas. A total goes backwards after `sozu metrics clear`, or
//!   when a worker is replaced and its counts leave the sum: the rate is `0`
//!   for that tick instead of a negative spike.
//! - [`ThresholdTable`] — colour-coding rules: any time a value crosses a
//!   threshold (5xx ratio > 1 %, slab.usage_percent > 80, h2 flood counters
//!   non-zero) the relevant pane flips to a warning/critical hue.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use sozu_command_lib::proto::command::{
    AggregatedMetrics, BackendMetrics, ClusterMetrics, FilteredMetrics, filtered_metrics,
};
use sozu_lib::metrics::names;

use super::theme::GlyphMode;
use super::transport::{CertsSnapshot, ListenersSnapshot, Snapshot, TopEvent};

/// Default ring depth for the on-screen sparkline series. 60 samples = one
/// minute of history at the default 1 s data tick. Matches the proto
/// `FilteredTimeSerie.last_minute` cadence so swapping to a server-side
/// time series later is a one-line change.
pub const SPARKLINE_DEPTH: usize = 60;

/// Default capacity for the in-memory recent-events ring shown in the
/// EVENTS pane / overview footer. Larger than the transport's `bounded(64)`
/// so the UI can keep an audit-style scrollback without forcing the
/// transport to back-pressure on its own bound.
pub const EVENT_RING_DEPTH: usize = 200;

/// How long the row of a cluster or a backend stays tinted after a
/// transition, and how long the row of one that is gone stays in its table.
pub const PULSE_DURATION: Duration = Duration::from_secs(4);

/// How long a message stays in the status bar, unless `Esc` removes it first.
pub const NOTICE_DURATION: Duration = Duration::from_secs(10);

/// Top-level pane selector mirrored to numbered tabs at the top of the
/// screen. Numbers match the keymap (`1 OVERVIEW`, `2 CLUSTERS`, …) so
/// muscle memory from hatop / btop / k9s carries over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Overview,
    Clusters,
    Backends,
    Listeners,
    Certs,
    H2,
    Events,
}

impl ActiveTab {
    pub const ALL: &'static [Self] = &[
        Self::Overview,
        Self::Clusters,
        Self::Backends,
        Self::Listeners,
        Self::Certs,
        Self::H2,
        Self::Events,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "OVERVIEW",
            Self::Clusters => "CLUSTERS",
            Self::Backends => "BACKENDS",
            Self::Listeners => "LISTENERS",
            Self::Certs => "CERTS",
            Self::H2 => "H2",
            Self::Events => "EVENTS",
        }
    }

    /// Map a 1-based key (`1`..`7`) to a tab. Returns `None` for keys
    /// outside the range so the caller can silently ignore.
    pub fn from_digit(d: u8) -> Option<Self> {
        Self::ALL.get(d.checked_sub(1)? as usize).copied()
    }

    /// Resolve a `:command-palette` alias to a tab. Centralises the
    /// alias table so adding a new tab only touches `ActiveTab` (label +
    /// from_alias) instead of also patching `apply_palette`.
    pub fn from_alias(alias: &str) -> Option<Self> {
        match alias {
            "overview" | "o" => Some(Self::Overview),
            "cluster" | "clusters" | "c" => Some(Self::Clusters),
            "backend" | "backends" | "b" => Some(Self::Backends),
            "listener" | "listeners" | "l" => Some(Self::Listeners),
            "cert" | "certs" => Some(Self::Certs),
            "h2" => Some(Self::H2),
            "event" | "events" | "e" => Some(Self::Events),
            _ => None,
        }
    }

    pub fn cycle(self, forward: bool) -> Self {
        let idx = Self::ALL.iter().position(|t| *t == self).unwrap_or(0);
        let len = Self::ALL.len();
        let next = if forward {
            (idx + 1) % len
        } else {
            (idx + len - 1) % len
        };
        Self::ALL[next]
    }
}

/// Fixed-capacity sparkline ring. Newest sample at the back of the deque.
#[derive(Debug, Clone)]
pub struct SparkRing {
    samples: VecDeque<u64>,
    capacity: usize,
}

impl SparkRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn push(&mut self, value: u64) {
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(value);
    }

    pub fn samples(&self) -> std::collections::vec_deque::Iter<'_, u64> {
        self.samples.iter()
    }

    pub fn last(&self) -> Option<u64> {
        self.samples.back().copied()
    }

    pub fn max(&self) -> u64 {
        self.samples.iter().copied().max().unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Resample the ring onto exactly `width` screen columns, index 0 being
    /// the leftmost column and the last one the newest sample, for a widget
    /// that draws one bar per element (ratatui's `Sparkline`).
    ///
    /// The x-axis is a fixed window of `capacity` samples (one per snapshot,
    /// so 60 s at the default `--refresh-ms` of 1000), whatever the width, so
    /// a full ring spans the whole width and a ring that is still filling
    /// occupies the right-hand `len / capacity` of it and grows leftward.
    /// A column covers the slots `[c * capacity / width,
    /// (c + 1) * capacity / width)` of that window; with more columns than
    /// slots every slot spans `width / capacity` columns, the remainder
    /// spread evenly with no gap, and with fewer the column takes the max of
    /// its slots so a spike never disappears. Columns with no sample are `0`.
    pub fn columns(&self, width: usize) -> Vec<u64> {
        if width == 0 || self.capacity == 0 {
            return vec![0; width];
        }
        // Slot `capacity - 1` holds the newest sample, so the oldest one
        // sits in slot `first_slot` and the slots before it are empty.
        let first_slot = self.capacity.saturating_sub(self.samples.len());
        (0..width)
            .map(|column| {
                let lo = column * self.capacity / width;
                let hi = ((column + 1) * self.capacity / width).max(lo + 1);
                (lo.max(first_slot)..hi)
                    .map(|slot| self.samples[slot - first_slot])
                    .max()
                    .unwrap_or(0)
            })
            .collect()
    }
}

/// Derives per-second rates from Sōzu's cumulative `Count` metrics. Stores
/// the previous (value, instant) per metric key. `record` returns the rate, or
/// `None` for the first observation, which has no baseline. A value below the
/// stored one gives a rate of `0`, not a negative one: the counter went
/// backwards after `sozu metrics clear`, or because a worker was replaced and
/// its counts left the sum.
#[derive(Debug, Default)]
pub struct RateCalculator {
    history: HashMap<String, (i64, Instant)>,
}

impl RateCalculator {
    pub fn record(&mut self, key: &str, value: i64, sampled_at: Instant) -> Option<f64> {
        let result = match self.history.get(key) {
            Some((prev_value, prev_at)) if value >= *prev_value => {
                let dt = sampled_at.saturating_duration_since(*prev_at).as_secs_f64();
                if dt > 0.0 {
                    Some(((value - *prev_value) as f64) / dt)
                } else {
                    Some(0.0)
                }
            }
            Some(_) => Some(0.0), // the counter went backwards
            None => None,         // first observation: caller can show "—"
        };
        self.history.insert(key.to_owned(), (value, sampled_at));
        result
    }

    /// Drop history entries whose key the predicate rejects. Called from
    /// `App::ingest_snapshot` after recording with the per-cluster keys
    /// present in the freshest snapshot so disappearing clusters do not
    /// leave `(prev_value, prev_at)` lingering forever.
    pub fn retain<F: FnMut(&str) -> bool>(&mut self, mut keep: F) {
        self.history.retain(|k, _| keep(k.as_str()));
    }
}

/// A transition shown until a date.
#[derive(Debug)]
struct Pulse<Row> {
    until: Instant,
    /// The last row of a cluster or a backend that is no longer in the
    /// metrics. Without it the transition would have no row to tint.
    last_row: Option<Row>,
}

/// What-changed pulse tracker. Snapshot-to-snapshot diffs surface as a
/// tint on the affected rows for [`PULSE_DURATION`], so the eye catches
/// transitions even when the operator looked away for a moment.
///
/// Three classes of pulse:
///
/// - a cluster id present in the previous `AggregatedMetrics.clusters` map
///   is absent in the new one: the cluster was removed, or no worker
///   reports it any more;
/// - a backend whose `backend.available` gauge was `1` or more reads `0`, or
///   is gone. The companion `EventKind::BackendDown` event lands in the
///   EVENTS pane; this pulse highlights the BACKENDS row in lockstep;
/// - a new cluster id arrives. Lower-priority pulse (uses `cool` tier, not
///   `hot`).
#[derive(Debug, Default)]
pub struct PulseTracker {
    cluster_disappeared: HashMap<String, Pulse<ClusterRow>>,
    cluster_appeared: HashMap<String, Instant>,
    backend_down: HashMap<(String, String), Pulse<BackendRow>>,
}

impl PulseTracker {
    /// Drop the pulses whose time has passed. Returns whether there was one:
    /// the screen then has a tint or a row to lose.
    fn tick(&mut self, now: Instant) -> bool {
        let before = self.len();
        self.cluster_disappeared
            .retain(|_, pulse| pulse.until > now);
        self.cluster_appeared.retain(|_, until| *until > now);
        self.backend_down.retain(|_, pulse| pulse.until > now);
        self.len() < before
    }

    fn len(&self) -> usize {
        self.cluster_disappeared.len() + self.cluster_appeared.len() + self.backend_down.len()
    }

    /// Start a pulse for every transition between two consecutive snapshots.
    /// A cluster or a backend that is back loses the pulse of its departure.
    fn diff(&mut self, previous: &AggregatedMetrics, current: &AggregatedMetrics, now: Instant) {
        let until = now + PULSE_DURATION;
        for (id, cluster) in &previous.clusters {
            if !current.clusters.contains_key(id) {
                self.cluster_appeared.remove(id);
                let last_row = ClusterRow {
                    gone: true,
                    ..cluster_row(id, cluster, 0)
                };
                self.cluster_disappeared.insert(
                    id.to_owned(),
                    Pulse {
                        until,
                        last_row: Some(last_row),
                    },
                );
            }
        }
        for id in current.clusters.keys() {
            if !previous.clusters.contains_key(id) {
                self.cluster_disappeared.remove(id);
                self.cluster_appeared.insert(id.to_owned(), until);
            }
        }

        let present: HashSet<(&str, &str)> = backends_of(current)
            .map(|(cluster_id, backend)| (cluster_id, backend.backend_id.as_str()))
            .collect();
        let up: HashSet<(&str, &str)> = backends_of(current)
            .filter(|(_, backend)| is_available(backend))
            .map(|(cluster_id, backend)| (cluster_id, backend.backend_id.as_str()))
            .collect();
        self.backend_down.retain(|(cluster_id, backend_id), pulse| {
            let key = (cluster_id.as_str(), backend_id.as_str());
            if present.contains(&key) {
                pulse.last_row = None;
            }
            !up.contains(&key)
        });
        for (cluster_id, backend) in backends_of(previous) {
            let key = (cluster_id, backend.backend_id.as_str());
            let last_row = if !present.contains(&key) {
                Some(BackendRow {
                    gone: true,
                    ..backend_row(cluster_id, backend, 0.0, 0.0)
                })
            } else if is_available(backend) && !up.contains(&key) {
                None
            } else {
                continue;
            };
            self.backend_down.insert(
                (cluster_id.to_owned(), backend.backend_id.to_owned()),
                Pulse { until, last_row },
            );
        }

        debug_assert!(
            self.cluster_disappeared
                .keys()
                .all(|id| !current.clusters.contains_key(id)),
            "a cluster of the snapshot has one row, its own"
        );
        debug_assert!(
            self.backend_down
                .iter()
                .all(|((cluster_id, backend_id), pulse)| {
                    pulse.last_row.is_none()
                        || !present.contains(&(cluster_id.as_str(), backend_id.as_str()))
                }),
            "a backend of the snapshot has one row, its own"
        );
    }

    /// The rows of the clusters that disappeared, while their pulse lasts.
    fn gone_clusters(&self) -> impl Iterator<Item = &ClusterRow> {
        self.cluster_disappeared
            .values()
            .filter_map(|pulse| pulse.last_row.as_ref())
    }

    /// The rows of the backends that disappeared, while their pulse lasts.
    fn gone_backends(&self) -> impl Iterator<Item = &BackendRow> {
        self.backend_down
            .values()
            .filter_map(|pulse| pulse.last_row.as_ref())
    }

    pub fn cluster_pulse(&self, cluster_id: &str) -> Option<PulseKind> {
        self.cluster_disappeared
            .contains_key(cluster_id)
            .then_some(PulseKind::Disappeared)
            .or_else(|| {
                self.cluster_appeared
                    .contains_key(cluster_id)
                    .then_some(PulseKind::Appeared)
            })
    }

    pub fn backend_pulse(&self, cluster_id: &str, backend_id: &str) -> Option<PulseKind> {
        self.backend_down
            .contains_key(&(cluster_id.to_owned(), backend_id.to_owned()))
            .then_some(PulseKind::WentDown)
    }
}

/// Every backend of a snapshot, with the id of its cluster.
fn backends_of(metrics: &AggregatedMetrics) -> impl Iterator<Item = (&str, &BackendMetrics)> {
    metrics.clusters.iter().flat_map(|(cluster_id, cluster)| {
        cluster
            .backends
            .iter()
            .map(move |backend| (cluster_id.as_str(), backend))
    })
}

fn is_available(backend: &BackendMetrics) -> bool {
    gauge_value(backend.metrics.get(names::backend::AVAILABLE)).is_some_and(|up| up >= 1)
}

/// Visual class of a pulse, mapped to a skin tier by the renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PulseKind {
    /// Cluster row vanished — operationally surprising. Hot tier.
    Disappeared,
    /// Cluster row appeared. Cool tier.
    Appeared,
    /// Backend transitioned from up to down. Hot tier.
    WentDown,
}

/// Threshold table used by the colour-coding rules. Each field is the
/// boundary above which the relevant pane flips its row/cell into a
/// warning/critical hue. `doc/sozu-top.md` documents the values, which are
/// fixed.
#[derive(Debug, Clone)]
pub struct ThresholdTable {
    /// % of requests that returned 5xx in the most recent tick. Rows above
    /// this go critical.
    pub error_ratio_critical_pct: f64,
    /// `slab.usage_percent` value above which the saturation sparkline goes hot.
    pub slab_critical_pct: f64,
    /// p99 in ms above which the latency sparkline goes hot.
    pub latency_p99_critical_ms: f64,
}

impl Default for ThresholdTable {
    fn default() -> Self {
        Self {
            error_ratio_critical_pct: 1.0,
            slab_critical_pct: 80.0,
            latency_p99_critical_ms: 500.0,
        }
    }
}

impl ThresholdTable {
    /// Return a short critical-banner headline if any of the configured
    /// thresholds is currently crossed. Used by the renderer to drive the
    /// big-text alert overlay. `None` means "everything's fine"; the
    /// renderer skips the banner row in that case.
    pub fn critical_message(&self, overview: &OverviewState) -> Option<&'static str> {
        if overview
            .latency_p99_ms
            .last()
            .is_some_and(|v| v as f64 >= self.latency_p99_critical_ms)
        {
            return Some("HIGH LATENCY");
        }
        if overview
            .service_time_p99_ms
            .last()
            .is_some_and(|v| v as f64 >= self.latency_p99_critical_ms)
        {
            return Some("SOZU SLOW");
        }
        if overview
            .saturation_pct
            .last()
            .is_some_and(|v| v as f64 >= self.slab_critical_pct)
        {
            return Some("SATURATION");
        }
        None
    }
}

/// HTTP 5xx error-status counters Sōzu synthesises as default answers
/// (500, 502, 503, 504, 507). Hoisted out of the cluster_rows /
/// fold_overview iterators so both call sites share one source of
/// truth for "what counts as a 5xx error in operator dashboards" and a
/// new error variant can be added in one place.
const ERRORS_5XX: [&str; 5] = [
    names::http_status::S500,
    names::http_status::S502,
    names::http_status::S503,
    names::http_status::S504,
    names::http_status::S507,
];

/// Synthetic `RateCalculator` key for the aggregate overview RPS.
/// Namespaced so it cannot collide with the per-cluster keys
/// `cluster_rate_key` produces. Hidden from operator-facing surfaces.
const OVERVIEW_REQUESTS_KEY: &str = "__overview.requests";

/// Build the `RateCalculator` key for a cluster's requests counter.
/// Same `__cluster.` namespace as other future per-cluster series.
fn cluster_rate_key(cluster_id: &str) -> String {
    format!("__cluster.{cluster_id}.requests")
}

/// Build the `RateCalculator` key for a per-(cluster, backend) counter.
/// `suffix` distinguishes `bytes_in` vs `bytes_out` so both rates share
/// one namespace without aliasing.
fn backend_rate_key(cluster_id: &str, backend_id: &str, suffix: &str) -> String {
    format!("__backend.{cluster_id}.{backend_id}.{suffix}")
}

/// Proxy-level metric keys the H2 pane plots in its trend column.
/// Kept in one place so a key rename in `lib::metrics::names` cannot
/// silently drop a sparkline from the pane.
pub(crate) const H2_TRACKED_KEYS: &[&str] = &[
    names::h2::CONNECTION_ACTIVE_STREAMS,
    names::http::ALPN_H2,
    names::http::ALPN_HTTP11,
    names::client::CONNECTIONS,
    names::h2::CONNECTION_WINDOW_BYTES,
    names::h2::CONNECTION_PENDING_WINDOW_UPDATES,
    names::h2::FLOW_CONTROL_STALL,
    names::h2::FRAMES_TX_WINDOW_UPDATE,
    names::h2::FRAMES_TX_RST_STREAM,
    names::h2::FRAMES_TX_GOAWAY,
    names::h2::HEADERS_REJECTED_BUDGET_OVERRUN,
    names::h2::FLOOD_VIOLATION_RST_STREAM_PRE_RESPONSE_LIFETIME,
    names::h2::FLOOD_VIOLATION_RST_STREAM_LIFETIME,
    names::h2::FLOOD_VIOLATION_RST_STREAM_EMITTED_LIFETIME,
    names::h2::FLOOD_VIOLATION_RST_STREAM_WINDOW,
    names::h2::FLOOD_STREAM_REFUSED,
    names::h2::FLOOD_VIOLATION_CONTINUATION_PER_BLOCK,
    names::h2::FLOOD_VIOLATION_HEADER_SIZE_PER_BLOCK,
    names::h2::FLOOD_VIOLATION_PING_WINDOW,
    names::h2::FLOOD_VIOLATION_PING_LIFETIME,
    names::h2::FLOOD_VIOLATION_SETTINGS_WINDOW,
    names::h2::FLOOD_VIOLATION_SETTINGS_LIFETIME,
    names::h2::FLOOD_VIOLATION_EMPTY_DATA_WINDOW,
    names::h2::FLOOD_VIOLATION_WINDOW_UPDATE_STREAM0_WINDOW,
    names::h2::FLOOD_VIOLATION_GLITCH_WINDOW,
    names::h2::WINDOW_UPDATE_DROPPED,
    names::h2::RST_STREAM_DROPPED,
    names::h2::CLOSE_WITH_ACTIVE_STREAMS,
];

/// Inline sparkline as a single-line glyph string. Used in table cells
/// where the ratatui `Sparkline` widget is overkill. `alphabet` is the
/// glyph ramp from `GlyphMode::trend_alphabet` (Block / Braille / Tty);
/// samples are scaled to the ring's max so a flat-zero series prints
/// as the lowest glyph on every position.
fn render_spark_bars<I: IntoIterator<Item = u64>>(samples: I, alphabet: &[char]) -> String {
    let samples: Vec<u64> = samples.into_iter().collect();
    if samples.is_empty() || alphabet.is_empty() {
        return "—".to_owned();
    }
    let max = samples.iter().copied().max().unwrap_or(0).max(1);
    let last_idx = alphabet.len() - 1;
    samples
        .iter()
        .map(|v| {
            let idx = ((v * last_idx as u64) / max) as usize;
            alphabet[idx.min(last_idx)]
        })
        .collect()
}

/// Top-level UI state. Pure data; the render loop snapshots it for each
/// frame and the transport threads push into it via `App::ingest_*`.
#[derive(Debug)]
pub struct App {
    pub active_tab: ActiveTab,
    pub overview: OverviewState,
    pub events: VecDeque<TopEvent>,
    pub thresholds: ThresholdTable,
    pub last_snapshot_at: Option<Instant>,
    /// Most recent `AggregatedMetrics` retained verbatim so panes that need
    /// the live cluster / backend / listener map (CLUSTERS, BACKENDS, …)
    /// don't have to maintain their own derivation. The OVERVIEW pane
    /// reads ring buffers, not this; this is for table-shaped panes.
    pub last_metrics: Option<AggregatedMetrics>,
    /// Most recent `ListenersList` from the listeners-collector thread.
    /// Polled at a slower cadence than metrics (5 s) because listener
    /// state changes are operator-paced.
    pub last_listeners: Option<ListenersSnapshot>,
    /// Most recent certificate inventory from the certs-collector thread.
    /// Polled every 30 s — cert mutations flow through the EVENTS pane
    /// in real time, so the slow refresh is fine for the inventory view.
    pub last_certs: Option<CertsSnapshot>,
    /// What the operator should know, for instance a skin that does not load
    /// or a poll that fails; empty when there is nothing. See
    /// [`App::notice`].
    status: String,
    /// When the message returned by [`App::notice`] was first on the screen.
    notice_since: Option<Instant>,
    pub should_quit: bool,
    pub help_visible: bool,
    /// Cluster-table sort column. Default surfaces unhealthy/error-rate
    /// first, then RPS — operators want the failing clusters at the top of
    /// the pane so the eye lands on them without scrolling.
    pub cluster_sort: ClusterSortKey,
    /// Reverse the cluster-table sort ordering when `true`.
    pub cluster_sort_reverse: bool,
    /// Backend-table sort column. Default `Bandwidth` (busiest backend at
    /// the top).
    pub backend_sort: BackendSortKey,
    pub backend_sort_reverse: bool,
    /// "What changed" tracker — surfaces disappearing clusters and newly-
    /// unhealthy backends as a short-lived row tint.
    pub pulse: PulseTracker,
    /// Resolved glyph mode (Braille / Block / TTY-ASCII). Set once at
    /// startup by `GlyphMode::resolve(cfg.glyphs)`. Panes that draw
    /// sparkline-adjacent custom glyphs read this to pick a ramp; the
    /// rest of the UI uses ratatui's built-in `Sparkline` widget which
    /// has its own internal ramp.
    pub glyphs: GlyphMode,
    /// k9s-style colon palette state. When `palette_open` is true the
    /// renderer replaces the function-key bar with a one-line input
    /// box; `palette_input` carries the in-progress text.
    pub palette_open: bool,
    pub palette_input: tui_input::Input,
    /// Last unknown command or recoverable error from the palette. The
    /// renderer surfaces this on the function-key bar so the operator
    /// sees why their command bounced.
    pub palette_error: Option<String>,
    /// Dirty flag for the render loop: set whenever something visible
    /// changes, a pulse that ends included. The renderer checks this via
    /// `take_dirty` and skips the synchronized-update + draw cycle
    /// otherwise. Initialised `true` so the first frame paints
    /// unconditionally.
    is_dirty: bool,
    rates: RateCalculator,
    /// Per-cluster requests-per-second derived from `names::backend::REQUESTS`
    /// counters. Computed once per `ingest_snapshot` via `RateCalculator`
    /// and consumed by `cluster_rows` so the CLUSTERS pane shows a rate,
    /// not a cumulative counter.
    cluster_rps: HashMap<String, u64>,
    /// Per-(cluster, backend) bytes-per-second download rate derived
    /// from cumulative `names::backend::BYTES_IN` counters. Stored as
    /// bytes/sec; the renderer scales to bits/sec at format time so
    /// the column reads in Kbps / Mbps / Gbps. Cleared and rebuilt on
    /// every `ingest_snapshot`.
    backend_rate_in_bps: HashMap<(String, String), f64>,
    /// Per-(cluster, backend) bytes-per-second upload rate derived
    /// from cumulative `names::backend::BYTES_OUT`.
    backend_rate_out_bps: HashMap<(String, String), f64>,
    /// Per-metric sample rings driving the H2 pane's trend column.
    /// Populated by `fold_h2_trends` once per `ingest_snapshot`. Keys
    /// are the canonical `names::*` strings the pane reads, so a key
    /// rename can never silently freeze a trend column.
    h2_trends: HashMap<&'static str, SparkRing>,
    /// Snapshot ingest is suspended when `true`. The transport keeps
    /// polling and the cardinality lease keeps renewing, but the App
    /// ignores incoming `Snapshot`s so the visible state is frozen on
    /// the last frame. Toggled by F5 / `p`.
    pub paused: bool,
}

/// Direction of a sorted table, as its title and its header show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    Ascending,
    Descending,
}

impl SortDirection {
    fn reversed_if(self, reverse: bool) -> Self {
        match (self, reverse) {
            (direction, false) => direction,
            (Self::Ascending, true) => Self::Descending,
            (Self::Descending, true) => Self::Ascending,
        }
    }

    /// `ordering`, that of two values from the smallest to the largest, in
    /// this direction.
    fn apply(self, ordering: std::cmp::Ordering) -> std::cmp::Ordering {
        match self {
            Self::Ascending => ordering,
            Self::Descending => ordering.reverse(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ascending => "asc",
            Self::Descending => "desc",
        }
    }

    pub fn arrow(self) -> &'static str {
        match self {
            Self::Ascending => "▲",
            Self::Descending => "▼",
        }
    }
}

/// Columns the CLUSTERS pane can sort by. Cycled with `s`; reversed with
/// `S`. Default: `ErrorRate` desc → unhealthy clusters surface first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterSortKey {
    ClusterId,
    Rps,
    ErrorRate,
    LatencyP99,
    BackendsAvailable,
}

impl ClusterSortKey {
    pub const ALL: &'static [Self] = &[
        Self::ErrorRate,
        Self::Rps,
        Self::LatencyP99,
        Self::BackendsAvailable,
        Self::ClusterId,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::ClusterId => "id",
            Self::Rps => "rps",
            Self::ErrorRate => "err%",
            Self::LatencyP99 => "p99",
            Self::BackendsAvailable => "backends",
        }
    }

    /// The direction that puts first what the operator looks for: the ids in
    /// order, the cluster with the fewest backends, and the largest value of
    /// the other columns.
    fn natural_direction(self) -> SortDirection {
        match self {
            Self::ClusterId | Self::BackendsAvailable => SortDirection::Ascending,
            Self::Rps | Self::ErrorRate | Self::LatencyP99 => SortDirection::Descending,
        }
    }

    pub fn cycle(self) -> Self {
        let idx = Self::ALL.iter().position(|k| *k == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Default)]
pub struct OverviewState {
    pub rps: SparkRing,
    pub latency_p99_ms: SparkRing,
    /// p99 of sozu's own `service_time` (request processing inside the
    /// proxy, NOT including the backend round-trip). Sparkline kept as
    /// raw milliseconds for direct comparison with `latency_p99_ms`.
    pub service_time_p99_ms: SparkRing,
    pub saturation_pct: SparkRing,
    /// Active session gauge (`http.active_requests` or fallback). Surfaced
    /// as a big numeral above the saturation sparkline.
    pub active_sessions: u64,
    /// `client.connections` gauge. Surfaced as a big numeral above the
    /// RPS sparkline.
    pub client_connections: u64,
}

impl Default for SparkRing {
    fn default() -> Self {
        Self::new(SPARKLINE_DEPTH)
    }
}

impl App {
    pub fn new() -> Self {
        Self {
            active_tab: ActiveTab::Overview,
            overview: OverviewState::default(),
            events: VecDeque::with_capacity(EVENT_RING_DEPTH),
            thresholds: ThresholdTable::default(),
            last_snapshot_at: None,
            last_metrics: None,
            last_listeners: None,
            last_certs: None,
            status: String::new(),
            notice_since: None,
            should_quit: false,
            help_visible: false,
            cluster_sort: ClusterSortKey::ErrorRate,
            cluster_sort_reverse: false,
            backend_sort: BackendSortKey::Bandwidth,
            backend_sort_reverse: false,
            pulse: PulseTracker::default(),
            glyphs: GlyphMode::Block,
            palette_open: false,
            palette_input: tui_input::Input::default(),
            palette_error: None,
            is_dirty: true,
            rates: RateCalculator::default(),
            cluster_rps: HashMap::new(),
            backend_rate_in_bps: HashMap::new(),
            backend_rate_out_bps: HashMap::new(),
            h2_trends: HashMap::new(),
            paused: false,
        }
    }

    /// Read-and-clear the dirty flag for the renderer. Returns `true` when
    /// something visible changed since the last frame.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.is_dirty, false)
    }

    /// Force the next frame to redraw, even though no snapshot landed.
    pub fn mark_dirty(&mut self) {
        self.is_dirty = true;
    }

    /// The message to show in the status bar: the error of the palette, which
    /// answers what the operator just typed, else the status.
    pub fn notice(&self) -> Option<&str> {
        let status = (!self.status.is_empty()).then_some(self.status.as_str());
        self.palette_error.as_deref().or(status)
    }

    /// Show `message` in the status bar, in place of the previous one. The same
    /// message again starts its time again: a failure that lasts stays on the
    /// screen.
    pub fn set_status(&mut self, message: String) {
        self.status = message;
        if self.palette_error.is_none() {
            self.notice_since = None;
        }
        self.is_dirty = true;
    }

    /// Remove the message of the status bar. A status that waited behind the
    /// error of the palette takes its place.
    pub fn dismiss_notice(&mut self) {
        if self.palette_error.take().is_none() {
            self.status.clear();
        }
        self.notice_since = None;
        self.is_dirty = true;
    }

    /// Remove the message of the status bar once it has been there for
    /// [`NOTICE_DURATION`]. Called by the render loop at every frame. The time
    /// does not run while the palette covers the bar.
    pub fn tick_notice(&mut self, now: Instant) {
        if self.palette_open || self.notice().is_none() {
            return;
        }
        let since = *self.notice_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= NOTICE_DURATION {
            self.dismiss_notice();
        }
    }

    /// Fold an inbound transport `Snapshot` into the ring buffers. Called by
    /// the render loop on every drain of the `crossbeam_channel`. Cheap (one
    /// linear scan over the proxy / cluster maps).
    pub fn ingest_snapshot(&mut self, snap: &Snapshot) {
        if self.paused {
            // F5 / `p` freezes the visible state without dropping the
            // transport lease. Skip the entire fold so sparklines and
            // tables stay on the last frame instead of advancing.
            return;
        }
        self.last_snapshot_at = Some(snap.received_at);
        self.fold_overview(&snap.metrics, snap.received_at);
        self.fold_h2_trends(&snap.metrics);
        // Diff vs the last seen snapshot BEFORE replacing it. The first
        // snapshot has nothing to be compared with, and tints no row.
        if let Some(previous) = self.last_metrics.as_ref() {
            self.pulse.diff(previous, &snap.metrics, snap.received_at);
        }
        // Keep the latest `AggregatedMetrics` for the CLUSTERS / BACKENDS
        // panes. Cloning isn't cheap for very-high-cardinality fleets
        // (>1000 clusters), but in practice the master already paid this
        // cost on the wire; revisit only if profile data justifies it.
        self.last_metrics = Some(snap.metrics.clone());
        self.is_dirty = true;
    }

    /// Push the latest sample for every H2-pane-tracked metric into its
    /// SparkRing. Reads gauges and counters uniformly so flow-control
    /// gauges and frame counters share one trend renderer. New keys are
    /// allocated on first observation; the SparkRing rolls a 60-sample
    /// window forward as snapshots arrive.
    fn fold_h2_trends(&mut self, m: &AggregatedMetrics) {
        for key in H2_TRACKED_KEYS {
            let value = gauge_value(m.proxying.get(*key))
                .or_else(|| count_value(m.proxying.get(*key)).map(|c| c.max(0) as u64))
                .unwrap_or(0);
            self.h2_trends
                .entry(*key)
                .or_insert_with(|| SparkRing::new(SPARKLINE_DEPTH))
                .push(value);
        }
    }

    /// Render the trend bars for an H2-pane metric. Returns "—" when no
    /// samples have landed (cold start). Otherwise produces a string of
    /// characters from the resolved `GlyphMode` alphabet, scaled to the
    /// largest sample in the ring so a flat-line zero series prints as
    /// the minimum-height character.
    pub fn h2_trend_bars(&self, key: &str) -> String {
        match self.h2_trends.get(key) {
            Some(ring) if !ring.is_empty() => {
                render_spark_bars(ring.samples().copied(), self.glyphs.trend_alphabet())
            }
            _ => "—".to_owned(),
        }
    }

    /// End the pulses whose time has passed, and have the next frame drawn
    /// without them. Called by the render loop at every frame, since no
    /// snapshot may arrive at that moment.
    pub fn tick_pulses(&mut self, now: Instant) {
        if self.pulse.tick(now) {
            self.is_dirty = true;
        }
    }

    /// Build the per-cluster summary rows for the CLUSTERS pane, those of
    /// the clusters that just disappeared included. Computed on demand
    /// (renderer call) rather than cached so the sort + reverse state can
    /// change between frames without a full re-fold.
    pub fn cluster_rows(&self) -> Vec<ClusterRow> {
        let metrics = match self.last_metrics.as_ref() {
            Some(m) => m,
            None => return Vec::new(),
        };
        let mut rows: Vec<ClusterRow> = metrics
            .clusters
            .iter()
            .map(|(id, cm)| cluster_row(id, cm, self.cluster_rps.get(id).copied().unwrap_or(0)))
            .chain(self.pulse.gone_clusters().cloned())
            .collect();
        let direction = self.cluster_sort_direction();
        rows.sort_by(|a, b| {
            let ascending = match self.cluster_sort {
                ClusterSortKey::ClusterId => a.cluster_id.cmp(&b.cluster_id),
                ClusterSortKey::Rps => a.rps.cmp(&b.rps),
                ClusterSortKey::ErrorRate => a.error_rate_pct.total_cmp(&b.error_rate_pct),
                ClusterSortKey::LatencyP99 => a.p99_ms.cmp(&b.p99_ms),
                ClusterSortKey::BackendsAvailable => {
                    a.backends_available.cmp(&b.backends_available)
                }
            };
            // Rows of equal rank keep one order from frame to frame.
            direction
                .apply(ascending)
                .then_with(|| a.cluster_id.cmp(&b.cluster_id))
        });
        rows
    }

    /// The direction the CLUSTERS table is sorted in.
    pub fn cluster_sort_direction(&self) -> SortDirection {
        self.cluster_sort
            .natural_direction()
            .reversed_if(self.cluster_sort_reverse)
    }

    /// The direction the BACKENDS table is sorted in.
    pub fn backend_sort_direction(&self) -> SortDirection {
        self.backend_sort
            .natural_direction()
            .reversed_if(self.backend_sort_reverse)
    }

    /// Build the per-backend rows for the BACKENDS pane. Flattens every
    /// `(cluster_id, BackendMetrics)` pair across the freshest snapshot, and
    /// adds the backends that just disappeared.
    /// Sorted per `backend_sort` / `backend_sort_reverse`.
    pub fn backend_rows(&self) -> Vec<BackendRow> {
        let metrics = match self.last_metrics.as_ref() {
            Some(m) => m,
            None => return Vec::new(),
        };
        let mut rows: Vec<BackendRow> = backends_of(metrics)
            .map(|(cluster_id, backend)| {
                // Per-second rate from the cumulative `BYTES_IN`/`OUT`
                // counters. The rate map is populated by `fold_overview`
                // on every snapshot so the lookup is constant-time and
                // the row stays in lock-step with the freshest poll.
                let key = (cluster_id.to_owned(), backend.backend_id.to_owned());
                let bw_in_bps = self.backend_rate_in_bps.get(&key).copied().unwrap_or(0.0);
                let bw_out_bps = self.backend_rate_out_bps.get(&key).copied().unwrap_or(0.0);
                backend_row(cluster_id, backend, bw_in_bps, bw_out_bps)
            })
            .chain(self.pulse.gone_backends().cloned())
            .collect();
        let direction = self.backend_sort.natural_direction();
        rows.sort_by(|a, b| {
            let ascending = match self.backend_sort {
                BackendSortKey::ClusterId => a.cluster_id.cmp(&b.cluster_id),
                BackendSortKey::BackendId => a.backend_id.cmp(&b.backend_id),
                BackendSortKey::Bandwidth => {
                    (a.bw_in_bps + a.bw_out_bps).total_cmp(&(b.bw_in_bps + b.bw_out_bps))
                }
                BackendSortKey::Connections => a.connections.cmp(&b.connections),
                BackendSortKey::LatencyP99 => a.p99_ms.cmp(&b.p99_ms),
                BackendSortKey::Requests => a.requests_total.cmp(&b.requests_total),
            };
            // Rows of equal rank keep one order from frame to frame.
            direction
                .apply(ascending)
                .then_with(|| a.cluster_id.cmp(&b.cluster_id))
                .then_with(|| a.backend_id.cmp(&b.backend_id))
        });
        if self.backend_sort_reverse {
            rows.reverse();
        }
        rows
    }

    fn fold_overview(&mut self, m: &AggregatedMetrics, sampled_at: Instant) {
        // Sōzu emits the canonical per-request counter (`names::backend::REQUESTS`)
        // from `record_backend_metrics!`. The cardinality knob routes the
        // counter to either `cm.cluster[REQUESTS]` (detail = cluster, default)
        // or `cm.backends[i].metrics[REQUESTS]` (detail = backend, the level
        // `sozu top` auto-leases on startup). `cluster_count_total` handles
        // both filings transparently so the OVERVIEW stays correct regardless
        // of the active detail level.
        let mut total_requests: i64 = 0;
        let mut total_requests_observed: i64 = 0;
        // Per-cluster RPS via the same RateCalculator. Stored on
        // `cluster_rps` so the CLUSTERS pane can render rates without
        // re-deriving from the cumulative counter. Keys are namespaced
        // `__cluster.<id>.requests` to keep them separate from the
        // overview-aggregate keys.
        self.cluster_rps.clear();
        self.backend_rate_in_bps.clear();
        self.backend_rate_out_bps.clear();
        let mut live_rate_keys: HashSet<String> = HashSet::new();
        live_rate_keys.insert(OVERVIEW_REQUESTS_KEY.to_owned());
        for (id, cm) in &m.clusters {
            let cluster_requests = cluster_count_total(cm, names::backend::REQUESTS);
            if cluster_requests > 0 {
                total_requests = total_requests.saturating_add(cluster_requests);
                total_requests_observed = total_requests_observed.saturating_add(cluster_requests);
            }
            let key = cluster_rate_key(id);
            let rate = self
                .rates
                .record(&key, cluster_requests, sampled_at)
                .unwrap_or(0.0)
                .max(0.0);
            self.cluster_rps.insert(id.clone(), rate as u64);
            live_rate_keys.insert(key);
            // Per-backend bytes-in / bytes-out rates. `record_backend_metrics!`
            // (`crates/proto/src/metrics/mod.rs`) emits the cumulative byte counters
            // per (cluster, backend) at request end; the RateCalculator
            // turns those cumulative counts into a per-second delta the
            // BACKENDS pane renders as Mbps. First observation returns
            // `None` so the row prints `0.00 / 0.00` until the second
            // snapshot lands — matches the cluster_rps shape.
            for bm in &cm.backends {
                let bid = &bm.backend_id;
                let bytes_in = count_value(bm.metrics.get(names::backend::BYTES_IN)).unwrap_or(0);
                let bytes_out = count_value(bm.metrics.get(names::backend::BYTES_OUT)).unwrap_or(0);
                let in_key = backend_rate_key(id, bid, "bytes_in");
                let out_key = backend_rate_key(id, bid, "bytes_out");
                let rate_in = self
                    .rates
                    .record(&in_key, bytes_in, sampled_at)
                    .unwrap_or(0.0)
                    .max(0.0);
                let rate_out = self
                    .rates
                    .record(&out_key, bytes_out, sampled_at)
                    .unwrap_or(0.0)
                    .max(0.0);
                let map_key = (id.clone(), bid.clone());
                self.backend_rate_in_bps.insert(map_key.clone(), rate_in);
                self.backend_rate_out_bps.insert(map_key, rate_out);
                live_rate_keys.insert(in_key);
                live_rate_keys.insert(out_key);
            }
        }
        // Drop history entries for clusters / backends that disappeared
        // this tick; otherwise `RateCalculator.history` would accumulate
        // stale `(prev_value, prev_at)` for every (cluster, backend)
        // tuple ever seen.
        self.rates.retain(|k| live_rate_keys.contains(k));
        // Final fallback when no per-cluster counter is populated yet (no
        // backend round-trip completed since the worker started, OR
        // `metric_detail = process` strips both labels). `http.requests` is
        // incremented at request-receive time without cluster_id, so it
        // surfaces traffic the user is generating even before the first
        // response cycle finishes.
        if total_requests_observed == 0
            && let Some(v) = count_value(m.proxying.get(names::http::REQUESTS))
        {
            total_requests = total_requests.saturating_add(v);
        }

        // Per-second rate from the cumulative counter. The first observation
        // returns `None` and shows as 0 in the ring (nothing useful to plot
        // before we have a baseline).
        let rps = self
            .rates
            .record(OVERVIEW_REQUESTS_KEY, total_requests, sampled_at)
            .unwrap_or(0.0)
            .max(0.0);
        self.overview.rps.push(rps as u64);

        // Sozu's own request-processing time (`service_time`, distinct
        // from `backend_response_time`). p99 milliseconds matches the
        // shape of the LATENCY p99 cell so operators can compare the
        // two at a glance.
        let service_p99 =
            percentile_p99_ms(m.proxying.get(names::event_loop::SERVICE_TIME)).unwrap_or(0);
        self.overview.service_time_p99_ms.push(service_p99);

        // Latency p99 — sum of cluster `backend_response_time` percentiles
        // is not meaningful (you cannot average percentiles), so we take
        // the max p99 across clusters. Operators reading the OVERVIEW want
        // "is anyone slow?" not "average latency". `cluster_p99_max` also
        // walks per-backend filings so the answer holds under any detail
        // level.
        let max_p99_ms = m.clusters.values().map(cluster_p99_max).max().unwrap_or(0);
        self.overview.latency_p99_ms.push(max_p99_ms);

        // The slab of the fullest worker (`GaugeMerge::of` in
        // `crates/command/src/proto/mod.rs`), or its buffers when no worker
        // gives the gauge of the slab.
        let saturation = gauge_value(m.proxying.get(names::slab::USAGE_PERCENT))
            .or_else(|| gauge_value(m.proxying.get(names::buffer::USAGE_PERCENT)))
            .map(|v| v.min(100))
            .unwrap_or(0);
        self.overview.saturation_pct.push(saturation);

        self.overview.active_sessions =
            gauge_value(m.proxying.get(names::http::ACTIVE_REQUESTS)).unwrap_or(0);
        self.overview.client_connections =
            gauge_value(m.proxying.get(names::client::CONNECTIONS)).unwrap_or(0);
    }

    /// Append a transport-published `TopEvent` into the recent-events ring.
    /// Drops the oldest when capacity is reached so the UI shows a sliding
    /// window of the last `EVENT_RING_DEPTH` events.
    pub fn ingest_event(&mut self, event: TopEvent) {
        if self.events.len() == EVENT_RING_DEPTH {
            self.events.pop_front();
        }
        self.events.push_back(event);
        self.is_dirty = true;
    }

    /// Replace the cached listener inventory with a fresh snapshot.
    pub fn ingest_listeners(&mut self, snap: ListenersSnapshot) {
        self.last_listeners = Some(snap);
        self.is_dirty = true;
    }

    /// Replace the cached certificate inventory with a fresh snapshot.
    pub fn ingest_certs(&mut self, snap: CertsSnapshot) {
        self.last_certs = Some(snap);
        self.is_dirty = true;
    }

    /// Open the colon palette and clear any pending error. Called by the
    /// renderer when the operator presses `:`. Marks the App dirty so the
    /// render loop's dirty-gate paints the palette line on the next frame
    /// instead of waiting for the next snapshot tick (~1 s on a quiet
    /// system).
    pub fn open_palette(&mut self) {
        self.palette_open = true;
        self.palette_input = tui_input::Input::default();
        self.palette_error = None;
        self.notice_since = None;
        self.is_dirty = true;
    }

    /// Close the palette without applying the in-progress command.
    /// Called on Escape / Ctrl-C while the palette is open. Marks dirty
    /// so the F-key bar redraws over the dismissed palette immediately.
    pub fn cancel_palette(&mut self) {
        self.palette_open = false;
        self.palette_input = tui_input::Input::default();
        self.is_dirty = true;
    }

    /// Apply the in-progress palette command. Recognised commands:
    ///
    /// - `:overview` / `:o` — jump to OVERVIEW.
    /// - `:cluster` / `:clusters` / `:c` — jump to CLUSTERS.
    /// - `:backend` / `:backends` / `:b` — jump to BACKENDS.
    /// - `:listener` / `:listeners` / `:l` — jump to LISTENERS.
    /// - `:cert` / `:certs` — jump to CERTS.
    /// - `:h2` — jump to H2.
    /// - `:event` / `:events` / `:e` — jump to EVENTS.
    /// - `:help` / `:h` / `:?` — toggle help.
    /// - `:quit` / `:q` — exit cleanly.
    ///
    /// Unknown commands flip `palette_error`; the renderer surfaces
    /// the message on the function-key bar.
    pub fn apply_palette(&mut self) {
        let raw = self.palette_input.value().trim().to_owned();
        let cmd = raw.trim_start_matches(':');
        if let Some(tab) = ActiveTab::from_alias(cmd) {
            self.active_tab = tab;
        } else {
            match cmd {
                "help" | "h" | "?" => self.help_visible = !self.help_visible,
                "quit" | "q" => self.should_quit = true,
                "" => {} // empty command — just close the palette
                other => {
                    self.palette_error = Some(format!("unknown command: :{other}"));
                    self.notice_since = None;
                    self.palette_open = false;
                    // Clear the input on the unknown-command path too so
                    // the next `:` keypress opens a fresh palette rather
                    // than re-populating with the operator's previous
                    // typo. Mirrors the success path (line below).
                    self.palette_input = tui_input::Input::default();
                    // palette_error is rendered on the F-key bar; the
                    // dirty-gate would otherwise hide the message until
                    // the next snapshot or pulse-tick.
                    self.is_dirty = true;
                    return;
                }
            }
        }
        self.palette_open = false;
        self.palette_input = tui_input::Input::default();
        self.palette_error = None;
        // Apply always mutates visible state (active_tab / help_visible /
        // should_quit / palette_error), so the next frame must repaint
        // regardless of which branch ran above.
        self.is_dirty = true;
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

pub(super) fn count_value(metric: Option<&FilteredMetrics>) -> Option<i64> {
    let inner = metric?.inner.as_ref()?;
    match inner {
        filtered_metrics::Inner::Count(v) => Some(*v),
        _ => None,
    }
}

pub(super) fn gauge_value(metric: Option<&FilteredMetrics>) -> Option<u64> {
    let inner = metric?.inner.as_ref()?;
    match inner {
        filtered_metrics::Inner::Gauge(v) => Some(*v),
        _ => None,
    }
}

fn percentile_p99_ms(metric: Option<&FilteredMetrics>) -> Option<u64> {
    let inner = metric?.inner.as_ref()?;
    match inner {
        filtered_metrics::Inner::Percentiles(p) => Some(p.p_99),
        _ => None,
    }
}

fn percentile_p50_ms(metric: Option<&FilteredMetrics>) -> Option<u64> {
    let inner = metric?.inner.as_ref()?;
    match inner {
        filtered_metrics::Inner::Percentiles(p) => Some(p.p_50),
        _ => None,
    }
}

/// Sum a count counter across both filings of the cardinality knob: the
/// cluster-level entry (`metric_detail = cluster`, default) AND the
/// per-backend entries (`metric_detail = backend`, the level the TUI
/// auto-elevates to on startup). The two filings are disjoint under any
/// given detail level — only one is populated at a time — so summing
/// both yields the correct cluster-wide total in either configuration.
fn cluster_count_total(cm: &ClusterMetrics, key: &str) -> i64 {
    let cluster_level = count_value(cm.cluster.get(key)).unwrap_or(0);
    let backend_sum: i64 = cm
        .backends
        .iter()
        .filter_map(|b| count_value(b.metrics.get(key)))
        .sum();
    cluster_level.saturating_add(backend_sum)
}

/// Max of the cluster-level percentile and every per-backend percentile.
/// Under cluster-detail the backends list is empty; under backend-detail
/// only the per-backend entries are populated. Taking the max matches
/// "is anyone slow?" — the operator-facing intent of the OVERVIEW pane.
fn cluster_p99_max(cm: &ClusterMetrics) -> u64 {
    let cluster_level = percentile_p99_ms(cm.cluster.get(names::backend::RESPONSE_TIME));
    let backend_max = cm
        .backends
        .iter()
        .filter_map(|b| percentile_p99_ms(b.metrics.get(names::backend::RESPONSE_TIME)))
        .max();
    cluster_level
        .into_iter()
        .chain(backend_max)
        .max()
        .unwrap_or(0)
}

fn cluster_p50_max(cm: &ClusterMetrics) -> u64 {
    let cluster_level = percentile_p50_ms(cm.cluster.get(names::backend::RESPONSE_TIME));
    let backend_max = cm
        .backends
        .iter()
        .filter_map(|b| percentile_p50_ms(b.metrics.get(names::backend::RESPONSE_TIME)))
        .max();
    cluster_level
        .into_iter()
        .chain(backend_max)
        .max()
        .unwrap_or(0)
}

/// Per-cluster row produced by `App::cluster_rows`. Pure data; the renderer
/// turns this into a `Row` widget.
#[derive(Debug, Clone)]
pub struct ClusterRow {
    pub cluster_id: String,
    /// Per-cluster requests-per-second derived once on `ingest_snapshot`
    /// via the shared `RateCalculator` and cached on `App.cluster_rps`.
    /// `0` until two snapshots have landed for this cluster.
    pub rps: u64,
    pub error_rate_pct: f64,
    pub p50_ms: u64,
    pub p99_ms: u64,
    pub backends_total: u32,
    pub backends_available: u32,
    /// The cluster is no longer in the metrics: the row holds its last
    /// values, and stays for [`PULSE_DURATION`].
    pub gone: bool,
}

fn cluster_row(id: &str, cm: &ClusterMetrics, rps: u64) -> ClusterRow {
    let requests = cluster_count_total(cm, names::backend::REQUESTS);
    let errors_5xx: i64 = ERRORS_5XX.iter().map(|k| cluster_count_total(cm, k)).sum();
    let p99_ms = cluster_p99_max(cm);
    let p50_ms = cluster_p50_max(cm);
    // Backends-up vs backends-total. Three reading paths,
    // tried in order, so the column populates whatever
    // metric_detail level or worker lifecycle stage the
    // operator is in.
    //
    // 1. `cluster.total_backends` / `cluster.available_backends`
    //    cluster-level rollup gauges. These are the
    //    authoritative per-cluster aggregates published by
    //    `BackendMap::record_cluster_availability` whenever a
    //    backend registers, transitions, or first serves a
    //    request.
    // 2. Per-backend `backend.available` gauge summed across
    //    `cm.backends[].metrics`. Populated under backend-
    //    detail filing whenever a backend up/down event
    //    fires. Independent of the cluster-level rollup so a
    //    fresh worker before the first `record_cluster_…`
    //    call still surfaces something.
    // 3. `cm.backends.len()` as a last-resort total. Under
    //    backend-detail every backend that emitted any
    //    metric (bytes, response_time, requests) lands in
    //    this Vec, so the cardinality is a useful lower
    //    bound on "backends the worker has seen this
    //    minute" even before any cluster-level gauge
    //    arrives.
    let rollup_total =
        gauge_value(cm.cluster.get(names::cluster::TOTAL_BACKENDS)).unwrap_or(0) as u32;
    let rollup_available =
        gauge_value(cm.cluster.get(names::cluster::AVAILABLE_BACKENDS)).unwrap_or(0) as u32;
    let backend_available_sum: u32 = cm
        .backends
        .iter()
        .filter_map(|b| gauge_value(b.metrics.get(names::backend::AVAILABLE)))
        .map(|v| v as u32)
        .sum();
    let backends_total = if rollup_total > 0 {
        rollup_total
    } else {
        cm.backends.len() as u32
    };
    // Final fallback: if the rollup gauge hasn't been
    // published yet and no per-backend gauge is
    // present either, assume every backend the worker
    // has observed is up. The first health-check
    // failure / `record_cluster_availability` call
    // refreshes this with the authoritative value.
    let backends_available = if rollup_total == 0 && backend_available_sum == 0 {
        cm.backends.len() as u32
    } else {
        rollup_available.max(backend_available_sum)
    };
    let error_rate_pct = if requests > 0 {
        (errors_5xx as f64 / requests as f64) * 100.0
    } else {
        0.0
    };
    ClusterRow {
        cluster_id: id.to_owned(),
        rps,
        error_rate_pct,
        p50_ms,
        p99_ms,
        backends_total,
        backends_available,
        gone: false,
    }
}

/// Per-backend row produced by `App::backend_rows`. Flattens every
/// `(cluster_id, BackendMetrics)` pair into a single sortable list.
#[derive(Debug, Clone)]
pub struct BackendRow {
    pub cluster_id: String,
    pub backend_id: String,
    /// Per-second bytes received from the backend (`BYTES_IN`). The
    /// renderer scales `× 8` to bits/sec and formats with a Kbps /
    /// Mbps / Gbps suffix. `0.0` on the first observation, and when the
    /// counter went backwards (see [`RateCalculator`]).
    pub bw_in_bps: f64,
    /// Per-second bytes sent to the backend (`BYTES_OUT`).
    pub bw_out_bps: f64,
    pub connections: u64,
    pub p50_ms: u64,
    pub p99_ms: u64,
    pub requests_total: u64,
    /// The backend is no longer in the metrics: the row holds its last
    /// values, and stays for [`PULSE_DURATION`].
    pub gone: bool,
}

fn backend_row(
    cluster_id: &str,
    bm: &BackendMetrics,
    bw_in_bps: f64,
    bw_out_bps: f64,
) -> BackendRow {
    let response_time = bm.metrics.get(names::backend::RESPONSE_TIME);
    BackendRow {
        cluster_id: cluster_id.to_owned(),
        backend_id: bm.backend_id.to_owned(),
        bw_in_bps,
        bw_out_bps,
        connections: gauge_value(bm.metrics.get(names::backend::CONNECTIONS_PER_BACKEND))
            .unwrap_or(0),
        p50_ms: percentile_p50_ms(response_time).unwrap_or(0),
        p99_ms: percentile_p99_ms(response_time).unwrap_or(0),
        requests_total: count_value(bm.metrics.get(names::backend::REQUESTS)).unwrap_or(0) as u64,
        gone: false,
    }
}

/// Sort columns for the BACKENDS pane. Default `Bandwidth` (back_bytes_out
/// — the most operationally-loaded backend at the top).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendSortKey {
    ClusterId,
    BackendId,
    Bandwidth,
    Connections,
    LatencyP99,
    Requests,
}

impl BackendSortKey {
    pub const ALL: &'static [Self] = &[
        Self::Bandwidth,
        Self::LatencyP99,
        Self::Connections,
        Self::Requests,
        Self::ClusterId,
        Self::BackendId,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::ClusterId => "cluster",
            Self::BackendId => "backend",
            Self::Bandwidth => "bw",
            Self::Connections => "conn",
            Self::LatencyP99 => "p99",
            Self::Requests => "req",
        }
    }

    /// The direction that puts first what the operator looks for: the ids in
    /// order, and the largest value of the other columns.
    fn natural_direction(self) -> SortDirection {
        match self {
            Self::ClusterId | Self::BackendId => SortDirection::Ascending,
            Self::Bandwidth | Self::Connections | Self::LatencyP99 | Self::Requests => {
                SortDirection::Descending
            }
        }
    }

    pub fn cycle(self) -> Self {
        let idx = Self::ALL.iter().position(|k| *k == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }
}

#[cfg(test)]
mod tests {
    use sozu_command_lib::proto::command::WorkerMetrics;

    use super::*;

    #[test]
    fn spark_ring_drops_oldest_at_capacity() {
        let mut r = SparkRing::new(3);
        r.push(1);
        r.push(2);
        r.push(3);
        r.push(4);
        assert_eq!(r.samples().copied().collect::<Vec<_>>(), vec![2, 3, 4]);
        assert_eq!(r.last(), Some(4));
        assert_eq!(r.max(), 4);
    }

    /// Ring of `capacity` slots holding `values` (oldest first).
    fn ring_of(capacity: usize, values: impl IntoIterator<Item = u64>) -> SparkRing {
        let mut ring = SparkRing::new(capacity);
        for value in values {
            ring.push(value);
        }
        ring
    }

    #[test]
    fn columns_of_a_full_ring_span_the_whole_width() {
        // 1..=60: every sample distinct and increasing, so the column
        // series tells which sample landed where.
        let ring = ring_of(60, 1..=60);
        for width in [30usize, 59, 60, 61, 115, 200] {
            let cols = ring.columns(width);
            assert_eq!(cols.len(), width, "width {width}");
            assert!(
                cols.iter().all(|v| *v > 0),
                "width {width}: a full ring leaves no blank column, got {cols:?}"
            );
            assert!(
                cols.windows(2).all(|w| w[0] <= w[1]),
                "width {width}: older samples must sit left of newer ones, got {cols:?}"
            );
            assert_eq!(cols.last(), Some(&60), "width {width}: newest is rightmost");
        }
    }

    #[test]
    fn columns_at_capacity_width_are_the_samples() {
        let ring = ring_of(60, 1..=60);
        assert_eq!(
            ring.columns(60),
            ring.samples().copied().collect::<Vec<_>>()
        );
    }

    #[test]
    fn columns_upsample_spreads_each_sample_evenly_without_gaps() {
        let ring = ring_of(60, 1..=60);
        for (width, min_run, max_run) in [(115usize, 1usize, 2usize), (200, 3, 4), (120, 2, 2)] {
            let cols = ring.columns(width);
            assert_eq!(cols[0], 1, "width {width}: oldest is leftmost");
            for sample in 1..=60u64 {
                let run = cols.iter().filter(|v| **v == sample).count();
                assert!(
                    (min_run..=max_run).contains(&run),
                    "width {width}: sample {sample} spans {run} columns, expected {min_run}..={max_run}"
                );
            }
        }
    }

    #[test]
    fn columns_of_a_partial_ring_hug_the_right_edge() {
        let ring = ring_of(60, [10, 20, 30]);
        // Width == capacity: one column per slot, data in the last three.
        let mut expected = vec![0; 57];
        expected.extend([10, 20, 30]);
        assert_eq!(ring.columns(60), expected);
        // Width 120: each slot is two columns, so 3/60 of the width.
        let mut expected = vec![0; 114];
        expected.extend([10, 10, 20, 20, 30, 30]);
        assert_eq!(ring.columns(120), expected);
        // Width 30: two slots per column keep the max of each pair.
        let cols = ring.columns(30);
        assert_eq!(cols.len(), 30);
        assert!(cols[..28].iter().all(|v| *v == 0), "got {cols:?}");
        assert_eq!(&cols[28..], &[10, 30]);
    }

    #[test]
    fn columns_of_a_partial_ring_grow_leftward() {
        let width = 120;
        let mut ring = SparkRing::new(60);
        let mut previous_first = width;
        for tick in 1..=60u64 {
            ring.push(tick);
            let cols = ring.columns(width);
            let first = cols
                .iter()
                .position(|v| *v > 0)
                .expect("one sample at least");
            assert!(first <= previous_first, "tick {tick}: data must not shrink");
            assert_eq!(cols[width - 1], tick, "tick {tick}: newest is rightmost");
            previous_first = first;
        }
        assert_eq!(previous_first, 0, "a full ring reaches the left edge");
    }

    #[test]
    fn columns_of_an_empty_ring_are_blank() {
        let ring = SparkRing::new(60);
        for width in [0usize, 1, 80, 200] {
            assert_eq!(ring.columns(width), vec![0; width], "width {width}");
        }
    }

    #[test]
    fn columns_at_zero_width_are_empty() {
        assert!(ring_of(60, 1..=60).columns(0).is_empty());
        assert!(ring_of(60, [7]).columns(0).is_empty());
    }

    #[test]
    fn columns_of_a_zero_capacity_ring_do_not_panic() {
        assert_eq!(SparkRing::new(0).columns(5), vec![0; 5]);
    }

    #[test]
    fn columns_downsample_never_drops_a_spike() {
        for width in [1usize, 7, 30, 45, 59] {
            for spike_at in 0..60 {
                let ring = ring_of(60, (0..60).map(|i| if i == spike_at { 1_000 } else { 1 }));
                let cols = ring.columns(width);
                assert_eq!(cols.len(), width);
                assert_eq!(
                    cols.iter().filter(|v| **v == 1_000).count(),
                    1,
                    "width {width}, spike at sample {spike_at}: got {cols:?}"
                );
            }
        }
    }

    #[test]
    fn columns_keep_the_newest_sample_rightmost_at_every_width() {
        let ring = ring_of(60, (1..=60).map(|v| v * 10));
        for width in 1..=250usize {
            let cols = ring.columns(width);
            assert_eq!(cols.len(), width);
            assert_eq!(cols.last(), Some(&600), "width {width}");
            assert!(cols.windows(2).all(|w| w[0] <= w[1]), "width {width}");
        }
    }

    #[test]
    fn rate_calculator_first_observation_returns_none() {
        let mut rc = RateCalculator::default();
        let now = Instant::now();
        assert!(rc.record("k", 100, now).is_none());
    }

    #[test]
    fn rate_calculator_handles_monotonic_increase() {
        let mut rc = RateCalculator::default();
        let t0 = Instant::now();
        let _ = rc.record("k", 100, t0);
        let t1 = t0 + std::time::Duration::from_secs(1);
        let r = rc.record("k", 150, t1).unwrap();
        assert!((r - 50.0).abs() < 0.001);
    }

    #[test]
    fn rate_calculator_emits_zero_on_hourly_reset() {
        // `sozu metrics clear` empties the counters, and the counts of a
        // worker that is replaced leave the sum: a counter going backwards
        // must not produce a negative rate.
        let mut rc = RateCalculator::default();
        let t0 = Instant::now();
        let _ = rc.record("k", 500, t0);
        let t1 = t0 + std::time::Duration::from_secs(1);
        let r = rc.record("k", 10, t1).unwrap();
        assert_eq!(r, 0.0);
    }

    /// A snapshot received at `at`. Each cluster has one backend, `b1`, whose
    /// availability is given; `None` is a cluster without a backend.
    fn snapshot(at: Instant, clusters: &[(&str, Option<u64>)]) -> Snapshot {
        let gauge = |value| FilteredMetrics {
            inner: Some(filtered_metrics::Inner::Gauge(value)),
        };
        let mut metrics = AggregatedMetrics::default();
        for (id, available) in clusters {
            let mut cluster = ClusterMetrics::default();
            if let Some(available) = *available {
                cluster.backends.push(BackendMetrics {
                    backend_id: "b1".to_owned(),
                    metrics: [(names::backend::AVAILABLE.to_owned(), gauge(available))].into(),
                });
            }
            metrics.clusters.insert((*id).to_owned(), cluster);
        }
        Snapshot {
            metrics,
            received_at: at,
        }
    }

    const JUST_BEFORE: Duration = Duration::from_millis(3_900);

    #[test]
    fn a_tint_lasts_four_seconds() {
        let mut app = App::new();
        let start = Instant::now();
        app.ingest_snapshot(&snapshot(start, &[("a", None)]));
        assert_eq!(app.pulse.len(), 0, "the first snapshot changes nothing");

        let added = start + Duration::from_secs(1);
        app.ingest_snapshot(&snapshot(added, &[("a", None), ("b", None)]));
        assert_eq!(app.pulse.cluster_pulse("a"), None);
        let _ = app.take_dirty();

        // The render loop calls it at each frame, some 120 times in 4 s.
        for millis in (0..=3_900).step_by(33) {
            app.tick_pulses(added + Duration::from_millis(millis));
        }
        assert_eq!(app.pulse.cluster_pulse("b"), Some(PulseKind::Appeared));
        assert!(!app.take_dirty(), "a tint that stays is not drawn again");

        app.tick_pulses(added + PULSE_DURATION);
        assert_eq!(app.pulse.cluster_pulse("b"), None);
        assert!(app.take_dirty(), "the frame without the tint is to draw");
    }

    #[test]
    fn a_cluster_that_disappeared_keeps_its_row_for_four_seconds() {
        let mut app = App::new();
        let start = Instant::now();
        app.ingest_snapshot(&snapshot(start, &[("a", None), ("b", Some(1))]));
        let removed = start + Duration::from_secs(1);
        app.ingest_snapshot(&snapshot(removed, &[("a", None)]));

        // The snapshots go on, and the row outlives them.
        app.ingest_snapshot(&snapshot(removed + Duration::from_secs(1), &[("a", None)]));
        app.tick_pulses(removed + JUST_BEFORE);
        let rows = app.cluster_rows();
        assert_eq!(rows.len(), 2);
        let gone: Vec<&ClusterRow> = rows.iter().filter(|row| row.gone).collect();
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].cluster_id, "b");
        assert_eq!(gone[0].backends_total, 1, "the row holds the last values");
        assert_eq!(app.pulse.cluster_pulse("b"), Some(PulseKind::Disappeared));
        // Its backend went with it.
        let rows = app.backend_rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].gone);
        assert_eq!(
            app.pulse.backend_pulse("b", "b1"),
            Some(PulseKind::WentDown)
        );

        app.tick_pulses(removed + PULSE_DURATION);
        assert_eq!(app.cluster_rows().len(), 1);
        assert!(app.backend_rows().is_empty());
        assert_eq!(app.pulse.len(), 0);
    }

    #[test]
    fn a_cluster_that_is_back_has_one_row() {
        let mut app = App::new();
        let start = Instant::now();
        let second = |n| start + Duration::from_secs(n);
        app.ingest_snapshot(&snapshot(second(0), &[("a", Some(1))]));
        app.ingest_snapshot(&snapshot(second(1), &[]));
        app.ingest_snapshot(&snapshot(second(2), &[("a", Some(1))]));
        let rows = app.cluster_rows();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].gone);
        assert_eq!(app.pulse.cluster_pulse("a"), Some(PulseKind::Appeared));
        assert_eq!(app.backend_rows().len(), 1);
        assert_eq!(app.pulse.backend_pulse("a", "b1"), None, "it is up");
    }

    #[test]
    fn a_backend_that_is_back_and_down_has_one_row() {
        let mut app = App::new();
        let start = Instant::now();
        let second = |n| start + Duration::from_secs(n);
        app.ingest_snapshot(&snapshot(second(0), &[("a", Some(1))]));
        app.ingest_snapshot(&snapshot(second(1), &[("a", None)]));
        assert!(app.backend_rows()[0].gone);
        app.ingest_snapshot(&snapshot(second(2), &[("a", Some(0))]));
        let rows = app.backend_rows();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].gone);
        assert_eq!(
            app.pulse.backend_pulse("a", "b1"),
            Some(PulseKind::WentDown),
            "it is still down"
        );
    }

    /// Two clusters and two backends of which every sortable value differs, so
    /// that each column has one ascending order.
    fn sortable_app() -> App {
        let count = |value| FilteredMetrics {
            inner: Some(filtered_metrics::Inner::Count(value)),
        };
        let gauge = |value| FilteredMetrics {
            inner: Some(filtered_metrics::Inner::Gauge(value)),
        };
        let percentiles = |p_99| FilteredMetrics {
            inner: Some(filtered_metrics::Inner::Percentiles(
                sozu_command_lib::proto::command::Percentiles {
                    p_99,
                    ..Default::default()
                },
            )),
        };
        let mut app = App::new();
        let start = Instant::now();
        for tick in 0..2 {
            let mut metrics = AggregatedMetrics::default();
            for (id, rank) in [("a", 1), ("b", 2)] {
                let values = [
                    (names::backend::REQUESTS, count(rank * 10 * tick)),
                    (names::backend::BYTES_IN, count(rank * 1_000 * tick)),
                    (names::backend::RESPONSE_TIME, percentiles(rank as u64)),
                    (names::backend::CONNECTIONS_PER_BACKEND, gauge(rank as u64)),
                ];
                let backend = BackendMetrics {
                    backend_id: format!("{id}1"),
                    metrics: values.map(|(k, v)| (k.to_owned(), v)).into(),
                };
                let cluster = [
                    (names::http_status::S500, count(rank * rank)),
                    (names::cluster::TOTAL_BACKENDS, gauge(2)),
                    (names::cluster::AVAILABLE_BACKENDS, gauge(rank as u64)),
                ];
                metrics.clusters.insert(
                    id.to_owned(),
                    ClusterMetrics {
                        cluster: cluster.map(|(k, v)| (k.to_owned(), v)).into(),
                        backends: vec![backend],
                    },
                );
            }
            app.ingest_snapshot(&Snapshot {
                metrics,
                received_at: start + Duration::from_secs(tick as u64),
            });
        }
        app
    }

    /// The title and the arrow of a table say in which direction it is sorted,
    /// for each column and once reversed.
    #[test]
    fn the_direction_of_a_table_is_the_one_of_its_rows() {
        let mut app = sortable_app();
        // "a" has the smallest value of every column.
        let direction_of = |first: &str| match first {
            "a" => SortDirection::Ascending,
            _ => SortDirection::Descending,
        };
        for reverse in [false, true] {
            for &key in ClusterSortKey::ALL {
                app.cluster_sort = key;
                app.cluster_sort_reverse = reverse;
                let rows = app.cluster_rows();
                assert_eq!(
                    app.cluster_sort_direction(),
                    direction_of(&rows[0].cluster_id),
                    "clusters by {}, reverse: {reverse}",
                    key.label()
                );
            }
            for &key in BackendSortKey::ALL {
                app.backend_sort = key;
                app.backend_sort_reverse = reverse;
                let rows = app.backend_rows();
                assert_eq!(
                    app.backend_sort_direction(),
                    direction_of(&rows[0].cluster_id),
                    "backends by {}, reverse: {reverse}",
                    key.label()
                );
            }
        }
        app.cluster_sort = ClusterSortKey::ClusterId;
        app.cluster_sort_reverse = false;
        assert_eq!(app.cluster_sort_direction().label(), "asc");
        assert_eq!(app.cluster_sort_direction().arrow(), "▲");
    }

    /// The snapshot of workers that give these gauges: `slab.usage_percent`, and
    /// the backends of the cluster `demo` that they find available, out of two.
    fn snapshot_of_workers(workers: &[(u64, u64)]) -> Snapshot {
        let gauge = |name: &str, value| {
            let inner = Some(filtered_metrics::Inner::Gauge(value));
            (name.to_owned(), FilteredMetrics { inner })
        };
        let mut metrics = AggregatedMetrics::default();
        for (id, (slab, available)) in workers.iter().enumerate() {
            let demo = ClusterMetrics {
                cluster: [
                    gauge(names::cluster::AVAILABLE_BACKENDS, *available),
                    gauge(names::cluster::TOTAL_BACKENDS, 2),
                ]
                .into(),
                backends: Vec::new(),
            };
            let worker = WorkerMetrics {
                proxy: [gauge(names::slab::USAGE_PERCENT, *slab)].into(),
                clusters: [("demo".to_owned(), demo)].into(),
            };
            metrics.workers.insert(id.to_string(), worker);
        }
        metrics.merge_metrics();
        Snapshot {
            metrics,
            received_at: Instant::now(),
        }
    }

    #[test]
    fn four_workers_at_a_fifth_of_their_slab_are_not_saturated() {
        let mut app = App::new();
        app.ingest_snapshot(&snapshot_of_workers(&[(20, 2), (20, 2), (20, 2), (20, 2)]));
        assert_eq!(app.overview.saturation_pct.last(), Some(20));
        assert_eq!(app.thresholds.critical_message(&app.overview), None);

        app.ingest_snapshot(&snapshot_of_workers(&[(20, 2), (85, 2), (20, 2), (20, 2)]));
        assert_eq!(app.overview.saturation_pct.last(), Some(85));
        assert_eq!(
            app.thresholds.critical_message(&app.overview),
            Some("SATURATION")
        );
    }

    #[test]
    fn a_cluster_shows_its_backends_once_with_several_workers() {
        let mut app = App::new();
        app.ingest_snapshot(&snapshot_of_workers(&[(20, 2), (20, 2)]));
        let rows = app.cluster_rows();
        assert_eq!((rows[0].backends_available, rows[0].backends_total), (2, 2));

        app.ingest_snapshot(&snapshot_of_workers(&[(20, 2), (20, 1)]));
        let rows = app.cluster_rows();
        assert_eq!((rows[0].backends_available, rows[0].backends_total), (1, 2));
    }

    #[test]
    fn a_status_stays_for_ten_seconds() {
        let mut app = App::new();
        app.set_status("no lease".to_owned());
        let shown = Instant::now();
        app.tick_notice(shown);
        let _ = app.take_dirty();

        app.tick_notice(shown + Duration::from_millis(9_900));
        assert_eq!(app.notice(), Some("no lease"));
        assert!(!app.take_dirty(), "nothing changed on the screen");
        app.tick_notice(shown + NOTICE_DURATION);
        assert_eq!(app.notice(), None);
        assert!(app.take_dirty(), "the frame without the message is to draw");
    }

    #[test]
    fn a_status_that_repeats_itself_stays() {
        let mut app = App::new();
        let start = Instant::now();
        for second in 0..30 {
            app.set_status("snapshot poll error".to_owned());
            app.tick_notice(start + Duration::from_secs(second));
            assert_eq!(app.notice(), Some("snapshot poll error"));
        }
    }

    /// An error of the palette comes first, goes like any other message, and
    /// the status behind it then has its ten seconds.
    #[test]
    fn a_palette_error_does_not_hide_the_status_for_good() {
        let mut app = App::new();
        let start = Instant::now();
        app.set_status("no lease".to_owned());
        app.tick_notice(start);
        app.open_palette();
        app.palette_input = tui_input::Input::new("nope".to_owned());
        app.apply_palette();
        assert_eq!(app.notice(), Some("unknown command: :nope"));

        let typed = start + Duration::from_secs(5);
        app.tick_notice(typed);
        app.tick_notice(typed + NOTICE_DURATION);
        assert_eq!(app.notice(), Some("no lease"));
        app.tick_notice(typed + NOTICE_DURATION);
        assert_eq!(app.notice(), Some("no lease"), "its time starts now");
        app.dismiss_notice();
        assert_eq!(app.notice(), None);
    }

    #[test]
    fn active_tab_round_trips_digits_and_cycle() {
        assert_eq!(ActiveTab::from_digit(1), Some(ActiveTab::Overview));
        assert_eq!(ActiveTab::from_digit(7), Some(ActiveTab::Events));
        assert_eq!(ActiveTab::from_digit(8), None);
        assert_eq!(ActiveTab::Overview.cycle(true), ActiveTab::Clusters);
        assert_eq!(ActiveTab::Overview.cycle(false), ActiveTab::Events);
    }
}
