//! What the workers count of their visitors, and what a client that asks for the metrics is
//! told of it.
//!
//! A worker counts from its start on. The rule counts the same things on the side of the
//! visitors (`traffic.rs`), and a worker is held to that when it answers. A client gets the
//! sum, or what each worker says.

use std::collections::BTreeMap;

use sozu_command_lib::proto::command::{
    AggregatedMetrics, ClusterMetrics, FilteredMetrics, WorkerMetrics, filtered_metrics::Inner,
};

const ACCEPTED: &str = "listener.accepted.total";
const REQUESTS: &str = "http.requests";
const ACTIVE_REQUESTS: &str = "http.active_requests";
const CLIENTS: &str = "client.connections";
const SERVERS: &str = "backend.connections";
/// The sessions of the TCP listeners, and those that go on although the worker was told to
/// leave.
const TUNNELS: &str = "tcp.requests";
const DRAINING: &str = "server.drain.tcp_sessions";
/// The flows of the UDP listener: those that are there, all those that began, and those that
/// ended.
const FLOWS: &str = "udp.active_flows";
const FLOWS_BEGUN: &str = "udp.flows.created";
const FLOWS_ENDED: &str = "udp.flows.evicted";
/// What it brought to the servers, what they answered, and what of both went nowhere.
const LETTERS: &str = "udp.datagrams.in";
const REPLIES: &str = "udp.datagrams.out";
const DROPPED: &str = "udp.datagrams.dropped";
/// The visitors of the other listeners who may still ask for something then.
const IDLE: &str = "server.drain.http1_sessions";
/// The time that each request took.
const REQUEST_TIME: &str = "request_time";
/// It comes with a histogram, which is what the main process can add up.
const HISTOGRAM: &str = "request_time_histogram";
/// The answers without a cluster. They are counted for the proxy.
const REFUSALS: [u16; 4] = [401, 404, 408, 421];

/// A 421 is only counted as an error.
fn refusals(status: u16) -> String {
    match status {
        421 => format!("http.{status}.errors"),
        _ => format!("http.status.{status}"),
    }
}

/// The metrics that a client asks for.
pub fn names() -> Vec<String> {
    let names = [
        ACCEPTED,
        REQUESTS,
        ACTIVE_REQUESTS,
        CLIENTS,
        SERVERS,
        TUNNELS,
        DRAINING,
        FLOWS,
        FLOWS_BEGUN,
        FLOWS_ENDED,
        LETTERS,
        REPLIES,
        DROPPED,
        IDLE,
        REQUEST_TIME,
    ];
    let names = names.into_iter().map(str::to_owned);
    names.chain(REFUSALS.map(refusals)).collect()
}

type Values = BTreeMap<String, u64>;

/// Some metrics: those of the proxy, and those of each cluster. A worker may leave out what is
/// zero, so it is never there. A histogram is worth the number of its samples.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Figures {
    proxy: Values,
    clusters: BTreeMap<String, Values>,
}

impl Figures {
    fn of(
        proxy: &BTreeMap<String, FilteredMetrics>,
        clusters: &BTreeMap<String, ClusterMetrics>,
    ) -> Figures {
        let mut figures = Figures::default();
        for (name, metric) in proxy {
            figures.count(None, name, value_of(metric));
        }
        for (cluster, metrics) in clusters {
            for (name, metric) in &metrics.cluster {
                figures.count(Some(cluster), name, value_of(metric));
            }
        }
        figures
    }

    /// What a worker says.
    pub fn of_worker(metrics: &WorkerMetrics) -> Figures {
        Figures::of(&metrics.proxy, &metrics.clusters)
    }

    /// What a client is told of all of them.
    pub fn of_all(metrics: &AggregatedMetrics) -> Figures {
        Figures::of(&metrics.proxying, &metrics.clusters)
    }

    /// Somebody came.
    pub fn accepts(&mut self) {
        self.count(None, ACCEPTED, 1);
    }

    /// A request was read.
    pub fn reads(&mut self) {
        self.count(None, REQUESTS, 1);
    }

    /// A session of a TCP listener begins.
    pub fn opens_a_tunnel(&mut self) {
        self.count(None, TUNNELS, 1);
    }

    /// A request for `cluster` is over, with this `status` if there was an answer. A session of
    /// a TCP listener counts as one.
    pub fn answers(&mut self, cluster: Option<&str>, status: Option<u16>) {
        self.count(None, HISTOGRAM, 1);
        if cluster.is_some() {
            self.count(cluster, HISTOGRAM, 1);
        } else if let Some(status) = status.filter(|status| REFUSALS.contains(status)) {
            self.count(None, &refusals(status), 1);
        }
    }

    /// These requests have no answer yet.
    pub fn waits(&mut self, requests: usize) {
        self.count(None, ACTIVE_REQUESTS, requests as u64);
    }

    pub fn has_clients(&mut self, clients: usize) {
        self.count(None, CLIENTS, clients as u64);
    }

    /// These sessions of a TCP listener go on although the worker was told to leave, and so
    /// do these `idle` visitors of the others.
    pub fn drains(&mut self, tunnels: usize, idle: usize) {
        self.count(None, DRAINING, tunnels as u64);
        self.count(None, IDLE, idle as u64);
    }

    /// Somebody new writes to the UDP listener.
    pub fn begins_a_flow(&mut self) {
        self.count(None, FLOWS_BEGUN, 1);
    }

    pub fn ends_a_flow(&mut self) {
        self.count(None, FLOWS_ENDED, 1);
    }

    pub fn has_flows(&mut self, flows: usize) {
        self.count(None, FLOWS, flows as u64);
    }

    /// A letter goes to a server.
    pub fn brings_a_letter(&mut self) {
        self.count(None, LETTERS, 1);
    }

    /// The answer comes back, wherever it goes then.
    pub fn brings_an_answer(&mut self) {
        self.count(None, REPLIES, 1);
    }

    /// Nobody has this letter, or this answer.
    pub fn drops_a_letter(&mut self) {
        self.count(None, DROPPED, 1);
    }

    /// The connections to the servers.
    pub fn uses(&mut self, connections: usize) {
        self.count(None, SERVERS, connections as u64);
    }

    pub fn forget(&mut self, cluster: &str) {
        self.clusters.remove(cluster);
    }

    pub fn forget_clusters(&mut self) {
        self.clusters.clear();
    }

    /// Whether a request was read.
    pub fn has_requests(&self) -> bool {
        self.proxy.contains_key(REQUESTS)
    }

    /// Count `value` more under `name`, for `cluster` or for the proxy.
    fn count(&mut self, cluster: Option<&str>, name: &str, value: u64) {
        if value > 0 {
            let values = match cluster {
                Some(cluster) => self.clusters.entry(cluster.to_owned()).or_default(),
                None => &mut self.proxy,
            };
            *values.entry(name.to_owned()).or_default() += value;
        }
    }

    /// Count what `other` counts too.
    pub fn add(&mut self, other: &Figures) {
        for (name, value) in &other.proxy {
            self.count(None, name, *value);
        }
        for (cluster, values) in &other.clusters {
            for (name, value) in values {
                self.count(Some(cluster), name, *value);
            }
        }
    }
}

fn value_of(metric: &FilteredMetrics) -> u64 {
    match metric.inner.as_ref().expect("a value") {
        Inner::Gauge(value) => *value,
        Inner::Count(value) => u64::try_from(*value).expect("a counter"),
        Inner::Histogram(histogram) => histogram.count,
        // The histogram says it as well.
        Inner::Percentiles(_) => 0,
        other => panic!("nobody asked for {other:?}"),
    }
}
