//! Master command-verb dispatcher and audit envelope.
//!
//! Receives decoded `Request` protos from connected CLI clients, applies
//! `command_allowed_uids` admission, validates and fans out cluster /
//! listener / certificate / runtime mutations to workers, and emits the
//! audit-log envelope (`sanitize_for_audit`-protected JSON sink) for every
//! mutating verb. Long-form lifecycle: `crates/bin/src/command/LIFECYCLE.md`.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env,
    fs::{File, Permissions},
    io::{BufReader, Error as IoError, ErrorKind},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use mio::Token;
use prost::Message as _;
use rusty_ulid::Ulid;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sozu_command_lib::{
    basic_auth::salt_authorized_hashes,
    certificate::{Fingerprint, parse_pem, parse_x509},
    config::{Config, ConfigError, validate_health_check_config},
    logging,
    proto::command::{
        AddCertificate, AggregatedMetrics, AvailableMetrics, CertificateAndKey, CertificateSummary,
        CertificatesByAddress, CertificatesWithFingerprints, CloseSessions, ClusterHashes,
        ClusterInformations, CustomHttpAnswers, Event, EventKind, FilteredMetrics, FrontendFilters,
        HardStop, HstsConfig, MetricDetail, MetricDetailStatus, MetricsConfiguration,
        QueryCertificatesFilters, QueryHealthChecks, QueryMetricsOptions, RedirectPolicy,
        ReplaceHttpFrontend, Request, RequestHttpFrontend, ResponseContent, ResponseStatus,
        RunState, SetMetricDetail, SoftStop, Status, UpdateHttpListenerConfig,
        UpdateHttpsListenerConfig, UpdateTcpListenerConfig, UpdateUdpListenerConfig, WorkerInfo,
        WorkerInfos, WorkerMetrics, WorkerResponse, WorkerResponses, request::RequestType,
        response_content::ContentType,
    },
    proto::display::{format_request_type, forwarded_headers_label},
    response::HttpFrontend,
    sd_notify,
    state::{ConfigState, Undo, rollback_key, validate_replaced_position},
};
use sozu_lib::{
    ListenerError, clock,
    health_check::{TlsClientError, validate_tls_client},
    metrics::METRICS,
    protocol::kawa_h1::answers::{HttpAnswers, merge_legacy_into_map},
    router::{MAX_HOSTNAME_LENGTH, pattern_trie::TrieNode, render_hsts},
    system_roots,
    tls::build_validated_certificate,
};
use tempfile::NamedTempFile;

#[cfg(test)]
use crate::command::rollback::compute_rollback;
use crate::command::{
    protected::changes_listeners,
    rollback::{Origin, PerEntryGatherer, RollbackTicket, Unwind, should_rollback_fanout},
    saved_state::next_saved_order,
    server::{
        MessageClient, PendingStop, REAP_POLL_INTERVAL, Server, ServerState, StopOutcome, WorkerId,
    },
    sessions::{
        ClientIdentity, ClientSession, OptionalClient, sanitize_for_audit, sanitize_for_audit_kv,
    },
    tasks::{
        DefaultGatherer, ElapsedSnapshot, Gatherer, GatheringTask, TaskRestoreTiming, TaskSnapshot,
        TaskSnapshotError, TaskSnapshotTiming, Timeout, parse_scatter_request_id,
    },
    upgrade::upgrade_worker,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClientRequestOutcome {
    Continue,
    UpgradeMain,
}

macro_rules! task_audit_tags {
    ($( $variant:ident => $verb:literal ),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Serialize, Deserialize)]
        enum TaskAuditTag {
            $( $variant, )+
        }

        impl TaskAuditTag {
            fn capture(verb: &'static str, counter: &'static str) -> Result<Self, TaskSnapshotError> {
                match (verb, counter) {
                    $( ($verb, concat!("config.", $verb)) => Ok(Self::$variant), )+
                    _ => Err(TaskSnapshotError::UnknownAuditTag {
                        verb: verb.to_owned(),
                        counter: counter.to_owned(),
                    }),
                }
            }

            fn restore(self) -> (&'static str, &'static str) {
                match self {
                    $( Self::$variant => ($verb, concat!("config.", $verb)), )+
                }
            }
        }
    };
}

task_audit_tags! {
    ClusterAdded => "cluster_added",
    ClusterRemoved => "cluster_removed",
    HttpFrontendAdded => "http_frontend_added",
    HttpsFrontendAdded => "https_frontend_added",
    TcpFrontendAdded => "tcp_frontend_added",
    HttpFrontendRemoved => "http_frontend_removed",
    HttpsFrontendRemoved => "https_frontend_removed",
    TcpFrontendRemoved => "tcp_frontend_removed",
    UdpFrontendAdded => "udp_frontend_added",
    UdpFrontendRemoved => "udp_frontend_removed",
    HttpFrontendReplaced => "http_frontend_replaced",
    HttpsFrontendReplaced => "https_frontend_replaced",
    CertificateAdded => "certificate_added",
    CertificateRemoved => "certificate_removed",
    CertificateReplaced => "certificate_replaced",
    ListenerActivated => "listener_activated",
    ListenerDeactivated => "listener_deactivated",
    HttpListenerUpdated => "http_listener_updated",
    HttpsListenerUpdated => "https_listener_updated",
    TcpListenerUpdated => "tcp_listener_updated",
    UdpListenerUpdated => "udp_listener_updated",
    HttpListenerAdded => "http_listener_added",
    HttpsListenerAdded => "https_listener_added",
    TcpListenerAdded => "tcp_listener_added",
    UdpListenerAdded => "udp_listener_added",
    ListenerRemoved => "listener_removed",
    MetricsConfigured => "metrics_configured",
    MetricDetailChanged => "metric_detail_changed",
    HealthCheckSet => "health_check_set",
    HealthCheckRemoved => "health_check_removed",
    MaxConnectionsPerIpChanged => "max_connections_per_ip_changed",
    MaxConnectionsPerSubnetChanged => "max_connections_per_subnet_changed",
    MaxConnectionAttemptsChanged => "max_connection_attempts_changed",
    SessionsClosed => "sessions_closed",
    BackendAdded => "backend_added",
    BackendRemoved => "backend_removed",
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AuditEntrySnapshot {
    kind: Option<EventKind>,
    tag: TaskAuditTag,
    cluster_id: Option<String>,
    backend_id: Option<String>,
    address: Option<sozu_command_lib::proto::command::SocketAddress>,
    target: String,
    extras: AuditExtras,
}

impl AuditEntrySnapshot {
    fn capture(entry: &AuditEntry) -> Result<Self, TaskSnapshotError> {
        Ok(Self {
            kind: entry.kind,
            tag: TaskAuditTag::capture(entry.verb, entry.counter)?,
            cluster_id: entry.cluster_id.clone(),
            backend_id: entry.backend_id.clone(),
            address: entry.address,
            target: entry.target.clone(),
            extras: entry.extras.clone(),
        })
    }

    fn restore(self) -> AuditEntry {
        let (verb, counter) = self.tag.restore();
        AuditEntry {
            kind: self.kind,
            verb,
            counter,
            cluster_id: self.cluster_id,
            backend_id: self.backend_id,
            address: self.address,
            target: self.target,
            extras: self.extras,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct InlineAuditTargetSnapshot {
    kind: EventKind,
    tag: TaskAuditTag,
    target: String,
}

impl InlineAuditTargetSnapshot {
    fn capture(target: &InlineAuditTarget) -> Result<Self, TaskSnapshotError> {
        Ok(Self {
            kind: target.kind,
            tag: TaskAuditTag::capture(target.verb, target.counter)?,
            target: target.target.clone(),
        })
    }

    fn restore(self) -> InlineAuditTarget {
        let (verb, counter) = self.tag.restore();
        InlineAuditTarget {
            kind: self.kind,
            verb,
            counter,
            target: self.target,
        }
    }
}

/// Serializable state of the eight command tasks implemented in this module.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum RequestTaskSnapshot {
    QueryClusters {
        client_token: usize,
        gatherer: DefaultGatherer,
        main_process_response: Option<ResponseContent>,
    },
    CloseSessions {
        client_token: usize,
        gatherer: DefaultGatherer,
        /// Absent, like the two fields below, from the snapshot of a main
        /// process that did not audit this order.
        #[serde(default)]
        started_at: Option<ElapsedSnapshot>,
        #[serde(default)]
        audit: Option<AuditEntrySnapshot>,
        #[serde(default)]
        author: Option<ClientIdentity>,
    },
    LoadStaticConfig {
        gatherer: PerEntryGatherer,
        client_token: Option<usize>,
        /// Absent from the snapshot of a main process that did not write how a
        /// reload ended.
        #[serde(default)]
        audit: Option<ReloadAuditSnapshot>,
        /// Absent from the snapshot of a main process that skipped every frontend
        /// that it had.
        #[serde(default)]
        frontends: ReloadedFrontends,
    },
    Worker(Box<WorkerTaskSnapshot>),
    SetMetricDetail {
        client_token: usize,
        gatherer: DefaultGatherer,
        started_at: ElapsedSnapshot,
        master_configured: MetricDetail,
        master_previous_effective: MetricDetail,
        inline_audit: InlineAuditTargetSnapshot,
        metric_detail_audit: MetricDetailAuditFields,
        /// Absent from the snapshot of a main process that did not keep it.
        #[serde(default)]
        author: Option<ClientIdentity>,
    },
    QueryMetrics {
        client_token: usize,
        gatherer: DefaultGatherer,
        options: QueryMetricsOptions,
        main_process_metrics: BTreeMap<String, FilteredMetrics>,
    },
    LoadState {
        client_token: Option<usize>,
        gatherer: PerEntryGatherer,
        path: String,
        /// Absent from the snapshot of a main process that did not keep it.
        #[serde(default)]
        author: Option<ClientIdentity>,
    },
    Status {
        client_token: usize,
        gatherer: DefaultGatherer,
        worker_infos: HashMap<WorkerId, WorkerInfo>,
    },
    Stop {
        client_token: Option<usize>,
        gatherer: DefaultGatherer,
        hardness: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WorkerTaskSnapshot {
    pub(crate) client_token: usize,
    pub(crate) gatherer: DefaultGatherer,
    pub(crate) started_at: ElapsedSnapshot,
    pub(crate) audit: Option<AuditEntrySnapshot>,
    pub(crate) inline_audit: Option<InlineAuditTargetSnapshot>,
    pub(crate) metric_detail_audit: Option<MetricDetailAuditFields>,
    pub(crate) clear_master_metrics_on_finish: bool,
    pub(crate) rollback: Option<Request>,
    /// Absent from the snapshot of a main process that did not keep it.
    #[serde(default)]
    pub(crate) author: Option<ClientIdentity>,
    /// Absent from the snapshot of a main process that kept its
    /// `Server::rollbacks` for itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rollback_ticket: Option<RollbackTicket>,
    /// Absent from the snapshot of a main process that did not save its state
    /// after a change: the order then counts as one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) runtime_only: bool,
    /// There for an [`UndoTask`] only: what its `silent` holds. A main process that does
    /// not know the field takes the undo for an order whose client left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) undo_on_silent: Option<BTreeSet<(WorkerId, usize)>>,
}

#[cfg(test)]
impl WorkerTaskSnapshot {
    pub(crate) fn started_at(&self) -> ElapsedSnapshot {
        self.started_at
    }
}

impl RequestTaskSnapshot {
    pub(crate) fn is_stop(&self) -> bool {
        matches!(self, Self::Stop { .. })
    }

    pub(crate) fn restore(
        self,
        timing: TaskRestoreTiming,
    ) -> Result<Box<dyn GatheringTask>, TaskSnapshotError> {
        Ok(match self {
            Self::QueryClusters {
                client_token,
                gatherer,
                main_process_response,
            } => Box::new(QueryClustersTask {
                client_token: Token(client_token),
                gatherer,
                main_process_response,
            }),
            Self::CloseSessions {
                client_token,
                gatherer,
                started_at,
                audit,
                author,
            } => Box::new(CloseSessionsTask {
                client_token: Token(client_token),
                author,
                gatherer,
                started_at: match started_at {
                    Some(started_at) => started_at.restore(timing)?,
                    None => timing.now,
                },
                audit: audit.map(AuditEntrySnapshot::restore),
            }),
            Self::LoadStaticConfig {
                gatherer,
                client_token,
                audit,
                frontends,
            } => Box::new(LoadStaticConfigTask {
                gatherer,
                client_token: client_token.map(Token),
                audit: audit.map(|audit| audit.restore(timing)).transpose()?,
                frontends,
                reload: None,
                notify_ready: false,
            }),
            Self::Worker(mut snapshot) if snapshot.undo_on_silent.is_some() => Box::new(UndoTask {
                silent: snapshot.undo_on_silent.take().unwrap_or_default(),
                gatherer: snapshot.gatherer,
                started_at: snapshot.started_at.restore(timing)?,
            }),
            Self::Worker(snapshot) => {
                let WorkerTaskSnapshot {
                    client_token,
                    gatherer,
                    started_at,
                    audit,
                    inline_audit,
                    metric_detail_audit,
                    clear_master_metrics_on_finish,
                    rollback,
                    author,
                    rollback_ticket,
                    runtime_only,
                    undo_on_silent: _,
                } = *snapshot;
                Box::new(WorkerTask {
                    client_token: Token(client_token),
                    author,
                    gatherer,
                    started_at: started_at.restore(timing)?,
                    audit: audit.map(AuditEntrySnapshot::restore),
                    inline_audit: inline_audit.map(InlineAuditTargetSnapshot::restore),
                    metric_detail_audit,
                    clear_master_metrics_on_finish,
                    rollback,
                    rollback_ticket,
                    runtime_only,
                })
            }
            Self::SetMetricDetail {
                client_token,
                gatherer,
                started_at,
                master_configured,
                master_previous_effective,
                inline_audit,
                metric_detail_audit,
                author,
            } => Box::new(SetMetricDetailTask {
                client_token: Token(client_token),
                author,
                gatherer,
                started_at: started_at.restore(timing)?,
                master_configured,
                master_previous_effective,
                inline_audit: inline_audit.restore(),
                metric_detail_audit,
            }),
            Self::QueryMetrics {
                client_token,
                gatherer,
                options,
                main_process_metrics,
            } => Box::new(QueryMetricsTask {
                client_token: Token(client_token),
                gatherer,
                options,
                main_process_metrics: Some(main_process_metrics),
            }),
            Self::LoadState {
                client_token,
                gatherer,
                path,
                author,
            } => Box::new(LoadStateTask {
                client_token: client_token.map(Token),
                author,
                gatherer,
                path,
            }),
            Self::Status {
                client_token,
                gatherer,
                worker_infos,
            } => Box::new(StatusTask {
                client_token: Token(client_token),
                gatherer,
                worker_infos,
            }),
            Self::Stop {
                client_token,
                gatherer,
                hardness,
            } => Box::new(StopTask {
                client_token: client_token.map(Token),
                gatherer,
                hardness,
                exit_check: None,
            }),
        })
    }
}

/// Pair a verb tag with its `config.<verb>` counter key in a single place so
/// the two strings cannot drift. Both must be string literals because the
/// metric drain stores `&'static str` keys.
///
/// Defined at the top of the module so that in-file macros expand before any
/// call site (Rust `macro_rules!` macros are textually scoped — definition
/// must precede use within a module).
macro_rules! audit_verb {
    ($verb:literal) => {
        ($verb, concat!("config.", $verb))
    };
}

/// Render the structured audit log line in the MUX-family layout.
///
/// Expands to a `format!` producing
/// `[session_ulid request_ulid cluster_id|- backend_id|-]\tAUDIT\tCommand(verb=..., actor_uid=..., actor_gid=..., actor_pid=..., actor_comm=..., client_id=..., target=..., result=..., [error_code=..., reason=..., elapsed_ms=..., fanout=..., workers=<ok>/<err>/<expected>,] sozu_version=...)`
/// with ANSI colours when the logger is colour-enabled (empty strings
/// otherwise — see [`sozu_command_lib::logging::ansi_palette`]). Bracketed
/// fields are emitted only when set on [`AuditEntry`] / the caller.
///
/// Bracket layout mirrors `log_context!` (`crates/proto/src/protocol/mux/mod.rs`) so
/// operators can grep `AUDIT` alongside `MUX` / `RUSTLS` / `PIPE` / `TCP`.
/// Uses the `Command(...)` keyword (vs. `Session(...)` in MUX lines) because
/// the payload describes a control-plane command, not a proxy session. The
/// line is self-contained — no `\t >>>` continuation marker since nothing
/// follows the closing paren.
///
/// Every string field — `verb` is a `&'static str` and therefore trusted,
/// but `target`, `cluster_id`, `backend_id`, `actor_comm`, `reason` can
/// originate from attacker-influenced input (cluster IDs from sozu CLI
/// arguments, hostnames from frontend configs, error messages from
/// `state.dispatch`). All of them go through [`sanitize_for_audit`] at render
/// time to neutralise `\n`/`\t`/`\x1b` injection that would otherwise forge a
/// second audit line, and none can add a column to its own:
/// [`sanitize_for_audit_text`] sees to it for `target` and `reason`,
/// [`sanitize_for_audit_kv`] for the others.
macro_rules! audit_log_context {
    ($server:expr, $client:expr, $request_id:expr, $entry:expr, $result:expr) => {{
        use $crate::command::sessions::{
            sanitize_for_audit, sanitize_for_audit_kv, sanitize_for_audit_text,
        };
        let (open, reset, grey, gray, white) = ::sozu_command_lib::logging::ansi_palette();
        // The bracket comes before the columns: a `verb=` in an id would be the
        // first one of the line.
        let cluster_id = $entry.cluster_id.as_deref().map(sanitize_for_audit_kv);
        let backend_id = $entry.backend_id.as_deref().map(sanitize_for_audit_kv);
        let log_ctx = ::sozu_command_lib::logging::LogContext {
            session_id: $client.session_ulid,
            request_id: Some(*$request_id),
            cluster_id: cluster_id.as_deref(),
            backend_id: backend_id.as_deref(),
        };
        let mut extras = String::new();
        if let Some(code) = $entry.extras.error_code {
            extras.push_str(&format!(
                ", {gray}error_code{reset}={white}{code}{reset}",
                gray = gray,
                reset = reset,
                white = white,
                code = code,
            ));
        }
        if let Some(reason) = $entry.extras.reason.as_deref() {
            let sanitized = sanitize_for_audit_text(reason);
            let truncated = if sanitized.chars().count() > AUDIT_REASON_MAX_CHARS {
                let cut: String = sanitized.chars().take(AUDIT_REASON_MAX_CHARS).collect();
                format!("{cut}…")
            } else {
                sanitized
            };
            extras.push_str(&format!(
                ", {gray}reason{reset}={white}{reason}{reset}",
                gray = gray,
                reset = reset,
                white = white,
                reason = truncated,
            ));
        }
        if let Some(elapsed) = $entry.extras.elapsed_ms {
            extras.push_str(&format!(
                ", {gray}elapsed_ms{reset}={white}{elapsed}{reset}",
                gray = gray,
                reset = reset,
                white = white,
                elapsed = elapsed,
            ));
        }
        if let Some(fanout) = $entry.extras.fanout {
            extras.push_str(&format!(
                ", {gray}fanout{reset}={white}{status}{reset}, {gray}workers{reset}={white}{ok}/{err}/{expected}{reset}",
                gray = gray,
                reset = reset,
                white = white,
                status = fanout.status,
                ok = fanout.workers_ok,
                err = fanout.workers_err,
                expected = fanout.workers_expected,
            ));
        }
        if let Some(hash) = $entry.extras.request_sha256.as_deref() {
            extras.push_str(&format!(
                ", {gray}request_sha256{reset}={white}{hash}{reset}",
                gray = gray,
                reset = reset,
                white = white,
                hash = hash,
            ));
        }
        if let Some(lease_id) = $entry.extras.metric_detail_lease_id.as_deref() {
            let sanitized = sanitize_for_audit_kv(lease_id);
            let truncated = if sanitized.chars().count() > AUDIT_LEASE_ID_MAX_CHARS {
                let cut: String = sanitized.chars().take(AUDIT_LEASE_ID_MAX_CHARS).collect();
                format!("{cut}…")
            } else {
                sanitized
            };
            extras.push_str(&format!(
                ", {gray}lease_id{reset}={white}{value}{reset}",
                gray = gray,
                reset = reset,
                white = white,
                value = truncated,
            ));
        }
        if let Some(detail_reason) = $entry.extras.metric_detail_reason.as_deref() {
            let sanitized = sanitize_for_audit_kv(detail_reason);
            let truncated = if sanitized.chars().count() > AUDIT_REASON_MAX_CHARS {
                let cut: String = sanitized.chars().take(AUDIT_REASON_MAX_CHARS).collect();
                format!("{cut}…")
            } else {
                sanitized
            };
            extras.push_str(&format!(
                ", {gray}metric_detail_reason{reset}={white}{value}{reset}",
                gray = gray,
                reset = reset,
                white = white,
                value = truncated,
            ));
        }
        if let Some(weighted_clusters) = $entry.extras.weighted_clusters.as_deref() {
            extras.push_str(&format!(
                ", {gray}weighted_clusters{reset}={white}{value}{reset}",
                gray = gray,
                reset = reset,
                white = white,
                value = sanitize_for_audit_kv(weighted_clusters),
            ));
        }
        let now_ts = rfc3339_utc(std::time::SystemTime::now());
        let connect_ts = $client.connect_ts_display();
        format!(
            "{gray}{ctx}{reset}\t{open}AUDIT{reset}\t{grey}Command{reset}({gray}ts{reset}={white}{ts}{reset}, {gray}verb{reset}={white}{verb}{reset}, {gray}actor_uid{reset}={white}{actor_uid}{reset}, {gray}actor_gid{reset}={white}{actor_gid}{reset}, {gray}actor_pid{reset}={white}{actor_pid}{reset}, {gray}actor_role{reset}={white}{actor_role}{reset}, {gray}actor_user{reset}={white}{actor_user}{reset}, {gray}actor_comm{reset}={white}{actor_comm}{reset}, {gray}client_id{reset}={white}{client_id}{reset}, {gray}connect_ts{reset}={white}{connect_ts}{reset}, {gray}socket{reset}={white}{socket_path}{reset}, {gray}target{reset}={white}{target}{reset}, {gray}result{reset}={white}{result}{reset}{extras}, {gray}sozu_version{reset}={white}{sozu_version}{reset}, {gray}build_git_sha{reset}={white}{build_git_sha}{reset}, {gray}boot_generation{reset}={white}{boot_generation}{reset})",
            open = open,
            reset = reset,
            grey = grey,
            gray = gray,
            white = white,
            ctx = log_ctx,
            ts = now_ts,
            verb = $entry.verb,
            actor_uid = $client.actor_uid_display(),
            actor_gid = $client.actor_gid_display(),
            actor_pid = $client.actor_pid_display(),
            actor_role = actor_role($client.actor_uid),
            actor_user = $client.actor_user_display(),
            actor_comm = $client.actor_comm_display(),
            client_id = $client.id,
            connect_ts = connect_ts,
            socket_path = sanitize_for_audit(&$client.socket_path),
            target = sanitize_for_audit_text(&$entry.target),
            result = $result,
            extras = extras,
            sozu_version = SOZU_VERSION,
            build_git_sha = SOZU_BUILD_GIT_SHA,
            boot_generation = $server.boot_generation,
        )
    }};
}

/// Fail-closed response used when `PROTECTED_HEALTH_CHECK_PUBLIC` disables the
/// public verb. Static: it never echoes a header name or value.
pub(crate) const PROTECTED_HEALTH_CHECK_REFUSAL: &str =
    "SetProtectedHealthCheck is disabled in this main process; nothing was applied or kept";

/// Operator-issued verbs that change cluster / listener / certificate
/// state, the saved state file, or the master/worker fleet topology.
/// `true` here brackets the dispatch with `RELOADING=1` / `READY=1`
/// systemd notifications so unit-state-watching tooling can serialise
/// against the change. Read-only verbs (Status / List* / Query* /
/// CountRequests / SubscribeEvents / QueryMaxConnectionsPerIp) return
/// `false` because they're dashboard polls, not transitions.
///
/// `SetMetricDetail` is deliberately excluded: it is a runtime
/// observability knob, not a state transition, and the `sozu top` TUI
/// renews its lease every `ttl/2` seconds (≈ 30 s by default). Including
/// it in this set would flap the systemd unit through `reloading`
/// every renewal for the whole TUI session lifetime. The audit trail
/// for the verb still flows through the special-case inline emission
/// (`EventKind::MetricDetailChanged`, proto tag 30) so SOC visibility
/// is preserved without flapping the unit state.
///
/// `CloseSessions` is excluded too: it closes live sessions and changes
/// neither the configuration nor the fleet.
pub(crate) fn is_mutating_verb(req: &RequestType) -> bool {
    matches!(
        req,
        RequestType::SaveState(_)
            | RequestType::LoadState(_)
            | RequestType::ReloadConfiguration(_)
            | RequestType::UpgradeMain(_)
            | RequestType::UpgradeWorker(_)
            | RequestType::AddCluster(_)
            | RequestType::AddClusterWithRequestLatency(_)
            | RequestType::ActivateListener(_)
            | RequestType::AddBackend(_)
            | RequestType::AddUnixBackend(_)
            | RequestType::AddCertificate(_)
            | RequestType::AddHttpFrontend(_)
            | RequestType::AddHttpFrontendWithHeaderPredicates(_)
            | RequestType::AddHttpsFrontendWithHeaderPredicates(_)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(_)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(_)
            | RequestType::AddHttpFrontendWithSilentClose(_)
            | RequestType::AddHttpFrontendWithAnswer(_)
            | RequestType::AddHttpFrontendWithPriority(_)
            | RequestType::AddHttpFrontendWithExtendedRedirect(_)
            | RequestType::AddHttpFrontendWithWeightedClusters(_)
            | RequestType::AddHttpListener(_)
            | RequestType::AddHttpsFrontend(_)
            | RequestType::AddHttpsFrontendWithSilentClose(_)
            | RequestType::AddHttpsFrontendWithAnswer(_)
            | RequestType::AddHttpsFrontendWithPriority(_)
            | RequestType::AddHttpsFrontendWithExtendedRedirect(_)
            | RequestType::AddHttpsFrontendWithWeightedClusters(_)
            | RequestType::AddHttpsListener(_)
            | RequestType::AddHttpsListenerWithClientAuth(_)
            | RequestType::AddTcpFrontend(_)
            | RequestType::AddTcpListener(_)
            | RequestType::AddUdpFrontend(_)
            | RequestType::AddUdpListener(_)
            | RequestType::ConfigureMetrics(_)
            | RequestType::DeactivateListener(_)
            | RequestType::RemoveBackend(_)
            | RequestType::RemoveCertificate(_)
            | RequestType::RemoveCluster(_)
            | RequestType::RemoveHttpFrontend(_)
            | RequestType::RemoveHttpsFrontend(_)
            | RequestType::RemoveListener(_)
            | RequestType::RemoveTcpFrontend(_)
            | RequestType::RemoveUdpFrontend(_)
            | RequestType::ReplaceCertificate(_)
            | RequestType::ReplaceHttpFrontend(_)
            | RequestType::ReplaceHttpFrontendWithWeightedClusters(_)
            | RequestType::ReplaceHttpsFrontend(_)
            | RequestType::ReplaceHttpsFrontendWithWeightedClusters(_)
            | RequestType::UpdateHttpListener(_)
            | RequestType::UpdateHttpsListener(_)
            | RequestType::UpdateHttpsListenerWithClientAuth(_)
            | RequestType::UpdateTcpListener(_)
            | RequestType::UpdateUdpListener(_)
            | RequestType::SetHealthCheck(_)
            | RequestType::RemoveHealthCheck(_)
            | RequestType::SoftStop(_)
            | RequestType::HardStop(_)
            | RequestType::Logging(_)
            | RequestType::SetMaxConnectionsPerIp(_)
            | RequestType::SetMaxConnectionsPerSubnet(_)
            | RequestType::SetMaxConnectionAttempts(_)
    )
}

impl Server {
    pub(crate) fn handle_client_request(
        &mut self,
        client: &mut ClientSession,
        request: Request,
    ) -> ClientRequestOutcome {
        let request_type = match request.request_type {
            Some(req) => req,
            // What an order that this version does not know decodes to, too.
            None => {
                error!("empty request sent by client {:?}", client);
                client.finish_failure("The request holds no order that this version of Sōzu knows");
                return ClientRequestOutcome::Continue;
            }
        };
        // Optional UID allowlist. `None` preserves the historical
        // behaviour (same-UID local process can do anything).
        // When set, requests from UIDs outside the list are rejected
        // before dispatch — both read and write — and `refuse_uid` leaves
        // the rejection in the audit trail.
        if let Some(allowed) = self.config.command_allowed_uids.as_ref() {
            let permitted = client.actor_uid.is_some_and(|u| allowed.contains(&u));
            if !permitted {
                warn!(
                    "rejecting command-socket request from non-allowlisted UID: actor_uid={} allowed={:?} verb={}",
                    client.actor_uid_display(),
                    allowed,
                    format_request_type(&request_type)
                );
                refuse_uid(self, client, &request_type);
                return ClientRequestOutcome::Continue;
            }
        }

        if matches!(request_type, RequestType::UpgradeMain(_)) {
            return ClientRequestOutcome::UpgradeMain;
        }

        // A worker can have exited while the loop slept: an order is not refused
        // for an exit that can be proven now.
        self.observe_unconfirmed_stopped_workers();
        // Reject changes to state owned by an in-flight operation before dispatch.
        if super::protected::refuse_while_busy(self, client, &request_type) {
            return ClientRequestOutcome::Continue;
        }

        // A path in a request is opened by the main process, with its own
        // rights. A peer that holds them (root, or the user Sōzu runs as)
        // names any path; any other peer the socket mode admits names only
        // what `confine` (`crates/bin/src/command/paths.rs`) lets it name, or it
        // would borrow those rights. Decided before the systemd bracket below
        // so that a refusal opens no reload window.
        let peer = super::paths::Peer::of(client.actor_uid, &client.socket_path);
        let (request_type, opened_state) =
            match super::paths::confine(&self.config, peer, request_type) {
                Ok(confined) => (confined.request, confined.opened),
                Err(refusal) => {
                    refuse_path(self, client, &refusal);
                    return ClientRequestOutcome::Continue;
                }
            };
        // INVARIANT: only a `LoadState` hands an opened file over, and only
        // for a peer that does not hold the rights of the main process: any
        // other verb opens the path it carries, or carries none.
        debug_assert!(
            opened_state.is_none() || matches!(request_type, RequestType::LoadState(_)),
            "an opened state file belongs to a LoadState and to nothing else"
        );
        debug_assert!(
            opened_state.is_none() || !peer.holds_main_rights(),
            "a peer that holds the rights of the main process is never confined"
        );

        // #228: bracket every operator-issued command with
        // `RELOADING=1` / `READY=1`. Mutating verbs (LoadState,
        // ReloadConfiguration, AddCluster / Backend / Certificate /
        // Frontend / Listener, Remove*, Replace*, Update*,
        // SetHealthCheck, SetMaxConnectionsPerIp, UpgradeMain,
        // UpgradeWorker) move the master through a brief reload
        // window where downstream tooling watching the unit state
        // can serialise against in-flight changes. Read-only verbs
        // (Status, ListWorkers, ListListeners, ListFrontends,
        // QueryClusters*, QueryMetrics, QueryCertificates*,
        // CountRequests, QueryHealthChecks, SubscribeEvents,
        // QueryMaxConnectionsPerIp) skip the bracketing — those are
        // dashboard polls, not state transitions.
        //
        // Helper is a no-op when `$NOTIFY_SOCKET` is unset, so the
        // cost is one env-var lookup per command in non-systemd
        // deployments.
        let mutating = is_mutating_verb(&request_type);
        // INVARIANT: the systemd bracket is symmetric. `mutating` is the
        // sole gate for BOTH the RELOADING=1 (entry) and READY=1 (exit)
        // notifications below, so it must be captured exactly once into this
        // local and reused — never recomputed against a moved/mutated verb —
        // otherwise a verb that opened the reload window could skip closing
        // it (leaving the unit stuck in `reloading`) or vice versa.
        debug_assert_eq!(
            mutating,
            is_mutating_verb(&request_type),
            "is_mutating_verb must be a pure function of the verb (RELOADING/READY bracket gate)"
        );
        // INVARIANT: read-only verbs are never bracketed. The pure dashboard
        // polls (Status / Query* / List* / Count) are dispatched WITHOUT
        // touching `ConfigState` or the fleet, so flapping the systemd unit
        // through `reloading` for them would be a correctness bug for any
        // unit-state-watching tooling. SetMetricDetail is also excluded by
        // design (runtime lease, not a transition — see the doc on the fn).
        debug_assert!(
            !mutating
                || !matches!(
                    request_type,
                    RequestType::Status(_)
                        | RequestType::ListWorkers(_)
                        | RequestType::ListFrontends(_)
                        | RequestType::ListListeners(_)
                        | RequestType::QueryClustersHashes(_)
                        | RequestType::QueryClustersByDomain(_)
                        | RequestType::QueryClusterById(_)
                        | RequestType::QueryCertificatesFromWorkers(_)
                        | RequestType::QueryCertificatesFromTheState(_)
                        | RequestType::QueryMetrics(_)
                        | RequestType::QueryHealthChecks(_)
                        | RequestType::CountRequests(_)
                        | RequestType::SubscribeEvents(_)
                        | RequestType::QueryMaxConnectionsPerIp(_)
                        | RequestType::QueryMaxConnectionsPerSubnet(_)
                        | RequestType::SetMetricDetail(_)
                ),
            "read-only / non-transition verbs must not open the systemd reload window"
        );
        if mutating && let Err(e) = sd_notify::notify(sd_notify::STATE_RELOADING) {
            warn!("could not notify systemd RELOADING=1: {}", e);
        }

        // A configuration reload answers, and closes its systemd window, when
        // its protected header changes are decided, not when it is dispatched.
        let mut ready_deferred = false;

        match request_type {
            RequestType::SaveState(path) => save_state(self, client, &path),
            RequestType::LoadState(path) => {
                load_state_from(self, Some(client), &path, opened_state)
            }
            RequestType::ListWorkers(_) => list_workers(self, client),
            RequestType::ListFrontends(inner) => list_frontend_command(self, client, inner),
            RequestType::ListListeners(_) => list_listeners(self, client),
            RequestType::UpgradeMain(_) => unreachable!("handled before Server dispatch"),
            RequestType::UpgradeWorker(worker_id) => upgrade_worker(self, client, worker_id),
            RequestType::SubscribeEvents(_) => subscribe_client_to_events(self, client),
            RequestType::ReloadConfiguration(path) => {
                ready_deferred = load_static_config(self, Some(client), Some(&path));
            }
            RequestType::Status(_) => status(self, client),
            RequestType::AddCluster(_)
            | RequestType::AddClusterWithRequestLatency(_)
            | RequestType::ActivateListener(_)
            | RequestType::AddBackend(_)
            | RequestType::AddUnixBackend(_)
            | RequestType::AddCertificate(_)
            | RequestType::AddHttpFrontend(_)
            | RequestType::AddHttpFrontendWithHeaderPredicates(_)
            | RequestType::AddHttpsFrontendWithHeaderPredicates(_)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(_)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(_)
            | RequestType::AddHttpFrontendWithSilentClose(_)
            | RequestType::AddHttpFrontendWithAnswer(_)
            | RequestType::AddHttpFrontendWithPriority(_)
            | RequestType::AddHttpFrontendWithExtendedRedirect(_)
            | RequestType::AddHttpFrontendWithWeightedClusters(_)
            | RequestType::AddHttpListener(_)
            | RequestType::AddHttpsFrontend(_)
            | RequestType::AddHttpsFrontendWithSilentClose(_)
            | RequestType::AddHttpsFrontendWithAnswer(_)
            | RequestType::AddHttpsFrontendWithPriority(_)
            | RequestType::AddHttpsFrontendWithExtendedRedirect(_)
            | RequestType::AddHttpsFrontendWithWeightedClusters(_)
            | RequestType::AddHttpsListener(_)
            | RequestType::AddHttpsListenerWithClientAuth(_)
            | RequestType::AddTcpFrontend(_)
            | RequestType::AddTcpListener(_)
            | RequestType::AddUdpFrontend(_)
            | RequestType::AddUdpListener(_)
            | RequestType::ConfigureMetrics(_)
            | RequestType::DeactivateListener(_)
            | RequestType::RemoveBackend(_)
            | RequestType::RemoveCertificate(_)
            | RequestType::RemoveCluster(_)
            | RequestType::RemoveHttpFrontend(_)
            | RequestType::RemoveHttpsFrontend(_)
            | RequestType::RemoveListener(_)
            | RequestType::RemoveTcpFrontend(_)
            | RequestType::RemoveUdpFrontend(_)
            | RequestType::ReplaceCertificate(_)
            | RequestType::ReplaceHttpFrontend(_)
            | RequestType::ReplaceHttpFrontendWithWeightedClusters(_)
            | RequestType::ReplaceHttpsFrontend(_)
            | RequestType::ReplaceHttpsFrontendWithWeightedClusters(_)
            | RequestType::UpdateHttpListener(_)
            | RequestType::UpdateHttpsListener(_)
            | RequestType::UpdateHttpsListenerWithClientAuth(_)
            | RequestType::UpdateTcpListener(_)
            | RequestType::UpdateUdpListener(_)
            | RequestType::SetHealthCheck(_)
            | RequestType::RemoveHealthCheck(_) => {
                worker_request(self, client, request_type);
            }
            RequestType::QueryClustersHashes(_)
            | RequestType::QueryClustersByDomain(_)
            | RequestType::QueryCertificatesFromWorkers(_)
            | RequestType::QueryClusterById(_) => {
                query_clusters(self, client, request_type);
            }
            RequestType::QueryMetrics(inner) => query_metrics(self, client, inner),
            RequestType::SoftStop(_) => stop(self, client, false),
            RequestType::HardStop(_) => stop(self, client, true),
            RequestType::Logging(logging_filter) => set_logging_level(self, client, logging_filter),
            RequestType::QueryCertificatesFromTheState(filters) => {
                query_certificates_from_main(self, client, filters)
            }
            RequestType::CountRequests(_) => count_requests(self, client),
            RequestType::QueryHealthChecks(query) => list_health_checks(self, client, query),
            // INVARIANT: `PROTECTED_HEALTH_CHECK_PUBLIC` is the one gate for
            // this verb and the capability query. While it is true the order
            // enters the acknowledged path (`protected.rs`): it is validated
            // before any mutation and succeeds only once every worker
            // acknowledged it. Were it false, the order would be refused and
            // dropped unread, with no `ConfigState` dispatch, journal,
            // counter, worker scatter, encode or clone of the value carriers.
            RequestType::SetProtectedHealthCheck(order) => {
                if super::protected::PROTECTED_HEALTH_CHECK_PUBLIC {
                    super::protected::begin_protected_health_check(self, client, order);
                } else {
                    client.finish_failure(PROTECTED_HEALTH_CHECK_REFUSAL);
                }
            }
            // The read-only capability query is gated by the very constant
            // that gates the order: it is positive only when every worker
            // acknowledged it, and it changes nothing. Were the constant
            // false, both verbs would answer alike and no worker be asked.
            RequestType::QueryProtectedHealthCheckSupport(_) => {
                if super::protected::PROTECTED_HEALTH_CHECK_PUBLIC {
                    super::protected::begin_capability_query(self, client);
                } else {
                    client.finish_failure(PROTECTED_HEALTH_CHECK_REFUSAL);
                }
            }
            RequestType::ProtectedHealthCheckOrder(_) => {
                super::protected::refuse_internal_verb(client);
            }

            RequestType::LaunchWorker(_) => {
                client.finish_failure("LaunchWorker is not implemented");
            }
            RequestType::ReturnListenSockets(_) => {
                client.finish_failure("ReturnListenSockets is an internal worker upgrade request");
            }
            RequestType::ListenerHandoff(_) => {
                client.finish_failure("ListenerHandoff is an internal worker upgrade request");
            }
            // Per-(cluster, source-IP) connection-limit runtime hooks. Both
            // the setter and the query are pure worker-side operations
            // (the live counter lives in `SessionManager`, not in the
            // master's `ConfigState`), so we hand them off to the
            // generic worker fan-out path.
            RequestType::SetMaxConnectionsPerIp(_)
            | RequestType::QueryMaxConnectionsPerIp(_)
            // The per-(cluster, source-SUBNET) twin. Same reasoning: the
            // live counter and the prefixes both live in `SessionManager`,
            // not in the master's `ConfigState`.
            | RequestType::SetMaxConnectionsPerSubnet(_)
            | RequestType::QueryMaxConnectionsPerSubnet(_)
            // The global backend connection attempt budget lives in each
            // worker's `SessionManager` too.
            | RequestType::SetMaxConnectionAttempts(_) => {
                worker_request(self, client, request_type);
            }
            // `sozu top`'s runtime cardinality lease verb. Each worker maintains
            // its own lease table and recomputes the effective `MetricDetail` as
            // `max(configured, max(active leases))`. The master fans the verb out
            // through a dedicated dispatcher that synthesises the aggregate
            // `MetricDetailStatus` reply, captures the master's own
            // configured/effective view, and emits the attempt-time + completion
            // audit rows alongside the per-worker fan-out.
            RequestType::SetMetricDetail(req) => {
                set_metric_detail_request(self, client, req);
            }
            RequestType::CloseSessions(request) => close_sessions(self, client, request),
        }

        if mutating && !ready_deferred {
            notify_ready();
        }
        ClientRequestOutcome::Continue
    }

    /// get infos from the state of the main process
    fn query_main(&self, request: RequestType) -> Option<ResponseContent> {
        match request {
            RequestType::QueryClusterById(cluster_id) => Some(
                ContentType::Clusters(ClusterInformations {
                    vec: self
                        .state
                        .cluster_state_with_certificates(&cluster_id)
                        .into_iter()
                        .collect(),
                })
                .into(),
            ),
            RequestType::QueryClustersByDomain(domain) => {
                let cluster_ids = self
                    .state
                    .get_cluster_ids_by_domain(domain.hostname, domain.path);
                let vec: Vec<_> = cluster_ids
                    .iter()
                    .filter_map(|cluster_id| self.state.cluster_state(cluster_id))
                    .collect();
                // INVARIANT: `filter_map` can only drop entries, so the
                // resolved cluster-info vec never exceeds the matched id set.
                // A larger vec would mean we synthesised a cluster the domain
                // index never resolved.
                debug_assert!(
                    vec.len() <= cluster_ids.len(),
                    "QueryClustersByDomain result must not exceed the matched cluster-id set"
                );
                Some(ContentType::Clusters(ClusterInformations { vec }).into())
            }
            RequestType::QueryClustersHashes(_) => Some(
                ContentType::ClusterHashes(ClusterHashes {
                    map: self
                        .state
                        .hash_state()
                        .into_iter()
                        .map(|(cluster_id, hash)| (cluster_id.to_string(), hash))
                        .collect(),
                })
                .into(),
            ),
            RequestType::ListFrontends(filters) => {
                Some(ContentType::FrontendList(self.state.list_frontends(filters)).into())
            }
            _ => None,
        }
    }
}

//===============================================
// non-scattered commands

pub fn query_certificates_from_main(
    server: &mut Server,
    client: &mut ClientSession,
    mut filters: QueryCertificatesFilters,
) {
    debug!(
        "querying certificates in the state with filters {:?}",
        filters
    );

    // sozu#1383: `--domain` asks "which certificate would Sōzu present for
    // this host?", so it is resolved through the same SNI trie the resolver
    // uses rather than by exact SAN equality. `take` leaves `filters.domain`
    // at `None` so the fall-through below cannot reach the exact-equality arm
    // of `ConfigState::get_certificates` with a domain still set.
    let certs = match filters.domain.take() {
        Some(domain) => certificates_serving_domain(&server.state, &domain),
        None => server.state.get_certificates(filters),
    };
    let by_address = certificates_by_address(&server.state, &certs);

    client.finish_ok_with_content(
        ContentType::CertificatesWithFingerprints(CertificatesWithFingerprints {
            certs,
            by_address,
        })
        .into(),
        "Successfully queried certificates from the state of main process",
    );
}

/// The names of the certificates of `certs`, by address of the HTTPS listeners
/// that hold them. `certs` has one entry per certificate, and says neither
/// where it is loaded nor that two listeners share it.
fn certificates_by_address(
    state: &ConfigState,
    certs: &BTreeMap<String, CertificateAndKey>,
) -> Vec<CertificatesByAddress> {
    let mut listeners: Vec<_> = state.certificates.iter().collect();
    listeners.sort_by_key(|(address, _)| **address);

    let by_address: Vec<CertificatesByAddress> = listeners
        .into_iter()
        .filter_map(|(address, certificates)| {
            let mut certificate_summaries = Vec::new();
            for (fingerprint, certificate) in certificates {
                let fingerprint = fingerprint.to_string();
                if !certs.contains_key(&fingerprint) {
                    continue;
                }
                if certificate.names.is_empty() {
                    certificate_summaries.push(CertificateSummary {
                        domain: "<unknown>".to_owned(),
                        fingerprint,
                    });
                    continue;
                }
                for name in &certificate.names {
                    certificate_summaries.push(CertificateSummary {
                        domain: name.to_owned(),
                        fingerprint: fingerprint.to_owned(),
                    });
                }
            }
            certificate_summaries.sort_by(|left, right| {
                (&left.domain, &left.fingerprint).cmp(&(&right.domain, &right.fingerprint))
            });
            (!certificate_summaries.is_empty()).then(|| CertificatesByAddress {
                address: (*address).into(),
                certificate_summaries,
            })
        })
        .collect();
    debug_assert_eq!(
        by_address
            .iter()
            .flat_map(|listener| &listener.certificate_summaries)
            .map(|summary| summary.fingerprint.as_str())
            .collect::<BTreeSet<_>>()
            .len(),
        certs.len(),
        "every certificate of the answer is on one listener at least"
    );
    by_address
}

/// Which certificate would Sōzu present for `domain`, on each HTTPS listener
/// that has one — the question `sozu certificate list --domain <host>` reads
/// as, answered against the main process's own `ConfigState`.
///
/// `ConfigState::get_certificates` filters `--domain` with `Vec::contains`,
/// i.e. exact SAN equality, while the certificate that actually serves a
/// handshake is chosen by `CertificateResolver::domain_lookup`
/// (`crates/proto/src/tls.rs`) — a [`TrieNode`] lookup resolving `*.` wildcard and
/// regex labels. The two disagreed for every certificate not bound by an
/// exact name, so `--domain foo.example.com` reported nothing while TLS for
/// that host succeeded on a `*.example.com` certificate (sozu#1383).
///
/// The fix lives here rather than in `ConfigState` because `TrieNode` is in
/// `sozu-lib`, which already depends on `sozu-command-lib`: the reverse edge
/// is a cargo cycle, moving the trie into `crates/command/` would grow a `regex`
/// production dependency it does not have, and reimplementing the match there
/// would duplicate hostname matching and drift from the resolver — which is
/// this bug. `crates/bin/` already depends on both crates, and this is the only
/// `--domain` consumer of `get_certificates`.
///
/// Three properties are deliberate:
///
/// - **One trie per listener address, unioned.** `ConfigState::certificates`
///   is keyed by listener and each worker listener owns its own resolver, so
///   a single global trie would silently drop a second listener's certificate
///   for the same name: `TrieNode::insert` answers
///   `InsertResult::Existing` and keeps the incumbent.
/// - **Both sides are ASCII-lowercased.** Name derivation does not otherwise
///   drift — `ConfigState::add_certificate` resolves the SAN/CN set exactly as
///   `CertifiedKeyWrapper::try_from` does — but the resolver lowercases that
///   set and `ConfigState` does not, so the query and the stored names are
///   folded here instead. `crates/proto/src/https.rs`'s `query_certificate_for_domain`
///   folds the query the same way.
/// - **At most one certificate per listener**, because a trie lookup resolves
///   to one entry. The exact-equality filter could answer with several, so a
///   `--domain` query returns fewer certificates than it used to whenever more
///   than one carried the requested name verbatim; see `doc/configure_cli.md`.
fn certificates_serving_domain(
    state: &ConfigState,
    domain: &str,
) -> BTreeMap<String, CertificateAndKey> {
    let queried = domain.to_ascii_lowercase();
    let mut serving = BTreeMap::new();

    for address in state.certificates.keys() {
        let mut domains: TrieNode<Fingerprint> = TrieNode::root();

        // `domain_insert` keeps the incumbent on a collision. Insert the
        // worker's winner first: highest effective expiration, then latest
        // insertion ordinal for an equal-expiration tie. A malformed legacy
        // certificate is skipped because no worker resolver can serve it.
        let mut certificates: Vec<_> = state
            .ordered_certificate_entries(*address)
            .into_iter()
            .filter_map(|(fingerprint, certificate, metadata)| {
                // Parse first even when an explicit override exists. The
                // worker cannot load malformed certificate material, so an
                // override must never make an unservable legacy entry appear
                // in the main-process answer.
                let pem = parse_pem(certificate.certificate.as_bytes()).ok()?;
                let x509 = parse_x509(&pem.contents).ok()?;
                let expiration = metadata
                    .expired_at
                    .unwrap_or_else(|| x509.validity().not_after.timestamp());
                Some((
                    fingerprint,
                    certificate,
                    metadata.insertion_order,
                    expiration,
                ))
            })
            .collect();
        certificates.sort_by(|left, right| {
            right
                .3
                .cmp(&left.3)
                .then_with(|| right.2.cmp(&left.2))
                .then_with(|| left.0.cmp(&right.0))
        });

        for (fingerprint, certificate, _, _) in certificates {
            for name in &certificate.names {
                // `CertificateResolver::add_certificate` bounds every name the
                // same way, because the trie recurses once per label, and
                // refuses a certificate carrying a name the trie cannot host.
                // `ConfigState` enforces neither, so a name a saved state file
                // carried past it is skipped here rather than indexed: no
                // handshake can reach it either. A name the trie refuses
                // outright makes `domain_insert` a no-op, which is the same
                // outcome.
                if name.len() > MAX_HOSTNAME_LENGTH {
                    continue;
                }
                domains.domain_insert(
                    name.to_ascii_lowercase().into_bytes(),
                    fingerprint.to_owned(),
                );
            }
        }

        if let Some((_, fingerprint)) = domains.domain_lookup(queried.as_bytes(), true)
            && let Some(certificate) = state
                .certificates
                .get(address)
                .and_then(|certificates| certificates.get(fingerprint))
        {
            serving.insert(fingerprint.to_string(), certificate.to_owned());
        }
    }

    serving
}

fn list_health_checks(server: &mut Server, client: &mut ClientSession, query: QueryHealthChecks) {
    let health_checks = server.state.list_health_checks(query.cluster_id.as_deref());
    client.finish_ok_with_content(
        ContentType::HealthChecksList(health_checks).into(),
        "Successfully listed health check configurations",
    );
}

/// return how many requests were received by Sōzu since startup
fn count_requests(server: &mut Server, client: &mut ClientSession) {
    let request_counts = server.state.get_request_counts();

    client.finish_ok_with_content(
        ContentType::RequestCounts(request_counts).into(),
        "Successfully counted requests received by the state",
    );
}

pub fn list_frontend_command(
    server: &mut Server,
    client: &mut ClientSession,
    filters: FrontendFilters,
) {
    match server.query_main(RequestType::ListFrontends(filters)) {
        Some(response) => client.finish_ok_with_content(response, "Successfully listed frontends"),
        None => client.finish_failure("main process could not list frontends"),
    }
}

/// Answer an actor that `command_allowed_uids` does not list, and leave the
/// attempt in the audit trail. Nothing was read or changed for it.
///
/// The counter counts every refusal, but `RefusalLedger`
/// (`crates/bin/src/command/refusals.rs`) decides which ones write a line.
fn refuse_uid(server: &mut Server, client: &mut ClientSession, request_type: &RequestType) {
    let (verb, counter) = audit_verb!("request_refused");
    let now = server.now();
    let told = server
        .refusals
        .refuse(client.actor_uid, std::mem::discriminant(request_type), now);
    match told {
        Some(refusals) => {
            let order = format_request_type(request_type);
            let target = format!("request:{order} refusals:{refusals}");
            let mut entry = AuditEntry::without_event((verb, counter), target);
            entry.extras.error_code = Some(AuditErrorCode::UidNotPermitted);
            audit_emit(server, client, entry, AuditResult::Err);
        }
        None => count!(counter, 1),
    }
    client.finish_failure(format!(
        "unauthorized: actor UID {} not in command_allowed_uids",
        client.actor_uid_display()
    ));
}

/// Answer a client that named a path it may not make the main process open,
/// and leave the attempt in the audit trail under the verb it was made with.
/// Nothing was read, created or written for it.
fn refuse_path(
    server: &mut Server,
    client: &mut ClientSession,
    refusal: &super::paths::PathRefusal,
) {
    use super::paths::PathVerb;

    let (kind, (verb, counter), target) = match refusal.verb {
        PathVerb::SaveState => (
            EventKind::StateSaved,
            audit_verb!("state_saved"),
            format!("file:{}", refusal.path),
        ),
        PathVerb::LoadState => (
            EventKind::StateLoaded,
            audit_verb!("state_loaded"),
            format!("file:{}", refusal.path),
        ),
        PathVerb::ReloadConfiguration => (
            EventKind::ConfigurationReloaded,
            audit_verb!("configuration_reloaded"),
            format!("config:{}", refusal.path),
        ),
    };
    audit_emit_inline(
        server,
        client,
        kind,
        verb,
        counter,
        target,
        AuditResult::Err,
        AuditExtras {
            error_code: Some(AuditErrorCode::PathNotPermitted),
            ..Default::default()
        },
    );
    client.finish_failure(refusal.to_string());
}

fn list_workers(server: &mut Server, client: &mut ClientSession) {
    let vec = server
        .workers
        .values()
        .map(|worker| WorkerInfo {
            id: worker.id,
            pid: worker.pid,
            run_state: worker.run_state as i32,
        })
        .collect();

    debug!("workers: {:?}", vec);
    let missing = Some(server.missing_workers());
    client.finish_ok_with_content(
        ContentType::Workers(WorkerInfos { vec, missing }).into(),
        "Successfully listed workers",
    );
}

fn list_listeners(server: &mut Server, client: &mut ClientSession) {
    let vec = server.state.list_listeners();
    client.finish_ok_with_content(
        ContentType::ListenersList(vec).into(),
        "Successfully listed listeners",
    );
}

fn save_state(server: &mut Server, client: &mut ClientSession, path: &str) {
    let mut path = PathBuf::from(path);
    if path.is_relative() {
        match std::env::current_dir() {
            Ok(cwd) => path = cwd.join(path),
            Err(error) => {
                let (verb, counter) = audit_verb!("state_saved");
                audit_emit_inline(
                    server,
                    client,
                    EventKind::StateSaved,
                    verb,
                    counter,
                    format!("file:{}", path.display()),
                    AuditResult::Err,
                    AuditExtras {
                        error_code: Some(AuditErrorCode::IoError),
                        ..Default::default()
                    },
                );
                client.finish_failure(format!("Cannot get Sōzu working directory: {error}",));
                return;
            }
        }
    }

    debug!("saving state to file {}", &path.display());
    match write_state_file(&server.state, &path) {
        Ok(count) => {
            server.note_state_file(&path, true);
            let (verb, counter) = audit_verb!("state_saved");
            audit_emit_inline(
                server,
                client,
                EventKind::StateSaved,
                verb,
                counter,
                format!("file:{} messages:{count}", path.display()),
                AuditResult::Ok,
                AuditExtras::default(),
            );
            client.finish_ok(format!(
                "Saved {count} config messages to {}",
                path.display()
            ));
        }
        Err(error) => {
            let (verb, counter) = audit_verb!("state_saved");
            audit_emit_inline(
                server,
                client,
                EventKind::StateSaved,
                verb,
                counter,
                format!("file:{}", path.display()),
                AuditResult::Err,
                AuditExtras {
                    error_code: Some(AuditErrorCode::IoError),
                    ..Default::default()
                },
            );
            client.finish_failure(error.to_string());
        }
    }
}

/// The mode of a saved state file: its owner only.
const STATE_FILE_MODE: u32 = 0o600;

/// Why `write_state_file` produced no file.
#[derive(thiserror::Error, Debug)]
pub(crate) enum SaveStateError {
    #[error(
        "Refusing to save the state to {0}: it exists and is not a regular file (a symbolic link is not followed)"
    )]
    NotARegularFile(PathBuf),
    #[error("Cannot create file at path {0}: {1}")]
    Create(PathBuf, IoError),
    #[error("Failed writing state to file: {0}")]
    Write(sozu_command_lib::state::StateError),
    #[error("Failed writing state to file: could not move it to {0}: {1}")]
    Persist(PathBuf, IoError),
    #[error("Cannot copy {0}, some records of which may not be loaded, before replacing it: {1}")]
    Keep(PathBuf, IoError),
}

/// Write the state to `path`, readable by its owner only.
///
/// The dump holds every TLS private key and every cluster's Basic-auth hashes.
/// It is written to a new `0o600` file beside `path`, synced, then renamed
/// over `path`, so the secrets only ever reach an inode nobody else could
/// open: writing in place would hand them to whoever holds a descriptor on a
/// destination that pre-existed with a wider mode, as the packaged
/// `/var/lib/sozu/state.json` did. A reader also never sees a half-written
/// dump.
///
/// `rename(2)` replaces whatever directory entry `path` names, so a
/// destination that exists must be a regular file: a symbolic link is not
/// followed, and a device, a FIFO or a directory is refused instead of being
/// replaced.
pub(crate) fn write_state_file(state: &ConfigState, path: &Path) -> Result<usize, SaveStateError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(SaveStateError::NotARegularFile(path.to_owned()));
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(SaveStateError::Create(path.to_owned(), error)),
    }
    let mut file = new_state_file(path)?;

    // Dropping `file` on any error below removes the temporary file.
    let count = state
        .write_requests_to_file(file.as_file_mut())
        .map_err(SaveStateError::Write)?;
    file.persist(path)
        .map_err(|persist| SaveStateError::Persist(path.to_owned(), persist.error))?;

    sync_directory(path);
    Ok(count)
}

/// Make what was just renamed to `path` durable. Best effort: the file itself is
/// already synced.
pub(crate) fn sync_directory(path: &Path) {
    if let Some(Ok(directory)) = path.parent().map(File::open) {
        let _ = directory.sync_all();
    }
}

/// A new file beside `path`, readable by its owner only, removed when it is dropped.
pub(crate) fn new_state_file(path: &Path) -> Result<NamedTempFile, SaveStateError> {
    // Only `/` has no parent, and it is not a regular file.
    let Some(directory) = path.parent() else {
        return Err(SaveStateError::NotARegularFile(path.to_owned()));
    };
    // `O_CREAT | O_EXCL` under a random name: never an existing file, never
    // through a symbolic link. The umask can only narrow the mode further.
    tempfile::Builder::new()
        .prefix(".sozu-state-")
        .suffix(".tmp")
        .permissions(Permissions::from_mode(STATE_FILE_MODE))
        .tempfile_in(directory)
        .map_err(|error| SaveStateError::Create(path.to_owned(), error))
}

/// The longest logging filter that the main process takes. `execve(2)` refuses a longer
/// variable than 128 KiB (`MAX_ARG_STRLEN`), so no worker would start with one.
const MAX_LOGGING_FILTER_BYTES: usize = 64 * 1024;

/// Why `filter` cannot be the `RUST_LOG` of the workers to come. `env::set_var` panics
/// on a NUL.
fn refusal_of_environment(filter: &str) -> Option<String> {
    if filter.contains('\0') {
        return Some("a filter holds no NUL character".to_owned());
    }
    (filter.len() > MAX_LOGGING_FILTER_BYTES)
        .then(|| format!("a filter takes {MAX_LOGGING_FILTER_BYTES} bytes at most"))
}

/// change logging level on the main process, and on all workers
fn set_logging_level(server: &mut Server, client: &mut ClientSession, logging_filter: String) {
    debug!("Changing main process log level to {}", logging_filter);
    let (directives, errors) = logging::parse_logging_spec(&logging_filter);
    let refusals: Vec<String> = errors
        .iter()
        .map(logging::LogSpecParseError::to_string)
        .chain(refusal_of_environment(&logging_filter))
        .collect();
    if !refusals.is_empty() {
        let (verb, counter) = audit_verb!("logging_level_changed");
        let reason = refusals.join("; ");
        audit_emit_inline(
            server,
            client,
            EventKind::LoggingLevelChanged,
            verb,
            counter,
            format!("logging:{logging_filter}"),
            AuditResult::Err,
            AuditExtras {
                error_code: Some(AuditErrorCode::InvalidInput),
                reason: Some(reason.clone()),
                ..Default::default()
            },
        );
        client.finish_failure(format!("Error parsing logging filter:\n- {reason}"));
        return;
    }
    logging::LOGGER.with(|logger| {
        logger.borrow_mut().set_directives(directives);
    });

    // also change / set the content of RUST_LOG so future workers / main thread
    // will have the new logging filter value
    // TODO: Audit that the environment access only happens in single-threaded code.
    // SAFETY: `env::set_var` in Rust 2024 is unsafe because it is not
    // thread-safe. The supervisor that handles `LoggingFilter` requests is
    // single-threaded (mio event loop on the command socket), and workers
    // are separate processes that re-read RUST_LOG after fork-and-exec —
    // so the racy read it would otherwise fight with does not exist here.
    unsafe { env::set_var("RUST_LOG", &logging_filter) };
    debug!(
        "Logging level now: {}",
        env::var("RUST_LOG").unwrap_or("could get RUST_LOG from env".to_string())
    );

    let (verb, counter) = audit_verb!("logging_level_changed");
    audit_emit_inline(
        server,
        client,
        EventKind::LoggingLevelChanged,
        verb,
        counter,
        format!("logging:{logging_filter}"),
        AuditResult::Ok,
        AuditExtras::default(),
    );

    worker_request(server, client, RequestType::Logging(logging_filter));
}

fn subscribe_client_to_events(server: &mut Server, client: &mut ClientSession) {
    info!("Subscribing client {:?} to listen to events", client.token);
    server.event_subscribers.insert(client.token);
    let (verb, counter) = audit_verb!("events_subscribed");
    audit_emit_inline(
        server,
        client,
        EventKind::EventsSubscribed,
        verb,
        counter,
        format!("subscribe:client_id:{}", client.id),
        AuditResult::Ok,
        AuditExtras::default(),
    );
}

//===============================================
// Query clusters

#[derive(Debug)]
pub struct QueryClustersTask {
    pub client_token: Token,
    pub gatherer: DefaultGatherer,
    main_process_response: Option<ResponseContent>,
}

pub fn query_clusters(
    server: &mut Server,
    client: &mut ClientSession,
    request_content: RequestType,
) {
    client.return_processing("Querying cluster...");

    server.scatter(
        request_content.clone().into(),
        Box::new(QueryClustersTask {
            client_token: client.token,
            gatherer: DefaultGatherer::default(),
            main_process_response: server.query_main(request_content.clone()),
        }),
        Timeout::Default,
        None,
    )
}

impl GatheringTask for QueryClustersTask {
    fn client_token(&self) -> Option<Token> {
        Some(self.client_token)
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        &mut self.gatherer
    }

    fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        Ok(TaskSnapshot::Request(Box::new(
            RequestTaskSnapshot::QueryClusters {
                client_token: self.client_token.0,
                gatherer: self.gatherer.clone(),
                main_process_response: self.main_process_response.clone(),
            },
        )))
    }

    fn on_finish(
        self: Box<Self>,
        _server: &mut Server,
        client: &mut OptionalClient,
        timed_out: bool,
    ) {
        // Success only when the deadline did not fire, no worker failed, every
        // expected worker answered Ok with usable content, and the terminal
        // accounting is complete. Processing replies are progress, not answers.
        // The first concrete reason is reported; a failure never carries a
        // partial payload. This checks response completeness only, not
        // fleet-wide state atomicity.
        let mut failure: Option<String> =
            timed_out.then(|| "timed out waiting for every worker".to_owned());
        let mut worker_responses: BTreeMap<String, ResponseContent> = BTreeMap::new();

        for (worker_id, response) in self.gatherer.responses {
            match ResponseStatus::try_from(response.status) {
                Ok(ResponseStatus::Ok) => match response.content {
                    Some(content) if content.content_type.is_some() => {
                        if worker_responses
                            .insert(worker_id.to_string(), content)
                            .is_some()
                        {
                            failure.get_or_insert_with(|| {
                                format!("worker {worker_id} answered more than once")
                            });
                        }
                    }
                    _ => {
                        failure.get_or_insert_with(|| {
                            format!("worker {worker_id} answered Ok without cluster content")
                        });
                    }
                },
                Ok(ResponseStatus::Failure) => {
                    failure
                        .get_or_insert_with(|| format!("worker {worker_id}: {}", response.message));
                }
                // Progress archived before the terminal replies; not an answer.
                Ok(ResponseStatus::Processing) => {}
                Err(_) => {
                    failure.get_or_insert_with(|| {
                        format!("worker {worker_id} sent an undecodable status")
                    });
                }
            }
        }

        let errors = self.gatherer.errors;
        if errors > 0 {
            failure.get_or_insert_with(|| format!("{errors} worker(s) answered Failure"));
        }

        let ok = self.gatherer.ok;
        let expected_responses = self.gatherer.expected_responses;
        if ok != expected_responses {
            failure.get_or_insert_with(|| {
                format!("incomplete worker responses: {ok} ok of {expected_responses} expected")
            });
        }

        // The main payload is optional: QueryCertificatesFromWorkers has none.
        if let Some(main_response) = self.main_process_response
            && worker_responses
                .insert(String::from("main"), main_response)
                .is_some()
        {
            failure.get_or_insert_with(|| "the worker map already holds a main entry".to_owned());
        }

        match failure {
            Some(reason) => client.finish_failure(format!("Failed to query clusters: {reason}")),
            None => client.finish_ok_with_content(
                ContentType::WorkerResponses(WorkerResponses {
                    map: worker_responses,
                })
                .into(),
                "Successfully queried clusters",
            ),
        }
    }
}

//===============================================
// Close sessions

/// Gathers each worker's `ClosedSessions` for a `CloseSessions` request.
#[derive(Debug)]
pub struct CloseSessionsTask {
    pub client_token: Token,
    /// Who signs the completion audit line: see [`author_of`].
    author: Option<ClientIdentity>,
    pub gatherer: DefaultGatherer,
    started_at: Instant,
    /// The entry of the completion audit line. `None` when the task comes from
    /// a main process that did not audit this order.
    audit: Option<AuditEntry>,
}

/// Fan a `CloseSessions` request out to every worker. Nothing touches the
/// main process state: the request acts on live sessions only, so it is
/// neither saved nor replayed by `load_state` or an upgrade.
pub fn close_sessions(server: &mut Server, client: &mut ClientSession, request: CloseSessions) {
    let started_at = server.now();
    info!(
        "closing the sessions of cluster {} (backend id {:?}, address {:?})",
        request.cluster_id, request.backend_id, request.address
    );
    let request = RequestType::CloseSessions(request);
    let mut audit = audit_entry_for(&request, &server.state);
    let request = Request::from(request);
    if let Some(entry) = &mut audit {
        entry.extras.request_sha256 = Some(compute_request_sha256(&request));
        audit_emit(server, client, clone_entry(entry), AuditResult::Ok);
    }
    client.return_processing("Closing sessions...");

    server.scatter(
        request,
        Box::new(CloseSessionsTask {
            client_token: client.token,
            author: Some(client.identity.clone()),
            gatherer: DefaultGatherer::default(),
            started_at,
            audit,
        }),
        Timeout::Default,
        None,
    )
}

impl GatheringTask for CloseSessionsTask {
    fn client_token(&self) -> Option<Token> {
        Some(self.client_token)
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        &mut self.gatherer
    }

    fn snapshot(&self, timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        Ok(TaskSnapshot::Request(Box::new(
            RequestTaskSnapshot::CloseSessions {
                client_token: self.client_token.0,
                gatherer: self.gatherer.clone(),
                started_at: Some(ElapsedSnapshot::capture(self.started_at, timing)?),
                audit: self
                    .audit
                    .as_ref()
                    .map(AuditEntrySnapshot::capture)
                    .transpose()?,
                author: self.author.clone(),
            },
        )))
    }

    fn on_finish(
        self: Box<Self>,
        server: &mut Server,
        client: &mut OptionalClient,
        timed_out: bool,
    ) {
        if let (Some(author), Some(mut entry)) = (author_of(self.author, client), self.audit) {
            let answers = worker_answers(&self.gatherer.responses);
            let elapsed_ms = elapsed_ms(server, self.started_at);
            let result = entry
                .extras
                .complete(elapsed_ms, &self.gatherer, timed_out, &answers);
            audit_emit(server, &author, entry, result);
        }
        match close_sessions_outcome(self.gatherer.responses, timed_out) {
            Ok(worker_responses) => client.finish_ok_with_content(
                ContentType::WorkerResponses(WorkerResponses {
                    map: worker_responses,
                })
                .into(),
                "Closed the selected sessions on every worker",
            ),
            Err(message) => client.finish_failure(message),
        }
    }
}

/// Success only when every worker answered `Ok` before the timeout. A failure
/// message keeps the counts of the workers that did answer: their sessions are
/// closed or closing, whatever the others did.
fn close_sessions_outcome(
    responses: Vec<(WorkerId, WorkerResponse)>,
    timed_out: bool,
) -> Result<BTreeMap<String, ResponseContent>, String> {
    let mut failures = Vec::new();
    let mut worker_responses = BTreeMap::new();
    for (worker_id, response) in responses {
        match ResponseStatus::try_from(response.status) {
            Ok(ResponseStatus::Ok) => {
                if let Some(content) = response.content {
                    worker_responses.insert(worker_id.to_string(), content);
                }
            }
            Ok(ResponseStatus::Failure) | Ok(ResponseStatus::Processing) | Err(_) => {
                failures.push(format!("{worker_id}: {}", response.message));
            }
        }
    }
    if timed_out {
        failures.push("timed out waiting for every worker".to_owned());
    }

    if failures.is_empty() {
        return Ok(worker_responses);
    }
    for (worker_id, content) in worker_responses {
        if let Some(ContentType::ClosedSessions(closed)) = content.content_type {
            failures.push(format!(
                "{worker_id}: {} sessions closed, {} draining",
                closed.closed, closed.draining
            ));
        }
    }
    Err(failures.join(", "))
}

/// `AddCluster` requests a live `ConfigState` refuses for now because the
/// cluster still owns a UNIX backend that a later request in the same batch
/// replaces with an IP backend: a health check `port` and a UNIX backend never
/// coexist, so such a cluster is applied after the batch's backends.
#[derive(Default)]
struct PortConflictDeferral {
    held: Vec<Request>,
}

impl PortConflictDeferral {
    /// The request to apply now, or `None` once it is held back.
    fn admit(&mut self, state: &ConfigState, request: Request) -> Option<Request> {
        let refused_for_now = matches!(
            request.request_type,
            Some(RequestType::AddCluster(_) | RequestType::AddClusterWithRequestLatency(_))
        ) && request.request_type.as_ref().is_some_and(|request_type| {
            state
                .health_check_port_unix_conflict(request_type)
                .is_some()
        });
        if refused_for_now {
            self.held.push(request);
            return None;
        }
        Some(request)
    }

    fn into_held(self) -> Vec<Request> {
        self.held
    }
}

/// The HTTP and HTTPS frontends that the state holds before a reload and that the
/// file declares. The state refuses to add them again: those that differ are replaced
/// once every other order of the file is applied.
struct FrontendReplacements {
    /// Each with the index of its declaration in the file, in the order to send them.
    orders: Vec<(usize, Request)>,
    /// Why each frontend that the file moves to another position is left as it is.
    moved: Vec<String>,
    /// Why each replacement that could open a path is not sent.
    held_back: Vec<String>,
}

impl FrontendReplacements {
    /// Take the frontends that `state` holds out of `orders`, those of a file.
    ///
    /// The first declaration of a route key decides. What stays in `orders` for a key
    /// that the state holds is refused, with the reason: a first declaration that is not
    /// valid, and any later one, which would otherwise move the route on each reload.
    ///
    /// The replacements that [`may_open`] a path come last, and none is sent when the
    /// reload skips a frontend of the file, which may be the one that protects the path.
    /// A request that is refused before the reload and after it is then refused after
    /// each replacement, and one that is refused before is still refused after those
    /// that come first. Each of the two groups keeps the order of the file, so that the
    /// frontends that it brings to one priority get there in the order of a start.
    fn take_from(state: &ConfigState, orders: &mut Vec<(usize, Request)>) -> Self {
        let mut seen = HashSet::new();
        let mut added = HashSet::new();
        let mut replacements = Vec::new();
        let mut openings = Vec::new();
        let mut moved = Vec::new();
        let mut is_one_invalid = false;
        let total = orders.len();
        let mut unchanged = 0;
        orders.retain(|(index, order)| {
            let Some(request_type) = &order.request_type else {
                return true;
            };
            let (is_https, front) = match request_type {
                RequestType::AddHttpFrontend(front)
                | RequestType::AddHttpFrontendWithSilentClose(front)
                | RequestType::AddHttpFrontendWithAnswer(front)
                | RequestType::AddHttpFrontendWithPriority(front)
                | RequestType::AddHttpFrontendWithExtendedRedirect(front)
                | RequestType::AddHttpFrontendWithWeightedClusters(front)
                | RequestType::AddHttpFrontendWithHeaderPredicates(front) => (false, front),
                RequestType::AddHttpsFrontend(front)
                | RequestType::AddHttpsFrontendWithSilentClose(front)
                | RequestType::AddHttpsFrontendWithAnswer(front)
                | RequestType::AddHttpsFrontendWithPriority(front)
                | RequestType::AddHttpsFrontendWithExtendedRedirect(front)
                | RequestType::AddHttpsFrontendWithWeightedClusters(front)
                | RequestType::AddHttpsFrontendWithHeaderPredicates(front) => (true, front),
                _ => return true,
            };
            let fronts = if is_https {
                &state.https_fronts
            } else {
                &state.http_fronts
            };
            let key = front.to_string();
            let stored = fronts.get(&key);
            if !seen.insert((is_https, key)) {
                return true;
            }
            let Some(stored) = stored else {
                added.insert(*index);
                return true;
            };
            if validate_request(request_type, RequestOrigin::Authored).is_err() {
                is_one_invalid = true;
                return true;
            }
            let Ok(new) = front.to_owned().to_frontend() else {
                is_one_invalid = true;
                return true;
            };
            // Where the user finds this declaration in the file.
            let place = || {
                let clusters: Vec<&str> = new.clusters().collect();
                match clusters.as_slice() {
                    [] => format!("{} (no cluster)", new.address),
                    [cluster_id] => format!("{} (cluster {cluster_id})", new.address),
                    several => format!("{} (clusters {})", new.address, several.join(", ")),
                }
            };
            if stored.is_equivalent_to(&new) {
                unchanged += 1;
            } else if let Err(error) = validate_replaced_position(stored.position, new.position) {
                moved.push(format!(
                    "Skipping a frontend of {} whose position changed in the file, all its \
                     settings included: {error}. The next start applies the file",
                    place()
                ));
            } else {
                let replace = ReplaceHttpFrontend {
                    frontend: front.to_owned(),
                    // Any of the clusters that share it names it.
                    current_cluster_id: Some(
                        stored.clusters().next().unwrap_or_default().to_owned(),
                    ),
                };
                let replace = if is_https {
                    RequestType::replace_https_frontend(replace)
                } else {
                    RequestType::replace_http_frontend(replace)
                };
                let order = (*index, replace.into());
                if may_open(stored, &new) {
                    openings.push((place(), order));
                } else {
                    replacements.push(order);
                }
            }
            false
        });
        let mut held_back = Vec::new();
        // The probe of the frontends to add is paid only when its answer matters.
        if !openings.is_empty()
            && (is_one_invalid
                || !moved.is_empty()
                || orders.iter().any(|(index, order)| {
                    added.contains(index)
                        && order.request_type.as_ref().is_some_and(|request_type| {
                            validate_request(request_type, RequestOrigin::Authored).is_err()
                        })
                }))
        {
            held_back.extend(openings.drain(..).map(|(front, _)| {
                format!(
                    "Holding back the change of a frontend of {front}: it could open a path, \
                     and this reload skips another frontend of the file, which may protect that \
                     path. Fix the skipped frontend, then reload again"
                )
            }));
        }
        replacements.extend(openings.into_iter().map(|(_, order)| order));
        debug_assert_eq!(
            orders.len() + replacements.len() + moved.len() + held_back.len() + unchanged,
            total,
            "each order of the file is applied, replaced, held back or skipped once"
        );
        Self {
            orders: replacements,
            moved,
            held_back,
        }
    }

    fn count(&self) -> ReloadedFrontends {
        ReloadedFrontends {
            replaced: self.orders.len(),
            moved: self.moved.len(),
            held_back: self.held_back.len(),
        }
    }
}

/// Whether `front` forwards no request without credentials: a worker refuses it,
/// redirects it, answers it, or asks for credentials
/// (`crates/proto/src/protocol/mux/router.rs`). The settings of its cluster do not count,
/// nor the weights of several: one of them is enough to forward a request.
fn is_closed(front: &HttpFrontend) -> bool {
    let redirect = front
        .redirect
        .and_then(|redirect| RedirectPolicy::try_from(redirect).ok())
        .unwrap_or(RedirectPolicy::Forward);
    front.required_auth == Some(true)
        || front.clusters().next().is_none()
        || redirect != RedirectPolicy::Forward
}

/// Whether the replacement of `stored` by `new` may open a path: a closed frontend opens
/// or goes down, or an open one goes up. After any other replacement, a request that a
/// closed frontend answered is still answered by a closed one.
fn may_open(stored: &HttpFrontend, new: &HttpFrontend) -> bool {
    let from = stored.priority.unwrap_or_default();
    let to = new.priority.unwrap_or_default();
    if is_closed(new) {
        is_closed(stored) && to < from
    } else {
        is_closed(stored) || to > from
    }
}

/// How many frontends a reload found to differ from its file, for the client.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ReloadedFrontends {
    /// Those that it asks the workers to replace.
    replaced: usize,
    /// Those that it leaves as they are, since the file moves them.
    moved: usize,
    /// Those that it leaves as they are, since it skips another one.
    #[serde(default)]
    held_back: usize,
}

/// Nothing when no frontend differs.
impl std::fmt::Display for ReloadedFrontends {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.replaced > 0 {
            write!(f, "; replacements of changed frontends: {}", self.replaced)?;
        }
        if self.moved > 0 {
            write!(
                f,
                "; changed frontends skipped for their position: {}",
                self.moved
            )?;
        }
        if self.held_back > 0 {
            write!(
                f,
                "; changed frontends held back until the skipped ones are fixed: {}",
                self.held_back
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod frontend_replacements_tests {
    //! What each replacement of a reload leaves of the protection of a path, asked to the
    //! router of a worker.
    use sozu_command_lib::proto::command::{
        PathRule, RequestHttpFrontend, RulePosition, WeightedCluster,
    };
    use sozu_lib::{
        protocol::http::parser::Method,
        router::{HstsOrigin, Router},
    };

    use super::*;

    /// The path, and the method if there is one, of each frontend. Two of them have the
    /// same path: at equal priorities, the first one to arrive answers in `PRE`, and the
    /// last one in `TREE`.
    const ROUTES: [(&str, Option<&str>); 3] =
        [("/", None), ("/admin", Some("GET")), ("/admin", None)];
    /// The first one matches the three frontends.
    const REQUESTS: [(&str, Method); 3] = [
        ("/admin", Method::Get),
        ("/admin", Method::Post),
        ("/", Method::Get),
    ];
    /// A priority, and whether the frontend is closed.
    type Setting = (i32, bool);

    fn settings() -> Vec<[Setting; 3]> {
        let all: Vec<Setting> = (0..3).flat_map(|p| [(p, false), (p, true)]).collect();
        let mut settings = Vec::new();
        for a in &all {
            for b in &all {
                settings.extend(all.iter().map(|c| [*a, *b, *c]));
            }
        }
        settings
    }

    /// The frontend number `index`. Each of the three is closed in its own way.
    fn front(
        index: usize,
        (priority, is_closed): Setting,
        at: RulePosition,
    ) -> RequestHttpFrontend {
        let mut front = RequestHttpFrontend {
            cluster_id: Some("cluster_1".to_owned()),
            address: sozu_command_lib::proto::command::SocketAddress::new_v4(127, 0, 0, 1, 80),
            hostname: "a.example.com".to_owned(),
            path: PathRule::prefix(ROUTES[index].0.to_owned()),
            method: ROUTES[index].1.map(str::to_owned),
            position: at.into(),
            priority: Some(priority),
            ..Default::default()
        };
        match (is_closed, index) {
            (false, _) => {}
            (true, 0) => front.required_auth = Some(true),
            (true, 1) => front.redirect = Some(RedirectPolicy::Permanent.into()),
            (true, _) => front.cluster_id = None,
        }
        front
    }

    /// For each one of [`REQUESTS`], whether a worker refuses to forward it without
    /// credentials.
    fn refused(router: &Router) -> [bool; 3] {
        REQUESTS.map(|(path, method)| {
            let route = router
                .lookup("a.example.com", path, &method)
                .expect("the frontend of / matches every request");
            route.required_auth
                || route.cluster_id.is_none()
                || route.redirect != RedirectPolicy::Forward
        })
    }

    fn started(fronts: &[RequestHttpFrontend]) -> (ConfigState, Router) {
        let (mut state, mut router) = (ConfigState::new(), Router::new());
        for front in fronts {
            let order = RequestType::AddHttpFrontend(front.to_owned()).into();
            state.dispatch(&order).expect("a new frontend");
            let front = front.to_owned().to_frontend().expect("a frontend");
            router.add_http_front(&front).expect("a new rule");
        }
        (state, router)
    }

    /// What a worker refuses before the replacements, then after each one.
    fn steps(started: &Router, taken: FrontendReplacements) -> Vec<[bool; 3]> {
        let mut router = started.to_owned();
        let mut steps = vec![refused(&router)];
        for (_, order) in taken.orders {
            let Some(RequestType::ReplaceHttpFrontend(replace)) = order.request_type else {
                panic!("{order:?} is not a replacement");
            };
            let front = replace.frontend.to_frontend().expect("a frontend");
            let prepared = router
                .prepare_replacement(&front, HstsOrigin::Explicit)
                .expect("a rule that is there");
            router.commit_replacement(prepared);
            steps.push(refused(&router));
        }
        steps
    }

    /// The reload of a file that declares the three frontends as `new`, in the order
    /// `of_file`, by a worker that has them as `old`. The frontend `skipped` changes its
    /// position too.
    fn check(
        at: RulePosition,
        of_file: [usize; 3],
        skipped: Option<usize>,
        old: &[Setting; 3],
        news: &[[Setting; 3]],
        fresh: &[[bool; 3]],
    ) {
        let (state, started) = started(&[0, 1, 2].map(|i| front(i, old[i], at)));
        let before = refused(&started);
        for (new, fresh) in news.iter().zip(fresh) {
            let mut orders = Vec::new();
            for i in of_file {
                let at = if skipped == Some(i) {
                    RulePosition::Post
                } else {
                    at
                };
                let order = RequestType::AddHttpFrontend(front(i, new[i], at));
                orders.push((i, order.into()));
            }
            let taken = FrontendReplacements::take_from(&state, &mut orders);
            assert_eq!(orders, [], "the state holds the three");

            let steps = steps(&started, taken);
            let after = steps[steps.len() - 1];
            let case = || format!("{at:?} {of_file:?} {skipped:?} {old:?} {new:?}: {steps:?}");
            for request in 0..REQUESTS.len() {
                let must_stay = before[request] && (skipped.is_some() || after[request]);
                assert!(
                    !must_stay || steps.iter().all(|step| step[request]),
                    "{:?} is open on the way: {}",
                    REQUESTS[request],
                    case()
                );
            }
            let [a, b, c] = new.map(|(priority, _)| priority);
            if skipped.is_none() && a != b && b != c && a != c {
                assert_eq!(after, *fresh, "as a start does: {}", case());
            }
        }
    }

    /// A frontend that the file declares as a 303 or a 307 arrives on the add verb of these
    /// two policies. The reload replaces the one that the state holds if it differs, and
    /// sends nothing if it is the same (sozu-proxy/sozu#2010).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`, drop the arm of
    /// `AddHttpFrontendWithExtendedRedirect` or of `AddHttpsFrontendWithExtendedRedirect`.
    /// The add stays in the orders of the file, where the state refuses it.
    #[test]
    fn a_reload_replaces_a_frontend_that_becomes_a_303_or_a_307() {
        const EXTENDED: [RedirectPolicy; 2] =
            [RedirectPolicy::SeeOther, RedirectPolicy::TemporaryRedirect];
        let with = |redirect: RedirectPolicy| RequestHttpFrontend {
            redirect: Some(redirect.into()),
            ..front(0, (0, false), RulePosition::Pre)
        };
        for is_https in [false, true] {
            let add = |front| {
                if is_https {
                    RequestType::add_https_frontend(front)
                } else {
                    RequestType::add_http_frontend(front)
                }
            };
            for new in EXTENDED {
                for old in [RedirectPolicy::Forward].into_iter().chain(EXTENDED) {
                    let case = format!("{old:?} to {new:?}, HTTPS: {is_https}");
                    let mut state = ConfigState::new();
                    state
                        .dispatch(&add(with(old)).into())
                        .expect("a new frontend");
                    let order = add(with(new));
                    assert!(
                        matches!(
                            (is_https, &order),
                            (false, RequestType::AddHttpFrontendWithExtendedRedirect(_))
                                | (true, RequestType::AddHttpsFrontendWithExtendedRedirect(_))
                        ),
                        "{case}: {order:?}"
                    );
                    let mut orders = vec![(7, order.into())];
                    let taken = FrontendReplacements::take_from(&state, &mut orders);

                    let replace = ReplaceHttpFrontend {
                        frontend: with(new),
                        current_cluster_id: Some("cluster_1".to_owned()),
                    };
                    let replace = if is_https {
                        RequestType::ReplaceHttpsFrontend(replace)
                    } else {
                        RequestType::ReplaceHttpFrontend(replace)
                    };
                    let expected = if old == new {
                        Vec::new()
                    } else {
                        vec![(7, replace.into())]
                    };
                    assert_eq!(orders, [], "{case}: the state holds it");
                    assert_eq!(taken.orders, expected, "{case}");
                }
            }
        }
    }

    /// A file that changes the weights of a frontend, or gives it one cluster instead of
    /// several, replaces it in one order that any of its present clusters names. The same
    /// weights send nothing. A share is enough to open a path, and a message about the
    /// frontend names every cluster that shares it (sozu-proxy/sozu#2009).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`, read `cluster_id` instead of
    /// `clusters()`, for the current cluster or for the message. Or do so in `is_closed`:
    /// the frontend that opens goes first.
    #[test]
    fn a_reload_replaces_the_weights_of_a_frontend() {
        let one = |cluster_id: Option<&str>| RequestHttpFrontend {
            cluster_id: cluster_id.map(str::to_owned),
            ..front(0, (0, false), RulePosition::Pre)
        };
        let shared = |blue, green| RequestHttpFrontend {
            weighted_clusters: vec![
                WeightedCluster::new("blue", blue),
                WeightedCluster::new("green", green),
            ],
            ..one(None)
        };
        type Verb<T> = fn(T) -> RequestType;
        let verbs: [(Verb<RequestHttpFrontend>, Verb<ReplaceHttpFrontend>); 2] = [
            (
                RequestType::add_http_frontend,
                RequestType::replace_http_frontend,
            ),
            (
                RequestType::add_https_frontend,
                RequestType::replace_https_frontend,
            ),
        ];
        for (add, replace) in verbs {
            for (old, new, current) in [
                (shared(95, 5), shared(50, 50), Some("blue")),
                (shared(95, 5), shared(95, 5), None),
                (one(Some("app")), shared(95, 5), Some("app")),
                (shared(0, 1), one(Some("green")), Some("blue")),
                (one(None), shared(95, 5), Some("")),
            ] {
                let mut state = ConfigState::new();
                state.dispatch(&add(old).into()).expect("a new frontend");
                let mut orders = vec![(7, add(new.to_owned()).into())];
                let taken = FrontendReplacements::take_from(&state, &mut orders);
                assert_eq!(orders, [], "the state holds it");
                let expected = current.map(|cluster_id| {
                    let order = replace(ReplaceHttpFrontend {
                        frontend: new,
                        current_cluster_id: Some(cluster_id.to_owned()),
                    });
                    (7, order.into())
                });
                assert_eq!(taken.orders, Vec::from_iter(expected));
            }

            // The first frontend of the file opens, the second changes, and the third is
            // skipped, so that the first is held back.
            let at = |path: &str, frontend: RequestHttpFrontend| RequestHttpFrontend {
                path: PathRule::prefix(path),
                ..frontend
            };
            let old = [
                at("/a", one(None)),
                at("/b", shared(1, 1)),
                at("/c", shared(1, 1)),
            ];
            let new = |position: RulePosition| {
                let moved = RequestHttpFrontend {
                    position: position.into(),
                    ..at("/c", shared(1, 1))
                };
                [at("/a", shared(1, 1)), at("/b", shared(1, 3)), moved]
            };
            let mut state = ConfigState::new();
            for front in old {
                state.dispatch(&add(front).into()).expect("a new frontend");
            }
            for (position, indexes, count) in [
                (RulePosition::Pre, &[1, 0][..], 0),
                (RulePosition::Post, &[1], 2),
            ] {
                let mut orders: Vec<_> = (0..)
                    .zip(new(position).map(|front| add(front).into()))
                    .collect();
                let taken = FrontendReplacements::take_from(&state, &mut orders);
                let sent: Vec<_> = taken.orders.iter().map(|(index, _)| *index).collect();
                assert_eq!(sent, indexes, "{position:?}");
                let said = [taken.moved, taken.held_back].concat();
                assert_eq!(said.len(), count, "{said:?}");
                for message in said {
                    assert!(message.contains(" (clusters blue, green)"), "{message}");
                }
            }
        }
    }

    /// Three frontends that cover each other go from any priorities to any others, open
    /// or closed, equal priorities included. A request that is refused before the reload
    /// and after it is refused after each replacement. When the reload skips one of the
    /// three, a request that is refused before it is refused after each one, whatever the
    /// file says (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`, make every replacement in
    /// the order of the file, or hold nothing back. Or in `may_open`, forget the closed
    /// frontend that goes down, or the open one that goes up.
    #[test]
    fn a_path_refused_before_and_after_a_reload_is_refused_on_the_way() {
        let settings = settings();
        for (at, of_file) in [
            (RulePosition::Pre, [2, 1, 0]),
            (RulePosition::Tree, [1, 0, 2]),
        ] {
            let fresh: Vec<_> = settings
                .iter()
                .map(|new| refused(&started(&of_file.map(|i| front(i, new[i], at))).1))
                .collect();
            std::thread::scope(|scope| {
                for olds in settings.chunks(settings.len().div_ceil(4)) {
                    let (settings, fresh) = (&settings, &fresh);
                    scope.spawn(move || {
                        for old in olds {
                            for skipped in [None, Some(of_file[0])] {
                                check(at, of_file, skipped, old, settings, fresh);
                            }
                        }
                    });
                }
            });
        }
    }

    /// The file gives one new priority to a protected frontend and to an open one of the
    /// same path. When both may open a path, or neither, the reload leaves the one that
    /// answers after a start, whatever the order of the file. When only the open one may,
    /// it comes last, and answers in `TREE` even if a start has the protected one answer:
    /// the documentation asks for different priorities (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`, put first, or last, the
    /// frontends that are closed in the file.
    #[test]
    fn a_reload_ranks_equal_priorities_as_a_start_within_each_group() {
        // The priorities of the protected frontend and of the open one before the reload,
        // both 5 after it.
        const NEITHER: [i32; 2] = [1, 10];
        const BOTH: [i32; 2] = [10, 1];
        const OPEN_ONE: [i32; 2] = [1, 0];
        for at in [RulePosition::Pre, RulePosition::Tree] {
            for of_file in [[1, 2], [2, 1]] {
                for [protected, open] in [NEITHER, BOTH, OPEN_ONE] {
                    let slash = front(0, (0, false), at);
                    let old = [
                        slash.to_owned(),
                        front(1, (protected, true), at),
                        front(2, (open, false), at),
                    ];
                    let new = of_file.map(|i| front(i, (5, i == 1), at));
                    let (state, worker) = started(&old);
                    let mut orders: Vec<_> = (0..)
                        .zip(new.to_owned())
                        .map(|(i, front)| (i, RequestType::AddHttpFrontend(front).into()))
                        .collect();
                    let taken = FrontendReplacements::take_from(&state, &mut orders);
                    assert_eq!(taken.orders.len(), 2);
                    let steps = steps(&worker, taken);
                    let [first, second] = new;
                    let fresh = refused(&started(&[slash, first, second]).1);

                    let case = format!("{at:?} {of_file:?} {protected} {open}: {steps:?}");
                    let end = steps[2];
                    if [protected, open] == OPEN_ONE {
                        assert_eq!(end[0], at == RulePosition::Pre, "{case}");
                    } else {
                        assert_eq!(end, fresh, "{case}");
                    }
                    assert!(!steps[0][0] || !end[0] || steps[1][0], "{case}");
                }
            }
        }
    }
}

#[cfg(test)]
mod query_clusters_completion_tests {
    //! `QueryClustersTask::on_finish` must answer Success only for a complete,
    //! usable set of worker payloads. Every case drives the production
    //! `on_finish` and decodes the terminal client response.
    //!
    //! To SEE THESE RED: restore the pre-fix `on_finish` (ignore `timed_out`,
    //! filter whatever arrived, insert `main`, always `finish_ok_with_content`).
    //! The timeout, worker-failure, incomplete-accounting, no-content and
    //! duplicate-worker cases then fail; the success cases keep passing.
    use sozu_command_lib::proto::command::{ClusterInformation, Response};

    use super::{
        load_state_rollback_tests::{create_test_hub, queued_responses, test_client},
        *,
    };

    fn cluster_payload() -> ResponseContent {
        ContentType::Clusters(ClusterInformations {
            vec: vec![ClusterInformation::default()],
        })
        .into()
    }

    fn empty_payload() -> ResponseContent {
        ContentType::Clusters(ClusterInformations { vec: Vec::new() }).into()
    }

    fn reply(
        status: ResponseStatus,
        message: &str,
        content: Option<ResponseContent>,
    ) -> WorkerResponse {
        WorkerResponse {
            id: "test".to_owned(),
            status: status as i32,
            message: message.to_owned(),
            content,
        }
    }

    fn ok_reply(content: ResponseContent) -> WorkerResponse {
        reply(ResponseStatus::Ok, "", Some(content))
    }

    /// Build the gatherer through the production `Gatherer` API, run the real
    /// `on_finish`, and return the single terminal client response.
    fn finish(
        expected: usize,
        replies: Vec<(WorkerId, WorkerResponse)>,
        main: Option<ResponseContent>,
        timed_out: bool,
    ) -> Response {
        let (mut hub, _dir) = create_test_hub();
        let (mut client, _peer) = test_client();
        let mut gatherer = DefaultGatherer::default();
        gatherer.inc_expected_responses(expected);
        for (worker_id, response) in replies {
            gatherer.on_message(&mut hub.server, &mut None, worker_id, response);
        }
        let task = Box::new(QueryClustersTask {
            client_token: client.token,
            gatherer,
            main_process_response: main,
        });
        task.on_finish(&mut hub.server, &mut Some(&mut client), timed_out);
        let mut responses = queued_responses(&client);
        assert_eq!(
            responses.len(),
            1,
            "exactly one terminal client response: {responses:?}"
        );
        responses.remove(0)
    }

    fn success_keys(response: &Response) -> Vec<&str> {
        assert_eq!(
            response.status,
            ResponseStatus::Ok as i32,
            "expected Success, got {response:?}"
        );
        let Some(ContentType::WorkerResponses(processes)) = response
            .content
            .as_ref()
            .and_then(|content| content.content_type.as_ref())
        else {
            panic!("a Success must carry WorkerResponses: {response:?}");
        };
        processes.map.keys().map(String::as_str).collect()
    }

    fn assert_failed(response: &Response, needle: &str) {
        assert_eq!(
            response.status,
            ResponseStatus::Failure as i32,
            "expected Failure, got {response:?}"
        );
        assert!(
            response.content.is_none(),
            "a Failure must not carry a partial payload: {response:?}"
        );
        assert!(
            response.message.contains(needle),
            "message must mention {needle:?}: {}",
            response.message
        );
    }

    #[test]
    fn complete_two_worker_set_with_main_is_a_success_with_exact_keys() {
        let response = finish(
            2,
            vec![
                (0, ok_reply(cluster_payload())),
                (1, ok_reply(cluster_payload())),
            ],
            Some(cluster_payload()),
            false,
        );
        assert_eq!(success_keys(&response), ["0", "1", "main"]);
    }

    #[test]
    fn zero_workers_with_cached_main_is_a_complete_success() {
        let response = finish(0, vec![], Some(cluster_payload()), false);
        assert_eq!(success_keys(&response), ["main"]);
    }

    #[test]
    fn a_timeout_after_one_of_two_workers_answered_ok_is_a_failure() {
        let response = finish(
            2,
            vec![(1, ok_reply(cluster_payload()))],
            Some(cluster_payload()),
            true,
        );
        assert_failed(&response, "timed out");
    }

    #[test]
    fn a_worker_failure_is_a_failure() {
        let response = finish(
            2,
            vec![
                (0, ok_reply(cluster_payload())),
                (1, reply(ResponseStatus::Failure, "boom", None)),
            ],
            Some(cluster_payload()),
            false,
        );
        assert_failed(&response, "boom");
    }

    #[test]
    fn incomplete_terminal_accounting_is_a_failure_without_a_timeout() {
        let response = finish(
            2,
            vec![(0, ok_reply(cluster_payload()))],
            Some(cluster_payload()),
            false,
        );
        assert_failed(&response, "incomplete");
    }

    #[test]
    fn ok_without_content_is_a_failure() {
        let missing = finish(
            1,
            vec![(0, reply(ResponseStatus::Ok, "", None))],
            Some(cluster_payload()),
            false,
        );
        assert_failed(&missing, "without cluster content");

        let typeless = finish(
            1,
            vec![(0, ok_reply(ResponseContent::default()))],
            Some(cluster_payload()),
            false,
        );
        assert_failed(&typeless, "without cluster content");
    }

    #[test]
    fn a_worker_that_cannot_be_represented_twice_in_the_map_is_a_failure() {
        let response = finish(
            2,
            vec![
                (0, ok_reply(cluster_payload())),
                (0, ok_reply(cluster_payload())),
            ],
            Some(cluster_payload()),
            false,
        );
        assert_failed(&response, "more than once");
    }

    #[test]
    fn absent_cluster_empty_payloads_from_main_and_every_worker_are_a_success() {
        let response = finish(
            2,
            vec![
                (0, ok_reply(empty_payload())),
                (1, ok_reply(empty_payload())),
            ],
            Some(empty_payload()),
            false,
        );
        assert_eq!(success_keys(&response), ["0", "1", "main"]);
        let Some(ContentType::WorkerResponses(processes)) = response
            .content
            .as_ref()
            .and_then(|content| content.content_type.as_ref())
        else {
            panic!("a Success must carry WorkerResponses");
        };
        for (process, content) in &processes.map {
            let Some(ContentType::Clusters(clusters)) = content.content_type.as_ref() else {
                panic!("{process} must return a Clusters payload");
            };
            assert!(clusters.vec.is_empty(), "{process} must stay empty");
        }
    }

    #[test]
    fn archived_processing_replies_do_not_reject_a_complete_terminal_set() {
        let processing = || reply(ResponseStatus::Processing, "working", None);
        let response = finish(
            2,
            vec![
                (0, processing()),
                (0, ok_reply(cluster_payload())),
                (1, processing()),
                (1, ok_reply(cluster_payload())),
            ],
            Some(cluster_payload()),
            false,
        );
        assert_eq!(success_keys(&response), ["0", "1", "main"]);
    }
}

#[cfg(test)]
mod worker_task_answer_tests {
    //! What the client hears once every worker carried out what it asked for:
    //! [`WorkerTask::on_finish`].
    use sozu_command_lib::proto::command::{MaxConnectionsPerIpLimit, Response};

    use super::{
        load_state_rollback_tests::{create_test_hub, queued_responses, test_client},
        *,
    };

    /// The answer of the client once the workers gave `contents`, one each.
    fn answer(contents: Vec<Option<ResponseContent>>) -> Response {
        let (mut hub, _dir) = create_test_hub();
        let (mut client, _peer) = test_client();
        let mut gatherer = DefaultGatherer::default();
        gatherer.inc_expected_responses(contents.len());
        for (worker_id, content) in (0..).zip(contents) {
            let response = WorkerResponse {
                id: "test".to_owned(),
                status: ResponseStatus::Ok.into(),
                message: String::new(),
                content,
            };
            gatherer.on_message(&mut hub.server, &mut None, worker_id, response);
        }
        let task = Box::new(WorkerTask {
            client_token: client.token,
            author: None,
            gatherer,
            started_at: Instant::now(),
            audit: None,
            inline_audit: None,
            metric_detail_audit: None,
            clear_master_metrics_on_finish: false,
            rollback: None,
            rollback_ticket: None,
            runtime_only: true,
        });
        task.on_finish(&mut hub.server, &mut Some(&mut client), false);
        let mut responses = queued_responses(&client);
        assert_eq!(responses.len(), 1, "one answer: {responses:?}");
        responses.remove(0)
    }

    /// `sozu connection-limit show` asks each worker, and their limits differ
    /// after a restart of one of them: the order `set` is not replayed to it.
    ///
    /// TO SEE THIS RED: in [`WorkerTask::on_finish`], answer `finish_ok`
    /// whatever [`worker_contents`] found. Measured: `left: None`.
    #[test]
    fn what_the_workers_answer_to_a_question_reaches_the_client() {
        let limit = |limit| -> ResponseContent {
            ContentType::MaxConnectionsPerIpLimit(MaxConnectionsPerIpLimit { limit }).into()
        };

        let response = answer(vec![Some(limit(7)), Some(limit(12))]);

        assert_eq!(response.status(), ResponseStatus::Ok);
        assert_eq!(
            response.content,
            Some(
                ContentType::WorkerResponses(WorkerResponses {
                    map: BTreeMap::from([("0".to_owned(), limit(7)), ("1".to_owned(), limit(12)),]),
                })
                .into()
            )
        );
    }

    /// TO SEE THIS RED: have [`worker_contents`] answer an empty map. Measured:
    /// `left: Some(ResponseContent { .. WorkerResponses { map: {} } .. })`.
    #[test]
    fn an_order_that_the_workers_carried_out_is_answered_without_content() {
        let response = answer(vec![None, None]);

        assert_eq!(response.status(), ResponseStatus::Ok);
        assert_eq!(response.content, None);
    }
}

#[cfg(test)]
mod close_sessions_outcome_tests {
    use sozu_command_lib::proto::command::ClosedSessions;

    use super::*;

    fn answered(closed: u64, draining: u64) -> WorkerResponse {
        WorkerResponse {
            id: "test".to_owned(),
            status: ResponseStatus::Ok as i32,
            message: String::new(),
            content: Some(ContentType::ClosedSessions(ClosedSessions { closed, draining }).into()),
        }
    }

    fn failed(status: ResponseStatus, message: &str) -> WorkerResponse {
        WorkerResponse {
            id: "test".to_owned(),
            status: status as i32,
            message: message.to_owned(),
            content: None,
        }
    }

    #[test]
    fn every_worker_ok_is_a_success_carrying_each_worker_counts() {
        let map = close_sessions_outcome(vec![(0, answered(2, 1)), (1, answered(0, 3))], false)
            .expect("every worker answered Ok");
        assert_eq!(map.len(), 2, "one entry per worker: {map:?}");
        assert!(map.contains_key("0") && map.contains_key("1"));
    }

    /// To SEE THIS RED: make `close_sessions_outcome` return `Ok` whenever
    /// one worker answered `Ok` -- the failing worker is then reported as a
    /// success.
    #[test]
    fn one_failed_worker_fails_the_request_and_keeps_the_partial_counts() {
        let message = close_sessions_outcome(
            vec![
                (0, answered(4, 2)),
                (1, failed(ResponseStatus::Failure, "boom")),
            ],
            false,
        )
        .expect_err("a worker failure must never be reported as success");
        assert!(message.contains("1: boom"), "{message}");
        assert!(
            message.contains("0: 4 sessions closed, 2 draining"),
            "the counts of the worker that answered must survive: {message}"
        );
    }

    /// A worker still `Processing` when the gatherer ends has not answered
    /// successfully, and a timeout alone fails the request even when every
    /// received answer was `Ok`.
    #[test]
    fn a_timeout_fails_the_request_even_when_every_answer_was_ok() {
        let message = close_sessions_outcome(vec![(0, answered(1, 0))], true)
            .expect_err("a timeout must never be reported as success");
        assert!(
            message.contains("timed out waiting for every worker"),
            "{message}"
        );
        assert!(
            message.contains("0: 1 sessions closed, 0 draining"),
            "{message}"
        );

        let message = close_sessions_outcome(
            vec![(0, failed(ResponseStatus::Processing, "still working"))],
            false,
        )
        .expect_err("a Processing worker has not succeeded");
        assert!(message.contains("0: still working"), "{message}");
    }
}

//===============================================
// Load static configuration

#[derive(Debug)]
struct LoadStaticConfigTask {
    /// sozu#1313: per-entry accounting, so an entry no worker acknowledged is
    /// reverted instead of staying in the main-process state.
    gatherer: PerEntryGatherer,
    client_token: Option<Token>,
    /// `None` at startup, and when the task comes from a main process that did
    /// not write how a reload ended.
    audit: Option<ReloadAudit>,
    frontends: ReloadedFrontends,
    /// The protected header changes to make once the generic part succeeded.
    reload: Option<Box<super::protected::ReloadProtected>>,
    /// Whether this task owes systemd the `READY=1` that closes the window the
    /// reload opened.
    notify_ready: bool,
}

/// What the last audit line of a configuration reload needs, kept until the
/// reload ends.
#[derive(Debug)]
pub(crate) struct ReloadAudit {
    author: ClientIdentity,
    started_at: Instant,
    target: String,
    extras: AuditExtras,
}

impl ReloadAudit {
    /// Take in how the orders of the reload ended: what the workers answered,
    /// why they refused some, and how many the main process undid because no
    /// worker applied them.
    fn orders_ended(
        &mut self,
        server: &Server,
        gatherer: &DefaultGatherer,
        timed_out: bool,
        refusals: &[String],
        reverted: usize,
    ) {
        self.target.push_str(&format!(" reverted:{reverted}"));
        self.extras.complete(
            elapsed_ms(server, self.started_at),
            gatherer,
            timed_out,
            refusals,
        );
    }

    /// The workers applied the orders, and what came after them failed.
    pub(crate) fn fail(&mut self, error_code: AuditErrorCode, reason: String) {
        self.extras.error_code = Some(error_code);
        self.extras.reason = Some(reason);
    }

    /// Write the line. It raises no event: the first line of the reload did,
    /// and an event does not say how a reload ended.
    pub(crate) fn write(mut self, server: &mut Server) {
        self.extras.elapsed_ms = Some(elapsed_ms(server, self.started_at));
        let result = match self.extras.error_code {
            None => AuditResult::Ok,
            Some(_) => AuditResult::Err,
        };
        let entry = AuditEntry {
            extras: self.extras,
            ..AuditEntry::without_event(audit_verb!("configuration_reloaded"), self.target)
        };
        audit_emit(server, &self.author, entry, result);
    }
}

/// A [`ReloadAudit`] on its way to a new main process, before any worker has
/// given its last answer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ReloadAuditSnapshot {
    author: ClientIdentity,
    started_at: ElapsedSnapshot,
    target: String,
}

impl ReloadAuditSnapshot {
    fn capture(audit: &ReloadAudit, timing: TaskSnapshotTiming) -> Result<Self, TaskSnapshotError> {
        Ok(Self {
            author: audit.author.clone(),
            started_at: ElapsedSnapshot::capture(audit.started_at, timing)?,
            target: audit.target.to_owned(),
        })
    }

    fn restore(self, timing: TaskRestoreTiming) -> Result<ReloadAudit, TaskSnapshotError> {
        Ok(ReloadAudit {
            author: self.author,
            started_at: self.started_at.restore(timing)?,
            target: self.target,
            extras: AuditExtras::default(),
        })
    }
}

/// Write the only audit line of a reload that stops before it changes
/// anything. At startup nobody asked for it, and there is no line.
fn audit_refused_reload(
    server: &mut Server,
    client: &OptionalClient,
    target: String,
    error_code: AuditErrorCode,
    reason: String,
) {
    let Some(author) = client.as_deref() else {
        return;
    };
    let (verb, counter) = audit_verb!("configuration_reloaded");
    audit_emit_inline(
        server,
        author,
        EventKind::ConfigurationReloaded,
        verb,
        counter,
        target,
        AuditResult::Err,
        AuditExtras {
            error_code: Some(error_code),
            reason: Some(reason),
            ..Default::default()
        },
    );
}

/// Whether a configuration was refused for a file that cannot be read, or for
/// what it says.
fn config_error_code(error: &ConfigError) -> AuditErrorCode {
    match error {
        ConfigError::FileOpen { .. } | ConfigError::FileRead { .. } => AuditErrorCode::IoError,
        _ => AuditErrorCode::InvalidInput,
    }
}

#[cfg(test)]
thread_local! {
    /// How many `READY=1` this thread asked for, which a test cannot read from
    /// a `NOTIFY_SOCKET` without racing every other test.
    pub(crate) static READY_NOTIFICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Tell systemd the reload window opened by a mutating verb is closed.
pub(crate) fn notify_ready() {
    #[cfg(test)]
    READY_NOTIFICATIONS.with(|count| count.set(count.get() + 1));
    if let Err(e) = sd_notify::notify(sd_notify::STATE_READY) {
        warn!("could not notify systemd READY=1: {}", e);
    }
}

/// `config` without the health check headers that come from files. A cold
/// start also drops the health check of those clusters: no probe may exist
/// before the protected change gives it its metadata and its values together.
pub(crate) fn without_header_files(config: &Config, cold: bool) -> Config {
    let mut stripped = config.clone();
    for cluster in stripped.clusters.values_mut() {
        let (health_check, files) = match cluster {
            sozu_command_lib::config::ClusterConfig::Http(http) => {
                (&mut http.health_check, &mut http.health_check_header_files)
            }
            sozu_command_lib::config::ClusterConfig::Tcp(tcp) => {
                (&mut tcp.health_check, &mut tcp.health_check_header_files)
            }
        };
        if cold && !files.is_empty() {
            *health_check = None;
        }
        files.clear();
    }
    stripped
}

/// Reload the static configuration from the file at `path`.
///
/// The empty path is the file of the configuration in use, which is read again:
/// a client reloads to have its changes to that file applied, or a certificate
/// revocation list that the file names. `None` is the cold start, which applies
/// the configuration in memory: it was read from that file a moment ago.
///
/// A file that does not load leaves everything as it is.
///
/// Returns whether a task now owns the answer: the client, and the systemd
/// `READY=1` of a client-driven reload, are then answered when it finishes.
/// `false` means everything was answered before returning.
pub fn load_static_config(
    server: &mut Server,
    mut client: OptionalClient,
    path: Option<&str>,
) -> bool {
    let started_at = server.now();
    let new_config;

    let is_plain_reload = path == Some("");
    let path = path.map(|path| match path {
        "" => server.config.config_path.to_owned(),
        path => path.to_owned(),
    });
    let config = match path.as_deref() {
        Some(path) => {
            info!("loading static configuration at path {}", path);
            match Config::load_from_path(path) {
                Ok(loaded) => {
                    new_config = loaded;
                    &new_config
                }
                Err(config_err) => {
                    // A client chose the moment, and with `sozu reload --file
                    // <path>` the file. Panicking on it took the MAIN process down
                    // and orphaned every worker over an unreadable or malformed file.
                    // Report it the way the `generate_config_messages` failure
                    // below already does: audit the attempt when a client made
                    // it, then fail that client and leave the fleet untouched.
                    let reason = format!("cannot load configuration from '{path}': {config_err}");
                    error!("{}", reason);
                    audit_refused_reload(
                        server,
                        &client,
                        format!("config:{path}"),
                        config_error_code(&config_err),
                        config_err.to_string(),
                    );
                    client.finish_failure(reason);
                    return false;
                }
            }
        }
        None => {
            debug_assert!(client.is_none(), "a client reloads a file");
            info!("applying the static configuration read at start");
            &server.config
        }
    };

    client.return_processing(format!(
        "Reloading static configuration at path {}",
        config.config_path
    ));

    let audit_target = format!("config:{}", config.config_path);

    // A configuration may name `value_file` headers: their values are read
    // now, before anything is applied, and sent only by the protected path once
    // every worker acknowledged the capability query. A client-driven reload
    // runs that path as soon as its generic part succeeded. A cold start
    // (`client == None`) keeps the values in the protected runtime until the
    // startup tasks are over; the saved state may take a cluster over before.
    let cold = client.is_none();
    let mut reload_protected = None;
    let mut value_free_config = None;
    match super::protected::read_reload_orders(config) {
        Ok(orders) if orders.is_empty() => {}
        Ok(orders) => {
            reload_protected = Some(orders);
            value_free_config = Some(without_header_files(config, cold));
        }
        Err(reason) if cold => {
            // Nothing secret-bearing is sent, the cold `READY=1` never fires,
            // and the rest of the configuration applies as a headerless start.
            error!(
                "could not read the health check header values, startup cannot become ready: {}",
                reason
            );
            server.protected.fail_cold_start();
            value_free_config = Some(without_header_files(config, cold));
        }
        Err(reason) => {
            let reason = format!("could not read the health check header values: {reason}");
            audit_refused_reload(
                server,
                &client,
                audit_target,
                AuditErrorCode::InvalidInput,
                reason.to_owned(),
            );
            client.finish_failure(reason);
            return false;
        }
    }
    let file_backed: std::collections::HashSet<String> = reload_protected
        .iter()
        .flatten()
        .map(|order| order.cluster_id.to_owned())
        .collect();
    // A client-driven reload carries its orders in the task that applies the
    // generic part; a cold start hands them to the protected runtime.
    let mut reload = None;
    match (reload_protected, client.as_ref().map(|c| c.token)) {
        (Some(orders), Some(token)) => {
            reload = Some(Box::new(super::protected::ReloadProtected::new(
                token,
                orders,
                (!is_plain_reload).then(|| config.clone()),
            )));
        }
        (Some(orders), None) => server.protected.hold_cold_orders(orders),
        (None, _) => {}
    }

    let config_messages = match value_free_config
        .as_ref()
        .unwrap_or(config)
        .generate_config_messages()
    {
        Ok(messages) => messages,
        Err(config_err) => {
            // No task is created before this point on purpose: a task created
            // and never scattered to would be released on the next tick with
            // `expected_responses == 0` and answer the client a second time,
            // contradicting the failure below.

            audit_refused_reload(
                server,
                &client,
                audit_target,
                config_error_code(&config_err),
                config_err.to_string(),
            );
            client.finish_failure(format!("could not generate new config: {config_err}"));
            return false;
        }
    };

    // sozu#1313: bounded deadline, scaled to the number of entries this reload
    // is about to scatter. `Timeout::None` left the task — and the client —
    // waiting forever on an answer a killed worker could never send.
    let timeout = bulk_replay_timeout(server.config.worker_timeout, config_messages.len());
    let mut next_request_index = config_messages.len();
    let mut orders: Vec<(usize, Request)> = config_messages
        .into_iter()
        .enumerate()
        .map(|(request_index, message)| (request_index, message.content))
        .collect();
    let replacements = FrontendReplacements::take_from(&server.state, &mut orders);
    // A reload can open a frontend that a command had protected: say so at `warn!`.
    for reason in replacements.moved.iter().chain(&replacements.held_back) {
        warn!("{}", reason);
        client.return_processing(reason);
    }
    let frontends = replacements.count();
    if frontends.replaced > 0 {
        warn!(
            "the configuration replaces {} HTTP or HTTPS frontends that differ from it",
            frontends.replaced
        );
    }
    let task_id = server.new_task(
        Box::new(LoadStaticConfigTask {
            gatherer: PerEntryGatherer::default(),
            client_token: client.as_ref().map(|c| c.token),
            audit: client.as_ref().map(|c| ReloadAudit {
                author: c.identity.clone(),
                started_at,
                target: audit_target.to_owned(),
                extras: AuditExtras::default(),
            }),
            frontends,
            reload,
            notify_ready: client.is_some(),
        }),
        timeout,
    );

    // Requests the loop applies, in order, then the clusters it held back, then the
    // replacements: a route that moves finds the backends of its new cluster.
    let mut deferral = PortConflictDeferral::default();
    let mut pending = std::collections::VecDeque::from(orders);
    let mut replacements = replacements.orders;
    let mut released = false;
    loop {
        let Some((request_index, mut request)) = pending.pop_front() else {
            if released {
                break;
            }
            released = true;
            for held in std::mem::take(&mut deferral).into_held() {
                pending.push_back((next_request_index, held));
                next_request_index += 1;
            }
            // Each keeps the index of its declaration, which no other order has.
            pending.extend(std::mem::take(&mut replacements));
            continue;
        };
        // The probes and the held values of a cluster whose headers come from
        // files stay what they are, whole, until its protected change is
        // confirmed; the new headers never travel in a generic order.
        if let Some(
            RequestType::AddCluster(cluster) | RequestType::AddClusterWithRequestLatency(cluster),
        ) = request.request_type.as_mut()
            && file_backed.contains(cluster.cluster_id.as_str())
        {
            cluster.health_check = server
                .state
                .clusters
                .get(cluster.cluster_id.as_str())
                .and_then(|current| current.health_check.to_owned());
        }
        if !released {
            match deferral.admit(&server.state, request) {
                Some(admitted) => request = admitted,
                None => continue,
            }
        }
        // A listener the state already holds is refused below as existing,
        // which leaves every other change to it unapplied. Its client
        // authentication policy is the exception: a CRL or CA bundle must be
        // refreshable by a reload, so it goes out as a patch instead.
        if let Some(
            RequestType::AddHttpsListener(listener)
            | RequestType::AddHttpsListenerWithClientAuth(listener),
        ) = &request.request_type
            && let Some(patch) = server.state.client_auth_refresh(listener)
        {
            info!(
                "reload refreshes the client authentication policy of HTTPS listener {}",
                listener.address
            );
            request = RequestType::update_https_listener(patch).into();
        }
        // sozu#1301: skip an unbuildable listener at boot without reserving its
        // address, so a corrected reload can still add it. sozu#1313: skip a
        // frontend the workers' router refuses, so it never enters the state
        // the master persists and replays. Fail-open — one bad entry does not
        // stop the others (matches the dispatch-error skip below), it just
        // never enters ConfigState. The `warn!` is not redundant with the
        // `return_processing`: at startup there is no client (`client == None`,
        // see the audit comment above) and the processing line goes nowhere.
        if let Some(reason) = (request.request_type.as_mut())
            .and_then(|request_type| gate_file_entry(&server.state, request_type).err())
        {
            warn!("Skipping invalid config entry: {}", reason);
            client.return_processing(format!("Skipping invalid config entry: {reason}"));
            continue;
        }
        let inverse = undo_of_entry(&server.state, &request);
        if let Err(error) = server.state.dispatch(&request) {
            // `warn!` as well as `return_processing`: at startup there is no
            // client, so the log line is the only trace of the skipped entry.
            warn!("Skipping a config entry the state refused: {:#}", error);
            client.return_processing(format!("Could not execute request on state: {error:#}"));
            continue;
        }
        // The values held for a cluster follow the metadata the state now
        // holds, exactly as for a live order.
        align_protected_journal(server, &request);

        if let &Some(RequestType::AddCertificate(_)) = &request.request_type {
            debug!("config generated AddCertificate( ... )");
        } else {
            debug!("config generated {:?}", request);
        }

        scatter_accepted_entry(server, request, inverse, task_id, request_index);
    }

    // Attempt-time audit, as for any order that goes to the workers: `ok` says
    // that the main process took the file. The task writes how it ended.
    if let Some(client_ref) = client.as_deref() {
        let (verb, counter) = audit_verb!("configuration_reloaded");
        audit_emit_inline(
            server,
            client_ref,
            EventKind::ConfigurationReloaded,
            verb,
            counter,
            audit_target,
            AuditResult::Ok,
            AuditExtras::default(),
        );
    }
    true
}

impl GatheringTask for LoadStaticConfigTask {
    fn client_token(&self) -> Option<Token> {
        self.client_token
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        &mut self.gatherer
    }

    fn snapshot(&self, timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        // The clear values of a reload have no wire form: a main upgrade waits.
        if self.reload.is_some() {
            return Err(TaskSnapshotError::ProtectedTransactionInFlight);
        }
        Ok(TaskSnapshot::Request(Box::new(
            RequestTaskSnapshot::LoadStaticConfig {
                gatherer: self.gatherer.clone(),
                client_token: self.client_token.map(|token| token.0),
                audit: self
                    .audit
                    .as_ref()
                    .map(|audit| ReloadAuditSnapshot::capture(audit, timing))
                    .transpose()?,
                frontends: self.frontends,
            },
        )))
    }

    fn on_finish(
        mut self: Box<Self>,
        server: &mut Server,
        client: &mut OptionalClient,
        timed_out: bool,
    ) {
        // PRECONDITION: the gatherer ran to completion — either every expected
        // worker answered, or the bounded deadline of `bulk_replay_timeout`
        // fired.
        debug_assert!(
            timed_out || self.gatherer.has_finished(),
            "LoadStaticConfigTask::on_finish: must be finished (ok+errors >= expected) unless timed out"
        );
        // sozu#1313: revert every entry NO worker acknowledged before reporting.
        // The reload path had the same hole as the replay path — an entry the
        // whole fleet rejected stayed in the main-process state and was
        // re-persisted by the next `SaveState`.
        let origin = match self.client_token {
            Some(_) => Origin::Client,
            None => Origin::ConfigurationFile,
        };
        let (reverted, kept) = revert_unacknowledged(server, &self.gatherer, timed_out, origin);
        let kept = kept_unconfirmed(kept, origin);
        server.mark_state_changed(self.client_token.is_some());
        // Snapshot the failure tally before the loop consumes `responses`; the
        // failure-message list built below must contain exactly one entry per
        // counted error. Read only inside the post-loop assert (ungated, E0425).
        let errors_before = self.gatherer.inner.errors;
        let mut messages = vec![];
        let mut refusals = vec![];
        for (worker_id, response) in &self.gatherer.inner.responses {
            match ResponseStatus::try_from(response.status) {
                Ok(ResponseStatus::Failure) => {
                    messages.push(format!("worker {worker_id}: {}", response.message));
                    // As in `worker_answers`: a `,` or a `=` of a worker cannot
                    // forge a column of the line.
                    let refusal = sanitize_for_audit_kv(&response.message);
                    refusals.push(format!("{worker_id}: {refusal}"));
                }
                Ok(ResponseStatus::Ok) | Ok(ResponseStatus::Processing) => {}
                Err(e) => warn!("error decoding response status: {}", e),
            }
        }
        // INVARIANT: the gatherer's `errors` counter (incremented in
        // `on_message` for every Failure status) must match the number of
        // failure lines we just collected from the same `Failure` responses.
        // A mismatch means the counter and the response log disagree on how
        // many workers rejected the config.
        debug_assert_eq!(
            messages.len(),
            errors_before,
            "LoadStaticConfig failure-message count must equal the gatherer error tally"
        );
        let mut audit = self.audit.take();
        if let Some(audit) = audit.as_mut() {
            audit.orders_ended(server, &self.gatherer.inner, timed_out, &refusals, reverted);
        }

        // A timeout is a failure, never a success: some workers were never
        // heard from, so the reload did not provably apply everywhere.
        if self.gatherer.inner.errors > 0 || timed_out {
            if let Some(audit) = audit {
                audit.write(server);
            }
            client.finish_failure(format!(
                "\nloading static configuration failed: {} OK, {} errors, timed_out: {}, \
                 reverted entries: {}{}{}:\n- {}",
                self.gatherer.inner.ok,
                self.gatherer.inner.errors,
                timed_out,
                reverted,
                kept,
                self.frontends,
                messages.join("\n- ")
            ));
        } else {
            let tally = format!(
                "{} ok, {} errors{}",
                self.gatherer.inner.ok, self.gatherer.inner.errors, self.frontends,
            );
            if let Some(mut reload) = self.reload.take() {
                // The client, systemd and the audit trail hear nothing until
                // every protected change is decided.
                reload.orders_applied(tally, audit);
                server.update_counts();
                super::protected::begin_reload_protected(server, client, reload);
                return;
            }
            if let Some(audit) = audit {
                audit.write(server);
            }
            client.finish_ok(format!("Successfully loaded the config: {tally}"));
        }

        server.update_counts();
        if self.notify_ready {
            notify_ready();
        }
    }
}

// =========================================================
// Audit trail (control-plane mutations)

/// Outcome of a control-plane mutation, formatted into the structured
/// audit log line.
#[derive(Clone, Copy)]
pub(crate) enum AuditResult {
    Ok,
    Err,
}

impl AuditResult {
    fn as_str(self) -> &'static str {
        match self {
            AuditResult::Ok => "ok",
            AuditResult::Err => "err",
        }
    }
}

impl std::fmt::Display for AuditResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured failure reason. Exists so SIEM alerts can group-by without
/// grepping free-form error strings. Paired with `result=err` in the
/// audit line; omitted for `result=ok`.
///
/// `PeerCredUnavailable` and `Other` are reserved — they fire once the
/// callers that need them land (SO_PEERCRED failure audit, catch-all
/// emit path). Suppressing dead-code warnings keeps the taxonomy stable
/// as we wire them up.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) enum AuditErrorCode {
    /// `state.dispatch` rejected the request on the main process.
    DispatchError,
    /// One or more workers returned `Failure` during fan-out.
    WorkerFailure,
    /// Fan-out timed out before every worker responded.
    WorkerTimeout,
    /// `SO_PEERCRED` returned no credentials; actor attribution missing.
    PeerCredUnavailable,
    /// Operator supplied invalid input (e.g. malformed logging filter).
    InvalidInput,
    /// I/O error on state save/load (disk full, permission denied, parse).
    IoError,
    /// Generic bucket for anything that doesn't fit the above. Prefer
    /// adding a new variant over reusing this.
    Other,
    /// The client named a path that only a peer holding the rights of the
    /// main process may make it open (`confine`, `crates/bin/src/command/paths.rs`).
    PathNotPermitted,
    /// `command_allowed_uids` does not list the UID of the client.
    UidNotPermitted,
}

impl AuditErrorCode {
    fn as_str(self) -> &'static str {
        match self {
            AuditErrorCode::DispatchError => "dispatch_error",
            AuditErrorCode::WorkerFailure => "worker_failure",
            AuditErrorCode::WorkerTimeout => "worker_timeout",
            AuditErrorCode::PeerCredUnavailable => "peer_cred_unavailable",
            AuditErrorCode::InvalidInput => "invalid_input",
            AuditErrorCode::IoError => "io_error",
            AuditErrorCode::Other => "other",
            AuditErrorCode::PathNotPermitted => "path_not_permitted",
            AuditErrorCode::UidNotPermitted => "uid_not_permitted",
        }
    }
}

impl std::fmt::Display for AuditErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Worker fan-out outcome, rendered in the completion audit line.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) enum FanoutStatus {
    /// Every expected worker acknowledged with Ok.
    Ok,
    /// Some workers reported Failure; others were Ok.
    Partial,
    /// Fan-out didn't reach all workers within the deadline.
    Timeout,
    /// No workers expected (local-main-only request).
    LocalOnly,
}

impl FanoutStatus {
    fn as_str(self) -> &'static str {
        match self {
            FanoutStatus::Ok => "ok",
            FanoutStatus::Partial => "partial",
            FanoutStatus::Timeout => "timeout",
            FanoutStatus::LocalOnly => "local_only",
        }
    }
}

impl std::fmt::Display for FanoutStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Worker fan-out summary attached to completion-time audit emissions.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct FanoutSummary {
    status: FanoutStatus,
    workers_ok: u32,
    workers_err: u32,
    workers_expected: u32,
}

impl FanoutSummary {
    fn of(gatherer: &DefaultGatherer, timed_out: bool) -> Self {
        let (ok, errors) = (gatherer.ok, gatherer.errors);
        let expected = gatherer.expected_responses;
        let status = if timed_out {
            FanoutStatus::Timeout
        } else if errors > 0 {
            FanoutStatus::Partial
        } else if expected == 0 {
            FanoutStatus::LocalOnly
        } else {
            FanoutStatus::Ok
        };
        // INVARIANT: `LocalOnly` means no worker was scattered to, so there
        // can be no per-worker tallies. If a worker answered while the status
        // says local-only, the expected-count accounting drifted.
        debug_assert!(
            !matches!(status, FanoutStatus::LocalOnly) || (ok == 0 && errors == 0),
            "LocalOnly fanout must have zero worker ok/err tallies"
        );
        Self {
            status,
            workers_ok: u32::try_from(ok).unwrap_or(u32::MAX),
            workers_err: u32::try_from(errors).unwrap_or(u32::MAX),
            workers_expected: u32::try_from(expected).unwrap_or(u32::MAX),
        }
    }
}

/// Optional audit-line fields populated at completion time or when a
/// failure reason is known. Defaulted to all-`None` at `AuditEntry`
/// construction so the existing build sites don't all need to set them;
/// emitters that know these values fill them in via helper constructors
/// before calling [`audit_emit`] / [`audit_emit_inline`].
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct AuditExtras {
    /// Wall-clock milliseconds between request acceptance and audit emission.
    pub(crate) elapsed_ms: Option<u64>,
    /// Structured failure reason. Set only on `AuditResult::Err` paths.
    pub(crate) error_code: Option<AuditErrorCode>,
    /// Worker fan-out outcome. Set on completion-time emissions.
    pub(crate) fanout: Option<FanoutSummary>,
    /// Short truncated failure detail — mirrors `finish_failure` message.
    pub(crate) reason: Option<String>,
    /// Truncated hex-encoded SHA-256 fingerprint of the proto `Request`
    /// bytes, for dedupe / replay detection. First 16 hex chars (64 bits).
    /// Set for verbs that flow through `worker_request`; `None` for inline
    /// verbs that don't carry a payload worth hashing.
    pub(crate) request_sha256: Option<String>,
    /// Operator-supplied `SetMetricDetail.client_id` (the lease key). Set
    /// only for the `MetricDetailChanged` audit verb. Distinct from the
    /// connection-scoped `ClientIdentity::id` rendered in the outer audit
    /// envelope: this one identifies the lease, that one identifies the
    /// command-socket caller. Rendered as a dedicated `lease_id=…` field
    /// so attacker-supplied `:` / `=` cannot smuggle a fake column.
    pub(crate) metric_detail_lease_id: Option<String>,
    /// Operator-supplied `SetMetricDetail.reason`. Free-form human note.
    /// Sanitised via [`sanitize_for_audit_kv`] (control bytes + `,` + `=`
    /// stripped) and truncated to [`AUDIT_REASON_MAX_CHARS`].
    pub(crate) metric_detail_reason: Option<String>,
    /// The clusters that share the requests of the frontend that the order
    /// adds or replaces, each with its weight: `blue:95;green:5`
    /// (sozu-proxy/sozu#2009). A rollout is a sequence of orders on one
    /// frontend that differ by this alone. `None` for every other order,
    /// whose cluster is `AuditEntry::cluster_id`.
    pub(crate) weighted_clusters: Option<String>,
}

impl AuditExtras {
    /// Fill in the fields of a completion-time line, which says how the order
    /// ended on the workers, and return its result. `answers` is what they
    /// said, the reason of a failure.
    fn complete(
        &mut self,
        elapsed_ms: u64,
        gatherer: &DefaultGatherer,
        timed_out: bool,
        answers: &[String],
    ) -> AuditResult {
        let fanout = FanoutSummary::of(gatherer, timed_out);
        let error_code = match fanout.status {
            FanoutStatus::Ok | FanoutStatus::LocalOnly => None,
            FanoutStatus::Partial => Some(AuditErrorCode::WorkerFailure),
            FanoutStatus::Timeout => Some(AuditErrorCode::WorkerTimeout),
        };
        self.elapsed_ms = Some(elapsed_ms);
        self.fanout = Some(fanout);
        self.error_code = error_code;
        match error_code {
            None => AuditResult::Ok,
            Some(_) => {
                self.reason = Some(answers.join(", "));
                AuditResult::Err
            }
        }
    }
}

/// A control-plane mutation, broken down into the pieces the audit trail
/// needs (event kind, verb name for the log, the matching counter key, and
/// the optional target identifiers populated on the emitted [Event]).
#[derive(Debug)]
struct AuditEntry {
    /// The event that tells the subscribers. `None` for a verb that has none:
    /// its trace is its counter and its line.
    kind: Option<EventKind>,
    /// Stable verb tag rendered inside the audit `Command(verb=...)` block.
    /// Always a static string.
    verb: &'static str,
    /// Pre-built `config.<verb>` counter key. Stored as a `&'static str` so
    /// `count!` can route it through statsd without a verb→key dispatch
    /// table — the construction sites pair `verb` and `counter` at a single
    /// site, eliminating drift.
    counter: &'static str,
    cluster_id: Option<String>,
    backend_id: Option<String>,
    address: Option<sozu_command_lib::proto::command::SocketAddress>,
    /// Free-form target descriptor for the audit log, e.g. `"address:127.0.0.1:8080"`
    /// or `"cluster:my-cluster"`. Captures whichever identifier is meaningful
    /// for the verb.
    target: String,
    /// Optional timing / error_code / fanout / reason fields. Defaulted at
    /// construction; populated via [`AuditEntry::with_extras`] on the hot
    /// paths that care.
    extras: AuditExtras,
}

impl AuditEntry {
    /// The entry of a verb that has no event.
    fn without_event((verb, counter): (&'static str, &'static str), target: String) -> Self {
        Self {
            kind: None,
            verb,
            counter,
            cluster_id: None,
            backend_id: None,
            address: None,
            target,
            extras: AuditExtras::default(),
        }
    }
}

/// Truncated SHA-256 request fingerprint for dedupe / correlation.
/// Render-only helper; see [`audit_log_context!`] for inclusion.
const AUDIT_REASON_MAX_CHARS: usize = 256;

/// Hard cap on the rendered length of `lease_id` (operator-supplied
/// `SetMetricDetail.client_id`) in the audit log. The legitimate TUI
/// format is `top:<pid>:<8-hex>` ≤ 24 bytes; 64 leaves headroom for
/// other operator-side scrapers while keeping the audit line bounded.
const AUDIT_LEASE_ID_MAX_CHARS: usize = 64;

/// Compile-time sozu version tag — rendered in every audit line so
/// operators correlate which binary emitted which log during upgrades.
const SOZU_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Build-time short git SHA, embedded by `crates/bin/build.rs`. Falls back to
/// `"unknown"` on builds outside a git tree (vendored tarballs, sysroots).
/// Together with `sozu_version` it pins which exact commit emitted a
/// given audit line — useful when a regression lands between the same
/// semver tag.
const SOZU_BUILD_GIT_SHA: &str = env!("SOZU_BUILD_GIT_SHA");

/// Render an actor role hint for SOC scanning. Rule:
/// - `uid == 0`         → `root`     (super-user, P1 alert)
/// - `1 <= uid < 1000`  → `system`   (service account, expected daemons)
/// - `uid >= 1000`      → `user`     (normal interactive operator)
/// - missing            → `unknown`  (SO_PEERCRED unavailable)
///
/// `1000` is the conventional Linux NSS uid floor for human accounts.
/// Operators on systems with a different convention (BSD, macOS) get the
/// same buckets — the labels are advisory, the raw `actor_uid` is still
/// authoritative.
pub(crate) fn actor_role(uid: Option<u32>) -> &'static str {
    match uid {
        None => "unknown",
        Some(0) => "root",
        Some(u) if u < 1000 => "system",
        Some(_) => "user",
    }
}

/// Render a `SystemTime` as an RFC 3339 / ISO 8601 timestamp at UTC
/// (`YYYY-MM-DDTHH:MM:SS.ffffffZ`). std-only — uses Howard Hinnant's
/// `civil_from_days` algorithm so we don't pull in `chrono` / `time`.
///
/// Six-digit fractional seconds (microseconds) — matches what most SIEM
/// stacks expect and avoids the precision overhead of nanoseconds.
pub(crate) fn rfc3339_utc(t: std::time::SystemTime) -> String {
    let dur = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let micros = dur.subsec_micros();

    let days = secs.div_euclid(86_400);
    let sec_of_day = secs.rem_euclid(86_400) as u32;
    let hh = sec_of_day / 3600;
    let mm = (sec_of_day / 60) % 60;
    let ss = sec_of_day % 60;

    // Hinnant's civil_from_days — `days` is days since 1970-01-01.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };

    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{micros:06}Z")
}

/// The listener an `Update*Listener` patch resolves to: the only one on
/// `address`, whatever its interface, or `None` when several share it.
fn sole_listener_at<V>(
    listeners: &std::collections::BTreeMap<sozu_command_lib::listener_key::ListenerKey, V>,
    address: sozu_command_lib::proto::command::SocketAddress,
) -> Option<&V> {
    let address = std::net::SocketAddr::from(address);
    let mut matching = listeners
        .iter()
        .filter(|(key, _)| key.address == address)
        .map(|(_, listener)| listener);
    let first = matching.next();
    if matching.next().is_some() {
        return None;
    }
    first
}

/// The [AuditEntry] of an order on an HTTP or HTTPS frontend, `audited` being its
/// [`audit_verb!`].
fn audit_http_frontend(
    kind: EventKind,
    audited: (&'static str, &'static str),
    protocol: &str,
    frontend: &RequestHttpFrontend,
) -> AuditEntry {
    let (verb, counter) = audited;
    let weighted_clusters = (!frontend.weighted_clusters.is_empty()).then(|| {
        let clusters = frontend.weighted_clusters.iter();
        let shares: Vec<String> = clusters
            .map(|share| format!("{}:{}", share.cluster_id, share.weight))
            .collect();
        shares.join(";")
    });
    AuditEntry {
        kind: Some(kind),
        verb,
        counter,
        target: format!(
            "frontend:{protocol}:{}:{}",
            frontend.hostname, frontend.address
        ),
        cluster_id: frontend.cluster_id.clone(),
        backend_id: None,
        address: Some(frontend.address),
        extras: AuditExtras {
            weighted_clusters,
            ..AuditExtras::default()
        },
    }
}

/// Build the [AuditEntry] for a control-plane request, or `None` for a request
/// that has no line, or whose handler writes its own. Every request is named
/// here, so a new one does not compile until someone decides.
///
/// `state` is used to snapshot the pre-change listener config for
/// `UpdateHttp/Https/TcpListener` so the audit line can show
/// `field=old→new` pairs. Passing the `ConfigState` by reference stays
/// cheap because only the UpdateListener arms look anything up.
fn audit_entry_for(
    request: &RequestType,
    state: &sozu_command_lib::state::ConfigState,
) -> Option<AuditEntry> {
    match request {
        RequestType::AddCluster(cluster) | RequestType::AddClusterWithRequestLatency(cluster) => {
            let (verb, counter) = audit_verb!("cluster_added");
            Some(AuditEntry {
                kind: Some(EventKind::ClusterAdded),
                verb,
                counter,
                target: format!("cluster:{}", cluster.cluster_id),
                cluster_id: Some(cluster.cluster_id.to_owned()),
                backend_id: None,
                address: None,
                extras: AuditExtras::default(),
            })
        }
        RequestType::RemoveCluster(cluster_id) => {
            let (verb, counter) = audit_verb!("cluster_removed");
            Some(AuditEntry {
                kind: Some(EventKind::ClusterRemoved),
                verb,
                counter,
                target: format!("cluster:{cluster_id}"),
                cluster_id: Some(cluster_id.to_owned()),
                backend_id: None,
                address: None,
                extras: AuditExtras::default(),
            })
        }
        RequestType::AddHttpFrontend(frontend)
        | RequestType::AddHttpFrontendWithSilentClose(frontend)
        | RequestType::AddHttpFrontendWithAnswer(frontend)
        | RequestType::AddHttpFrontendWithPriority(frontend)
        | RequestType::AddHttpFrontendWithExtendedRedirect(frontend)
        | RequestType::AddHttpFrontendWithWeightedClusters(frontend)
        | RequestType::AddHttpFrontendWithHeaderPredicates(frontend) => {
            let verb = audit_verb!("http_frontend_added");
            Some(audit_http_frontend(
                EventKind::FrontendAdded,
                verb,
                "http",
                frontend,
            ))
        }
        RequestType::AddHttpsFrontend(frontend)
        | RequestType::AddHttpsFrontendWithSilentClose(frontend)
        | RequestType::AddHttpsFrontendWithAnswer(frontend)
        | RequestType::AddHttpsFrontendWithPriority(frontend)
        | RequestType::AddHttpsFrontendWithExtendedRedirect(frontend)
        | RequestType::AddHttpsFrontendWithWeightedClusters(frontend)
        | RequestType::AddHttpsFrontendWithHeaderPredicates(frontend) => {
            let verb = audit_verb!("https_frontend_added");
            Some(audit_http_frontend(
                EventKind::FrontendAdded,
                verb,
                "https",
                frontend,
            ))
        }
        RequestType::AddTcpFrontend(frontend) => {
            let (verb, counter) = audit_verb!("tcp_frontend_added");
            Some(AuditEntry {
                kind: Some(EventKind::FrontendAdded),
                verb,
                counter,
                target: format!("frontend:tcp:{}:{}", frontend.cluster_id, frontend.address),
                cluster_id: Some(frontend.cluster_id.to_owned()),
                backend_id: None,
                address: Some(frontend.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::RemoveHttpFrontend(frontend)
        | RequestType::RemoveHttpFrontendWithHeaderPredicates(frontend) => {
            let verb = audit_verb!("http_frontend_removed");
            Some(audit_http_frontend(
                EventKind::FrontendRemoved,
                verb,
                "http",
                frontend,
            ))
        }
        RequestType::RemoveHttpsFrontend(frontend)
        | RequestType::RemoveHttpsFrontendWithHeaderPredicates(frontend) => {
            let verb = audit_verb!("https_frontend_removed");
            Some(audit_http_frontend(
                EventKind::FrontendRemoved,
                verb,
                "https",
                frontend,
            ))
        }
        RequestType::ReplaceHttpFrontend(ReplaceHttpFrontend { frontend, .. })
        | RequestType::ReplaceHttpFrontendWithWeightedClusters(ReplaceHttpFrontend {
            frontend,
            ..
        }) => {
            let verb = audit_verb!("http_frontend_replaced");
            Some(audit_http_frontend(
                EventKind::FrontendReplaced,
                verb,
                "http",
                frontend,
            ))
        }
        RequestType::ReplaceHttpsFrontend(ReplaceHttpFrontend { frontend, .. })
        | RequestType::ReplaceHttpsFrontendWithWeightedClusters(ReplaceHttpFrontend {
            frontend,
            ..
        }) => {
            let verb = audit_verb!("https_frontend_replaced");
            Some(audit_http_frontend(
                EventKind::FrontendReplaced,
                verb,
                "https",
                frontend,
            ))
        }
        RequestType::RemoveTcpFrontend(frontend) => {
            let (verb, counter) = audit_verb!("tcp_frontend_removed");
            Some(AuditEntry {
                kind: Some(EventKind::FrontendRemoved),
                verb,
                counter,
                target: format!("frontend:tcp:{}:{}", frontend.cluster_id, frontend.address),
                cluster_id: Some(frontend.cluster_id.to_owned()),
                backend_id: None,
                address: Some(frontend.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::AddUdpFrontend(frontend) => {
            let (verb, counter) = audit_verb!("udp_frontend_added");
            Some(AuditEntry {
                kind: Some(EventKind::FrontendAdded),
                verb,
                counter,
                target: format!("frontend:udp:{}:{}", frontend.cluster_id, frontend.address),
                cluster_id: Some(frontend.cluster_id.to_owned()),
                backend_id: None,
                address: Some(frontend.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::RemoveUdpFrontend(frontend) => {
            let (verb, counter) = audit_verb!("udp_frontend_removed");
            Some(AuditEntry {
                kind: Some(EventKind::FrontendRemoved),
                verb,
                counter,
                target: format!("frontend:udp:{}:{}", frontend.cluster_id, frontend.address),
                cluster_id: Some(frontend.cluster_id.to_owned()),
                backend_id: None,
                address: Some(frontend.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::AddCertificate(add) => {
            let (verb, counter) = audit_verb!("certificate_added");
            Some(AuditEntry {
                kind: Some(EventKind::CertificateAdded),
                verb,
                counter,
                target: format!("certificate:{}", add.address),
                cluster_id: None,
                backend_id: None,
                address: Some(add.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::RemoveCertificate(remove) => {
            let (verb, counter) = audit_verb!("certificate_removed");
            Some(AuditEntry {
                kind: Some(EventKind::CertificateRemoved),
                verb,
                counter,
                target: format!("certificate:{}:{}", remove.address, remove.fingerprint),
                cluster_id: None,
                backend_id: None,
                address: Some(remove.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::ReplaceCertificate(replace) => {
            let (verb, counter) = audit_verb!("certificate_replaced");
            // Compute the new cert's fingerprint from its PEM so the audit
            // trail records both the cert being removed AND the cert
            // replacing it. Forensic value: rotation pattern + detection of
            // substituted-cert attacks. Best-effort: on parse failure the
            // new fingerprint falls back to `"unknown"` rather than
            // aborting the audit emission.
            let new_fp =
                compute_certificate_fingerprint(replace.new_certificate.certificate.as_bytes())
                    .unwrap_or_else(|| "unknown".to_owned());
            Some(AuditEntry {
                kind: Some(EventKind::CertificateReplaced),
                verb,
                counter,
                target: format!(
                    "certificate:{}:old={}:new={}",
                    replace.address, replace.old_fingerprint, new_fp
                ),
                cluster_id: None,
                backend_id: None,
                address: Some(replace.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::ActivateListener(listener) => {
            let (verb, counter) = audit_verb!("listener_activated");
            Some(AuditEntry {
                kind: Some(EventKind::ListenerActivated),
                verb,
                counter,
                target: format!(
                    "listener:{:?}:{}",
                    listener.proxy(),
                    listener.listener_key()
                ),
                cluster_id: None,
                backend_id: None,
                address: Some(listener.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::DeactivateListener(listener) => {
            let (verb, counter) = audit_verb!("listener_deactivated");
            Some(AuditEntry {
                kind: Some(EventKind::ListenerDeactivated),
                verb,
                counter,
                target: format!(
                    "listener:{:?}:{}",
                    listener.proxy(),
                    listener.listener_key()
                ),
                cluster_id: None,
                backend_id: None,
                address: Some(listener.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::UpdateHttpListener(patch) => {
            let (verb, counter) = audit_verb!("http_listener_updated");
            // The listener the patch resolves to: the one on its address, or
            // none when several share it (the state refuses that patch).
            let current = sole_listener_at(&state.http_listeners, patch.address);
            Some(AuditEntry {
                kind: Some(EventKind::ListenerUpdated),
                verb,
                counter,
                target: format!(
                    "listener:http:{}:{}",
                    patch.address,
                    format_patch_diff_http(patch, current),
                ),
                cluster_id: None,
                backend_id: None,
                address: Some(patch.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::UpdateHttpsListener(patch)
        | RequestType::UpdateHttpsListenerWithClientAuth(patch) => {
            let (verb, counter) = audit_verb!("https_listener_updated");
            // The listener the patch resolves to: the one on its address, or
            // none when several share it (the state refuses that patch).
            let current = sole_listener_at(&state.https_listeners, patch.address);
            Some(AuditEntry {
                kind: Some(EventKind::ListenerUpdated),
                verb,
                counter,
                target: format!(
                    "listener:https:{}:{}",
                    patch.address,
                    format_patch_diff_https(patch, current),
                ),
                cluster_id: None,
                backend_id: None,
                address: Some(patch.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::UpdateTcpListener(patch) => {
            let (verb, counter) = audit_verb!("tcp_listener_updated");
            // The listener the patch resolves to: the one on its address, or
            // none when several share it (the state refuses that patch).
            let current = sole_listener_at(&state.tcp_listeners, patch.address);
            Some(AuditEntry {
                kind: Some(EventKind::ListenerUpdated),
                verb,
                counter,
                target: format!(
                    "listener:tcp:{}:{}",
                    patch.address,
                    format_patch_diff_tcp(patch, current),
                ),
                cluster_id: None,
                backend_id: None,
                address: Some(patch.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::UpdateUdpListener(patch) => {
            let (verb, counter) = audit_verb!("udp_listener_updated");
            // The listener the patch resolves to: the one on its address, or
            // none when several share it (the state refuses that patch).
            let current = sole_listener_at(&state.udp_listeners, patch.address);
            Some(AuditEntry {
                kind: Some(EventKind::ListenerUpdated),
                verb,
                counter,
                target: format!(
                    "listener:udp:{}:{}",
                    patch.address,
                    format_patch_diff_udp(patch, current),
                ),
                cluster_id: None,
                backend_id: None,
                address: Some(patch.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::AddHttpListener(listener) => {
            let (verb, counter) = audit_verb!("http_listener_added");
            Some(AuditEntry {
                kind: Some(EventKind::ListenerAdded),
                verb,
                counter,
                target: format!("listener:http:{}", listener.listener_key()),
                cluster_id: None,
                backend_id: None,
                address: Some(listener.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::AddHttpsListener(listener)
        | RequestType::AddHttpsListenerWithClientAuth(listener) => {
            let (verb, counter) = audit_verb!("https_listener_added");
            Some(AuditEntry {
                kind: Some(EventKind::ListenerAdded),
                verb,
                counter,
                target: format!("listener:https:{}", listener.listener_key()),
                cluster_id: None,
                backend_id: None,
                address: Some(listener.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::AddTcpListener(listener) => {
            let (verb, counter) = audit_verb!("tcp_listener_added");
            Some(AuditEntry {
                kind: Some(EventKind::ListenerAdded),
                verb,
                counter,
                target: format!("listener:tcp:{}", listener.listener_key()),
                cluster_id: None,
                backend_id: None,
                address: Some(listener.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::AddUdpListener(listener) => {
            let (verb, counter) = audit_verb!("udp_listener_added");
            Some(AuditEntry {
                kind: Some(EventKind::ListenerAdded),
                verb,
                counter,
                target: format!("listener:udp:{}", listener.listener_key()),
                cluster_id: None,
                backend_id: None,
                address: Some(listener.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::RemoveListener(remove) => {
            let (verb, counter) = audit_verb!("listener_removed");
            Some(AuditEntry {
                kind: Some(EventKind::ListenerRemoved),
                verb,
                counter,
                target: format!("listener:{:?}:{}", remove.proxy(), remove.listener_key()),
                cluster_id: None,
                backend_id: None,
                address: Some(remove.address),
                extras: AuditExtras::default(),
            })
        }
        RequestType::SetHealthCheck(set) => Some(AuditEntry {
            cluster_id: Some(set.cluster_id.to_owned()),
            ..AuditEntry::without_event(
                audit_verb!("health_check_set"),
                format!("cluster:{}", set.cluster_id),
            )
        }),
        RequestType::RemoveHealthCheck(cluster_id) => Some(AuditEntry {
            cluster_id: Some(cluster_id.to_owned()),
            ..AuditEntry::without_event(
                audit_verb!("health_check_removed"),
                format!("cluster:{cluster_id}"),
            )
        }),
        RequestType::SetMaxConnectionsPerIp(limit) => Some(AuditEntry::without_event(
            audit_verb!("max_connections_per_ip_changed"),
            format!("max_connections_per_ip:{limit}"),
        )),
        RequestType::SetMaxConnectionsPerSubnet(limit) => Some(AuditEntry::without_event(
            audit_verb!("max_connections_per_subnet_changed"),
            format!("max_connections_per_subnet:{limit}"),
        )),
        RequestType::SetMaxConnectionAttempts(limit) => Some(AuditEntry::without_event(
            audit_verb!("max_connection_attempts_changed"),
            format!("max_connection_attempts:{limit}"),
        )),
        RequestType::CloseSessions(close) => {
            let mut target = format!("cluster:{}", close.cluster_id);
            if let Some(backend_id) = &close.backend_id {
                target.push_str(&format!(" backend:{backend_id}"));
            }
            if let Some(address) = &close.address {
                target.push_str(&format!(" address:{address}"));
            }
            Some(AuditEntry {
                cluster_id: Some(close.cluster_id.to_owned()),
                backend_id: close.backend_id.clone(),
                address: close.address,
                ..AuditEntry::without_event(audit_verb!("sessions_closed"), target)
            })
        }
        // No event for the orders on backends: the workers publish
        // `BACKEND_DOWN` and `BACKEND_UP`, which say if a backend answers. The
        // trail says who added or removed it.
        RequestType::AddBackend(backend) | RequestType::AddUnixBackend(backend) => {
            let mut target = format!(
                "cluster:{} backend:{} address:{}",
                backend.cluster_id, backend.backend_id, backend.address
            );
            // The workers connect to this path, and never to the address.
            if let Some(unix_path) = &backend.unix_path {
                target.push_str(&format!(" unix_path:{unix_path}"));
            }
            Some(AuditEntry {
                cluster_id: Some(backend.cluster_id.to_owned()),
                backend_id: Some(backend.backend_id.to_owned()),
                address: Some(backend.address),
                ..AuditEntry::without_event(audit_verb!("backend_added"), target)
            })
        }
        RequestType::RemoveBackend(backend) => Some(AuditEntry {
            cluster_id: Some(backend.cluster_id.to_owned()),
            backend_id: Some(backend.backend_id.to_owned()),
            address: Some(backend.address),
            ..AuditEntry::without_event(
                audit_verb!("backend_removed"),
                format!(
                    "cluster:{} backend:{} address:{}",
                    backend.cluster_id, backend.backend_id, backend.address
                ),
            )
        }),
        // The handlers of these verbs write their lines.
        RequestType::SaveState(_)
        | RequestType::LoadState(_)
        | RequestType::ReloadConfiguration(_)
        | RequestType::UpgradeMain(_)
        | RequestType::UpgradeWorker(_)
        | RequestType::SubscribeEvents(_)
        | RequestType::SoftStop(_)
        | RequestType::HardStop(_)
        | RequestType::Logging(_)
        | RequestType::ConfigureMetrics(_)
        | RequestType::SetMetricDetail(_)
        | RequestType::SetProtectedHealthCheck(_) => None,
        // These read, and change nothing.
        RequestType::ListWorkers(_)
        | RequestType::ListFrontends(_)
        | RequestType::ListListeners(_)
        | RequestType::Status(_)
        | RequestType::CountRequests(_)
        | RequestType::QueryClusterById(_)
        | RequestType::QueryClustersByDomain(_)
        | RequestType::QueryClustersHashes(_)
        | RequestType::QueryMetrics(_)
        | RequestType::QueryCertificatesFromTheState(_)
        | RequestType::QueryCertificatesFromWorkers(_)
        | RequestType::QueryHealthChecks(_)
        | RequestType::QueryMaxConnectionsPerIp(_)
        | RequestType::QueryMaxConnectionsPerSubnet(_)
        | RequestType::QueryProtectedHealthCheckSupport(_) => None,
        // The main process does nothing for a client that sends these.
        RequestType::LaunchWorker(_)
        | RequestType::ReturnListenSockets(_)
        | RequestType::ListenerHandoff(_)
        | RequestType::ProtectedHealthCheckOrder(_) => None,
    }
}

/// Bump the per-verb counter, queue the [Event] for fan-out to subscribed
/// clients, and write the structured audit log line at `info!` level. Used
/// by every control-plane mutation handler.
///
/// `client` is the session of the author, or the identity their task kept
/// ([`author_of`]).
fn audit_emit(
    server: &mut Server,
    client: &ClientIdentity,
    entry: AuditEntry,
    result: AuditResult,
) {
    // PRECONDITION: the verb tag and its counter key are non-empty. Both come
    // from `audit_verb!` string literals; an empty `counter` would silently
    // collapse every audited verb onto one metric series, and an empty `verb`
    // would render an unattributable audit line. Bumping the counter exactly
    // once per emission is the metric contract dashboards rely on.
    debug_assert!(
        !entry.counter.is_empty() && !entry.verb.is_empty(),
        "audit entry must carry a non-empty verb tag and counter key"
    );
    let request_id = Ulid::generate();
    // `entry.counter` is the pre-built `config.<verb>` static-str key
    // chosen at the construction site (paired with `verb` via
    // `audit_verb!`), so dashboards see one counter per verb without a
    // verb→key dispatch table.
    count!(entry.counter, 1);

    let rendered = audit_log_context!(server, client, &request_id, &entry, result);
    info!("{}", rendered);
    // Mirror to the dedicated tamper-resistant sink when configured
    // (`config.audit_logs_target`). Best-effort; failures fall back to the
    // standard `info!` route above. Strip ANSI escapes before writing so
    // the dedicated file stays ASCII and SIEM-parseable even when colour
    // is enabled on stdout.
    server.append_audit_line(&strip_ansi(&rendered));

    // JSON-structured sink (`config.audit_logs_json_target`) — one
    // self-contained record per line, ready for Wazuh / Elastic / Loki
    // ingest without bespoke parser code.
    if server.audit_log_json_writer.is_some() {
        let json = audit_record_to_json(server, client, &request_id, &entry, result);
        server.append_audit_json(&json);
    }

    // Subscribers only see the proto Event; the verb / actor / request_id are
    // captured in the audit log line above (which is already structured).
    let Some(kind) = entry.kind else {
        return;
    };
    server.push_audit_event(Event {
        kind: kind as i32,
        cluster_id: entry.cluster_id,
        backend_id: entry.backend_id,
        address: entry.address,
        // Master-emitted audit events do not carry the
        // `metric_detail` transition; that field is populated by
        // workers via `WorkerResponse::Event` on lease-tick / worker-
        // arm transitions only. See `command.proto`'s `Event` and
        // `MetricDetailTransition` comments.
        metric_detail: None,
        worker_id: None,
    });
}

/// Write the line of a `SetProtectedHealthCheck` order, once it is decided:
/// nothing changed before, so there is no attempt-time line.
///
/// It carries no `request_sha256`, unlike that of any other order. This request
/// holds clear header values, and its fingerprint would let whoever reads the
/// trail check a guess at one of them.
pub(crate) fn audit_protected_health_check(
    server: &mut Server,
    author: &ClientIdentity,
    cluster_id: &str,
    started_at: Instant,
    outcome: Result<(), (AuditErrorCode, &str)>,
) {
    let target = format!("cluster:{cluster_id}");
    let mut entry = AuditEntry::without_event(audit_verb!("protected_health_check_set"), target);
    entry.cluster_id = Some(cluster_id.to_owned());
    entry.extras.elapsed_ms = Some(elapsed_ms(server, started_at));
    let result = match outcome {
        Ok(()) => AuditResult::Ok,
        Err((error_code, reason)) => {
            entry.extras.error_code = Some(error_code);
            entry.extras.reason = Some(reason.to_owned());
            AuditResult::Err
        }
    };
    audit_emit(server, author, entry, result);
}

/// Audit a worker-local `METRIC_DETAIL_CHANGED` transition. Workers emit
/// these via the `Event` channel when the polled lease janitor retires a
/// lease, or when the worker arm of `SetMetricDetail` applies / clears a
/// lease. The master folds them into the same audit log used for
/// operator-initiated transitions so SOC tooling sees a complete picture
/// of cardinality changes regardless of origin.
///
/// Distinct from [`audit_emit`] / [`audit_emit_inline`] because there is
/// no `ClientSession` behind the event: the actor is the worker itself.
/// The line uses a `worker_id=<id>` field in place of the
/// `actor_uid` / `actor_pid` / `client_id` block; everything else
/// (timestamps, sozu_version, fan-out to subscribers) matches the
/// canonical envelope. Both the text sink and the JSON sink receive a
/// record so SIEM ingest stays unified.
pub fn audit_worker_metric_detail_transition(
    server: &mut Server,
    worker_id: crate::command::server::WorkerId,
    transition: &sozu_command_lib::proto::command::MetricDetailTransition,
) {
    use sozu_command_lib::proto::command::MetricDetail;

    let (verb, counter) = audit_verb!("metric_detail_changed_worker_local");
    count!(counter, 1);

    let prev_label = MetricDetail::try_from(transition.previous_effective)
        .map(|m| format!("{m:?}"))
        .unwrap_or_else(|_| "<invalid>".into());
    let eff_label = MetricDetail::try_from(transition.effective)
        .map(|m| format!("{m:?}"))
        .unwrap_or_else(|_| "<invalid>".into());
    let kind_sanitized = sanitize_for_audit_kv(&transition.transition_kind);
    let target = format!("metric_detail:{prev_label}->{eff_label}");
    let now_ts = rfc3339_utc(std::time::SystemTime::now());

    // Truncate the optional lease client_id with the same cap used in the
    // operator-initiated audit line so SIEM consumers see a consistent
    // upper bound.
    let lease_id = transition.client_id.as_deref().map(|c| {
        let sanitized = sanitize_for_audit_kv(c);
        let truncated: String = sanitized.chars().take(AUDIT_LEASE_ID_MAX_CHARS).collect();
        truncated
    });
    // POSTCONDITION: the audit lease_id never exceeds the SIEM-visible cap.
    // The operator-initiated path applies the same `take(AUDIT_LEASE_ID_MAX_CHARS)`
    // bound; a worker-local line that slipped past it would give SOC tooling
    // an inconsistent upper bound across the two emission sites.
    debug_assert!(
        lease_id
            .as_deref()
            .is_none_or(|id| id.chars().count() <= AUDIT_LEASE_ID_MAX_CHARS),
        "worker-local audit lease_id must respect AUDIT_LEASE_ID_MAX_CHARS"
    );
    // The counter for this verb is bumped exactly once at entry (above).
    debug_assert!(
        !verb.is_empty() && !counter.is_empty(),
        "worker-local metric-detail audit must carry a non-empty verb/counter"
    );

    // Render the text-sink line. Match the operator-initiated envelope's
    // KV shape so a SOC analyst can correlate worker-local and operator
    // lines with a single regex. `worker_id` stands in for the
    // `client_id=<connection_id>` block since the worker is its own
    // actor.
    let mut text = format!(
        "[worker:{worker_id} request:- cluster:- backend:-]\tAUDIT\tCommand(ts={now_ts}, verb={verb}, \
         actor_uid=-, actor_gid=-, actor_pid=-, actor_role=worker, actor_user=sozu-worker, \
         actor_comm=sozu-worker, worker_id={worker_id}, socket=(worker-ipc), \
         target={target}, result=ok, transition_kind={kind_sanitized}",
    );
    if let Some(id) = lease_id.as_deref() {
        text.push_str(&format!(", lease_id={id}"));
    }
    text.push_str(&format!(
        ", sozu_version={SOZU_VERSION}, build_git_sha={SOZU_BUILD_GIT_SHA}, boot_generation={})",
        server.boot_generation,
    ));
    info!("{}", text);
    server.append_audit_line(&text);

    if server.audit_log_json_writer.is_some() {
        let mut record = serde_json::Map::new();
        record.insert("ts".to_owned(), serde_json::Value::String(now_ts.clone()));
        record.insert(
            "boot_generation".to_owned(),
            serde_json::json!(server.boot_generation),
        );
        record.insert(
            "verb".to_owned(),
            serde_json::Value::String(verb.to_owned()),
        );
        record.insert(
            "worker_id".to_owned(),
            serde_json::json!(worker_id.to_string()),
        );
        record.insert(
            "actor".to_owned(),
            serde_json::json!({
                "role": "worker",
                "comm": "sozu-worker",
            }),
        );
        record.insert(
            "target".to_owned(),
            serde_json::Value::String(target.clone()),
        );
        record.insert(
            "result".to_owned(),
            serde_json::Value::String("ok".to_owned()),
        );
        record.insert(
            "transition_kind".to_owned(),
            serde_json::Value::String(kind_sanitized.clone()),
        );
        record.insert(
            "previous_effective".to_owned(),
            serde_json::Value::String(prev_label.clone()),
        );
        record.insert(
            "effective".to_owned(),
            serde_json::Value::String(eff_label.clone()),
        );
        if let Some(id) = lease_id {
            record.insert("lease_id".to_owned(), serde_json::Value::String(id));
        }
        record.insert(
            "sozu_version".to_owned(),
            serde_json::Value::String(SOZU_VERSION.to_owned()),
        );
        record.insert(
            "build_git_sha".to_owned(),
            serde_json::Value::String(SOZU_BUILD_GIT_SHA.to_owned()),
        );
        server.append_audit_json(&serde_json::Value::Object(record).to_string());
    }
}

/// Build a single-line JSON record mirroring the audit line. Every top-level
/// key is always present, `null` when it has no value; a key of `extras` is
/// present only when it has one. Used by the dedicated JSON sink
/// (`audit_logs_json_target`). [`audit_worker_metric_detail_transition`] writes
/// a record of another shape there.
///
/// Schema sketch:
/// ```json
/// {
///   "ts": "<RFC3339 UTC>",
///   "boot_generation": <u32>,
///   "session_ulid": "...",
///   "request_ulid": "...",
///   "actor": {"uid": ..., "gid": ..., "pid": ..., "user": "...", "comm": "...", "role": "..."},
///   "client_id": ...,
///   "connect_ts": "<RFC3339 UTC>",
///   "socket": "...",
///   "verb": "...",
///   "target": "...",
///   "result": "ok|err",
///   "cluster_id": "..." or null,
///   "backend_id": "..." or null,
///   "sozu_version": "...",
///   "build_git_sha": "...",
///   "extras": {...}
/// }
/// ```
fn audit_record_to_json(
    server: &Server,
    client: &ClientIdentity,
    request_id: &Ulid,
    entry: &AuditEntry,
    result: AuditResult,
) -> String {
    use serde_json::{Value, json};
    let extras = {
        let mut map = serde_json::Map::new();
        if let Some(code) = entry.extras.error_code {
            map.insert("error_code".to_owned(), Value::String(code.to_string()));
        }
        if let Some(reason) = entry.extras.reason.as_deref() {
            // INFO-1: every untrusted free-form field that ships to the
            // JSON sink runs through `sanitize_for_audit` to match the
            // text-sink contract. `serde_json` would JSON-escape control
            // bytes correctly, but a SIEM that re-emits JSON to TSV/CSV
            // can resurrect literal `\t` / `\n` and a SOC analyst
            // grepping the flat egress would see forged columns.
            map.insert(
                "reason".to_owned(),
                Value::String(sanitize_for_audit(reason)),
            );
        }
        if let Some(elapsed) = entry.extras.elapsed_ms {
            map.insert("elapsed_ms".to_owned(), json!(elapsed));
        }
        if let Some(fanout) = entry.extras.fanout {
            map.insert(
                "fanout".to_owned(),
                json!({
                    "status": fanout.status.to_string(),
                    "workers_ok": fanout.workers_ok,
                    "workers_err": fanout.workers_err,
                    "workers_expected": fanout.workers_expected,
                }),
            );
        }
        if let Some(hash) = entry.extras.request_sha256.as_deref() {
            map.insert("request_sha256".to_owned(), Value::String(hash.to_owned()));
        }
        if let Some(lease_id) = entry.extras.metric_detail_lease_id.as_deref() {
            // Operator-controlled. Sanitise with the strict KV helper and
            // truncate so JSON consumers that re-emit flat (TSV/CSV) cannot
            // forge an adjacent column.
            let sanitized = sanitize_for_audit_kv(lease_id);
            let truncated: String = sanitized.chars().take(AUDIT_LEASE_ID_MAX_CHARS).collect();
            map.insert("lease_id".to_owned(), Value::String(truncated));
        }
        if let Some(detail_reason) = entry.extras.metric_detail_reason.as_deref() {
            let sanitized = sanitize_for_audit_kv(detail_reason);
            let truncated: String = sanitized.chars().take(AUDIT_REASON_MAX_CHARS).collect();
            map.insert("metric_detail_reason".to_owned(), Value::String(truncated));
        }
        if let Some(weighted_clusters) = entry.extras.weighted_clusters.as_deref() {
            map.insert(
                "weighted_clusters".to_owned(),
                Value::String(sanitize_for_audit_kv(weighted_clusters)),
            );
        }
        Value::Object(map)
    };
    // INFO-1: free-form attacker-influenced fields go through
    // `sanitize_for_audit` here even though `serde_json` would already
    // escape control bytes — defense in depth against SIEM pipelines
    // that decode JSON and re-emit flat (TSV/CSV/syslog), which
    // resurrects the literal control byte and re-opens the column-
    // smuggling primitive the text sink already defends against.
    let actor_user_sanitized = client.actor_user.as_deref().map(sanitize_for_audit);
    let actor_comm_sanitized = client.actor_comm.as_deref().map(sanitize_for_audit);
    let socket_sanitized = sanitize_for_audit(client.socket_path.as_ref());
    let target_sanitized = sanitize_for_audit(&entry.target);
    let verb_sanitized = sanitize_for_audit(entry.verb);
    let record = json!({
        "ts": rfc3339_utc(std::time::SystemTime::now()),
        "boot_generation": server.boot_generation,
        "session_ulid": client.session_ulid.to_string(),
        "request_ulid": request_id.to_string(),
        "actor": {
            "uid": client.actor_uid,
            "gid": client.actor_gid,
            "pid": client.actor_pid,
            "user": actor_user_sanitized,
            "comm": actor_comm_sanitized,
            "role": actor_role(client.actor_uid),
        },
        "client_id": client.id,
        "connect_ts": client.connect_ts_display(),
        "socket": socket_sanitized,
        "verb": verb_sanitized,
        "target": target_sanitized,
        "result": result.to_string(),
        "cluster_id": entry.cluster_id.as_deref().map(sanitize_for_audit),
        "backend_id": entry.backend_id.as_deref().map(sanitize_for_audit),
        "sozu_version": SOZU_VERSION,
        "build_git_sha": SOZU_BUILD_GIT_SHA,
        "extras": extras,
    });
    record.to_string()
}

/// Strip ANSI CSI escape sequences from `s`. Cheap single-pass parser —
/// recognises `\x1b[ ... m` (colour) and any other `\x1b[ ... <final>`
/// sequence. Returns `s.to_owned()` when no ESC byte is found so the common
/// no-colour path doesn't reallocate.
fn strip_ansi(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        // Swallow the `[`...final-byte CSI, or drop the lone ESC.
        if let Some('[') = chars.next() {
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        }
    }
    out
}

/// Same as [audit_emit] but synthesises the [AuditEntry] inline for verbs
/// whose request payload does not carry the relevant identifiers (e.g.
/// `Logging`, `ConfigureMetrics`, `ReloadConfiguration`). Caller MUST pair
/// `verb` and `counter` via `audit_verb!` so the two strings cannot drift.
#[allow(clippy::too_many_arguments)]
pub(crate) fn audit_emit_inline(
    server: &mut Server,
    client: &ClientIdentity,
    kind: EventKind,
    verb: &'static str,
    counter: &'static str,
    target: String,
    result: AuditResult,
    extras: AuditExtras,
) {
    audit_emit(
        server,
        client,
        AuditEntry {
            kind: Some(kind),
            verb,
            counter,
            target,
            cluster_id: None,
            backend_id: None,
            address: None,
            extras,
        },
        result,
    );
}

// =========================================================
// Worker request

#[derive(Debug)]
struct WorkerTask {
    pub client_token: Token,
    /// Who sent the order. They sign its completion audit line, and may have
    /// left by then: see [`author_of`].
    author: Option<ClientIdentity>,
    pub gatherer: DefaultGatherer,
    /// Wall-clock reference captured at `worker_request` entry. Used by
    /// [`WorkerTask::on_finish`] to compute `elapsed_ms` for the
    /// completion-time audit emission.
    started_at: Instant,
    /// Snapshot of the audit entry built from the request. Carried through
    /// the task so the completion-time audit line can attribute the verb
    /// and target. `None` for non-audited verbs (same filter as
    /// `audit_entry_for`).
    audit: Option<AuditEntry>,
    /// Inline-audit target for verbs whose audit factory does not produce
    /// a full `AuditEntry` (`ConfigureMetrics`, `SetMetricDetail`). The
    /// completion handler emits a second `audit_emit_inline` line with
    /// fan-out outcome attached. `None` for verbs that already carry an
    /// `AuditEntry` in `audit`.
    inline_audit: Option<InlineAuditTarget>,
    /// Operator-controlled SetMetricDetail audit fields (lease_id,
    /// reason) folded into the completion-time `AuditExtras` so the
    /// post-fanout audit row also carries the operator-supplied lease key
    /// and human note in their dedicated columns rather than smuggling
    /// them through `target`. `None` for any verb that is not
    /// `SetMetricDetail`.
    metric_detail_audit: Option<MetricDetailAuditFields>,
    /// `MetricsConfiguration::Clear` deferred-clear flag. When `true`, the
    /// completion handler wipes the master-side `METRICS` aggregator AFTER
    /// the audit row has been emitted. Done post-audit so the
    /// `count!(metrics_configured, 1)` increment driven by the audit row
    /// itself is not what the operator sees in `sozu metrics` immediately
    /// after `sozu metrics clear` — otherwise the master would be wiped,
    /// the audit would repopulate one counter, and the "wipes everything"
    /// contract would silently drift by exactly one row per clear.
    clear_master_metrics_on_finish: bool,
    /// Inverse of the request (sozu#1301/sozu#1314 rollback safety-net),
    /// computed by [`ConfigState::undo_for`] before the state takes it. When NO worker
    /// acknowledges the request — see [`should_rollback_fanout`] for the two
    /// triggers — [`WorkerTask::on_finish`] applies this to the main process's
    /// `ConfigState` to revert the committed change. `None` for requests
    /// without a defined inverse (they keep today's best-effort behavior).
    rollback: Option<Request>,
    /// This order's claim on [`Server::rollbacks`], which holds its revert back
    /// until every newer order on the same object has ended. `None` for an
    /// order without an inverse, and for a task restored by a main process
    /// upgrade, whose revert then runs on its own.
    rollback_ticket: Option<RollbackTicket>,
    /// The order changes nothing that a saved state holds
    /// (`RequestType::is_runtime_only`, `crates/command/src/request.rs`).
    runtime_only: bool,
}

/// Carry the per-verb metadata needed to emit a completion-time audit
/// row for verbs that don't go through `audit_entry_for`. Mirrors the
/// shape `audit_emit_inline` expects (both `verb` and `counter` are
/// `&'static str` produced together by the `audit_verb!` macro so they
/// can never drift).
#[derive(Debug)]
struct InlineAuditTarget {
    kind: EventKind,
    verb: &'static str,
    counter: &'static str,
    target: String,
}

/// Who signs the completion audit line of an order: the author its task kept,
/// or the client still connected when the task comes from a main process that
/// did not keep one. `None` when nobody sent the order.
fn author_of(kept: Option<ClientIdentity>, client: &OptionalClient) -> Option<ClientIdentity> {
    kept.or_else(|| client.as_deref().map(|client| client.identity.clone()))
}

/// Captured audit fields for `SetMetricDetail` whose operator-controlled
/// values flow into dedicated audit extras (NOT into `target`) so that
/// `:` / `=` / `,` smuggled by an attacker cannot forge an adjacent
/// audit column. `target` itself is kept master-controlled
/// (`metric_detail:<level>` only).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MetricDetailAuditFields {
    /// `metric_detail:<level>` — fully master-controlled (level is an enum).
    target: String,
    /// Operator-supplied `SetMetricDetail.client_id`. Sanitised at render
    /// time via [`sanitize_for_audit_kv`] and truncated to
    /// [`AUDIT_LEASE_ID_MAX_CHARS`].
    lease_id: String,
    /// Operator-supplied `SetMetricDetail.reason` (free-form human note).
    /// Sanitised + truncated at render time.
    reason: Option<String>,
}

impl MetricDetailAuditFields {
    /// Build an `AuditExtras` skeleton carrying the operator fields. The
    /// caller layers `elapsed_ms` / `error_code` / `reason` (failure
    /// reason — distinct from `metric_detail_reason`) on top as needed.
    fn into_extras(self) -> AuditExtras {
        AuditExtras {
            metric_detail_lease_id: Some(self.lease_id),
            metric_detail_reason: self.reason,
            ..Default::default()
        }
    }
}

/// Master-side pre-validation for listener-add requests (sozu#1301).
///
/// A worker rejects an unbuildable listener configuration only when it
/// constructs the listener (building the rustls context / parsing the answer
/// templates) — but by then the main process has already committed the listener
/// to its `ConfigState` and reserved the address, so a corrected reload is
/// refused with `StateError::Exists` and never reaches the workers. Running the
/// worker's OWN construction check here, BEFORE `ConfigState::dispatch`, keeps
/// the two in lockstep (same binary, same crypto provider) and lets an invalid
/// listener be rejected without ever reserving its address. This mirrors the
/// existing `SetMetricDetail` pre-validation in [`worker_request`]: fail fast
/// before fan-out rather than amplifying a bad input across every worker.
///
/// Listener-add requests are validated, and so are the answer templates an
/// `UpdateHttpListener` / `UpdateHttpsListener` patch carries
/// (sozu-proxy/sozu#1703): `ConfigState` cannot parse a template (`command`
/// does not depend on `lib`), so without this arm the main process recorded a
/// patch every worker refused. The worker runs the very same
/// `HttpAnswers::validate_patch_templates` before its first write; every other
/// patch check lives in `ConfigState::update_http_listener` /
/// `update_https_listener`, which the worker mirrors, so the main process and
/// the workers refuse the same patches. Every other request returns `Ok`.
/// TCP/UDP construction has no fallible config today (see their
/// `validate_config`), so those arms currently always succeed. This is one half
/// of the shared pre-dispatch gate — call [`validate_request`], not this
/// function, from an apply path.
fn validate_listener_request(request: &RequestType) -> Result<(), String> {
    let patch_templates = |legacy, answers| {
        HttpAnswers::validate_patch_templates(legacy, answers)
            .map_err(|(name, error)| ListenerError::TemplateParse(name, error))
    };
    match request {
        RequestType::AddHttpListener(config) => {
            sozu_lib::http::HttpListener::validate_config(config)
        }
        RequestType::AddHttpsListener(config)
        | RequestType::AddHttpsListenerWithClientAuth(config) => {
            sozu_lib::https::HttpsListener::validate_config(config)
        }
        RequestType::AddTcpListener(config) => sozu_lib::tcp::TcpListener::validate_config(config),
        RequestType::AddUdpListener(config) => sozu_lib::udp::UdpListener::validate_config(config),
        RequestType::UpdateHttpListener(patch) => {
            patch_templates(patch.http_answers.as_ref(), &patch.answers)
        }
        RequestType::UpdateHttpsListener(patch)
        | RequestType::UpdateHttpsListenerWithClientAuth(patch) => {
            patch_templates(patch.http_answers.as_ref(), &patch.answers).and_then(|()| {
                patch.client_auth_policy.as_ref().map_or(
                    Ok(()),
                    sozu_lib::https::HttpsListener::validate_client_auth_policy,
                )
            })
        }
        _ => return Ok(()),
    }
    .map_err(|listener_error| listener_error.to_string())
}

/// Master-side pre-validation for the requests that add or replace an HTTP or
/// HTTPS frontend (sozu#1313).
///
/// `ConfigState` has no route-grammar check: `add_http_frontend` only converts
/// the request (the sole failure being an out-of-range `position`), so a
/// frontend whose hostname every worker's router refuses is still recorded by
/// the main process. It then goes to every worker, and `SaveState` serialises
/// it, until the order ends, finds that no worker took it and reverts it.
/// Running the worker's OWN insertion path here, against a disposable empty
/// [`sozu_lib::router::Router`] and BEFORE `ConfigState::dispatch`, keeps the
/// two in lockstep by construction (same binary, same code) and stops the
/// poisoned entry at the door. This mirrors [`validate_listener_request`]
/// (sozu#1301).
///
/// The probe costs a `Router::new()` — two empty `Vec`s and a `TrieNode::root()`
/// — plus exactly the work each worker would have done anyway, bounded by
/// `MAX_HOSTNAME_LENGTH`. One probe per `{Add,Replace}{Http,Https}Frontend` on
/// the control plane buys back N rejected fan-outs and N audit lines.
///
/// A replacement is probed as an add: an empty router has no rule to replace,
/// and whether the state holds the frontend is for `ConfigState::dispatch` to
/// say. An `hsts` policy on a plain-HTTP replacement, which the probe does not
/// look at and which every worker refuses, is refused here too.
///
/// It covers, in the worker's own order: the hostname length bound before any
/// parse, the path rule, the `DomainRule` parse, the route-table trie grammar
/// (`RouterError::AddRoute` — trailing `/` with no openable regex segment,
/// empty labels, non-`.`-anchored regex segments), and the rewrite/header
/// policy built by `Frontend::new`. Every other request returns `Ok`.
///
/// The returned string is a `RouterError` / `RequestError` `Display`, both of
/// which report byte LENGTHS rather than operator values — never format the
/// frontend itself into it: `RequestHttpFrontend`'s `Display` (the state map
/// key) carries the hostname in clear.
fn validate_frontend_request(request: &RequestType) -> Result<(), String> {
    let front = match request {
        RequestType::AddHttpFrontend(front)
        | RequestType::AddHttpFrontendWithSilentClose(front)
        | RequestType::AddHttpFrontendWithAnswer(front)
        | RequestType::AddHttpFrontendWithPriority(front)
        | RequestType::AddHttpFrontendWithExtendedRedirect(front)
        | RequestType::AddHttpFrontendWithWeightedClusters(front)
        | RequestType::AddHttpFrontendWithHeaderPredicates(front)
        | RequestType::AddHttpsFrontend(front)
        | RequestType::AddHttpsFrontendWithSilentClose(front)
        | RequestType::AddHttpsFrontendWithAnswer(front)
        | RequestType::AddHttpsFrontendWithPriority(front)
        | RequestType::AddHttpsFrontendWithExtendedRedirect(front)
        | RequestType::AddHttpsFrontendWithWeightedClusters(front)
        | RequestType::AddHttpsFrontendWithHeaderPredicates(front) => front,
        RequestType::ReplaceHttpFrontend(replace)
        | RequestType::ReplaceHttpFrontendWithWeightedClusters(replace)
            if replace.frontend.hsts.is_some() =>
        {
            return Err("HSTS is only valid on HTTPS frontends (RFC 6797 §7.2)".to_owned());
        }
        RequestType::ReplaceHttpFrontend(replace)
        | RequestType::ReplaceHttpFrontendWithWeightedClusters(replace)
        | RequestType::ReplaceHttpsFrontend(replace)
        | RequestType::ReplaceHttpsFrontendWithWeightedClusters(replace) => &replace.frontend,
        _ => return Ok(()),
    };
    let front = front
        .to_owned()
        .to_frontend()
        .map_err(|request_error| request_error.to_string())?;
    let mut probe = sozu_lib::router::Router::new();
    probe
        .add_http_front(&front)
        .map_err(|router_error| router_error.to_string())
}

/// Refuse an authored order that would pair a TCP frontend with
/// `load_metric = "REQUESTS"` (#1983) or `"REQUEST_LATENCY"` (#676) in one
/// cluster, as the configuration loader refuses the pair in a file: a TCP
/// session has no request
/// (`sozu_command_lib::config::tcp_load_metric_refusal`).
///
/// Separate from [`validate_request`] because the verdict reads the state —
/// which cluster serves a TCP frontend, which reads requests — and run for
/// [`RequestOrigin::Authored`] orders only, by [`worker_request`] and
/// [`load_static_config`]. Releases before #1983 accepted the pair, so a
/// saved state or a hot-upgrade handover may carry it; the workers serve it,
/// reading both as `CONNECTIONS` on the TCP path, so [`load_state`]
/// keeps it rather than drop a serving frontend
/// (`ConfigState::tcp_requests_metric_conflict`, `crates/command/src/state.rs`).
fn validate_authored_tcp_load_metric(
    state: &ConfigState,
    request: &RequestType,
) -> Result<(), String> {
    match state.tcp_requests_metric_conflict(request) {
        Some(reason) => Err(reason.to_owned()),
        None => Ok(()),
    }
}

/// Which door a request arrived at. The buildability and route-grammar gates
/// are the same at both; the H2 knob floors are not (sozu#1418).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestOrigin {
    /// Somebody is stating this value right now — a `sozu` command, a
    /// raw protobuf request on the command socket, the boot configuration.
    /// An out-of-range knob is a typo, and an error names the key to fix.
    Authored,
    /// Replay of state the main process already accepted and is already
    /// serving — `LoadState`, and the hot-upgrade handover it backs. The
    /// operator is upgrading, not authoring.
    Replayed,
}

/// Master-side pre-validation of the H2 listener knobs (sozu#1418).
///
/// Separate from [`validate_listener_request`] because it is the one gate
/// whose verdict depends on [`RequestOrigin`]: a worker *can* build a listener
/// whose threshold is out of range — `H2FloodConfig::from_optional` clamps it
/// to the floor — so this is a policy about what may be stated, not a
/// buildability check. Every other request returns `Ok`.
fn validate_h2_knob_floors(request: &RequestType) -> Result<(), String> {
    match request {
        RequestType::AddHttpListener(config) => {
            sozu_command_lib::state::validate_h2_flood_knobs_http_listener(config)
        }
        RequestType::AddHttpsListener(config)
        | RequestType::AddHttpsListenerWithClientAuth(config) => {
            sozu_command_lib::state::validate_h2_flood_knobs_https_listener(config)
        }
        _ => return Ok(()),
    }
    .map_err(|state_error| state_error.to_string())
}

/// Validate the full certificate and its private key before the main process
/// commits the request to `ConfigState`.
///
/// `ConfigState` intentionally stores the PEM material and does not build a
/// signing key. The worker resolver does. Without this shared preflight, an
/// `AddCertificate` or `ReplaceCertificate` with a valid certificate and an
/// invalid private key is committed by the main process, rejected by every
/// worker, and then persisted by `SaveState`. Running the same conversion the
/// resolver uses keeps authored commands and state replay on one buildability
/// contract without duplicating certificate parsing or key-provider policy.
fn validate_certificate_request(request: &RequestType) -> Result<(), String> {
    let validate = |certificate: &AddCertificate| {
        build_validated_certificate(certificate)
            .map(|_| ())
            .map_err(|error| error.to_string())
    };

    match request {
        RequestType::AddCertificate(certificate) => validate(certificate),
        RequestType::ReplaceCertificate(replacement) => validate(&AddCertificate {
            address: replacement.address,
            certificate: replacement.new_certificate.to_owned(),
            expired_at: replacement.new_expired_at,
        }),
        _ => Ok(()),
    }
}

/// Parse every per-cluster HTTP answer before an `AddCluster` reaches
/// `ConfigState`.
///
/// The HTTP and HTTPS workers merge the legacy `answer_503` field into the
/// `answers` map, with the map winning on a `503` collision, immediately
/// before publishing the templates in their live registries. [`answer_pages`]
/// keeps that exact precedence, and the result is compiled here with the same
/// [`HttpAnswers`] builder. Otherwise a rejected cluster upsert has already
/// replaced the cluster in main and worker configuration state when the
/// runtime discovers the malformed template.
fn validate_cluster_request(request: &RequestType) -> Result<(), String> {
    if !matches!(
        request,
        RequestType::AddCluster(_) | RequestType::AddClusterWithRequestLatency(_)
    ) {
        return Ok(());
    }

    HttpAnswers::templates(&answer_pages(request))
        .map(|_| ())
        .map_err(|(name, error)| ListenerError::TemplateParse(name, error).to_string())
}

/// Check that a worker can build the TLS client of a health check, set with its cluster or
/// by itself. The cluster would otherwise lose the probes it had. [`judge_tls_client`]
/// says when a system without roots is one more reason to refuse.
fn validate_health_check_request(
    request: &RequestType,
    origin: RequestOrigin,
) -> Result<(), String> {
    let (cluster_id, health_check, needs_roots) = match request {
        RequestType::AddCluster(cluster) | RequestType::AddClusterWithRequestLatency(cluster) => {
            (&cluster.cluster_id, cluster.health_check.as_ref(), false)
        }
        RequestType::SetHealthCheck(set) => {
            let is_live = origin == RequestOrigin::Authored;
            (&set.cluster_id, Some(&set.config), is_live)
        }
        _ => return Ok(()),
    };
    let Some(health_check) = health_check.filter(|check| check.tls.is_some()) else {
        return Ok(());
    };
    // Its shape first, whose errors say what to change. The state checks it again.
    validate_health_check_config(health_check)?;
    let verdict = validate_tls_client(health_check, clock::tls_time(), system_roots::shared);
    let outcome = judge_tls_client(cluster_id, verdict, needs_roots);
    debug_assert!(
        verdict.is_err() || outcome.is_ok(),
        "a client that can be built is never refused"
    );
    debug_assert!(
        outcome.is_err() || matches!(verdict, Ok(()) | Err(TlsClientError::NoSystemRoots)),
        "only the lack of roots is forgiven"
    );
    outcome
}

/// What the main process makes of a TLS client that it tried to build.
///
/// A client that relies on the roots of a system that has none is a fault of the
/// machine, not of the order. An order for the health check alone is refused for it
/// (`needs_roots`), since it would do nothing. What also says how to serve the cluster,
/// in a configuration file, a saved state or an `AddCluster`, is accepted with a warning:
/// the workers send no probe, and the traffic goes on.
pub(crate) fn judge_tls_client(
    cluster_id: &str,
    verdict: Result<(), TlsClientError>,
    needs_roots: bool,
) -> Result<(), String> {
    match verdict {
        Err(error @ TlsClientError::NoSystemRoots) if !needs_roots => {
            warn!("no probe will be sent to cluster {}: {}", cluster_id, error);
            Ok(())
        }
        verdict => verdict.map_err(|error| error.to_string()),
    }
}

/// The custom answer pages a listener or a cluster order carries, by status,
/// merged as the workers merge them: a legacy field (`answer_NNN` of a
/// listener, `answer_503` of a cluster) gives the page of its status unless
/// the `answers` map names that status too. Any other order carries none.
///
/// [`validate_cluster_request`] compiles those of a cluster, and `sozu config
/// check` (`check_entries` in `crates/bin/src/ctl/mod.rs`) both kinds. The
/// gate of a listener, [`validate_listener_request`], merges them on its own
/// in `sozu-lib` (`HttpListener::validate_config` in `crates/proto/src/http.rs`
/// and its HTTPS twin): the test
/// `config_check_compiles_the_pages_the_start_compiles` holds the two
/// together.
pub(crate) fn answer_pages(request: &RequestType) -> BTreeMap<String, String> {
    let of_listener = |answers: &BTreeMap<String, String>, legacy: Option<&CustomHttpAnswers>| {
        let mut pages = answers.to_owned();
        if let Some(legacy) = legacy {
            merge_legacy_into_map(&mut pages, legacy);
        }
        pages
    };
    match request {
        RequestType::AddHttpListener(listener) => {
            of_listener(&listener.answers, listener.http_answers.as_ref())
        }
        RequestType::AddHttpsListener(listener)
        | RequestType::AddHttpsListenerWithClientAuth(listener) => {
            of_listener(&listener.answers, listener.http_answers.as_ref())
        }
        RequestType::AddCluster(cluster) | RequestType::AddClusterWithRequestLatency(cluster) => {
            let mut pages = cluster.answers.to_owned();
            if let Some(answer_503) = &cluster.answer_503 {
                pages
                    .entry("503".to_owned())
                    .or_insert_with(|| answer_503.to_owned());
            }
            pages
        }
        _ => BTreeMap::new(),
    }
}

/// Salt every legacy Basic-auth entry of an `AddCluster` before the main
/// state and the workers see it (`salt_authorized_hashes` in
/// `crates/command/src/basic_auth.rs`). The salt of the entry the state already
/// holds for the same user and password is reused, so a reload or a replay
/// of an unchanged configuration leaves the cluster identical; otherwise a
/// fresh salt is drawn. Only the main may draw one: the same bytes then
/// reach every worker and their state hashes agree. Other requests are left
/// untouched.
fn salt_cluster_credentials(state: &ConfigState, request: &mut RequestType) -> Result<(), String> {
    let (RequestType::AddCluster(cluster) | RequestType::AddClusterWithRequestLatency(cluster)) =
        request
    else {
        return Ok(());
    };
    let current = state
        .clusters
        .get(cluster.cluster_id.as_str())
        .map(|current| current.authorized_hashes.as_slice())
        .unwrap_or_default();
    salt_authorized_hashes(&mut cluster.authorized_hashes, current)
        .map_err(|error| format!("could not draw a Basic-auth salt: {error}"))
}

/// Leave only certificates in the certificate and the chain that `request` carries, with a
/// warning, before the order is recorded and sent to the workers: what is in the chain is
/// sent to the clients. The command, the configuration file and the connectors do it for
/// what they read; this is for any other client, and for a saved state.
fn keep_certificates(request: &mut RequestType) {
    let (place, ignored) = match request {
        RequestType::AddCertificate(add) => {
            let ignored = add.certificate.keep_certificates();
            (certificate_place(&add.certificate), ignored)
        }
        RequestType::ReplaceCertificate(replace) => {
            let ignored = replace.new_certificate.keep_certificates();
            (certificate_place(&replace.new_certificate), ignored)
        }
        RequestType::AddHttpsListener(listener)
        | RequestType::AddHttpsListenerWithClientAuth(listener) => (
            format!("HTTPS listener {}", listener.address),
            listener.keep_certificates(),
        ),
        _ => return,
    };
    if !ignored.is_empty() {
        warn!("{}: {}", place, ignored);
    }
}

fn certificate_place(certificate: &CertificateAndKey) -> String {
    certificate.fingerprint().map_or_else(
        |_| "a certificate that does not parse".to_owned(),
        |fingerprint| format!("certificate {fingerprint}"),
    )
}

/// sozu#1301 + sozu#1313 + sozu#1418: the single pre-dispatch validation every
/// master apply path — [`worker_request`], [`load_state`] and
/// [`load_static_config`] — runs before mutating `ConfigState`.
///
/// [`validate_h2_knob_floors`] runs only for [`RequestOrigin::Authored`], and
/// that asymmetry is deliberate. The other gates reject configurations that
/// CANNOT function: an answer template that will not parse, a hostname the
/// router refuses, or a certificate the active crypto provider cannot build.
/// An H2 threshold of `0` is a perfectly buildable listener that the workers
/// clamp to the floor and then serve from. Applying the same skip to a replayed
/// entry would turn degraded-but-serving into absent — on an HTTPS listener, a
/// full outage for every frontend behind it, at upgrade time, to prevent a
/// single silently-corrected threshold.
///
/// Be exact about what the clamp does, because it does NOT tighten anything:
/// `check_flood`'s `flag` is `count > threshold`, so a threshold of `0` trips
/// on the FIRST counted event and the clamped `1` trips on the second. Every
/// clamped knob is loosened, by exactly one event. That is still the right
/// trade, because `0` is not "no limit" and not a protection level anyone
/// tuned — it is a typo whose only effect is to trip immediately, and the
/// clamp moves it one event. Refusing on replay spends an outage to buy that
/// one event back. `load_state` therefore admits the entry and warns, loudly,
/// with the key to fix.
fn validate_request(request: &RequestType, origin: RequestOrigin) -> Result<(), String> {
    if origin == RequestOrigin::Replayed {
        validate_replayable(request)?;
    }
    validate_cluster_request(request)?;
    validate_health_check_request(request, origin)?;
    validate_listener_request(request)?;
    validate_certificate_request(request)?;
    if origin == RequestOrigin::Authored {
        validate_h2_knob_floors(request)?;
        validate_client_crls_current(request, unix_now())?;
    }
    validate_frontend_request(request)
}

/// The gates of an entry of a configuration file, before `state` takes it: what
/// [`load_static_config`] skips, and what `sozu config check` says that it skips
/// (`Rehearsal::take` in `crates/bin/src/command/rehearsal.rs`).
pub(super) fn gate_file_entry(
    state: &ConfigState,
    request: &mut RequestType,
) -> Result<(), String> {
    keep_certificates(request);
    salt_cluster_credentials(state, request)?;
    validate_request(request, RequestOrigin::Authored)?;
    validate_authored_tcp_load_metric(state, request)
}

/// Refuse, in a replay, an order on running workers.
///
/// A state file describes what to serve: listeners, clusters, frontends,
/// backends, certificates, health checks. `SaveState` writes nothing else.
/// `ConfigState::dispatch` (`crates/command/src/state.rs`) also accepts the requests
/// that act on running workers or question them
/// (`RequestType::is_runtime_only`, `crates/command/src/request.rs`), recording
/// nothing, so that a client's order is fanned out like any other. Replayed,
/// such a record was fanned out too: one `HARD_STOP` or `SOFT_STOP` record
/// stopped every worker of the instance that loaded the file, at each boot
/// when the file is its `saved_state`, and a `RETURN_LISTEN_SOCKETS` record
/// left the workers running with no listener.
///
/// The verdict depends on [`RequestOrigin`] like [`validate_h2_knob_floors`],
/// the other way round: these orders are what an operator sends, and what a
/// replay must not hold. Every configuration request returns `Ok`.
fn validate_replayable(request: &RequestType) -> Result<(), String> {
    if request.is_runtime_only() {
        return Err(format!(
            "{} is an order on running workers, not configuration: a saved state cannot carry it",
            format_request_type(request)
        ));
    }
    Ok(())
}

/// Refuse a client authentication CRL already past its `nextUpdate` in a
/// listener or policy an operator states.
///
/// Like [`validate_h2_knob_floors`], a policy about what may be stated, not a
/// buildability check: workers build a listener whose CRL has lapsed (and
/// reject its clients at handshake), so a state replay or a restarted worker
/// keeps the listener a later reload can patch with a current CRL. Every
/// other request returns `Ok`.
fn validate_client_crls_current(request: &RequestType, now: i64) -> Result<(), String> {
    let crls = match request {
        RequestType::AddHttpsListener(config)
        | RequestType::AddHttpsListenerWithClientAuth(config) => &config.client_ca_crls,
        RequestType::UpdateHttpsListener(patch)
        | RequestType::UpdateHttpsListenerWithClientAuth(patch) => {
            match &patch.client_auth_policy {
                Some(policy) => &policy.client_ca_crls,
                None => return Ok(()),
            }
        }
        _ => return Ok(()),
    };
    sozu_lib::https::HttpsListener::check_crls_current(crls, now)
        .map_err(|listener_error| listener_error.to_string())
}

/// Seconds since the Unix epoch, saturating instead of failing on a clock
/// set before 1970 or past the `i64` range.
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Revert every entry of `gatherer` NO worker acknowledged, now that its task
/// is over, and return how many of THIS task's entries were reverted from the
/// main-process `ConfigState` by this call. An entry whose revert waits behind
/// a newer order on its object is reverted when that order ends, and is not
/// counted: the revert this call releases on behalf of an older order is
/// logged but belongs to that order's count, which is already closed.
///
/// The second number is how many entries the state keeps although no worker accepted
/// them. An entry whose revert waits is not one of them, nor is an order on a listener
/// that is undone, or that another load added and can still undo: that load counts it.
fn revert_unacknowledged(
    server: &mut Server,
    gatherer: &PerEntryGatherer,
    timed_out: bool,
    origin: Origin,
) -> (usize, usize) {
    let mut reverted = 0usize;
    let mut undone = Vec::new();
    let mut gone = HashSet::new();
    let settled = gatherer.settle(&mut server.rollbacks, timed_out, origin);
    for (entry, mut unwound) in settled.unwind {
        let object = rollback_key(&unwound.inverse.request);
        // Counts only, never request content: a `RequestHttpFrontend`
        // rendering carries the operator-supplied hostname.
        match server.state.undo(&unwound.inverse) {
            Ok(Some(applied)) => {
                reverted += usize::from(!unwound.deferred);
                gone.extend(object);
                align_protected_journal(server, &applied);
                unwound.inverse.request = applied;
                undone.push(unwound);
            }
            // The entry went with its cluster, which can be back. A worker that had refused
            // this cluster could not remove it, and may still have the entry.
            Ok(None) => undone.push(unwound),
            Err(revert_error) => error!(
                "sozu#1313 rollback: could not revert an unacknowledged replay entry \
                 (ok=0, errors={}, expected={}, timed_out={}){}: {}",
                entry.errors,
                entry.expected,
                timed_out,
                unwound.note(),
                revert_error
            ),
        }
    }
    undo_on_carriers(server, undone);
    if reverted > 0 {
        warn!(
            "sozu#1313 rollback: reverted {} replay entries no worker acknowledged \
             (of {} scattered, timed_out={})",
            reverted,
            gatherer.entries.len(),
            timed_out
        );
    }
    let is_kept = |object: &&Option<String>| {
        (object.as_ref())
            .is_none_or(|object| !gone.contains(object) && !server.rollbacks.can_be_undone(object))
    };
    (reverted, settled.unconfirmed.iter().filter(is_kept).count())
}

/// What the last line of a cold start says of the `kept` entries that the state keeps
/// although no worker accepted them. A client is told what was undone, and nothing else.
fn kept_unconfirmed(kept: usize, origin: Origin) -> String {
    match kept {
        0 => String::new(),
        _ if origin == Origin::Client => String::new(),
        _ => format!(", kept entries that no worker confirmed: {kept}"),
    }
}

/// Extra deadline granted per scattered entry by [`bulk_replay_timeout`].
const BULK_TIMEOUT_PER_ENTRY: Duration = Duration::from_millis(10);

/// Ceiling of [`bulk_replay_timeout`], expressed in `worker_timeout` units.
const BULK_TIMEOUT_MAX_MULTIPLIER: u32 = 10;

/// sozu#1313: the bounded deadline of a BULK apply path — [`load_state`] and
/// [`load_static_config`].
///
/// Both used to scatter with [`Timeout::None`], so their task ended only once
/// every expected worker had answered. One answer that never comes — a worker
/// killed mid-replay, a request that could not be queued on a saturated
/// channel — left the task in flight forever, and the client waiting on it with
/// no answer at all. `Timeout::None` also made [`should_rollback_fanout`]'s
/// timeout trigger unreachable on these paths.
///
/// `Timeout::Default` (one `worker_timeout`) is the budget for ONE request, not
/// for a replay that queues N entries onto every worker, each to be serialised,
/// written, parsed and applied. The budget is therefore one `worker_timeout` of
/// fan-out slack plus [`BULK_TIMEOUT_PER_ENTRY`] per scattered entry, capped at
/// [`BULK_TIMEOUT_MAX_MULTIPLIER`] × `worker_timeout` so an unresponsive fleet
/// can never hold the client longer than a bounded, documented window. With the
/// default 10 s `worker_timeout`: 10 s for a small state file, at most 100 s for
/// any file at all.
fn bulk_replay_timeout(worker_timeout_secs: u32, entries: usize) -> Timeout {
    // `Config::default()` leaves `worker_timeout` at zero (tests, upgrade
    // fixtures); a zero-second deadline would expire the task before the first
    // worker could answer.
    let base = Duration::from_secs(worker_timeout_secs.max(1) as u64);
    let cap = base.saturating_mul(BULK_TIMEOUT_MAX_MULTIPLIER);
    let scaled = base.saturating_add(
        BULK_TIMEOUT_PER_ENTRY.saturating_mul(u32::try_from(entries).unwrap_or(u32::MAX)),
    );
    // POSTCONDITION: bounded above by the cap and never below one
    // `worker_timeout` — the two properties `load_state` relies on.
    let timeout = scaled.min(cap);
    debug_assert!(
        timeout <= cap && timeout >= base,
        "a bulk replay deadline must stay within [worker_timeout, cap]"
    );
    Timeout::Custom(timeout)
}

pub fn worker_request(
    server: &mut Server,
    client: &mut ClientSession,
    mut request_content: RequestType,
) {
    // Master-only enrichment: populate `SetMetricDetail`'s peer binding
    // from the connecting `ClientSession` so the worker can authorise
    // subsequent `clear` requests against the apply-time owner. Clients
    // never set these fields themselves — see the proto comment on
    // `SetMetricDetail.peer_pid` / `peer_session_ulid` for the trust
    // model. A `None` actor_pid (non-Linux build, missing SO_PEERCRED)
    // degrades to "binding unknown" on the worker side, which accepts
    // any clear for backward compat.
    if let RequestType::SetMetricDetail(req) = &mut request_content {
        req.peer_pid = client.actor_pid;
        req.peer_session_ulid = Some(client.session_ulid.to_string());
        // Master-side pre-validation: reject obviously bogus inputs
        // BEFORE fan-out so a malicious or buggy caller cannot fan its
        // mistake across every worker (N rejected fan-outs + N audit
        // lines per request). The worker dispatch path still enforces
        // these limits as defence-in-depth, but failing fast here saves
        // the audit-noise amplifier and gives the operator a single
        // clear error rather than N.
        if req.client_id.len() > sozu_lib::metrics::LEASE_CLIENT_ID_MAX_BYTES {
            client.finish_failure(format!(
                "SetMetricDetail: client_id length {} exceeds {} bytes",
                req.client_id.len(),
                sozu_lib::metrics::LEASE_CLIENT_ID_MAX_BYTES,
            ));
            return;
        }
        if let Some(t) = req.ttl_seconds
            && u64::from(t) > sozu_lib::metrics::LEASE_TTL_MAX.as_secs()
        {
            client.finish_failure(format!(
                "SetMetricDetail: ttl_seconds={t} exceeds LEASE_TTL_MAX={}",
                sozu_lib::metrics::LEASE_TTL_MAX.as_secs(),
            ));
            return;
        }
    }
    // Snapshot the audit entry before consuming `request_content` so we can
    // emit even when `state.dispatch` rejects the request AND so the
    // completion handler can re-emit with fanout + elapsed_ms.
    let audit = audit_entry_for(&request_content, &server.state);
    let started_at = server.now();

    // Special-case ConfigureMetrics — the proto payload is an i32 enum (no
    // dedicated message), so we synthesise the audit entry inline. The
    // resolved enum value is reused below to clear the main-process METRICS
    // aggregator on `MetricsConfiguration::Clear` (workers see the clear
    // through the scatter; without this the master's own `main_metrics`
    // returned by `dump_local_proxy_metrics` would survive the operator
    // clear and `sozu metrics` would still report stale values).
    let metrics_configuration = if let RequestType::ConfigureMetrics(value) = &request_content {
        // `try_from` rejects any i32 outside the proto-known set. An
        // unknown variant lands here only if the master has been deployed
        // ahead of a worker schema bump (or a malformed IPC payload slips
        // past the dispatch whitelist). Log loudly and fall back to
        // `Disabled` — silently treating "unknown" as "disabled" would
        // mask future enum drift, e.g. a `Clear` value the master no
        // longer recognises would silently skip the master-side wipe.
        match MetricsConfiguration::try_from(*value) {
            Ok(cfg) => Some(cfg),
            Err(err) => {
                error!(
                    "ConfigureMetrics IPC carries unknown enum value {} ({:?}), \
                     falling back to MetricsConfiguration::Disabled",
                    value, err
                );
                Some(MetricsConfiguration::Disabled)
            }
        }
    } else {
        None
    };
    let metrics_target = metrics_configuration
        .as_ref()
        .map(|cfg| format!("metrics:{cfg:?}"));

    // Special-case SetMetricDetail — the same shape as ConfigureMetrics above
    // (no dedicated audit factory in `audit_entry_for`), so we synthesise the
    // entry inline against the new `EventKind::MetricDetailChanged` variant.
    //
    // The `target` field captures the level only (`metric_detail:Backend` /
    // `metric_detail:clear`); the operator-supplied `client_id` (lease key)
    // and free-form `reason` flow into dedicated audit extras
    // (`metric_detail_lease_id`, `metric_detail_reason`) so attacker-supplied
    // `:` / `=` / `,` cannot smuggle a forged column into the audit log.
    let metric_detail_audit = if let RequestType::SetMetricDetail(req) = &request_content {
        let level = if req.clear.unwrap_or(false) {
            "clear".to_owned()
        } else {
            req.detail
                .and_then(|d| MetricDetail::try_from(d).ok())
                .map(|d| format!("{d:?}"))
                .unwrap_or_else(|| "<invalid>".into())
        };
        Some(MetricDetailAuditFields {
            target: format!("metric_detail:{level}"),
            lease_id: req.client_id.clone(),
            reason: req.reason.clone().filter(|s| !s.is_empty()),
        })
    } else {
        None
    };

    // INVARIANT: a single verb resolves to at most ONE audit channel. The
    // three are derived from disjoint `RequestType` matches: a full
    // `AuditEntry` (audit_entry_for), the inline ConfigureMetrics line
    // (metrics_target), or the inline SetMetricDetail line
    // (metric_detail_audit). If two were ever populated together, the
    // dispatch/error/on_finish arms below — which are `if/else if` chains —
    // would silently drop the second, producing an un-audited mutation. The
    // `as u8` sum counts how many channels fired; it must never exceed one.
    debug_assert!(
        (audit.is_some() as u8)
            + (metrics_target.is_some() as u8)
            + (metric_detail_audit.is_some() as u8)
            <= 1,
        "a verb must map to at most one audit channel (entry / metrics / metric_detail)"
    );

    let mut request: sozu_command_lib::proto::command::Request = request_content.into();
    let salted = request
        .request_type
        .as_mut()
        .map_or(Ok(()), |request_type| {
            keep_certificates(request_type);
            salt_cluster_credentials(&server.state, request_type)
        });
    // Fingerprint the salted request: an unsalted Basic-auth digest in the
    // audit log would be an offline oracle for a weak password. Salt reuse
    // keeps the fingerprint of an unchanged replay stable.
    let request_sha256 = compute_request_sha256(&request);
    // A frontend removal names its frontend by a route key that holds no
    // position, while the workers remove the rule by its position: send them
    // the position of the frontend the state holds, read before the dispatch
    // below evicts it. After the fingerprint, which names the order as the
    // client sent it, so a repeated removal keeps the same fingerprint.
    if let Some(request_type) = request.request_type.as_mut() {
        server.state.align_frontend_removal(request_type);
    }
    // Snapshot before dispatch: frontend removal requests are selectors and
    // do not carry all fields needed to restore the stored frontend if every
    // worker refuses the runtime mutation.
    let undo = request
        .request_type
        .as_ref()
        .and_then(|request_type| server.state.undo_for(request_type));

    // Snapshot the state hash so the error path can assert the rejected
    // dispatch was a true no-op on `ConfigState` — a partially-applied
    // mutation that then errors would leave the master's persisted state
    // diverged from every worker (which never saw the fan-out). The state
    // handlers guarantee this (see `ConfigState::dispatch` postcondition),
    // and we re-check it here at the request boundary. NOTE: we deliberately
    // do NOT assert the success path *changed* the hash — many "mutating"
    // verbs (ConfigureMetrics, SetMetricDetail, SetMaxConnectionsPerIp,
    // Logging) are runtime/worker-only and `ConfigState::dispatch` is
    // `Ok(())` no-op on ConfigState for them (see its runtime-only `Ok(())`
    // arm in `crates/command/src/state.rs`). `hash_state()` scans the global state
    // (every cluster), so it is not cheap; the snapshot and its matching
    // debug_assert_eq! checks are debug-only and compiled out together in
    // release builds.
    #[cfg(debug_assertions)]
    let state_hash_before = server.state.hash_state();

    // sozu#1301 + sozu#1313: validate the request the way the worker will apply
    // it BEFORE committing to ConfigState — a listener the way the worker builds
    // it (rustls context + answer templates), a frontend the way the worker's
    // router inserts it. Committing an unbuildable listener first reserves its
    // address, and the corrected reload is then refused with StateError::Exists;
    // committing a frontend whose hostname the router refuses poisons the state
    // the master re-persists and replays. Validation is read-only on state and
    // runs first; dispatch happens only if it passes.
    // Tag the two failure classes distinctly for the audit taxonomy: a rejected
    // `validate_request` is operator-invalid *input* (bad TLS versions/ciphers,
    // an unparseable answer template, a malformed frontend hostname) →
    // `InvalidInput` (same class as the `set_logging_level` filter check); a
    // rejected `state.dispatch` is a genuine state conflict → `DispatchError`.
    let apply_result = salted
        .map_err(|reason| (Some(AuditErrorCode::Other), reason))
        .and_then(|()| {
            request
                .request_type
                .as_ref()
                .map_or(Ok(()), |request_type| {
                    validate_request(request_type, RequestOrigin::Authored).and_then(|()| {
                        validate_authored_tcp_load_metric(&server.state, request_type)
                    })
                })
                .map_err(|reason| (Some(AuditErrorCode::InvalidInput), reason))
        })
        .and_then(|()| {
            server.state.dispatch(&request).map_err(|error| {
                // The object went with its cluster (`RemoveCluster`
                // cascades): nothing is left to remove, so the removal is
                // answered ok below instead of "not found". Never an object
                // of another cluster: see `ConfigState::removed_with_its_cluster`.
                let error_code = if server.state.removed_with_its_cluster(&request, &error) {
                    None
                } else {
                    Some(AuditErrorCode::DispatchError)
                };
                (error_code, error.to_string())
            })
        });
    let (apply_result, removed_with_its_cluster) = match apply_result {
        Err((None, reason)) => (Ok(()), Some(reason)),
        Err((Some(error_code), reason)) => (Err((error_code, reason)), None),
        Ok(()) => (Ok(()), None),
    };

    if let Err((error_code, reason)) = apply_result {
        // INVARIANT: neither a rejected validation nor a rejected dispatch may
        // mutate persisted state — validation never touches it, and a rejected
        // dispatch is a guaranteed no-op (see ConfigState::dispatch).
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            server.state.hash_state(),
            state_hash_before,
            "a rejected validation or dispatch must leave ConfigState byte-identical (no partial apply)"
        );
        if let Some(mut entry) = audit {
            entry.extras.error_code = Some(error_code);
            entry.extras.reason = Some(reason.clone());
            entry.extras.elapsed_ms = Some(elapsed_ms(server, started_at));
            entry.extras.request_sha256 = Some(request_sha256.clone());
            audit_emit(server, client, entry, AuditResult::Err);
        } else if let Some(target) = metrics_target {
            let (verb, counter) = audit_verb!("metrics_configured");
            audit_emit_inline(
                server,
                client,
                EventKind::MetricsConfigured,
                verb,
                counter,
                target,
                AuditResult::Err,
                AuditExtras {
                    elapsed_ms: Some(elapsed_ms(server, started_at)),
                    error_code: Some(error_code),
                    reason: Some(reason.clone()),
                    ..Default::default()
                },
            );
        } else if let Some(fields) = metric_detail_audit.clone() {
            let (verb, counter) = audit_verb!("metric_detail_changed");
            let target = fields.target.clone();
            let mut extras = fields.into_extras();
            extras.elapsed_ms = Some(elapsed_ms(server, started_at));
            extras.error_code = Some(error_code);
            extras.reason = Some(reason.clone());
            audit_emit_inline(
                server,
                client,
                EventKind::MetricDetailChanged,
                verb,
                counter,
                target,
                AuditResult::Err,
                extras,
            );
        }
        client.finish_failure(format!(
            "could not apply request on the main process state: {reason}",
        ));
        return;
    }

    if let Some(reason) = removed_with_its_cluster {
        // Nothing to remove and nothing to fan out: the main process state
        // and every worker of this release already dropped the object with
        // its cluster.
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            server.state.hash_state(),
            state_hash_before,
            "a removal of an object already removed with its cluster must not mutate ConfigState"
        );
        if let Some(mut entry) = audit {
            entry.extras.reason = Some(reason);
            entry.extras.elapsed_ms = Some(elapsed_ms(server, started_at));
            entry.extras.request_sha256 = Some(request_sha256);
            audit_emit(server, client, entry, AuditResult::Ok);
        }
        client.finish_ok(server.state.removed_with_its_cluster_message(&request));
        return;
    }

    // Attempt-time audit — `result=ok` here only means "accepted by the
    // main process state". The completion-time line (emitted from
    // `WorkerTask::on_finish`) carries the fanout outcome.
    let audit_for_task = audit.as_ref().map(|entry| {
        let mut cloned = clone_entry(entry);
        cloned.extras.request_sha256 = Some(request_sha256.clone());
        cloned
    });
    // Stash an inline-audit target for the completion handler when the
    // verb doesn't carry a full `AuditEntry`. The attempt-time line below
    // emits with `AuditResult::Ok` (state.dispatch accepted); on_finish
    // re-emits with the worker fan-out outcome.
    let inline_audit = if let Some(target) = metrics_target.as_ref() {
        let (verb, counter) = audit_verb!("metrics_configured");
        Some(InlineAuditTarget {
            kind: EventKind::MetricsConfigured,
            verb,
            counter,
            target: target.clone(),
        })
    } else {
        metric_detail_audit.as_ref().map(|fields| {
            let (verb, counter) = audit_verb!("metric_detail_changed");
            InlineAuditTarget {
                kind: EventKind::MetricDetailChanged,
                verb,
                counter,
                target: fields.target.clone(),
            }
        })
    };
    // INVARIANT: the completion-time channel threaded into `WorkerTask`
    // mirrors the attempt-time channel exactly. `audit_for_task` carries the
    // full-entry verbs; `inline_audit` carries the ConfigureMetrics /
    // SetMetricDetail inline verbs. They are disjoint by construction (an
    // entry-bearing verb has no metrics_target / metric_detail_audit) — if
    // both were ever set, `WorkerTask::on_finish` would emit the entry arm
    // and silently drop the inline completion line.
    debug_assert!(
        !(audit_for_task.is_some() && inline_audit.is_some()),
        "WorkerTask carries at most one completion-time audit channel (entry XOR inline)"
    );
    // INVARIANT: the completion channel is present iff its attempt-time
    // source was. `audit_for_task` is `audit.as_ref().map(...)` so it is Some
    // exactly when `audit` is; losing it here would drop the completion line.
    debug_assert_eq!(
        audit_for_task.is_some(),
        audit.is_some(),
        "audit_for_task must be Some iff the attempt-time AuditEntry was Some"
    );

    // Operator-controlled SetMetricDetail fields (lease_id + reason) we
    // need to thread into both the attempt-time Ok line below and the
    // completion-time line in `on_finish`. Cloning once keeps the
    // emission sites symmetric without re-deriving from `request_content`
    // (already moved into `request: sozu_command_lib...::Request` above).
    let metric_detail_audit_completion = metric_detail_audit.clone();

    if let Some(mut entry) = audit {
        entry.extras.request_sha256 = Some(request_sha256);
        audit_emit(server, client, entry, AuditResult::Ok);
    } else if let Some(target) = metrics_target {
        let (verb, counter) = audit_verb!("metrics_configured");
        audit_emit_inline(
            server,
            client,
            EventKind::MetricsConfigured,
            verb,
            counter,
            target,
            AuditResult::Ok,
            AuditExtras::default(),
        );
    } else if let Some(fields) = metric_detail_audit {
        let (verb, counter) = audit_verb!("metric_detail_changed");
        let target = fields.target.clone();
        let extras = fields.into_extras();
        audit_emit_inline(
            server,
            client,
            EventKind::MetricDetailChanged,
            verb,
            counter,
            target,
            AuditResult::Ok,
            extras,
        );
    }

    // Master-side clear: deferred to `WorkerTask::on_finish` AFTER the
    // audit emission so the `count!(metrics_configured, 1)` driven by the
    // completion-time audit row does not immediately repopulate the
    // freshly-cleared `main_metrics`. Without this deferral, the documented
    // "wipes everything" contract drifts by exactly one row per clear and
    // `sozu metrics` snapshot taken right after `sozu metrics clear` would
    // report `config.metrics_configured = 1`.
    let clear_master_metrics_on_finish = metrics_configuration == Some(MetricsConfiguration::Clear);

    // The values the main process holds follow the same rule as the workers':
    // an ordinary rewrite of the health check keeps them only for the exact
    // headers they were issued for.
    align_protected_journal(server, &request);

    client.return_processing("Processing worker request...");

    // The state accepted the order: from here its revert is owed in the order
    // the orders were applied, and not in the order their deadlines expire.
    let rollback = undo.as_ref().map(|undo| undo.request.clone());
    let rollback_ticket = server.claim_rollback(&request, undo);
    let runtime_only = request
        .request_type
        .as_ref()
        .is_some_and(RequestType::is_runtime_only);
    server.scatter(
        request,
        Box::new(WorkerTask {
            client_token: client.token,
            author: Some(client.identity.clone()),
            gatherer: DefaultGatherer::default(),
            started_at,
            audit: audit_for_task,
            inline_audit,
            metric_detail_audit: metric_detail_audit_completion,
            clear_master_metrics_on_finish,
            rollback,
            rollback_ticket,
            runtime_only,
        }),
        Timeout::Default,
        None,
    )
}

impl GatheringTask for WorkerTask {
    fn client_token(&self) -> Option<Token> {
        Some(self.client_token)
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        &mut self.gatherer
    }

    fn snapshot(&self, timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        Ok(TaskSnapshot::Request(Box::new(
            RequestTaskSnapshot::Worker(Box::new(WorkerTaskSnapshot {
                client_token: self.client_token.0,
                gatherer: self.gatherer.clone(),
                started_at: ElapsedSnapshot::capture(self.started_at, timing)?,
                audit: self
                    .audit
                    .as_ref()
                    .map(AuditEntrySnapshot::capture)
                    .transpose()?,
                inline_audit: self
                    .inline_audit
                    .as_ref()
                    .map(InlineAuditTargetSnapshot::capture)
                    .transpose()?,
                metric_detail_audit: self.metric_detail_audit.clone(),
                clear_master_metrics_on_finish: self.clear_master_metrics_on_finish,
                rollback: self.rollback.clone(),
                author: self.author.clone(),
                rollback_ticket: self.rollback_ticket,
                runtime_only: self.runtime_only,
                undo_on_silent: None,
            })),
        )))
    }

    fn on_finish(
        self: Box<Self>,
        server: &mut Server,
        client: &mut OptionalClient,
        timed_out: bool,
    ) {
        // PRECONDITION: the gatherer ran to completion. Either every expected
        // worker answered (`ok + errors >= expected`, the `has_finished`
        // predicate that drives the task off the in-flight queue) or the task
        // tripped its timeout. A handler that fires with neither would be a
        // dispatcher accounting bug (a response counted twice, or the task
        // released before its workers replied). Read-only snapshots feed the
        // debug_asserts only → dead code in release, but must stay ungated.
        debug_assert!(
            timed_out
                || self.gatherer.ok + self.gatherer.errors >= self.gatherer.expected_responses,
            "WorkerTask::on_finish: must be finished (ok+errors >= expected) unless timed out"
        );
        // INVARIANT: every accounted ok/err corresponds to a stored response.
        // `on_message` pushes to `responses` for every ok/err/processing, so
        // the response log can never be shorter than the ok+err tally.
        debug_assert!(
            self.gatherer.responses.len() >= self.gatherer.ok + self.gatherer.errors,
            "responses log must hold at least one entry per accounted ok/err"
        );

        let messages = worker_answers(&self.gatherer.responses);

        let errors = self.gatherer.errors;
        let ok = self.gatherer.ok;
        let expected = self.gatherer.expected_responses;

        // Completion-time audit: attributes the same verb as the attempt-time
        // line but with fanout / worker counts / elapsed_ms filled in. It is
        // written whether the author waited for it or not: the attempt-time
        // line alone says `ok` of an order the workers refused. Skip when the
        // verb is not audited.
        let author = author_of(self.author, client);
        let elapsed_ms = elapsed_ms(server, self.started_at);
        if let (Some(author), Some(mut entry)) = (&author, self.audit) {
            let result = entry
                .extras
                .complete(elapsed_ms, &self.gatherer, timed_out, &messages);
            audit_emit(server, author, entry, result);
        } else if let (Some(author), Some(inline)) = (&author, self.inline_audit) {
            // Completion-time inline audit for ConfigureMetrics +
            // SetMetricDetail. Same shape as the entry-bearing arm above
            // but routed through `audit_emit_inline` since these verbs
            // don't synthesise a full `AuditEntry` at attempt time. The
            // operator-supplied `SetMetricDetail` lease_id / reason live
            // in their own audit columns (see `MetricDetailAuditFields`);
            // pre-fill them when present, then layer the completion
            // metadata on top.
            let mut extras = self
                .metric_detail_audit
                .map(MetricDetailAuditFields::into_extras)
                .unwrap_or_default();
            let result = extras.complete(elapsed_ms, &self.gatherer, timed_out, &messages);
            audit_emit_inline(
                server,
                author,
                inline.kind,
                inline.verb,
                inline.counter,
                inline.target,
                result,
                extras,
            );
        }

        // Deferred master-side `MetricsConfiguration::Clear`. Runs AFTER
        // the audit emission above so the `count!(metrics_configured, 1)`
        // increment driven by that audit row is wiped here. Operators
        // running `sozu metrics clear; sozu metrics` see an empty master
        // dump, matching the PR contract.
        if self.clear_master_metrics_on_finish {
            METRICS.with(|metrics| {
                (*metrics.borrow_mut()).clear_local();
            });
        }

        // sozu#1301 / sozu#1314 rollback safety-net: when NO worker acknowledged
        // the change committed to ConfigState — every scattered worker rejected
        // it, or the scatter timed out with zero `Ok` (a panicking worker
        // answers nothing at all) — revert the main process's own state with the
        // precomputed inverse. A mixed result (`ok > 0`) is deliberately left
        // as-is to avoid diverging the main process from the workers that did
        // accept. See [`should_rollback_fanout`] for both triggers. The workers
        // that did not answer in time are told to undo the order, which they may
        // still apply. The order always settles its claim on the ledger, kept or reverted: a newer order on
        // the same object may still be in flight, and then this revert waits
        // for it and runs after its own, newest first.
        let revert = should_rollback_fanout(timed_out, expected, ok, errors);
        let mut undone = Vec::new();
        for mut unwound in server.rollbacks.settle_order(
            self.rollback_ticket,
            self.rollback.as_ref(),
            revert,
            &self.gatherer.silent,
        ) {
            let note = unwound.note();
            match server.state.undo(&unwound.inverse) {
                // Counts only, never request content: a `RequestHttpFrontend`
                // rendering carries the operator-supplied hostname.
                Ok(Some(applied)) => {
                    warn!(
                        "sozu#1301/sozu#1314 rollback: reverted a change from main-process state \
                         (ok=0, errors={}, expected={}, timed_out={}){}",
                        errors, expected, timed_out, note
                    );
                    unwound.inverse.request = applied;
                    undone.push(unwound);
                }
                // What the order added went with its cluster, which can be back. A worker
                // that had refused this cluster could not remove it, and may still have what
                // the order added.
                Ok(None) => undone.push(unwound),
                Err(revert_error) => error!(
                    "sozu#1301/sozu#1314 rollback: could not revert main-process state after an \
                     unacknowledged fan-out (ok=0, errors={}, expected={}, timed_out={}){}: {}",
                    errors, expected, timed_out, note, revert_error
                ),
            }
        }
        undo_on_carriers(server, undone);
        if !self.runtime_only {
            server.mark_state_changed(true);
        }

        if errors > 0 || timed_out {
            client.finish_failure(failure_of(messages, &self.gatherer, timed_out));
        } else {
            let message = "Successfully applied request to all workers";
            match worker_contents(self.gatherer.responses) {
                Some(content) => client.finish_ok_with_content(content, message),
                None => client.finish_ok(message),
            }
        }

        server.update_counts();
    }
}

/// What the workers have to tell the client, by worker: their answers to a
/// question, such as the connection limit in force. `None` when they had an order
/// to carry out, and nothing to say.
fn worker_contents(responses: Vec<(WorkerId, WorkerResponse)>) -> Option<ResponseContent> {
    let map: BTreeMap<String, ResponseContent> = responses
        .into_iter()
        .filter_map(|(worker_id, response)| Some((worker_id.to_string(), response.content?)))
        .collect();
    (!map.is_empty()).then(|| ContentType::WorkerResponses(WorkerResponses { map }).into())
}

/// What each worker answered, as a line of the audit trail can hold it.
fn worker_answers(responses: &[(WorkerId, WorkerResponse)]) -> Vec<String> {
    responses
        .iter()
        .map(
            |(worker_id, response)| match ResponseStatus::try_from(response.status) {
                Ok(ResponseStatus::Ok) => format!("{worker_id}: OK"),
                // Worker error strings are partially operator-influenced
                // (request-derived fields, IPC payloads). Run them through the
                // column-boundary-aware sanitiser before they are joined into
                // `AuditExtras::reason` so a `,` / `=` inside one worker's
                // message cannot forge an additional audit-row column when a
                // SIEM splits on `, ` / `=`. The strict variant also strips the
                // bidi class so a Trojan-Source-flavoured payload cannot
                // visually reorder the reason field.
                Ok(ResponseStatus::Failure) | Ok(ResponseStatus::Processing) | Err(_) => {
                    format!("{worker_id}: {}", sanitize_for_audit_kv(&response.message))
                }
            },
        )
        .collect()
}

/// What the client of an order is told when it is not a success: `answers`, and how
/// many workers did not answer in time.
fn failure_of(mut answers: Vec<String>, gatherer: &DefaultGatherer, timed_out: bool) -> String {
    if timed_out {
        let expected = gatherer.expected_responses;
        let silent = expected.saturating_sub(gatherer.ok + gatherer.errors);
        answers.push(format!(
            "{silent} of {expected} workers did not answer in time"
        ));
    }
    answers.join(", ")
}

/// The main process state no longer holds the orders of `undone`, which nobody
/// acknowledged. Undo each one, in the same order, on the workers that got it from
/// that state, and on those that had not answered it: the undo reaches these behind the
/// order, on the same channel.
///
/// A worker that hands its listening sockets over in several messages gives up if its
/// listeners change meanwhile. The clients are asked to come back later with such an order
/// (`refuse_while_busy`, `crates/bin/src/command/protected.rs`), and what this worker has
/// to undo waits for the end ([`undo_what_waited`]).
fn undo_on_carriers(server: &mut Server, mut undone: Vec<Unwind>) {
    for unwound in &mut undone {
        if (unwound.inverse.request.request_type.as_ref()).is_some_and(changes_listeners) {
            let held = unwound.split_off(|worker| server.hands_listeners_over(worker));
            server.held_undos.extend(held);
        }
    }
    let is_nowhere = |unwound: &Unwind| unwound.carriers.is_empty() && unwound.silent.is_empty();
    if undone.iter().all(is_nowhere) {
        return;
    }
    let silent = (undone.iter().enumerate())
        .flat_map(|(index, unwound)| unwound.silent.iter().map(move |worker| (*worker, index)))
        .collect();
    let task = UndoTask {
        gatherer: DefaultGatherer::default(),
        started_at: server.now(),
        silent,
    };
    let task = server.new_task(Box::new(task), Timeout::Default);
    for (index, unwound) in undone.into_iter().enumerate() {
        let workers = [unwound.carriers, unwound.silent].concat();
        server.scatter_on_workers(unwound.inverse.request, task, index, &workers);
    }
}

/// Send what [`undo_on_carriers`] held back to the workers that have handed their
/// listening sockets over, or that keep them. The others go on waiting.
pub(super) fn undo_what_waited(server: &mut Server) {
    let held = std::mem::take(&mut server.held_undos);
    undo_on_carriers(server, held);
}

/// Waits for the workers that undo some orders ([`undo_on_carriers`]). No client
/// asked for it.
#[derive(Debug)]
struct UndoTask {
    gatherer: DefaultGatherer,
    started_at: Instant,
    /// The workers that had not answered an order, with the index of its undo here. Such
    /// a worker may refuse the order as well, and then has nothing to undo.
    silent: BTreeSet<(WorkerId, usize)>,
}

impl UndoTask {
    /// How many workers refused an undo because they do not have the order.
    fn had_nothing_to_undo(&self) -> usize {
        let is_of_silent = |response: &WorkerResponse| {
            parse_scatter_request_id(&response.id)
                .is_some_and(|(worker, _, index)| self.silent.contains(&(worker, index)))
        };
        (self.gatherer.responses.iter())
            .filter(|(_, response)| response.is_failure() && is_of_silent(response))
            .count()
    }
}

impl GatheringTask for UndoTask {
    fn client_token(&self) -> Option<Token> {
        None
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        &mut self.gatherer
    }

    /// The next main process waits for it as for an order whose client left.
    fn snapshot(&self, timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        Ok(TaskSnapshot::Request(Box::new(
            RequestTaskSnapshot::Worker(Box::new(WorkerTaskSnapshot {
                // The token of the command socket, which no client has.
                client_token: 0,
                gatherer: self.gatherer.clone(),
                started_at: ElapsedSnapshot::capture(self.started_at, timing)?,
                author: None,
                audit: None,
                inline_audit: None,
                metric_detail_audit: None,
                clear_master_metrics_on_finish: false,
                rollback: None,
                rollback_ticket: None,
                // The state holds the revert already.
                runtime_only: true,
                undo_on_silent: Some(self.silent.clone()),
            })),
        )))
    }

    fn on_finish(
        self: Box<Self>,
        _server: &mut Server,
        _client: &mut OptionalClient,
        timed_out: bool,
    ) {
        let DefaultGatherer {
            ok,
            errors,
            expected_responses,
            ..
        } = self.gatherer;
        let undone = ok + self.had_nothing_to_undo();
        if undone < expected_responses {
            warn!(
                "rollback: {} of the {} undos sent to the workers that may hold the orders were \
                 not confirmed (errors={}, timed_out={})",
                expected_responses - undone,
                expected_responses,
                errors,
                timed_out
            );
        }
    }
}

/// Elapsed milliseconds since `started_at`, saturating on overflow.
fn elapsed_ms(server: &Server, started_at: Instant) -> u64 {
    let elapsed = server.now().saturating_duration_since(started_at);
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// SHA-256 of the proto `Request` wire-encoding, hex-truncated to 16 chars
/// (64 bits) so the audit line stays greppable without blowing up line
/// width. Cheap: single prost `encode_to_vec` + one `Sha256::digest` on
/// a control-plane path (one call per worker request, not per packet).
fn compute_request_sha256(request: &sozu_command_lib::proto::command::Request) -> String {
    let bytes = request.encode_to_vec();
    let digest = Sha256::digest(&bytes);
    // INVARIANT: SHA-256 always yields 32 bytes; we render the first 8 as
    // 2-hex-digit pairs, so the audit prefix is always exactly 16 chars.
    debug_assert_eq!(digest.len(), 32, "SHA-256 digest must be 32 bytes");
    let mut hex = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    // POSTCONDITION: greppable fixed-width 16-char (64-bit) audit prefix.
    debug_assert_eq!(
        hex.len(),
        16,
        "request sha256 audit prefix must be 16 hex chars"
    );
    hex
}

/// SHA-256 fingerprint of a PEM certificate, hex-encoded and truncated to
/// 16 hex chars (64 bits) for audit brevity. `None` when the input is not
/// parseable as PEM. Mirrors the full fingerprint workflow in
/// `sozu_command_lib::certificate::calculate_fingerprint` but truncates
/// for log terseness — operators correlate via the 64-bit prefix.
fn compute_certificate_fingerprint(certificate_pem: &[u8]) -> Option<String> {
    let fp = sozu_command_lib::certificate::calculate_fingerprint(certificate_pem).ok()?;
    // INVARIANT: a SHA-256 fingerprint is 32 bytes; we render the first 8.
    debug_assert!(
        fp.len() >= 8,
        "certificate fingerprint must hold at least the 8 bytes we truncate to"
    );
    let mut hex = String::with_capacity(16);
    for byte in fp.iter().take(8) {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    // POSTCONDITION: fixed-width 16-char (64-bit) fingerprint prefix.
    debug_assert_eq!(
        hex.len(),
        16,
        "certificate fingerprint prefix must be 16 hex chars"
    );
    Some(hex)
}

/// Shallow clone of [`AuditEntry`] so the completion handler can re-emit a
/// second line with the same taxonomy as the attempt-time line but enriched
/// with fanout + elapsed_ms. Manual implementation because `AuditEntry`
/// does not derive `Clone` by default (it owns `String`s that the
/// attempt-time line consumes by value).
fn clone_entry(entry: &AuditEntry) -> AuditEntry {
    AuditEntry {
        kind: entry.kind,
        verb: entry.verb,
        counter: entry.counter,
        cluster_id: entry.cluster_id.clone(),
        backend_id: entry.backend_id.clone(),
        address: entry.address,
        target: entry.target.clone(),
        extras: entry.extras.clone(),
    }
}

// =========================================================
// SetMetricDetail — dedicated dispatcher.
//
// Performs master-side length / TTL pre-validation that mirrors
// `worker_request`, populates the peer binding from the connecting
// `ClientSession`, emits the attempt-time audit row, and fans the
// request out to every worker via the standard scatter path. Workers
// that pre-date this verb return `WorkerResponse::error("unknown
// request type")` which folds into the standard fan-out error tally
// (`extras.fanout.workers_err`); operators see a failure that names them
// rather than a dedicated capability-skip list. Production keeps
// master + workers in sync via `UpgradeMain`, so the mixed-version
// state is transient.

/// Gathers per-worker `SetMetricDetail` responses, synthesises a
/// `MetricDetailStatus` reply for the client, and audits the
/// completion alongside operator-initiated transitions. Wraps the
/// generic worker-task fields (`audit`, `inline_audit`,
/// `metric_detail_audit`) so the existing audit pipeline keeps
/// emitting the same shape it does for any other audited verb.
#[derive(Debug)]
struct SetMetricDetailTask {
    pub client_token: Token,
    /// Who sent the order, as in [`WorkerTask`].
    author: Option<ClientIdentity>,
    pub gatherer: DefaultGatherer,
    started_at: Instant,
    /// Master-side `(configured, effective_before)` captured pre-apply
    /// so the response can carry the `previous_effective` field that
    /// `MetricDetailStatus` advertises. The master has no lease table: its
    /// effective level is the configured floor, while workers own runtime
    /// leases independently.
    master_configured: MetricDetail,
    master_previous_effective: MetricDetail,
    /// Completion-time inline-audit target so the post-fanout audit
    /// row carries the same `target` / verb shape as the attempt-time
    /// line. Cloned from the `inline_audit` slot the generic
    /// `worker_request` path uses.
    inline_audit: InlineAuditTarget,
    /// Operator-controlled audit fields (lease_id + reason) carried
    /// into the completion-time `AuditExtras` so the post-fan-out
    /// audit row also surfaces the lease key + free-form note in
    /// their dedicated columns.
    metric_detail_audit: MetricDetailAuditFields,
}

/// Dispatch a `SetMetricDetail` request. Performs the same length /
/// TTL pre-validation that `worker_request` does, populates the peer
/// binding from the connecting `ClientSession`, emits the attempt-time
/// audit row, and fans out unconditionally to every worker through the
/// standard scatter path.
pub fn set_metric_detail_request(
    server: &mut Server,
    client: &mut ClientSession,
    mut req: SetMetricDetail,
) {
    // Master-side enrichment + pre-validation (mirrors `worker_request`).
    req.peer_pid = client.actor_pid;
    req.peer_session_ulid = Some(client.session_ulid.to_string());
    if req.client_id.len() > sozu_lib::metrics::LEASE_CLIENT_ID_MAX_BYTES {
        client.finish_failure(format!(
            "SetMetricDetail: client_id length {} exceeds {} bytes",
            req.client_id.len(),
            sozu_lib::metrics::LEASE_CLIENT_ID_MAX_BYTES,
        ));
        return;
    }
    if let Some(t) = req.ttl_seconds
        && u64::from(t) > sozu_lib::metrics::LEASE_TTL_MAX.as_secs()
    {
        client.finish_failure(format!(
            "SetMetricDetail: ttl_seconds={t} exceeds LEASE_TTL_MAX={}",
            sozu_lib::metrics::LEASE_TTL_MAX.as_secs(),
        ));
        return;
    }

    // Capture master-side cardinality view BEFORE we touch anything.
    let (master_configured, master_previous_effective) = METRICS.with(|m| {
        let m = m.borrow();
        (
            MetricDetail::from(m.detail_configured()),
            MetricDetail::from(m.detail_effective()),
        )
    });

    // Build the audit-field skeleton used by both the attempt-time and
    // completion-time emissions. Mirrors `worker_request`.
    let level_label = if req.clear.unwrap_or(false) {
        "clear".to_owned()
    } else {
        req.detail
            .and_then(|d| MetricDetail::try_from(d).ok())
            .map(|d| format!("{d:?}"))
            .unwrap_or_else(|| "<invalid>".into())
    };
    let metric_detail_audit = MetricDetailAuditFields {
        target: format!("metric_detail:{level_label}"),
        lease_id: req.client_id.clone(),
        reason: req.reason.clone().filter(|s| !s.is_empty()),
    };

    // POSTCONDITION of the master-side pre-validation above: by the time we
    // reach fan-out, the request honours both lease bounds (the two guards
    // returned early otherwise). The worker enforces these again as
    // defence-in-depth, but a request that slipped past here would amplify a
    // bad input across every worker (N rejections + N audit lines).
    debug_assert!(
        req.client_id.len() <= sozu_lib::metrics::LEASE_CLIENT_ID_MAX_BYTES,
        "SetMetricDetail must be length-validated before fan-out"
    );
    debug_assert!(
        req.ttl_seconds
            .is_none_or(|t| u64::from(t) <= sozu_lib::metrics::LEASE_TTL_MAX.as_secs()),
        "SetMetricDetail must be TTL-validated before fan-out"
    );

    let started_at = server.now();
    // Snapshot the cluster-hash so we can confirm SetMetricDetail is a
    // ConfigState no-op (it is runtime-only — `ConfigState::dispatch`
    // returns `Ok(())` without touching persisted state; see its
    // runtime-only `Ok(())` arm in `crates/command/src/state.rs`). The snapshot and
    // its matching asserts are debug-only and compiled out together in release builds.
    #[cfg(debug_assertions)]
    let state_hash_before = server.state.hash_state();
    let request: Request = RequestType::SetMetricDetail(req).into();

    // Attempt-time dispatch gate (mirrors `state.dispatch` in worker_request).
    if let Err(error) = server.state.dispatch(&request) {
        // INVARIANT: a rejected runtime-only dispatch leaves ConfigState
        // untouched (it never mutates it in the first place).
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            server.state.hash_state(),
            state_hash_before,
            "SetMetricDetail dispatch must not mutate ConfigState"
        );
        let reason = error.to_string();
        let (verb, counter) = audit_verb!("metric_detail_changed");
        let target = metric_detail_audit.target.clone();
        let mut extras = metric_detail_audit.into_extras();
        extras.elapsed_ms = Some(elapsed_ms(server, started_at));
        extras.error_code = Some(AuditErrorCode::DispatchError);
        extras.reason = Some(reason.clone());
        audit_emit_inline(
            server,
            client,
            EventKind::MetricDetailChanged,
            verb,
            counter,
            target,
            AuditResult::Err,
            extras,
        );
        client.finish_failure(format!(
            "could not dispatch request on the main process state: {error}",
        ));
        return;
    }

    // INVARIANT: even on the success path, SetMetricDetail is a ConfigState
    // no-op — the runtime lease lives in each worker's `Aggregator`, never in
    // the master's persisted `ConfigState`. If the hash changed, a future
    // edit accidentally wired a runtime knob into persisted state.
    #[cfg(debug_assertions)]
    debug_assert_eq!(
        server.state.hash_state(),
        state_hash_before,
        "SetMetricDetail must not mutate ConfigState even on success"
    );

    // Attempt-time audit Ok.
    let (verb, counter) = audit_verb!("metric_detail_changed");
    {
        let target = metric_detail_audit.target.clone();
        let extras = metric_detail_audit.clone().into_extras();
        audit_emit_inline(
            server,
            client,
            EventKind::MetricDetailChanged,
            verb,
            counter,
            target,
            AuditResult::Ok,
            extras,
        );
    }

    client.return_processing("Processing SetMetricDetail...");

    let inline_audit = InlineAuditTarget {
        kind: EventKind::MetricDetailChanged,
        verb,
        counter,
        target: metric_detail_audit.target.clone(),
    };

    // Fan out unconditionally to every worker through the standard
    // scatter path. Workers that pre-date `SetMetricDetail` reply with
    // `WorkerResponse::error("unknown request type")` which folds into
    // the standard fan-out error tally; `on_finish` surfaces them via
    // the existing fanout summary rather than a dedicated skip list.
    let task = Box::new(SetMetricDetailTask {
        client_token: client.token,
        author: Some(client.identity.clone()),
        gatherer: DefaultGatherer::default(),
        started_at,
        master_configured,
        master_previous_effective,
        inline_audit,
        metric_detail_audit,
    });
    server.scatter(request, task, Timeout::Default, None);
}

impl GatheringTask for SetMetricDetailTask {
    fn client_token(&self) -> Option<Token> {
        Some(self.client_token)
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        &mut self.gatherer
    }

    fn snapshot(&self, timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        Ok(TaskSnapshot::Request(Box::new(
            RequestTaskSnapshot::SetMetricDetail {
                client_token: self.client_token.0,
                gatherer: self.gatherer.clone(),
                started_at: ElapsedSnapshot::capture(self.started_at, timing)?,
                master_configured: self.master_configured,
                master_previous_effective: self.master_previous_effective,
                inline_audit: InlineAuditTargetSnapshot::capture(&self.inline_audit)?,
                metric_detail_audit: self.metric_detail_audit.clone(),
                author: self.author.clone(),
            },
        )))
    }

    fn on_finish(
        self: Box<Self>,
        server: &mut Server,
        client: &mut OptionalClient,
        timed_out: bool,
    ) {
        // PRECONDITION: the scatter ran to completion (or timed out). Mirrors
        // the generic `WorkerTask::on_finish` finished-or-timeout guard so a
        // SetMetricDetail task released before its workers replied trips here.
        debug_assert!(
            timed_out
                || self.gatherer.ok + self.gatherer.errors >= self.gatherer.expected_responses,
            "SetMetricDetailTask::on_finish: must be finished (ok+errors >= expected) unless timed out"
        );

        // Per-worker status: each worker now returns its own
        // `WorkerMetricDetailStatus` payload via
        // `ContentType::WorkerMetricDetailStatus` in the SetMetricDetail
        // ok-with-content response (crates/proto/src/server.rs::notify). Pull
        // each worker's actual quartet — workers hold independent
        // `Aggregator`s, so the master's view is NOT a reliable
        // stand-in for the per-worker state. Workers that returned an
        // error (e.g. peer-binding refusal) get skipped; the operator
        // sees `MetricDetailStatus.workers` populated only for the
        // ACK'd subset.
        let mut workers_map = BTreeMap::new();
        for (worker_id, response) in &self.gatherer.responses {
            if !matches!(
                ResponseStatus::try_from(response.status),
                Ok(ResponseStatus::Ok)
            ) {
                continue;
            }
            if let Some(ResponseContent {
                content_type: Some(ContentType::WorkerMetricDetailStatus(status)),
            }) = response.content.as_ref()
            {
                // `WorkerMetricDetailStatus` is `Copy` (four `i32`s +
                // one `u32`); dereferencing avoids the `clippy::clone_on_copy`
                // lint that CI's `-D warnings` rejects.
                workers_map.insert(worker_id.to_string(), *status);
            }
        }

        let master_effective =
            METRICS.with(|metrics| MetricDetail::from(metrics.borrow().detail_effective()));
        let status = MetricDetailStatus {
            configured: self.master_configured as i32,
            effective: master_effective as i32,
            previous_effective: self.master_previous_effective as i32,
            workers: workers_map,
        };

        // Completion-time audit row. Same shape as the generic WorkerTask
        // completion path; reuses `metric_detail_audit` for the
        // `lease_id` / `metric_detail_reason` columns and folds the
        // fan-out summary on top.
        let messages = worker_answers(&self.gatherer.responses);
        let errors = self.gatherer.errors;
        let ok = self.gatherer.ok;
        // INVARIANT: the per-worker status map holds only successfully-ACK'd
        // workers (the loop above skips non-Ok responses), so it can never be
        // larger than the OK tally. A larger map would mean a non-Ok worker
        // leaked into the operator-visible `MetricDetailStatus.workers`.
        debug_assert!(
            status.workers.len() <= ok,
            "MetricDetailStatus.workers must not exceed the OK worker tally"
        );
        if let Some(author) = author_of(self.author, client) {
            let mut extras = self.metric_detail_audit.into_extras();
            let elapsed_ms = elapsed_ms(server, self.started_at);
            let result = extras.complete(elapsed_ms, &self.gatherer, timed_out, &messages);
            audit_emit_inline(
                server,
                &author,
                self.inline_audit.kind,
                self.inline_audit.verb,
                self.inline_audit.counter,
                self.inline_audit.target,
                result,
                extras,
            );
        }

        // The client learns which workers have the detail in both cases: a lease
        // that some of them refused still has to be renewed, or cleared, on the
        // others.
        let content = ContentType::MetricDetailStatus(status).into();
        if errors > 0 || timed_out {
            let message = failure_of(messages, &self.gatherer, timed_out);
            client.finish_failure_with_content(content, message);
        } else {
            client.finish_ok_with_content(
                content,
                "Successfully applied SetMetricDetail to all workers",
            );
        }
    }
}

// =========================================================
// Query Metrics

#[derive(Debug)]
struct QueryMetricsTask {
    pub client_token: Token,
    pub gatherer: DefaultGatherer,
    options: QueryMetricsOptions,
    /// Main-process contribution captured during an upgrade snapshot.
    /// Fresh tasks leave this empty and read the current aggregator at finish.
    main_process_metrics: Option<BTreeMap<String, FilteredMetrics>>,
}

fn query_metrics(server: &mut Server, client: &mut ClientSession, options: QueryMetricsOptions) {
    client.return_processing("Querrying metrics...");

    server.scatter(
        RequestType::QueryMetrics(options.clone()).into(),
        Box::new(QueryMetricsTask {
            client_token: client.token,
            gatherer: DefaultGatherer::default(),
            options,
            main_process_metrics: None,
        }),
        Timeout::Default,
        None,
    );
}

impl GatheringTask for QueryMetricsTask {
    fn client_token(&self) -> Option<Token> {
        Some(self.client_token)
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        &mut self.gatherer
    }

    fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        let main_process_metrics = self
            .main_process_metrics
            .clone()
            .unwrap_or_else(|| main_process_metrics(&self.options));
        Ok(TaskSnapshot::Request(Box::new(
            RequestTaskSnapshot::QueryMetrics {
                client_token: self.client_token.0,
                gatherer: self.gatherer.clone(),
                options: self.options.clone(),
                main_process_metrics,
            },
        )))
    }

    fn on_finish(
        self: Box<Self>,
        _server: &mut Server,
        client: &mut OptionalClient,
        _timed_out: bool,
    ) {
        let main_metrics = self
            .main_process_metrics
            .unwrap_or_else(|| main_process_metrics(&self.options));

        if self.options.list {
            let mut summed_proxy_metrics = Vec::new();
            let mut summed_cluster_metrics = Vec::new();
            for (_, response) in self.gatherer.responses {
                if let Some(ResponseContent {
                    content_type:
                        Some(ContentType::AvailableMetrics(AvailableMetrics {
                            proxy_metrics: listed_proxy_metrics,
                            cluster_metrics: listed_cluster_metrics,
                        })),
                }) = response.content
                {
                    summed_proxy_metrics.append(&mut listed_proxy_metrics.clone());
                    summed_cluster_metrics.append(&mut listed_cluster_metrics.clone());
                }
            }
            summed_proxy_metrics.sort();
            summed_cluster_metrics.sort();
            summed_proxy_metrics.dedup();
            summed_cluster_metrics.dedup();

            return client.finish_ok_with_content(
                ContentType::AvailableMetrics(AvailableMetrics {
                    proxy_metrics: summed_proxy_metrics,
                    cluster_metrics: summed_cluster_metrics,
                })
                .into(),
                "Successfully listed available metrics",
            );
        }

        let expected_workers = self.gatherer.expected_responses;
        let (refusals, answers): (Vec<_>, Vec<_>) = self
            .gatherer
            .responses
            .into_iter()
            .partition(|(_, response)| response.status() == ResponseStatus::Failure);
        let workers_metrics: BTreeMap<String, WorkerMetrics> = answers
            .into_iter()
            .filter_map(
                |(worker_id, worker_response)| match worker_response.content {
                    Some(ResponseContent {
                        content_type: Some(ContentType::WorkerMetrics(worker_metrics)),
                    }) => Some((worker_id.to_string(), worker_metrics)),
                    _ => None,
                },
            )
            .collect();
        let message = aggregated_metrics_message(
            &self.options,
            &workers_metrics,
            expected_workers,
            &worker_answers(&refusals),
        );

        let mut aggregated_metrics = AggregatedMetrics {
            main: main_metrics,
            clusters: BTreeMap::new(),
            workers: workers_metrics,
            proxying: BTreeMap::new(),
        };

        // Always fold when the caller asked for merged data, regardless of
        // worker count. `merge_metrics` relocates each worker's `clusters`
        // and `proxying` into the top-level maps via `std::mem::take`; the
        // previous `> 1` guard left single-worker fleets with empty
        // top-level maps and stranded the per-worker data in `workers`,
        // which silently zeroed every CLI/TUI consumer that reads
        // `m.clusters` / `m.proxying`.
        if !self.options.workers {
            aggregated_metrics.merge_metrics();
        }

        client.finish_ok_with_content(ContentType::Metrics(aggregated_metrics).into(), message);
    }
}

/// The metrics of the main process itself that a query asks for.
fn main_process_metrics(options: &QueryMetricsOptions) -> BTreeMap<String, FilteredMetrics> {
    METRICS.with(|metrics| {
        metrics
            .borrow_mut()
            .dump_named_proxy_metrics(&options.metric_names)
    })
}

/// What a client is told beside the metrics it gets: what is missing from them, and why
/// when a worker said it (`refusals`).
///
/// It stays a success, because what the other workers measured is worth having: a scrape
/// must not lose every worker for a slow one, and a cluster without a metric may only be
/// waiting for its first request.
fn aggregated_metrics_message(
    options: &QueryMetricsOptions,
    workers: &BTreeMap<String, WorkerMetrics>,
    expected_workers: usize,
    refusals: &[String],
) -> String {
    let mut message = if workers.len() < expected_workers {
        format!(
            "Aggregated the metrics of {} out of {expected_workers} workers, the others did not give theirs",
            workers.len()
        )
    } else {
        "Successfully aggregated all metrics".to_owned()
    };
    for refusal in refusals {
        message.push_str(&format!(". Worker {refusal}"));
    }

    let clusters = || workers.values().flat_map(|worker| &worker.clusters);
    let unknown_clusters = options
        .cluster_ids
        .iter()
        .filter(|id| !clusters().any(|(cluster_id, _)| cluster_id == *id));
    let unknown_backends = options.backend_ids.iter().filter(|id| {
        !clusters()
            .flat_map(|(_, cluster)| &cluster.backends)
            .any(|backend| backend.backend_id == **id)
    });
    for (what, ids) in [
        ("Clusters", unknown_clusters.collect::<Vec<_>>()),
        ("Backends", unknown_backends.collect::<Vec<_>>()),
    ] {
        if !ids.is_empty() {
            // Debug formatting escapes what a terminal would obey.
            let ids: Vec<String> = ids.iter().map(|id| format!("{id:?}")).collect();
            message.push_str(&format!(". {what} without a metric: {}", ids.join(", ")));
        }
    }
    message
}

#[cfg(test)]
mod query_metrics_completion_tests {
    //! What `QueryMetricsTask::on_finish` tells the client of `sozu metrics get`. Every
    //! case drives the production `on_finish` and decodes the answer.
    use sozu_command_lib::proto::command::{
        BackendMetrics, ClusterMetrics, Response, filtered_metrics::Inner,
    };
    use sozu_lib::{incr, metrics::names};

    use super::{
        load_state_rollback_tests::{create_test_hub, queued_responses, test_client},
        *,
    };

    /// What a worker that served `clusters`, each with its backends, answers.
    fn worker_that_served(clusters: &[(&str, &[&str])]) -> WorkerResponse {
        let metrics = || {
            let one = FilteredMetrics {
                inner: Some(Inner::Count(1)),
            };
            BTreeMap::from([("bytes_in".to_owned(), one)])
        };
        let row = |(cluster_id, backend_ids): &(&str, &[&str])| {
            let backends = backend_ids.iter().map(|id| BackendMetrics {
                backend_id: id.to_string(),
                metrics: metrics(),
            });
            let row = ClusterMetrics {
                cluster: metrics(),
                backends: backends.collect(),
            };
            (cluster_id.to_string(), row)
        };
        let metrics = WorkerMetrics {
            proxy: BTreeMap::new(),
            clusters: clusters.iter().map(row).collect(),
        };
        WorkerResponse::ok_with_content(
            "test".to_owned(),
            ContentType::WorkerMetrics(metrics).into(),
        )
    }

    fn names_of(ids: &[&str]) -> Vec<String> {
        ids.iter().map(ToString::to_string).collect()
    }

    /// The answer to `options` once the workers gave `replies`.
    fn finish(options: QueryMetricsOptions, replies: Vec<WorkerResponse>) -> Response {
        let (mut hub, _dir) = create_test_hub();
        let (mut client, _peer) = test_client();
        let mut gatherer = DefaultGatherer::default();
        gatherer.inc_expected_responses(replies.len());
        for (worker_id, response) in (0..).zip(replies) {
            gatherer.on_message(&mut hub.server, &mut None, worker_id, response);
        }
        let task = Box::new(QueryMetricsTask {
            client_token: client.token,
            gatherer,
            options,
            main_process_metrics: None,
        });
        task.on_finish(&mut hub.server, &mut Some(&mut client), false);
        let mut responses = queued_responses(&client);
        assert_eq!(responses.len(), 1, "one answer: {responses:?}");
        let response = responses.remove(0);
        assert_eq!(
            response.status,
            ResponseStatus::Ok as i32,
            "metrics that miss something are still an answer: {response:?}"
        );
        response
    }

    /// A cluster or a backend that no worker has a metric for was left out without a
    /// word, behind a plain success.
    ///
    /// TO SEE THIS RED: answer with `"Successfully aggregated all metrics"` in every case.
    #[test]
    fn an_id_without_a_metric_is_named_in_the_answer() {
        let ask = |clusters: &[&str], backends: &[&str]| {
            let options = QueryMetricsOptions {
                cluster_ids: names_of(clusters),
                backend_ids: names_of(backends),
                ..Default::default()
            };
            let replies = vec![
                worker_that_served(&[("alpha", &["alpha-0"])]),
                worker_that_served(&[("beta", &["beta-0"])]),
            ];
            finish(options, replies).message
        };

        let all = "Successfully aggregated all metrics";
        assert_eq!(ask(&[], &[]), all);
        // Each worker served one of the two.
        assert_eq!(ask(&["alpha", "beta"], &["beta-0"]), all);
        assert_eq!(
            ask(&["alpha", "gamma", "del\u{1b}ta"], &[]),
            format!("{all}. Clusters without a metric: \"gamma\", \"del\\u{{1b}}ta\"")
        );
        assert_eq!(
            ask(&["gamma"], &["alpha-0", "gamma-0"]),
            format!(
                "{all}. Clusters without a metric: \"gamma\". Backends without a metric: \"gamma-0\""
            )
        );
    }

    /// The sums of the workers that answered were given as those of all of them. A worker
    /// says why it gives no metrics, for example when they are too long for the channel.
    ///
    /// TO SEE THIS RED: give `workers.len()` for `expected_workers`, or no `refusals`.
    #[test]
    fn a_worker_without_an_answer_is_counted_in_the_message() {
        let replies = vec![
            worker_that_served(&[("alpha", &[])]),
            WorkerResponse::error("test".to_owned(), "no"),
        ];
        let response = finish(QueryMetricsOptions::default(), replies);
        assert_eq!(
            response.message,
            "Aggregated the metrics of 1 out of 2 workers, the others did not give theirs. \
             Worker 1: no"
        );
        let content = response.content.and_then(|content| content.content_type);
        let Some(ContentType::Metrics(metrics)) = content else {
            panic!("the metrics of the other worker must be there");
        };
        assert!(metrics.clusters.contains_key("alpha"), "{metrics:?}");
    }

    /// `--names` chose among the metrics of the workers, and the main process showed all
    /// of its own.
    ///
    /// TO SEE THIS RED: call `dump_local_proxy_metrics` in `main_process_metrics`.
    #[test]
    fn a_filter_by_name_holds_for_the_main_process_too() {
        incr!(names::http::REQUESTS);
        incr!(names::http::ERRORS);
        let ask = |metric_names: &[&str]| {
            let options = QueryMetricsOptions {
                metric_names: names_of(metric_names),
                ..Default::default()
            };
            let content = finish(options, vec![worker_that_served(&[])]).content;
            let Some(ContentType::Metrics(metrics)) = content.and_then(|c| c.content_type) else {
                panic!("a query of metrics is answered with metrics");
            };
            metrics.main.into_keys().collect::<Vec<_>>()
        };

        assert_eq!(ask(&[names::http::REQUESTS]), [names::http::REQUESTS]);
        assert!(ask(&["no.such.metric"]).is_empty());
        let all = ask(&[]);
        assert!(
            all.iter().any(|name| name == names::http::REQUESTS),
            "{all:?}"
        );
        assert!(
            all.iter().any(|name| name == names::http::ERRORS),
            "{all:?}"
        );
    }
}

// =========================================================
// Load state

#[derive(Debug)]
struct LoadStateTask {
    /// this task may be called by the main process, without a client
    pub client_token: Option<Token>,
    /// Who asked for the load, as in [`WorkerTask`]. `None` when the main
    /// process loads its own state at startup.
    author: Option<ClientIdentity>,
    /// sozu#1313: per-entry accounting, so an entry no worker acknowledged is
    /// reverted from the main-process state instead of being re-persisted by
    /// the next `SaveState` and re-injected by every later replay.
    pub gatherer: PerEntryGatherer,
    path: String,
}

pub fn load_state(server: &mut Server, client: OptionalClient, path: &str) {
    load_state_from(server, client, path, None);
}

/// [`load_state`], reading `opened` when the caller already holds the file
/// open. `confine` (`crates/bin/src/command/paths.rs`) opens the state file of a peer
/// that does not hold the rights of the main process once it has checked whose
/// file it is: reading that descriptor, rather than walking `path` again, is
/// what keeps the check and the read on the same file. `path` then only names
/// the file in the logs, the audit trail and the answers.
fn load_state_from(
    server: &mut Server,
    mut client: OptionalClient,
    path: &str,
    opened: Option<File>,
) {
    info!("loading state at path {}", path);

    let audit_target = format!("file:{path}");

    let file = match opened.map_or_else(|| File::open(path), Ok) {
        Ok(file) => file,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound) => {
            if let Some(client_ref) = client.as_deref() {
                let (verb, counter) = audit_verb!("state_loaded");
                audit_emit_inline(
                    server,
                    client_ref,
                    EventKind::StateLoaded,
                    verb,
                    counter,
                    audit_target.clone(),
                    AuditResult::Err,
                    AuditExtras {
                        error_code: Some(AuditErrorCode::IoError),
                        ..Default::default()
                    },
                );
            }
            client.finish_failure(format!("Cannot find file at path {path}"));
            return;
        }
        Err(error) => {
            if let Some(client_ref) = client.as_deref() {
                let (verb, counter) = audit_verb!("state_loaded");
                audit_emit_inline(
                    server,
                    client_ref,
                    EventKind::StateLoaded,
                    verb,
                    counter,
                    audit_target.clone(),
                    AuditResult::Err,
                    AuditExtras {
                        error_code: Some(AuditErrorCode::IoError),
                        ..Default::default()
                    },
                );
            }
            client.finish_failure(format!("Cannot open file at path {path}: {error}"));
            return;
        }
    };

    client.return_processing(format!("Parsing state file from {path}..."));

    // sozu#1313: a bounded deadline from the start — the entry count is only
    // known once the file is parsed, so this initial budget covers the
    // degenerate cases (empty or unparseable file) and is re-armed below with
    // the real count, which also restarts the countdown at the END of the
    // fan-out rather than at the beginning of a long parse.
    let worker_timeout = server.config.worker_timeout;
    let task_id = server.new_task(
        Box::new(LoadStateTask {
            client_token: client.as_ref().map(|c| c.token),
            author: client.as_ref().map(|c| c.identity.clone()),
            gatherer: PerEntryGatherer::default(),
            path: path.to_owned(),
        }),
        bulk_replay_timeout(worker_timeout, 0),
    );

    // The channels take an order of `max_command_buffer_size` bytes. Its JSON can be
    // longer: it writes a line break on two bytes, and some characters on six.
    let longest_record = server
        .config
        .max_command_buffer_size
        .max(200_000)
        .saturating_mul(6);
    let mut file = BufReader::new(file);
    let mut record = Vec::new();
    let mut scatter_request_counter = 0usize;
    // sozu#1313: entries the pre-dispatch validation refused. Counted here
    // rather than on `LoadStateTask` because the task is already owned by the
    // server's queue and `Server` exposes no handle to mutate it afterwards —
    // the tally only needs to reach the operator, which the `return_processing`
    // below does.
    let mut skipped_invalid = 0usize;
    // Those of them that the state refused for the sake of an object that it holds
    // already. The configuration file is loaded first, and its settings win
    // (`doc/configure.md`): the state file is not kept for that.
    let mut outranked = 0usize;
    let mut deferral = PortConflictDeferral::default();

    let status = loop {
        let mut request = match next_saved_order(&mut file, longest_record, &mut record) {
            Ok(Some(request)) => request,
            Ok(None) => break Ok(()),
            Err(message) => break Err(message),
        };
        // A dump written before salting existed carries legacy
        // Basic-auth entries: salt them here, reusing the salt the
        // state already holds when it verifies the same password.
        // A dump that already carries salted entries keeps them.
        if let Some(request_type) = request.content.request_type.as_mut() {
            keep_certificates(request_type);
        }
        if let Some(request_type) = request.content.request_type.as_mut()
            && let Err(reason) = salt_cluster_credentials(&server.state, request_type)
        {
            warn!("load_state: skipping an entry: {}", reason);
            count!("config.load_skipped_invalid", 1);
            skipped_invalid += 1;
            continue;
        }
        // sozu#1301: skip an unbuildable listener from the saved
        // state without reserving its address, so a corrected
        // reload can add it (mirrors the dispatch-failure skip).
        // sozu#1313: skip a frontend the workers' router refuses.
        // Dispatched, it would go to every worker, make the load
        // end in failure, and only then be reverted
        // (`revert_unacknowledged`). `warn!`, not `debug!`: an
        // entry silently dropped from the state the operator saved
        // must be visible at the default log level.
        if let Some(request_type) = &request.content.request_type {
            if let Err(reason) = validate_request(request_type, RequestOrigin::Replayed) {
                warn!(
                    "load_state: skipping an entry rejected by pre-dispatch validation: {}",
                    reason
                );
                count!("config.load_skipped_invalid", 1);
                skipped_invalid += 1;
                continue;
            }
            // sozu#1418: an out-of-range H2 knob is NOT a reason to
            // drop a replayed listener. The entry was accepted
            // before the gate existed and is serving today; the
            // workers clamp the threshold to the floor. That clamp
            // LOOSENS the knob by exactly one event — `count >
            // threshold` trips on the first counted event at `0`
            // and on the second at `1` — but `0` is not "no limit"
            // and not a protection level anyone tuned. Dropping
            // the listener instead would unbind it and take every
            // frontend behind it offline — a far larger blast
            // radius than that one event. Keep it, and say so at
            // `warn!` so the operator can fix the source rather
            // than discovering it at the next upgrade.
            if let Err(reason) = validate_h2_knob_floors(request_type) {
                warn!(
                    "load_state: keeping a listener whose H2 knob is out of range — \
                     the workers clamp it to the nearest allowed value: {}. Correct it with \
                     `sozu listener http|https update` (or in the configuration \
                     file) and save the state again.",
                    reason
                );
                count!("config.load_h2_knob_clamped", 1);
            }
        }
        // A cluster gaining a probe port while the state still
        // holds its unix backend waits for the backends that
        // replace it, applied once the whole file is read.
        let Some(request) = deferral.admit(&server.state, request.content) else {
            continue;
        };
        apply_saved_entry(
            server,
            request,
            task_id,
            &mut scatter_request_counter,
            &mut skipped_invalid,
            &mut outranked,
        );
    };

    if status.is_ok() {
        for request in deferral.into_held() {
            apply_saved_entry(
                server,
                request,
                task_id,
                &mut scatter_request_counter,
                &mut skipped_invalid,
                &mut outranked,
            );
        }
    }

    match status {
        Ok(()) => {
            server.rearm_task_timeout(
                task_id,
                bulk_replay_timeout(worker_timeout, scatter_request_counter),
            );
            server.note_state_file(Path::new(path), skipped_invalid == outranked);
            if skipped_invalid > 0 {
                // sozu#1313: the load is deliberately NOT aborted — every valid
                // entry still applies — but the operator must learn that the
                // state they reloaded is not the state they saved.
                client.return_processing(format!(
                    "load_state: skipped {skipped_invalid} invalid entries — see the main process warnings"
                ));
            }
            client.return_processing("Applying state file...");
            // Success audit is emitted from `LoadStateTask::on_finish` once
            // every worker has acknowledged — that's where we know the final
            // ok/err split.
        }
        Err(message) => {
            if let Some(client_ref) = client.as_deref() {
                let (verb, counter) = audit_verb!("state_loaded");
                audit_emit_inline(
                    server,
                    client_ref,
                    EventKind::StateLoaded,
                    verb,
                    counter,
                    audit_target,
                    AuditResult::Err,
                    AuditExtras {
                        error_code: Some(AuditErrorCode::IoError),
                        ..Default::default()
                    },
                );
            }
            server.note_state_file(Path::new(path), false);
            // The records before the one that cannot be read stay applied, and
            // `LoadStateTask::on_finish` will not run.
            server.mark_state_changed(client.is_some());
            client.finish_failure(message);
            server.cancel_task(task_id);
        }
    }
}

/// Align the protected journal with a request the main state has just
/// accepted (or an inverse it has just applied): the held values survive an
/// ordinary rewrite of a cluster's health check only for a check they were
/// issued for. Requests that touch no health check change nothing.
fn align_protected_journal(server: &mut Server, request: &Request) {
    if let Some((cluster, config)) = request
        .request_type
        .as_ref()
        .and_then(super::protected::ordinary_health_check_change)
    {
        server.protected.ordinary_change(cluster, config);
    }
}

/// Applies one entry of a saved state to the main state, then scatters it to
/// the workers; an entry the state refuses never enters `ConfigState` and is
/// never scattered.
fn apply_saved_entry(
    server: &mut Server,
    mut request: Request,
    task_id: usize,
    scatter_request_counter: &mut usize,
    skipped_invalid: &mut usize,
    outranked: &mut usize,
) {
    // A frontend removal in the file reaches the workers with the position of
    // the frontend the state holds, as a live one does in `worker_request`. A
    // state Sōzu saved holds no removal, so a saved state is replayed as it
    // was written.
    if let Some(request_type) = request.request_type.as_mut() {
        server.state.align_frontend_removal(request_type);
    }
    let inverse = undo_of_entry(&server.state, &request);
    if let Err(error) = server.state.dispatch(&request) {
        // Say so, because at startup there is no client to carry the reason.
        warn!("load_state: skipping an entry the state refused: {}", error);
        count!("config.load_skipped_invalid", 1);
        // The tally the operator is shown covers BOTH skip branches: an entry
        // the state refused is just as absent from the loaded state as one
        // validation refused.
        *skipped_invalid += 1;
        // A state that holds nothing would take it.
        if ConfigState::new().dispatch(&request).is_ok() {
            *outranked += 1;
        }
    } else {
        // The state file decides the clusters it adds, removes or rewrites the
        // health check of: a file-backed order of a cold start never replaces
        // them.
        if let Some(request_type) = &request.request_type {
            server.protected.saved_entry_dispatched(request_type);
        }
        // The values held for a cluster follow the metadata the state now
        // holds, exactly as for a live order.
        align_protected_journal(server, &request);
        // INVARIANT: the scatter request_id advances by exactly one per
        // dispatched request. `scatter_on` embeds it in the per-worker request
        // id, so a stale or repeated counter would collide two in-flight ids
        // and silently drop a worker's response, hanging the task. Snapshot is
        // read only inside the assert → ungated for the release (E0425) build.
        let counter_before = *scatter_request_counter;
        *scatter_request_counter += 1;
        debug_assert_eq!(
            *scatter_request_counter,
            counter_before + 1,
            "load_state must advance the scatter request_id by exactly one per dispatch"
        );
        scatter_accepted_entry(server, request, inverse, task_id, *scatter_request_counter);
    }
}

/// What takes one entry of a bulk apply path back, as a live order, from what `state`
/// holds before it. A listener that no worker could open stays active: those that start
/// later try again.
fn undo_of_entry(state: &ConfigState, entry: &Request) -> Option<Undo> {
    let request_type = entry.request_type.as_ref()?;
    if matches!(request_type, RequestType::ActivateListener(_)) {
        return None;
    }
    state.undo_for(request_type)
}

/// Scatter one entry of a bulk apply path that the main process state has just
/// accepted, and register its revert on [`Server::rollbacks`] first: the entry
/// is a change to the state like any order, and a newer order on the same
/// object must not be undone before it, nor this entry before that order.
fn scatter_accepted_entry(
    server: &mut Server,
    request: Request,
    inverse: Option<Undo>,
    task_id: usize,
    request_id: usize,
) {
    let ticket = server.claim_rollback(&request, inverse);
    server.scatter_on(request, task_id, request_id, None);
    if let Some(ticket) = ticket {
        server.adopt_rollback_ticket(task_id, request_id, ticket);
    }
}

impl GatheringTask for LoadStateTask {
    fn client_token(&self) -> Option<Token> {
        self.client_token
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        &mut self.gatherer
    }

    fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        Ok(TaskSnapshot::Request(Box::new(
            RequestTaskSnapshot::LoadState {
                client_token: self.client_token.map(|token| token.0),
                gatherer: self.gatherer.clone(),
                path: self.path.clone(),
                author: self.author.clone(),
            },
        )))
    }

    fn on_finish(
        self: Box<Self>,
        server: &mut Server,
        client: &mut OptionalClient,
        timed_out: bool,
    ) {
        let Self {
            client_token,
            author,
            gatherer,
            path,
        } = *self;
        let ok = gatherer.inner.ok;
        let errors = gatherer.inner.errors;
        // PRECONDITION: the gatherer ran to completion — either every expected
        // worker answered, or the bounded deadline of `bulk_replay_timeout`
        // fired. Before sozu#1313 this path scattered with `Timeout::None` and
        // could only end the first way, which is exactly why a worker killed
        // mid-replay hung `sozu state load` with no answer at all.
        debug_assert!(
            timed_out || gatherer.has_finished(),
            "LoadStateTask::on_finish: must be finished (ok+errors >= expected) unless timed out"
        );
        // sozu#1313: revert every replayed entry NO worker acknowledged, so the
        // main process does not keep — and `SaveState` does not re-persist — an
        // entry the whole fleet refused. Runs before `update_counts` so the
        // frontend/backend gauges reflect the reverted state.
        let origin = match client_token {
            Some(_) => Origin::Client,
            None => Origin::SavedState,
        };
        let (reverted, kept) = revert_unacknowledged(server, &gatherer, timed_out, origin);
        let kept = kept_unconfirmed(kept, origin);
        server.update_counts();
        if reverted > 0 || gatherer.has_refused_change(timed_out, origin) {
            server.note_state_file(Path::new(&path), false);
        }
        server.mark_state_changed(author.is_some());
        // A timeout is a failure, never a success: entries were left
        // unacknowledged, and the reverts above already assume as much.
        let failed = errors > 0 || timed_out;
        let result = if failed {
            AuditResult::Err
        } else {
            AuditResult::Ok
        };
        // INVARIANT: the audit result matches the outcome — an `ok:N errors:0`
        // line that did not time out must be tagged Ok, anything else Err.
        debug_assert_eq!(
            matches!(result, AuditResult::Ok),
            errors == 0 && !timed_out,
            "LoadStateTask audit result must agree with the worker error tally and the deadline"
        );
        // The one audit line of a load, so it does not wait on the client: one
        // that left would take every trace of the load with it.
        if let Some(author) = author_of(author, client) {
            let (verb, counter) = audit_verb!("state_loaded");
            audit_emit_inline(
                server,
                &author,
                EventKind::StateLoaded,
                verb,
                counter,
                format!("file:{path} ok:{ok} errors:{errors} reverted:{reverted}"),
                result,
                AuditExtras {
                    error_code: failed.then_some(if timed_out {
                        AuditErrorCode::WorkerTimeout
                    } else {
                        AuditErrorCode::WorkerFailure
                    }),
                    ..Default::default()
                },
            );
        }
        if !failed {
            client.finish_ok(format!(
                "Successfully loaded state from path {path}, {ok} ok messages, {errors} errors"
            ));
            return;
        }
        // `was_loaded` (`crates/connectors/pulsar/src/svc/messaging/connector.rs`)
        // reads this text to tell a refusal from a deadline.
        client.finish_failure(format!(
            "loading state: {ok} ok messages, {errors} errors, timed out: {timed_out}, \
             reverted entries: {reverted}{kept}"
        ));
    }
}

// ==========================================================
// status

#[derive(Debug)]
struct StatusTask {
    pub client_token: Token,
    pub gatherer: DefaultGatherer,
    worker_infos: HashMap<WorkerId, WorkerInfo>,
}

fn status(server: &mut Server, client: &mut ClientSession) {
    client.return_processing("Querying status of workers...");

    let worker_infos = server
        .workers
        .values()
        .map(|worker| (worker.id, worker.querying_info()))
        .collect();

    server.scatter(
        RequestType::Status(Status {}).into(),
        Box::new(StatusTask {
            client_token: client.token,
            gatherer: DefaultGatherer::default(),
            worker_infos,
        }),
        Timeout::Default,
        None,
    );
}

impl GatheringTask for StatusTask {
    fn client_token(&self) -> Option<Token> {
        Some(self.client_token)
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        &mut self.gatherer
    }

    fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        Ok(TaskSnapshot::Request(Box::new(
            RequestTaskSnapshot::Status {
                client_token: self.client_token.0,
                gatherer: self.gatherer.clone(),
                worker_infos: self.worker_infos.clone(),
            },
        )))
    }

    fn on_finish(
        mut self: Box<Self>,
        server: &mut Server,
        client: &mut OptionalClient,
        _timed_out: bool,
    ) {
        for (worker_id, response) in self.gatherer.responses {
            let new_run_state = match ResponseStatus::try_from(response.status) {
                Ok(ResponseStatus::Ok) => RunState::Running,
                Ok(ResponseStatus::Processing) => continue,
                Ok(ResponseStatus::Failure) => RunState::NotAnswering,
                Err(e) => {
                    warn!("error decoding response status: {}", e);
                    continue;
                }
            };

            // The probe only resolves the `NotAnswering` placeholder that
            // `querying_info` gives a running worker. A `Stopping` worker still
            // answers while it drains, and its answer must not report it as
            // running (sozu#1672); a `Stopped` one is never probed.
            self.worker_infos
                .entry(worker_id)
                .and_modify(|worker_info| {
                    if worker_info.run_state == RunState::NotAnswering as i32 {
                        worker_info.run_state = new_run_state as i32;
                    }
                });
        }

        let worker_info_vec = WorkerInfos {
            vec: self.worker_infos.into_values().collect(),
            missing: Some(server.missing_workers()),
        };
        let message = match server.explain_missing_workers() {
            Some(missing) => format!("Collected the status of workers. {missing}"),
            None => "Successfully collected the status of workers".to_owned(),
        };

        client.finish_ok_with_content(ContentType::Workers(worker_info_vec).into(), message);
    }
}

// ==========================================================
// Soft stop and hard stop

#[derive(Debug)]
struct StopTask {
    /// `None` when the stop comes from `SIGTERM` rather than a client
    pub client_token: Option<Token>,
    pub gatherer: DefaultGatherer,
    pub hardness: bool,
    exit_check: Option<StopExitCheck>,
}

#[derive(Debug)]
struct StopExitCheck {
    deadline: Instant,
    workers_timed_out: bool,
}

/// stop the main process and workers, true for hard stop
fn stop(server: &mut Server, client: &mut ClientSession, hardness: bool) {
    let (verb, counter) = audit_verb!("sozu_stop_requested");
    audit_emit_inline(
        server,
        client,
        EventKind::SozuStopRequested,
        verb,
        counter,
        format!("stop:{}", if hardness { "hard" } else { "soft" }),
        AuditResult::Ok,
        AuditExtras::default(),
    );

    if server.run_state == ServerState::Stopping {
        client.queue_stop_response(
            ResponseStatus::Ok,
            "The main process is already stopping",
            "Main is stopping.",
            1,
        );
        return;
    }

    if !begin_stop(server, Some(client.token), hardness) {
        client.channel.readiness = sozu_command_lib::ready::Ready::ERROR;
        return;
    }
    let progress = if hardness {
        "Performing hard stop..."
    } else {
        "Performing soft stop..."
    };
    client.queue_stop_response(ResponseStatus::Processing, progress, "", 1);
}

/// Open the shutdown sequence: fan `SoftStop` or `HardStop` out to the workers,
/// then confirm exit of any retained handoff child before stopping the main.
/// Shared by the `SoftStop` / `HardStop` verbs and by `SIGTERM`
/// (`CommandHub::on_sigterm`), which has no client to answer.
/// Returns false if this client's outstanding request count is exhausted.
pub(super) fn begin_stop(server: &mut Server, client_token: Option<Token>, hardness: bool) -> bool {
    debug_assert_ne!(server.run_state, ServerState::Stopping);
    if let Some(stop) = server.pending_stop.as_mut() {
        if let Some(token) = client_token {
            let count = stop.clients.entry(token).or_default();
            let Some(total) = count.checked_add(1) else {
                error!(
                    "pending stop request count exhausted for client token {:?}",
                    token
                );
                return false;
            };
            *count = total;
        }
        if stop.hard || !hardness {
            return true;
        }
    }

    let task = Box::new(StopTask {
        client_token,
        gatherer: DefaultGatherer::default(),
        hardness,
        exit_check: None,
    });

    // The state transfers control of retained replacements from upgrades to
    // shutdown before any stop order is queued.
    server.run_state = ServerState::WorkersStopping;
    let (request, timeout) = if hardness {
        (RequestType::HardStop(HardStop {}), Timeout::Default)
    } else {
        (RequestType::SoftStop(SoftStop {}), Timeout::None)
    };
    let task_id = server.new_task(task, timeout);
    if let Some(stop) = server.pending_stop.as_mut() {
        // The Hub retires the soft task and its routes before another sweep.
        // Its clients and recorded failures belong to the shared attempt.
        debug_assert!(hardness && !stop.hard && stop.superseded.is_none());
        stop.superseded = Some(stop.task_id);
        stop.task_id = task_id;
        stop.hard = true;
    } else {
        server.pending_stop = Some(PendingStop {
            task_id,
            hard: hardness,
            clients: client_token.into_iter().map(|token| (token, 1)).collect(),
            failed_workers: Default::default(),
            forced_exits: Default::default(),
            superseded: None,
            outcome: None,
        });
    }
    server.scatter_on(request.into(), task_id, 0, None);
    true
}

impl GatheringTask for StopTask {
    fn client_token(&self) -> Option<Token> {
        self.client_token
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        self
    }

    fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        if self.exit_check.is_some() {
            return Err(TaskSnapshotError::ListenerHandoffInFlight);
        }
        Ok(TaskSnapshot::Request(Box::new(RequestTaskSnapshot::Stop {
            client_token: self.client_token.map(|token| token.0),
            gatherer: self.gatherer.clone(),
            hardness: self.hardness,
        })))
    }

    fn on_finish(
        mut self: Box<Self>,
        server: &mut Server,
        _client: &mut OptionalClient,
        timed_out: bool,
    ) {
        debug_assert_eq!(server.run_state, ServerState::WorkersStopping);
        let mut stop = server
            .pending_stop
            .take()
            .expect("stop task owns the pending stop");
        debug_assert_eq!(stop.hard, self.hardness);
        let now = server.now();
        let starting_exit_check = self.exit_check.is_none();
        let exit_check = self.exit_check.take().unwrap_or_else(|| StopExitCheck {
            deadline: now + Duration::from_secs(u64::from(server.config.worker_timeout.max(1))),
            workers_timed_out: timed_out,
        });
        let remaining = exit_check.deadline.saturating_duration_since(now);
        if !server.listener_handoff_replacements.is_empty() {
            if self.hardness && timed_out && starting_exit_check {
                server.disconnect_unanswered_workers(&self.gatherer.responses);
            }
            let replacements: Vec<_> = server
                .listener_handoff_replacements
                .iter()
                .map(|(&source, replacement)| (source, replacement.worker_id))
                .collect();
            let mut unconfirmed = Vec::new();
            for (source, worker_id) in replacements {
                let acknowledged = self.gatherer.responses.iter().any(|(id, response)| {
                    *id == worker_id
                        && ResponseStatus::try_from(response.status) == Ok(ResponseStatus::Ok)
                });
                let retry_kill = self.hardness && !acknowledged;
                if server.replacement_has_exited(worker_id, retry_kill) {
                    server.listener_handoff_replacements.remove(&source);
                    if !acknowledged
                        && server
                            .workers
                            .values()
                            .any(|worker| worker.id == worker_id && worker.exit_was_killed)
                    {
                        stop.forced_exits.insert(worker_id);
                        if !self.hardness {
                            stop.failed_workers.insert(worker_id);
                        }
                    }
                } else {
                    unconfirmed.push(worker_id);
                }
            }
            if !unconfirmed.is_empty() {
                if !remaining.is_zero() {
                    self.exit_check = Some(exit_check);
                    stop.task_id =
                        server.new_task(self, Timeout::Custom(remaining.min(REAP_POLL_INTERVAL)));
                } else {
                    unconfirmed.sort_unstable();
                    stop.outcome = Some(StopOutcome {
                        stop_main: false,
                        result: Err(format!(
                            "Shutdown could not confirm exit of replacement worker(s) {unconfirmed:?}. The main process remains up. Retry a hard stop to reconcile"
                        )),
                    });
                }
                server.pending_stop = Some(stop);
                return;
            }
        }
        debug_assert!(server.listener_handoff_replacements.is_empty());
        if server.observe_unconfirmed_stopped_workers() && !remaining.is_zero() {
            self.exit_check = Some(exit_check);
            stop.task_id =
                server.new_task(self, Timeout::Custom(remaining.min(REAP_POLL_INTERVAL)));
            server.pending_stop = Some(stop);
            return;
        }
        let timed_out = self.hardness && exit_check.workers_timed_out;
        let failed = timed_out || !stop.failed_workers.is_empty();
        let message = if timed_out {
            format!(
                "Hard stop timed out ({} acknowledged, {} failed). The main is stopping.",
                self.gatherer.ok,
                stop.failed_workers.len(),
            )
        } else if failed {
            format!(
                "Worker stops: {} acknowledged, {} failed. The main is stopping.",
                self.gatherer.ok,
                stop.failed_workers.len(),
            )
        } else {
            format!(
                "Successfully closed {} workers, 0 errors, stopping the main process...",
                self.gatherer.ok,
            )
        };
        stop.outcome = Some(StopOutcome {
            stop_main: true,
            result: if failed { Err(message) } else { Ok(message) },
        });
        server.pending_stop = Some(stop);
    }
}

impl Gatherer for StopTask {
    fn inc_expected_responses(&mut self, count: usize) {
        self.gatherer.inc_expected_responses(count);
    }

    fn has_finished(&self) -> bool {
        // A continuation wakes on its timer even when every route is retired.
        self.exit_check.is_none() && self.gatherer.has_finished()
    }

    fn on_message(
        &mut self,
        server: &mut Server,
        client: &mut OptionalClient,
        worker_id: WorkerId,
        message: WorkerResponse,
    ) {
        match ResponseStatus::try_from(message.status) {
            Ok(ResponseStatus::Failure) => {
                // Record the result before the task or its routes can be
                // superseded. Only the gatherer counts replies for this fan-out.
                if let Some(stop) = server.pending_stop.as_mut() {
                    stop.failed_workers.insert(worker_id);
                }
            }
            Ok(ResponseStatus::Processing) => {
                if let Some(client) = client {
                    client.queue_stop_response(
                        ResponseStatus::Processing,
                        &format!(
                            "Worker {} is processing {}. {}",
                            worker_id, message.id, message.message
                        ),
                        "Worker stop in progress.",
                        1,
                    );
                }
                return;
            }
            _ => {}
        }
        self.gatherer.on_message(server, client, worker_id, message);
    }
}

// =========================================================
// Patch diff formatters — for the audit `target=` field.
// Walk each Option field of the patch and, when a pre-patch listener
// snapshot is available, emit `field=old→new` so operators see both the
// prior and the replacement value. Falls back to `field=new` (no arrow)
// when no current listener is known (e.g. patch arriving before the
// listener is registered) so the audit line never swallows a change.
//
// Helpers live inline as macros instead of functions so `stringify!($field)`
// picks up each field name without runtime formatting.

/// One side of a `proxy_protocol_trusted_sources` change in the audit trail:
/// the entries joined by commas, `<any>` for an empty list, which lets any
/// peer send the PROXY protocol header.
fn trusted_sources_label(sources: &[String]) -> String {
    if sources.is_empty() {
        "<any>".to_owned()
    } else {
        sources.join(",")
    }
}

/// The statuses whose answer a patch changes, without the templates, which can
/// be whole pages. An empty template keeps the one of the listener.
fn patched_answers(answers: &BTreeMap<String, String>) -> Option<String> {
    let statuses: Vec<&str> = answers
        .iter()
        .filter(|(_, template)| !template.is_empty())
        .map(|(status, _)| status.as_str())
        .collect();
    (!statuses.is_empty()).then(|| format!("answers=<patched:{}>", statuses.join(",")))
}

/// One side of a change of the HSTS policy of a listener in the audit trail:
/// the header that it gives, without the spaces, which separate two fields.
fn hsts_label(policy: Option<&HstsConfig>) -> String {
    let Some(policy) = policy else {
        return "<none>".to_owned();
    };
    if policy.enabled != Some(true) {
        return "<disabled>".to_owned();
    }
    let header = render_hsts(policy).unwrap_or_else(|| "<no max-age>".to_owned());
    let replaces = match policy.force_replace_backend {
        Some(true) => ";force_replace_backend",
        _ => "",
    };
    format!("{}{replaces}", header.replace("; ", ";"))
}

fn format_patch_diff_http(
    p: &UpdateHttpListenerConfig,
    current: Option<&sozu_command_lib::proto::command::HttpListenerConfig>,
) -> String {
    // Every field, so that one added to the schema does not compile until the trail
    // says it.
    let UpdateHttpListenerConfig {
        address: _,
        public_address,
        expect_proxy,
        sticky_name,
        front_timeout,
        back_timeout,
        connect_timeout,
        request_timeout,
        http_answers,
        h2_max_rst_stream_per_window,
        h2_max_ping_per_window,
        h2_max_settings_per_window,
        h2_max_empty_data_per_window,
        h2_max_continuation_frames,
        h2_max_glitch_count,
        h2_initial_connection_window,
        h2_max_concurrent_streams,
        h2_stream_shrink_ratio,
        h2_max_rst_stream_lifetime,
        h2_max_rst_stream_abusive_lifetime,
        h2_max_rst_stream_emitted_lifetime,
        h2_max_header_list_size,
        h2_max_header_table_size,
        h2_stream_idle_timeout_seconds,
        h2_stream_read_grace_seconds,
        h2_graceful_shutdown_deadline_seconds,
        h2_max_window_update_stream0_per_window,
        sozu_id_header,
        answers,
        elide_x_real_ip,
        send_x_real_ip,
        h2_max_header_fields,
        forwarded_headers,
        h2_stream_refusal_percent,
        h2c_prior_knowledge,
        drain_timeout_seconds,
        proxy_protocol_trusted_sources,
        elide_client_forwarding_headers,
    } = p;
    let mut parts: Vec<String> = Vec::new();
    // Patch field is `Option<T>`, current field is `T` (required on the
    // stored listener): `to_string()` directly.
    macro_rules! diff_req_copy {
        ($field:ident) => {
            if let Some(v) = $field {
                let old = current
                    .map(|c| c.$field.to_string())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    macro_rules! diff_req_str {
        ($field:ident) => {
            if let Some(v) = $field.as_deref() {
                let old = current
                    .map(|c| c.$field.clone())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    // Patch field is `Option<T>`, current field is `Option<T>` (optional on
    // the stored listener): flatten current via `and_then`.
    macro_rules! diff_opt_copy {
        ($field:ident) => {
            if let Some(v) = $field {
                let old = current
                    .and_then(|c| c.$field)
                    .map(|o| o.to_string())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    macro_rules! diff_opt_str {
        ($field:ident) => {
            if let Some(v) = $field.as_deref() {
                let old = current
                    .and_then(|c| c.$field.clone())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    if let Some(v) = public_address {
        let old = current
            .and_then(|c| c.public_address)
            .map(|o| o.to_string())
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!("public_address={old}→{v}"));
    }
    diff_req_copy!(expect_proxy);
    if let Some(patch) = proxy_protocol_trusted_sources {
        let old = current
            .map(|c| trusted_sources_label(&c.proxy_protocol_trusted_sources))
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!(
            "proxy_protocol_trusted_sources={old}→{}",
            trusted_sources_label(&patch.sources)
        ));
    }
    diff_req_str!(sticky_name);
    diff_req_copy!(front_timeout);
    diff_req_copy!(back_timeout);
    diff_req_copy!(connect_timeout);
    diff_req_copy!(request_timeout);
    if http_answers.is_some() {
        parts.push("http_answers=<patched>".to_owned());
    }
    parts.extend(patched_answers(answers));
    diff_opt_copy!(h2_max_rst_stream_per_window);
    diff_opt_copy!(h2_max_ping_per_window);
    diff_opt_copy!(h2_max_settings_per_window);
    diff_opt_copy!(h2_max_empty_data_per_window);
    diff_opt_copy!(h2_max_continuation_frames);
    diff_opt_copy!(h2_max_glitch_count);
    diff_opt_copy!(h2_initial_connection_window);
    diff_opt_copy!(h2_max_concurrent_streams);
    diff_opt_copy!(h2_stream_shrink_ratio);
    diff_opt_copy!(h2_max_rst_stream_lifetime);
    diff_opt_copy!(h2_max_rst_stream_abusive_lifetime);
    diff_opt_copy!(h2_max_rst_stream_emitted_lifetime);
    diff_opt_copy!(h2_max_header_list_size);
    diff_opt_copy!(h2_max_header_table_size);
    diff_opt_copy!(h2_max_header_fields);
    diff_opt_copy!(h2_stream_refusal_percent);
    diff_opt_copy!(h2_stream_idle_timeout_seconds);
    diff_opt_copy!(h2_stream_read_grace_seconds);
    diff_opt_copy!(h2_graceful_shutdown_deadline_seconds);
    diff_opt_copy!(drain_timeout_seconds);
    diff_opt_copy!(h2_max_window_update_stream0_per_window);
    diff_opt_str!(sozu_id_header);
    if let Some(v) = forwarded_headers {
        let old = current
            .and_then(|c| c.forwarded_headers)
            .map(forwarded_headers_label)
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!(
            "forwarded_headers={old}→{}",
            forwarded_headers_label(*v)
        ));
    }
    diff_opt_copy!(h2c_prior_knowledge);
    // An absent key is the default, `false`: shown as such, not as `?`,
    // which stays for a listener the main process does not know.
    macro_rules! diff_flag {
        ($field:ident) => {
            if let Some(v) = $field {
                let old = current
                    .map(|c| c.$field.unwrap_or(false).to_string())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    diff_flag!(elide_client_forwarding_headers);
    diff_flag!(elide_x_real_ip);
    diff_flag!(send_x_real_ip);
    if parts.is_empty() {
        "(no-op)".to_owned()
    } else {
        parts.join(" ")
    }
}

fn format_patch_diff_https(
    p: &UpdateHttpsListenerConfig,
    current: Option<&sozu_command_lib::proto::command::HttpsListenerConfig>,
) -> String {
    // Every field, so that one added to the schema does not compile until the trail
    // says it.
    let UpdateHttpsListenerConfig {
        address: _,
        public_address,
        expect_proxy,
        sticky_name,
        front_timeout,
        back_timeout,
        connect_timeout,
        request_timeout,
        http_answers,
        alpn_protocols,
        strict_sni_binding,
        disable_http11,
        h2_max_rst_stream_per_window,
        h2_max_ping_per_window,
        h2_max_settings_per_window,
        h2_max_empty_data_per_window,
        h2_max_continuation_frames,
        h2_max_glitch_count,
        h2_initial_connection_window,
        h2_max_concurrent_streams,
        h2_stream_shrink_ratio,
        h2_max_rst_stream_lifetime,
        h2_max_rst_stream_abusive_lifetime,
        h2_max_rst_stream_emitted_lifetime,
        h2_max_header_list_size,
        h2_max_header_table_size,
        h2_stream_idle_timeout_seconds,
        h2_stream_read_grace_seconds,
        h2_graceful_shutdown_deadline_seconds,
        h2_max_window_update_stream0_per_window,
        sozu_id_header,
        answers,
        elide_x_real_ip,
        send_x_real_ip,
        hsts,
        h2_max_header_fields,
        forwarded_headers,
        h2_stream_refusal_percent,
        client_auth_policy,
        drain_timeout_seconds,
        proxy_protocol_trusted_sources,
        elide_client_forwarding_headers,
    } = p;
    let mut parts: Vec<String> = Vec::new();
    macro_rules! diff_req_copy {
        ($field:ident) => {
            if let Some(v) = $field {
                let old = current
                    .map(|c| c.$field.to_string())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    macro_rules! diff_req_str {
        ($field:ident) => {
            if let Some(v) = $field.as_deref() {
                let old = current
                    .map(|c| c.$field.clone())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    macro_rules! diff_opt_copy {
        ($field:ident) => {
            if let Some(v) = $field {
                let old = current
                    .and_then(|c| c.$field)
                    .map(|o| o.to_string())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    macro_rules! diff_opt_str {
        ($field:ident) => {
            if let Some(v) = $field.as_deref() {
                let old = current
                    .and_then(|c| c.$field.clone())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    if let Some(v) = public_address {
        let old = current
            .and_then(|c| c.public_address)
            .map(|o| o.to_string())
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!("public_address={old}→{v}"));
    }
    diff_req_copy!(expect_proxy);
    if let Some(patch) = proxy_protocol_trusted_sources {
        let old = current
            .map(|c| trusted_sources_label(&c.proxy_protocol_trusted_sources))
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!(
            "proxy_protocol_trusted_sources={old}→{}",
            trusted_sources_label(&patch.sources)
        ));
    }
    diff_req_str!(sticky_name);
    diff_req_copy!(front_timeout);
    diff_req_copy!(back_timeout);
    diff_req_copy!(connect_timeout);
    diff_req_copy!(request_timeout);
    if http_answers.is_some() {
        parts.push("http_answers=<patched>".to_owned());
    }
    parts.extend(patched_answers(answers));
    if let Some(alpn) = alpn_protocols {
        let old = current
            .map(|c| c.alpn_protocols.join(","))
            .unwrap_or_else(|| "?".to_owned());
        let new = if alpn.values.is_empty() {
            "<reset>".to_owned()
        } else {
            alpn.values.join(",")
        };
        parts.push(format!("alpn_protocols={old}→{new}"));
    }
    if let Some(policy) = client_auth_policy {
        // Mode and counts only: the CA and CRL entries are PEM bodies.
        let summary = |policy: &sozu_command_lib::proto::command::ClientAuthPolicy| {
            format!(
                "{}/{}ca/{}crl",
                policy.client_auth.unwrap_or_default(),
                policy.client_ca_certificates.len(),
                policy.client_ca_crls.len()
            )
        };
        let old = current
            .map(|c| summary(&c.client_auth_policy()))
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!("client_auth_policy={old}→{}", summary(policy)));
    }
    diff_opt_copy!(strict_sni_binding);
    diff_opt_copy!(disable_http11);
    diff_opt_copy!(h2_max_rst_stream_per_window);
    diff_opt_copy!(h2_max_ping_per_window);
    diff_opt_copy!(h2_max_settings_per_window);
    diff_opt_copy!(h2_max_empty_data_per_window);
    diff_opt_copy!(h2_max_continuation_frames);
    diff_opt_copy!(h2_max_glitch_count);
    diff_opt_copy!(h2_initial_connection_window);
    diff_opt_copy!(h2_max_concurrent_streams);
    diff_opt_copy!(h2_stream_shrink_ratio);
    diff_opt_copy!(h2_max_rst_stream_lifetime);
    diff_opt_copy!(h2_max_rst_stream_abusive_lifetime);
    diff_opt_copy!(h2_max_rst_stream_emitted_lifetime);
    diff_opt_copy!(h2_max_header_list_size);
    diff_opt_copy!(h2_max_header_table_size);
    diff_opt_copy!(h2_max_header_fields);
    diff_opt_copy!(h2_stream_refusal_percent);
    diff_opt_copy!(h2_stream_idle_timeout_seconds);
    diff_opt_copy!(h2_stream_read_grace_seconds);
    diff_opt_copy!(h2_graceful_shutdown_deadline_seconds);
    diff_opt_copy!(drain_timeout_seconds);
    diff_opt_copy!(h2_max_window_update_stream0_per_window);
    diff_opt_str!(sozu_id_header);
    if let Some(v) = forwarded_headers {
        let old = current
            .and_then(|c| c.forwarded_headers)
            .map(forwarded_headers_label)
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!(
            "forwarded_headers={old}→{}",
            forwarded_headers_label(*v)
        ));
    }
    // An absent key is the default, `false`: shown as such, not as `?`,
    // which stays for a listener the main process does not know.
    macro_rules! diff_flag {
        ($field:ident) => {
            if let Some(v) = $field {
                let old = current
                    .map(|c| c.$field.unwrap_or(false).to_string())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    diff_flag!(elide_client_forwarding_headers);
    diff_flag!(elide_x_real_ip);
    diff_flag!(send_x_real_ip);
    if let Some(policy) = hsts {
        let old = current
            .map(|c| hsts_label(c.hsts.as_ref()))
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!("hsts={old}→{}", hsts_label(Some(policy))));
    }
    if parts.is_empty() {
        "(no-op)".to_owned()
    } else {
        parts.join(" ")
    }
}

fn format_patch_diff_tcp(
    p: &UpdateTcpListenerConfig,
    current: Option<&sozu_command_lib::proto::command::TcpListenerConfig>,
) -> String {
    // Every field, so that one added to the schema does not compile until the trail
    // says it.
    let UpdateTcpListenerConfig {
        address: _,
        public_address,
        expect_proxy,
        front_timeout,
        back_timeout,
        connect_timeout,
        drain_timeout_seconds,
        proxy_protocol_trusted_sources,
    } = p;
    let mut parts: Vec<String> = Vec::new();
    macro_rules! diff_req_copy {
        ($field:ident) => {
            if let Some(v) = $field {
                let old = current
                    .map(|c| c.$field.to_string())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    if let Some(v) = public_address {
        let old = current
            .and_then(|c| c.public_address)
            .map(|o| o.to_string())
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!("public_address={old}→{v}"));
    }
    diff_req_copy!(expect_proxy);
    if let Some(patch) = proxy_protocol_trusted_sources {
        let old = current
            .map(|c| trusted_sources_label(&c.proxy_protocol_trusted_sources))
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!(
            "proxy_protocol_trusted_sources={old}→{}",
            trusted_sources_label(&patch.sources)
        ));
    }
    diff_req_copy!(front_timeout);
    diff_req_copy!(back_timeout);
    diff_req_copy!(connect_timeout);
    if let Some(v) = drain_timeout_seconds {
        let old = current
            .and_then(|c| c.drain_timeout_seconds)
            .map(|o| o.to_string())
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!("drain_timeout_seconds={old}→{v}"));
    }
    if parts.is_empty() {
        "(no-op)".to_owned()
    } else {
        parts.join(" ")
    }
}

/// Render a UDP listener patch as a compact `field=old→new` diff for the audit
/// trail, mirroring [`format_patch_diff_tcp`]. UDP has no `expect_proxy` /
/// `connect_timeout`; its distinguishing knobs are `max_rx_datagram_size` and
/// `max_flows`.
fn format_patch_diff_udp(
    p: &UpdateUdpListenerConfig,
    current: Option<&sozu_command_lib::proto::command::UdpListenerConfig>,
) -> String {
    // Every field, so that one added to the schema does not compile until the trail
    // says it.
    let UpdateUdpListenerConfig {
        address: _,
        public_address,
        front_timeout,
        back_timeout,
        max_rx_datagram_size,
        max_flows,
    } = p;
    let mut parts: Vec<String> = Vec::new();
    macro_rules! diff_req_copy {
        ($field:ident) => {
            if let Some(v) = $field {
                let old = current
                    .map(|c| c.$field.to_string())
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("{}={old}→{v}", stringify!($field)));
            }
        };
    }
    if let Some(v) = public_address {
        let old = current
            .and_then(|c| c.public_address)
            .map(|o| o.to_string())
            .unwrap_or_else(|| "?".to_owned());
        parts.push(format!("public_address={old}→{v}"));
    }
    diff_req_copy!(front_timeout);
    diff_req_copy!(back_timeout);
    diff_req_copy!(max_rx_datagram_size);
    diff_req_copy!(max_flows);
    if parts.is_empty() {
        "(no-op)".to_owned()
    } else {
        parts.join(" ")
    }
}

#[cfg(test)]
mod audit_format_tests {
    //! Drift-guard for the audit log line. Rejects any accidental change to
    //! the MUX `Session(...)` layout that would break downstream grep-based
    //! consumers (SIEM pipelines, operator shell recipes).
    //!
    //! The default thread-local logger reports `is_logger_colored() == false`
    //! (see `LOGGER_COLORED` in `crates/command/src/logging/logs.rs`), so
    //! `ansi_palette()` returns empty strings and the rendered line is
    //! ANSI-free — stable to match with a plain regex.
    use super::{
        AUDIT_LEASE_ID_MAX_CHARS, AUDIT_REASON_MAX_CHARS, AuditEntry, AuditErrorCode, AuditExtras,
        AuditResult, FanoutStatus, FanoutSummary, SOZU_BUILD_GIT_SHA, SOZU_VERSION, actor_role,
        rfc3339_utc,
    };
    use regex::Regex;
    use rusty_ulid::Ulid;
    use sozu_command_lib::{ObjectKind, proto::command::EventKind, state::StateError};
    use std::time::SystemTime;

    /// Minimal stand-in exposing only the `ClientSession` fields and methods
    /// that `audit_log_context!` reads. Avoids constructing the full
    /// `Channel<Response, Request>` that `ClientSession::new` requires.
    struct TestClient {
        session_ulid: Ulid,
        id: u32,
        actor_uid: Option<u32>,
        actor_gid: Option<u32>,
        actor_pid: Option<i32>,
        actor_comm: Option<String>,
        actor_user: Option<String>,
        socket_path: std::sync::Arc<str>,
        connect_ts: SystemTime,
    }

    /// Minimal stand-in for `Server` exposing only `boot_generation`, the
    /// only field the macro reads off of `$server`. Avoids the full Server
    /// (Poll, listener, workers map, …) ceremony.
    struct TestServer {
        boot_generation: u32,
    }

    impl TestClient {
        fn actor_uid_display(&self) -> String {
            self.actor_uid
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        }
        fn actor_gid_display(&self) -> String {
            self.actor_gid
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        }
        fn actor_pid_display(&self) -> String {
            self.actor_pid
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unknown".to_owned())
        }
        fn actor_comm_display(&self) -> String {
            self.actor_comm
                .clone()
                .unwrap_or_else(|| "unknown".to_owned())
        }
        fn actor_user_display(&self) -> String {
            self.actor_user
                .clone()
                .unwrap_or_else(|| "unknown".to_owned())
        }
        fn connect_ts_display(&self) -> String {
            rfc3339_utc(self.connect_ts)
        }
    }

    fn sample_entry(cluster_id: Option<&str>) -> AuditEntry {
        AuditEntry {
            kind: Some(EventKind::ClusterAdded),
            verb: "cluster_added",
            counter: "config.cluster_added",
            cluster_id: cluster_id.map(str::to_owned),
            backend_id: None,
            address: None,
            target: "cluster:my_app".to_owned(),
            extras: AuditExtras::default(),
        }
    }

    fn sample_client(uid: Option<u32>) -> TestClient {
        TestClient {
            session_ulid: Ulid::generate(),
            id: 42,
            actor_uid: uid,
            actor_gid: uid,
            actor_pid: uid.map(|v| v as i32),
            actor_comm: uid.map(|_| "sozu".to_owned()),
            actor_user: uid.map(|_| "florentin".to_owned()),
            socket_path: std::sync::Arc::from("/run/sozu/sock"),
            connect_ts: SystemTime::now(),
        }
    }

    fn sample_server(boot_generation: u32) -> TestServer {
        TestServer { boot_generation }
    }

    fn pattern() -> Regex {
        // Anchored; covers bracket + `AUDIT\tCommand(...)` + every mandatory
        // field in order. Optional fields (error_code, reason, elapsed_ms,
        // fanout, workers, request_sha256) may appear between `result=...`
        // and `sozu_version=...`. Crockford base32 ULIDs are 26 chars
        // over [0-9A-Z]. Timestamps are RFC 3339 UTC with microsecond
        // precision; build_git_sha is 12 hex chars or `unknown`.
        Regex::new(concat!(
            r"^\[[0-9A-Z]{26} [0-9A-Z]{26} (?:[A-Za-z0-9_:.-]+|-) (?:[A-Za-z0-9_:.-]+|-)\]",
            r"\tAUDIT\tCommand\(",
            r"ts=\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{6}Z, ",
            r"verb=[a-z_]+, ",
            r"actor_uid=(?:\d+|unknown), ",
            r"actor_gid=(?:\d+|unknown), ",
            r"actor_pid=(?:\d+|unknown), ",
            r"actor_role=(?:root|system|user|unknown), ",
            r"actor_user=\S+, ",
            r"actor_comm=\S+, ",
            r"client_id=\d+, ",
            r"connect_ts=\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{6}Z, ",
            r"socket=\S+, ",
            r"target=[^,]+, ",
            r"result=(?:ok|err)",
            // Optional extras block.
            r"(?:, (?:error_code=\S+|reason=[^,)]+|elapsed_ms=\d+|fanout=\S+|workers=\d+/\d+/\d+|request_sha256=[0-9a-f]+))*",
            r", sozu_version=[^,]+",
            r", build_git_sha=\S+",
            r", boot_generation=\d+",
            r"\)$",
        ))
        .expect("audit-format regex must compile")
    }

    #[test]
    fn layout_with_cluster_id_matches() {
        let server = sample_server(0);
        let client = sample_client(Some(1000));
        let request_id = Ulid::generate();
        let entry = sample_entry(Some("my_app"));
        let rendered = audit_log_context!(server, client, &request_id, &entry, AuditResult::Ok);
        assert!(
            pattern().is_match(&rendered),
            "rendered line did not match audit-log pattern.\nrendered: {rendered:?}"
        );
    }

    #[test]
    fn layout_with_dashed_cluster_and_backend_matches() {
        let server = sample_server(3);
        let client = sample_client(None);
        let request_id = Ulid::generate();
        let entry = sample_entry(None);
        let rendered = audit_log_context!(server, client, &request_id, &entry, AuditResult::Err);
        assert!(
            pattern().is_match(&rendered),
            "rendered line did not match audit-log pattern.\nrendered: {rendered:?}"
        );
    }

    #[test]
    fn layout_with_extras_matches() {
        let server = sample_server(0);
        let client = sample_client(Some(42));
        let request_id = Ulid::generate();
        let mut entry = sample_entry(Some("my_app"));
        entry.extras.elapsed_ms = Some(17);
        entry.extras.error_code = Some(AuditErrorCode::WorkerFailure);
        entry.extras.reason = Some("worker 1: failed".to_owned());
        entry.extras.fanout = Some(FanoutSummary {
            status: FanoutStatus::Partial,
            workers_ok: 1,
            workers_err: 1,
            workers_expected: 2,
        });
        let rendered = audit_log_context!(server, client, &request_id, &entry, AuditResult::Err);
        assert!(
            pattern().is_match(&rendered),
            "rendered line with extras did not match.\nrendered: {rendered:?}"
        );
    }

    #[test]
    fn state_error_reason_is_bounded_before_entering_the_audit_envelope() {
        const ERROR_SECRET: &str = "AUDIT_STATE_ERROR_SECRET_SENTINEL";

        let server = sample_server(0);
        let client = sample_client(Some(42));
        let request_id = Ulid::generate();
        let id = format!("{ERROR_SECRET}{}", "x".repeat(4096));
        let id_len = id.len();
        let error = StateError::Exists {
            kind: ObjectKind::Cluster,
            id,
        };
        let mut entry = sample_entry(None);
        entry.extras.error_code = Some(AuditErrorCode::DispatchError);
        entry.extras.reason = Some(error.to_string());

        let rendered = audit_log_context!(server, client, &request_id, &entry, AuditResult::Err);

        assert!(
            !rendered.contains(ERROR_SECRET),
            "audit reason leaked the StateError payload: {rendered}"
        );
        assert!(
            rendered.contains(&format!("id_bytes={id_len}")),
            "audit reason omitted bounded StateError metadata: {rendered}"
        );
        assert!(
            rendered.len() <= 1024,
            "audit line is not bounded: {} bytes",
            rendered.len()
        );
    }

    #[test]
    fn sanitizer_strips_tab_and_escape_in_target() {
        let server = sample_server(0);
        let client = sample_client(Some(0));
        let request_id = Ulid::generate();
        let mut entry = sample_entry(None);
        entry.target = "cluster:\tforge\x1b[Kghost".to_owned();
        let rendered = audit_log_context!(server, client, &request_id, &entry, AuditResult::Ok);
        assert!(
            !rendered.contains('\t') || rendered.matches('\t').count() == 2,
            "target field must not introduce additional tabs (only the three structural tabs allowed): {rendered:?}"
        );
        assert!(
            !rendered.contains('\x1b'),
            "target field must not carry ANSI escape codes: {rendered:?}"
        );
    }

    #[test]
    fn actor_role_buckets() {
        assert_eq!(actor_role(None), "unknown");
        assert_eq!(actor_role(Some(0)), "root");
        assert_eq!(actor_role(Some(99)), "system");
        assert_eq!(actor_role(Some(999)), "system");
        assert_eq!(actor_role(Some(1000)), "user");
        assert_eq!(actor_role(Some(65534)), "user");
    }

    #[test]
    fn rfc3339_utc_round_numbers() {
        // Unix epoch.
        assert_eq!(
            rfc3339_utc(SystemTime::UNIX_EPOCH),
            "1970-01-01T00:00:00.000000Z"
        );
        // Y2K + 1 day, with microseconds.
        let t = SystemTime::UNIX_EPOCH + std::time::Duration::new(946_771_200, 123_456_000);
        assert_eq!(rfc3339_utc(t), "2000-01-02T00:00:00.123456Z");
    }

    #[test]
    fn build_git_sha_format() {
        // Either 12 hex chars (set by build.rs) or the literal "unknown"
        // fallback for builds outside a git tree.
        let s = SOZU_BUILD_GIT_SHA;
        assert!(
            s == "unknown" || (s.len() == 12 && s.chars().all(|c| c.is_ascii_hexdigit())),
            "unexpected SOZU_BUILD_GIT_SHA: {s:?}"
        );
    }

    #[test]
    fn worker_message_join_sanitises_smuggled_kv_pair() {
        // Both `WorkerTask::on_finish` and `SetMetricDetailTask::on_finish`
        // route each worker's `response.message` through
        // `sanitize_for_audit_kv` before joining into `extras.reason`.
        // Verify the call-site shape catches the canonical SIEM-column-
        // smuggling attempt — `,` and `=` inside the operator-influenced
        // worker payload — without relying on a full Server / Gatherer
        // ceremony to drive the on_finish path end-to-end.
        let worker_id = 7u32;
        let attacker_payload = "x,actor_user=mallory,sozu_version=hijacked";
        let formatted = format!(
            "{worker_id}: {}",
            super::sanitize_for_audit_kv(attacker_payload)
        );
        assert!(
            !formatted.contains("actor_user=mallory"),
            "sanitised worker message must not propagate `=` into the \
             reason column (column-boundary forge defence)"
        );
        assert!(
            !formatted.contains(",actor_user"),
            "sanitised worker message must not propagate `,` into the \
             reason column (column-boundary forge defence)"
        );
        // The replacement character does survive — operators still see
        // SOMETHING in the slot so the failure mode is visible.
        assert!(formatted.contains('?'));
    }
}

#[cfg(test)]
mod mutating_verb_policy_tests {
    //! Regression guard for the systemd `RELOADING=1` bracket policy:
    //! `is_mutating_verb` must NOT include `SetMetricDetail`. The TUI
    //! auto-renews its cardinality lease every `ttl/2` seconds, and a
    //! mutating-verb bracket on each renewal would flap the systemd
    //! unit state every 30 s for the whole TUI session lifetime.
    use super::is_mutating_verb;
    use sozu_command_lib::proto::command::{MetricDetail, SetMetricDetail, request::RequestType};

    #[test]
    fn set_metric_detail_is_not_mutating() {
        let req = RequestType::SetMetricDetail(SetMetricDetail {
            client_id: "top:1:abcdef01".to_owned(),
            detail: Some(MetricDetail::DetailBackend as i32),
            ttl_seconds: Some(60),
            reason: Some("operator dashboard".to_owned()),
            clear: Some(false),
            peer_pid: None,
            peer_session_ulid: None,
        });
        assert!(
            !is_mutating_verb(&req),
            "SetMetricDetail is an observability knob, not a state transition; \
             keeping it out of is_mutating_verb prevents RELOADING flap on lease renewal"
        );
    }
}

#[cfg(test)]
mod listener_validation_tests {
    //! sozu#1301: an invalid listener config must be rejected by the main
    //! process BEFORE it is committed to `ConfigState`, so it never reserves
    //! its address and blocks a corrected reload with `StateError::Exists`.
    //! These exercise the production [`validate_listener_request`] guard that
    //! all three master apply paths (`worker_request`, `load_static_config`,
    //! `load_state`) share.
    //!
    //! To SEE THESE RED (regression proof): make `validate_listener_request`
    //! return `Ok(())` unconditionally — the pre-fix behavior where the main
    //! process committed listener configs without validating them. The
    //! `is_err()` assertions below then fail.
    use super::{
        HttpAnswers, RequestOrigin, answer_pages, validate_cluster_request,
        validate_h2_knob_floors, validate_listener_request, validate_request,
    };
    use sozu_command_lib::{
        config::ListenerBuilder,
        proto::command::{
            CertificateAndKey, Cluster, CustomHttpAnswers, HttpsListenerConfig, ReplaceCertificate,
            RequestTcpFrontend, RequestUdpFrontend, SocketAddress, request::RequestType,
        },
        state::{ConfigState, StateError},
    };
    use std::collections::BTreeMap;

    /// A default HTTPS listener config for `address`. When `valid` is false, a
    /// malformed answer template is injected so the worker's construction
    /// (`HttpsListener::validate_config` → `HttpAnswers::new`) rejects it. That
    /// trigger is deterministic AND crypto-provider independent, unlike a
    /// `BuildRustls` "no usable cipher suites" message which varies across the
    /// ring / aws-lc-rs / openssl / fips CI cells.
    fn https_config(address: SocketAddress, valid: bool) -> HttpsListenerConfig {
        let mut cfg = ListenerBuilder::new_https(address)
            .to_tls(None)
            .expect("default HTTPS listener config");
        if !valid {
            cfg.answers
                .insert("404".to_owned(), "not a valid http response".to_owned());
        }
        cfg
    }

    #[test]
    fn invalid_https_listener_rejected_before_commit_unblocks_corrected_reload() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);

        // The pathology this guard defends against: `ConfigState` itself has no
        // buildability check — it records an unbuildable listener and reserves
        // its address, after which a corrected reload is refused with
        // `StateError::Exists`. Prove it at the state layer so the master-side
        // guard below is demonstrably load-bearing.
        {
            let mut state = ConfigState::new();
            let bad = RequestType::AddHttpsListener(https_config(address, false));
            state
                .dispatch(&bad.into())
                .expect("ConfigState records the bad listener — it has no buildability check");
            let good = RequestType::AddHttpsListener(https_config(address, true));
            let err = state
                .dispatch(&good.into())
                .expect_err("a reserved address blocks the corrected reload");
            assert!(
                matches!(err, StateError::Exists { .. }),
                "expected StateError::Exists, got {err:?}"
            );
        }

        // The fix: the main process validates a listener-add the way the worker
        // will build it BEFORE dispatch, so the unbuildable config is rejected
        // and never reaches `ConfigState`.
        let bad = RequestType::AddHttpsListener(https_config(address, false));
        assert!(
            validate_listener_request(&bad).is_err(),
            "an unbuildable HTTPS listener must be rejected before commit"
        );

        // With the bad listener correctly never committed, the corrected reload
        // validates and applies cleanly — no `StateError::Exists` blocker.
        let mut state = ConfigState::new();
        let good = RequestType::AddHttpsListener(https_config(address, true));
        assert!(
            validate_listener_request(&good).is_ok(),
            "a valid HTTPS listener must pass validation"
        );
        state
            .dispatch(&good.into())
            .expect("corrected reload applies when the bad listener never reserved the address");
    }

    /// sozu-proxy/sozu#1703: the main process — the pre-dispatch gate, then
    /// `ConfigState::dispatch` — refuses an `Update{Http,Https}Listener` patch
    /// exactly when a worker's `update_config` refuses it, and a refused
    /// patch leaves what `sozu listener list` reports
    /// (`ConfigState::list_listeners`) unchanged. Every patch carries fields
    /// that validate, so a partial apply shows up in the listing.
    ///
    /// To SEE THIS RED: drop the `UpdateHttpListener` / `UpdateHttpsListener`
    /// arms of `validate_listener_request` (the main process then records a
    /// patch whose template every worker refuses), or the `hsts` check of
    /// `ConfigState::update_https_listener`.
    #[test]
    fn listener_patches_are_refused_by_the_main_process_exactly_when_a_worker_refuses_them() {
        use sozu_command_lib::proto::command::{
            AlpnProtocols, HstsConfig, ProxyProtocolTrustedSources, UpdateHttpListenerConfig,
            UpdateHttpsListenerConfig,
        };
        use sozu_lib::Token;

        const BAD: &str = "not a valid http response";
        const GOOD: &str = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";

        /// Run `request` through the main process's apply path; true if refused.
        fn main_refuses(state: &mut ConfigState, request: RequestType) -> bool {
            let listed_before = state.list_listeners();
            let refused = validate_request(&request, RequestOrigin::Authored).is_err()
                || state.dispatch(&request.into()).is_err();
            if refused {
                assert_eq!(
                    state.list_listeners(),
                    listed_before,
                    "a refused patch must leave the listed listeners unchanged"
                );
            }
            refused
        }

        let http_address = SocketAddress::new_v4(127, 0, 0, 1, 8090);
        let http_config = ListenerBuilder::new_http(http_address)
            .to_http(None)
            .expect("default HTTP listener config");
        let http_prefix = UpdateHttpListenerConfig {
            address: http_address,
            front_timeout: Some(99),
            sticky_name: Some("PATCHED".to_owned()),
            ..Default::default()
        };
        let legacy_404 = |body: &str| {
            Some(CustomHttpAnswers {
                answer_404: Some(body.to_owned()),
                ..Default::default()
            })
        };
        let trusted_sources = |sources: &[&str]| {
            Some(ProxyProtocolTrustedSources {
                sources: sources.iter().map(|&source| source.to_owned()).collect(),
            })
        };
        let http_cases = [
            ("valid", false, http_prefix.clone()),
            (
                "sozu_id_header",
                true,
                UpdateHttpListenerConfig {
                    sozu_id_header: Some("bad: name".to_owned()),
                    ..http_prefix.clone()
                },
            ),
            (
                "forwarded_headers",
                true,
                UpdateHttpListenerConfig {
                    forwarded_headers: Some(42),
                    ..http_prefix.clone()
                },
            ),
            (
                "flood knob",
                true,
                UpdateHttpListenerConfig {
                    h2_max_ping_per_window: Some(0),
                    ..http_prefix.clone()
                },
            ),
            (
                "answers template",
                true,
                UpdateHttpListenerConfig {
                    answers: BTreeMap::from([("503".to_owned(), BAD.to_owned())]),
                    ..http_prefix.clone()
                },
            ),
            (
                "legacy template",
                true,
                UpdateHttpListenerConfig {
                    http_answers: legacy_404(BAD),
                    ..http_prefix.clone()
                },
            ),
            (
                "empty answers body (ignored)",
                false,
                UpdateHttpListenerConfig {
                    answers: BTreeMap::from([("503".to_owned(), String::new())]),
                    ..http_prefix.clone()
                },
            ),
            (
                "legacy template shadowed by the same patch's map",
                false,
                UpdateHttpListenerConfig {
                    answers: BTreeMap::from([("404".to_owned(), GOOD.to_owned())]),
                    http_answers: legacy_404(BAD),
                    ..http_prefix.clone()
                },
            ),
            (
                "trusted sources with expect_proxy",
                false,
                UpdateHttpListenerConfig {
                    expect_proxy: Some(true),
                    proxy_protocol_trusted_sources: trusted_sources(&["192.0.2.7", "fd00::/8"]),
                    ..http_prefix.clone()
                },
            ),
            (
                "trusted sources on a listener without expect_proxy",
                true,
                UpdateHttpListenerConfig {
                    proxy_protocol_trusted_sources: trusted_sources(&["192.0.2.7"]),
                    ..http_prefix.clone()
                },
            ),
            (
                "trusted sources entry with host bits",
                true,
                UpdateHttpListenerConfig {
                    expect_proxy: Some(true),
                    proxy_protocol_trusted_sources: trusted_sources(&["10.1.2.3/8"]),
                    ..http_prefix.clone()
                },
            ),
        ];
        for (label, expected, patch) in http_cases {
            let mut state = ConfigState::new();
            state
                .dispatch(&RequestType::AddHttpListener(http_config.clone()).into())
                .expect("add the HTTP listener");
            let mut worker = sozu_lib::http::HttpListener::new(http_config.clone(), Token(0))
                .expect("build the HTTP listener");
            let worker_refused = worker.update_config(&patch).is_err();
            let main_refused = main_refuses(&mut state, RequestType::UpdateHttpListener(patch));
            assert_eq!(worker_refused, expected, "HTTP {label}: worker verdict");
            assert_eq!(main_refused, expected, "HTTP {label}: main-process verdict");
        }

        let https_address = SocketAddress::new_v4(127, 0, 0, 1, 8091);
        let https_config = https_config(https_address, true);
        let https_prefix = UpdateHttpsListenerConfig {
            address: https_address,
            front_timeout: Some(99),
            alpn_protocols: Some(AlpnProtocols {
                values: vec!["http/1.1".to_owned()],
            }),
            ..Default::default()
        };
        let https_cases = [
            ("valid", false, https_prefix.clone()),
            (
                "alpn_protocols",
                true,
                UpdateHttpsListenerConfig {
                    alpn_protocols: Some(AlpnProtocols {
                        values: vec!["h3".to_owned()],
                    }),
                    ..https_prefix.clone()
                },
            ),
            (
                "hsts without enabled",
                true,
                UpdateHttpsListenerConfig {
                    hsts: Some(HstsConfig {
                        max_age: Some(60),
                        ..Default::default()
                    }),
                    ..https_prefix.clone()
                },
            ),
            (
                "hsts disabled",
                false,
                UpdateHttpsListenerConfig {
                    hsts: Some(HstsConfig {
                        enabled: Some(false),
                        ..Default::default()
                    }),
                    ..https_prefix.clone()
                },
            ),
            (
                "answers template",
                true,
                UpdateHttpsListenerConfig {
                    answers: BTreeMap::from([("404".to_owned(), BAD.to_owned())]),
                    ..https_prefix.clone()
                },
            ),
            (
                "trusted sources with expect_proxy",
                false,
                UpdateHttpsListenerConfig {
                    expect_proxy: Some(true),
                    proxy_protocol_trusted_sources: trusted_sources(&["192.0.2.7", "fd00::/8"]),
                    ..https_prefix.clone()
                },
            ),
            (
                "trusted sources on a listener without expect_proxy",
                true,
                UpdateHttpsListenerConfig {
                    proxy_protocol_trusted_sources: trusted_sources(&["192.0.2.7"]),
                    ..https_prefix.clone()
                },
            ),
            (
                "trusted sources entry with host bits",
                true,
                UpdateHttpsListenerConfig {
                    expect_proxy: Some(true),
                    proxy_protocol_trusted_sources: trusted_sources(&["10.1.2.3/8"]),
                    ..https_prefix.clone()
                },
            ),
        ];
        for (label, expected, patch) in https_cases {
            let mut state = ConfigState::new();
            state
                .dispatch(&RequestType::AddHttpsListener(https_config.clone()).into())
                .expect("add the HTTPS listener");
            let mut worker =
                sozu_lib::https::HttpsListener::try_new(https_config.clone(), Token(0))
                    .expect("build the HTTPS listener");
            let worker_refused = worker.update_config(&patch).is_err();
            let main_refused = main_refuses(&mut state, RequestType::UpdateHttpsListener(patch));
            assert_eq!(worker_refused, expected, "HTTPS {label}: worker verdict");
            assert_eq!(
                main_refused, expected,
                "HTTPS {label}: main-process verdict"
            );
        }
    }

    /// The audit line of a listener update gives the old values of the listener that the
    /// update changes: the only one of its protocol at its address. When several share this
    /// address, each on its own interface, the state refuses the update, and the line gives
    /// the values of none of them.
    ///
    /// To SEE THIS RED, have `sole_listener_at` take the first listener at the address.
    #[test]
    fn the_audit_line_of_a_listener_update_gives_the_values_that_it_replaces() {
        use sozu_command_lib::proto::command::{
            UpdateHttpListenerConfig, UpdateHttpsListenerConfig, UpdateTcpListenerConfig,
            UpdateUdpListenerConfig,
        };

        use super::audit_entry_for;

        let address = SocketAddress::new_v4(127, 0, 0, 1, 8094);
        let front_timeout = Some(30);
        let updates = [
            RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                address,
                front_timeout,
                ..Default::default()
            }),
            RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                address,
                front_timeout,
                ..Default::default()
            }),
            RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
                address,
                front_timeout,
                ..Default::default()
            }),
            RequestType::UpdateUdpListener(UpdateUdpListenerConfig {
                address,
                front_timeout,
                ..Default::default()
            }),
        ];
        let mut state = ConfigState::new();
        for (interface, old) in [(None, ["61", "62", "63", "64"]), (Some("eth0"), ["?"; 4])] {
            let with = |mut listener: ListenerBuilder, timeout: u32| {
                listener
                    .with_interface(interface)
                    .with_front_timeout(Some(timeout));
                listener
            };
            let http = with(ListenerBuilder::new_http(address), 61).to_http(None);
            let https = with(ListenerBuilder::new_https(address), 62).to_tls(None);
            let tcp = with(ListenerBuilder::new_tcp(address), 63).to_tcp(None);
            let udp = with(ListenerBuilder::new_udp(address), 64).to_udp(None);
            for listener in [
                RequestType::AddHttpListener(http.expect("an HTTP listener")),
                RequestType::AddHttpsListener(https.expect("an HTTPS listener")),
                RequestType::AddTcpListener(tcp.expect("a TCP listener")),
                RequestType::AddUdpListener(udp.expect("a UDP listener")),
            ] {
                state.dispatch(&listener.into()).expect("a new listener");
            }

            let protocols = ["http", "https", "tcp", "udp"];
            for ((update, protocol), old) in updates.iter().zip(protocols).zip(old) {
                let audit = audit_entry_for(update, &state).expect("an audit line");
                assert_eq!(
                    audit.target,
                    format!("listener:{protocol}:{address}:front_timeout={old}→30")
                );
            }
        }
    }

    /// The audit trail of an HTTP or HTTPS listener patch records a change of
    /// `elide_client_forwarding_headers` with the value it replaces, an
    /// absent key reading as its default `false`, and `?` only when the
    /// main process does not know the listener.
    ///
    /// To SEE THIS RED: drop the `elide_client_forwarding_headers` block of
    /// `format_patch_diff_https`. The HTTPS diff then reads `(no-op)`.
    #[test]
    fn an_elide_client_forwarding_headers_patch_is_recorded_in_the_audit_diff() {
        use sozu_command_lib::proto::command::{
            UpdateHttpListenerConfig, UpdateHttpsListenerConfig,
        };

        use super::{format_patch_diff_http, format_patch_diff_https};

        let address = SocketAddress::new_v4(127, 0, 0, 1, 8093);
        let http = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("default HTTP listener config");
        let http_on = sozu_command_lib::proto::command::HttpListenerConfig {
            elide_client_forwarding_headers: Some(true),
            ..http.clone()
        };
        let http_patch = |v: bool| UpdateHttpListenerConfig {
            address,
            elide_client_forwarding_headers: Some(v),
            ..Default::default()
        };
        assert_eq!(
            format_patch_diff_http(&http_patch(true), Some(&http)),
            "elide_client_forwarding_headers=false→true"
        );
        assert_eq!(
            format_patch_diff_http(&http_patch(false), Some(&http_on)),
            "elide_client_forwarding_headers=true→false"
        );
        assert_eq!(
            format_patch_diff_http(&http_patch(true), None),
            "elide_client_forwarding_headers=?→true"
        );

        let https = https_config(address, true);
        let https_patch = |v: bool| UpdateHttpsListenerConfig {
            address,
            elide_client_forwarding_headers: Some(v),
            ..Default::default()
        };
        assert_eq!(
            format_patch_diff_https(&https_patch(true), Some(&https)),
            "elide_client_forwarding_headers=false→true"
        );
    }

    /// The audit trail of an HTTP or HTTPS listener patch names the flags of the
    /// `X-Real-IP` header, the statuses whose answer it changes, and the HSTS
    /// policy. A patch of these fields alone read `(no-op)`, though the workers
    /// apply it.
    ///
    /// TO SEE THIS RED: drop the `hsts` block of `format_patch_diff_https`.
    #[test]
    fn the_audit_diff_names_the_answers_the_real_ip_flags_and_hsts() {
        use sozu_command_lib::proto::command::{
            HstsConfig, HttpListenerConfig, HttpsListenerConfig, UpdateHttpListenerConfig,
            UpdateHttpsListenerConfig,
        };

        use super::{format_patch_diff_http, format_patch_diff_https};

        let address = SocketAddress::new_v4(127, 0, 0, 1, 8094);
        let answers: BTreeMap<String, String> = [("404", "a page"), ("429", ""), ("503", "b")]
            .map(|(status, page)| (status.to_owned(), page.to_owned()))
            .into();
        let http = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("default HTTP listener config");
        let http_on = HttpListenerConfig {
            elide_x_real_ip: Some(true),
            send_x_real_ip: Some(true),
            ..http.clone()
        };
        let patch = UpdateHttpListenerConfig {
            address,
            elide_x_real_ip: Some(true),
            send_x_real_ip: Some(false),
            answers: answers.clone(),
            ..Default::default()
        };
        for (current, expected) in [
            (
                Some(&http),
                "answers=<patched:404,503> elide_x_real_ip=false→true send_x_real_ip=false→false",
            ),
            (
                Some(&http_on),
                "answers=<patched:404,503> elide_x_real_ip=true→true send_x_real_ip=true→false",
            ),
            (
                None,
                "answers=<patched:404,503> elide_x_real_ip=?→true send_x_real_ip=?→false",
            ),
        ] {
            assert_eq!(format_patch_diff_http(&patch, current), expected);
        }
        // An empty template keeps the one of the listener.
        let kept = UpdateHttpListenerConfig {
            address,
            answers: [("404".to_owned(), String::new())].into(),
            ..Default::default()
        };
        assert_eq!(format_patch_diff_http(&kept, Some(&http)), "(no-op)");

        let https = https_config(address, true);
        let policy = |enabled, max_age, more| HstsConfig {
            enabled: Some(enabled),
            max_age,
            include_subdomains: more,
            preload: more,
            force_replace_backend: more,
        };
        let on = policy(true, Some(300), None);
        let all = policy(true, Some(31_536_000), Some(true));
        let with = |hsts| HttpsListenerConfig {
            hsts,
            ..https.clone()
        };
        const ALL: &str = "max-age=31536000;includeSubDomains;preload;force_replace_backend";
        for (current, new, expected) in [
            (Some(with(None)), on, "hsts=<none>→max-age=300".to_owned()),
            (Some(with(Some(on))), all, format!("hsts=max-age=300→{ALL}")),
            (
                Some(with(Some(all))),
                policy(false, None, None),
                format!("hsts={ALL}→<disabled>"),
            ),
            (None, on, "hsts=?→max-age=300".to_owned()),
            (
                None,
                policy(true, None, None),
                "hsts=?→<no max-age>".to_owned(),
            ),
        ] {
            let patch = UpdateHttpsListenerConfig {
                address,
                hsts: Some(new),
                ..Default::default()
            };
            assert_eq!(format_patch_diff_https(&patch, current.as_ref()), expected);
        }
        let patch = UpdateHttpsListenerConfig {
            address,
            elide_x_real_ip: Some(true),
            send_x_real_ip: Some(true),
            answers,
            ..Default::default()
        };
        assert_eq!(
            format_patch_diff_https(&patch, Some(&https)),
            "answers=<patched:404,503> elide_x_real_ip=false→true send_x_real_ip=false→true"
        );
    }

    /// The audit trail of a listener patch records a change of
    /// `proxy_protocol_trusted_sources` with the list it replaces: who may
    /// claim a client address is exactly what an audit is read for. An
    /// empty list reads `<any>` on either side, never as a blank.
    ///
    /// To SEE THIS RED: drop the `proxy_protocol_trusted_sources` block of
    /// `format_patch_diff_tcp`. The TCP diff then reads `(no-op)`.
    #[test]
    fn a_trusted_sources_patch_is_recorded_in_the_audit_diff() {
        use sozu_command_lib::proto::command::{
            ProxyProtocolTrustedSources, UpdateHttpListenerConfig, UpdateHttpsListenerConfig,
            UpdateTcpListenerConfig,
        };

        use super::{format_patch_diff_http, format_patch_diff_https, format_patch_diff_tcp};

        let address = SocketAddress::new_v4(127, 0, 0, 1, 8092);
        let sources = |sources: &[&str]| -> Vec<String> {
            sources.iter().map(|&source| source.to_owned()).collect()
        };
        let patch = |list: &[&str]| {
            Some(ProxyProtocolTrustedSources {
                sources: sources(list),
            })
        };
        let listed = sources(&["192.0.2.7", "10.0.0.0/8"]);
        const SET: &str = "proxy_protocol_trusted_sources=<any>→192.0.2.7,10.0.0.0/8";
        const CLEARED: &str = "proxy_protocol_trusted_sources=192.0.2.7,10.0.0.0/8→<any>";
        const UNKNOWN: &str = "proxy_protocol_trusted_sources=?→192.0.2.7,10.0.0.0/8";

        let http = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("default HTTP listener config");
        let http_listed = sozu_command_lib::proto::command::HttpListenerConfig {
            expect_proxy: true,
            proxy_protocol_trusted_sources: listed.to_owned(),
            ..http.clone()
        };
        let http_patch = |list: &[&str]| UpdateHttpListenerConfig {
            address,
            proxy_protocol_trusted_sources: patch(list),
            ..Default::default()
        };
        assert_eq!(
            format_patch_diff_http(&http_patch(&["192.0.2.7", "10.0.0.0/8"]), Some(&http)),
            SET
        );
        assert_eq!(
            format_patch_diff_http(&http_patch(&[]), Some(&http_listed)),
            CLEARED
        );
        assert_eq!(
            format_patch_diff_http(&http_patch(&["192.0.2.7", "10.0.0.0/8"]), None),
            UNKNOWN
        );

        let https = https_config(address, true);
        let https_listed = sozu_command_lib::proto::command::HttpsListenerConfig {
            expect_proxy: true,
            proxy_protocol_trusted_sources: listed.to_owned(),
            ..https.clone()
        };
        let https_patch = |list: &[&str]| UpdateHttpsListenerConfig {
            address,
            proxy_protocol_trusted_sources: patch(list),
            ..Default::default()
        };
        assert_eq!(
            format_patch_diff_https(&https_patch(&["192.0.2.7", "10.0.0.0/8"]), Some(&https)),
            SET
        );
        assert_eq!(
            format_patch_diff_https(&https_patch(&[]), Some(&https_listed)),
            CLEARED
        );

        let tcp = ListenerBuilder::new_tcp(address)
            .to_tcp(None)
            .expect("default TCP listener config");
        let tcp_listed = sozu_command_lib::proto::command::TcpListenerConfig {
            expect_proxy: true,
            proxy_protocol_trusted_sources: listed,
            ..tcp.clone()
        };
        let tcp_patch = |list: &[&str]| UpdateTcpListenerConfig {
            address,
            proxy_protocol_trusted_sources: patch(list),
            ..Default::default()
        };
        assert_eq!(
            format_patch_diff_tcp(&tcp_patch(&["192.0.2.7", "10.0.0.0/8"]), Some(&tcp)),
            SET
        );
        assert_eq!(
            format_patch_diff_tcp(&tcp_patch(&[]), Some(&tcp_listed)),
            CLEARED
        );
        // A patch that does not carry the field says nothing about it.
        assert_eq!(
            format_patch_diff_tcp(
                &UpdateTcpListenerConfig {
                    address,
                    ..Default::default()
                },
                Some(&tcp_listed)
            ),
            "(no-op)"
        );
    }

    #[test]
    fn valid_listener_adds_of_every_type_pass_validation() {
        let http = RequestType::AddHttpListener(
            ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, 8080))
                .to_http(None)
                .expect("default HTTP listener config"),
        );
        let https = RequestType::AddHttpsListener(https_config(
            SocketAddress::new_v4(127, 0, 0, 1, 8081),
            true,
        ));
        let tcp = RequestType::AddTcpListener(
            ListenerBuilder::new_tcp(SocketAddress::new_v4(127, 0, 0, 1, 8082))
                .to_tcp(None)
                .expect("default TCP listener config"),
        );
        let udp = RequestType::AddUdpListener(
            ListenerBuilder::new_udp(SocketAddress::new_v4(127, 0, 0, 1, 8083))
                .to_udp(None)
                .expect("default UDP listener config"),
        );
        for request in [http, https, tcp, udp] {
            assert!(
                validate_listener_request(&request).is_ok(),
                "a valid listener add must pass validation: {request:?}"
            );
        }
    }

    #[test]
    fn invalid_http_listener_is_rejected_before_commit() {
        // The HTTP path is fallible through answer-template parsing too.
        let mut cfg = ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, 8084))
            .to_http(None)
            .expect("default HTTP listener config");
        cfg.answers
            .insert("404".to_owned(), "not a valid http response".to_owned());
        let request = RequestType::AddHttpListener(cfg);
        assert!(
            validate_listener_request(&request).is_err(),
            "an unbuildable HTTP listener must be rejected before commit"
        );
    }

    /// `sozu config check` compiles the pages [`answer_pages`] gives it, and
    /// the main process those its own gate reads: they are the same, whatever
    /// the order that carries a page, the key it is written under, and which
    /// of the two pages of one status does not compile.
    ///
    /// TO SEE THIS RED: in `answer_pages`, leave the legacy fields of a
    /// listener out. Measured: `HTTP listener, answers: None, legacy:
    /// Some(false)`, accepted by the check and refused by the start.
    #[test]
    fn config_check_compiles_the_pages_the_start_compiles() {
        let page = |compiles: bool| {
            match compiles {
                true => "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                false => "not a valid HTTP response template",
            }
            .to_owned()
        };
        let written = [None, Some(true), Some(false)];
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);

        for map in written {
            for legacy in written {
                let answers: BTreeMap<String, String> = map
                    .map(|compiles| ("503".to_owned(), page(compiles)))
                    .into_iter()
                    .collect();
                let answer_503 = legacy.map(page);
                let http_answers = Some(CustomHttpAnswers {
                    answer_503: answer_503.to_owned(),
                    ..Default::default()
                });

                let mut http = ListenerBuilder::new_http(address)
                    .to_http(None)
                    .expect("HTTP listener config");
                http.answers = answers.to_owned();
                http.http_answers = http_answers.to_owned();
                let mut https = https_config(address, true);
                https.answers = answers.to_owned();
                https.http_answers = http_answers;
                let cluster = Cluster {
                    cluster_id: "pages".to_owned(),
                    answers,
                    answer_503,
                    ..Default::default()
                };

                for (carrier, order) in [
                    ("HTTP listener", RequestType::AddHttpListener(http)),
                    (
                        "HTTPS listener",
                        RequestType::AddHttpsListener(https.to_owned()),
                    ),
                    (
                        "HTTPS listener with client authentication",
                        RequestType::AddHttpsListenerWithClientAuth(https),
                    ),
                    ("cluster", RequestType::AddCluster(cluster)),
                ] {
                    let case = format!("{carrier}, answers: {map:?}, legacy: {legacy:?}");
                    let checked = HttpAnswers::templates(&answer_pages(&order)).is_ok();
                    let started = validate_request(&order, RequestOrigin::Authored).is_ok();
                    assert_eq!(checked, started, "{case}: the check and the start differ");
                    assert_eq!(
                        started,
                        map.or(legacy).unwrap_or(true),
                        "{case}: the page of the map wins"
                    );
                }
            }
        }
    }

    #[test]
    fn cluster_answers_use_worker_precedence_and_are_rejected_before_commit() {
        let invalid = "not a valid HTTP response template";
        let valid = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";

        let map_wins = RequestType::AddCluster(Cluster {
            cluster_id: "map-wins".to_owned(),
            answer_503: Some(invalid.to_owned()),
            answers: BTreeMap::from([("503".to_owned(), valid.to_owned())]),
            ..Default::default()
        });
        assert!(
            validate_cluster_request(&map_wins).is_ok(),
            "the answers map must shadow the legacy answer_503 like worker runtime does"
        );

        let invalid_legacy = RequestType::AddCluster(Cluster {
            cluster_id: "invalid-legacy".to_owned(),
            answer_503: Some(invalid.to_owned()),
            ..Default::default()
        });
        let invalid_map = RequestType::AddCluster(Cluster {
            cluster_id: "invalid-map".to_owned(),
            answer_503: Some(valid.to_owned()),
            answers: BTreeMap::from([("503".to_owned(), invalid.to_owned())]),
            ..Default::default()
        });
        for request in [&invalid_legacy, &invalid_map] {
            assert!(validate_cluster_request(request).is_err());
            assert!(validate_request(request, RequestOrigin::Authored).is_err());
            assert!(validate_request(request, RequestOrigin::Replayed).is_err());
        }

        let mut state = ConfigState::new();
        state
            .dispatch(&invalid_map.to_owned().into())
            .expect("ConfigState alone accepts an unbuildable cluster answer");
        assert!(
            validate_request(&invalid_map, RequestOrigin::Authored).is_err(),
            "the pre-dispatch gate must stop both initial adds and upserts before state mutation"
        );
    }

    /// Regression for sozu-proxy/sozu#1418: the H2 knob floors were enforced
    /// on `UpdateHttp(s)Listener` (`validate_h2_flood_knobs_http`/`_https`)
    /// and, since that issue, at config load (`ListenerBuilder::to_http`/
    /// `to_tls`) — but a raw protobuf `Add{Http,Https}Listener` straight to
    /// the command socket reached neither. `ConfigState::add_http_listener`
    /// clones the config in with no validation, so the value became
    /// authoritative, `SaveState` re-serialised it, every replay re-injected
    /// it, and each worker then rewrote the operator's `0` to `1` with
    /// `H2FloodConfig::from_optional`'s clamp — the silent rewrite the whole
    /// fix exists to avoid, surviving on the one path nothing gated.
    ///
    /// To SEE THIS RED: drop the `validate_h2_knob_floors(request)?` call from
    /// `validate_request`. Both `is_err()` assertions then fail.
    #[test]
    fn raw_protobuf_listener_add_with_an_out_of_range_h2_knob_is_rejected_before_commit() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8085);
        let mut http = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("default HTTP listener config");
        // `ListenerBuilder::to_http` refuses this value; a raw protobuf
        // request never went through it.
        http.h2_max_rst_stream_per_window = Some(0);

        // The pathology: `ConfigState` has no knob validation of its own — it
        // records the zero and makes it authoritative. Prove it at the state
        // layer so the master-side guard below is demonstrably load-bearing.
        {
            let mut state = ConfigState::new();
            state
                .dispatch(&RequestType::AddHttpListener(http.clone()).into())
                .expect("ConfigState records the zero — add_http_listener does not validate");
        }

        assert!(
            validate_request(&RequestType::AddHttpListener(http), RequestOrigin::Authored).is_err(),
            "a raw protobuf AddHttpListener carrying h2_max_rst_stream_per_window = 0 must be \
             rejected before commit instead of being clamped by every worker"
        );

        // The HTTPS twin, on the one knob whose floor is 2 rather than 1.
        let mut https = https_config(SocketAddress::new_v4(127, 0, 0, 1, 8086), true);
        https.h2_stream_shrink_ratio = Some(1);
        assert!(
            validate_request(
                &RequestType::AddHttpsListener(https),
                RequestOrigin::Authored
            )
            .is_err(),
            "a raw protobuf AddHttpsListener carrying h2_stream_shrink_ratio = 1 must be \
             rejected before commit"
        );
    }

    /// sozu#1418: the knob floors must NOT drop a replayed listener.
    ///
    /// `load_state` shares `validate_request` with the authoring paths, and an
    /// entry it rejects is skipped — the listener never enters `ConfigState`,
    /// never binds, and every frontend behind it is offline. For an entry that
    /// cannot function (sozu#1301's unparseable answer template, sozu#1313's
    /// unroutable hostname) that is the right trade. For an H2 threshold of
    /// `0` it is not: the listener builds, the workers clamp the threshold to
    /// the floor, and it serves. The clamp LOOSENS that knob by exactly one
    /// event — `count > threshold` trips on the first counted event at `0` and
    /// on the second at `1` — on a `0` nobody chose as a protection level.
    /// Dropping the listener would instead convert degraded-but-serving into a
    /// full outage for its frontends, at upgrade time, and an HTTPS listener
    /// takes its whole TLS surface with it.
    ///
    /// To SEE THIS RED: make `validate_request` run `validate_h2_knob_floors`
    /// unconditionally (drop the `origin == RequestOrigin::Authored` guard).
    /// The `Replayed` assertion then fails — which is exactly the state file
    /// being dropped.
    #[test]
    fn a_replayed_listener_with_an_out_of_range_h2_knob_is_kept_not_dropped() {
        let mut http = ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, 8088))
            .to_http(None)
            .expect("default HTTP listener config");
        http.h2_max_rst_stream_per_window = Some(0);
        let request = RequestType::AddHttpListener(http);

        assert!(
            validate_request(&request, RequestOrigin::Authored).is_err(),
            "the authoring door must still refuse an out-of-range knob"
        );
        assert!(
            validate_request(&request, RequestOrigin::Replayed).is_ok(),
            "a replayed listener whose only fault is an out-of-range H2 knob must be kept — \
             the workers clamp it; dropping it unbinds the listener and takes its frontends down"
        );
        assert!(
            validate_h2_knob_floors(&request).is_err(),
            "the replay path must still be able to see the fault, to warn with the key to fix"
        );

        // A replayed entry that genuinely cannot function is still dropped:
        // the asymmetry is about buildable-but-degraded, not about replay.
        let mut unbuildable = https_config(SocketAddress::new_v4(127, 0, 0, 1, 8089), false);
        unbuildable.h2_max_rst_stream_per_window = Some(0);
        assert!(
            validate_request(
                &RequestType::AddHttpsListener(unbuildable),
                RequestOrigin::Replayed
            )
            .is_err(),
            "an unbuildable replayed listener must still be skipped (sozu#1301)"
        );
    }

    /// The floors must not reject a listener that merely leaves the knobs
    /// unset or sets them at their minimum — `valid_listener_adds_of_every_type_pass_validation`
    /// covers the unset case; this covers the boundary.
    #[test]
    fn listener_add_with_h2_knobs_at_their_minimum_passes_validation() {
        let mut http = ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, 8087))
            .to_http(None)
            .expect("default HTTP listener config");
        http.h2_max_rst_stream_per_window = Some(1);
        http.h2_max_rst_stream_abusive_lifetime = Some(1);
        http.h2_max_header_fields = Some(1);
        http.h2_stream_shrink_ratio = Some(2);
        assert!(
            validate_request(&RequestType::AddHttpListener(http), RequestOrigin::Authored).is_ok(),
            "H2 knobs at their documented minimum must be accepted"
        );
    }

    /// A listener that is added with a longer read of its late streams than their deadline is
    /// refused, and one of a saved state is kept: the workers lower that time.
    ///
    /// To SEE THIS RED: drop `validate_h2_stream_read_grace` from
    /// `validate_h2_flood_knobs_http_listener` or `validate_h2_flood_knobs_https_listener`
    /// (`crates/command/src/state.rs`).
    #[test]
    fn a_listener_whose_h2_stream_read_grace_is_too_long_is_refused_unless_it_is_replayed() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8087);
        let http = ListenerBuilder::new_http(address).to_http(None);
        let https = ListenerBuilder::new_https(address).to_tls(None);
        let (mut http, mut https) = (http.expect("a listener"), https.expect("a listener"));
        http.h2_stream_read_grace_seconds = Some(31);
        https.h2_stream_read_grace_seconds = Some(31);
        for add in [
            RequestType::AddHttpListener(http),
            RequestType::AddHttpsListener(https),
        ] {
            assert!(validate_request(&add, RequestOrigin::Authored).is_err());
            assert!(validate_request(&add, RequestOrigin::Replayed).is_ok());
        }
    }

    /// The rollback of a listener add removes that very listener: with an
    /// `interface`, the inverse names it too, or it would remove the listener
    /// on the same address without an interface instead (sozu-proxy/sozu#719).
    #[test]
    fn rollback_inverse_of_a_listener_add_carries_its_interface() {
        use sozu_command_lib::proto::command::{
            HttpListenerConfig, TcpListenerConfig, UdpListenerConfig,
        };

        let address = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let interface = Some("wg0".to_owned());
        let adds = [
            RequestType::AddHttpListener(HttpListenerConfig {
                address,
                interface: interface.clone(),
                ..Default::default()
            }),
            RequestType::AddHttpsListener(HttpsListenerConfig {
                address,
                interface: interface.clone(),
                ..Default::default()
            }),
            RequestType::AddTcpListener(TcpListenerConfig {
                address,
                interface: interface.clone(),
                ..Default::default()
            }),
            RequestType::AddUdpListener(UdpListenerConfig {
                address,
                interface: interface.clone(),
                ..Default::default()
            }),
        ];
        for add in adds {
            match super::compute_rollback(&add).map(|inverse| inverse.request_type) {
                Some(Some(RequestType::RemoveListener(remove))) => {
                    assert_eq!(remove.address, address);
                    assert_eq!(remove.interface, interface, "inverse of {add:?}");
                }
                other => panic!("expected a RemoveListener inverse, got {other:?}"),
            }
        }
    }

    #[test]
    fn rollback_inverse_targets_the_same_listener_and_skips_uncovered_verbs() {
        use sozu_command_lib::proto::command::ListenerType;

        // sozu#1301 rollback safety-net: a listener add inverts to a
        // RemoveListener for the SAME address and proxy type, so a unanimous
        // worker rejection can revert the main-process commit.
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let add = RequestType::AddHttpsListener(https_config(address, true));
        let inverse = super::compute_rollback(&add).expect("a listener add must have an inverse");
        match inverse.request_type {
            Some(RequestType::RemoveListener(remove)) => {
                assert_eq!(
                    remove.proxy,
                    ListenerType::Https as i32,
                    "inverse must target the HTTPS listener type"
                );
                assert_eq!(
                    remove.address, address,
                    "inverse must target the same address"
                );
            }
            other => panic!("expected a RemoveListener inverse, got {other:?}"),
        }

        // sozu#1313: the TCP frontend verbs invert the same way the HTTP ones
        // do — `remove_tcp_frontend` matches on the very (address, sni, alpn)
        // key `add_tcp_frontend` admitted, so the inverse evicts exactly the
        // frontend the add inserted and nothing else.
        let tcp_front = RequestTcpFrontend {
            cluster_id: "cluster".to_owned(),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8090),
            tags: BTreeMap::new(),
            sni: None,
            alpn: Vec::new(),
        };
        match super::compute_rollback(&RequestType::AddTcpFrontend(tcp_front.clone()))
            .expect("a TCP frontend add must have an inverse")
            .request_type
        {
            Some(RequestType::RemoveTcpFrontend(remove)) => assert_eq!(
                remove, tcp_front,
                "the TCP inverse must target the very frontend that was added"
            ),
            other => panic!("expected a RemoveTcpFrontend inverse, got {other:?}"),
        }

        // Upsert Add verbs (AddCluster/AddBackend) and non-add verbs have no
        // simple prior-value-free inverse and are deliberately uncovered — they
        // keep today's best-effort behavior rather than risk a wrong revert.
        assert!(
            super::compute_rollback(&RequestType::Logging("info".to_owned())).is_none(),
            "a non-add verb must have no rollback inverse"
        );

        // sozu-proxy/sozu#1404: `ReplaceCertificate` is deliberately uncovered
        // too, and for the same content-recovery reason as `AddCertificate` /
        // `RemoveCertificate` — its only identity for the certificate it
        // displaces is `old_fingerprint`, a one-way hash, never the displaced
        // certificate's PEM/key bytes, so no `Request` can express "put the
        // old certificate back" from the request's own fields alone. Now that
        // `ConfigState::replace_certificate` is fixed to add-before-remove, a
        // rejected dispatch is a true no-op (see `state.rs`'s regression
        // tests); this pins that the still-open "zero worker acknowledged"
        // divergence intentionally has no compensating request.
        let replace = RequestType::ReplaceCertificate(ReplaceCertificate {
            address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
            new_certificate: CertificateAndKey {
                certificate: include_str!("../../../command/assets/certificate.pem").to_owned(),
                key: include_str!("../../../command/assets/key.pem").to_owned(),
                certificate_chain: Vec::new(),
                versions: Vec::new(),
                names: Vec::new(),
            },
            old_fingerprint: "aa".repeat(32),
            new_expired_at: None,
        });
        assert!(
            super::compute_rollback(&replace).is_none(),
            "ReplaceCertificate must have no rollback inverse: the request never carries the \
             displaced certificate's content, only its fingerprint hash"
        );
    }

    /// `AddUdpFrontend` inverts to the `RemoveUdpFrontend` carrying the very
    /// request the add carried, exactly as the HTTP, HTTPS and TCP adds do.
    ///
    /// `add_udp_frontend` (`crates/command/src/state.rs`) stores a full
    /// `UdpFrontend { cluster_id, address, tags }` and admits one frontend per
    /// address across every cluster. `remove_udp_frontend` retains on that SAME
    /// (cluster, address, tags) identity — the bucket scopes `cluster_id`, and
    /// its own `INV:` comment plus its "drops exactly one entry" assertion pin
    /// the mirror, just like `remove_tcp_frontend`'s (address, sni, alpn) key.
    /// The inverse therefore evicts exactly the frontend the add inserted and
    /// leaves every other acknowledged frontend in place, which is what kept
    /// this verb out of `compute_rollback` while the removal key was coarser.
    /// Leaving it out now would keep sozu#1313's poisoned-state loop open for
    /// every UDP frontend.
    ///
    /// To SEE THIS RED: remove the
    /// `RequestType::AddUdpFrontend(front) => RequestType::RemoveUdpFrontend(front.clone())`
    /// arm from [`super::compute_rollback`]. That the inverse is collateral-free
    /// is pinned separately by
    /// `remove_udp_frontend_drops_exactly_the_frontend_its_tags_name` in
    /// `crates/command/src/state.rs`.
    #[test]
    fn a_udp_frontend_add_inverts_to_its_exact_removal() {
        let udp_front = RequestUdpFrontend {
            cluster_id: "cluster".to_owned(),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8091),
            tags: BTreeMap::from([("owner".to_owned(), "team-a".to_owned())]),
        };
        match super::compute_rollback(&RequestType::AddUdpFrontend(udp_front.clone()))
            .expect("a UDP frontend add must have an inverse")
            .request_type
        {
            Some(RequestType::RemoveUdpFrontend(remove)) => assert_eq!(
                remove, udp_front,
                "the UDP inverse must target the very frontend that was added, tags included"
            ),
            other => panic!("expected a RemoveUdpFrontend inverse, got {other:?}"),
        }
    }

    /// A CRL already past its `nextUpdate` is refused in what an operator
    /// states, a new listener or a policy patch, and only there: a replayed
    /// state keeps the listener, so a reload with a current CRL can patch it.
    #[test]
    fn an_expired_client_auth_crl_is_refused_when_authored_and_kept_when_replayed() {
        let fixture = |name: &str| {
            std::fs::read_to_string(format!(
                "{}/../lib/assets/mtls/{name}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .expect("read an mTLS fixture")
        };
        let policy = |crl: &str| sozu_command_lib::proto::command::ClientAuthPolicy {
            client_auth: Some(
                sozu_command_lib::proto::command::ClientAuthMode::ClientAuthRequired as i32,
            ),
            client_ca_certificates: vec![fixture("ca-cert.pem")],
            client_ca_crls: vec![fixture(crl)],
        };
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let listener = |crl: &str| {
            let mut config = ListenerBuilder::new_https(address)
                .to_tls(None)
                .expect("an HTTPS listener config");
            config.apply_client_auth_policy(&policy(crl));
            RequestType::add_https_listener(config)
        };
        let patch = |crl: &str| {
            RequestType::update_https_listener(
                sozu_command_lib::proto::command::UpdateHttpsListenerConfig {
                    address,
                    client_auth_policy: Some(policy(crl)),
                    ..Default::default()
                },
            )
        };

        for request in [listener("crl-expired.pem"), patch("crl-expired.pem")] {
            let refused = validate_request(&request, RequestOrigin::Authored);
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|reason| reason.contains("expired")),
                "an expired CRL must be refused when stated, got {refused:?}"
            );
            assert_eq!(
                validate_request(&request, RequestOrigin::Replayed),
                Ok(()),
                "a replayed expired CRL must be kept so a reload can patch it"
            );
        }
        for request in [listener("crl-current.pem"), patch("crl-current.pem")] {
            assert_eq!(validate_request(&request, RequestOrigin::Authored), Ok(()));
        }
    }
}

#[cfg(test)]
mod frontend_validation_tests {
    //! sozu#1313: a frontend whose hostname the workers' router refuses must be
    //! rejected by the main process BEFORE it is committed to `ConfigState`.
    //! `ConfigState` has no route-grammar check, the replay path has no
    //! rollback, and `SaveState` re-serialises whatever the state holds — so a
    //! frontend that gets in stays in, and re-poisons every replay. These
    //! exercise the production [`validate_frontend_request`] guard and the
    //! [`validate_request`] entry point all three master apply paths
    //! (`worker_request`, `load_static_config`, `load_state`) share.
    //!
    //! To SEE THESE RED (regression proof): make `validate_frontend_request`
    //! return `Ok(())` unconditionally — the pre-fix behavior where the main
    //! process committed frontends without checking the router grammar. The
    //! `is_err()` assertions below then fail.
    use super::{RequestOrigin, validate_frontend_request, validate_request};
    use sozu_command_lib::{
        config::ListenerBuilder,
        proto::command::{
            HstsConfig, PathRule, PathRuleKind, ReplaceHttpFrontend, RequestHttpFrontend,
            RulePosition, SocketAddress, request::RequestType,
        },
        state::ConfigState,
    };
    use std::collections::BTreeMap;

    /// The hostname that panicked every worker in production: a trailing `/`
    /// with no openable regex segment. The router's trie grammar refuses it.
    const INCIDENT_HOSTNAME: &str = "raat-app.cleverapps.io/";

    /// A minimal `Tree`-positioned frontend add for `hostname`, valid in every
    /// respect except what the caller intends to make invalid.
    fn frontend(hostname: &str) -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: Some("cluster".to_owned()),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
            hostname: hostname.to_owned(),
            path: PathRule {
                kind: PathRuleKind::Prefix as i32,
                value: "/".to_owned(),
            },
            method: None,
            position: RulePosition::Tree as i32,
            tags: BTreeMap::new(),
            redirect: None,
            redirect_scheme: None,
            redirect_template: None,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            required_auth: None,
            headers: Vec::new(),
            hsts: None,
            header_predicates: Vec::new(),
            answer_status: None,
            priority: None,
            weighted_clusters: Vec::new(),
        }
    }

    #[test]
    fn config_state_commits_a_frontend_the_router_refuses() {
        // The pathology this guard defends against, proven at the state layer
        // so the master-side guard below is demonstrably load-bearing:
        // `ConfigState::add_http_frontend` only runs `to_frontend()`, whose
        // sole failure is an out-of-range `position` — no hostname grammar is
        // checked anywhere. The malformed entry is therefore recorded, and from
        // there `SaveState` re-persists it and every replay re-injects it.
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpFrontend(frontend(INCIDENT_HOSTNAME)).into())
            .expect("ConfigState records the malformed frontend — it has no route-grammar check");
    }

    #[test]
    fn malformed_hostnames_are_rejected_before_commit() {
        // Every shape the workers' router refuses — the same classes
        // `Router::add_http_front` rejects, reached through the exact code the
        // worker runs.
        for hostname in [
            // The incident: a trailing `/` opens a regex segment that never
            // closes, so the route-table trie refuses the insert.
            INCIDENT_HOSTNAME,
            // Empty label.
            ".example.com",
            // A segment that is not a valid regex.
            "/[/.example.com",
            // A regex segment that is not `.`-anchored.
            "abc/[0-9]+/.example.com",
            // A bare trailing `.` after a completed segment — the release
            // out-of-bounds `convert_regex_domain_rule` fixed in sozu#1312.
            "/a/.",
        ] {
            let request = RequestType::AddHttpFrontend(frontend(hostname));
            assert!(
                validate_frontend_request(&request).is_err(),
                "a frontend the workers' router refuses must be rejected before commit \
                 (hostname_bytes={})",
                hostname.len(),
            );
        }

        // Over the pre-parse length bound (`MAX_HOSTNAME_LENGTH`): the trie
        // recurses once per label and a `/`-segment compiles a regex, so the
        // router bounds the hostname before parsing anything.
        let oversized = "a".repeat(sozu_lib::router::MAX_HOSTNAME_LENGTH + 1);
        assert!(
            validate_frontend_request(&RequestType::AddHttpFrontend(frontend(&oversized))).is_err(),
            "a hostname over MAX_HOSTNAME_LENGTH must be rejected before commit"
        );
    }

    #[test]
    fn https_frontend_arm_is_validated_too() {
        // `AddHttpsFrontend` carries the same `RequestHttpFrontend` payload and
        // reaches the same router insert on the worker; the guard must not
        // cover only the plaintext arm.
        let request = RequestType::AddHttpsFrontend(frontend(INCIDENT_HOSTNAME));
        assert!(
            validate_frontend_request(&request).is_err(),
            "a malformed hostname must be rejected on the HTTPS arm too"
        );
    }

    #[test]
    fn rejection_message_carries_no_operator_value() {
        // The failure string flows into the audit `reason` column and the
        // client failure message. `RouterError`'s Display reports byte lengths
        // only — a hostname leaking here would undo the redaction work of the
        // Security section this release ships.
        let request = RequestType::AddHttpFrontend(frontend(INCIDENT_HOSTNAME));
        let reason = validate_frontend_request(&request)
            .expect_err("the incident hostname must be rejected");
        assert!(
            !reason.contains(INCIDENT_HOSTNAME),
            "the rejection reason must not carry the operator-supplied hostname: {reason:?}"
        );
    }

    #[test]
    fn valid_frontends_pass_validation() {
        for hostname in [
            "example.com",
            "*.example.com",
            // A well-formed `.`-anchored regex segment.
            "/ab+c/.example.com",
        ] {
            let request = RequestType::AddHttpFrontend(frontend(hostname));
            assert!(
                validate_frontend_request(&request).is_ok(),
                "a frontend the workers' router accepts must pass validation \
                 (hostname_bytes={}): {:?}",
                hostname.len(),
                validate_frontend_request(&request),
            );
        }

        // The rewrite/header policy path (`Frontend::new`) is exercised too:
        // valid capture templates pass...
        let mut rewritten = frontend("example.com");
        rewritten.rewrite_host = Some("$HOST[0]".to_owned());
        rewritten.rewrite_path = Some("/prefix$PATH[0]".to_owned());
        let request = RequestType::AddHttpFrontend(rewritten.clone());
        assert!(
            validate_frontend_request(&request).is_ok(),
            "a frontend with valid rewrites must pass validation: {:?}",
            validate_frontend_request(&request),
        );

        // ...and an out-of-range capture index (an `Exact` domain produces one
        // capture) is refused before commit like any other invalid frontend.
        rewritten.rewrite_host = Some("$HOST[9]".to_owned());
        assert!(
            validate_frontend_request(&RequestType::AddHttpFrontend(rewritten)).is_err(),
            "a rewrite referencing a capture the router cannot fill must be rejected"
        );
    }

    /// The main process refuses an inconsistent answer policy before it
    /// changes anything, on every frontend verb and every origin, with a
    /// reason that names no operator value (sozu-proxy/sozu#1962).
    #[test]
    fn an_inconsistent_answer_policy_is_rejected_before_commit() {
        use sozu_command_lib::proto::command::RedirectPolicy;

        let with = |redirect: Option<RedirectPolicy>, answer_status: Option<u32>| {
            let mut front = frontend("example.com");
            front.redirect = redirect.map(|policy| policy as i32);
            front.answer_status = answer_status;
            front
        };
        for front in [
            with(Some(RedirectPolicy::Answer), None),
            with(Some(RedirectPolicy::Answer), Some(502)),
            with(None, Some(500)),
            with(Some(RedirectPolicy::Forward), Some(403)),
        ] {
            for request in [
                RequestType::AddHttpFrontend(front.clone()),
                RequestType::AddHttpFrontendWithAnswer(front.clone()),
                RequestType::AddHttpsFrontendWithAnswer(front.clone()),
                RequestType::AddHttpFrontendWithPriority(front.clone()),
                RequestType::AddHttpsFrontendWithPriority(front.clone()),
                RequestType::AddHttpFrontendWithExtendedRedirect(front.clone()),
                RequestType::AddHttpsFrontendWithExtendedRedirect(front.clone()),
                RequestType::add_https_frontend(front.clone()),
            ] {
                for origin in [RequestOrigin::Authored, RequestOrigin::Replayed] {
                    let reason = validate_request(&request, origin)
                        .expect_err("an inconsistent answer policy must be refused");
                    assert!(
                        !reason.contains("example.com"),
                        "the reason must not carry the hostname: {reason:?}"
                    );
                }
            }
        }
        for status in sozu_command_lib::config::FRONTEND_ANSWER_STATUSES {
            let front = with(Some(RedirectPolicy::Answer), Some(u32::from(status)));
            for request in [
                RequestType::add_http_frontend(front.clone()),
                RequestType::add_https_frontend(front.clone()),
            ] {
                assert!(
                    validate_request(&request, RequestOrigin::Authored).is_ok(),
                    "an answer frontend with status {status} must pass"
                );
            }
        }
    }

    /// The main process holds a frontend with a priority to the rules of any
    /// other one before it changes anything, and takes it whatever its priority
    /// (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: take one of the two priority verbs out of
    /// `validate_frontend_request`.
    #[test]
    fn a_malformed_frontend_with_a_priority_is_rejected_before_commit() {
        let with = |hostname: &str, priority: i32| RequestHttpFrontend {
            priority: Some(priority),
            ..frontend(hostname)
        };
        for priority in [10, -5, i32::MIN, i32::MAX] {
            for origin in [RequestOrigin::Authored, RequestOrigin::Replayed] {
                for (build, name) in [
                    (
                        RequestType::AddHttpFrontendWithPriority
                            as fn(RequestHttpFrontend) -> RequestType,
                        "HTTP",
                    ),
                    (RequestType::AddHttpsFrontendWithPriority, "HTTPS"),
                ] {
                    let reason =
                        validate_request(&build(with(INCIDENT_HOSTNAME, priority)), origin)
                            .expect_err(name);
                    assert!(
                        !reason.contains(INCIDENT_HOSTNAME),
                        "the reason must not carry the hostname: {reason:?}"
                    );
                    assert!(
                        validate_request(&build(with("example.com", priority)), origin).is_ok(),
                        "{name}: priority {priority} must pass"
                    );
                }
            }
        }
    }

    /// The new frontend of a replacement is held to the rules of an add, and to those of
    /// the workers on HSTS, before anything changes: whatever the policy says, a worker
    /// refuses it on plain HTTP (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `validate_frontend_request`, take one of the two replacements
    /// out, or drop the arm that looks at `hsts`.
    #[test]
    fn a_malformed_replacement_is_rejected_before_commit() {
        let with = |hostname: &str, hsts: Option<HstsConfig>| ReplaceHttpFrontend {
            frontend: RequestHttpFrontend {
                hsts,
                ..frontend(hostname)
            },
            current_cluster_id: None,
        };
        let hsts = |enabled| {
            Some(HstsConfig {
                enabled: Some(enabled),
                ..HstsConfig::default()
            })
        };
        for origin in [RequestOrigin::Authored, RequestOrigin::Replayed] {
            for build in [
                RequestType::ReplaceHttpFrontend as fn(ReplaceHttpFrontend) -> RequestType,
                RequestType::ReplaceHttpsFrontend,
            ] {
                let reason = validate_request(&build(with(INCIDENT_HOSTNAME, None)), origin)
                    .expect_err("the hostname has no meaning");
                assert!(!reason.contains(INCIDENT_HOSTNAME), "{reason}");
                assert!(validate_request(&build(with("example.com", None)), origin).is_ok());
            }
            for enabled in [false, true] {
                let front = with("example.com", hsts(enabled));
                let http = RequestType::ReplaceHttpFrontend(front.to_owned());
                let reason = validate_request(&http, origin).expect_err("plain HTTP");
                assert!(reason.contains("HSTS"), "{reason}");
                assert!(!reason.contains("example.com"), "{reason}");
                let https = RequestType::ReplaceHttpsFrontend(front);
                assert!(validate_request(&https, origin).is_ok());
            }
        }
    }

    #[test]
    fn non_frontend_verbs_pass_and_invalid_listeners_still_fail() {
        // The frontend guard is a no-op on every other verb...
        assert!(
            validate_frontend_request(&RequestType::Logging("info".to_owned())).is_ok(),
            "a non-frontend verb must not be touched by the frontend guard"
        );

        // ...and the shared entry point still enforces sozu#1301 (an
        // unbuildable listener answer template) as well as sozu#1313.
        let mut cfg = ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, 8085))
            .to_http(None)
            .expect("default HTTP listener config");
        cfg.answers
            .insert("404".to_owned(), "not a valid http response".to_owned());
        assert!(
            validate_request(&RequestType::AddHttpListener(cfg), RequestOrigin::Authored).is_err(),
            "validate_request must keep rejecting an unbuildable listener (sozu#1301)"
        );
        assert!(
            validate_request(
                &RequestType::AddHttpFrontend(frontend(INCIDENT_HOSTNAME)),
                RequestOrigin::Authored
            )
            .is_err(),
            "validate_request must reject a malformed frontend (sozu#1313)"
        );
        assert!(
            validate_request(
                &RequestType::AddHttpFrontend(frontend("example.com")),
                RequestOrigin::Authored
            )
            .is_ok(),
            "validate_request must accept a well-formed frontend"
        );
    }
}

/// One request of each kind `RequestType::is_runtime_only`
/// (`crates/command/src/request.rs`) names, for the tests of what a replay refuses.
#[cfg(test)]
pub(crate) fn runtime_orders() -> Vec<RequestType> {
    use sozu_command_lib::proto::command::{
        CountRequests, QueryClusterByDomain, QueryClustersHashes, QueryMaxConnectionsPerIp,
        QueryMaxConnectionsPerSubnet, ReturnListenSockets,
    };

    vec![
        RequestType::Logging(String::from("off")),
        RequestType::CountRequests(CountRequests {}),
        RequestType::Status(Status {}),
        RequestType::SoftStop(SoftStop {}),
        RequestType::HardStop(HardStop {}),
        RequestType::ReturnListenSockets(ReturnListenSockets {}),
        RequestType::CloseSessions(CloseSessions {
            cluster_id: String::from("cluster_1"),
            ..Default::default()
        }),
        RequestType::ConfigureMetrics(MetricsConfiguration::Disabled as i32),
        RequestType::SetMetricDetail(SetMetricDetail::default()),
        RequestType::SetMaxConnectionsPerIp(1),
        RequestType::SetMaxConnectionsPerSubnet(1),
        RequestType::SetMaxConnectionAttempts(1),
        RequestType::QueryMaxConnectionsPerIp(QueryMaxConnectionsPerIp {}),
        RequestType::QueryMaxConnectionsPerSubnet(QueryMaxConnectionsPerSubnet {}),
        RequestType::QueryCertificatesFromWorkers(QueryCertificatesFilters::default()),
        RequestType::QueryClusterById(String::from("cluster_1")),
        RequestType::QueryClustersByDomain(QueryClusterByDomain::default()),
        RequestType::QueryClustersHashes(QueryClustersHashes {}),
        RequestType::QueryMetrics(QueryMetricsOptions::default()),
    ]
}

#[cfg(test)]
mod replayed_runtime_order_tests {
    use sozu_command_lib::proto::{
        command::{AddBackend, Cluster, SocketAddress, request::RequestType},
        display::format_request_type,
    };

    use super::{RequestOrigin, runtime_orders, validate_request};

    /// An order on running workers is what an operator sends and what a
    /// replay must not hold: each is accepted when authored and refused when
    /// replayed, by name. Configuration is accepted at both doors.
    ///
    /// To SEE THIS RED, drop the `validate_replayable` call from
    /// `validate_request`: the first order is accepted when replayed,
    /// `left: Ok(())`. Make the call for `RequestOrigin::Authored` instead,
    /// and the first order is refused when authored.
    #[test]
    fn an_order_on_running_workers_is_authored_and_never_replayed() {
        let orders = runtime_orders();
        assert_eq!(orders.len(), 19);
        for order in &orders {
            assert!(order.is_runtime_only(), "{order:?}");
            assert_eq!(
                validate_request(order, RequestOrigin::Authored),
                Ok(()),
                "{order:?}"
            );
            assert_eq!(
                validate_request(order, RequestOrigin::Replayed),
                Err(format!(
                    "{} is an order on running workers, not configuration: a saved state cannot \
                     carry it",
                    format_request_type(order)
                )),
            );
        }

        for configuration in [
            RequestType::AddCluster(Cluster {
                cluster_id: String::from("cluster_1"),
                ..Default::default()
            }),
            RequestType::AddBackend(AddBackend {
                cluster_id: String::from("cluster_1"),
                backend_id: String::from("cluster_1-0"),
                address: SocketAddress::new_v4(127, 0, 0, 1, 8081),
                ..Default::default()
            }),
            RequestType::RemoveCluster(String::from("cluster_1")),
        ] {
            assert!(!configuration.is_runtime_only(), "{configuration:?}");
            for origin in [RequestOrigin::Authored, RequestOrigin::Replayed] {
                assert_eq!(
                    validate_request(&configuration, origin),
                    Ok(()),
                    "{configuration:?} {origin:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod load_state_rollback_tests {
    //! sozu#1313: the two BULK apply paths — [`super::load_state`] (the
    //! saved-state replay) and [`super::load_static_config`] — must revert PER
    //! ENTRY every entry no worker acknowledged, must end on a bounded
    //! deadline instead of waiting forever, and must report that deadline as a
    //! failure.
    //!
    //! Before the fix both tasks only tallied the fleet-wide `ok`/`errors` of a
    //! `DefaultGatherer` and never touched `server.state`. An entry every
    //! worker answered `Failure` to therefore stayed in the main-process
    //! `ConfigState`, was re-persisted by the next `SaveState` and re-injected
    //! on every later replay — the poisoned-state loop of sozu#1313. The live
    //! single-request path (`worker_request` → `WorkerTask::on_finish`) already
    //! reverted; the replay path is where the same guarantee was missing.
    //!
    //! To SEE THESE RED (regression proof), restore the pre-fix behaviour:
    //! - delete the `revert_unacknowledged` call from
    //!   `LoadStateTask::on_finish` / `LoadStaticConfigTask::on_finish` — every
    //!   revert expectation below fails;
    //! - restore `let failed = errors > 0;` (without `|| timed_out`) in
    //!   `LoadStateTask::on_finish` — the timeout test fails on the reported
    //!   status;
    //! - make `bulk_replay_timeout` return `Timeout::None`, what both load
    //!   paths passed before — the deadline test fails.
    //! - restore `Config::load_from_path(path).unwrap_or_else(|_| panic!(...))`
    //!   in `load_static_config` — the unloadable-path test panics instead of
    //!   reporting a failure, exactly as the main process did.
    //! - drop the `skipped_invalid += 1` from `load_state`'s state-refused
    //!   branch — the skipped-tally test finds no tally line at all.
    //! - drop the `AddTcpFrontend` arm from `compute_rollback` — the TCP replay
    //!   test keeps the frontend no worker acknowledged, which is sozu#1313's
    //!   poisoned-state loop for that verb
    //!   (`rollback_inverse_targets_the_same_listener_and_skips_uncovered_verbs`
    //!   in `listener_validation_tests` fails on the same mutation). The
    //!   `AddUdpFrontend` arm inverts the same way now that
    //!   `remove_udp_frontend` mirrors its add key; see
    //!   `a_udp_frontend_add_inverts_to_its_exact_removal`.
    //!
    //! The response-accounting and channel-backpressure halves of the same fix
    //! are locked in `crates/bin/src/command/server.rs`
    //! (`a_request_that_cannot_be_queued_is_accounted_as_a_failure`,
    //! `closing_a_worker_only_fails_its_unanswered_requests`,
    //! `a_bulk_scatter_larger_than_the_back_buffer_is_fully_delivered`):
    //! the accounting is checked there, on the tasks and the routes of the
    //! supervisor.
    use std::sync::Arc;

    use prost::Message as _;
    use sozu_command_lib::{
        channel::{Channel, delimiter_size},
        config::ListenerBuilder,
        proto::command::{
            PathRule, PathRuleKind, Request, RequestHttpFrontend, RequestTcpFrontend,
            RequestUdpFrontend, Response, ResponseStatus, RulePosition, SocketAddress,
            request::RequestType,
        },
    };

    use super::{
        LoadStateTask, LoadStaticConfigTask, PerEntryGatherer, Server, Timeout,
        bulk_replay_timeout, load_state, load_static_config,
    };
    use crate::command::{
        server::{CommandHub, PeerCred},
        sessions::ClientSession,
        tasks::{GatheringTask, parse_scatter_request_id},
    };
    use mio::{Token, net::UnixListener};
    use sozu_command_lib::config::Config;
    use sozu_command_lib::proto::command::{HttpsListenerConfig, WorkerRequest};
    use std::collections::BTreeMap;
    use std::{fs::File, io::Write as _, path::Path};

    pub(super) fn create_test_hub() -> (CommandHub, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("Could not create temp dir");
        let socket_path = dir.path().join("test.sock");
        let unix_listener = UnixListener::bind(&socket_path).expect("Could not bind socket");
        let hub = CommandHub::new(unix_listener, None, Config::default(), "sozu".to_owned())
            .expect("Could not create command hub");
        // The TempDir is returned so the socket outlives the hub.
        (hub, dir)
    }

    /// A minimal `Tree`-positioned frontend add for `hostname` — same fixture
    /// shape as `frontend_validation_tests`, valid in every respect.
    fn frontend(hostname: &str, port: u16) -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: Some("cluster".to_owned()),
            address: SocketAddress::new_v4(127, 0, 0, 1, port),
            hostname: hostname.to_owned(),
            path: PathRule {
                kind: PathRuleKind::Prefix as i32,
                value: "/".to_owned(),
            },
            method: None,
            position: RulePosition::Tree as i32,
            tags: BTreeMap::new(),
            redirect: None,
            redirect_scheme: None,
            redirect_template: None,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            required_auth: None,
            headers: Vec::new(),
            hsts: None,
            header_predicates: Vec::new(),
            answer_status: None,
            priority: None,
            weighted_clusters: Vec::new(),
        }
    }

    /// One entry of a fan-out: which scatter `request_id` carried it, the
    /// request itself, how many workers it was scattered to, and how many
    /// answered `Ok` / `Failure`.
    struct Fanout {
        request_id: usize,
        request: RequestType,
        expected: usize,
        ok: usize,
        errors: usize,
    }

    /// Build the gatherer state a bulk fan-out would have left behind, through
    /// the production [`Gatherer`] API: `on_scatter` for what was asked, then
    /// one real `WorkerResponse` per answer carrying the very id
    /// `Server::scatter_on` builds. Hand-filling the counters would let the
    /// fixture drift from the accounting it is meant to lock.
    fn fan_out(server: &mut Server, entries: Vec<Fanout>) -> PerEntryGatherer {
        use crate::command::tasks::Gatherer;
        use sozu_command_lib::proto::command::WorkerResponse;

        let mut gatherer = PerEntryGatherer::default();
        for fanout in entries {
            assert!(
                fanout.ok + fanout.errors <= fanout.expected,
                "a fan-out cannot gather more answers than it expects"
            );
            let content = Request::from(fanout.request);
            gatherer.on_scatter(fanout.request_id, fanout.expected, &content);
            let statuses = std::iter::repeat_n(ResponseStatus::Ok, fanout.ok)
                .chain(std::iter::repeat_n(ResponseStatus::Failure, fanout.errors));
            for (worker_id, status) in statuses.enumerate() {
                let worker_id = worker_id as u32;
                let response = WorkerResponse {
                    id: format!("{}-0-{}", worker_id, fanout.request_id),
                    status: status.into(),
                    message: String::from("rejected by the worker"),
                    content: None,
                };
                gatherer.on_message(server, &mut None, worker_id, response);
            }
        }
        gatherer
    }

    pub(super) type ClientPair = (ClientSession, Channel<Request, Response>);

    pub(super) fn test_client() -> ClientPair {
        test_client_of(None)
    }

    /// A client whose process runs as `uid`, when it is known.
    pub(super) fn test_client_of(uid: Option<u32>) -> ClientPair {
        let (client_channel, peer) =
            Channel::<Response, Request>::generate_nonblocking(4096, 40960)
                .expect("could not create a channel pair");
        let client = ClientSession::new(
            client_channel,
            0,
            Token(1),
            PeerCred {
                uid,
                gid: None,
                pid: None,
            },
            None,
            None,
            Arc::from("test.sock"),
        );
        (client, peer)
    }

    /// Decode every framed `Response` queued on a client's back buffer: a
    /// nonblocking `write_message` only fills that buffer (the event loop is
    /// what flushes it), so this is where `finish_ok` / `finish_failure` land.
    pub(super) fn queued_responses(client: &ClientSession) -> Vec<Response> {
        let data = client.channel.back_buf.data();
        let delimiter = delimiter_size();
        let mut responses = vec![];
        let mut offset = 0usize;
        while offset + delimiter <= data.len() {
            let mut length = [0u8; std::mem::size_of::<usize>()];
            length.copy_from_slice(&data[offset..offset + delimiter]);
            let frame_len = usize::from_le_bytes(length);
            assert!(
                frame_len >= delimiter && offset + frame_len <= data.len(),
                "the client back buffer must hold whole frames"
            );
            responses.push(
                Response::decode(&data[offset + delimiter..offset + frame_len])
                    .expect("a queued client response must decode"),
            );
            offset += frame_len;
        }
        responses
    }

    #[test]
    fn an_entry_the_state_refused_is_counted_in_the_skipped_tally() {
        // `load_state` has two skip branches: one for an entry pre-dispatch
        // validation refuses, one for an entry `ConfigState` itself refuses.
        // Both `warn!` and `count!`, but only the first used to increment
        // `skipped_invalid` — and that tally is the ONLY thing the operator is
        // told, so a state file full of entries the state refused reported a
        // clean load.
        let (mut hub, _dir) = create_test_hub();
        let (mut client, _peer) = test_client();

        // The SAME frontend twice: the first dispatch commits it, the second is
        // refused by `ConfigState` with `StateError::Exists`. Both pass
        // pre-dispatch validation, so the other branch's increment — the one
        // that already worked — can not account for the tally.
        let duplicate = Request::from(RequestType::AddHttpFrontend(frontend(
            "dup.example.com",
            8080,
        )));
        let state_path = _dir.path().join("duplicate.state");
        {
            let mut state_file = File::create(&state_path).expect("a temporary state file");
            for counter in 0..2 {
                // Same framing `ConfigState::write_requests_to_file` produces.
                let message = WorkerRequest::new(format!("SAVE-{counter}"), duplicate.clone());
                let serialized = serde_json::to_string(&message).expect("a serializable request");
                state_file
                    .write_all(serialized.as_bytes())
                    .expect("writing the state entry");
                state_file
                    .write_all(b"\n\0")
                    .expect("writing the delimiter");
            }
        }

        load_state(
            &mut hub.server,
            Some(&mut client),
            state_path.to_str().expect("a UTF-8 temp path"),
        );

        let responses = queued_responses(&client);
        assert!(
            responses
                .iter()
                .any(|response| response.message.contains("skipped 1 invalid entries")),
            "the entry the state refused must be reported in the skipped tally, got {responses:?}"
        );
    }

    /// #1983: an operator cannot pair a TCP frontend with
    /// `load_metric = "REQUESTS"` through the command socket, in either
    /// order, while a saved state that already carries the pair, as releases
    /// before #1983 wrote it, still loads whole.
    ///
    /// TO SEE THIS RED: drop the `validate_authored_tcp_load_metric` call from
    /// `worker_request`; both authored orders are then applied.
    #[test]
    fn a_tcp_frontend_with_the_requests_metric_is_refused_authored_and_kept_replayed() {
        use sozu_command_lib::proto::command::{Cluster, LoadMetric};

        use super::worker_request;

        let cluster = |cluster_id: &str, metric: Option<LoadMetric>| {
            RequestType::AddCluster(Cluster {
                cluster_id: cluster_id.to_owned(),
                load_metric: metric.map(|metric| metric as i32),
                ..Default::default()
            })
        };
        let tcp_front = |cluster_id: &str, port: u16| {
            RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: cluster_id.to_owned(),
                address: SocketAddress::new_v4(127, 0, 0, 1, port),
                ..Default::default()
            })
        };
        let refused = |client: &ClientSession| {
            queued_responses(client).iter().any(|response| {
                response.status == ResponseStatus::Failure as i32
                    && response
                        .message
                        .contains(sozu_command_lib::config::TCP_CLUSTER_REQUESTS_METRIC)
            })
        };
        let tcp_fronts = |server: &Server, cluster_id: &str| {
            server
                .state
                .tcp_fronts
                .get(cluster_id)
                .map_or(0, |fronts| fronts.len())
        };

        // Authored: a TCP frontend joining a cluster that reads requests.
        let (mut hub, dir) = create_test_hub();
        let (mut client, _peer) = test_client();
        worker_request(
            &mut hub.server,
            &mut client,
            cluster("metered", Some(LoadMetric::Requests)),
        );
        assert!(hub.server.state.clusters.contains_key("metered"));
        let (mut client, _peer) = test_client();
        worker_request(&mut hub.server, &mut client, tcp_front("metered", 4200));
        assert!(
            refused(&client),
            "the frontend must be refused with the reason"
        );
        assert_eq!(tcp_fronts(&hub.server, "metered"), 0);

        // Authored: a cluster serving a TCP frontend switching to requests.
        let (mut client, _peer) = test_client();
        worker_request(&mut hub.server, &mut client, cluster("tcp", None));
        let (mut client, _peer) = test_client();
        worker_request(&mut hub.server, &mut client, tcp_front("tcp", 4201));
        assert_eq!(tcp_fronts(&hub.server, "tcp"), 1);
        let (mut client, _peer) = test_client();
        worker_request(
            &mut hub.server,
            &mut client,
            cluster("tcp", Some(LoadMetric::Requests)),
        );
        assert!(
            refused(&client),
            "the cluster must be refused with the reason"
        );
        assert_eq!(hub.server.state.clusters["tcp"].load_metric, None);
        // Any other metric is still accepted.
        let (mut client, _peer) = test_client();
        worker_request(
            &mut hub.server,
            &mut client,
            cluster("tcp", Some(LoadMetric::Connections)),
        );
        assert!(!refused(&client));
        assert_eq!(
            hub.server.state.clusters["tcp"].load_metric,
            Some(LoadMetric::Connections as i32)
        );

        // Replayed: a saved state carrying the pair loads both entries.
        let (mut hub, _replay_dir) = create_test_hub();
        let (mut client, _peer) = test_client();
        let state_path = dir.path().join("requests_metric.state");
        {
            let mut state_file = File::create(&state_path).expect("a temporary state file");
            for (counter, request) in [
                cluster("legacy", Some(LoadMetric::Requests)),
                tcp_front("legacy", 4202),
            ]
            .into_iter()
            .enumerate()
            {
                let message = WorkerRequest::new(format!("SAVE-{counter}"), request.into());
                let serialized = serde_json::to_string(&message).expect("a serializable request");
                state_file
                    .write_all(serialized.as_bytes())
                    .expect("writing the state entry");
                state_file
                    .write_all(b"\n\0")
                    .expect("writing the delimiter");
            }
        }
        load_state(
            &mut hub.server,
            Some(&mut client),
            state_path.to_str().expect("a UTF-8 temp path"),
        );
        assert_eq!(
            hub.server.state.clusters["legacy"].load_metric,
            Some(LoadMetric::Requests as i32)
        );
        assert_eq!(
            tcp_fronts(&hub.server, "legacy"),
            1,
            "a replayed state keeps the frontend the workers serve"
        );
    }

    /// A saved listener record can outgrow the historical 200 kB parse
    /// buffer once it carries client CA or CRL contents. Parsing used to stop
    /// at such a record and drop every record after it; it must load, and so
    /// must what follows.
    #[test]
    fn a_state_record_larger_than_200_kb_loads_with_what_follows() {
        let (mut hub, _dir) = create_test_hub();
        // What a loaded configuration holds: `Config::default()` leaves it 0.
        hub.server.config.max_command_buffer_size =
            sozu_command_lib::config::DEFAULT_MAX_COMMAND_BUFFER_SIZE;
        let (mut client, _peer) = test_client();

        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let large_listener = HttpsListenerConfig {
            // Mode none: the CA content is kept but never parsed, so the
            // record is valid whatever it holds.
            client_ca_certificates: vec!["A".repeat(300_000)],
            ..ListenerBuilder::new_https(address)
                .to_tls(None)
                .expect("an HTTPS listener config")
        };
        let records = [
            Request::from(RequestType::add_https_listener(large_listener)),
            Request::from(RequestType::AddHttpFrontend(frontend(
                "after.example.com",
                8080,
            ))),
        ];
        let state_path = _dir.path().join("large.state");
        {
            let mut state_file = File::create(&state_path).expect("a temporary state file");
            for (counter, record) in records.iter().enumerate() {
                let message = WorkerRequest::new(format!("SAVE-{counter}"), record.clone());
                let serialized = serde_json::to_string(&message).expect("a serializable request");
                state_file
                    .write_all(serialized.as_bytes())
                    .expect("writing the state entry");
                state_file
                    .write_all(b"\n\0")
                    .expect("writing the delimiter");
            }
        }
        assert!(
            std::fs::metadata(&state_path).expect("state file").len() > 300_000,
            "precondition: the first record is larger than the historical buffer"
        );

        load_state(
            &mut hub.server,
            Some(&mut client),
            state_path.to_str().expect("a UTF-8 temp path"),
        );

        assert_eq!(hub.server.state.https_listeners.len(), 1);
        assert_eq!(
            hub.server.state.count_frontends(),
            1,
            "the record after the large one must load too"
        );
    }

    /// A state that Sōzu saved is one that it loads. The load read the file in a buffer of
    /// `max_command_buffer_size`, and stopped at two kinds of records, with every one
    /// behind them lost: one that went past the end of the buffer without having begun in
    /// its second half, and one whose JSON is longer than this size, though the order is
    /// not.
    #[test]
    fn a_state_loads_whatever_the_size_and_the_place_of_its_records() {
        let (mut hub, dir) = create_test_hub();
        let longest = sozu_command_lib::config::DEFAULT_MAX_COMMAND_BUFFER_SIZE;
        hub.server.config.max_command_buffer_size = longest;
        let (mut client, _peer) = test_client();
        let listener = |port, content: String| {
            let address = SocketAddress::new_v4(127, 0, 0, 1, port);
            let listener = HttpsListenerConfig {
                client_ca_certificates: vec![content],
                ..ListenerBuilder::new_https(address)
                    .to_tls(None)
                    .expect("an HTTPS listener config")
            };
            Request::from(RequestType::add_https_listener(listener))
        };
        let records = [
            listener(8441, "A".repeat(950_000)),
            listener(8442, "A".repeat(1_100_000)),
            // A line break is one byte of the order, and two of its JSON.
            listener(8443, "A\n".repeat(900_000)),
            listener(8444, String::new()),
        ];
        for record in &records {
            assert!((record.encoded_len() as u64) < longest);
        }
        let path = dir.path().join("long.state");
        write_state(&path, &records);

        load_state(
            &mut hub.server,
            Some(&mut client),
            path.to_str().expect("a UTF-8 temp path"),
        );
        assert_eq!(hub.server.state.https_listeners.len(), records.len());
    }

    const SECRET_SHA256_HEX: &str =
        "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b";

    fn auth_cluster(authorized_hashes: Vec<String>) -> RequestType {
        RequestType::AddCluster(sozu_command_lib::proto::command::Cluster {
            cluster_id: "auth".to_owned(),
            authorized_hashes,
            ..Default::default()
        })
    }

    fn write_state(path: &std::path::Path, records: &[Request]) {
        let mut state_file = File::create(path).expect("a temporary state file");
        for (counter, record) in records.iter().enumerate() {
            // Same framing `ConfigState::write_requests_to_file` produces.
            let message = WorkerRequest::new(format!("SAVE-{counter}"), record.clone());
            let serialized = serde_json::to_string(&message).expect("a serializable request");
            state_file
                .write_all(serialized.as_bytes())
                .expect("writing the state entry");
            state_file
                .write_all(b"\n\0")
                .expect("writing the delimiter");
        }
    }

    fn stored_hashes(server: &Server) -> Vec<String> {
        server.state.clusters["auth"].authorized_hashes.to_owned()
    }

    fn verifies_secret(entry: &str) -> bool {
        use sozu_command_lib::basic_auth::{
            AuthorizedHash, parse_authorized_hash, password_digest, salted_mac,
        };
        matches!(
            parse_authorized_hash(entry),
            Some(AuthorizedHash::Salted { username: "admin", salt, mac })
                if salted_mac(&salt, &password_digest(b"secret")) == mac
        )
    }

    /// A dump written before salting existed holds the unsalted digest: the
    /// main salts it on load, so the state, the workers and the next
    /// `SaveState` never hold it bare. Loading the same dump again reuses the
    /// salt the state holds, so the cluster, and its hash, do not change.
    #[test]
    fn a_legacy_basic_auth_entry_is_salted_on_load_and_keeps_its_salt() {
        let (mut hub, dir) = create_test_hub();
        let (mut client, _peer) = test_client();
        let state_path = dir.path().join("legacy-auth.state");
        write_state(
            &state_path,
            &[auth_cluster(vec![format!("admin:{SECRET_SHA256_HEX}")]).into()],
        );
        let path = state_path.to_str().expect("a UTF-8 temp path");

        load_state(&mut hub.server, Some(&mut client), path);
        let first = stored_hashes(&hub.server);
        assert_eq!(first.len(), 1);
        assert!(!first[0].contains(SECRET_SHA256_HEX), "{first:?}");
        assert!(verifies_secret(&first[0]), "{first:?}");
        let hash_before = hub.server.state.hash_state();

        load_state(&mut hub.server, Some(&mut client), path);
        assert_eq!(stored_hashes(&hub.server), first);
        assert_eq!(hub.server.state.hash_state(), hash_before);
    }

    /// A dump that already carries a salted entry is replayed as it is: the
    /// salt comes from the dump.
    #[test]
    fn a_salted_basic_auth_entry_is_loaded_verbatim() {
        let (mut hub, dir) = create_test_hub();
        let (mut client, _peer) = test_client();
        let salted = sozu_command_lib::basic_auth::hash_password("admin", b"secret")
            .expect("a salted entry");
        let state_path = dir.path().join("salted-auth.state");
        write_state(&state_path, &[auth_cluster(vec![salted.to_owned()]).into()]);

        load_state(
            &mut hub.server,
            Some(&mut client),
            state_path.to_str().expect("a UTF-8 temp path"),
        );
        assert_eq!(stored_hashes(&hub.server), vec![salted]);
    }

    /// A reload re-sends every `AddCluster` the configuration file declares,
    /// legacy digest included. Salting it against the state that already
    /// holds the salted entry yields that very entry, so the reload leaves the
    /// cluster identical instead of re-salting it every time.
    #[test]
    fn salting_a_reloaded_legacy_entry_reuses_the_stored_salt() {
        let (mut hub, _dir) = create_test_hub();
        let legacy = auth_cluster(vec![format!("admin:{SECRET_SHA256_HEX}")]);

        let mut first = legacy.clone();
        super::salt_cluster_credentials(&hub.server.state, &mut first).expect("a salt");
        assert_ne!(first, legacy);
        hub.server
            .state
            .dispatch(&first.clone().into())
            .expect("the salted cluster");
        let hash_before = hub.server.state.hash_state();

        let mut reloaded = legacy;
        super::salt_cluster_credentials(&hub.server.state, &mut reloaded).expect("a salt");
        assert_eq!(reloaded, first);
        hub.server
            .state
            .dispatch(&reloaded.into())
            .expect("the same cluster again");
        assert_eq!(hub.server.state.hash_state(), hash_before);
    }

    /// A minimal no-SNI, no-ALPN TCP frontend for `cluster_id` on `port`.
    /// Distinct ports keep two of them from colliding on the listener-wide
    /// catch-all rule `add_tcp_frontend` enforces.
    fn tcp_frontend(cluster_id: &str, port: u16) -> RequestTcpFrontend {
        RequestTcpFrontend {
            cluster_id: cluster_id.to_owned(),
            address: SocketAddress::new_v4(127, 0, 0, 1, port),
            tags: BTreeMap::new(),
            sni: None,
            alpn: Vec::new(),
        }
    }

    #[test]
    fn a_tcp_frontend_no_worker_acknowledged_is_reverted_while_an_acknowledged_one_stays() {
        // sozu#1313 for the TCP verbs: `ConfigState` dispatches
        // `RemoveTcpFrontend` exactly like `RemoveHttpFrontend`, so a TCP
        // frontend no worker took had an unambiguous inverse all along — it was
        // simply missing from `compute_rollback`, which left the poisoned-state
        // loop open for `AddTcpFrontend`. `AddUdpFrontend` stayed open too,
        // because `remove_udp_frontend` then keyed on the address alone while
        // `add_udp_frontend` keyed on (cluster, address, tags), so its inverse
        // would have evicted same-address siblings. The removal key now mirrors
        // the add key, and the verb is covered; see
        // `a_udp_frontend_add_inverts_to_its_exact_removal`.
        let (mut hub, _dir) = create_test_hub();
        let rejected = RequestType::AddTcpFrontend(tcp_frontend("rejected-cluster", 8090));
        let accepted = RequestType::AddTcpFrontend(tcp_frontend("accepted-cluster", 8091));
        for request in [&rejected, &accepted] {
            hub.server
                .state
                .dispatch(&request.clone().into())
                .expect("ConfigState records the TCP frontend");
        }

        // Entry 1: every worker refused it. Entry 2: one worker applied it —
        // `ok > 0` is the safety bound, it is never reverted.
        let task = LoadStateTask {
            author: None,
            client_token: None,
            gatherer: fan_out(
                &mut hub.server,
                vec![
                    Fanout {
                        request_id: 1,
                        request: rejected,
                        expected: 3,
                        ok: 0,
                        errors: 3,
                    },
                    Fanout {
                        request_id: 2,
                        request: accepted,
                        expected: 3,
                        ok: 1,
                        errors: 2,
                    },
                ],
            ),
            path: "/tmp/replayed.state".to_owned(),
        };
        Box::new(task).on_finish(&mut hub.server, &mut None, false);

        // `remove_tcp_frontend` leaves the cluster bucket in place when it
        // empties it, so count the frontends, not the buckets.
        let mut surviving: Vec<&str> = hub
            .server
            .state
            .tcp_fronts
            .iter()
            .filter(|(_, fronts)| !fronts.is_empty())
            .map(|(cluster_id, _)| &**cluster_id)
            .collect();
        surviving.sort_unstable();
        assert_eq!(
            surviving,
            vec!["accepted-cluster"],
            "only the TCP frontend no worker acknowledged must be reverted"
        );
    }

    /// A UDP frontend in a fixed cluster, distinguished by its `owner` tag and
    /// placed at the caller's port. `add_udp_frontend` admits one frontend per
    /// address across every cluster, so two of these must be given two ports;
    /// the tag is what a removal key coarser than the add key used to collapse.
    fn udp_frontend(owner: &str, port: u16) -> RequestUdpFrontend {
        RequestUdpFrontend {
            cluster_id: "udp-cluster".to_owned(),
            address: SocketAddress::new_v4(127, 0, 0, 1, port),
            tags: BTreeMap::from([("owner".to_owned(), owner.to_owned())]),
        }
    }

    /// The UDP twin of the TCP replay revert above, and the end-to-end half
    /// `a_udp_frontend_add_inverts_to_its_exact_removal` cannot reach: that
    /// test asserts the SHAPE [`super::compute_rollback`] returns, this one
    /// drives `revert_unacknowledged` against a real `ConfigState` and proves
    /// the inverse spares the acknowledged sibling.
    ///
    /// The two entries share a cluster and sit at DIFFERENT addresses, the
    /// only shape `add_udp_frontend` admits: a UDP listener address is the
    /// whole routing key, so one frontend holds it across every cluster.
    /// Entry 1 every worker refused and must be reverted; entry 2 one worker
    /// applied, so `ok > 0` protects it.
    ///
    /// To SEE THIS RED: widen `matches_removal` in
    /// `ConfigState::remove_udp_frontend` (`crates/command/src/state.rs`) to the
    /// whole bucket, `|_front| true`. In a build with `debug_assertions` the
    /// production guard fires first, inside the revert's own `dispatch`:
    /// `remove_udp_frontend drops exactly one entry, left: 0, right: 1`.
    /// Strip that `debug_assert_eq!` and its companion too and the failure
    /// lands on the assertion below instead, `left: [], right: ["team-b"]`,
    /// with the task logging `reverted entries: 1`: one revert, both
    /// frontends gone. That is sozu#1313's main/worker drift reintroduced by
    /// the rollback itself, and precisely why this verb stayed out of
    /// [`super::compute_rollback`] until the removal key mirrored the add key.
    #[test]
    fn a_udp_frontend_no_worker_acknowledged_is_reverted_while_its_sibling_stays() {
        let (mut hub, _dir) = create_test_hub();
        let rejected = RequestType::AddUdpFrontend(udp_frontend("team-a", 9100));
        let accepted = RequestType::AddUdpFrontend(udp_frontend("team-b", 9101));
        for request in [&rejected, &accepted] {
            hub.server
                .state
                .dispatch(&request.clone().into())
                .expect("ConfigState records the UDP frontend");
        }

        // Entry 1: every worker refused it. Entry 2: one worker applied it —
        // `ok > 0` is the safety bound, it is never reverted.
        let task = LoadStateTask {
            author: None,
            client_token: None,
            gatherer: fan_out(
                &mut hub.server,
                vec![
                    Fanout {
                        request_id: 1,
                        request: rejected,
                        expected: 3,
                        ok: 0,
                        errors: 3,
                    },
                    Fanout {
                        request_id: 2,
                        request: accepted,
                        expected: 3,
                        ok: 1,
                        errors: 2,
                    },
                ],
            ),
            path: "/tmp/replayed.state".to_owned(),
        };
        Box::new(task).on_finish(&mut hub.server, &mut None, false);

        let surviving: Vec<&str> = hub
            .server
            .state
            .udp_fronts
            .get("udp-cluster")
            .map(|fronts| {
                fronts
                    .iter()
                    .filter_map(|front| front.tags.get("owner").map(String::as_str))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            surviving,
            vec!["team-b"],
            "only the UDP frontend no worker acknowledged must be reverted; its sibling in the \
             same cluster must survive"
        );
    }

    /// A reload is how an operator refreshes a CRL or a CA bundle, and it
    /// replays `AddHttpsListener`, which the state refuses for a listener it
    /// already holds. The reload must send the new policy as a patch instead,
    /// or a CRL past its `nextUpdate` would lock every client out until a
    /// restart.
    #[test]
    fn a_reload_refreshes_the_crl_of_a_running_client_auth_listener() {
        let (mut hub, dir) = create_test_hub();
        let asset =
            |name: &str| format!("{}/../lib/assets/mtls/{name}", env!("CARGO_MANIFEST_DIR"));
        let saved_state = dir.path().join("state.json");
        File::create(&saved_state).expect("create the saved state file");
        let write_config = |file: &str, crl: &str| {
            let path = dir.path().join(file);
            let mut config = File::create(&path).expect("create the config file");
            write!(
                config,
                r#"
                command_socket = "{socket}"
                saved_state    = "{state}"
                worker_count   = 1

                [[listeners]]
                protocol = "https"
                address  = "127.0.0.1:8443"
                client_auth = "required"
                client_ca_certificates = ["{ca}"]
                client_ca_crls = ["{crl}"]
                "#,
                socket = dir.path().join("test.sock").display(),
                state = saved_state.display(),
                ca = asset("ca-cert.pem"),
                crl = asset(crl),
            )
            .expect("write the config file");
            path.to_str().expect("a UTF-8 temp path").to_owned()
        };
        let crls = |hub: &CommandHub| -> Vec<String> {
            hub.server
                .state
                .https_listeners
                .values()
                .flat_map(|listener| listener.client_ca_crls.clone())
                .collect()
        };
        let read = |name: &str| std::fs::read_to_string(asset(name)).expect("read a fixture");

        let (mut client, _peer) = test_client();
        load_static_config(
            &mut hub.server,
            Some(&mut client),
            Some(&write_config("before.toml", "crl-current.pem")),
        );
        assert_eq!(crls(&hub), vec![read("crl-current.pem")]);

        load_static_config(
            &mut hub.server,
            None,
            Some(&write_config("after.toml", "crl-revoked.pem")),
        );
        assert_eq!(
            crls(&hub),
            vec![read("crl-revoked.pem")],
            "the reload must replace the CRL of the listener it already runs"
        );
        assert_eq!(
            hub.server.state.https_listeners.len(),
            1,
            "the listener is patched in place, not added a second time"
        );
    }

    /// A main process that read `file`, in the directory of `hub`, at its start,
    /// and applied it.
    fn started_with(file: &Path) -> (CommandHub, tempfile::TempDir) {
        let (mut hub, dir) = create_test_hub();
        let path = file.to_str().expect("a UTF-8 temp path");
        hub.server.config = Config::load_from_path(path).expect("the file loads");
        load_static_config(&mut hub.server, None, None);
        (hub, dir)
    }

    /// `sozu reload` without a file reads the file in use again, as `systemctl
    /// reload` needs. The start applies what the main process has just read, and
    /// a file that no longer loads leaves everything as it is.
    ///
    /// TO SEE THIS RED: in `load_static_config`, apply `server.config` for the
    /// empty path. Measured: `left: ["before"]`.
    #[test]
    fn a_plain_reload_reads_the_file_in_use_again() {
        let directory = tempfile::tempdir().expect("tempdir");
        let file = directory.path().join("config.toml");
        let write = |clusters: &[&str]| {
            let mut text = "command_socket = \"sozu.sock\"\n".to_owned();
            for cluster in clusters {
                text.push_str(&format!(
                    "[clusters.{cluster}]\nprotocol = \"http\"\nfrontends = []\nbackends = []\n"
                ));
            }
            std::fs::write(&file, text).expect("write the configuration");
        };
        let clusters = |hub: &CommandHub| -> Vec<String> {
            let clusters = hub.server.state.clusters.keys();
            clusters.map(|id| String::from(id.as_ref())).collect()
        };
        write(&["before"]);
        let (mut hub, _dir) = started_with(&file);
        assert_eq!(clusters(&hub), ["before"]);

        write(&["after", "before"]);
        load_static_config(&mut hub.server, None, None);
        assert_eq!(clusters(&hub), ["before"], "the start reads no file twice");

        let (mut client, _peer) = test_client();
        load_static_config(&mut hub.server, Some(&mut client), Some(""));
        assert_eq!(clusters(&hub), ["after", "before"]);

        std::fs::write(&file, "[clusters").expect("break the configuration");
        let before = hub.server.state.hash_state();
        let (mut client, _peer) = test_client();
        load_static_config(&mut hub.server, Some(&mut client), Some(""));
        let responses = queued_responses(&client);
        assert!(
            matches!(responses.as_slice(), [response]
                if response.status == ResponseStatus::Failure as i32
                    && response.message.contains(file.to_str().expect("utf-8 path"))),
            "one failure, which names the file, got {responses:?}"
        );
        assert_eq!(hub.server.state.hash_state(), before, "nothing applied");
    }

    /// The certificate revocation lists are files that the configuration names:
    /// a plain reload applies a list that changed, although the configuration
    /// itself did not. After `reload --file` of another configuration, it applies
    /// the one of the start again.
    ///
    /// TO SEE THIS RED: the same change as for
    /// `a_plain_reload_reads_the_file_in_use_again`. Measured: `the list on the
    /// disk`.
    #[test]
    fn a_plain_reload_applies_a_crl_that_changed() {
        let assets = concat!(env!("CARGO_MANIFEST_DIR"), "/../lib/assets/mtls");
        let read = |name: &str| {
            std::fs::read_to_string(format!("{assets}/{name}")).expect("read a fixture")
        };
        let directory = tempfile::tempdir().expect("tempdir");
        let write_config = |name: &str, crl: &str| {
            let file = directory.path().join(name);
            std::fs::write(
                &file,
                format!(
                    "command_socket = \"sozu.sock\"\n[[listeners]]\nprotocol = \"https\"\n\
                     address = \"127.0.0.1:8443\"\nclient_auth = \"required\"\n\
                     client_ca_certificates = [\"{assets}/ca-cert.pem\"]\n\
                     client_ca_crls = [\"{crl}\"]\n"
                ),
            )
            .expect("write the configuration");
            file
        };
        let crl = directory.path().join("crl.pem");
        let publish = |name: &str| std::fs::write(&crl, read(name)).expect("publish the list");
        let in_use = |hub: &CommandHub| -> Vec<String> {
            let listeners = hub.server.state.https_listeners.values();
            listeners.flat_map(|l| l.client_ca_crls.clone()).collect()
        };
        let reload = |hub: &mut CommandHub, path: &str| {
            let (mut client, _peer) = test_client();
            load_static_config(&mut hub.server, Some(&mut client), Some(path));
        };

        publish("crl-current.pem");
        let file = write_config("config.toml", crl.to_str().expect("utf-8 path"));
        let (mut hub, _dir) = started_with(&file);
        assert_eq!(in_use(&hub), [read("crl-current.pem")]);

        publish("crl-revoked.pem");
        reload(&mut hub, "");
        assert_eq!(
            in_use(&hub),
            [read("crl-revoked.pem")],
            "the list on the disk"
        );

        let other = write_config("other.toml", &format!("{assets}/crl-current.pem"));
        reload(&mut hub, other.to_str().expect("utf-8 path"));
        assert_eq!(in_use(&hub), [read("crl-current.pem")]);
        reload(&mut hub, "");
        assert_eq!(
            in_use(&hub),
            [read("crl-revoked.pem")],
            "the file of the start"
        );
    }

    #[test]
    fn an_unloadable_static_config_path_fails_the_client_instead_of_the_main_process() {
        // `sozu reload --file <bad path>` used to take the whole main process
        // down with it — `unwrap_or_else(|_| panic!(...))` — orphaning every
        // worker over a typo in a path only the client controls.
        let (mut hub, _dir) = create_test_hub();
        let (mut client, _peer) = test_client();
        let missing = _dir.path().join("there-is-no-such-config.toml");
        let missing = missing.to_str().expect("a UTF-8 temp path");

        load_static_config(&mut hub.server, Some(&mut client), Some(missing));

        let responses = queued_responses(&client);
        assert!(
            responses
                .iter()
                .any(|response| response.status == ResponseStatus::Failure as i32
                    && response.message.contains(missing)),
            "an unloadable config path must be reported to the client as a failure, got {responses:?}"
        );
    }

    /// `sozu reload --file` refuses a file whose listener HSTS was written as
    /// a bare `[hsts]` header, a root TOML table that took the listener's
    /// `client_auth` with it: the client is told why, naming `hsts`, and the
    /// state gains no listener that would run without client authentication.
    #[test]
    fn a_reload_refuses_a_root_hsts_table_and_leaves_the_state_unchanged() {
        let (mut hub, dir) = create_test_hub();
        let (mut client, _peer) = test_client();
        let path = dir.path().join("root-hsts.toml");
        std::fs::write(
            &path,
            format!(
                "command_socket = \"{socket}\"\n\
                 [[listeners]]\n\
                 protocol = \"https\"\n\
                 address  = \"127.0.0.1:8443\"\n\
                 [hsts]\n\
                 enabled = true\n\
                 client_auth = \"required\"\n\
                 client_ca_certificates = [\"{manifest}/../lib/assets/mtls/ca-cert.pem\"]\n",
                socket = dir.path().join("test.sock").display(),
                manifest = env!("CARGO_MANIFEST_DIR"),
            ),
        )
        .expect("write the config file");
        let path = path.to_str().expect("a UTF-8 temp path");

        load_static_config(&mut hub.server, Some(&mut client), Some(path));

        let responses = queued_responses(&client);
        assert!(
            responses
                .iter()
                .any(|response| response.status == ResponseStatus::Failure as i32
                    && response.message.contains("root-level `hsts` key")
                    && response.message.contains("client_auth")),
            "the reload must fail naming hsts and the key it took, got {responses:?}"
        );
        assert!(
            hub.server.state.https_listeners.is_empty(),
            "a refused reload must not add the listener"
        );
    }

    #[test]
    fn an_entry_no_worker_acknowledged_is_reverted_while_an_acknowledged_one_stays() {
        let (mut hub, _dir) = create_test_hub();
        let rejected = RequestType::AddHttpFrontend(frontend("rejected.example.com", 8080));
        let partially_accepted =
            RequestType::AddHttpFrontend(frontend("accepted.example.com", 8080));
        for request in [&rejected, &partially_accepted] {
            hub.server
                .state
                .dispatch(&request.clone().into())
                .expect("ConfigState records the frontend");
        }
        assert_eq!(
            hub.server.state.count_frontends(),
            2,
            "both replayed frontends must start in the main-process state"
        );

        // Entry 1: every worker refused it. Entry 2: one worker applied it —
        // `ok > 0` is the safety bound, it is never reverted.
        let task = LoadStateTask {
            author: None,
            client_token: None,
            gatherer: fan_out(
                &mut hub.server,
                vec![
                    Fanout {
                        request_id: 1,
                        request: rejected,
                        expected: 3,
                        ok: 0,
                        errors: 3,
                    },
                    Fanout {
                        request_id: 2,
                        request: partially_accepted,
                        expected: 3,
                        ok: 1,
                        errors: 2,
                    },
                ],
            ),
            path: "/tmp/replayed.state".to_owned(),
        };
        Box::new(task).on_finish(&mut hub.server, &mut None, false);

        let hostnames: Vec<&str> = hub
            .server
            .state
            .http_fronts
            .values()
            .map(|front| front.hostname.as_str())
            .collect();
        assert_eq!(
            hostnames,
            vec!["accepted.example.com"],
            "only the entry no worker acknowledged must be reverted"
        );
        assert_eq!(hub.server.state.count_frontends(), 1);
    }

    #[test]
    fn a_timed_out_replay_reverts_the_unacknowledged_entry_and_reports_failure() {
        let (mut hub, _dir) = create_test_hub();
        let unanswered = RequestType::AddHttpFrontend(frontend("silent.example.com", 8080));
        hub.server
            .state
            .dispatch(&unanswered.clone().into())
            .expect("ConfigState records the frontend");

        let (mut client, _peer) = test_client();
        // The incident shape: the deadline fired with not one answer for this
        // entry — a worker killed mid-replay answers nothing at all, so
        // `errors` alone can never express "the fleet never took it".
        let task = LoadStateTask {
            author: None,
            client_token: Some(client.token),
            gatherer: fan_out(
                &mut hub.server,
                vec![Fanout {
                    request_id: 1,
                    request: unanswered,
                    expected: 2,
                    ok: 0,
                    errors: 0,
                }],
            ),
            path: "/tmp/replayed.state".to_owned(),
        };
        Box::new(task).on_finish(&mut hub.server, &mut Some(&mut client), true);

        assert_eq!(
            hub.server.state.count_frontends(),
            0,
            "a replay that timed out with zero acknowledgements must revert the entry"
        );
        let responses = queued_responses(&client);
        let last = responses
            .last()
            .expect("the client must be answered exactly once");
        assert_eq!(
            last.status,
            ResponseStatus::Failure as i32,
            "a timed-out replay must be reported as a failure, never as a success: {last:?}"
        );
        assert!(
            last.message.contains("timed out: true"),
            "the failure must name the deadline: {}",
            last.message
        );
    }

    /// The Pulsar connector acknowledges a batch that workers refused in part,
    /// and consumes again one that a worker did not answer for in time. It
    /// tells the two apart by the text of the answer: `was_loaded`
    /// (`crates/connectors/pulsar/src/svc/messaging/connector.rs`).
    #[test]
    fn a_replay_refused_by_workers_reads_as_the_pulsar_connector_expects() {
        let (mut hub, _dir) = create_test_hub();
        let (mut client, _peer) = test_client();
        let task = LoadStateTask {
            client_token: Some(client.token),
            author: None,
            gatherer: fan_out(
                &mut hub.server,
                vec![Fanout {
                    request_id: 1,
                    request: RequestType::AddHttpFrontend(frontend("refused.example.com", 8080)),
                    expected: 2,
                    ok: 0,
                    errors: 2,
                }],
            ),
            path: "/tmp/replayed.state".to_owned(),
        };
        Box::new(task).on_finish(&mut hub.server, &mut Some(&mut client), false);

        let responses = queued_responses(&client);
        let last = responses.last().expect("the client must be answered");
        assert_eq!(last.status, ResponseStatus::Failure as i32);
        assert!(
            last.message.starts_with("loading state: ")
                && last.message.contains("timed out: false"),
            "the connector would consume this batch forever: {}",
            last.message
        );
    }

    #[test]
    fn per_entry_attribution_reverts_only_the_rejected_entry() {
        let (mut hub, _dir) = create_test_hub();
        let listener = |port: u16| {
            RequestType::AddHttpListener(
                ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, port))
                    .to_http(None)
                    .expect("default HTTP listener config"),
            )
        };
        let rejected = listener(8081);
        let accepted = listener(8082);
        for request in [&rejected, &accepted] {
            hub.server
                .state
                .dispatch(&request.clone().into())
                .expect("ConfigState records the listener");
        }
        assert_eq!(hub.server.state.list_listeners().http_listeners.len(), 2);

        // Both entries are on the SAME task and the same fleet-wide tally
        // (3 ok, 3 errors): only the per-entry breakdown can tell them apart.
        let task = LoadStateTask {
            author: None,
            client_token: None,
            gatherer: fan_out(
                &mut hub.server,
                vec![
                    Fanout {
                        request_id: 1,
                        request: rejected,
                        expected: 3,
                        ok: 0,
                        errors: 3,
                    },
                    Fanout {
                        request_id: 2,
                        request: accepted,
                        expected: 3,
                        ok: 3,
                        errors: 0,
                    },
                ],
            ),
            path: "/tmp/replayed.state".to_owned(),
        };
        Box::new(task).on_finish(&mut hub.server, &mut None, false);

        let listeners = hub.server.state.list_listeners();
        assert_eq!(
            listeners.http_listeners.len(),
            1,
            "exactly the unanimously rejected listener must be reverted"
        );
        assert!(
            listeners.http_listeners.contains_key("127.0.0.1:8082"),
            "the accepted listener must survive: {:?}",
            listeners.http_listeners.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_static_config_reload_reverts_an_unacknowledged_entry_too() {
        let (mut hub, _dir) = create_test_hub();
        let rejected = RequestType::AddHttpsFrontend(frontend("rejected.example.com", 8443));
        hub.server
            .state
            .dispatch(&rejected.clone().into())
            .expect("ConfigState records the frontend");

        let task = LoadStaticConfigTask {
            client_token: None,
            reload: None,
            notify_ready: false,
            audit: None,
            frontends: Default::default(),
            gatherer: fan_out(
                &mut hub.server,
                vec![Fanout {
                    request_id: 0,
                    request: rejected,
                    expected: 2,
                    ok: 0,
                    errors: 2,
                }],
            ),
        };
        Box::new(task).on_finish(&mut hub.server, &mut None, false);

        assert_eq!(
            hub.server.state.count_frontends(),
            0,
            "the reload path must revert an entry no worker acknowledged, like the replay path"
        );
    }

    #[test]
    fn only_scatter_built_response_ids_are_attributed() {
        // `scatter_on` builds exactly `{worker_id}-{task_id}-{request_id}`.
        assert_eq!(parse_scatter_request_id("2-7-42"), Some((2, 7, 42)));
        // Every other producer on the same channel must parse to None rather
        // than be attributed to some entry: `launch_new_worker`'s initial
        // status probe, and anything with a name-shaped prefix.
        for foreign in [
            "INITIAL-STATUS-0",
            "AddHttpFrontend-2-7-42",
            "Status",
            "2-7",
            "2-7-42-1",
        ] {
            assert_eq!(
                parse_scatter_request_id(foreign),
                None,
                "an id that was not built by scatter_on must not be attributed: {foreign}"
            );
        }
    }

    #[test]
    fn per_entry_tallies_follow_the_scatter_request_ids() {
        use crate::command::tasks::Gatherer;
        use sozu_command_lib::proto::command::WorkerResponse;

        let (mut hub, _dir) = create_test_hub();
        let mut per_entry = PerEntryGatherer::default();
        let first = Request::from(RequestType::AddHttpFrontend(frontend(
            "a.example.com",
            8080,
        )));
        let second = Request::from(RequestType::AddHttpFrontend(frontend(
            "b.example.com",
            8080,
        )));
        per_entry.on_scatter(1, 2, &first);
        per_entry.on_scatter(2, 2, &second);

        let answer = |id: &str, status: ResponseStatus| WorkerResponse {
            id: id.to_owned(),
            status: status.into(),
            message: String::new(),
            content: None,
        };
        // Entry 1 rejected by both workers, entry 2 accepted by both.
        for (id, status) in [
            ("0-3-1", ResponseStatus::Failure),
            ("1-3-1", ResponseStatus::Failure),
            ("0-3-2", ResponseStatus::Ok),
            ("1-3-2", ResponseStatus::Ok),
        ] {
            per_entry.on_message(&mut hub.server, &mut None, 0, answer(id, status));
        }

        assert!(
            per_entry.has_finished(),
            "four answers for four expected responses must finish the task"
        );
        assert_eq!(
            (per_entry.entries[&1].ok, per_entry.entries[&1].errors),
            (0, 2)
        );
        assert_eq!(
            (per_entry.entries[&2].ok, per_entry.entries[&2].errors),
            (2, 0)
        );
        assert!(
            per_entry.entries[&1].rollback.is_some(),
            "an AddHttpFrontend entry must carry its inverse"
        );
    }

    #[test]
    fn a_bulk_replay_arms_a_bounded_deadline() {
        // `Timeout::None` is what hung `sozu state load`: the task ended only
        // when every expected worker answered, and an answer that never comes
        // (a killed worker, a request that could not be queued) never ended it.
        let small = bulk_replay_timeout(10, 0);
        let large = bulk_replay_timeout(10, 100_000);
        let (small, large) = match (small, large) {
            (Timeout::Custom(small), Timeout::Custom(large)) => (small, large),
            _ => panic!("a bulk replay must arm a bounded, custom deadline"),
        };
        assert_eq!(
            small,
            std::time::Duration::from_secs(10),
            "an empty replay gets exactly one worker_timeout of slack"
        );
        assert_eq!(
            large,
            std::time::Duration::from_secs(100),
            "a huge replay is capped at 10 x worker_timeout"
        );
        assert!(
            small < large,
            "the deadline must scale with the number of scattered entries"
        );
        // `Config::default()` leaves worker_timeout at 0; a zero deadline would
        // expire the task before any worker could answer.
        assert!(
            matches!(bulk_replay_timeout(0, 0), Timeout::Custom(d) if d >= std::time::Duration::from_secs(1)),
            "a zero worker_timeout must not produce a zero deadline"
        );
    }
}

#[cfg(test)]
mod path_confinement_tests {
    //! A path in `SaveState`, `LoadState` or `ReloadConfiguration` is opened by
    //! the main process, as root in the default deployment. With
    //! `command_socket_mode = "0660"` or wider, a client that was neither root
    //! nor the user Sōzu runs as used to pick that path freely: `state save
    //! -f /etc/ld.so.preload` after a `reload` carrying a `sticky_name` of its
    //! choice made it root.
    //!
    //! The rule itself is covered in `crates/bin/src/command/paths.rs`. These tests
    //! hold its wiring: `Server::handle_client_request` consults it before it
    //! touches the filesystem, for the peer the session was accepted from.
    //!
    //! TO SEE THIS RED: drop the `confine` call from
    //! `Server::handle_client_request` and dispatch `request_type` as it
    //! arrived. The stranger's file is then written, its configuration read
    //! and the file of another user loaded.
    use std::{fs::File, io::Write, path::Path};

    use sozu_command_lib::{
        proto::command::{
            Cluster, Request, Response, ResponseStatus, WorkerRequest, request::RequestType,
        },
        state::ClusterId,
    };

    use super::{
        READY_NOTIFICATIONS,
        load_state_rollback_tests::{create_test_hub, queued_responses, test_client},
    };
    use crate::command::{server::CommandHub, sessions::ClientSession};

    fn own_uid() -> u32 {
        nix::unistd::geteuid().as_raw()
    }

    /// A user that is neither root nor the one running the tests.
    fn stranger() -> u32 {
        if own_uid() == 30_033 { 30_034 } else { 30_033 }
    }

    fn add_cluster(cluster_id: &str) -> Request {
        RequestType::AddCluster(Cluster {
            cluster_id: cluster_id.to_owned(),
            ..Default::default()
        })
        .into()
    }

    /// A state file holding one `AddCluster`, framed as
    /// `ConfigState::write_requests_to_file` frames it.
    fn write_state_file(path: &Path, cluster_id: &str) {
        let message = WorkerRequest::new("SAVE-0".to_owned(), add_cluster(cluster_id));
        let mut file = File::create(path).expect("a state file");
        file.write_all(
            serde_json::to_string(&message)
                .expect("a serializable request")
                .as_bytes(),
        )
        .expect("write the entry");
        file.write_all(b"\n\0").expect("write the delimiter");
    }

    fn has_cluster(hub: &CommandHub, cluster_id: &str) -> bool {
        hub.server
            .state
            .clusters
            .contains_key(&ClusterId::from(cluster_id))
    }

    /// Send `request` as `uid` and return what the client was answered.
    fn send_as(
        hub: &mut CommandHub,
        uid: u32,
        request: RequestType,
    ) -> (ClientSession, Vec<Response>) {
        let (mut client, _peer) = test_client();
        client.identity.actor_uid = Some(uid);
        hub.server
            .handle_client_request(&mut client, request.into());
        let responses = queued_responses(&client);
        (client, responses)
    }

    fn refused(responses: &[Response]) -> bool {
        responses.len() == 1
            && responses[0].status == ResponseStatus::Failure as i32
            && responses[0].message.contains("refused")
    }

    fn ready_count() -> usize {
        READY_NOTIFICATIONS.with(|count| count.get())
    }

    #[test]
    fn a_stranger_does_not_choose_where_the_main_process_writes() {
        let (mut hub, dir) = create_test_hub();
        hub.server
            .state
            .dispatch(&add_cluster("alpha"))
            .expect("a cluster");
        let target = dir.path().join("chosen-by-the-client.json");
        let request = RequestType::SaveState(target.display().to_string());

        let ready = ready_count();
        let (_client, responses) = send_as(&mut hub, stranger(), request.clone());
        assert!(refused(&responses), "{responses:?}");
        assert!(
            !target.exists(),
            "the main process created a file a stranger chose"
        );
        assert_eq!(
            ready_count(),
            ready,
            "a refusal must not open a systemd reload window"
        );

        // The very same request from the user the main process runs as.
        let (_client, responses) = send_as(&mut hub, own_uid(), request);
        assert!(
            responses
                .iter()
                .any(|response| response.status == ResponseStatus::Ok as i32),
            "{responses:?}"
        );
        assert!(
            std::fs::read_to_string(&target)
                .expect("read the saved state")
                .contains("alpha")
        );
    }

    #[test]
    fn a_stranger_saves_into_the_configured_state_file() {
        let (mut hub, dir) = create_test_hub();
        hub.server
            .state
            .dispatch(&add_cluster("alpha"))
            .expect("a cluster");
        let configured = dir.path().join("state.json");
        File::create(&configured).expect("the configured state file");
        hub.server.config.saved_state = Some(configured.display().to_string());

        // Named through another spelling: what is opened is the configured path.
        let spelt = dir.path().join(".").join("state.json");
        let (_client, responses) = send_as(
            &mut hub,
            stranger(),
            RequestType::SaveState(spelt.display().to_string()),
        );
        assert!(
            responses.iter().any(|response| {
                response.status == ResponseStatus::Ok as i32
                    && response.message.contains(&configured.display().to_string())
            }),
            "{responses:?}"
        );
        assert!(
            std::fs::read_to_string(&configured)
                .expect("read the saved state")
                .contains("alpha")
        );
    }

    #[test]
    fn a_stranger_does_not_make_the_main_process_read_the_file_of_another_user() {
        let (mut hub, dir) = create_test_hub();
        let state = dir.path().join("not-yours.json");
        write_state_file(&state, "smuggled");
        let request = RequestType::LoadState(state.display().to_string());

        let ready = ready_count();
        let (_client, responses) = send_as(&mut hub, stranger(), request.clone());
        assert!(refused(&responses), "{responses:?}");
        assert!(
            !has_cluster(&hub, "smuggled"),
            "the main process loaded, for a stranger, a file the stranger does not own"
        );
        assert_eq!(ready_count(), ready);

        // Its owner loads it: as root the file is given to the stranger first,
        // which then reads it through the descriptor `confine` opened.
        let owner = if nix::unistd::geteuid().is_root() {
            nix::unistd::chown(&state, Some(nix::unistd::Uid::from_raw(stranger())), None)
                .expect("root can give a file away");
            stranger()
        } else {
            own_uid()
        };
        let (_client, responses) = send_as(&mut hub, owner, request);
        assert!(!refused(&responses), "{responses:?}");
        assert!(
            has_cluster(&hub, "smuggled"),
            "the owner of a state file must still load it: {responses:?}"
        );
    }

    #[test]
    fn a_stranger_does_not_choose_the_configuration_the_main_process_reads() {
        let (mut hub, dir) = create_test_hub();
        let chosen = dir.path().join("chosen-by-the-client.toml");
        std::fs::write(
            &chosen,
            format!(
                r#"
                command_socket = "{socket}"
                worker_count   = 1

                [clusters.smuggled]
                protocol  = "http"
                frontends = []
                backends  = []
                "#,
                socket = dir.path().join("test.sock").display()
            ),
        )
        .expect("write the configuration");
        let request = RequestType::ReloadConfiguration(chosen.display().to_string());

        let ready = ready_count();
        let (_client, responses) = send_as(&mut hub, stranger(), request.clone());
        assert!(refused(&responses), "{responses:?}");
        assert!(!has_cluster(&hub, "smuggled"));
        assert_eq!(ready_count(), ready);

        // Read for the user the main process runs as, as before.
        let (_client, responses) = send_as(&mut hub, own_uid(), request);
        assert!(!refused(&responses), "{responses:?}");
        assert!(
            has_cluster(&hub, "smuggled"),
            "the reload of a privileged peer must still be applied: {responses:?}"
        );
    }
}

#[cfg(test)]
mod status_tests {
    //! sozu#1672: `sozu status` must report the lifecycle state the main
    //! process knows, not RUNNING for a worker that is draining.
    //!
    //! `status` snapshots every worker with `querying_info`, which keeps
    //! `Stopping` and `Stopped` and turns `Running` into the `NotAnswering`
    //! placeholder the probe then resolves. A `Stopping` worker is still
    //! probed — it is draining its in-flight sessions and answers — and
    //! `StatusTask::on_finish` used to overwrite every answered entry, so a
    //! worker left draining by `upgrade --worker` showed RUNNING while
    //! `worker list` showed STOPPING.
    //!
    //! To SEE THIS RED (regression proof), drop the `NotAnswering` guard in
    //! `StatusTask::on_finish` so every answer overwrites the snapshot again:
    //! the draining worker comes back `Running`.
    use std::collections::HashMap;

    use sozu_command_lib::proto::command::{
        ResponseStatus, RunState, WorkerInfo, WorkerResponse, response_content::ContentType,
    };

    use super::{
        StatusTask,
        load_state_rollback_tests::{create_test_hub, queued_responses, test_client},
    };
    use crate::command::tasks::{DefaultGatherer, GatheringTask};

    fn info(id: u32, run_state: RunState) -> (u32, WorkerInfo) {
        (
            id,
            WorkerInfo {
                id,
                pid: 1000 + id as i32,
                run_state: run_state as i32,
            },
        )
    }

    fn answer(id: u32, status: ResponseStatus) -> (u32, WorkerResponse) {
        (
            id,
            WorkerResponse {
                id: format!("{id}-0-0"),
                status: status as i32,
                message: String::new(),
                content: None,
            },
        )
    }

    #[test]
    fn status_keeps_the_lifecycle_state_of_a_draining_or_stopped_worker() {
        let (mut hub, _dir) = create_test_hub();
        let (mut client, _peer) = test_client();

        // The snapshot `status` takes: worker 0 drains after `upgrade --worker`,
        // worker 1 runs (placeholder `NotAnswering`), worker 2 runs but its
        // probe fails, worker 3 has exited and is never probed.
        let task = StatusTask {
            client_token: client.token,
            gatherer: DefaultGatherer {
                responses: vec![
                    answer(0, ResponseStatus::Ok),
                    answer(1, ResponseStatus::Ok),
                    answer(2, ResponseStatus::Failure),
                ],
                ..Default::default()
            },
            worker_infos: HashMap::from([
                info(0, RunState::Stopping),
                info(1, RunState::NotAnswering),
                info(2, RunState::NotAnswering),
                info(3, RunState::Stopped),
            ]),
        };
        Box::new(task).on_finish(&mut hub.server, &mut Some(&mut client), false);

        let responses = queued_responses(&client);
        let last = responses
            .last()
            .expect("the client must be answered exactly once");
        assert_eq!(last.status, ResponseStatus::Ok as i32, "{last:?}");
        let Some(ContentType::Workers(workers)) = last
            .content
            .as_ref()
            .and_then(|content| content.content_type.clone())
        else {
            panic!("status must answer with the worker list: {last:?}");
        };
        let mut states: Vec<(u32, RunState)> = workers
            .vec
            .iter()
            .map(|worker| {
                (
                    worker.id,
                    RunState::try_from(worker.run_state).expect("a known run state"),
                )
            })
            .collect();
        states.sort_by_key(|(id, _)| *id);
        assert_eq!(
            states,
            vec![
                (0, RunState::Stopping),
                (1, RunState::Running),
                (2, RunState::NotAnswering),
                (3, RunState::Stopped),
            ],
            "a draining worker must stay Stopping and an exited one Stopped; \
             only the probed running workers resolve to Running or NotAnswering"
        );
    }
}

#[cfg(test)]
mod refused_verb_tests {
    use sozu_command_lib::proto::command::{
        ListenerHandoff, Request, ResponseStatus, ReturnListenSockets, request::RequestType,
    };

    use super::load_state_rollback_tests::{create_test_hub, queued_responses, test_client};

    /// A client that gets no answer waits until it gives up. An order that no
    /// client may give is therefore refused, and so is one that a later version of
    /// Sōzu brings, which decodes to an empty request here.
    ///
    /// TO SEE THIS RED: drop one `finish_failure` from
    /// `Server::handle_client_request`.
    #[test]
    fn an_order_that_no_client_may_give_is_refused() {
        for request_type in [
            None,
            Some(RequestType::LaunchWorker("one more".to_owned())),
            Some(RequestType::ReturnListenSockets(ReturnListenSockets {})),
            Some(RequestType::ListenerHandoff(ListenerHandoff::default())),
        ] {
            let (mut hub, _dir) = create_test_hub();
            let (mut client, _peer) = test_client();
            let request = Request { request_type };
            hub.server
                .handle_client_request(&mut client, request.clone());

            let answers = queued_responses(&client);
            assert_eq!(answers.len(), 1, "{request:?}");
            assert_eq!(
                answers[0].status,
                ResponseStatus::Failure as i32,
                "{request:?}"
            );
            assert_eq!(hub.live_task_count(), 0, "{request:?}");
        }
    }
}

#[cfg(test)]
mod health_check_tls_tests {
    use sozu_command_lib::proto::command::{
        BackendTlsConfig, BackendTlsVerification, Cluster, HealthCheckConfig, HealthCheckMode,
        SetHealthCheck, request::RequestType, response_content::ContentType,
    };

    use super::{
        RequestOrigin, TlsClientError, judge_tls_client,
        load_state_rollback_tests::create_test_hub, system_roots, validate_request,
        validate_tls_client,
    };

    const AUTHORITY: &str = include_str!("../../../lib/assets/mtls/ca-cert.pem");
    /// It parses, and `rustls` cannot trust it: `mtls/ca-cert.pem`, whose signature names
    /// another algorithm (its last OID) than the one inside what it signs.
    const ODD_AUTHORITY: &str =
        include_str!("../../../lib/assets/tests/certificate-two-signature-algorithms.pem");

    fn trusting(authority: &str) -> HealthCheckConfig {
        HealthCheckConfig {
            uri: "/health".to_owned(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            mode: HealthCheckMode::Https as i32,
            tls: Some(BackendTlsConfig {
                server_name: Some("app.internal".to_owned()),
                verification: Some(BackendTlsVerification::CaCertificates as i32),
                ca_certificates: vec![authority.to_owned()],
            }),
            ..Default::default()
        }
    }

    fn cluster(health_check: HealthCheckConfig) -> Cluster {
        Cluster {
            cluster_id: "app".to_owned(),
            health_check: Some(health_check),
            ..Default::default()
        }
    }

    /// A check that no worker could probe with never reaches one, whichever order
    /// brings it, live or saved.
    ///
    /// TO SEE THIS RED: leave `validate_tls_client` out of `validate_health_check_request`.
    #[test]
    fn a_tls_client_that_no_worker_can_build_is_refused() {
        use sozu_command_lib::config::validate_health_check_config;
        assert_eq!(
            validate_health_check_config(&trusting(ODD_AUTHORITY)),
            Ok(())
        );
        for (authority, is_usable) in [(AUTHORITY, true), (ODD_AUTHORITY, false)] {
            let set = SetHealthCheck {
                cluster_id: "app".to_owned(),
                config: trusting(authority),
            };
            for order in [
                RequestType::SetHealthCheck(set),
                RequestType::AddCluster(cluster(trusting(authority))),
            ] {
                for origin in [RequestOrigin::Authored, RequestOrigin::Replayed] {
                    let verdict = validate_request(&order, origin);
                    assert_eq!(verdict.is_ok(), is_usable, "{origin:?} {verdict:?}");
                    assert!(!format!("{verdict:?}").contains("BEGIN"));
                }
            }
        }
        let time = sozu_lib::clock::tls_time();
        let untouched = || unreachable!("a check without TLS needs no root");
        assert!(validate_tls_client(&HealthCheckConfig::default(), time, untouched).is_ok());

        // A client that leaves `verification` out relies on the roots of the system.
        let mut unsaid = trusting(AUTHORITY);
        let tls = unsaid.tls.as_mut().unwrap();
        tls.verification = None;
        tls.ca_certificates.clear();
        let order = RequestType::AddCluster(cluster(unsaid.to_owned()));
        assert_eq!(validate_request(&order, RequestOrigin::Authored), Ok(()));
        let order = RequestType::SetHealthCheck(SetHealthCheck {
            cluster_id: "app".to_owned(),
            config: unsaid,
        });
        assert_eq!(validate_request(&order, RequestOrigin::Replayed), Ok(()));
        // The machine that runs this test may have none.
        let verdict = validate_request(&order, RequestOrigin::Authored);
        assert_eq!(verdict.is_ok(), !system_roots::shared().is_empty());
    }

    /// Without a root on the system, only an order that would do nothing is refused.
    /// `crates/bin/tests/system_roots_e2e.rs` has the orders themselves.
    ///
    /// TO SEE THIS RED: leave the first arm of `judge_tls_client` out, or its guard.
    #[test]
    fn a_system_without_roots_refuses_a_health_check_and_not_a_cluster() {
        let rootless = Err(TlsClientError::NoSystemRoots);
        assert_eq!(judge_tls_client("app", rootless, false), Ok(()));
        let reason = judge_tls_client("app", rootless, true).unwrap_err();
        assert!(reason.contains("which has none"), "{reason}");
        for needs_roots in [false, true] {
            assert_eq!(judge_tls_client("app", Ok(()), needs_roots), Ok(()));
            let broken = Err(TlsClientError::TrustAnchor);
            assert!(judge_tls_client("app", broken, needs_roots).is_err());
        }
    }

    /// `sozu cluster h2` and `sozu cluster connection-attempts` ask for a cluster,
    /// change one field and send it back: the health check goes through whole.
    ///
    /// TO SEE THIS RED: answer with `ConfigState::cluster_state` in `query_main`.
    #[test]
    fn a_cluster_read_back_from_the_main_process_can_be_sent_again() {
        let (mut hub, _directory) = create_test_hub();
        let order = RequestType::AddCluster(cluster(trusting(AUTHORITY)));
        hub.server.state.dispatch(&order.into()).expect("a cluster");
        let answer = hub
            .server
            .query_main(RequestType::QueryClusterById("app".to_owned()));
        let Some(ContentType::Clusters(mut clusters)) = answer.expect("an answer").content_type
        else {
            panic!("the main process answers with clusters");
        };
        let read = clusters.vec.remove(0).configuration.expect("a cluster");
        assert_eq!(read, hub.server.state.clusters["app"]);
        let changed = RequestType::AddCluster(Cluster {
            http2: Some(true),
            ..read
        });
        assert_eq!(validate_request(&changed, RequestOrigin::Authored), Ok(()));
        let sent = hub.server.state.dispatch(&changed.into());
        sent.expect("the same cluster, but for one field");
    }
}

#[cfg(test)]
mod listed_key_tests {
    use sozu_command_lib::{
        config::ListenerBuilder,
        proto::command::{
            AddCertificate, CertificateAndKey, ListListeners, QueryCertificatesFilters,
            ReplaceCertificate, ResponseStatus, SocketAddress, request::RequestType,
        },
    };

    use super::load_state_rollback_tests::{create_test_hub, queued_responses, test_client_of};

    const CERTIFICATE: &str = include_str!("../../../lib/assets/tests/certificate-1y.pem");
    const KEY: &str = include_str!("../../../lib/assets/tests/key-1y.pem");

    /// A list tells what Sōzu serves. The private key that it serves it with is only for
    /// a client that could read it by itself: root, and the user Sōzu runs as. Any other
    /// one that the command socket admits, and one whose user is not known, learns that
    /// there is a key.
    ///
    /// TO SEE THIS RED: in `ClientSession::send` (`crates/bin/src/command/sessions.rs`),
    /// do not call `hide_private_keys`.
    #[test]
    fn a_private_key_is_only_for_root_and_the_user_of_sozu() {
        let (mut hub, _dir) = create_test_hub();
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let mut listener = ListenerBuilder::new_https(address).to_tls(None).unwrap();
        listener.certificate = Some(CERTIFICATE.to_owned());
        listener.key = Some(KEY.to_owned());
        let certificate = AddCertificate {
            address,
            certificate: CertificateAndKey {
                certificate: CERTIFICATE.to_owned(),
                key: KEY.to_owned(),
                names: vec!["www.example.com".to_owned()],
                ..Default::default()
            },
            expired_at: None,
        };
        for order in [
            RequestType::AddHttpsListener(listener),
            RequestType::AddCertificate(certificate),
        ] {
            hub.server
                .state
                .dispatch(&order.into())
                .expect("a valid order");
        }

        let own = nix::unistd::geteuid().as_raw();
        let clients = [
            (Some(own), true),
            (Some(0), true),
            (Some(own + 1), false),
            (None, false),
        ];
        let of_domain = QueryCertificatesFilters {
            domain: Some("www.example.com".to_owned()),
            fingerprint: None,
        };
        for order in [
            RequestType::ListListeners(ListListeners {}),
            RequestType::QueryCertificatesFromTheState(QueryCertificatesFilters::default()),
            RequestType::QueryCertificatesFromTheState(of_domain),
        ] {
            for (uid, may_read) in clients {
                let (mut client, _peer) = test_client_of(uid);
                hub.server
                    .handle_client_request(&mut client, order.to_owned().into());

                let answers = queued_responses(&client);
                assert_eq!(answers.len(), 1, "{order:?} of {uid:?}");
                assert_eq!(answers[0].status(), ResponseStatus::Ok);
                let answer = serde_json::to_string(&answers[0]).expect("the answer");
                assert_eq!(
                    answer.matches("BEGIN PRIVATE KEY").count(),
                    usize::from(may_read),
                    "{order:?} of {uid:?}"
                );
                assert_eq!(
                    answer.matches(r#""key":"[redacted]""#).count(),
                    usize::from(!may_read),
                    "{order:?} of {uid:?}"
                );
                assert!(answer.contains("BEGIN CERTIFICATE"), "{order:?} of {uid:?}");
            }
        }
    }
    /// The order that the main process records and sends to the workers holds no private
    /// key in a chain, nor in a certificate, whoever sent it.
    ///
    /// TO SEE THIS RED: remove an arm of `keep_certificates`
    /// (`crates/bin/src/command/requests.rs`).
    #[test]
    fn a_private_key_in_a_chain_is_not_sent_to_the_workers() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let combined = format!("{KEY}{CERTIFICATE}");
        let certificate = CertificateAndKey {
            certificate: combined.to_owned(),
            certificate_chain: vec![combined.to_owned()],
            ..Default::default()
        };
        let mut listener = ListenerBuilder::new_https(address)
            .to_tls(None)
            .expect("a listener");
        listener.certificate = Some(combined.to_owned());
        listener.certificate_chain = vec![combined];
        for mut order in [
            RequestType::AddCertificate(AddCertificate {
                address,
                certificate: certificate.to_owned(),
                expired_at: None,
            }),
            RequestType::ReplaceCertificate(ReplaceCertificate {
                address,
                new_certificate: certificate,
                old_fingerprint: String::new(),
                new_expired_at: None,
            }),
            RequestType::AddHttpsListener(listener.to_owned()),
            RequestType::AddHttpsListenerWithClientAuth(listener),
        ] {
            super::keep_certificates(&mut order);
            let sent = serde_json::to_string(&order).expect("the order");
            assert!(!sent.contains("PRIVATE KEY"), "{order:?}");
            assert_eq!(sent.matches("BEGIN CERTIFICATE").count(), 2, "{order:?}");
        }
    }

    /// A private key alone where a certificate belongs is held, shown and saved nowhere.
    /// A certificate is refused, as it was, also with `names`, which spare the main process
    /// from reading it. A listener is added all the same, as it was: it does not serve
    /// this field by itself.
    ///
    /// TO SEE THIS RED: in `keep_certificates` (`crates/command/src/certificate.rs`), change
    /// the certificate only when some of it is left.
    #[test]
    fn a_private_key_alone_is_not_taken_for_a_certificate() {
        let (mut hub, _dir) = create_test_hub();
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let mut listener = ListenerBuilder::new_https(address)
            .to_tls(None)
            .expect("a listener");
        listener.certificate = Some(KEY.to_owned());
        let certificate = AddCertificate {
            address,
            certificate: CertificateAndKey {
                certificate: KEY.to_owned(),
                key: KEY.to_owned(),
                names: vec!["www.example.com".to_owned()],
                ..Default::default()
            },
            expired_at: None,
        };
        for (order, status) in [
            (RequestType::AddHttpsListener(listener), None),
            (
                RequestType::AddCertificate(certificate),
                Some(ResponseStatus::Failure),
            ),
        ] {
            let (mut client, _peer) = test_client_of(Some(0));
            hub.server.handle_client_request(&mut client, order.into());
            let answers = queued_responses(&client);
            let answer = serde_json::to_string(&answers).expect("the answers");
            assert!(!answer.contains("PRIVATE KEY"), "{answer}");
            if let Some(status) = status {
                assert_eq!(answers.last().expect("an answer").status(), status);
            }
        }
        let state = &hub.server.state;
        assert_eq!(state.list_listeners().https_listeners.len(), 1);
        assert!(state.get_certificates(Default::default()).is_empty());
        let held = serde_json::to_string(state).expect("the state");
        assert!(!held.contains("PRIVATE KEY"), "{held}");
    }
}

#[cfg(test)]
mod certificate_domain_filter_tests {
    //! sozu#1383: `sozu certificate list --domain <host>` reads as "which
    //! certificate would Sōzu present for this host?", but
    //! `ConfigState::get_certificates` answered it with `Vec::contains` — exact
    //! SAN equality — while the serving path resolves it through
    //! `CertificateResolver::domain_lookup`, a `TrieNode` lookup. The two
    //! disagree for every certificate not bound by an exact name, so a
    //! `*.example.com` certificate was invisible to a query for
    //! `foo.example.com` that TLS handshakes were succeeding on.
    //!
    //! To SEE THESE RED, restore the pre-fix behaviour by replacing the body of
    //! [`super::certificates_serving_domain`] with the delegation it displaced:
    //!
    //! ```ignore
    //! state.get_certificates(QueryCertificatesFilters {
    //!     domain: Some(domain.to_owned()),
    //!     fingerprint: None,
    //! })
    //! ```
    //!
    //! These tests then fail:
    //! `a_wildcard_certificate_answers_a_query_for_a_covered_host`,
    //! `every_listener_answers_with_its_own_certificate`,
    //! `the_query_and_the_stored_names_are_ascii_folded`,
    //! `one_listener_answers_with_exactly_one_certificate` each report an empty
    //! answer, which is sozu#1383 as filed, and
    //! `a_name_the_resolver_would_refuse_is_skipped_rather_than_indexed`
    //! answers for a name no handshake can reach, because exact equality does
    //! not care what the trie can host.
    //! `a_wildcard_certificate_stays_fail_closed_outside_the_hosts_it_serves` and
    //! `an_exact_name_still_answers_and_an_unrelated_host_still_does_not` stay
    //! green under that mutation: they guard the fix from over-reaching, not the
    //! bug.
    //!
    //! The worker-side half of the same question is already correct and is
    //! pinned in `crates/proto/src/https.rs`
    //! (`query_certificate_for_domain_answers_any_spelling_of_the_name`).

    use std::{
        collections::{BTreeMap, HashMap},
        net::SocketAddr,
    };

    use sozu_command_lib::{
        certificate::Fingerprint,
        proto::command::{
            AddCertificate, CertificateAndKey, QueryCertificatesFilters, SocketAddress,
            request::RequestType,
        },
        state::ConfigState,
    };

    use super::{MAX_HOSTNAME_LENGTH, certificates_by_address, certificates_serving_domain};

    /// One certificate in a fixture: its one-byte fingerprint and its names.
    type TestCertificate<'a> = (u8, &'a [&'a str]);
    /// One HTTPS listener in a fixture: its address and the certificates on it.
    type TestListener<'a> = (&'a str, &'a [TestCertificate<'a>]);

    fn certificate(names: &[&str]) -> CertificateAndKey {
        CertificateAndKey {
            names: names.iter().map(|name| (*name).to_owned()).collect(),
            ..Default::default()
        }
    }

    /// `ConfigState::add_certificate` stores the `CertificateAndKey` verbatim
    /// once `apply_overriding_names` has resolved its `names`, and — unlike
    /// `CertifiedKeyWrapper::try_from` — does not ASCII-lowercase them.
    /// Populating the public `certificates` map directly keeps these tests on
    /// the filter under test rather than on PEM parsing, and preserves that
    /// unfolded spelling.
    ///
    /// Each entry is `(listener address, [(fingerprint byte, names)])`; a
    /// one-byte fingerprint renders as its own hex, so `0xaa` keys the answer
    /// under `"aa"`.
    fn state_with(listeners: &[TestListener<'_>]) -> ConfigState {
        let mut state = ConfigState::new();
        for (address, entries) in listeners {
            let address: SocketAddr = address.parse().expect("test listener address must parse");
            let certificates: HashMap<Fingerprint, CertificateAndKey> = entries
                .iter()
                .map(|(tag, names)| {
                    let mut certificate = certificate(names);
                    certificate.certificate =
                        include_str!("../../../lib/assets/tests/certificate-1y.pem").to_owned();
                    (Fingerprint(vec![*tag]), certificate)
                })
                .collect();
            state.certificates.insert(address, certificates);
        }
        state
    }

    fn fingerprints_for(state: &ConfigState, domain: &str) -> Vec<String> {
        certificates_serving_domain(state, domain)
            .into_keys()
            .collect()
    }

    #[test]
    fn a_wildcard_certificate_answers_a_query_for_a_covered_host() {
        let state = state_with(&[("127.0.0.1:8443", &[(0xaa, &["*.example.com"])])]);

        assert_eq!(
            fingerprints_for(&state, "foo.example.com"),
            vec!["aa".to_owned()],
            "the *.example.com certificate serves foo.example.com, so the query must report it"
        );
    }

    #[test]
    fn a_wildcard_certificate_stays_fail_closed_outside_the_hosts_it_serves() {
        let state = state_with(&[("127.0.0.1:8443", &[(0xaa, &["*.example.com"])])]);

        // `*` is a single-label wildcard and does not cover the apex — the same
        // boundaries `keep_resolving_with_wildcard` (`crates/proto/src/tls.rs`) asserts
        // against the resolver's own trie.
        for host in [
            "deep.foo.example.com",
            "example.com",
            "example.org",
            "fooexample.com",
        ] {
            assert!(
                fingerprints_for(&state, host).is_empty(),
                "*.example.com must not answer for {host}"
            );
        }
    }

    #[test]
    fn an_exact_name_still_answers_and_an_unrelated_host_still_does_not() {
        let state = state_with(&[(
            "127.0.0.1:8443",
            &[(0xaa, &["lolcatho.st", "www.lolcatho.st"])],
        )]);

        for host in ["lolcatho.st", "www.lolcatho.st"] {
            assert_eq!(
                fingerprints_for(&state, host),
                vec!["aa".to_owned()],
                "an exactly-named certificate must keep answering for {host}"
            );
        }
        assert!(
            fingerprints_for(&state, "other.st").is_empty(),
            "resolving through the trie must not make an unrelated host match"
        );
    }

    /// What `sozu top` shows on its CERTS pane: `certs` alone gives one entry
    /// for a certificate loaded on two listeners, and no address.
    #[test]
    fn the_answer_gives_each_name_on_each_listener() {
        let state = state_with(&[
            (
                "127.0.0.1:9443",
                &[(0xaa, &["www.example.com", "example.com"])],
            ),
            (
                "127.0.0.1:8443",
                &[
                    (0xaa, &["www.example.com", "example.com"]),
                    (0xbb, &["*.example.org"]),
                    (0xcc, &[]),
                ],
            ),
        ]);
        let rows = |certs: &BTreeMap<String, CertificateAndKey>| -> Vec<String> {
            certificates_by_address(&state, certs)
                .into_iter()
                .flat_map(|listener| {
                    let address = SocketAddr::from(listener.address);
                    listener
                        .certificate_summaries
                        .into_iter()
                        .map(move |row| format!("{address} {} {}", row.domain, row.fingerprint))
                })
                .collect()
        };

        assert_eq!(
            rows(&state.get_certificates(QueryCertificatesFilters::default())),
            [
                "127.0.0.1:8443 *.example.org bb",
                "127.0.0.1:8443 <unknown> cc",
                "127.0.0.1:8443 example.com aa",
                "127.0.0.1:8443 www.example.com aa",
                "127.0.0.1:9443 example.com aa",
                "127.0.0.1:9443 www.example.com aa",
            ]
        );
        // The filters of the query hold for this part of the answer too.
        assert_eq!(
            rows(&certificates_serving_domain(&state, "sub.example.org")),
            ["127.0.0.1:8443 *.example.org bb"]
        );
        assert!(rows(&certificates_serving_domain(&state, "example.net")).is_empty());
    }

    #[test]
    fn every_listener_answers_with_its_own_certificate() {
        let state = state_with(&[
            ("127.0.0.1:8443", &[(0xaa, &["*.example.com"])]),
            ("127.0.0.1:9443", &[(0xbb, &["*.example.com"])]),
        ]);

        assert_eq!(
            fingerprints_for(&state, "foo.example.com"),
            vec!["aa".to_owned(), "bb".to_owned()],
            "each listener owns its own resolver: a single shared trie keeps the incumbent on a \
             name collision and would drop one of these two certificates"
        );
    }

    #[test]
    fn the_query_and_the_stored_names_are_ascii_folded() {
        let state = state_with(&[("127.0.0.1:8443", &[(0xaa, &["*.Example.COM"])])]);

        for query in ["FOO.example.com", "foo.example.com", "Foo.Example.Com"] {
            assert_eq!(
                fingerprints_for(&state, query),
                vec!["aa".to_owned()],
                "the resolver lowercases certificate names and ConfigState does not, so both \
                 sides are folded here: {query} must find *.Example.COM"
            );
        }
    }

    #[test]
    fn one_listener_answers_with_exactly_one_certificate() {
        // A trie lookup resolves to one entry, so a listener carrying the same
        // name on two certificates answers with one of them — where the
        // exact-equality filter answered with both. This legacy-shaped fixture
        // has no certificate sidecar, so the deterministic fingerprint
        // fallback supplies its otherwise-unrecoverable historical order.
        for _ in 0..16 {
            let state = state_with(&[(
                "127.0.0.1:8443",
                &[(0x01, &["*.example.com"]), (0x02, &["*.example.com"])],
            )]);

            assert_eq!(
                fingerprints_for(&state, "foo.example.com"),
                vec!["02".to_owned()],
                "a name carried twice on one listener must resolve to one reproducible answer"
            );
        }
    }

    #[test]
    fn the_query_uses_the_same_expiration_winner_as_workers() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let certificate_a = CertificateAndKey {
            certificate: include_str!("../../../lib/assets/tests/certificate-1y.pem").to_owned(),
            key: include_str!("../../../lib/assets/tests/key-1y.pem").to_owned(),
            names: vec!["*.example.com".to_owned()],
            ..Default::default()
        };
        let certificate_b = CertificateAndKey {
            certificate: include_str!("../../../lib/assets/tests/certificate-2y.pem").to_owned(),
            key: include_str!("../../../lib/assets/tests/key-2y.pem").to_owned(),
            names: vec!["*.example.com".to_owned()],
            ..Default::default()
        };
        let winner = certificate_b
            .fingerprint()
            .expect("winner fingerprint")
            .to_string();
        let mut state = ConfigState::new();
        for (certificate, expired_at) in [
            (certificate_a, Some(2_100_000_000)),
            (certificate_b, Some(2_200_000_000)),
        ] {
            state
                .dispatch(
                    &RequestType::AddCertificate(AddCertificate {
                        address,
                        certificate,
                        expired_at,
                    })
                    .into(),
                )
                .expect("certificate accepted by main state");
        }

        assert_eq!(
            fingerprints_for(&state, "foo.example.com"),
            vec![winner],
            "main must report the certificate workers select by effective expiration"
        );
    }

    #[test]
    fn an_expiration_override_does_not_make_malformed_material_servable() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let certificate = CertificateAndKey {
            certificate: include_str!("../../../lib/assets/tests/certificate-1y.pem").to_owned(),
            key: include_str!("../../../lib/assets/tests/key-1y.pem").to_owned(),
            names: vec!["*.example.com".to_owned()],
            ..Default::default()
        };
        let fingerprint = certificate.fingerprint().expect("valid fingerprint");
        let mut state = ConfigState::new();
        state
            .dispatch(
                &RequestType::AddCertificate(AddCertificate {
                    address,
                    certificate,
                    expired_at: Some(2_200_000_000),
                })
                .into(),
            )
            .expect("valid certificate accepted before legacy corruption");
        state
            .certificates
            .get_mut(&SocketAddr::from(address))
            .and_then(|certificates| certificates.get_mut(&fingerprint))
            .expect("stored certificate")
            .certificate = "not a PEM certificate".to_owned();

        assert!(
            fingerprints_for(&state, "foo.example.com").is_empty(),
            "an override cannot bypass the PEM/X.509 validation workers require"
        );
    }

    #[test]
    fn a_name_the_resolver_would_refuse_is_skipped_rather_than_indexed() {
        // `CertificateResolver::add_certificate` refuses a name longer than
        // `MAX_HOSTNAME_LENGTH` because the trie recurses once per label.
        // `ConfigState` enforces no such bound, so a saved state file can carry
        // one; it must not be indexed here either, while the certificate's
        // other names keep answering.
        let too_long = format!("{}.example.com", "x".repeat(MAX_HOSTNAME_LENGTH));
        let state = state_with(&[(
            "127.0.0.1:8443",
            &[(0xaa, &[too_long.as_str(), "ok.example.com"])],
        )]);

        assert!(
            fingerprints_for(&state, &too_long).is_empty(),
            "a name past MAX_HOSTNAME_LENGTH reaches no handshake and must reach no query either"
        );
        assert_eq!(
            fingerprints_for(&state, "ok.example.com"),
            vec!["aa".to_owned()],
            "skipping one unhostable name must not hide the certificate's other names"
        );
    }
}

#[cfg(test)]
mod upgrade_task_snapshot_tests {
    use super::*;
    use crate::command::tasks::{TaskRestoreTiming, TaskSnapshotTiming};

    #[test]
    fn all_request_task_variants_round_trip_without_replaying_entrypoints() {
        let now = Instant::now();
        let timing = TaskSnapshotTiming { now };
        let started_at = now
            .checked_sub(Duration::from_secs(7))
            .expect("test clock supports seven seconds of history");
        let (audit_verb, audit_counter) = audit_verb!("cluster_added");
        let (inline_verb, inline_counter) = audit_verb!("metric_detail_changed");
        let metric_detail_audit = MetricDetailAuditFields {
            target: "metric_detail:cluster".to_owned(),
            lease_id: "upgrade-snapshot-test".to_owned(),
            reason: Some("round trip".to_owned()),
        };

        let tasks: Vec<(&str, Box<dyn GatheringTask>)> = vec![
            (
                "QueryClustersTask",
                Box::new(QueryClustersTask {
                    client_token: Token(11),
                    gatherer: DefaultGatherer {
                        ok: 1,
                        errors: 2,
                        responses: Vec::new(),
                        expected_responses: 4,
                        silent: Vec::new(),
                    },
                    main_process_response: Some(ResponseContent::default()),
                }),
            ),
            (
                "LoadStaticConfigTask",
                Box::new(LoadStaticConfigTask {
                    gatherer: PerEntryGatherer::default(),
                    client_token: Some(Token(12)),
                    audit: None,
                    frontends: Default::default(),
                    reload: None,
                    notify_ready: false,
                }),
            ),
            (
                "WorkerTask",
                Box::new(WorkerTask {
                    author: None,
                    client_token: Token(13),
                    gatherer: DefaultGatherer::default(),
                    started_at,
                    audit: Some(AuditEntry {
                        kind: Some(EventKind::ClusterAdded),
                        verb: audit_verb,
                        counter: audit_counter,
                        cluster_id: Some("cluster-a".to_owned()),
                        backend_id: None,
                        address: None,
                        target: "cluster:cluster-a".to_owned(),
                        extras: AuditExtras::default(),
                    }),
                    inline_audit: None,
                    metric_detail_audit: None,
                    clear_master_metrics_on_finish: false,
                    rollback: Some(Request::default()),
                    rollback_ticket: None,
                    runtime_only: false,
                }),
            ),
            (
                "SetMetricDetailTask",
                Box::new(SetMetricDetailTask {
                    author: None,
                    client_token: Token(14),
                    gatherer: DefaultGatherer::default(),
                    started_at,
                    master_configured: MetricDetail::DetailCluster,
                    master_previous_effective: MetricDetail::DetailFrontend,
                    inline_audit: InlineAuditTarget {
                        kind: EventKind::MetricDetailChanged,
                        verb: inline_verb,
                        counter: inline_counter,
                        target: "metric_detail:cluster".to_owned(),
                    },
                    metric_detail_audit: metric_detail_audit.clone(),
                }),
            ),
            (
                "QueryMetricsTask",
                Box::new(QueryMetricsTask {
                    client_token: Token(15),
                    gatherer: DefaultGatherer::default(),
                    options: QueryMetricsOptions::default(),
                    main_process_metrics: Some(BTreeMap::new()),
                }),
            ),
            (
                "LoadStateTask",
                Box::new(LoadStateTask {
                    author: None,
                    client_token: Some(Token(16)),
                    gatherer: PerEntryGatherer::default(),
                    path: "/tmp/state.json".to_owned(),
                }),
            ),
            (
                "StatusTask",
                Box::new(StatusTask {
                    client_token: Token(17),
                    gatherer: DefaultGatherer::default(),
                    worker_infos: HashMap::from([(
                        3,
                        WorkerInfo {
                            id: 3,
                            pid: 42,
                            run_state: RunState::Running as i32,
                        },
                    )]),
                }),
            ),
            (
                "StopTask",
                Box::new(StopTask {
                    client_token: Some(Token(18)),
                    gatherer: DefaultGatherer::default(),
                    hardness: true,
                    exit_check: None,
                }),
            ),
        ];

        for (expected_kind, task) in tasks {
            let snapshot = task.snapshot(timing).expect("task should snapshot");
            let encoded = serde_json::to_vec(&snapshot).expect("task snapshot should serialize");
            let decoded: TaskSnapshot =
                serde_json::from_slice(&encoded).expect("task snapshot should deserialize");
            let restored = decoded
                .restore(TaskRestoreTiming {
                    now,
                    handoff_elapsed: Duration::ZERO,
                })
                .expect("task snapshot should restore");
            assert!(
                restored.kind().ends_with(expected_kind),
                "expected {expected_kind}, got {}",
                restored.kind()
            );
            assert_eq!(restored.client_token(), task.client_token());
        }
    }
}

#[cfg(test)]
mod request_latency_tests {
    //! A cluster that compares latencies comes on another verb than the others
    //! (`RequestType::add_cluster`, `crates/command/src/request.rs`). Most of the main process
    //! looks for one verb among many, and would let another one through without a word: here
    //! each of those places is asked about both.

    use sozu_command_lib::{
        config::TCP_CLUSTER_REQUEST_LATENCY_METRIC,
        proto::command::{
            AddBackend, BackendTlsConfig, BackendTlsVerification, Cluster, HealthCheckConfig,
            HealthCheckMode, LoadMetric, RequestTcpFrontend, SocketAddress,
        },
    };

    use super::{
        load_state_rollback_tests::{create_test_hub, queued_responses, test_client},
        *,
    };

    fn timed() -> Cluster {
        Cluster {
            cluster_id: "app".to_owned(),
            load_metric: Some(LoadMetric::RequestLatency as i32),
            ..Default::default()
        }
    }

    /// The order that a current client sends for `cluster`, then the one of an older client.
    fn on_both_verbs(cluster: Cluster) -> [RequestType; 2] {
        [
            RequestType::AddClusterWithRequestLatency(cluster.to_owned()),
            RequestType::AddCluster(cluster),
        ]
    }

    /// TO SEE THIS RED: leave the guarded verb out of any function that this test calls.
    #[test]
    fn a_cluster_is_judged_the_same_on_both_verbs() {
        let state = ConfigState::new();
        for order in on_both_verbs(timed()) {
            assert!(is_mutating_verb(&order), "{order:?}");
            assert_eq!(validate_request(&order, RequestOrigin::Authored), Ok(()));
            let entry = audit_entry_for(&order, &state).expect("a cluster has an audit line");
            assert_eq!(entry.target, "cluster:app");
            assert_eq!(entry.kind, Some(EventKind::ClusterAdded));
        }

        // A page that no worker can serve.
        let page = "not a valid HTTP response template";
        let pages = Cluster {
            answer_503: Some(page.to_owned()),
            ..timed()
        };
        for order in on_both_verbs(pages) {
            assert_eq!(answer_pages(&order)["503"], page, "{order:?}");
            assert!(validate_request(&order, RequestOrigin::Replayed).is_err());
        }

        // A health check that no worker can probe with.
        let trusting = Cluster {
            health_check: Some(HealthCheckConfig {
                uri: "/health".to_owned(),
                interval: 10,
                timeout: 5,
                healthy_threshold: 3,
                unhealthy_threshold: 3,
                mode: HealthCheckMode::Https as i32,
                tls: Some(BackendTlsConfig {
                    server_name: Some("app.internal".to_owned()),
                    verification: Some(BackendTlsVerification::CaCertificates as i32),
                    ca_certificates: vec!["not a certificate".to_owned()],
                }),
                ..Default::default()
            }),
            ..timed()
        };
        for order in on_both_verbs(trusting) {
            assert!(validate_health_check_request(&order, RequestOrigin::Replayed).is_err());
        }

        // A password without salt never goes further than the main process.
        let legacy = format!("admin:{}", "2b".repeat(32));
        let with_password = Cluster {
            authorized_hashes: vec![legacy.to_owned()],
            ..timed()
        };
        for mut order in on_both_verbs(with_password) {
            salt_cluster_credentials(&state, &mut order).expect("a salt");
            let (RequestType::AddCluster(salted)
            | RequestType::AddClusterWithRequestLatency(salted)) = &order
            else {
                panic!("the verb must stay: {order:?}");
            };
            assert_eq!(salted.authorized_hashes.len(), 1);
            assert_ne!(salted.authorized_hashes[0], legacy);
        }
    }

    /// A health check with a port waits for the backends of the same batch, when one of
    /// them is still a Unix socket.
    #[test]
    fn a_cluster_waits_for_its_backends_on_both_verbs() {
        let mut state = ConfigState::new();
        let with_port = Cluster {
            health_check: Some(HealthCheckConfig {
                uri: "/health".to_owned(),
                interval: 10,
                timeout: 5,
                healthy_threshold: 3,
                unhealthy_threshold: 3,
                port: Some(8081),
                ..Default::default()
            }),
            ..timed()
        };
        let unix = AddBackend {
            cluster_id: "app".to_owned(),
            backend_id: "app-0".to_owned(),
            address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
            unix_path: Some("/run/app.sock".to_owned()),
            ..Default::default()
        };
        for order in [
            RequestType::add_cluster(timed()),
            RequestType::add_backend(unix),
        ] {
            state
                .dispatch(&order.into())
                .expect("a cluster and its backend");
        }
        for order in on_both_verbs(with_port) {
            let mut deferral = PortConflictDeferral::default();
            assert_eq!(deferral.admit(&state, order.to_owned().into()), None);
            assert_eq!(deferral.into_held(), [Request::from(order)]);
        }
    }

    /// A client sends the cluster: it is recorded, and a TCP frontend may not join it, nor
    /// may it replace one that serves a TCP frontend.
    ///
    /// TO SEE THIS RED: answer `None` for `LoadMetric::RequestLatency` in
    /// `tcp_load_metric_refusal` (`crates/command/src/config.rs`).
    #[test]
    fn a_client_adds_the_cluster_and_no_tcp_frontend_joins_it() {
        let front = || {
            RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: "app".to_owned(),
                address: SocketAddress::new_v4(127, 0, 0, 1, 4200),
                ..Default::default()
            })
        };
        let is_refused = |client: &ClientSession| {
            queued_responses(client).iter().any(|response| {
                response.status == ResponseStatus::Failure as i32
                    && response
                        .message
                        .contains(TCP_CLUSTER_REQUEST_LATENCY_METRIC)
            })
        };
        for order in on_both_verbs(timed()) {
            let (mut hub, _dir) = create_test_hub();
            let mut send = |order: RequestType| {
                let (mut client, _peer) = test_client();
                let server = &mut hub.server;
                server.handle_client_request(&mut client, order.into());
                is_refused(&client)
            };
            assert!(!send(order.to_owned()), "{order:?}");
            assert!(send(front()), "a TCP session has no request to time");
            let state = &hub.server.state;
            assert_eq!(state.clusters.get("app"), Some(&timed()));
            assert_eq!(state.tcp_fronts.get("app").map_or(0, |its| its.len()), 0);

            let (mut hub, _dir) = create_test_hub();
            let mut send = |order: RequestType| {
                let (mut client, _peer) = test_client();
                let server = &mut hub.server;
                server.handle_client_request(&mut client, order.into());
                is_refused(&client)
            };
            let plain = Cluster {
                load_metric: None,
                ..timed()
            };
            assert!(!send(RequestType::AddCluster(plain.to_owned())));
            assert!(!send(front()));
            assert!(send(order.to_owned()), "{order:?}");
            assert_eq!(hub.server.state.clusters.get("app"), Some(&plain));
        }
    }
}

#[cfg(test)]
mod health_check_port_transition_tests {
    //! A cluster that gains a health check port while its backend identity
    //! turns from a UNIX backend into an IP backend (and the reverse) must
    //! converge through each producer that applies requests to a live state:
    //! `ConfigState::diff` (tested in `sozu_command_lib::state`), the static
    //! file reload, and `LoadState`.

    use sozu_command_lib::{parser::parse_several_requests, proto::command::WorkerRequest};

    use super::*;

    fn config_with(health_check: &str, backend: &str) -> Config {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                "command_socket = \"/tmp/sozu_transition_test.sock\"\n\
                 [clusters.app]\n\
                 protocol = \"http\"\n\
                 frontends = [{{ address = \"127.0.0.1:8080\", hostname = \"example.org\" }}]\n\
                 backends = [{{ address = \"127.0.0.1:9000\", backend_id = \"app-0\"{backend} }}]\n\
                 [clusters.app.health_check]\n\
                 mode = \"TCP\"\n\
                 {health_check}"
            ),
        )
        .expect("write config");
        Config::load_from_path(path.to_str().expect("utf-8 path")).expect("the config must load")
    }

    /// Dispatch `requests` the way `load_static_config` and `load_state` do:
    /// every request goes through the deferral, then the held ones follow.
    /// Returns the cluster and backend requests the state refused.
    fn replay(state: &mut ConfigState, requests: Vec<Request>) -> Vec<String> {
        let mut refused = Vec::new();
        let mut deferral = PortConflictDeferral::default();
        let mut apply = |state: &mut ConfigState, request: Request| {
            if let Err(error) = state.dispatch(&request)
                && let Some(
                    RequestType::AddCluster(_)
                    | RequestType::AddBackend(_)
                    | RequestType::AddUnixBackend(_),
                ) = &request.request_type
            {
                refused.push(format!("{request:?}: {error}"));
            }
        };
        for request in requests {
            if let Some(request) = deferral.admit(state, request) {
                apply(state, request);
            }
        }
        for request in deferral.into_held() {
            apply(state, request);
        }
        refused
    }

    fn requests_of(config: &Config) -> Vec<Request> {
        config
            .generate_config_messages()
            .expect("the config must generate its orders")
            .into_iter()
            .map(|message| message.content)
            .collect()
    }

    fn assert_app_probes(state: &ConfigState, port: Option<u32>, unix: bool) {
        let cluster = &state.clusters["app"];
        assert_eq!(cluster.health_check.as_ref().and_then(|h| h.port), port);
        let backends = &state.backends["app"];
        assert_eq!(backends.len(), 1, "one backend identity: {backends:?}");
        assert_eq!(backends[0].unix_path.is_some(), unix, "{backends:?}");
    }

    const UNIX: &str = ", unix_path = \"/run/app.sock\"";

    #[test]
    fn a_static_reload_converges_when_a_probe_port_and_a_unix_backend_swap() {
        let unix = config_with("", UNIX);
        let ip = config_with("port = 8081\n", "");
        for (from, to, port, unix_after) in
            [(&unix, &ip, Some(8081), false), (&ip, &unix, None, true)]
        {
            let mut state = ConfigState::new();
            assert!(replay(&mut state, requests_of(from)).is_empty());
            let refused = replay(&mut state, requests_of(to));
            assert!(refused.is_empty(), "the reload was refused: {refused:?}");
            assert_app_probes(&state, port, unix_after);
        }
    }

    #[test]
    fn a_load_state_converges_when_a_probe_port_and_a_unix_backend_swap() {
        let unix = config_with("", UNIX);
        let ip = config_with("port = 8081\n", "");
        let saved = |config: &Config| {
            let mut state = ConfigState::new();
            assert!(replay(&mut state, requests_of(config)).is_empty());
            // The bytes `SaveState` writes, parsed the way `load_state` does.
            let mut file = tempfile::tempfile().expect("tempfile");
            state.write_requests_to_file(&mut file).expect("save");
            let mut bytes = Vec::new();
            std::io::Seek::rewind(&mut file).expect("rewind");
            std::io::Read::read_to_end(&mut file, &mut bytes).expect("read");
            let (rest, requests) =
                parse_several_requests::<WorkerRequest>(&bytes).expect("the file must parse");
            assert!(rest.is_empty());
            requests.into_iter().map(|r| r.content).collect::<Vec<_>>()
        };
        for (from, to, port, unix_after) in
            [(&unix, &ip, Some(8081), false), (&ip, &unix, None, true)]
        {
            let mut state = ConfigState::new();
            assert!(replay(&mut state, requests_of(from)).is_empty());
            let refused = replay(&mut state, saved(to));
            assert!(refused.is_empty(), "the load was refused: {refused:?}");
            assert_app_probes(&state, port, unix_after);
        }
    }

    /// Replaying the config of an already-valid IP backend with a probe port
    /// neither holds nor rewrites any request: the worker receives each
    /// `AddCluster` as generated, health check included.
    #[test]
    fn the_deferral_passes_an_idempotent_reload_through_untouched() {
        let ip = config_with("port = 8081\n", "");
        let mut state = ConfigState::new();
        assert!(replay(&mut state, requests_of(&ip)).is_empty());

        let mut deferral = PortConflictDeferral::default();
        for request in requests_of(&ip) {
            let admitted = deferral
                .admit(&state, request.clone())
                .expect("an idempotent request must not be held");
            assert_eq!(admitted, request, "the request must not be rewritten");
            if let Some(RequestType::AddCluster(cluster)) = &admitted.request_type {
                assert_eq!(
                    cluster.health_check.as_ref().and_then(|h| h.port),
                    Some(8081),
                    "the AddCluster must keep its health check"
                );
            }
        }
        assert!(deferral.into_held().is_empty());
    }

    /// A brand-new cluster still gets its `AddCluster` before its backends,
    /// and a port next to a UNIX backend stays refused.
    #[test]
    fn the_deferral_only_holds_a_cluster_the_state_would_refuse() {
        let fresh = config_with("port = 8081\n", "");
        let mut state = ConfigState::new();
        let mut deferral = PortConflictDeferral::default();
        for request in requests_of(&fresh) {
            assert!(deferral.admit(&state, request.clone()).is_some());
            let _ = state.dispatch(&request);
        }
        assert!(deferral.into_held().is_empty());
        assert_app_probes(&state, Some(8081), false);

        let mut state = ConfigState::new();
        assert!(replay(&mut state, requests_of(&config_with("", UNIX))).is_empty());
        let conflicting = state.dispatch(
            &RequestType::SetHealthCheck(sozu_command_lib::proto::command::SetHealthCheck {
                cluster_id: "app".to_owned(),
                config: sozu_command_lib::proto::command::HealthCheckConfig {
                    interval: 10,
                    timeout: 5,
                    healthy_threshold: 3,
                    unhealthy_threshold: 3,
                    port: Some(8081),
                    ..Default::default()
                },
            })
            .into(),
        );
        assert!(conflicting.is_err(), "the state guard must stay in force");
    }
}

/// `sozu state save` writes every TLS private key and every Basic-auth hash:
/// who can read the file it leaves, and what it accepts to replace.
#[cfg(test)]
mod save_state_file_tests {
    use std::{
        fs::{self, File, Permissions},
        io::{Read as _, Write as _},
        os::unix::{
            fs::{MetadataExt, PermissionsExt, symlink},
            net::UnixListener,
        },
        path::Path,
    };

    use sozu_command_lib::{
        parser::parse_several_requests,
        proto::command::{Cluster, Request, ResponseStatus, WorkerRequest, request::RequestType},
        state::ConfigState,
    };

    use super::{
        SaveStateError,
        load_state_rollback_tests::{create_test_hub, queued_responses, test_client},
        save_state, write_state_file,
    };

    fn state_with_a_cluster() -> ConfigState {
        let mut state = ConfigState::new();
        state
            .dispatch(&Request::from(RequestType::AddCluster(Cluster {
                cluster_id: "saved-cluster".to_owned(),
                ..Default::default()
            })))
            .expect("the cluster is accepted");
        state
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).expect("the file exists").mode() & 0o777
    }

    fn entries(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .expect("a readable directory")
            .map(|entry| {
                entry
                    .expect("a directory entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_new_state_file_is_private_and_loads_back() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("state.json");

        let count = write_state_file(&state_with_a_cluster(), &path).expect("the save succeeds");

        assert_eq!(count, 1);
        // The umask may narrow the mode further; nothing may widen it.
        assert_eq!(mode(&path) & 0o177, 0, "group and others get nothing");
        assert_eq!(
            entries(directory.path()),
            ["state.json"],
            "no temporary file is left beside the dump"
        );
        let bytes = fs::read(&path).expect("the owner reads the dump");
        let (rest, requests) =
            parse_several_requests::<WorkerRequest>(&bytes).expect("the dump parses");
        assert!(rest.is_empty());
        assert_eq!(requests.len(), 1);
    }

    /// TO SEE THIS RED: write the dump with `File::create(path)` again. The
    /// mode stays `0o644`, the inode is the same, and the descriptor opened
    /// before the save reads the whole dump.
    #[test]
    fn a_world_readable_destination_is_replaced_not_rewritten() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("state.json");
        fs::write(&path, b"").expect("the packaged, empty state file");
        fs::set_permissions(&path, Permissions::from_mode(0o644)).expect("chmod");
        let inode_before = fs::metadata(&path).expect("metadata").ino();
        // Any local user can hold this descriptor before the operator saves.
        let mut held_open = File::open(&path).expect("a reader of the old file");

        write_state_file(&state_with_a_cluster(), &path).expect("the save succeeds");

        assert_eq!(mode(&path) & 0o177, 0, "group and others get nothing");
        assert_ne!(
            fs::metadata(&path).expect("metadata").ino(),
            inode_before,
            "the dump is a new file, not the old one rewritten"
        );
        let mut leaked = Vec::new();
        held_open
            .read_to_end(&mut leaked)
            .expect("reading the old file");
        assert!(
            leaked.is_empty(),
            "a descriptor opened before the save must read nothing of the dump"
        );
        assert_eq!(entries(directory.path()), ["state.json"]);
    }

    #[test]
    fn a_symbolic_link_is_refused_and_its_target_untouched() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let target = directory.path().join("target");
        let link = directory.path().join("state.json");
        fs::write(&target, b"untouched").expect("the link target");
        symlink(&target, &link).expect("a symbolic link");

        let refused = write_state_file(&state_with_a_cluster(), &link);

        assert!(
            matches!(refused, Err(SaveStateError::NotARegularFile(_))),
            "got {refused:?}"
        );
        assert_eq!(fs::read(&target).expect("the target"), b"untouched");
        assert!(
            fs::symlink_metadata(&link)
                .expect("the link")
                .file_type()
                .is_symlink(),
            "the link is still a link"
        );
        assert_eq!(entries(directory.path()), ["state.json", "target"]);
    }

    #[test]
    fn a_directory_or_a_socket_is_refused_and_kept() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let subdirectory = directory.path().join("subdirectory");
        let socket = directory.path().join("socket");
        fs::create_dir(&subdirectory).expect("a directory");
        let _listener = UnixListener::bind(&socket).expect("a socket file");

        for destination in [&subdirectory, &socket] {
            let refused = write_state_file(&state_with_a_cluster(), destination);
            assert!(
                matches!(refused, Err(SaveStateError::NotARegularFile(_))),
                "{}: got {refused:?}",
                destination.display()
            );
        }

        assert!(subdirectory.is_dir());
        assert!(
            !fs::symlink_metadata(&socket)
                .expect("the socket")
                .file_type()
                .is_file(),
            "the socket was not replaced by a regular file"
        );
        assert_eq!(entries(directory.path()), ["socket", "subdirectory"]);
    }

    #[test]
    fn a_missing_directory_fails_the_save() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("missing").join("state.json");

        let refused = write_state_file(&state_with_a_cluster(), &path);

        assert!(
            matches!(refused, Err(SaveStateError::Create(_, _))),
            "got {refused:?}"
        );
        assert!(entries(directory.path()).is_empty());
    }

    /// The whole verb: the client is told, and what it reads is the outcome.
    #[test]
    fn the_client_is_told_of_a_save_and_of_a_refusal() {
        let (mut hub, directory) = create_test_hub();
        let (mut client, _peer) = test_client();
        let path = directory.path().join("state.json");
        let link = directory.path().join("link.json");
        let mut target = File::create(directory.path().join("target")).expect("a file");
        target.write_all(b"untouched").expect("write");
        symlink(directory.path().join("target"), &link).expect("a symbolic link");

        save_state(
            &mut hub.server,
            &mut client,
            path.to_str().expect("a UTF-8 path"),
        );
        save_state(
            &mut hub.server,
            &mut client,
            link.to_str().expect("a UTF-8 path"),
        );

        let responses = queued_responses(&client);
        assert_eq!(responses.len(), 2, "one answer per request: {responses:?}");
        assert_eq!(responses[0].status, ResponseStatus::Ok as i32);
        assert!(responses[0].message.starts_with("Saved "), "{responses:?}");
        assert_eq!(responses[1].status, ResponseStatus::Failure as i32);
        assert!(
            responses[1].message.contains("not a regular file"),
            "{responses:?}"
        );
        assert_eq!(mode(&path) & 0o177, 0, "group and others get nothing");
        assert_eq!(
            fs::read(directory.path().join("target")).expect("the target"),
            b"untouched"
        );
    }
}
