//! Transport layer for `sozu top` — synchronous threads over the existing
//! unix command socket. No async runtime in v1 by design.
//!
//! Four `Channel` connections to the master, each owned by its own thread:
//!
//! 1. **Snapshot collector** (`spawn_collector`): polls `RequestType::
//!    QueryMetrics` on the configurable `--refresh-ms` ticker and pushes
//!    each `AggregatedMetrics` (plus a wall-clock sample anchor) into a
//!    `crossbeam_channel::bounded::<Snapshot>(1)`.
//! 2. **Events stream** (`spawn_events`): opens `RequestType::
//!    SubscribeEvents` once and forwards every inbound `Event` into a
//!    `crossbeam_channel::bounded::<TopEvent>(64)`. The unix `Channel<W,R>`
//!    is a single framed socket without message-id correlation, so
//!    multiplexing this stream with the discrete `QueryMetrics` round-trip
//!    on one socket is unsafe — we open a separate connection.
//! 3. **Listeners collector** (`spawn_listeners`): polls
//!    `RequestType::ListListeners` every 5 s into a `bounded(1)` channel.
//! 4. **Certs collector** (`spawn_certs`): polls
//!    `RequestType::QueryCertificatesFromTheState` every 30 s into a
//!    `bounded(1)` channel.
//!
//! All snapshot threads use **publish-or-skip on backpressure**: when the
//! `bounded(1)` channel is already populated (the UI hasn't drained yet),
//! the fresh snapshot is dropped rather than the thread blocking or dying.
//! The next poll produces a fresher snapshot anyway, so dropping an
//! in-flight one is correct: it preserves "newest-wins" without needing
//! the sender to peek into the receiver's slot. The events thread uses the
//! same shape, just with a `bounded(64)` buffer for burst tolerance.
//!
//! The three poll-driven threads exit when `run_top` drops the `Sender<()>`
//! of their shared wake channel: each waits out its polling interval in
//! `recv_timeout` on that channel rather than in `thread::sleep`, so the
//! disconnect ends the wait at once instead of after up to `CERTS_INTERVAL`
//! (sozu#1829). They also exit when their `crossbeam_channel` peer is
//! dropped (the UI thread owns the rx ends, so `try_send` returns
//! `Disconnected`), but only observe that after their next poll. The events
//! thread does NOT see receiver-drop — its read blocks on the unix socket
//! and dropping the crossbeam `Receiver<TopEvent>` cannot propagate across
//! the socket. It exits on an `Arc<AtomicBool>` shutdown flag owned by
//! `run_top` and a bounded `EVENTS_READ_TIMEOUT` per read.
//!
//! Transient errors are surfaced via a shared `StatusSlot` (the same
//! mailbox the lease renewer uses); the render loop drains it once per
//! tick and shows the message in the status bar. The threads continue
//! running — a single transient socket error never crashes the UI.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use sozu_command_lib::{
    channel::ChannelError,
    config::Config,
    proto::command::{
        AggregatedMetrics, CertificatesByAddress, CertificatesWithFingerprints, Event, EventKind,
        ListListeners, ListenersList, QueryCertificatesFilters, QueryMetricsOptions, Request,
        Response, ResponseStatus, SubscribeEvents, request::RequestType,
        response_content::ContentType,
    },
};

use crate::ctl::create_channel;

use super::CtlError;
use super::cardinality::{StatusSlot, publish_status};

/// Bundle published by the collector thread on every successful poll.
/// Owns `AggregatedMetrics` outright so the UI can rebuild ring buffers
/// without holding any other lock. The `received_at` field anchors rate
/// calculation across ticks.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub metrics: AggregatedMetrics,
    pub received_at: Instant,
}

/// Wrapper around an inbound `Event` so we can later attach metadata
/// (received_at, source-worker tag) without breaking the channel shape.
#[derive(Debug, Clone)]
pub struct TopEvent {
    pub event: Event,
    pub received_at: Instant,
    /// Present only for an event that arrived on the dedicated events socket
    /// (`events_socket`, #2001), which carries the six backend-health kinds as
    /// a richer `BackendEvent`. `None` for everything the `SubscribeEvents`
    /// bus delivers, which is every other kind.
    pub extras: Option<EventExtras>,
}

/// What the dedicated events socket adds over the `SubscribeEvents` bus.
#[derive(Debug, Clone)]
pub struct EventExtras {
    /// The worker that reported the transition. The socket does not
    /// deduplicate across workers, so the same transition can arrive once per
    /// worker and this is what tells them apart.
    pub worker_id: u32,
    /// The cluster's tags, folded from its frontends: a key keeps every
    /// distinct value it takes, since two frontends of one cluster may
    /// disagree.
    pub tags: BTreeMap<String, Vec<String>>,
    /// How many frontends were folded. `0` means nothing routes to the
    /// cluster, which differs from "frontends route here but carry no tag".
    pub frontend_count: u64,
}

/// Listener inventory snapshot pushed by the listeners-collector thread.
/// Refreshed at a slower cadence than metrics (5 s default) because listener
/// state changes are operator-paced — adds, removes, activates, deactivates
/// all flow via control-plane mutations that the EVENTS pane already shows.
///
/// Unlike `Snapshot`, there is no `received_at` anchor: the listeners pane
/// renders the absolute set, never per-tick rates, so the wall-clock would
/// have nothing to discriminate against.
#[derive(Debug, Clone)]
pub struct ListenersSnapshot {
    pub list: ListenersList,
}

/// Certificate inventory snapshot pushed by the certs-collector thread.
/// Polled at 30 s — even slower than listeners because cert lifecycle is
/// operator-driven (add, remove, replace via the master's state) and every
/// transition already lands as a CERTIFICATE_* event on the EVENTS pane.
///
/// Same shape as `ListenersSnapshot`: no `received_at` because the certs
/// pane renders the absolute set without per-tick rates.
#[derive(Debug, Clone)]
pub struct CertsSnapshot {
    /// In the order of the addresses, then of the names.
    pub rows: Vec<CertRow>,
}

/// One name of one certificate on one HTTPS listener. The order of the fields
/// is the one of the rows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CertRow {
    /// `None` when the main process is of a version that does not say which
    /// listeners hold a certificate.
    pub address: Option<SocketAddr>,
    pub domain: String,
    pub fingerprint: String,
}

/// Capacity of the events channel. 64 is generous for the operator-pace
/// event stream (BACKEND_UP/DOWN, control-plane mutations, the new
/// METRIC_DETAIL_CHANGED audit). Bursts above 64 follow the publish-or-skip
/// contract used by every other snapshot channel: `try_send` on a full
/// bounded channel drops the newest sample (the 64 oldest stay queued for
/// the UI). The bound keeps memory bounded if the UI freezes momentarily.
const EVENTS_CAP: usize = 64;

/// Per-read deadline for the events loop. We do NOT want an unbounded
/// blocking read here: the only signal that the UI is gone is the
/// `shutdown` flag flipped by `run_top` after `render::run` returns,
/// and dropping the crossbeam `Receiver<TopEvent>` does NOT propagate
/// across the unix socket. A 1 s deadline keeps the shutdown latency
/// bounded by a single round-trip without burning CPU on idle traffic
/// (the master is event-pace; quiet seconds are the common case).
const EVENTS_READ_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a collector waits for each message of an answer.
pub(super) const POLL_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// `Snapshot` channel capacity. 1 with publish-or-skip on backpressure is
/// intentional: while the UI is rendering a frame, a fresh snapshot is
/// dropped rather than queueing behind the stale one. The next poll
/// produces a newer snapshot anyway, so the cadence stays "as fresh as
/// the UI can consume" without the sender having to peek into the
/// receiver's slot.
const SNAPSHOT_CAP: usize = 1;

/// Shared polling skeleton for the three `bounded(1)` collector threads
/// (`spawn_collector`, `spawn_listeners`, `spawn_certs`).
///
/// The threading topology (one OS thread per pane, owning its own `Channel`,
/// `bounded(1)` publish-or-skip on backpressure) is locked by design and is
/// not abstracted here — only the per-tick polling shape is shared:
///
/// 1. record `Instant::now()`
/// 2. call the per-thread `poll` closure
/// 3. on `Ok(v)`: `try_send(v)` — `Full` is dropped (publish-or-skip),
///    `Disconnected` exits the thread cleanly when the UI drops `rx`
/// 4. on `Err(_)`: publish it to `status` and keep going (a transient socket
///    error never kills the thread; the next tick reconnects via the shared
///    `Channel` retry path inside `poll`)
/// 5. wait out the remainder of `interval` on `wake`; `run_top` dropping the
///    wake sender ends the wait and the thread at once, instead of after up to
///    a whole interval
///
/// The events thread (`spawn_events`) has a different shape (single
/// `SubscribeEvents` write + open-ended drain loop) and intentionally does
/// not reuse this helper.
fn poll_loop<T, F>(
    label: &'static str,
    interval: Duration,
    tx: Sender<T>,
    status: StatusSlot,
    wake: Receiver<()>,
    mut channel: sozu_command_lib::channel::Channel<Request, Response>,
    mut poll: F,
) where
    F: FnMut(&mut sozu_command_lib::channel::Channel<Request, Response>) -> Result<T, String>,
{
    loop {
        let started = Instant::now();
        match poll(&mut channel) {
            Ok(v) => match tx.try_send(v) {
                Ok(()) => {}
                // Publish-or-skip: if the UI hasn't drained the previous
                // value, skip this one rather than killing the thread. The
                // next poll produces a fresher value anyway.
                Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => return,
            },
            Err(err) => {
                publish_status(&status, format!("{label} poll error: {err}"));
            }
        }
        // Wait the remaining slice of the configured interval so we don't
        // hammer the master after a slow round-trip. If a poll took longer
        // than `interval`, fire the next one immediately. The wait is on the
        // wake channel, not `thread::sleep`: nothing is ever sent on it, so
        // the only early return is `Disconnected`, when `run_top` drops the
        // sender on its way out and is about to join this thread. Look at the
        // channel even without time left to wait: when the main process does
        // not answer, every poll outlasts a short interval.
        match wake.recv_timeout(interval.saturating_sub(started.elapsed())) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Spawn the snapshot-collector thread. Returns the `Snapshot` receiver and
/// a join handle. Thread exits when the receiver is dropped or the channel
/// returns a permanent socket error.
pub fn spawn_collector(
    config: Config,
    refresh_ms: u64,
    status: StatusSlot,
    wake: Receiver<()>,
) -> Result<(Receiver<Snapshot>, std::thread::JoinHandle<()>), CtlError> {
    // Open the dedicated polling channel up-front so a connection failure
    // surfaces synchronously (operator gets `CtlError::CreateChannel`)
    // rather than silently spinning behind the spawned thread.
    let channel = create_channel(&config)?;
    let (tx, rx) = bounded::<Snapshot>(SNAPSHOT_CAP);
    let interval = Duration::from_millis(refresh_ms);
    let handle = std::thread::Builder::new()
        .name("sozu-top-collector".into())
        .spawn(move || {
            poll_loop("snapshot", interval, tx, status, wake, channel, |ch| {
                poll_metrics(ch).map(|metrics| Snapshot {
                    metrics,
                    received_at: Instant::now(),
                })
            })
        })
        .map_err(|source| CtlError::SpawnFailed {
            label: "sozu-top-collector",
            source,
        })?;
    Ok((rx, handle))
}

fn poll_metrics(
    channel: &mut sozu_command_lib::channel::Channel<Request, Response>,
) -> Result<AggregatedMetrics, String> {
    let req = Request {
        request_type: Some(RequestType::QueryMetrics(QueryMetricsOptions {
            list: false,
            cluster_ids: vec![],
            backend_ids: vec![],
            metric_names: vec![],
            no_clusters: false,
            workers: false,
        })),
    };
    channel
        .write_message(&req)
        .map_err(|e| format!("write QueryMetrics: {e}"))?;

    // The protocol shape is `0..N Response{PROCESSING}` then exactly one
    // terminal `Response{OK|FAILURE}`. We poll until the terminal arrives
    // (or a per-message read timeout pushes us back). Matches the existing
    // `crates/bin/src/ctl/command.rs::get_metrics` loop.
    loop {
        let resp = channel
            .read_message_blocking_timeout(Some(POLL_READ_TIMEOUT))
            .map_err(|e| format!("read QueryMetrics response: {e}"))?;
        match resp.status() {
            ResponseStatus::Processing => continue,
            ResponseStatus::Failure => {
                return Err(format!("QueryMetrics failed: {}", resp.message));
            }
            ResponseStatus::Ok => match resp.content {
                Some(content) => match content.content_type {
                    Some(ContentType::Metrics(m)) => return Ok(m),
                    other => {
                        return Err(format!(
                            "unexpected content variant for QueryMetrics: {}",
                            content_type_name(other.as_ref()),
                        ));
                    }
                },
                None => return Err("QueryMetrics OK with no content".into()),
            },
        }
    }
}

/// Cadence of the listeners poll. Operator-paced; 5 s matches the brief's
/// "cold subjects" tier and HAProxy hatop's documented `show stat` cadence.
const LISTENERS_INTERVAL: Duration = Duration::from_secs(5);

/// Cadence of the certs poll. Operator-paced and lower-priority than
/// listeners; cert mutations also flow through the EVENTS pane in
/// real-time, so the 30 s refresh is enough to keep the table fresh.
const CERTS_INTERVAL: Duration = Duration::from_secs(30);

/// Spawn the listeners-collector thread. Polls `RequestType::ListListeners`
/// every `LISTENERS_INTERVAL` over its own `Channel` and pushes a
/// `ListenersSnapshot` into a `bounded(1)` newest-wins channel. Same
/// shape as `spawn_collector`.
pub fn spawn_listeners(
    config: Config,
    status: StatusSlot,
    wake: Receiver<()>,
) -> Result<(Receiver<ListenersSnapshot>, std::thread::JoinHandle<()>), CtlError> {
    let channel = create_channel(&config)?;
    let (tx, rx) = bounded::<ListenersSnapshot>(SNAPSHOT_CAP);
    let handle = std::thread::Builder::new()
        .name("sozu-top-listeners".into())
        .spawn(move || {
            poll_loop(
                "listeners",
                LISTENERS_INTERVAL,
                tx,
                status,
                wake,
                channel,
                |ch| poll_listeners(ch).map(|list| ListenersSnapshot { list }),
            )
        })
        .map_err(|source| CtlError::SpawnFailed {
            label: "sozu-top-listeners",
            source,
        })?;
    Ok((rx, handle))
}

fn poll_listeners(
    channel: &mut sozu_command_lib::channel::Channel<Request, Response>,
) -> Result<ListenersList, String> {
    let req = Request {
        request_type: Some(RequestType::ListListeners(ListListeners {})),
    };
    channel
        .write_message(&req)
        .map_err(|e| format!("write ListListeners: {e}"))?;
    loop {
        let resp = channel
            .read_message_blocking_timeout(Some(POLL_READ_TIMEOUT))
            .map_err(|e| format!("read ListListeners response: {e}"))?;
        match resp.status() {
            ResponseStatus::Processing => continue,
            ResponseStatus::Failure => {
                return Err(format!("ListListeners failed: {}", resp.message));
            }
            ResponseStatus::Ok => match resp.content {
                Some(content) => match content.content_type {
                    Some(ContentType::ListenersList(l)) => return Ok(l),
                    other => {
                        return Err(format!(
                            "unexpected content variant for ListListeners: {}",
                            content_type_name(other.as_ref()),
                        ));
                    }
                },
                None => return Err("ListListeners OK with no content".into()),
            },
        }
    }
}

/// Spawn the certs-collector thread. Polls `RequestType::QueryCertificates
/// FromTheState` every `CERTS_INTERVAL` over its own `Channel` and pushes a
/// `CertsSnapshot` into a `bounded(1)` newest-wins channel. The "from the
/// state" variant (vs `QueryCertificatesFromWorkers`) reads the master's
/// `ConfigState` — the canonical cert inventory — without paying the
/// worker-fan-out cost on every poll.
pub fn spawn_certs(
    config: Config,
    status: StatusSlot,
    wake: Receiver<()>,
) -> Result<(Receiver<CertsSnapshot>, std::thread::JoinHandle<()>), CtlError> {
    let channel = create_channel(&config)?;
    let (tx, rx) = bounded::<CertsSnapshot>(SNAPSHOT_CAP);
    let handle = std::thread::Builder::new()
        .name("sozu-top-certs".into())
        .spawn(move || {
            poll_loop(
                "certs",
                CERTS_INTERVAL,
                tx,
                status,
                wake,
                channel,
                poll_certs,
            )
        })
        .map_err(|source| CtlError::SpawnFailed {
            label: "sozu-top-certs",
            source,
        })?;
    Ok((rx, handle))
}

fn poll_certs(
    channel: &mut sozu_command_lib::channel::Channel<Request, Response>,
) -> Result<CertsSnapshot, String> {
    let req = Request {
        request_type: Some(RequestType::QueryCertificatesFromTheState(
            QueryCertificatesFilters {
                domain: None,
                fingerprint: None,
            },
        )),
    };
    channel
        .write_message(&req)
        .map_err(|e| format!("write QueryCertificatesFromTheState: {e}"))?;
    loop {
        let resp = channel
            .read_message_blocking_timeout(Some(POLL_READ_TIMEOUT))
            .map_err(|e| format!("read QueryCertificatesFromTheState response: {e}"))?;
        match resp.status() {
            ResponseStatus::Processing => continue,
            ResponseStatus::Failure => {
                return Err(format!(
                    "QueryCertificatesFromTheState failed: {}",
                    resp.message
                ));
            }
            ResponseStatus::Ok => match resp.content {
                Some(content) => match content.content_type {
                    Some(ContentType::CertificatesByAddress(list)) => {
                        return Ok(certs_from_addresses(list.certificates));
                    }
                    // What `query_certificates_from_main` answers.
                    Some(ContentType::CertificatesWithFingerprints(map)) => {
                        return Ok(certs_from_fingerprint_map(map));
                    }
                    other => {
                        return Err(format!(
                            "unexpected content variant for QueryCertificatesFromTheState: {}",
                            content_type_name(other.as_ref()),
                        ));
                    }
                },
                None => return Err("QueryCertificatesFromTheState OK with no content".into()),
            },
        }
    }
}

/// The rows of the CERTS pane from the answer of the main process.
///
/// `payload` carries the certificates in PEM and their private keys. They are
/// dropped here, with `payload.certs`, so that no later code can draw or log
/// them: only the name, the fingerprint and the address go further.
fn certs_from_fingerprint_map(payload: CertificatesWithFingerprints) -> CertsSnapshot {
    if !payload.by_address.is_empty() {
        return certs_from_addresses(payload.by_address);
    }
    // An older main process says nothing of the listeners.
    let mut rows = Vec::with_capacity(payload.certs.len());
    for (fingerprint, cert) in payload.certs {
        let mut names = cert.names;
        if names.is_empty() {
            names.push("<unknown>".to_owned());
        }
        rows.extend(names.into_iter().map(|domain| CertRow {
            address: None,
            domain,
            fingerprint: fingerprint.to_owned(),
        }));
    }
    rows.sort();
    CertsSnapshot { rows }
}

/// One row per name of each certificate of each listener.
fn certs_from_addresses(listeners: Vec<CertificatesByAddress>) -> CertsSnapshot {
    let mut rows = Vec::new();
    for listener in listeners {
        let address = SocketAddr::from(listener.address);
        rows.extend(
            listener
                .certificate_summaries
                .into_iter()
                .map(|summary| CertRow {
                    address: Some(address),
                    domain: summary.domain,
                    fingerprint: summary.fingerprint,
                }),
        );
    }
    rows.sort();
    CertsSnapshot { rows }
}

/// Stable short name for a `ContentType` variant, used in error
/// messages to identify which variant arrived without `Debug`-printing
/// its payload (private keys, large blobs). Returns `<none>` for
/// `None` (no content_type set in the response).
fn content_type_name(ct: Option<&ContentType>) -> &'static str {
    match ct {
        None => "<none>",
        Some(ContentType::Workers(_)) => "Workers",
        Some(ContentType::Metrics(_)) => "Metrics",
        Some(ContentType::WorkerResponses(_)) => "WorkerResponses",
        Some(ContentType::Event(_)) => "Event",
        Some(ContentType::BackendEvent(_)) => "BackendEvent",
        Some(ContentType::FrontendList(_)) => "FrontendList",
        Some(ContentType::ListenersList(_)) => "ListenersList",
        Some(ContentType::WorkerMetrics(_)) => "WorkerMetrics",
        Some(ContentType::AvailableMetrics(_)) => "AvailableMetrics",
        Some(ContentType::Clusters(_)) => "Clusters",
        Some(ContentType::ClusterHashes(_)) => "ClusterHashes",
        Some(ContentType::CertificatesByAddress(_)) => "CertificatesByAddress",
        Some(ContentType::CertificatesWithFingerprints(_)) => "CertificatesWithFingerprints",
        Some(ContentType::RequestCounts(_)) => "RequestCounts",
        Some(ContentType::MaxConnectionsPerIpLimit(_)) => "MaxConnectionsPerIpLimit",
        Some(ContentType::MaxConnectionsPerSubnetLimit(_)) => "MaxConnectionsPerSubnetLimit",
        Some(ContentType::HealthChecksList(_)) => "HealthChecksList",
        Some(ContentType::MetricDetailStatus(_)) => "MetricDetailStatus",
        Some(ContentType::WorkerMetricDetailStatus(_)) => "WorkerMetricDetailStatus",
        Some(ContentType::ClosedSessions(_)) => "ClosedSessions",
        Some(ContentType::ProtectedHealthCheckReply(_)) => "ProtectedHealthCheckReply",
    }
}

/// Spawn the events-stream thread. Returns the `TopEvent` receiver and
/// a join handle. Thread exits when `shutdown` is set, when the
/// SubscribeEvents stream errors out, or when the master closes the
/// subscription with a terminal Ok/Failure.
///
/// The `shutdown` flag is the canonical wake-up: dropping the
/// `Receiver<TopEvent>` cannot propagate across the unix socket, so
/// without an explicit flag the thread sleeps forever on the next read.
/// `run_top` owns the `Arc<AtomicBool>` and flips it after the render
/// loop returns.
/// Start the events transport: one thread on the `SubscribeEvents` bus, and —
/// when `events_socket` is configured — a second on the dedicated socket.
///
/// **Both** sources are read, because they do not overlap in coverage. The bus
/// carries every `EventKind`, the whole control-plane trail included, which
/// the EVENTS pane shows. The socket carries only the six backend-health kinds,
/// but carries them enriched with the cluster's tags and the reporting worker.
/// Reading only the socket would silently empty most of the pane.
///
/// Duplication is avoided by splitting responsibility statically rather than by
/// matching events at runtime: when the socket is in use, the bus thread drops
/// the six kinds the socket owns. No timing assumptions, no dedup window.
///
/// Both threads feed one bounded channel, so the publish-or-skip contract on a
/// stuck UI is unchanged.
pub fn spawn_events(
    config: Config,
    shutdown: Arc<AtomicBool>,
    status: StatusSlot,
) -> Result<(Receiver<TopEvent>, Vec<std::thread::JoinHandle<()>>), CtlError> {
    let (tx, rx) = bounded::<TopEvent>(EVENTS_CAP);
    let mut handles = Vec::with_capacity(2);

    // The events socket is optional and read-only; a failure to reach it must
    // never stop `sozu top` from starting, so it is attempted first and
    // degraded to bus-only on any error.
    let events_socket = match config.events_socket_path() {
        Ok(Some(path)) => match UnixStream::connect(&path) {
            Ok(stream) => Some(stream),
            Err(error) => {
                publish_status(
                    &status,
                    format!(
                        "events: dedicated socket unavailable ({error}), using SubscribeEvents"
                    ),
                );
                None
            }
        },
        Ok(None) => None,
        Err(error) => {
            publish_status(&status, format!("events: bad events_socket path: {error}"));
            None
        }
    };
    let socket_in_use = events_socket.is_some();

    if let Some(stream) = events_socket {
        let tx = tx.clone();
        let shutdown = Arc::clone(&shutdown);
        let status = Arc::clone(&status);
        handles.push(
            std::thread::Builder::new()
                .name("sozu-top-events-socket".into())
                .spawn(move || events_socket_loop(stream, tx, shutdown, status))
                .map_err(|source| CtlError::SpawnFailed {
                    label: "sozu-top-events-socket",
                    source,
                })?,
        );
    }

    let mut channel = create_channel(&config)?;
    handles.push(
        std::thread::Builder::new()
            .name("sozu-top-events".into())
            .spawn(move || events_loop(&mut channel, tx, shutdown, status, socket_in_use))
            .map_err(|source| CtlError::SpawnFailed {
                label: "sozu-top-events",
                source,
            })?,
    );

    Ok((rx, handles))
}

/// The six kinds the dedicated events socket owns when it is in use.
const SOCKET_OWNED_KINDS: [EventKind; 6] = [
    EventKind::BackendDown,
    EventKind::BackendUp,
    EventKind::HealthCheckHealthy,
    EventKind::HealthCheckUnhealthy,
    EventKind::NoAvailableBackends,
    EventKind::ClusterRecovered,
];

/// Read `BackendEvent` frames off the dedicated socket.
///
/// Same framing as the command channel: an 8-byte little-endian total size
/// that includes the prefix, then a `Response`. The socket is read-only, so
/// nothing is ever written to it.
fn events_socket_loop(
    stream: UnixStream,
    tx: Sender<TopEvent>,
    shutdown: Arc<AtomicBool>,
    status: StatusSlot,
) {
    use std::io::Read;

    const PREFIX: usize = size_of::<u64>();
    /// Refuse an absurd declared length rather than allocating on it.
    const MAX_FRAME: usize = 8 * 1024 * 1024;

    if let Err(error) = stream.set_read_timeout(Some(EVENTS_READ_TIMEOUT)) {
        publish_status(&status, format!("events: socket timeout setup: {error}"));
        return;
    }

    let mut stream = stream;
    let mut buffer: Vec<u8> = Vec::new();
    let mut scratch = [0u8; 16 * 1024];

    while !shutdown.load(Ordering::Relaxed) {
        match stream.read(&mut scratch) {
            // Sōzu closed it — a main upgrade does this routinely. The pane
            // keeps running on the bus; reconnecting is left to a restart of
            // `sozu top`, which is a foreground tool.
            Ok(0) => return,
            Ok(read) => buffer.extend_from_slice(&scratch[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                // Steady state on a quiet proxy: re-check the shutdown flag.
                continue;
            }
            Err(error) => {
                publish_status(&status, format!("events: socket read error: {error}"));
                return;
            }
        }

        loop {
            if buffer.len() < PREFIX {
                break;
            }
            let total = u64::from_le_bytes(
                buffer[..PREFIX]
                    .try_into()
                    .expect("the prefix is exactly u64-sized"),
            ) as usize;
            if !(PREFIX..=MAX_FRAME).contains(&total) {
                publish_status(
                    &status,
                    format!("events: socket declared an impossible frame size ({total})"),
                );
                return;
            }
            if buffer.len() < total {
                break;
            }
            let payload: Vec<u8> = buffer.drain(..total).skip(PREFIX).collect();

            if let Some(topev) = unwrap_backend_event(&payload) {
                // Publish-or-skip, as for the bus thread.
                let _ = tx.try_send(topev);
            }
        }
    }
}

/// Turn one socket frame into a `TopEvent`, or `None` if it is not a
/// `BackendEvent`.
fn unwrap_backend_event(payload: &[u8]) -> Option<TopEvent> {
    use prost::Message as _;

    let response = Response::decode(payload).ok()?;
    let ContentType::BackendEvent(backend_event) = response.content?.content_type? else {
        return None;
    };

    Some(TopEvent {
        // The pane renders an `Event`, so the common fields are mapped onto
        // one and the socket-only fields travel beside it.
        event: Event {
            kind: backend_event.kind,
            cluster_id: backend_event.cluster_id.clone(),
            backend_id: backend_event.backend_id.clone(),
            address: backend_event.address,
            metric_detail: None,
            worker_id: None,
        },
        received_at: Instant::now(),
        extras: Some(EventExtras {
            worker_id: backend_event.worker_id,
            tags: backend_event
                .tags
                .into_iter()
                .map(|(key, values)| (key, values.values))
                .collect(),
            frontend_count: backend_event.frontend_count,
        }),
    })
}

fn events_loop(
    channel: &mut sozu_command_lib::channel::Channel<Request, Response>,
    tx: Sender<TopEvent>,
    shutdown: Arc<AtomicBool>,
    status: StatusSlot,
    // When the dedicated socket is being read, it owns the six
    // backend-health kinds and this thread drops them, so the pane shows one
    // entry per transition — the enriched one — instead of two.
    socket_owns_health_kinds: bool,
) {
    let req = Request {
        request_type: Some(RequestType::SubscribeEvents(SubscribeEvents {})),
    };
    if let Err(e) = channel.write_message(&req) {
        publish_status(&status, format!("events: SubscribeEvents write error: {e}"));
        return;
    }
    while !shutdown.load(Ordering::Relaxed) {
        let resp = match channel.read_message_blocking_timeout(Some(EVENTS_READ_TIMEOUT)) {
            Ok(r) => r,
            // Bounded read timeout fired with no payload; loop back to
            // re-check the shutdown flag. This is the steady-state path
            // on a quiet master, not an error.
            Err(ChannelError::TimeoutReached(_)) => continue,
            Err(e) => {
                publish_status(&status, format!("events: read error: {e}"));
                return;
            }
        };
        match resp.status() {
            ResponseStatus::Processing => {
                if let Some(ev) = unwrap_event(resp) {
                    if socket_owns_health_kinds
                        && EventKind::try_from(ev.kind)
                            .is_ok_and(|kind| SOCKET_OWNED_KINDS.contains(&kind))
                    {
                        continue;
                    }
                    let topev = TopEvent {
                        event: ev,
                        received_at: Instant::now(),
                        extras: None,
                    };
                    // Publish-or-skip on overflow: we never block the events
                    // thread on a stuck UI. A `try_send` failure on a full
                    // bounded channel drops the newest sample (the 64
                    // oldest stay queued for the UI). Documented contract
                    // shared with the snapshot channels above.
                    let _ = tx.try_send(topev);
                }
            }
            // Some servers may close the subscription with an explicit
            // terminal Ok/Failure; surface it then exit.
            ResponseStatus::Ok | ResponseStatus::Failure => return,
        }
    }
}

fn unwrap_event(resp: Response) -> Option<Event> {
    match resp.content?.content_type? {
        ContentType::Event(ev) => Some(ev),
        _ => None,
    }
}

#[cfg(test)]
mod poll_loop_tests {
    use super::*;
    use crate::ctl::top::cardinality::new_status_slot;

    /// Every poll of a main process that does not answer lasts as long as the
    /// read timeout, more than the interval. The collector must stop all the
    /// same, since `run_top` joins it.
    ///
    /// TO SEE THIS RED: look at the wake channel only when the poll was faster
    /// than the interval.
    #[test]
    fn a_collector_whose_polls_outlast_the_interval_stops() {
        let (ours, _main) =
            sozu_command_lib::channel::Channel::<Request, Response>::generate(4096, 65536)
                .expect("a pair of channels");
        let (tx, _rx) = bounded::<()>(1);
        let (wake, wake_rx) = bounded::<()>(0);
        drop(wake);

        let mut polls = 0;
        poll_loop(
            "test",
            Duration::ZERO,
            tx,
            new_status_slot(),
            wake_rx,
            ours,
            |_| {
                polls += 1;
                assert_eq!(
                    polls, 1,
                    "the collector goes on after the end of `sozu top`"
                );
                Err("no answer".to_owned())
            },
        );
        assert_eq!(polls, 1);
    }

    /// Without a word from `run_top`, it polls again at once.
    #[test]
    fn a_collector_whose_polls_outlast_the_interval_goes_on() {
        let (ours, _main) =
            sozu_command_lib::channel::Channel::<Request, Response>::generate(4096, 65536)
                .expect("a pair of channels");
        let (tx, _rx) = bounded::<()>(1);
        let (wake, wake_rx) = bounded::<()>(0);
        let mut wake = Some(wake);

        let mut polls = 0;
        poll_loop(
            "test",
            Duration::ZERO,
            tx,
            new_status_slot(),
            wake_rx,
            ours,
            |_| {
                polls += 1;
                assert!(polls <= 3, "the collector goes on after its end");
                if polls == 3 {
                    wake = None;
                }
                Err("no answer".to_owned())
            },
        );
        assert_eq!(polls, 3);
    }
}

#[cfg(test)]
mod certs_tests {
    use super::*;
    use sozu_command_lib::proto::command::{CertificateAndKey, CertificateSummary};

    fn certificate(names: &[&str]) -> CertificateAndKey {
        CertificateAndKey {
            certificate: "PEM-SENTINEL".to_owned(),
            certificate_chain: vec!["PEM-SENTINEL".to_owned()],
            key: "KEY-SENTINEL".to_owned(),
            versions: Vec::new(),
            names: names.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    fn row(address: Option<&str>, domain: &str, fingerprint: &str) -> CertRow {
        CertRow {
            address: address.map(|address| address.parse().expect("an address")),
            domain: domain.to_owned(),
            fingerprint: fingerprint.to_owned(),
        }
    }

    #[test]
    fn each_name_of_a_certificate_has_its_row_on_each_listener() {
        let summary = |domain: &str| CertificateSummary {
            domain: domain.to_owned(),
            fingerprint: "aa".to_owned(),
        };
        let listener = |address: &str| CertificatesByAddress {
            address: address.parse::<SocketAddr>().expect("an address").into(),
            certificate_summaries: vec![summary("example.com"), summary("www.example.com")],
        };
        let snapshot = certs_from_fingerprint_map(CertificatesWithFingerprints {
            certs: [(
                "aa".to_owned(),
                certificate(&["www.example.com", "example.com"]),
            )]
            .into(),
            by_address: vec![listener("127.0.0.1:8443"), listener("[::1]:8443")],
        });

        assert_eq!(
            snapshot.rows,
            [
                row(Some("127.0.0.1:8443"), "example.com", "aa"),
                row(Some("127.0.0.1:8443"), "www.example.com", "aa"),
                row(Some("[::1]:8443"), "example.com", "aa"),
                row(Some("[::1]:8443"), "www.example.com", "aa"),
            ]
        );
        assert!(!format!("{snapshot:?}").contains("SENTINEL"));
    }

    #[test]
    fn an_older_main_process_gives_every_name_and_no_address() {
        let snapshot = certs_from_fingerprint_map(CertificatesWithFingerprints {
            certs: [
                (
                    "aa".to_owned(),
                    certificate(&["www.example.com", "example.com"]),
                ),
                ("bb".to_owned(), certificate(&[])),
            ]
            .into(),
            by_address: Vec::new(),
        });

        assert_eq!(
            snapshot.rows,
            [
                row(None, "<unknown>", "bb"),
                row(None, "example.com", "aa"),
                row(None, "www.example.com", "aa"),
            ]
        );
        assert!(!format!("{snapshot:?}").contains("SENTINEL"));
    }
}

#[cfg(test)]
mod events_socket_tests {
    use super::*;
    use sozu_command_lib::proto::command::{BackendEvent, BackendEventTagValues};

    fn frame(response: &Response) -> Vec<u8> {
        use prost::Message as _;
        let payload = response.encode_to_vec();
        let total = (payload.len() + size_of::<u64>()) as u64;
        let mut out = total.to_le_bytes().to_vec();
        out.extend_from_slice(&payload);
        out
    }

    /// The socket owns exactly the six backend-health kinds. If this list ever
    /// drifts from the publisher's allow-list in `crates/bin/src/command/server.rs`,
    /// the pane either shows a transition twice or not at all.
    #[test]
    fn the_socket_owns_exactly_the_six_health_kinds() {
        assert_eq!(SOCKET_OWNED_KINDS.len(), 6);
        for kind in [
            EventKind::BackendDown,
            EventKind::BackendUp,
            EventKind::HealthCheckHealthy,
            EventKind::HealthCheckUnhealthy,
            EventKind::NoAvailableBackends,
            EventKind::ClusterRecovered,
        ] {
            assert!(SOCKET_OWNED_KINDS.contains(&kind), "{kind:?}");
        }
        // The control-plane trail stays on the bus, and so does tag 3, which
        // sits inside the historical 0..3 backend block.
        for kind in [
            EventKind::RemovedBackendHasNoConnections,
            EventKind::ClusterAdded,
            EventKind::MetricDetailChanged,
        ] {
            assert!(!SOCKET_OWNED_KINDS.contains(&kind), "{kind:?}");
        }
    }

    #[test]
    fn a_backend_event_frame_becomes_an_enriched_top_event() {
        let response = Response {
            status: ResponseStatus::Processing.into(),
            message: String::new(),
            content: Some(
                ContentType::BackendEvent(BackendEvent {
                    kind: EventKind::HealthCheckUnhealthy as i32,
                    worker_id: 2,
                    cluster_id: Some("testapp".to_owned()),
                    backend_id: Some("b1".to_owned()),
                    frontend_count: 3,
                    tags: [(
                        "owner".to_owned(),
                        BackendEventTagValues {
                            values: vec!["team-a".to_owned(), "team-b".to_owned()],
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                })
                .into(),
            ),
        };

        let encoded = frame(&response);
        let payload = &encoded[size_of::<u64>()..];
        let topev = unwrap_backend_event(payload).expect("a BackendEvent frame");

        assert_eq!(topev.event.kind, EventKind::HealthCheckUnhealthy as i32);
        assert_eq!(topev.event.cluster_id.as_deref(), Some("testapp"));
        assert_eq!(topev.event.backend_id.as_deref(), Some("b1"));

        let extras = topev.extras.expect("socket events carry extras");
        assert_eq!(extras.worker_id, 2);
        assert_eq!(extras.frontend_count, 3);
        assert_eq!(
            extras.tags.get("owner").map(Vec::as_slice),
            Some(["team-a".to_owned(), "team-b".to_owned()].as_slice())
        );
    }

    /// A plain `Event` is what the bus carries; it must not be mistaken for a
    /// socket frame.
    #[test]
    fn a_plain_event_frame_is_not_taken_for_a_backend_event() {
        let response = Response {
            status: ResponseStatus::Processing.into(),
            message: String::new(),
            content: Some(
                ContentType::Event(Event {
                    kind: EventKind::ClusterAdded as i32,
                    ..Default::default()
                })
                .into(),
            ),
        };
        let encoded = frame(&response);
        assert!(unwrap_backend_event(&encoded[size_of::<u64>()..]).is_none());
    }
}
