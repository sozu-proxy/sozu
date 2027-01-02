use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    fmt,
    io::{self, ErrorKind, Write},
    str,
    time::{Duration, Instant},
};

use super::{
    MetricValue, StatsdSocket, StoredMetricValue, Subscriber,
    writer::{Collector, MetricsWriter},
};
use crate::clock;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The id of a cluster or of a backend, as a statsd line can hold it.
///
/// An id is any text, and the protocol gives a meaning to some characters: a `:`
/// ends the name, `|`, `@` and `#` part what follows it, `,` and `=` part the tags,
/// and a line break ends the line. Each one is written `_`, and so is a space.
/// Without this, no metric of a backend that has no id of its own could be read:
/// its id is `<cluster>-<number>-<ip>:<port>`.
struct WireId<'a>(&'a str);

impl fmt::Display for WireId<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let is_syntax = |c: char| {
            matches!(c, ':' | '|' | '@' | '#' | ',' | '=') || c.is_whitespace() || c.is_control()
        };
        let mut pieces = self.0.split(is_syntax);
        f.write_str(pieces.next().unwrap_or_default())?;
        for piece in pieces {
            f.write_str("_")?;
            f.write_str(piece)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricLine {
    label: &'static str,
    cluster_id: Option<String>,
    backend_id: Option<String>,
    /// in milliseconds
    duration: usize,
}

/// gathers metrics and send them on a UDP socket
pub struct NetworkDrain {
    queue: VecDeque<MetricLine>,
    /// a prefix appended to metrics keys, usually "sozu-"
    pub prefix: String,
    /// writes metrics onto a UDP socket
    pub remote: MetricsWriter,
    is_writable: bool,
    proxy_metrics: HashMap<String, StoredMetricValue>,
    /// (cluster_id, key) -> metric
    cluster_metrics: HashMap<(String, String), StoredMetricValue>,
    /// (cluster_id, backend_id, key) -> metric
    backend_metrics: HashMap<(String, String, String), StoredMetricValue>,
    /// Cluster ids that received a `RemoveCluster` IPC and have not yet
    /// been re-introduced by `AddCluster`. Mirrors `LocalDrain`'s
    /// tombstone: in-flight sessions for a removed cluster keep emitting
    /// access-log / response-time / gauge metrics, which without this
    /// guard would re-enter `cluster_metrics` / `backend_metrics` /
    /// `queue` (the IPC-time `retain` calls cleared the existing entries
    /// but cannot prevent reinsertion). The wire side stays silent for
    /// the cluster until `AddCluster` re-arms or an operator clear.
    removed_clusters: HashSet<String>,
    pub use_tagged_metrics: bool,
    pub origin: String,
    created: Instant,
    /// The kind of the last error of the socket that is in the log, see [`report_once`].
    reported_error: Option<ErrorKind>,
}

/// Log `error`, unless it is of the kind that was logged last. While a collector cannot be
/// reached, the same one comes back at every turn of the loop.
fn report_once(reported: &mut Option<ErrorKind>, error: &io::Error) {
    if reported.replace(error.kind()) != Some(error.kind()) {
        error!("error flushing metrics socket: {:?}", error);
    }
}

/// How long a counter or a gauge waits before it is written to the collector again.
const MIN_SEND_INTERVAL: Duration = Duration::from_secs(1);

/// Whether a stored metric is due: it changed, and `interval` has passed since it
/// was last written.
fn is_due(metric: &StoredMetricValue, now: Instant, interval: Option<Duration>) -> bool {
    metric.updated
        && interval.is_none_or(|interval| now.duration_since(metric.last_sent) > interval)
}

/// How long the counters and the gauges of a cluster or of a backend stay without a change.
const RETENTION: Duration = Duration::from_secs(600);

/// Whether a stored metric of a cluster or of a backend can be forgotten. A gauge that is
/// not zero cannot: sessions count in it, such as the connections of a backend, and each
/// one takes itself off when it ends, however long it was quiet.
fn is_forgotten(metric: &StoredMetricValue, now: Instant) -> bool {
    !metric.updated
        && now.duration_since(metric.last_sent) >= RETENTION
        && !matches!(metric.data, MetricValue::Gauge(value) if value > 0)
}

impl NetworkDrain {
    pub fn new(prefix: String, socket: Box<dyn StatsdSocket>) -> Self {
        NetworkDrain {
            queue: VecDeque::new(),
            prefix,
            remote: MetricsWriter::new(Collector(socket)),
            is_writable: true,
            proxy_metrics: HashMap::new(),
            cluster_metrics: HashMap::new(),
            backend_metrics: HashMap::new(),
            removed_clusters: HashSet::new(),
            use_tagged_metrics: false,
            origin: String::from("x"),
            created: clock::now(),
            reported_error: None,
        }
    }

    pub fn writable(&mut self) {
        self.is_writable = true;
    }

    /// Drop all wire-side metric storage for a cluster, drain matching
    /// queued lines, and mark the cluster id as tombstoned so subsequent
    /// emissions for that cluster are dropped before they can re-enter
    /// the maps or the queue. Called from
    /// [`super::Aggregator::remove_cluster`] on `RequestType::RemoveCluster`.
    /// Any unsent statsd interval for the cluster is **dropped**, not
    /// emitted: there is no final flush. The wire stays silent for the
    /// cluster until [`Self::add_cluster`] re-arms it (called from the
    /// `AddCluster` IPC) or [`Self::clear`] wipes the tombstone.
    ///
    /// The tombstone is the load-bearing guard against in-flight sessions
    /// keeping a removed cluster on the wire: proxy `remove_cluster`
    /// paths in `crates/proto/src/http.rs` / `https.rs` / `tcp.rs` drop cluster
    /// config but do NOT close in-flight sessions, so access-log
    /// emissions continue to fire. Mirror of `LocalDrain::remove_cluster`.
    pub fn remove_cluster(&mut self, cluster_id: &str) {
        self.cluster_metrics.retain(|(c, _), _| c != cluster_id);
        self.backend_metrics.retain(|(c, _, _), _| c != cluster_id);
        self.queue
            .retain(|m| m.cluster_id.as_deref() != Some(cluster_id));
        self.removed_clusters.insert(cluster_id.to_owned());
        // Post-condition: no stored counter, backend counter, or queued line
        // for the cluster survives, and the tombstone is armed so live
        // sessions cannot re-insert (see `receive_metric`).
        debug_assert!(
            self.cluster_metrics.keys().all(|(c, _)| c != cluster_id),
            "no cluster-level counter for the removed cluster may survive"
        );
        debug_assert!(
            self.backend_metrics.keys().all(|(c, _, _)| c != cluster_id),
            "no backend counter under the removed cluster may survive"
        );
        debug_assert!(
            self.queue
                .iter()
                .all(|m| m.cluster_id.as_deref() != Some(cluster_id)),
            "no queued line for the removed cluster may survive"
        );
        debug_assert!(
            self.removed_clusters.contains(cluster_id),
            "remove_cluster must arm the tombstone for the id"
        );
    }

    /// Re-arm a previously-removed cluster id so its metrics can flow on
    /// the wire again. Called from [`super::Aggregator::add_cluster`] on
    /// `RequestType::AddCluster`. Idempotent on ids that were never
    /// removed.
    pub fn add_cluster(&mut self, cluster_id: &str) {
        self.removed_clusters.remove(cluster_id);
        // Post-condition: the tombstone for the id is gone so metrics flow
        // on the wire again. Idempotent on never-removed ids.
        debug_assert!(
            !self.removed_clusters.contains(cluster_id),
            "add_cluster must clear the tombstone for the id"
        );
    }

    /// Operator-issued reset triggered by `MetricsConfiguration::Clear`.
    /// Wipes every wire-side map AND clears the tombstone set so any
    /// cluster id can resume emitting without going through `AddCluster`.
    /// Mirror of `LocalDrain::clear`.
    pub fn clear(&mut self) {
        self.proxy_metrics.clear();
        self.cluster_metrics.clear();
        self.backend_metrics.clear();
        self.queue.clear();
        self.removed_clusters.clear();
        // A full reset empties every wire-side map, the pending queue, and
        // the tombstone set so any cluster id can resume emitting.
        debug_assert!(
            self.proxy_metrics.is_empty()
                && self.cluster_metrics.is_empty()
                && self.backend_metrics.is_empty(),
            "clear must empty every wire-side metric map"
        );
        debug_assert!(
            self.queue.is_empty(),
            "clear must drop every queued timing line"
        );
        debug_assert!(
            self.removed_clusters.is_empty(),
            "clear must wipe the removed-cluster tombstones"
        );
    }

    /// Drop all wire-side metric storage for one backend: stored counters
    /// in `backend_metrics` and any queued `MetricLine` for that backend.
    /// Called from [`super::Aggregator::remove_backend`] on
    /// `RequestType::RemoveBackend`. Same final-delta-loss caveat as
    /// [`Self::remove_cluster`]. Does NOT tombstone the cluster — only
    /// `remove_cluster` does, since backends come and go independently.
    pub fn remove_backend(&mut self, cluster_id: &str, backend_id: &str) {
        self.backend_metrics
            .retain(|(c, b, _), _| !(c == cluster_id && b == backend_id));
        self.queue.retain(|m| {
            !(m.cluster_id.as_deref() == Some(cluster_id)
                && m.backend_id.as_deref() == Some(backend_id))
        });
        // Post-condition: no stored counter or queued line for exactly this
        // (cluster, backend) pair survives. Other backends and the
        // cluster-level entries are untouched (this does NOT tombstone).
        debug_assert!(
            self.backend_metrics
                .keys()
                .all(|(c, b, _)| !(c == cluster_id && b == backend_id)),
            "no backend counter for the removed (cluster, backend) pair may survive"
        );
        debug_assert!(
            self.queue
                .iter()
                .all(|m| !(m.cluster_id.as_deref() == Some(cluster_id)
                    && m.backend_id.as_deref() == Some(backend_id))),
            "no queued line for the removed (cluster, backend) pair may survive"
        );
    }

    /// Write what changed, each counter and gauge once per second at most.
    pub fn send_metrics(&mut self) {
        self.write_metrics(Some(MIN_SEND_INTERVAL));
    }

    /// Write everything that changed, whenever it was last written: this process
    /// is about to stop, and there is no next second.
    pub fn send_last_metrics(&mut self) {
        self.write_metrics(None);
    }

    /// Send every line written so far, instead of when the lines to come have
    /// filled the buffer.
    pub fn flush(&mut self) {
        // The kernel says here that nobody listened to an earlier datagram, and
        // sends nothing. Once it has said so, the lines can leave.
        let outcome = match self.flush_lines() {
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => self.flush_lines(),
            outcome => outcome,
        };
        if let Err(e) = outcome {
            report_once(&mut self.reported_error, &e);
        }
    }

    #[cfg(target_os = "linux")]
    fn flush_lines(&mut self) -> std::io::Result<()> {
        self.remote.flush_lines()
    }

    #[cfg(not(target_os = "linux"))]
    fn flush_lines(&mut self) -> std::io::Result<()> {
        self.remote.flush()
    }

    /// Whether a counter or a gauge changed since it was last written.
    pub fn has_pending(&self) -> bool {
        self.proxy_metrics
            .values()
            .chain(self.cluster_metrics.values())
            .chain(self.backend_metrics.values())
            .any(|metric| metric.updated)
    }

    /// Write the metrics that changed and were not written during the last
    /// `interval`, and every timing sample.
    fn write_metrics(&mut self, interval: Option<Duration>) {
        let now = clock::now();
        let mut send_count = 0;

        self.cluster_metrics
            .retain(|_, metric| !is_forgotten(metric, now));
        self.backend_metrics
            .retain(|_, metric| !is_forgotten(metric, now));

        if !self.is_writable {
            return;
        }

        if self.is_writable {
            for (ref key, ref mut stored_metric) in self
                .proxy_metrics
                .iter_mut()
                .filter(|(_, value)| is_due(value, now, interval))
            {
                //info!("will write {} -> {:#?}", key, stored_metric);
                let res = match stored_metric.data {
                    MetricValue::Gauge(value) => {
                        if self.use_tagged_metrics {
                            self.remote.write_fmt(format_args!(
                                "{}.{},origin={},version={}:{}|g\n",
                                self.prefix, key, self.origin, VERSION, value
                            ))
                        } else {
                            self.remote.write_fmt(format_args!(
                                "{}.{}.{}:{}|g\n",
                                self.prefix, self.origin, key, value
                            ))
                        }
                    }
                    MetricValue::Count(value) => {
                        if value == 0 {
                            stored_metric.last_sent = now;
                        }

                        let res = if self.use_tagged_metrics {
                            self.remote.write_fmt(format_args!(
                                "{}.{},origin={},version={}:{}|c\n",
                                self.prefix, key, self.origin, VERSION, value
                            ))
                        } else {
                            self.remote.write_fmt(format_args!(
                                "{}.{}.{}:{}|c\n",
                                self.prefix, self.origin, key, value
                            ))
                        };

                        if res.is_ok() {
                            stored_metric.data = MetricValue::Count(0);
                        }

                        res
                    }
                    _ => Ok(()),
                };

                match res {
                    Ok(()) => {
                        // A counter that was successfully emitted is consumed
                        // to 0 (delta semantics on the statsd wire); a gauge
                        // keeps its absolute value. Either way the stored
                        // value must never be a negative count after emit.
                        debug_assert!(
                            !matches!(stored_metric.data, MetricValue::Count(c) if c < 0),
                            "an emitted counter must reset to a non-negative value"
                        );
                        stored_metric.last_sent = now;
                        stored_metric.updated = false;
                        debug_assert!(
                            !stored_metric.updated,
                            "a successfully-sent metric must clear its updated flag"
                        );

                        send_count += 1;
                        if send_count >= 10 {
                            /*if let Err(e) = self.remote.flush() {
                              error!("error flushing metrics socket: {:?}", e);
                            }*/
                            send_count = 0;
                        }
                        debug_assert!(
                            send_count < 10,
                            "send_count must wrap back below the flush threshold"
                        );
                    }
                    Err(e) => match e.kind() {
                        ErrorKind::WriteZero => {
                            if let Err(e) = self.remote.flush() {
                                error!("error flushing metrics socket: {:?}", e);
                            }
                        }
                        ErrorKind::WouldBlock => {
                            error!("WouldBlock while writing global metrics to socket");
                            self.is_writable = false;
                            break;
                        }
                        _ => {
                            report_once(&mut self.reported_error, &e);
                            break;
                        }
                    },
                }
            }
        }

        /*if let Err(e) = self.remote.flush() {
          error!("error flushing metrics socket: {:?}", e);
        }*/

        if self.is_writable {
            for (key, stored_metric) in self
                .cluster_metrics
                .iter_mut()
                .filter(|(_, value)| is_due(value, now, interval))
            {
                //info!("will write {:?} -> {:#?}", key, stored_metric);
                let res = match stored_metric.data {
                    MetricValue::Gauge(value) => {
                        if self.use_tagged_metrics {
                            self.remote.write_fmt(format_args!(
                                "{}.cluster.{},origin={},version={},cluster_id={}:{}|g\n",
                                self.prefix,
                                key.1,
                                self.origin,
                                VERSION,
                                WireId(&key.0),
                                value
                            ))
                        } else {
                            self.remote.write_fmt(format_args!(
                                "{}.{}.cluster.{}.{}:{}|g\n",
                                self.prefix,
                                self.origin,
                                WireId(&key.0),
                                key.1,
                                value
                            ))
                        }
                    }
                    MetricValue::Count(value) => {
                        if value == 0 {
                            stored_metric.last_sent = now;
                        }

                        let res = if self.use_tagged_metrics {
                            self.remote.write_fmt(format_args!(
                                "{}.cluster.{},origin={},version={},cluster_id={}:{}|c\n",
                                self.prefix,
                                key.1,
                                self.origin,
                                VERSION,
                                WireId(&key.0),
                                value
                            ))
                        } else {
                            self.remote.write_fmt(format_args!(
                                "{}.{}.cluster.{}.{}:{}|c\n",
                                self.prefix,
                                self.origin,
                                WireId(&key.0),
                                key.1,
                                value
                            ))
                        };

                        if res.is_ok() {
                            stored_metric.data = MetricValue::Count(0);
                        }

                        res
                    }
                    _ => Ok(()),
                };

                match res {
                    Ok(()) => {
                        debug_assert!(
                            !matches!(stored_metric.data, MetricValue::Count(c) if c < 0),
                            "an emitted cluster counter must reset to a non-negative value"
                        );
                        stored_metric.last_sent = now;
                        stored_metric.updated = false;
                        debug_assert!(
                            !stored_metric.updated,
                            "a successfully-sent cluster metric must clear its updated flag"
                        );

                        send_count += 1;
                        if send_count >= 10 {
                            /*if let Err(e) = self.remote.flush() {
                              error!("error flushing metrics socket: {:?}", e);
                            }*/
                            send_count = 0;
                        }
                        debug_assert!(
                            send_count < 10,
                            "send_count must wrap back below the flush threshold"
                        );
                    }
                    Err(e) => match e.kind() {
                        ErrorKind::WriteZero => {
                            if let Err(e) = self.remote.flush() {
                                error!("error flushing metrics socket: {:?}", e);
                            }
                        }
                        ErrorKind::WouldBlock => {
                            error!("WouldBlock while writing cluster metrics to socket");
                            self.is_writable = false;
                            break;
                        }
                        _ => {
                            report_once(&mut self.reported_error, &e);
                            break;
                        }
                    },
                }
            }
        }

        /*if let Err(e) = self.remote.flush() {
          error!("error flushing metrics socket: {:?}", e);
        }*/

        if self.is_writable {
            for (key, stored_metric) in self
                .backend_metrics
                .iter_mut()
                .filter(|(_, value)| is_due(value, now, interval))
            {
                //info!("will write {:?} -> {:#?}", key, stored_metric);
                let res = match stored_metric.data {
                    MetricValue::Gauge(value) => {
                        if self.use_tagged_metrics {
                            self.remote.write_fmt(format_args!(
                                "{}.backend.{},origin={},version={},cluster_id={},backend_id={}:{}|g\n",
                                self.prefix, key.2, self.origin, VERSION, WireId(&key.0), WireId(&key.1), value
                            ))
                        } else {
                            self.remote.write_fmt(format_args!(
                                "{}.{}.cluster.{}.backend.{}.{}:{}|g\n",
                                self.prefix,
                                self.origin,
                                WireId(&key.0),
                                WireId(&key.1),
                                key.2,
                                value
                            ))
                        }
                    }
                    MetricValue::Count(value) => {
                        if value == 0 {
                            stored_metric.last_sent = now;
                        }

                        let res = if self.use_tagged_metrics {
                            self.remote.write_fmt(format_args!(
                                "{}.backend.{},origin={},version={},cluster_id={},backend_id={}:{}|c\n",
                                self.prefix, key.2, self.origin, VERSION, WireId(&key.0), WireId(&key.1), value
                            ))
                        } else {
                            self.remote.write_fmt(format_args!(
                                "{}.{}.cluster.{}.backend.{}.{}:{}|c\n",
                                self.prefix,
                                self.origin,
                                WireId(&key.0),
                                WireId(&key.1),
                                key.2,
                                value
                            ))
                        };

                        if res.is_ok() {
                            stored_metric.data = MetricValue::Count(0);
                        }

                        res
                    }
                    _ => Ok(()),
                };

                match res {
                    Ok(()) => {
                        debug_assert!(
                            !matches!(stored_metric.data, MetricValue::Count(c) if c < 0),
                            "an emitted backend counter must reset to a non-negative value"
                        );
                        stored_metric.last_sent = now;
                        stored_metric.updated = false;
                        debug_assert!(
                            !stored_metric.updated,
                            "a successfully-sent backend metric must clear its updated flag"
                        );

                        send_count += 1;
                        if send_count >= 10 {
                            /*if let Err(e) = self.remote.flush() {
                              error!("error flushing metrics socket: {:?}", e);
                            }*/
                            send_count = 0;
                        }
                        debug_assert!(
                            send_count < 10,
                            "send_count must wrap back below the flush threshold"
                        );
                    }
                    Err(e) => match e.kind() {
                        ErrorKind::WriteZero => {
                            if let Err(e) = self.remote.flush() {
                                error!("error flushing metrics socket: {:?}", e);
                            }
                        }
                        ErrorKind::WouldBlock => {
                            error!("WouldBlock while writing backend metrics to socket");
                            self.is_writable = false;
                            break;
                        }
                        _ => {
                            report_once(&mut self.reported_error, &e);
                            break;
                        }
                    },
                }
            }
        }
        /*if let Err(e) = self.remote.flush() {
          error!("error flushing metrics socket: {:?}", e);
        }*/

        if self.is_writable {
            for metric in self.queue.drain(..) {
                let res = match (metric.cluster_id, metric.backend_id) {
                    (Some(cluster_id), Some(backend_id)) => {
                        if self.use_tagged_metrics {
                            self.remote.write_fmt(format_args!(
                                "{}.backend.{},origin={},version={},cluster_id={},backend_id={}:{}|ms\n",
                                self.prefix, metric.label, self.origin, VERSION, WireId(&cluster_id), WireId(&backend_id), metric.duration
                            ))
                        } else {
                            self.remote.write_fmt(format_args!(
                                "{}.{}.cluster.{}.backend.{}.{}:{}|ms\n",
                                self.prefix,
                                self.origin,
                                WireId(&cluster_id),
                                WireId(&backend_id),
                                metric.label,
                                metric.duration
                            ))
                        }
                    }
                    (Some(cluster_id), None) => {
                        if self.use_tagged_metrics {
                            self.remote.write_fmt(format_args!(
                                "{}.cluster.{},origin={},version={},cluster_id={}:{}|ms\n",
                                self.prefix,
                                metric.label,
                                self.origin,
                                VERSION,
                                WireId(&cluster_id),
                                metric.duration
                            ))
                        } else {
                            self.remote.write_fmt(format_args!(
                                "{}.{}.cluster.{}.{}:{}|ms\n",
                                self.prefix,
                                self.origin,
                                WireId(&cluster_id),
                                metric.label,
                                metric.duration
                            ))
                        }
                    }
                    (None, None) => {
                        if self.use_tagged_metrics {
                            self.remote.write_fmt(format_args!(
                                "{}.{},origin={},version={}:{}|ms\n",
                                self.prefix, metric.label, self.origin, VERSION, metric.duration
                            ))
                        } else {
                            self.remote.write_fmt(format_args!(
                                "{}.{}.{}:{}|ms\n",
                                self.prefix, self.origin, metric.label, metric.duration
                            ))
                        }
                    }
                    _ => Ok(()),
                };

                match res {
                    Ok(()) => {
                        send_count += 1;
                        if send_count >= 10 {
                            /*if let Err(e) = self.remote.flush() {
                              error!("error flushing metrics socket: {:?}", e);
                            }*/
                            send_count = 0;
                        }
                    }
                    Err(e) => match e.kind() {
                        ErrorKind::WriteZero => {
                            if let Err(e) = self.remote.flush() {
                                error!("error flushing metrics socket: {:?}", e);
                            }
                        }
                        ErrorKind::WouldBlock => {
                            error!("WouldBlock while writing timing metrics to socket");
                            self.is_writable = false;
                            break;
                        }
                        _ => {
                            report_once(&mut self.reported_error, &e);
                            break;
                        }
                    },
                }
            }

            /*if let Err(e) = self.remote.flush() {
              error!("error flushing metrics socket: {:?}", e);
            }*/
        }
    }
}

impl Subscriber for NetworkDrain {
    fn receive_metric(
        &mut self,
        key: &'static str,
        cluster_id: Option<&str>,
        backend_id: Option<&str>,
        metric: MetricValue,
    ) {
        // Tombstone guard — see `Self::remove_cluster`. Long-lived sessions
        // for a removed cluster would otherwise re-enter `cluster_metrics`
        // / `backend_metrics` / `queue` after the IPC drained them, keeping
        // the wire noisy for a cluster the operator just removed.
        if let Some(cid) = cluster_id {
            if self.removed_clusters.contains(cid) {
                return;
            }
            // Past this point the cluster is NOT tombstoned, so any insert
            // below is legitimate (a tombstoned cluster can never reach the
            // map mutations).
            debug_assert!(
                !self.removed_clusters.contains(cid),
                "a tombstoned cluster must not reach the wire-side map insert"
            );
        }

        if metric.is_time() {
            if let MetricValue::Time(millis) = metric {
                let before = self.queue.len();
                self.queue.push_back(MetricLine {
                    label: key,
                    cluster_id: cluster_id.map(|s| s.to_string()),
                    backend_id: backend_id.map(|s| s.to_string()),
                    duration: millis,
                });
                debug_assert_eq!(
                    self.queue.len(),
                    before + 1,
                    "a timing metric must enqueue exactly one line"
                );
            }
            return;
        }

        match (cluster_id, backend_id) {
            (None, _) => {}
            (Some(cid), None) => {
                let k = (String::from(cid), String::from(key));
                let existed = self.cluster_metrics.contains_key(&k);
                let before_len = self.cluster_metrics.len();
                if let Entry::Vacant(e) = self.cluster_metrics.entry(k.to_owned()) {
                    e.insert(StoredMetricValue::new(self.created, metric));
                } else if let Some(stored_metric) = self.cluster_metrics.get_mut(&k) {
                    stored_metric.update(key, metric);
                }
                // Fresh key grows the map by one; an existing key is updated
                // in place. The key is present either way.
                debug_assert_eq!(
                    self.cluster_metrics.len(),
                    before_len + (!existed) as usize,
                    "cluster metric insert grows the map by one iff the key was absent"
                );
                debug_assert!(
                    self.cluster_metrics.contains_key(&k),
                    "the cluster metric key must be present after receive_metric"
                );
                return;
            }
            (Some(cid), Some(bid)) => {
                let k = (String::from(cid), String::from(bid), String::from(key));
                let existed = self.backend_metrics.contains_key(&k);
                let before_len = self.backend_metrics.len();
                if let Entry::Vacant(e) = self.backend_metrics.entry(k.to_owned()) {
                    e.insert(StoredMetricValue::new(self.created, metric));
                } else if let Some(stored_metric) = self.backend_metrics.get_mut(&k) {
                    stored_metric.update(key, metric);
                }
                debug_assert_eq!(
                    self.backend_metrics.len(),
                    before_len + (!existed) as usize,
                    "backend metric insert grows the map by one iff the key was absent"
                );
                debug_assert!(
                    self.backend_metrics.contains_key(&k),
                    "the backend metric key must be present after receive_metric"
                );
                return;
            }
        }
        /*
        if let Some(id) = cluster_id {
            match backend_id {
                Some(bid) => {
                    let k = (String::from(id), String::from(bid), String::from(key));
                    if let Entry::Vacant(e) = self.backend_metrics.entry(k.to_owned()) {
                        e.insert(StoredMetricValue::new(self.created, metric));
                    } else if let Some(stored_metric) = self.backend_metrics.get_mut(&k) {
                        stored_metric.update(key, metric);
                    }
                }
                None => {
                    let k = (String::from(id), String::from(key));
                    if let Entry::Vacant(e) = self.cluster_metrics.entry(k.to_owned()) {
                        e.insert(StoredMetricValue::new(self.created, metric));
                    } else if let Some(stored_metric) = self.cluster_metrics.get_mut(&k) {
                        stored_metric.update(key, metric);
                    }
                }
            }
            return;
        }
        */

        if !self.proxy_metrics.contains_key(key) {
            let before_len = self.proxy_metrics.len();
            self.proxy_metrics.insert(
                String::from(key),
                StoredMetricValue::new(self.created, metric),
            );
            debug_assert_eq!(
                self.proxy_metrics.len(),
                before_len + 1,
                "a fresh proxy metric must grow the map by exactly one"
            );
            debug_assert!(
                self.proxy_metrics.contains_key(key),
                "the proxy metric key must be present after a fresh insert"
            );
            return;
        }

        if let Some(stored_metric) = self.proxy_metrics.get_mut(key) {
            stored_metric.update(key, metric);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        io::{self, ErrorKind, IoSlice},
        net::{Ipv4Addr, SocketAddr, SocketAddrV4},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    use mio::net::UdpSocket;

    use super::{MetricLine, NetworkDrain, StoredMetricValue};
    use crate::metrics::{MetricSocket, MetricValue, StatsdSocket};

    fn loopback_socket() -> UdpSocket {
        UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .expect("bind loopback UDP for test")
    }

    fn drain_to(socket: UdpSocket, collector: SocketAddr) -> NetworkDrain {
        let socket = MetricSocket::connect_to(socket, collector);
        NetworkDrain::new("test".to_string(), Box::new(socket))
    }

    fn loopback_drain() -> NetworkDrain {
        let socket = loopback_socket();
        let local = socket.local_addr().expect("local_addr");
        drain_to(socket, local)
    }

    fn seed_cluster(drain: &mut NetworkDrain, cluster: &str, key: &str, count: i64) {
        drain.cluster_metrics.insert(
            (cluster.to_string(), key.to_string()),
            StoredMetricValue::new(drain.created, MetricValue::Count(count)),
        );
    }

    fn seed_backend(drain: &mut NetworkDrain, cluster: &str, backend: &str, key: &str, count: i64) {
        drain.backend_metrics.insert(
            (cluster.to_string(), backend.to_string(), key.to_string()),
            StoredMetricValue::new(drain.created, MetricValue::Count(count)),
        );
    }

    fn queue_line(cluster: Option<&str>, backend: Option<&str>) -> MetricLine {
        MetricLine {
            label: "test_metric",
            cluster_id: cluster.map(str::to_string),
            backend_id: backend.map(str::to_string),
            duration: 0,
        }
    }

    /// What `send_metrics` leaves for the next second stays pending, and the last sending
    /// of a process leaves nothing.
    ///
    /// TO SEE THIS RED: in `send_last_metrics`, write with `Some(MIN_SEND_INTERVAL)`. The
    /// second value of the gauge then never leaves.
    #[test]
    fn the_last_sending_does_not_wait_for_the_next_second() {
        use crate::metrics::Subscriber;

        let collector = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind a collector");
        collector
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("a read timeout");
        let received = || {
            let mut datagram = [0; 1024];
            let length = collector.recv(&mut datagram).expect("a datagram");
            let lines = std::str::from_utf8(&datagram[..length]).expect("text");
            lines.trim().to_owned()
        };
        let address = collector.local_addr().expect("local_addr");
        let mut drain = drain_to(loopback_socket(), address);
        assert!(!drain.has_pending());

        // Written two seconds ago, then changed: due.
        drain.receive_metric("live", None, None, MetricValue::Gauge(1));
        let two_seconds_ago = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .expect("a machine that runs for two seconds");
        let live = drain.proxy_metrics.get_mut("live").expect("the gauge");
        live.last_sent = two_seconds_ago;
        assert!(drain.has_pending());
        drain.send_metrics();
        drain.flush();
        assert_eq!(received(), "test.x.live:1|g");
        assert!(!drain.has_pending());

        // Changed again within the second: pending, until the last sending. The date is
        // ahead, so that a machine that stops this test for a while changes nothing.
        let live = drain.proxy_metrics.get_mut("live").expect("the gauge");
        live.last_sent += Duration::from_secs(60);
        drain.receive_metric("live", None, None, MetricValue::Gauge(0));
        drain.send_metrics();
        assert!(drain.has_pending());
        drain.send_last_metrics();
        drain.flush();
        assert_eq!(received(), "test.x.live:0|g");
        assert!(!drain.has_pending());
    }

    /// Two clients keep their connection to a backend for more than ten minutes, then a third
    /// one comes and all leave. The gauge is right all along, and forgotten once it is zero.
    ///
    /// TO SEE THIS RED: in `is_forgotten`, take a gauge that is not zero like any other.
    #[test]
    fn a_gauge_that_sessions_still_count_in_is_not_forgotten() {
        use crate::metrics::Subscriber;

        let mut drain = loopback_drain();
        let ten_minutes_later = |drain: &mut NetworkDrain| {
            drain.send_last_metrics();
            let backends = drain.backend_metrics.values_mut();
            for metric in backends.chain(drain.cluster_metrics.values_mut()) {
                let earlier = metric.last_sent.checked_sub(super::RETENTION);
                metric.last_sent = earlier.expect("a machine that runs for ten minutes");
            }
            drain.send_metrics();
        };
        let connections = |drain: &mut NetworkDrain, change: i64| {
            let change = MetricValue::GaugeAdd(change);
            drain.receive_metric("connections", Some("a"), Some("b"), change);
        };
        let held = |drain: &NetworkDrain| -> Vec<String> {
            let metrics = drain.backend_metrics.values();
            metrics.map(|metric| format!("{:?}", metric.data)).collect()
        };
        connections(&mut drain, 1);
        connections(&mut drain, 1);
        drain.receive_metric("requests", Some("a"), None, MetricValue::Count(1));

        ten_minutes_later(&mut drain);
        assert_eq!(held(&drain), ["Gauge(2)"]);
        assert!(drain.cluster_metrics.is_empty(), "a counter starts again");
        connections(&mut drain, 1);
        assert_eq!(held(&drain), ["Gauge(3)"]);

        for _ in 0..3 {
            connections(&mut drain, -1);
        }
        ten_minutes_later(&mut drain);
        assert!(drain.backend_metrics.is_empty());
    }

    /// A collector out of reach costs the samples of the timings, and nothing else: each
    /// counter is whole once it can be reached. The log says what is wrong once, and not at
    /// every turn of the loop.
    ///
    /// TO SEE THIS RED: in `NetworkDrain::write_metrics`, reset a counter whose line was
    /// refused, or in `report_once`, log every error.
    #[test]
    fn a_collector_out_of_reach_costs_no_count_and_one_line_of_log() {
        use crate::metrics::Subscriber;

        /// Refuses every packet until it is within reach.
        struct Gate {
            within_reach: Arc<AtomicBool>,
            received: Arc<Mutex<Vec<u8>>>,
        }

        impl StatsdSocket for Gate {
            fn send_packets(&mut self, packets: &[IoSlice<'_>]) -> io::Result<usize> {
                if !self.within_reach.load(Ordering::Relaxed) {
                    return Err(ErrorKind::NetworkUnreachable.into());
                }
                let mut received = self.received.lock().expect("nothing panicked");
                received.extend(packets.iter().flat_map(|packet| packet.iter()));
                Ok(packets.len())
            }
        }

        const TURNS: usize = 20;
        const CLUSTERS: usize = 100;

        let received = Arc::new(Mutex::new(Vec::new()));
        let gate = Gate {
            within_reach: Arc::default(),
            received: Arc::clone(&received),
        };
        let log = crate::capture_test_logs_at_level("error", move || {
            let within_reach = Arc::clone(&gate.within_reach);
            let mut drain = NetworkDrain::new("test".to_string(), Box::new(gate));
            // More lines than the writer holds: some wait in it, the others in the drain.
            for _ in 0..TURNS {
                for cluster in 0..CLUSTERS {
                    let cluster = format!("cluster-{cluster}");
                    drain.receive_metric("requests", Some(&cluster), None, MetricValue::Count(1));
                }
                drain.send_last_metrics();
                drain.flush();
            }
            assert!(drain.has_pending(), "the writer took every line");

            within_reach.store(true, Ordering::Relaxed);
            drain.send_last_metrics();
            drain.flush();
            assert!(!drain.has_pending());
        });

        let received = received.lock().expect("nothing panicked");
        let lines = std::str::from_utf8(&received).expect("text");
        let mut counts = HashMap::new();
        for line in lines.lines().filter(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').expect("a name and a value");
            let value = value.strip_suffix("|c").expect("a counter");
            *counts.entry(name).or_insert(0) += value.parse::<usize>().expect("a number");
        }
        assert_eq!(counts.len(), CLUSTERS);
        for (name, count) in counts {
            assert_eq!(count, TURNS, "{name}");
        }
        assert_eq!(log.matches("metrics socket").count(), 1, "{log}");
    }

    /// The id of a backend that has none of its own holds its address, and the `:` of
    /// the address cut each of its lines: statsd logged `Bad line: 18201.bytes_in` and
    /// counted every metric of the backend in one, named after the IP alone. A line
    /// break in an id made a line of its own.
    ///
    /// TO SEE THIS RED: write `self.0` as it is in `WireId::fmt`, or drop one `WireId`
    /// where a line is written.
    #[test]
    fn an_id_does_not_cut_the_line_that_holds_it() {
        use crate::metrics::Subscriber;

        let collector = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind a collector");
        collector
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("a read timeout");
        let sent = |tagged: bool, cluster: &str, backend: &str| {
            let address = collector.local_addr().expect("local_addr");
            let mut drain = drain_to(loopback_socket(), address);
            drain.use_tagged_metrics = tagged;
            for value in [
                MetricValue::Gauge(1),
                MetricValue::Count(2),
                MetricValue::Time(3),
            ] {
                let name = match value {
                    MetricValue::Gauge(_) => "gauge",
                    MetricValue::Time(_) => "time",
                    _ => "count",
                };
                drain.receive_metric(name, Some(cluster), None, value.clone());
                drain.receive_metric(name, Some(cluster), Some(backend), value);
            }
            drain.send_last_metrics();
            drain.flush();
            let mut lines = Vec::new();
            while lines.len() < 6 {
                let mut datagram = [0; 2048];
                let length = collector.recv(&mut datagram).expect("a datagram");
                let text = std::str::from_utf8(&datagram[..length]).expect("text");
                lines.extend(text.lines().map(str::to_owned));
            }
            lines.sort();
            lines
        };

        assert_eq!(
            sent(false, "api", "api-0-127.0.0.1:18201"),
            [
                "test.x.cluster.api.backend.api-0-127.0.0.1_18201.count:2|c",
                "test.x.cluster.api.backend.api-0-127.0.0.1_18201.gauge:1|g",
                "test.x.cluster.api.backend.api-0-127.0.0.1_18201.time:3|ms",
                "test.x.cluster.api.count:2|c",
                "test.x.cluster.api.gauge:1|g",
                "test.x.cluster.api.time:3|ms",
            ]
        );
        // Every character with a meaning, in an id that somebody chose.
        for (cluster, backend) in [("a:b|c@d#e", "f,g=h i\nj"), ("a\nb", "[::1]:80")] {
            for tagged in [false, true] {
                for line in sent(tagged, cluster, backend) {
                    let (name, value) = line.split_once(':').expect("a name and a value");
                    let is_value = matches!(value, "1|g" | "2|c" | "3|ms");
                    assert!(is_value, "{line:?} is cut before its value");
                    // The name, the origin, the version, the cluster and the backend.
                    let of_backend = name.contains("backend");
                    let tags = if tagged {
                        3 + usize::from(of_backend)
                    } else {
                        0
                    };
                    assert_eq!(name.matches(',').count(), tags, "{line:?}");
                    assert_eq!(name.matches('=').count(), tags, "{line:?}");
                    assert!(!name.contains(['|', '@', '#', ' ']), "{line:?}");
                }
            }
        }
    }

    #[test]
    fn network_drain_remove_cluster_drops_cluster_and_backend_keys() {
        let mut drain = loopback_drain();

        seed_cluster(&mut drain, "cluster-a", "metric_a", 1);
        seed_cluster(&mut drain, "cluster-b", "metric_a", 2);
        seed_backend(&mut drain, "cluster-a", "backend-1", "metric_b", 3);
        seed_backend(&mut drain, "cluster-b", "backend-2", "metric_b", 4);

        drain.remove_cluster("cluster-a");

        assert!(
            !drain
                .cluster_metrics
                .contains_key(&("cluster-a".to_string(), "metric_a".to_string())),
            "cluster-a stored counter must be gone"
        );
        assert!(
            !drain.backend_metrics.contains_key(&(
                "cluster-a".to_string(),
                "backend-1".to_string(),
                "metric_b".to_string()
            )),
            "cluster-a backend stored counter must be gone"
        );
        assert!(
            drain
                .cluster_metrics
                .contains_key(&("cluster-b".to_string(), "metric_a".to_string())),
            "cluster-b counter must survive"
        );
        assert!(
            drain.backend_metrics.contains_key(&(
                "cluster-b".to_string(),
                "backend-2".to_string(),
                "metric_b".to_string()
            )),
            "cluster-b backend counter must survive"
        );
    }

    #[test]
    fn network_drain_remove_cluster_drains_queue_for_that_cluster() {
        let mut drain = loopback_drain();

        drain.queue.push_back(queue_line(Some("cluster-a"), None));
        drain
            .queue
            .push_back(queue_line(Some("cluster-a"), Some("backend-1")));
        drain.queue.push_back(queue_line(Some("cluster-b"), None));
        drain.queue.push_back(queue_line(None, None));

        drain.remove_cluster("cluster-a");

        let remaining: Vec<_> = drain.queue.iter().map(|m| m.cluster_id.clone()).collect();
        assert_eq!(remaining.len(), 2, "two non-cluster-a lines must survive");
        assert!(
            remaining.iter().all(|c| c.as_deref() != Some("cluster-a")),
            "no cluster-a line must remain in queue"
        );
    }

    #[test]
    fn network_drain_remove_backend_drops_only_one_backend() {
        let mut drain = loopback_drain();

        seed_cluster(&mut drain, "cluster-a", "metric_a", 1);
        seed_backend(&mut drain, "cluster-a", "backend-1", "metric_b", 2);
        seed_backend(&mut drain, "cluster-a", "backend-2", "metric_b", 3);

        drain.remove_backend("cluster-a", "backend-1");

        assert!(
            !drain.backend_metrics.contains_key(&(
                "cluster-a".to_string(),
                "backend-1".to_string(),
                "metric_b".to_string()
            )),
            "backend-1 stored counter must be gone"
        );
        assert!(
            drain.backend_metrics.contains_key(&(
                "cluster-a".to_string(),
                "backend-2".to_string(),
                "metric_b".to_string()
            )),
            "backend-2 stored counter must survive"
        );
        assert!(
            drain
                .cluster_metrics
                .contains_key(&("cluster-a".to_string(), "metric_a".to_string())),
            "cluster-level entry must survive a backend removal"
        );
    }

    #[test]
    fn network_drain_remove_backend_drains_only_that_backend_from_queue() {
        let mut drain = loopback_drain();

        drain
            .queue
            .push_back(queue_line(Some("cluster-a"), Some("backend-1")));
        drain
            .queue
            .push_back(queue_line(Some("cluster-a"), Some("backend-2")));
        drain.queue.push_back(queue_line(Some("cluster-a"), None));
        drain
            .queue
            .push_back(queue_line(Some("cluster-b"), Some("backend-1")));

        drain.remove_backend("cluster-a", "backend-1");

        let remaining: Vec<_> = drain
            .queue
            .iter()
            .map(|m| (m.cluster_id.clone(), m.backend_id.clone()))
            .collect();
        assert_eq!(remaining.len(), 3, "only the targeted line must drop");
        assert!(
            remaining.iter().all(|(c, b)| {
                !(c.as_deref() == Some("cluster-a") && b.as_deref() == Some("backend-1"))
            }),
            "no (cluster-a, backend-1) line must remain"
        );
    }

    #[test]
    fn network_drain_tombstone_blocks_resurrection() {
        // After `remove_cluster`, subsequent emissions for the cluster id
        // must be dropped on the wire side too — without the tombstone a
        // long-lived session would re-insert into `cluster_metrics` /
        // `backend_metrics` / queue every time it ran.
        use crate::metrics::Subscriber;
        let mut drain = loopback_drain();

        drain.remove_cluster("cluster-a");

        drain.receive_metric("metric_a", Some("cluster-a"), None, MetricValue::Count(1));
        drain.receive_metric(
            "metric_b",
            Some("cluster-a"),
            Some("backend-1"),
            MetricValue::Count(2),
        );
        drain.receive_metric(
            "metric_c",
            Some("cluster-a"),
            Some("backend-2"),
            MetricValue::Time(5),
        );

        assert!(
            drain.cluster_metrics.keys().all(|(c, _)| c != "cluster-a"),
            "cluster-level metric must be tombstoned"
        );
        assert!(
            drain
                .backend_metrics
                .keys()
                .all(|(c, _, _)| c != "cluster-a"),
            "backend-level metric must be tombstoned"
        );
        assert!(
            drain
                .queue
                .iter()
                .all(|m| m.cluster_id.as_deref() != Some("cluster-a")),
            "queued Time metric must be tombstoned"
        );
    }

    #[test]
    fn network_drain_add_cluster_clears_tombstone() {
        use crate::metrics::Subscriber;
        let mut drain = loopback_drain();

        drain.remove_cluster("cluster-a");
        drain.add_cluster("cluster-a");

        drain.receive_metric("metric_a", Some("cluster-a"), None, MetricValue::Count(4));
        assert!(
            drain
                .cluster_metrics
                .contains_key(&("cluster-a".to_string(), "metric_a".to_string())),
            "cluster row must record after add_cluster re-arms"
        );
    }
}
