//! A local drain to accumulate metrics and return them in a protobuf format
//!
//! The metrics are stored following this hierarchy (pseudo-rust):
//!
//! ```plain
//! LocalDrain {
//!     proxy_metrics: MetricsMap {
//!         map: BTreeMap<metric_name, AggregatedMetric>
//!     },
//!     cluster_metrics: BTreeMap<cluster_id, LocalClusterMetrics {
//!         cluster: MetricsMap {
//!             map: BTreeMap<metric_name, AggregatedMetric>
//!         },
//!         backends: BTreeMap<backend_id, MetricsMap {
//!             map: BTreeMap<metric_name, AggregatedMetric>
//!         }>
//!     }>
//! }
//! ```

#![allow(dead_code)]
use std::{
    collections::{BTreeMap, HashSet},
    str,
    time::Instant,
};

use hdrhistogram::Histogram;
use sozu_command::proto::command::{
    AvailableMetrics, BackendMetrics, Bucket, ClusterMetrics, FilteredHistogram, FilteredMetrics,
    MetricsConfiguration, Percentiles, QueryMetricsOptions, ResponseContent, WorkerMetrics,
    filtered_metrics, response_content::ContentType,
};

use crate::{
    clock,
    metrics::{MetricError, MetricValue, Subscriber},
};

/// metrics as stored in the local drain
#[derive(Debug, Clone)]
pub enum AggregatedMetric {
    Gauge(usize),
    Count(i64),
    /// `Histogram<u64>` so per-bucket counters do not saturate on long-running
    /// workers. Counts are cumulative since worker start; at sustained
    /// ≥1 M samples/s in a single popular bucket, `u32` would saturate in
    /// roughly 72 minutes — unacceptable for a continuous proxy. Memory cost
    /// is bounded (sigfig=3) and roughly 2× the previous shape per histogram.
    Time(Histogram<u64>),
}

impl AggregatedMetric {
    fn new(metric: MetricValue) -> Result<AggregatedMetric, MetricError> {
        match metric {
            MetricValue::Gauge(value) => Ok(AggregatedMetric::Gauge(value)),
            MetricValue::GaugeAdd(value) => {
                // First emission via a relative add: a negative seed clamps
                // to 0 (never wraps through `value as usize`). Post-state is
                // always a `Gauge` with the clamped magnitude.
                let aggregated = if value >= 0 {
                    AggregatedMetric::Gauge(value as usize)
                } else {
                    error!(
                        "local drain metric created with negative GaugeAdd({}), clamping to 0",
                        value
                    );
                    AggregatedMetric::Gauge(0)
                };
                debug_assert!(
                    matches!(&aggregated, AggregatedMetric::Gauge(v) if *v as i64 == value.max(0)),
                    "GaugeAdd seed must clamp negatives to 0 and keep non-negatives verbatim"
                );
                Ok(aggregated)
            }
            MetricValue::Count(value) => Ok(AggregatedMetric::Count(value)),
            MetricValue::Time(value) => {
                let mut histogram = ::hdrhistogram::Histogram::new(3).map_err(|error| {
                    MetricError::HistogramCreation {
                        time_metric: metric.clone(),
                        error: error.to_string(),
                    }
                })?;

                histogram.record(value as u64).map_err(|error| {
                    MetricError::TimeMetricRecordingError {
                        time_metric: metric.clone(),
                        error: error.to_string(),
                    }
                })?;

                // A freshly-seeded histogram holds exactly the one sample we
                // just recorded; min/max collapse to that single value.
                debug_assert_eq!(
                    histogram.len(),
                    1,
                    "fresh time histogram must hold exactly one sample"
                );
                debug_assert!(
                    histogram.min() <= histogram.max(),
                    "histogram min must never exceed max"
                );

                Ok(AggregatedMetric::Time(histogram))
            }
        }
    }

    fn update(&mut self, key: &str, m: MetricValue) {
        match (self, m) {
            (&mut AggregatedMetric::Gauge(ref mut v1), MetricValue::Gauge(v2)) => {
                *v1 = v2;
                debug_assert_eq!(*v1, v2, "gauge set must store exactly the requested value");
            }
            (&mut AggregatedMetric::Gauge(ref mut v1), MetricValue::GaugeAdd(v2)) => {
                // Canonical gauge-underflow guard (CLAUDE.md: "Gauge
                // underflow is a correctness bug, not a rounding issue"). We
                // saturate + log rather than panic because a clear()/remove
                // during live traffic can legitimately drive a paired
                // decrement below a fresh-zero baseline — a recovery path,
                // not a logic bug. The post-condition asserts the clamp is
                // exact (to 0, never wrapped) and that the non-underflow
                // path equals `before + v2`.
                let before = *v1;
                let res = before as i64 + v2;
                *v1 = if res >= 0 {
                    res as usize
                } else {
                    error!(
                        "local drain metric {} underflow: previous value: {}, adding: {}",
                        key, before, v2
                    );
                    0
                };
                debug_assert!(
                    res >= 0 || *v1 == 0,
                    "gauge underflow must clamp to exactly 0 (never wrap to usize::MAX)"
                );
                debug_assert!(
                    res < 0 || *v1 as i64 == before as i64 + v2,
                    "non-underflow gauge add must equal before + v2 exactly"
                );
            }
            (&mut AggregatedMetric::Count(ref mut v1), MetricValue::Count(v2)) => {
                // Counters advance by exactly the delta between resets.
                let before = *v1;
                *v1 += v2;
                debug_assert_eq!(*v1, before + v2, "count update must advance by exactly v2");
            }
            (&mut AggregatedMetric::Time(ref mut v1), MetricValue::Time(v2)) => {
                // A successful record grows the cumulative sample count by
                // exactly one and keeps min ≤ max consistent. On the
                // hdrhistogram error path (value out of range) nothing is
                // recorded — assert only on success.
                let before_len = v1.len();
                match v1.record(v2 as u64) {
                    Ok(()) => {
                        debug_assert_eq!(
                            v1.len(),
                            before_len + 1,
                            "a recorded time sample must grow the histogram by exactly one"
                        );
                        debug_assert!(
                            v1.min() <= v1.max(),
                            "histogram min must never exceed max after record"
                        );
                    }
                    Err(e) => {
                        error!("could not record time metric: {:?}", e.to_string());
                        debug_assert_eq!(
                            v1.len(),
                            before_len,
                            "a rejected time sample must not change the histogram count"
                        );
                    }
                }
            }
            (s, m) => {
                error!(
                    "tried to update metric {} of value {:?} with an incompatible metric: {:?}",
                    key, s, m
                );
            }
        }
    }

    pub fn to_filtered(&self) -> FilteredMetrics {
        match *self {
            AggregatedMetric::Gauge(i) => FilteredMetrics {
                inner: Some(filtered_metrics::Inner::Gauge(i as u64)),
            },
            AggregatedMetric::Count(i) => FilteredMetrics {
                inner: Some(filtered_metrics::Inner::Count(i)),
            },
            AggregatedMetric::Time(ref hist) => FilteredMetrics {
                inner: Some(filtered_metrics::Inner::Percentiles(
                    histogram_to_percentiles(hist),
                )),
            },
        }
    }
}

pub fn histogram_to_percentiles(hist: &Histogram<u64>) -> Percentiles {
    let sum = hist.len() as f64 * hist.mean();
    let percentiles = Percentiles {
        samples: hist.len(),
        p_50: hist.value_at_percentile(50.0),
        p_90: hist.value_at_percentile(90.0),
        p_99: hist.value_at_percentile(99.0),
        p_99_9: hist.value_at_percentile(99.9),
        p_99_99: hist.value_at_percentile(99.99),
        p_99_999: hist.value_at_percentile(99.999),
        p_100: hist.value_at_percentile(100.0),
        sum: sum as u64,
    };
    // Percentiles over a single distribution are monotonic non-decreasing,
    // and the reported sample count must match the histogram length. p_100
    // is the maximum recorded value, so it bounds every lower percentile.
    debug_assert_eq!(
        percentiles.samples,
        hist.len(),
        "reported sample count must equal the histogram length"
    );
    debug_assert!(
        percentiles.p_50 <= percentiles.p_90
            && percentiles.p_90 <= percentiles.p_99
            && percentiles.p_99 <= percentiles.p_99_9
            && percentiles.p_99_9 <= percentiles.p_99_99
            && percentiles.p_99_99 <= percentiles.p_99_999
            && percentiles.p_99_999 <= percentiles.p_100,
        "percentiles must be monotonic non-decreasing (p50 ≤ … ≤ p100)"
    );
    percentiles
}

/// convert a collected histogram to a prometheus-compatible format
pub fn filter_histogram(hist: &Histogram<u64>) -> FilteredMetrics {
    let sum: u64 = hist
        .iter_recorded()
        .map(|item| item.value_iterated_to() * item.count_at_value())
        .sum();

    let mut count = 0;
    let mut prev_le = 0u64;
    let mut prev_count = 0u64;
    let buckets: Vec<Bucket> = hist
        .iter_log(1, 2.0)
        .map(|value| {
            count += value.count_since_last_iteration();
            // Cumulative prometheus buckets: upper bounds (`le`) strictly
            // increase and the running count is monotonic non-decreasing.
            debug_assert!(
                value.value_iterated_to() >= prev_le,
                "prometheus bucket upper bounds must be non-decreasing"
            );
            debug_assert!(
                count >= prev_count,
                "cumulative bucket count must be monotonic non-decreasing"
            );
            prev_le = value.value_iterated_to();
            prev_count = count;
            Bucket {
                le: value.value_iterated_to(),
                count,
            }
        })
        .collect();

    // The final cumulative bucket count is the total recorded sample count,
    // and an empty histogram yields no buckets / zero count.
    debug_assert_eq!(
        count,
        hist.len(),
        "final cumulative bucket count must equal the total sample count"
    );
    debug_assert!(
        !hist.is_empty() || buckets.is_empty(),
        "an empty histogram must yield no buckets"
    );

    FilteredMetrics {
        inner: Some(filtered_metrics::Inner::Histogram(FilteredHistogram {
            sum,
            count,
            buckets,
        })),
    }
}

/// a map of metric_name -> metric value
#[derive(Debug, Clone, Default)]
pub struct MetricsMap {
    map: BTreeMap<String, AggregatedMetric>,
}

impl MetricsMap {
    fn new() -> Self {
        Self {
            map: BTreeMap::new(),
        }
    }

    /// convert a metrics map to a map of filtered metrics,
    /// perform a double conversion for time metrics: to percentiles and to histogram
    fn to_filtered_metrics(&self, filter_by_names: &[String]) -> BTreeMap<String, FilteredMetrics> {
        self.map
            .iter()
            .filter(|(name, _)| {
                if !filter_by_names.is_empty() {
                    filter_by_names.contains(name)
                } else {
                    true
                }
            })
            .flat_map(|(name, metric)| {
                let mut filtered = vec![(name.to_owned(), metric.to_filtered())];

                // convert time metrics to a histogram format, on top of percentiles
                if let AggregatedMetric::Time(hist) = metric {
                    filtered.push((format!("{name}_histogram"), filter_histogram(hist)));
                }
                filtered.into_iter()
            })
            .collect()
    }

    /// update an old value with the new one, or insert the new one
    fn receive_metric(
        &mut self,
        metric_name: &str,
        new_value: MetricValue,
    ) -> Result<(), MetricError> {
        let before_len = self.map.len();
        let existed = self.map.contains_key(metric_name);
        match self.map.get_mut(metric_name) {
            Some(old_value) => old_value.update(metric_name, new_value),
            None => {
                let aggregated_metric = AggregatedMetric::new(new_value)?;
                self.map.insert(metric_name.to_owned(), aggregated_metric);
            }
        }
        // Map-accounting invariant: an update of an existing key keeps the
        // size; a fresh insert grows it by exactly one. The key is always
        // present afterwards (we either updated it or inserted it).
        debug_assert_eq!(
            self.map.len(),
            before_len + (!existed) as usize,
            "receive_metric grows the map by exactly one iff the key was absent"
        );
        debug_assert!(
            self.map.contains_key(metric_name),
            "the metric key must be present after receive_metric"
        );
        Ok(())
    }

    fn metric_names(&self) -> impl Iterator<Item = &str> {
        self.map.keys().map(|name| name.as_str())
    }
}

/// local equivalent to proto::command::ClusterMetrics
#[derive(Debug, Default)]
pub struct LocalClusterMetrics {
    cluster: MetricsMap,
    /// backend_id -> backend metrics. A map rather than a scanned `Vec`:
    /// every backend-labelled emission looks its backend up here, six times
    /// per request, and `get_mut` takes the id as `&str` through
    /// `Borrow<str>`, so the lookup allocates nothing.
    backends: BTreeMap<String, MetricsMap>,
}

impl LocalClusterMetrics {
    fn receive_metric(
        &mut self,
        metric_name: &str,
        metric: MetricValue,
    ) -> Result<(), MetricError> {
        self.cluster.receive_metric(metric_name, metric)
    }

    fn receive_backend_metric(
        &mut self,
        metric_name: &str,
        backend_id: &str,
        new_value: MetricValue,
    ) -> Result<(), MetricError> {
        let before_len = self.backends.len();
        if let Some(backend) = self.backends.get_mut(backend_id) {
            backend.receive_metric(metric_name, new_value)?;
            debug_assert_eq!(
                self.backends.len(),
                before_len,
                "updating an existing backend must not change the backend count"
            );
            return Ok(());
        }

        let mut metrics = MetricsMap::new();
        metrics.receive_metric(metric_name, new_value)?;

        // The only copy of `backend_id`, made on the backend's first sighting.
        let previous = self.backends.insert(backend_id.to_owned(), metrics);
        // A fresh backend grows the map by exactly one: the insert path only
        // runs for an id the lookup above did not find.
        debug_assert!(
            previous.is_none(),
            "fresh backend insert path must only run for an absent backend_id"
        );
        debug_assert_eq!(
            self.backends.len(),
            before_len + 1,
            "a fresh backend must grow the map by exactly one"
        );
        Ok(())
    }

    fn to_filtered_metrics(&self, metric_names: &[String]) -> Result<ClusterMetrics, MetricError> {
        let cluster = self.cluster.to_filtered_metrics(metric_names);

        let backends = self
            .backends
            .iter()
            .map(|(backend_id, metrics)| {
                backend_to_filtered_metrics(backend_id, metrics, metric_names)
            })
            .collect();
        Ok(ClusterMetrics { cluster, backends })
    }

    fn metric_names(&self) -> impl Iterator<Item = &str> {
        let mut dedup_set = HashSet::new();
        self.cluster
            .metric_names()
            .chain(
                self.backends
                    .values()
                    .flat_map(|backend| backend.metric_names()),
            )
            .filter(move |&item| dedup_set.insert(item))
    }

    fn contains_backend(&self, backend_id: &str) -> bool {
        self.backends.contains_key(backend_id)
    }
}

/// local equivalent to proto::command::BackendMetrics
fn backend_to_filtered_metrics(
    backend_id: &str,
    metrics: &MetricsMap,
    metric_names: &[String],
) -> BackendMetrics {
    BackendMetrics {
        backend_id: backend_id.to_owned(),
        metrics: metrics.to_filtered_metrics(metric_names),
    }
}

/// This gathers metrics locally, to be queried by the CLI
#[derive(Debug)]
pub struct LocalDrain {
    /// a prefix to metric keys, usually "sozu-"
    pub prefix: String,
    pub created: Instant,
    /// metrics of the proxy server (metric_name -> metric value)
    pub proxy_metrics: MetricsMap,
    /// cluster_id -> cluster_metrics
    cluster_metrics: BTreeMap<String, LocalClusterMetrics>,
    /// Cluster ids that received a `RemoveCluster` IPC and have not yet
    /// been re-introduced by `AddCluster`. Late session emissions for
    /// these ids are dropped on the floor by [`Self::receive_cluster_metric`]
    /// / [`Self::receive_backend_metric`] so a long-lived H2 / WebSocket /
    /// TCP session against a removed cluster cannot resurrect (and keep
    /// growing) the cluster's metric row via `entry().or_default()`.
    /// Cleared on [`Self::clear`] and on [`Self::add_cluster`].
    removed_clusters: HashSet<String>,
    use_tagged_metrics: bool,
    origin: String,
    disable_cluster_metrics: bool,
}

impl LocalDrain {
    pub fn new(prefix: String) -> Self {
        LocalDrain {
            prefix,
            created: clock::now(),
            proxy_metrics: MetricsMap::new(),
            cluster_metrics: BTreeMap::new(),
            removed_clusters: HashSet::new(),
            use_tagged_metrics: false,
            origin: String::from("x"),
            disable_cluster_metrics: false,
        }
    }

    pub fn configure(&mut self, config: &MetricsConfiguration) {
        match config {
            MetricsConfiguration::Enabled => self.disable_cluster_metrics = false,
            MetricsConfiguration::Disabled => self.disable_cluster_metrics = true,
            MetricsConfiguration::Clear => self.clear(),
        }
    }

    /// Operator-issued reset (`sozu metrics clear`,
    /// [`MetricsConfiguration::Clear`]). Wipes every map: counts, gauges,
    /// and histograms, proxy-wide and per-cluster, AND clears the
    /// removed-cluster tombstone so previously-removed cluster ids can
    /// receive metrics again without going through `AddCluster`. Operators
    /// ask for this explicitly via the CLI; the prior gauge-preserving
    /// shape was a workaround for the now-deleted hourly clear (long-lived
    /// H2 sessions decrementing gauges past a fresh-zero baseline) and is
    /// no longer needed.
    ///
    /// Caveat: issuing `clear()` during live traffic resets in-flight gauge
    /// accuracy. Sessions opened before the clear that decrement gauges on
    /// close (e.g. `connections_per_backend`) land on the saturating-to-zero
    /// path in [`AggregatedMetric::update`] and emit one `error!` log line
    /// per occurrence, naming the offending key. The counter recovers as
    /// new sessions arrive.
    pub fn clear(&mut self) {
        self.proxy_metrics = MetricsMap::new();
        self.cluster_metrics.clear();
        self.removed_clusters.clear();
        // A full reset must leave every map empty — proxy-wide, per-cluster
        // (and therefore per-backend), and the tombstone set.
        debug_assert!(
            self.proxy_metrics.map.is_empty(),
            "clear must empty the proxy-wide metric map"
        );
        debug_assert!(
            self.cluster_metrics.is_empty(),
            "clear must empty every cluster (and backend) row"
        );
        debug_assert!(
            self.removed_clusters.is_empty(),
            "clear must wipe the removed-cluster tombstones"
        );
    }

    /// Drop all metrics for a cluster from the local drain and mark the
    /// cluster id as a tombstone so subsequent emissions are dropped on
    /// the floor rather than resurrecting a row via `entry().or_default()`.
    /// Called from the worker IPC dispatch on
    /// [`RequestType::RemoveCluster`]. Ignores `disable_cluster_metrics`:
    /// this method only deletes, never emits, so it is safe to call
    /// regardless of the runtime metrics configuration.
    ///
    /// Lifetime of the tombstone: cleared on [`Self::add_cluster`] (the
    /// same cluster id comes back) and on [`Self::clear`] (operator-
    /// initiated full reset). Otherwise it lives forever — fine, since the
    /// tombstone is a small `String` per actually-removed cluster, the
    /// cardinality of which is bounded by operator activity.
    ///
    /// Why this matters: `HttpProxy::remove_cluster` and the equivalent on
    /// the HTTPS / TCP proxies remove cluster *config* but do NOT close
    /// in-flight sessions. Long-lived H2 streams, WebSocket upgrades, and
    /// TCP frontends with persistent backends continue to emit
    /// access-log / response-time / gauge-decrement metrics for the
    /// removed cluster, which without the tombstone would re-create the
    /// cluster row and keep growing it until the last session closes.
    pub fn remove_cluster(&mut self, cluster_id: &str) {
        self.cluster_metrics.remove(cluster_id);
        self.removed_clusters.insert(cluster_id.to_owned());
        // Post-condition: the cluster row is gone AND the tombstone is armed
        // so late session emissions for the id are dropped on the floor.
        debug_assert!(
            !self.cluster_metrics.contains_key(cluster_id),
            "remove_cluster must drop the cluster row"
        );
        debug_assert!(
            self.removed_clusters.contains(cluster_id),
            "remove_cluster must arm the tombstone for the id"
        );
    }

    /// Re-arm a previously-removed cluster id so its metrics flow again.
    /// Called from the worker IPC dispatch on
    /// [`RequestType::AddCluster`]. Idempotent on ids that were never
    /// removed.
    pub fn add_cluster(&mut self, cluster_id: &str) {
        self.removed_clusters.remove(cluster_id);
        // Post-condition: the tombstone for the id is gone so fresh
        // emissions are recorded again. Idempotent on never-removed ids.
        debug_assert!(
            !self.removed_clusters.contains(cluster_id),
            "add_cluster must clear the tombstone for the id"
        );
    }

    /// Drop all metrics for one backend within a cluster. Called from the
    /// IPC dispatch on [`RequestType::RemoveBackend`]. Leaves the cluster
    /// entry in place if cluster-level metrics or other backends remain;
    /// otherwise drops the empty cluster row to avoid phantom keyspace.
    /// Ignores `disable_cluster_metrics`: deletes only, never emits.
    ///
    /// Note: this does NOT tombstone the cluster id — backends come and go
    /// independently of the cluster. Only [`Self::remove_cluster`] sets
    /// the tombstone.
    pub fn remove_backend(&mut self, cluster_id: &str, backend_id: &str) {
        let drop_cluster = if let Some(cluster) = self.cluster_metrics.get_mut(cluster_id) {
            let before = cluster.backends.len();
            cluster.backends.remove(backend_id);
            // The targeted backend is gone, and `remove` drops at most one
            // entry (one row per backend id; the caller drops it only once no
            // backend of that id remains at any address).
            debug_assert!(
                !cluster.contains_backend(backend_id),
                "remove_backend must evict the targeted backend"
            );
            debug_assert!(
                cluster.backends.len() == before || cluster.backends.len() == before - 1,
                "remove_backend drops at most one backend row (rows are keyed by id)"
            );
            cluster.cluster.map.is_empty() && cluster.backends.is_empty()
        } else {
            false
        };
        if drop_cluster {
            self.cluster_metrics.remove(cluster_id);
        }
        // Post-condition: the cluster row survives iff it still holds
        // cluster-level metrics or at least one other backend.
        debug_assert!(
            !drop_cluster || !self.cluster_metrics.contains_key(cluster_id),
            "an emptied cluster row must be dropped to avoid phantom keyspace"
        );
        debug_assert!(
            self.cluster_metrics
                .get(cluster_id)
                .map(|c| !c.contains_backend(backend_id))
                .unwrap_or(true),
            "no surviving cluster row may still contain the removed backend"
        );
    }

    pub fn query(&mut self, options: &QueryMetricsOptions) -> Result<ResponseContent, MetricError> {
        trace!(
            "The local drain received a metrics query with this options: {:?}",
            options
        );

        let QueryMetricsOptions {
            metric_names,
            cluster_ids,
            backend_ids,
            list,
            no_clusters,
            workers: _workers,
        } = options;

        if *list {
            return self.list_all_metric_names();
        }

        if *no_clusters {
            let proxy_metrics = self.dump_proxy_metrics(metric_names);
            return Ok(ContentType::WorkerMetrics(WorkerMetrics {
                proxy: proxy_metrics,
                clusters: BTreeMap::new(),
            })
            .into());
        }

        let worker_metrics = if cluster_ids.is_empty() && backend_ids.is_empty() {
            self.dump_all_metrics(metric_names)?
        } else {
            WorkerMetrics {
                proxy: BTreeMap::new(),
                clusters: self.query_ids(cluster_ids, backend_ids, metric_names),
            }
        };

        Ok(ContentType::WorkerMetrics(worker_metrics).into())
    }

    fn list_all_metric_names(&self) -> Result<ResponseContent, MetricError> {
        let proxy_metrics = self
            .proxy_metrics
            .metric_names()
            .map(ToString::to_string)
            .collect();

        let mut dedup_set = HashSet::new();

        let mut cluster_metrics: Vec<String> = self
            .cluster_metrics
            .values()
            .flat_map(|cluster| cluster.metric_names())
            .filter(move |&item| dedup_set.insert(item))
            .map(ToString::to_string)
            .collect();

        cluster_metrics.sort_unstable();

        Ok(ContentType::AvailableMetrics(AvailableMetrics {
            proxy_metrics,
            cluster_metrics,
        })
        .into())
    }

    pub fn dump_all_metrics(
        &mut self,
        metric_names: &[String],
    ) -> Result<WorkerMetrics, MetricError> {
        Ok(WorkerMetrics {
            proxy: self.dump_proxy_metrics(metric_names),
            clusters: self.dump_cluster_metrics(metric_names)?,
        })
    }

    pub fn dump_proxy_metrics(
        &mut self,
        metric_names: &[String],
    ) -> BTreeMap<String, FilteredMetrics> {
        self.proxy_metrics.to_filtered_metrics(metric_names)
    }

    pub fn dump_cluster_metrics(
        &mut self,
        metric_names: &[String],
    ) -> Result<BTreeMap<String, ClusterMetrics>, MetricError> {
        self.cluster_metrics
            .keys()
            .map(|cluster_id| {
                Ok((
                    cluster_id.to_owned(),
                    self.metrics_of_one_cluster(cluster_id, metric_names)?,
                ))
            })
            .collect()
    }

    fn metrics_of_one_cluster(
        &self,
        cluster_id: &str,
        metric_names: &[String],
    ) -> Result<ClusterMetrics, MetricError> {
        let local_cluster_metrics = self
            .cluster_metrics
            .get(cluster_id)
            .ok_or(MetricError::NoMetrics(cluster_id.to_owned()))?;

        let filtered = local_cluster_metrics.to_filtered_metrics(metric_names)?;

        Ok(filtered)
    }

    fn metrics_of_one_backend(
        &self,
        backend_id: &str,
        metric_names: &[String],
    ) -> Result<BackendMetrics, MetricError> {
        for cluster_metrics in self.cluster_metrics.values() {
            if let Some(backend_metrics) = cluster_metrics.backends.get(backend_id) {
                return Ok(backend_to_filtered_metrics(
                    backend_id,
                    backend_metrics,
                    metric_names,
                ));
            }
        }

        Err(MetricError::NoMetrics(format!(
            "No metric for backend {backend_id}"
        )))
    }

    /// The metrics of the clusters and of the backends that a query names.
    ///
    /// - Clusters alone: each of them, with all its backends.
    /// - Backends alone: these backends, under every cluster that has one of
    ///   them. The id of a backend is its own in its cluster only.
    /// - Both: the named clusters, with the named backends and no other.
    ///
    /// An id this worker has no metric for is left out, and the others are
    /// answered. A row starts with the first metric recorded for it, so a
    /// worker knows nothing of a cluster whose traffic went to another one:
    /// an error here would lose what this worker does know.
    fn query_ids(
        &self,
        cluster_ids: &[String],
        backend_ids: &[String],
        metric_names: &[String],
    ) -> BTreeMap<String, ClusterMetrics> {
        let rows: Vec<(&String, &LocalClusterMetrics)> = if cluster_ids.is_empty() {
            self.cluster_metrics
                .iter()
                .filter(|(_, row)| backend_ids.iter().any(|id| row.contains_backend(id)))
                .collect()
        } else {
            cluster_ids
                .iter()
                .filter_map(|id| self.cluster_metrics.get_key_value(id))
                .collect()
        };

        let clusters: BTreeMap<String, ClusterMetrics> = rows
            .into_iter()
            .map(|(cluster_id, row)| {
                let cluster = if cluster_ids.is_empty() {
                    BTreeMap::new()
                } else {
                    row.cluster.to_filtered_metrics(metric_names)
                };
                let backends = row
                    .backends
                    .iter()
                    .filter(|(id, _)| backend_ids.is_empty() || backend_ids.contains(id))
                    .map(|(id, metrics)| backend_to_filtered_metrics(id, metrics, metric_names))
                    .collect();
                (cluster_id.to_owned(), ClusterMetrics { cluster, backends })
            })
            .collect();

        debug_assert!(
            clusters
                .keys()
                .all(|id| cluster_ids.is_empty() || cluster_ids.contains(id)),
            "a query must answer with no cluster that it does not name"
        );
        debug_assert!(
            clusters
                .values()
                .flat_map(|cluster| &cluster.backends)
                .all(|backend| backend_ids.is_empty() || backend_ids.contains(&backend.backend_id)),
            "a query must answer with no backend that it does not name"
        );
        trace!("query result: {:#?}", clusters);
        clusters
    }

    fn receive_cluster_metric(
        &mut self,
        metric_name: &str,
        cluster_id: &str,
        metric: MetricValue,
    ) -> Result<(), MetricError> {
        if self.disable_cluster_metrics {
            return Ok(());
        }
        // Tombstone guard — see `Self::remove_cluster`. Without this, late
        // session emissions for a removed cluster resurrect the row via
        // `entry().or_default()` below.
        if self.removed_clusters.contains(cluster_id) {
            return Ok(());
        }
        // We only reach the insert with a non-tombstoned id: a row for a
        // removed cluster must never be (re)created here.
        debug_assert!(
            !self.removed_clusters.contains(cluster_id),
            "a tombstoned cluster must not reach the entry().or_default() insert"
        );

        // Look the row up by `&str` first: `BTreeMap::entry` takes an owned
        // key, so reaching it on every emission would allocate a copy of
        // `cluster_id` per metric. The copy is made only on the insert
        // branch, a cluster's first sighting.
        if let Some(local_cluster_metric) = self.cluster_metrics.get_mut(cluster_id) {
            return local_cluster_metric.receive_metric(metric_name, metric);
        }
        self.cluster_metrics
            .entry(cluster_id.to_owned())
            .or_default()
            .receive_metric(metric_name, metric)
    }

    fn receive_backend_metric(
        &mut self,
        metric_name: &str,
        cluster_id: &str,
        backend_id: &str,
        metric: MetricValue,
    ) -> Result<(), MetricError> {
        if self.disable_cluster_metrics {
            return Ok(());
        }
        // Same tombstone guard as `receive_cluster_metric`.
        if self.removed_clusters.contains(cluster_id) {
            return Ok(());
        }
        debug_assert!(
            !self.removed_clusters.contains(cluster_id),
            "a tombstoned cluster must not reach the backend insert"
        );

        // Same `&str` lookup as `receive_cluster_metric`: the owned key is
        // built only when the cluster row does not exist yet.
        if let Some(local_cluster_metric) = self.cluster_metrics.get_mut(cluster_id) {
            return local_cluster_metric.receive_backend_metric(metric_name, backend_id, metric);
        }
        self.cluster_metrics
            .entry(cluster_id.to_owned())
            .or_default()
            .receive_backend_metric(metric_name, backend_id, metric)
    }

    fn receive_proxy_metric(
        &mut self,
        metric_name: &str,
        metric: MetricValue,
    ) -> Result<(), MetricError> {
        let before_len = self.proxy_metrics.map.len();
        let existed = self.proxy_metrics.map.contains_key(metric_name);
        match self.proxy_metrics.map.get_mut(metric_name) {
            Some(stored_metric) => stored_metric.update(metric_name, metric),
            None => {
                let aggregated_metric = AggregatedMetric::new(metric)?;

                self.proxy_metrics
                    .map
                    .insert(String::from(metric_name), aggregated_metric);
            }
        }
        // Proxy-wide map accounting: an update keeps the size, a fresh
        // insert grows it by exactly one, and the key is present afterwards.
        debug_assert_eq!(
            self.proxy_metrics.map.len(),
            before_len + (!existed) as usize,
            "receive_proxy_metric grows the map by exactly one iff the key was absent"
        );
        debug_assert!(
            self.proxy_metrics.map.contains_key(metric_name),
            "the proxy metric key must be present after receive_proxy_metric"
        );
        Ok(())
    }
}

impl Subscriber for LocalDrain {
    fn receive_metric(
        &mut self,
        key: &'static str,
        cluster_id: Option<&str>,
        backend_id: Option<&str>,
        metric: MetricValue,
    ) {
        trace!(
            "receiving metric with key {}, cluster_id: {:?}, backend_id: {:?}, metric data: {:?}",
            key, cluster_id, backend_id, metric
        );

        let receive_result = match (cluster_id, backend_id) {
            (Some(cluster_id), Some(backend_id)) => {
                self.receive_backend_metric(key, cluster_id, backend_id, metric)
            }
            (Some(cluster_id), None) => self.receive_cluster_metric(key, cluster_id, metric),
            (None, _) => self.receive_proxy_metric(key, metric),
        };

        if let Err(e) = receive_result {
            error!("Could not receive metric: {}", e);
        }
    }
}
#[cfg(test)]
mod tests {
    use sozu_command::proto::command::{FilteredMetrics, filtered_metrics::Inner};

    use super::*;
    use crate::metrics::names;

    #[test]
    fn receive_and_yield_backend_metrics() {
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.receive_metric(
            names::backend::CONNECTIONS_PER_BACKEND,
            Some("test-cluster"),
            Some("test-backend-1"),
            MetricValue::Count(1),
        );
        local_drain.receive_metric(
            names::backend::CONNECTIONS_PER_BACKEND,
            Some("test-cluster"),
            Some("test-backend-1"),
            MetricValue::Count(1),
        );

        let mut expected_metrics_1 = BTreeMap::new();
        expected_metrics_1.insert(
            names::backend::CONNECTIONS_PER_BACKEND.to_string(),
            FilteredMetrics {
                inner: Some(Inner::Count(2)),
            },
        );

        let expected_backend_metrics = BackendMetrics {
            backend_id: "test-backend-1".to_string(),
            metrics: expected_metrics_1,
        };

        assert_eq!(
            expected_backend_metrics,
            local_drain
                .metrics_of_one_backend(
                    "test-backend-1",
                    [names::backend::CONNECTIONS_PER_BACKEND.to_string()].as_ref(),
                )
                .expect("could not query metrics for this backend")
        )
    }

    #[test]
    fn receive_and_yield_cluster_metrics() {
        // Mirrors what `Stream::generate_access_log`
        // (`crates/proto/src/protocol/mux/stream.rs`) emits when `metrics.detail` is
        // `cluster`: the dotted metric name `http.errors` aggregated under the
        // cluster (with the backend label dropped centrally). Since sozu#1346
        // that is the only site emitting this key.
        let mut local_drain = LocalDrain::new("prefix".to_string());
        for _ in 0..2 {
            local_drain.receive_metric(
                "http.errors",
                Some("test-cluster"),
                None,
                MetricValue::Count(1),
            );
        }

        let mut map = BTreeMap::new();
        map.insert(
            "http.errors".to_string(),
            FilteredMetrics {
                inner: Some(Inner::Count(2)),
            },
        );
        let expected_cluster_metrics = ClusterMetrics {
            cluster: map,
            backends: vec![],
        };

        let returned_cluster_metrics = local_drain
            .metrics_of_one_cluster("test-cluster", ["http.errors".to_string()].as_ref())
            .expect("could not query metrics for this cluster");

        assert_eq!(expected_cluster_metrics, returned_cluster_metrics);
    }

    #[test]
    fn receive_and_yield_http_error_metrics_per_backend() {
        // Same shape as the cluster-level test above, but with the backend
        // label preserved (the `metrics.detail = "backend"` path).
        let mut local_drain = LocalDrain::new("prefix".to_string());

        for _ in 0..3 {
            local_drain.receive_metric(
                "http.errors",
                Some("test-cluster"),
                Some("test-backend"),
                MetricValue::Count(1),
            );
        }

        let backend_metrics = local_drain
            .metrics_of_one_backend("test-backend", ["http.errors".to_string()].as_ref())
            .expect("could not query metrics for this backend");

        assert_eq!(
            backend_metrics.metrics.get("http.errors"),
            Some(&FilteredMetrics {
                inner: Some(Inner::Count(3)),
            })
        );
    }

    #[test]
    fn gauge_add_negative_constructor_clamps_to_zero() {
        // GaugeAdd(-1) as the first metric for a backend should clamp to 0,
        // not silently wrap to usize::MAX via `value as usize`.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.receive_metric(
            names::backend::CONNECTIONS_PER_BACKEND,
            Some("test-cluster"),
            Some("test-backend-1"),
            MetricValue::GaugeAdd(-1),
        );

        let result = local_drain
            .metrics_of_one_backend(
                "test-backend-1",
                [names::backend::CONNECTIONS_PER_BACKEND.to_string()].as_ref(),
            )
            .expect("could not query metrics for this backend");

        let gauge_value = match result
            .metrics
            .get(names::backend::CONNECTIONS_PER_BACKEND)
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Gauge(v)) => *v,
            other => panic!("expected Gauge, got {other:?}"),
        };

        assert_eq!(
            gauge_value, 0,
            "negative GaugeAdd as first metric must clamp to 0, not wrap"
        );
    }

    #[test]
    fn gauge_add_negative_on_existing_zero_clamps() {
        // GaugeAdd(-1) on an existing Gauge(0) should clamp to 0.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        // First, create the gauge with a positive value then bring it to 0.
        local_drain.receive_metric(
            names::backend::CONNECTIONS_PER_BACKEND,
            Some("test-cluster"),
            Some("test-backend-1"),
            MetricValue::GaugeAdd(1),
        );
        local_drain.receive_metric(
            names::backend::CONNECTIONS_PER_BACKEND,
            Some("test-cluster"),
            Some("test-backend-1"),
            MetricValue::GaugeAdd(-1),
        );

        // Now apply a second -1, which should clamp to 0 (the underflow case).
        local_drain.receive_metric(
            names::backend::CONNECTIONS_PER_BACKEND,
            Some("test-cluster"),
            Some("test-backend-1"),
            MetricValue::GaugeAdd(-1),
        );

        let result = local_drain
            .metrics_of_one_backend(
                "test-backend-1",
                [names::backend::CONNECTIONS_PER_BACKEND.to_string()].as_ref(),
            )
            .expect("could not query metrics for this backend");

        let gauge_value = match result
            .metrics
            .get(names::backend::CONNECTIONS_PER_BACKEND)
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Gauge(v)) => *v,
            other => panic!("expected Gauge, got {other:?}"),
        };

        assert_eq!(gauge_value, 0, "double-decrement on gauge must clamp to 0");
    }

    #[test]
    fn clear_wipes_everything() {
        // Operator-issued clear (`MetricsConfiguration::Clear`) must wipe
        // every map: proxy_metrics, per-cluster gauges, counts, histograms,
        // and per-backend metrics. The wall-clock hourly clear is gone;
        // this is now the only bulk reset and is operator-explicit.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.receive_metric("proxy_count", None, None, MetricValue::Count(7));
        local_drain.receive_metric("proxy_gauge", None, None, MetricValue::Gauge(11));
        local_drain.receive_metric(
            "connections_per_backend",
            Some("test-cluster"),
            Some("test-backend-1"),
            MetricValue::GaugeAdd(3),
        );
        local_drain.receive_metric(
            "backend.connections.error",
            Some("test-cluster"),
            Some("test-backend-1"),
            MetricValue::Count(5),
        );
        local_drain.receive_metric(
            "backend.response.time",
            Some("test-cluster"),
            Some("test-backend-1"),
            MetricValue::Time(42),
        );

        local_drain.clear();

        // Proxy-wide map: empty.
        let proxy = local_drain.dump_proxy_metrics(&Vec::new());
        assert!(proxy.is_empty(), "proxy_metrics must be empty after clear");

        // Per-cluster lookup: NoMetrics for both cluster-id and backend-id.
        let cluster_lookup = local_drain.metrics_of_one_cluster("test-cluster", &[]);
        assert!(
            cluster_lookup.is_err(),
            "cluster row must be gone after clear"
        );
        let backend_lookup = local_drain.metrics_of_one_backend("test-backend-1", &[]);
        assert!(
            backend_lookup.is_err(),
            "backend row must be gone after clear"
        );
    }

    #[test]
    fn clear_then_gauge_increment_starts_from_zero() {
        // After a full clear, a fresh Gauge increment must start from 0,
        // not stack onto the pre-clear value.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.receive_metric(
            names::backend::CONNECTIONS_PER_BACKEND,
            Some("test-cluster"),
            Some("test-backend-1"),
            MetricValue::GaugeAdd(3),
        );

        local_drain.clear();

        local_drain.receive_metric(
            names::backend::CONNECTIONS_PER_BACKEND,
            Some("test-cluster"),
            Some("test-backend-1"),
            MetricValue::GaugeAdd(2),
        );

        let result = local_drain
            .metrics_of_one_backend(
                "test-backend-1",
                [names::backend::CONNECTIONS_PER_BACKEND.to_string()].as_ref(),
            )
            .expect("backend row must exist after fresh emission");

        let gauge_value = match result
            .metrics
            .get(names::backend::CONNECTIONS_PER_BACKEND)
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Gauge(v)) => *v,
            other => panic!("expected Gauge, got {other:?}"),
        };

        assert_eq!(
            gauge_value, 2,
            "post-clear GaugeAdd(2) must start from 0, not stack onto pre-clear 3"
        );
    }

    #[test]
    fn receive_and_yield_http_status_metrics() {
        // Sanity check that per-code counters (`http.status.{200,…}`) and the
        // bucket counter (`http.status.2xx`) are stored independently and
        // retrievable per backend, mirroring what the H1 + H2 emission paths
        // produce after `crate::metrics::http_status_code_metric_name` short-
        // lists a code.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        for _ in 0..2 {
            local_drain.receive_metric(
                names::http::STATUS_2XX,
                Some("test-cluster"),
                Some("test-backend"),
                MetricValue::Count(1),
            );
            local_drain.receive_metric(
                names::http_status::S200,
                Some("test-cluster"),
                Some("test-backend"),
                MetricValue::Count(1),
            );
        }
        local_drain.receive_metric(
            names::http_status::S404,
            Some("test-cluster"),
            Some("test-backend"),
            MetricValue::Count(1),
        );

        let backend_metrics = local_drain
            .metrics_of_one_backend(
                "test-backend",
                [
                    names::http::STATUS_2XX.to_string(),
                    names::http_status::S200.to_string(),
                    names::http_status::S404.to_string(),
                ]
                .as_ref(),
            )
            .expect("could not query metrics for this backend");

        assert_eq!(
            backend_metrics.metrics.get(names::http::STATUS_2XX),
            Some(&FilteredMetrics {
                inner: Some(Inner::Count(2)),
            })
        );
        assert_eq!(
            backend_metrics.metrics.get(names::http_status::S200),
            Some(&FilteredMetrics {
                inner: Some(Inner::Count(2)),
            })
        );
        assert_eq!(
            backend_metrics.metrics.get(names::http_status::S404),
            Some(&FilteredMetrics {
                inner: Some(Inner::Count(1)),
            })
        );
    }

    #[test]
    fn remove_cluster_drops_all_cluster_metrics() {
        // RemoveCluster IPC must wipe every per-cluster + per-backend entry
        // for the cluster, including gauges. Mirrors the worker dispatch arm
        // wired into `Worker::notify_proxys` in `crates/proto/src/server.rs`.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.receive_metric(
            "connections_per_backend",
            Some("cluster-a"),
            Some("backend-a"),
            MetricValue::GaugeAdd(2),
        );
        local_drain.receive_metric(
            "backend.connections.error",
            Some("cluster-a"),
            Some("backend-a"),
            MetricValue::Count(3),
        );
        local_drain.receive_metric(
            "backend.response.time",
            Some("cluster-a"),
            Some("backend-a"),
            MetricValue::Time(11),
        );

        local_drain.remove_cluster("cluster-a");

        assert!(
            local_drain
                .metrics_of_one_cluster("cluster-a", &[])
                .is_err(),
            "cluster row must be gone after remove_cluster"
        );
        assert!(
            local_drain
                .metrics_of_one_backend("backend-a", &[])
                .is_err(),
            "backend row must be gone after remove_cluster"
        );
    }

    #[test]
    fn remove_cluster_does_not_touch_other_clusters() {
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.receive_metric(
            "backend.connections.error",
            Some("cluster-a"),
            Some("backend-a"),
            MetricValue::Count(1),
        );
        local_drain.receive_metric(
            "backend.connections.error",
            Some("cluster-b"),
            Some("backend-b"),
            MetricValue::Count(7),
        );

        local_drain.remove_cluster("cluster-a");

        assert!(
            local_drain
                .metrics_of_one_cluster("cluster-a", &[])
                .is_err(),
            "cluster-a must be gone"
        );
        let surviving = local_drain
            .metrics_of_one_backend(
                "backend-b",
                ["backend.connections.error".to_string()].as_ref(),
            )
            .expect("backend-b must still be reachable");
        match surviving
            .metrics
            .get("backend.connections.error")
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Count(v)) => assert_eq!(*v, 7, "cluster-b counter intact"),
            other => panic!("expected Count for cluster-b, got {other:?}"),
        }
    }

    #[test]
    fn remove_cluster_tombstones_late_emissions() {
        // After `remove_cluster`, late access-log / session metrics for the
        // same cluster id must be dropped on the floor rather than
        // resurrecting the row via `entry().or_default()`. This is the
        // load-bearing guard against long-lived sessions (H2 / WS / TCP)
        // keeping a removed cluster permanently growing — proxy
        // `remove_cluster` paths drop config but do not close sessions.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.receive_metric(
            "backend.connections.error",
            Some("cluster-a"),
            Some("backend-a"),
            MetricValue::Count(3),
        );
        local_drain.remove_cluster("cluster-a");

        // Late emission after the IPC.
        local_drain.receive_metric(
            "backend.connections.error",
            Some("cluster-a"),
            Some("backend-a"),
            MetricValue::Count(7),
        );

        assert!(
            local_drain
                .metrics_of_one_cluster("cluster-a", &[])
                .is_err(),
            "tombstone must drop late emissions instead of resurrecting"
        );
    }

    #[test]
    fn add_cluster_clears_tombstone() {
        // `AddCluster` for a previously-removed cluster id must re-arm the
        // drain so fresh emissions are recorded again. Without this hook a
        // cluster removed then re-added would stay silent forever.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.remove_cluster("cluster-a");
        local_drain.add_cluster("cluster-a");

        local_drain.receive_metric(
            "backend.connections.error",
            Some("cluster-a"),
            Some("backend-a"),
            MetricValue::Count(11),
        );

        let result = local_drain
            .metrics_of_one_backend(
                "backend-a",
                ["backend.connections.error".to_string()].as_ref(),
            )
            .expect("cluster row must be reachable after add_cluster");
        match result
            .metrics
            .get("backend.connections.error")
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Count(v)) => {
                assert_eq!(*v, 11, "post-add metric must record from zero")
            }
            other => panic!("expected Count, got {other:?}"),
        }
    }

    #[test]
    fn clear_wipes_tombstones() {
        // Operator-issued clear must wipe tombstones too so previously-
        // removed cluster ids can resume emitting without going through
        // `AddCluster`.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.remove_cluster("cluster-a");
        local_drain.clear();

        local_drain.receive_metric(
            "backend.connections.error",
            Some("cluster-a"),
            Some("backend-a"),
            MetricValue::Count(5),
        );

        let result = local_drain
            .metrics_of_one_backend(
                "backend-a",
                ["backend.connections.error".to_string()].as_ref(),
            )
            .expect("tombstone must be cleared after `clear()`");
        match result
            .metrics
            .get("backend.connections.error")
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Count(v)) => assert_eq!(*v, 5),
            other => panic!("expected Count, got {other:?}"),
        }
    }

    #[test]
    fn remove_backend_drops_one_backend_keeps_cluster_row() {
        // Removing one backend must leave the cluster row alive when other
        // backends or cluster-level metrics remain.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        // Cluster-level metric (no backend_id).
        local_drain.receive_metric(
            "cluster.connections.error",
            Some("cluster-a"),
            None,
            MetricValue::Count(2),
        );
        // Two backends under cluster-a.
        local_drain.receive_metric(
            "backend.connections.error",
            Some("cluster-a"),
            Some("backend-1"),
            MetricValue::Count(5),
        );
        local_drain.receive_metric(
            "backend.connections.error",
            Some("cluster-a"),
            Some("backend-2"),
            MetricValue::Count(9),
        );

        local_drain.remove_backend("cluster-a", "backend-1");

        assert!(
            local_drain
                .metrics_of_one_backend("backend-1", &[])
                .is_err(),
            "backend-1 must be gone"
        );
        let backend_2 = local_drain
            .metrics_of_one_backend(
                "backend-2",
                ["backend.connections.error".to_string()].as_ref(),
            )
            .expect("backend-2 must still be reachable");
        match backend_2
            .metrics
            .get("backend.connections.error")
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Count(v)) => assert_eq!(*v, 9, "backend-2 counter intact"),
            other => panic!("expected Count for backend-2, got {other:?}"),
        }
        // Cluster row still reachable through its cluster-level metric.
        let cluster = local_drain
            .metrics_of_one_cluster(
                "cluster-a",
                ["cluster.connections.error".to_string()].as_ref(),
            )
            .expect("cluster-a row must survive when cluster-level metrics remain");
        match cluster
            .cluster
            .get("cluster.connections.error")
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Count(v)) => assert_eq!(*v, 2, "cluster-level counter intact"),
            other => panic!("expected Count for cluster-level, got {other:?}"),
        }
    }

    #[test]
    fn remove_backend_drops_empty_cluster_row() {
        // Removing the only backend with no cluster-level metrics must drop
        // the cluster row to avoid phantom keyspace.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.receive_metric(
            "backend.connections.error",
            Some("cluster-a"),
            Some("backend-1"),
            MetricValue::Count(5),
        );

        local_drain.remove_backend("cluster-a", "backend-1");

        assert!(
            local_drain
                .metrics_of_one_cluster("cluster-a", &[])
                .is_err(),
            "empty cluster row must be dropped"
        );
    }

    #[test]
    fn remove_backend_unknown_cluster_is_noop() {
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.receive_metric(
            "backend.connections.error",
            Some("cluster-a"),
            Some("backend-1"),
            MetricValue::Count(5),
        );

        // Should not panic, should not mutate.
        local_drain.remove_backend("nonexistent", "backend-x");

        let backend = local_drain
            .metrics_of_one_backend(
                "backend-1",
                ["backend.connections.error".to_string()].as_ref(),
            )
            .expect("backend-1 must still be reachable");
        match backend
            .metrics
            .get("backend.connections.error")
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Count(v)) => assert_eq!(*v, 5),
            other => panic!("expected Count, got {other:?}"),
        }
    }

    #[test]
    fn count_is_cumulative_across_many_emissions() {
        // Counters in `cluster_metrics` must be cumulative since worker
        // start (no hourly clear). Verifies the contract that replaces the
        // wall-clock reset.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        for _ in 0..100 {
            local_drain.receive_metric(
                "backend.connections.error",
                Some("cluster-a"),
                Some("backend-1"),
                MetricValue::Count(1),
            );
        }
        let backend = local_drain
            .metrics_of_one_backend(
                "backend-1",
                ["backend.connections.error".to_string()].as_ref(),
            )
            .expect("backend-1 must be reachable");
        match backend
            .metrics
            .get("backend.connections.error")
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Count(v)) => assert_eq!(*v, 100),
            other => panic!("expected Count(100), got {other:?}"),
        }

        for _ in 0..100 {
            local_drain.receive_metric(
                "backend.connections.error",
                Some("cluster-a"),
                Some("backend-1"),
                MetricValue::Count(1),
            );
        }
        let backend = local_drain
            .metrics_of_one_backend(
                "backend-1",
                ["backend.connections.error".to_string()].as_ref(),
            )
            .expect("backend-1 must be reachable");
        match backend
            .metrics
            .get("backend.connections.error")
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Count(v)) => assert_eq!(*v, 200, "counter must remain cumulative"),
            other => panic!("expected Count(200), got {other:?}"),
        }
    }

    #[test]
    fn time_histogram_is_cumulative_across_many_emissions() {
        // HDR histogram samples accumulate since worker start. With
        // Histogram<u64>, per-bucket counters do not saturate at realistic
        // sample volumes.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        for ms in 0..100 {
            local_drain.receive_metric(
                "backend.response.time",
                Some("cluster-a"),
                Some("backend-1"),
                MetricValue::Time(ms),
            );
        }
        let backend = local_drain
            .metrics_of_one_backend("backend-1", ["backend.response.time".to_string()].as_ref())
            .expect("backend-1 must be reachable");
        let pct = match backend
            .metrics
            .get("backend.response.time")
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Percentiles(p)) => *p,
            other => panic!("expected Percentiles, got {other:?}"),
        };
        assert_eq!(pct.samples, 100, "first batch: 100 samples");
        let p99_first = pct.p_99;

        for ms in 0..100 {
            local_drain.receive_metric(
                "backend.response.time",
                Some("cluster-a"),
                Some("backend-1"),
                MetricValue::Time(ms),
            );
        }
        let backend = local_drain
            .metrics_of_one_backend("backend-1", ["backend.response.time".to_string()].as_ref())
            .expect("backend-1 must be reachable");
        let pct = match backend
            .metrics
            .get("backend.response.time")
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Percentiles(p)) => *p,
            other => panic!("expected Percentiles, got {other:?}"),
        };
        assert_eq!(
            pct.samples, 200,
            "second batch: histogram still cumulative, total 200 samples"
        );
        // Same value distribution, so p99 should be stable around the same value.
        assert!(
            pct.p_99 >= p99_first.saturating_sub(1) && pct.p_99 <= p99_first.saturating_add(1),
            "p99 stable across cumulative batches (first={p99_first}, second={})",
            pct.p_99
        );
    }

    #[test]
    fn gauge_add_underflow_no_panic_in_debug() {
        // After `clear()` (or first emission), a negative GaugeAdd must
        // saturate to 0 and emit an `error!` log line — never panic, in
        // either debug or release builds. This guards the symmetry between
        // `MetricValue::update` and `AggregatedMetric::update` after the
        // `debug_assert!` was removed from the former.
        let mut local_drain = LocalDrain::new("prefix".to_string());

        local_drain.receive_metric(
            "connections_per_backend",
            Some("cluster-a"),
            Some("backend-1"),
            MetricValue::Gauge(0),
        );
        local_drain.receive_metric(
            "connections_per_backend",
            Some("cluster-a"),
            Some("backend-1"),
            MetricValue::GaugeAdd(-5),
        );

        let backend = local_drain
            .metrics_of_one_backend(
                "backend-1",
                ["connections_per_backend".to_string()].as_ref(),
            )
            .expect("backend-1 must be reachable");
        match backend
            .metrics
            .get("connections_per_backend")
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Gauge(v)) => assert_eq!(*v, 0, "underflow must saturate to 0"),
            other => panic!("expected Gauge, got {other:?}"),
        }
    }

    /// Replays what `SessionMetrics::register_end_of_session` hands the
    /// drain for one request: cluster-labelled and proxy-wide times, the six
    /// `record_backend_metrics!` emissions and `access_logs.count`.
    fn emit_end_of_session(drain: &mut LocalDrain, cluster_id: &str, backend_id: Option<&str>) {
        let c = Some(cluster_id);
        drain.receive_metric(
            names::event_loop::REQUEST_TIME,
            c,
            None,
            MetricValue::Time(12),
        );
        drain.receive_metric(
            names::event_loop::SERVICE_TIME,
            c,
            None,
            MetricValue::Time(3),
        );
        drain.receive_metric(
            names::event_loop::REQUEST_TIME,
            None,
            None,
            MetricValue::Time(12),
        );
        drain.receive_metric(
            names::event_loop::SERVICE_TIME,
            None,
            None,
            MetricValue::Time(3),
        );
        for (key, value) in [
            (names::backend::BYTES_IN, MetricValue::Count(512)),
            (names::backend::BYTES_OUT, MetricValue::Count(4096)),
            (names::backend::RESPONSE_TIME, MetricValue::Time(9)),
            (names::backend::CONNECTION_TIME, MetricValue::Time(1)),
            (names::backend::HEADER_TIME, MetricValue::Time(7)),
            (names::backend::REQUESTS, MetricValue::Count(1)),
            (names::access_logs::COUNT, MetricValue::Count(1)),
        ] {
            drain.receive_metric(key, c, backend_id, value);
        }
    }

    #[test]
    fn steady_state_emission_does_not_allocate() {
        use crate::test_allocations::allocations;

        // Once a cluster and its backends have been seen, recording a
        // request's metrics must not touch the heap: the owned copies of
        // `cluster_id`, `backend_id` and the metric name are made only on
        // each key's first sighting. Covers both label shapes the
        // cardinality knob can hand the drain (`cluster` strips the backend
        // label before the drain, `backend` keeps it).
        let mut drain = LocalDrain::new("prefix".to_string());
        let backends = ["backend-0", "backend-1", "backend-2"];
        for backend in backends {
            emit_end_of_session(&mut drain, "cluster-a", Some(backend));
        }
        emit_end_of_session(&mut drain, "cluster-a", None);
        emit_end_of_session(&mut drain, "cluster-b", None);

        let before = allocations();
        for _ in 0..100 {
            for backend in backends {
                emit_end_of_session(&mut drain, "cluster-a", Some(backend));
            }
            emit_end_of_session(&mut drain, "cluster-a", None);
            emit_end_of_session(&mut drain, "cluster-b", None);
        }
        let allocations = allocations() - before;

        assert_eq!(
            allocations, 0,
            "steady-state metric emission must not allocate"
        );
    }

    #[test]
    fn backend_metrics_route_to_their_own_backend() {
        // Every backend-labelled emission must aggregate into the row of its
        // own `(cluster_id, backend_id)` pair and no other, whatever the
        // container behind the per-cluster backend lookup. A reference model
        // keyed by the pair replays the same interleaved sequence, including
        // removals and a re-appearance after removal, and the drain must
        // agree with it on every surviving backend and on which backends
        // survive.
        const NAME: &str = "backend.requests";
        let clusters = ["cluster-a", "cluster-b"];
        let backend_ids: Vec<String> = (0..40).map(|i| format!("backend-{i}")).collect();
        let mut drain = LocalDrain::new("prefix".to_string());
        let mut expected: BTreeMap<(String, String), i64> = BTreeMap::new();

        let emit = |drain: &mut LocalDrain,
                    expected: &mut BTreeMap<(String, String), i64>,
                    round: usize| {
            for (c, cluster) in clusters.iter().enumerate() {
                // Walk the backends in a different order per cluster and per
                // round, so first sightings interleave with updates.
                for step in 0..backend_ids.len() {
                    let b = (step * 7 + c * 13 + round * 3) % backend_ids.len();
                    let backend = backend_ids[b].as_str();
                    let value = (1 + b + 100 * c) as i64;
                    drain.receive_metric(
                        NAME,
                        Some(cluster),
                        Some(backend),
                        MetricValue::Count(value),
                    );
                    *expected
                        .entry((cluster.to_string(), backend.to_owned()))
                        .or_default() += value;
                }
            }
        };

        emit(&mut drain, &mut expected, 0);
        for b in [0, 5, 17, 39] {
            drain.remove_backend("cluster-a", &backend_ids[b]);
            expected.remove(&("cluster-a".to_owned(), backend_ids[b].clone()));
        }
        drain.remove_backend("cluster-b", &backend_ids[20]);
        expected.remove(&("cluster-b".to_owned(), backend_ids[20].clone()));
        emit(&mut drain, &mut expected, 1);
        drain.remove_backend("cluster-a", &backend_ids[8]);
        expected.remove(&("cluster-a".to_owned(), backend_ids[8].clone()));
        emit(&mut drain, &mut expected, 2);
        drain.remove_backend("cluster-b", &backend_ids[33]);
        expected.remove(&("cluster-b".to_owned(), backend_ids[33].clone()));

        let mut actual: BTreeMap<(String, String), i64> = BTreeMap::new();
        for cluster in clusters {
            let cluster_metrics = drain
                .metrics_of_one_cluster(cluster, &[NAME.to_string()])
                .expect("both clusters keep backend rows");
            for backend in cluster_metrics.backends {
                let count = match backend.metrics.get(NAME).and_then(|m| m.inner.as_ref()) {
                    Some(Inner::Count(v)) => *v,
                    other => panic!(
                        "expected a Count for {cluster}/{}, got {other:?}",
                        backend.backend_id
                    ),
                };
                let previous = actual.insert((cluster.to_owned(), backend.backend_id), count);
                assert!(
                    previous.is_none(),
                    "a backend id must appear once per cluster"
                );
            }
        }
        assert_eq!(actual, expected);
    }

    /// `--backends` gave every backend of the cluster of the one it names, and only those
    /// of the first cluster that has this id. With `--clusters`, it was ignored. And one
    /// cluster without a metric in this worker made it answer nothing about the others.
    ///
    /// TO SEE THIS RED: in `query_ids`, take the backends of a row without the filter, or
    /// stop at the first row that has a named backend, or answer an error for a cluster
    /// without a row.
    #[test]
    fn a_query_answers_with_what_it_names_and_no_more() {
        const NAME: &str = "bytes_in";
        let mut drain = LocalDrain::new("prefix".to_string());
        // The id `web-0` is taken in both clusters, by two backends.
        for (cluster, backends) in [
            ("alpha", ["web-0", "alpha-1"]),
            ("beta", ["web-0", "beta-1"]),
        ] {
            drain.receive_metric(NAME, Some(cluster), None, MetricValue::Count(1));
            for backend in backends {
                drain.receive_metric(NAME, Some(cluster), Some(backend), MetricValue::Count(1));
            }
        }
        // The answer, one line for each cluster: does it have its own metrics, and which
        // backends come with it.
        let mut ask = |clusters: &[&str], backends: &[&str]| -> Vec<(String, bool, Vec<String>)> {
            let to_strings = |ids: &[&str]| ids.iter().map(ToString::to_string).collect();
            let answer = drain
                .query(&QueryMetricsOptions {
                    cluster_ids: to_strings(clusters),
                    backend_ids: to_strings(backends),
                    ..Default::default()
                })
                .expect("an id without a metric is no error");
            let Some(ContentType::WorkerMetrics(metrics)) = answer.content_type else {
                panic!("a query of metrics is answered with metrics");
            };
            metrics
                .clusters
                .into_iter()
                .map(|(id, row)| {
                    let backends = row.backends.into_iter().map(|backend| backend.backend_id);
                    (id, !row.cluster.is_empty(), backends.collect())
                })
                .collect()
        };
        let row = |cluster: &str, own: bool, backends: &[&str]| {
            let backends = backends.iter().map(ToString::to_string).collect();
            (cluster.to_owned(), own, backends)
        };

        assert_eq!(ask(&[], &["alpha-1"]), [row("alpha", false, &["alpha-1"])]);
        assert_eq!(
            ask(&[], &["web-0"]),
            [
                row("alpha", false, &["web-0"]),
                row("beta", false, &["web-0"])
            ],
            "the id of a backend is its own in its cluster only"
        );
        assert_eq!(
            ask(&["alpha"], &[]),
            [row("alpha", true, &["alpha-1", "web-0"])]
        );
        assert_eq!(
            ask(&["beta"], &["web-0", "alpha-1"]),
            [row("beta", true, &["web-0"])],
            "both filters hold"
        );
        assert_eq!(
            ask(&["gamma", "beta", "beta"], &[]),
            [row("beta", true, &["beta-1", "web-0"])],
            "a cluster without a metric does not take the others with it"
        );
        assert!(ask(&["gamma"], &[]).is_empty());
        assert!(ask(&[], &["gamma-1"]).is_empty());
    }
}
