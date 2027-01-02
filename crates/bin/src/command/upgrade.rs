use std::{
    collections::{HashMap, VecDeque},
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use libc::pid_t;
use mio::Token;
use serde::{Deserialize, Serialize};
use socket2::{SockRef, Type};
use sozu_command_lib::{
    config::{Config, DEFAULT_IDLE_DRAIN_TIMEOUT},
    listener_key::ListenerKey,
    proto::command::{
        Event, ListenerHandoff, ResponseStatus, ReturnListenSockets, RunState, SoftStop, Status,
        WorkerResponse, request::RequestType,
    },
    scm_socket::{Listeners, validate_listener_batch},
    sd_notify,
    state::ConfigState,
};

use crate::{
    command::{
        requests::{AuditExtras, AuditResult, audit_emit_inline},
        rollback::RollbackLedgerSnapshot,
        server::{
            ClientId, CommandHub, HubError, InitialStatusVerdict, MessageClient, Server,
            ServerState, SessionId, WorkerId, judge_initial_status,
        },
        sessions::{
            ClientSession, ClientSessionSnapshot, ListenerHandoffRecovery, OptionalClient,
            WorkerSession, WorkerSessionSnapshot,
        },
        tasks::{
            Gatherer, GatheringTask, RequestId, TaskContainerSnapshot, TaskId, TaskSnapshot,
            TaskSnapshotError, TaskSnapshotTiming, Timeout,
        },
    },
    upgrade::UpgradePayload,
};
use sozu_command_lib::proto::command::EventKind;

#[derive(Debug)]
enum UpgradeWorkerProgress {
    /// 1. request listeners from the old worker
    /// 2. store listeners to pass them to new worker,
    RequestingListenSockets {
        old_worker_token: Token,
        old_worker_id: WorkerId,
        manifest: Option<ListenerManifest>,
    },
    /// Wait for a fresh Status ordered after the unresolved handoff.
    ReconcilingListenerHandoff {
        old_worker_token: Token,
        old_worker_id: WorkerId,
    },
    /// Ask a batching-aware worker to take an immutable snapshot of its live
    /// listeners. This command deliberately carries no SCM frame: its ACK is
    /// the barrier after which a stale frame from an earlier timed-out attempt
    /// can be drained without racing the new snapshot.
    PreparingListenerHandoff {
        old_worker_token: Token,
        old_worker_id: WorkerId,
        transfer_id: String,
    },
    /// Receive exactly one bounded SCM frame after each correlated ACK. The
    /// old worker continues accepting throughout this stage.
    RequestingListenerBatch {
        old_worker_token: Token,
        old_worker_id: WorkerId,
        transfer_id: String,
        batch: u32,
        listeners: StagedListeners,
    },
    /// The end marker and exact manifest have been observed. Commit pauses
    /// ingress on the source while it keeps the original descriptors.
    CommittingListenerHandoff {
        old_worker_token: Token,
        old_worker_id: WorkerId,
        transfer_id: String,
        listeners: StagedListeners,
    },
    /// Wait for the replacement to finish replay and answer its initial
    /// `Status`. A reversible replacement still has ingress paused.
    AwaitingReadiness {
        old_worker_token: Token,
        old_worker_id: WorkerId,
        new_worker_id: WorkerId,
        transfer_id: Option<String>,
    },
    ActivatingReplacement {
        old_worker_id: WorkerId,
        new_worker_id: WorkerId,
        reconciling: bool,
    },
    FencingReplacement {
        old_worker_id: WorkerId,
        new_worker_id: WorkerId,
        deadline: Instant,
        abort: String,
    },
    /// Wait for the old worker to resume its listeners or, for a legacy
    /// handoff, bind them again. `abort` is the reason the upgrade failed.
    RestoringOldWorker {
        old_worker_id: WorkerId,
        abort: String,
        reversible: bool,
    },
    /// 4. soft stop the old worker
    /// 5. activate the listeners of the new worker
    StopOldActivateNew {
        old_worker_id: WorkerId,
        new_worker_id: WorkerId,
    },
}

/// The supervisor keeps the replacement's identity even if the source exits
/// or the current attempt to fence the replacement times out.
#[derive(Debug)]
pub(crate) struct ListenerHandoffReplacement {
    pub(crate) worker_id: WorkerId,
    /// Single-frame replacements start with ingress enabled.
    pub(crate) transfer_id: Option<String>,
    pub(crate) activation_requested: bool,
}

impl ListenerHandoffReplacement {
    pub(super) fn activation_may_have_run(&self) -> bool {
        self.transfer_id.is_some() && self.activation_requested
    }

    pub(super) fn may_be_serving(&self) -> bool {
        self.transfer_id.is_none() || self.activation_requested
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum UpgradeWorkerProgressSnapshot {
    RequestingListenSockets {
        old_worker_token: usize,
        old_worker_id: WorkerId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manifest: Option<ListenerManifest>,
    },
    StopOldActivateNew {
        old_worker_id: WorkerId,
        new_worker_id: WorkerId,
    },
}

/// Serializable continuation of the two-step worker-upgrade task.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct UpgradeWorkerTaskSnapshot {
    client_token: usize,
    progress: UpgradeWorkerProgressSnapshot,
    ok: usize,
    errors: usize,
    responses: Vec<(WorkerId, WorkerResponse)>,
    expected_responses: usize,
}

impl UpgradeWorkerTaskSnapshot {
    pub(crate) fn restore(self) -> Result<Box<dyn GatheringTask>, TaskSnapshotError> {
        let progress = match self.progress {
            // Only the dispatching main can prove which sockets were returned.
            // Refuse during preparation so it can finish the handoff itself.
            UpgradeWorkerProgressSnapshot::RequestingListenSockets { manifest: None, .. } => {
                return Err(TaskSnapshotError::MissingListenerHandoffManifest);
            }
            UpgradeWorkerProgressSnapshot::RequestingListenSockets {
                old_worker_token,
                old_worker_id,
                manifest,
            } => UpgradeWorkerProgress::RequestingListenSockets {
                old_worker_token: Token(old_worker_token),
                old_worker_id,
                manifest,
            },
            UpgradeWorkerProgressSnapshot::StopOldActivateNew {
                old_worker_id,
                new_worker_id,
            } => UpgradeWorkerProgress::StopOldActivateNew {
                old_worker_id,
                new_worker_id,
            },
        };
        Ok(Box::new(UpgradeWorkerTask {
            client_token: Some(Token(self.client_token)),
            progress,
            ok: self.ok,
            errors: self.errors,
            responses: self.responses,
            expected_responses: self.expected_responses,
        }))
    }
}

#[derive(Debug)]
struct UpgradeWorkerTask {
    /// `None` when the client had its answer: the main process has a worker listen
    /// again on its own (`recover_listeners`).
    pub client_token: Option<Token>,
    progress: UpgradeWorkerProgress,

    ok: usize,
    errors: usize,
    responses: Vec<(WorkerId, WorkerResponse)>,
    expected_responses: usize,
}

/// Listener descriptors accumulated by the supervisor during a batched
/// handoff. [`Listeners`] stores raw descriptors and has no `Drop`, so every
/// unsuccessful transaction must close these copies explicitly.
#[derive(Debug)]
struct StagedListeners(Option<Listeners>);

impl Default for StagedListeners {
    fn default() -> Self {
        Self(Some(Listeners::default()))
    }
}

impl StagedListeners {
    fn append(&mut self, listeners: Listeners) {
        self.0
            .get_or_insert_with(Listeners::default)
            .append(listeners);
    }

    fn as_listeners(&self) -> &Listeners {
        self.0
            .as_ref()
            .expect("staged listeners are present until ownership is transferred")
    }

    fn into_listeners(mut self) -> Listeners {
        self.0.take().unwrap_or_default()
    }
}

impl Drop for StagedListeners {
    fn drop(&mut self) {
        if let Some(listeners) = self.0.take() {
            listeners.close();
        }
    }
}

/// Build the address-only shape of the worker's listener hand-off.
///
/// The descriptors are validation-only sentinels: [`validate_listener_batch`]
/// reads their count but never dereferences or sends them. The supervisor must
/// enforce the legacy one-frame envelope before asking an older worker to
/// relinquish its sockets, because that worker cannot negotiate batching.
fn active_listener_manifest(state: &ConfigState) -> Listeners {
    const VALIDATION_ONLY_FD: i32 = -1;

    Listeners {
        http: state
            .http_listeners
            .iter()
            .filter(|(_, listener)| listener.active)
            .map(|(key, _)| (key.clone(), VALIDATION_ONLY_FD))
            .collect(),
        tls: state
            .https_listeners
            .iter()
            .filter(|(_, listener)| listener.active)
            .map(|(key, _)| (key.clone(), VALIDATION_ONLY_FD))
            .collect(),
        tcp: state
            .tcp_listeners
            .iter()
            .filter(|(_, listener)| listener.active)
            .map(|(key, _)| (key.clone(), VALIDATION_ONLY_FD))
            .collect(),
        udp: state
            .udp_listeners
            .iter()
            .filter(|(_, listener)| listener.active)
            .map(|(key, _)| (key.clone(), VALIDATION_ONLY_FD))
            .collect(),
    }
}

pub(crate) type ListenerManifest = [Vec<ListenerKey>; 4];

fn listener_manifest(listeners: &Listeners) -> ListenerManifest {
    [
        &listeners.http,
        &listeners.tls,
        &listeners.tcp,
        &listeners.udp,
    ]
    .map(|entries| {
        let mut keys = entries
            .iter()
            .map(|(key, _)| key.to_owned())
            .collect::<Vec<_>>();
        keys.sort_unstable();
        keys
    })
}

fn validate_listener_manifest(state: &ConfigState, listeners: &Listeners) -> Result<(), String> {
    validate_manifest(
        &listener_manifest(&active_listener_manifest(state)),
        listeners,
    )
}

fn validate_manifest(
    expected_manifest: &ListenerManifest,
    listeners: &Listeners,
) -> Result<(), String> {
    let received_manifest = listener_manifest(listeners);
    if *expected_manifest == received_manifest {
        return Ok(());
    }

    Err(format!(
        "listener manifest changed or did not match the worker snapshot (expected http/tls/tcp/udp={}/{}/{}/{}, received={}/{}/{}/{})",
        expected_manifest[0].len(),
        expected_manifest[1].len(),
        expected_manifest[2].len(),
        expected_manifest[3].len(),
        received_manifest[0].len(),
        received_manifest[1].len(),
        received_manifest[2].len(),
        received_manifest[3].len(),
    ))
}

/// Verify the kernel socket before selecting any entries from the legacy frame.
fn legacy_socket_matches(key: &ListenerKey, fd: RawFd, udp: bool) -> std::io::Result<bool> {
    // SAFETY: the staged SCM frame owns this descriptor throughout validation.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let socket = SockRef::from(&fd);
    let Some(address) = socket.local_addr()?.as_socket() else {
        return Ok(false);
    };
    // The configured address carries IP and port. Check the interface
    // separately, including when the kernel reports an IPv6 scope ID.
    let expected_port = key.address.port();
    let expected_type = if udp { Type::DGRAM } else { Type::STREAM };
    if address.ip() != key.address.ip()
        || address.port() == 0
        || (expected_port != 0 && address.port() != expected_port)
        || socket.r#type()? != expected_type
        || (!udp && !nix::sys::socket::getsockopt(&fd, nix::sys::socket::sockopt::AcceptConn)?)
    {
        return Ok(false);
    }

    #[cfg(target_os = "linux")]
    {
        let expected_protocol = if udp {
            socket2::Protocol::UDP
        } else {
            socket2::Protocol::TCP
        };
        Ok(socket.protocol()? == Some(expected_protocol)
            && socket.device()?.as_deref() == key.interface.as_deref().map(str::as_bytes))
    }
    #[cfg(not(target_os = "linux"))]
    Ok(key.interface.is_none())
}

fn reconcile_legacy_listeners(
    mut staged: StagedListeners,
    requested: Option<&ListenerManifest>,
    current: &ListenerManifest,
) -> Result<Listeners, String> {
    let listeners = staged.as_listeners();
    let requested = requested
        .ok_or_else(|| "legacy listener request has no dispatch-time manifest".to_owned())?;
    validate_manifest(requested, listeners)?;

    for (entries, udp) in [
        (&listeners.http, false),
        (&listeners.tls, false),
        (&listeners.tcp, false),
        (&listeners.udp, true),
    ] {
        for (key, fd) in entries {
            match legacy_socket_matches(key, *fd, udp) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(format!("legacy listener descriptor does not match {key}"));
                }
                Err(error) => {
                    return Err(format!("could not verify legacy listener {key}: {error}"));
                }
            }
        }
    }

    let listeners = staged.0.as_mut().expect("the legacy frame is staged");
    for (entries, active) in [
        &mut listeners.http,
        &mut listeners.tls,
        &mut listeners.tcp,
        &mut listeners.udp,
    ]
    .into_iter()
    .zip(current)
    {
        entries.retain(|(key, fd)| {
            if active.binary_search(key).is_ok() {
                return true;
            }
            // SAFETY: this entry owns the received descriptor. Removing the
            // entry transfers ownership to OwnedFd, which closes it here.
            drop(unsafe { OwnedFd::from_raw_fd(*fd) });
            false
        });
    }
    Ok(staged.into_listeners())
}

fn listener_count(listeners: &Listeners) -> usize {
    listeners.http.len() + listeners.tls.len() + listeners.tcp.len() + listeners.udp.len()
}

fn active_listener_count(state: &ConfigState) -> usize {
    state
        .http_listeners
        .values()
        .filter(|listener| listener.active)
        .count()
        + state
            .https_listeners
            .values()
            .filter(|listener| listener.active)
            .count()
        + state
            .tcp_listeners
            .values()
            .filter(|listener| listener.active)
            .count()
        + state
            .udp_listeners
            .values()
            .filter(|listener| listener.active)
            .count()
}

pub fn upgrade_worker(server: &mut Server, client: &mut ClientSession, old_worker_id: WorkerId) {
    if server.run_state != ServerState::Running {
        client.finish_failure("Worker upgrades are unavailable during supervisor shutdown");
        return;
    }
    info!(
        "client[{:?}] msg wants to upgrade worker {}",
        client.token, old_worker_id
    );

    audit_emit_inline(
        server,
        client,
        EventKind::WorkerUpgraded,
        "worker_upgraded",
        "config.worker_upgraded",
        format!("worker:{old_worker_id}"),
        AuditResult::Ok,
        AuditExtras::default(),
    );

    let replacement = server.listener_handoff_replacements.get(&old_worker_id);
    let worker = server.get_active_worker_by_id(old_worker_id);
    let source_ready = worker.is_some_and(|worker| worker.run_state == RunState::Running);
    // A worker can still report Running throughout its upgrade. A retry
    // reconciles only an earlier attempt whose task has already finished.
    if (source_ready || replacement.is_some()) && server.worker_upgrade_in_flight(old_worker_id) {
        if server.give_recovery_to(client.token, old_worker_id) {
            client.return_processing(waits_for_handoff(old_worker_id));
        } else {
            client.finish_failure(format!(
                "Worker {old_worker_id} is already being upgraded, wait for that upgrade to finish"
            ));
        }
        return;
    }

    // Reconciliation owns the exact replacement even after the source exits.
    if let Some(replacement) = replacement {
        let new_worker_id = replacement.worker_id;
        let abort = format!("Reconciling listener handoff from worker {old_worker_id}");
        let workers = (old_worker_id, new_worker_id);
        if let Some(transfer_id) = replacement
            .transfer_id
            .as_ref()
            .filter(|_| replacement.activation_requested)
        {
            UpgradeWorkerTask::reconcile_activation(
                Some(client.token),
                server,
                &mut Some(client),
                workers,
                transfer_id.to_owned(),
            );
        } else {
            UpgradeWorkerTask::fence_replacement(
                Some(client.token),
                server,
                &mut Some(client),
                workers,
                abort,
            );
        }
        return;
    }

    let worker = match worker {
        Some(session) => session,
        None => {
            client.finish_failure(format!(
                "Worker {old_worker_id} does not exist, or is stopping / stopped"
            ));
            return;
        }
    };
    // A reversible replacement can hold the source's sockets before it is
    // eligible to hand off its own listeners. Admit it only after the ingress
    // acknowledgement promotes it to Running.
    if !source_ready {
        client.finish_failure(format!(
            "Worker {old_worker_id} has not confirmed readiness"
        ));
        return;
    }

    let old_worker = (worker.token, old_worker_id);
    let client_token = Some(client.token);
    if let Some(ListenerHandoffRecovery::Resume(transfer_id)) = &worker.listener_handoff_recovery {
        let transfer_id = transfer_id.to_owned();
        let abort = format!("Reconciling listener handoff {transfer_id}");
        UpgradeWorkerTask::rollback_listener_handoff(
            client_token,
            server,
            &mut Some(client),
            old_worker_id,
            transfer_id,
            abort,
        );
    } else if worker.listener_handoff_recovery.is_some() {
        UpgradeWorkerTask::reconcile_listener_handoff(
            client_token,
            server,
            &mut Some(client),
            old_worker,
        );
    } else {
        UpgradeWorkerTask::start_listener_handoff(
            client_token,
            server,
            &mut Some(client),
            old_worker,
        );
    }
}

/// What a client is told while the barrier of [`UpgradeWorkerTask::reconcile_listener_handoff`]
/// is out.
fn waits_for_handoff(worker_id: WorkerId) -> String {
    format!("Waiting for worker {worker_id} to finish its previous listener handoff")
}

/// Look for the listening sockets that `worker_id` may have sent since its last upgrade
/// was given up. It answers now, and may still have to come to that order: a barrier goes
/// first, as in an upgrade.
///
/// One that may have handed its only ones over ([`WorkerSession::may_be_deaf`]) is asked
/// to listen again. The others sent copies, which are closed: left unread, one of them
/// keeps the port of a listener open after its removal, and nobody accepts the
/// connections.
///
/// The client had its answer, so the log gets this one. A worker that does not answer
/// the barrier in time is asked again when it answers next.
pub(super) fn recover_listeners(server: &mut Server, worker_id: WorkerId) {
    let Some(worker) = server.get_active_worker_by_id(worker_id) else {
        return;
    };
    let outcome = match worker.listener_handoff_recovery {
        Some(ListenerHandoffRecovery::ReceiveLegacy(_)) => {
            "may have handed its listening sockets over: it is asked to listen again"
        }
        Some(ListenerHandoffRecovery::Discard) => {
            "may have sent copies of its listening sockets: they are closed"
        }
        Some(ListenerHandoffRecovery::Resume(_)) | None => return,
    };
    let old_worker = (worker.token, worker_id);
    if server.run_state == ServerState::Running && !server.worker_upgrade_in_flight(worker_id) {
        warn!(
            "Worker {} answers after its upgrade was given up, and {}",
            worker_id, outcome
        );
        UpgradeWorkerTask::reconcile_listener_handoff(None, server, &mut None, old_worker);
    }
}

impl UpgradeWorkerTask {
    fn start_listener_handoff(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        (old_worker_token, old_worker_id): (Token, WorkerId),
    ) {
        let active = active_listener_manifest(&server.state);
        let (request, progress) = if validate_listener_batch(&active).is_err() {
            let transfer_id = format!("worker-{old_worker_id}-task-{}", server.peek_next_task_id());
            client.return_processing(format!(
                "Preparing a batched listener handoff from worker {old_worker_id}"
            ));
            (
                RequestType::ListenerHandoff(ListenerHandoff {
                    transfer_id: transfer_id.clone(),
                    batch: None,
                    prepare: Some(false),
                    resume: None,
                }),
                UpgradeWorkerProgress::PreparingListenerHandoff {
                    old_worker_token,
                    old_worker_id,
                    transfer_id,
                },
            )
        } else {
            client.return_processing(format!(
                "Requesting listen sockets from worker {old_worker_id}"
            ));
            (
                RequestType::ReturnListenSockets(ReturnListenSockets {}),
                UpgradeWorkerProgress::RequestingListenSockets {
                    old_worker_token,
                    old_worker_id,
                    manifest: Some(listener_manifest(&active)),
                },
            )
        };
        server.scatter(
            request.into(),
            Box::new(UpgradeWorkerTask {
                client_token,
                progress,
                ok: 0,
                errors: 0,
                responses: Vec::new(),
                expected_responses: 0,
            }),
            Timeout::Default,
            Some(old_worker_id),
        );
    }

    fn reconcile_listener_handoff(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        (old_worker_token, old_worker_id): (Token, WorkerId),
    ) {
        client.return_processing(waits_for_handoff(old_worker_id));
        server.scatter(
            RequestType::Status(Status {}).into(),
            Box::new(UpgradeWorkerTask {
                client_token,
                progress: UpgradeWorkerProgress::ReconcilingListenerHandoff {
                    old_worker_token,
                    old_worker_id,
                },
                ok: 0,
                errors: 0,
                responses: Vec::new(),
                expected_responses: 0,
            }),
            Timeout::Default,
            Some(old_worker_id),
        );
    }

    fn request_listener_batch(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        old_worker: (Token, WorkerId),
        transfer_id: String,
        batch: u32,
        listeners: StagedListeners,
    ) {
        let (old_worker_token, old_worker_id) = old_worker;
        client.return_processing(format!(
            "Requesting listener batch {batch} from worker {old_worker_id}"
        ));
        server.scatter(
            RequestType::ListenerHandoff(ListenerHandoff {
                transfer_id: transfer_id.clone(),
                batch: Some(batch),
                prepare: None,
                resume: None,
            })
            .into(),
            Box::new(UpgradeWorkerTask {
                client_token,
                progress: UpgradeWorkerProgress::RequestingListenerBatch {
                    old_worker_token,
                    old_worker_id,
                    transfer_id,
                    batch,
                    listeners,
                },
                ok: 0,
                errors: 0,
                responses: Vec::new(),
                expected_responses: 0,
            }),
            Timeout::Default,
            Some(old_worker_id),
        );
    }

    fn commit_listener_handoff(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        old_worker_token: Token,
        old_worker_id: WorkerId,
        transfer_id: String,
        listeners: StagedListeners,
    ) {
        client.return_processing(format!(
            "Committing the listener handoff from worker {old_worker_id}"
        ));
        server.scatter(
            RequestType::ListenerHandoff(ListenerHandoff {
                transfer_id: transfer_id.clone(),
                batch: None,
                prepare: None,
                resume: None,
            })
            .into(),
            Box::new(UpgradeWorkerTask {
                client_token,
                progress: UpgradeWorkerProgress::CommittingListenerHandoff {
                    old_worker_token,
                    old_worker_id,
                    transfer_id,
                    listeners,
                },
                ok: 0,
                errors: 0,
                responses: Vec::new(),
                expected_responses: 0,
            }),
            Timeout::Default,
            Some(old_worker_id),
        );
    }

    fn receive_listener_batch(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        old_worker: (Token, WorkerId),
        transfer_id: String,
        batch: u32,
        mut listeners: StagedListeners,
    ) {
        let (old_worker_token, old_worker_id) = old_worker;
        let received = {
            let old_worker = match server.workers.get_mut(&old_worker_token) {
                Some(old_worker) => old_worker,
                None => {
                    client.finish_failure(format!(
                        "Worker {old_worker_id} died while staging its listeners; its original listeners were not committed"
                    ));
                    return;
                }
            };
            let received = old_worker.receive_listener_batch();
            if received.is_err() {
                old_worker.listener_handoff_recovery = Some(ListenerHandoffRecovery::Discard);
            }
            received
        };

        let received = match received {
            Ok(received) => received,
            Err(error) => {
                client.finish_failure(format!(
                    "Could not receive listener batch {batch} from worker {old_worker_id}: {error}; the old worker keeps serving"
                ));
                return;
            }
        };

        if received.is_empty() {
            if let Err(error) = validate_listener_manifest(&server.state, listeners.as_listeners())
            {
                client.finish_failure(format!(
                    "Could not commit listener handoff from worker {old_worker_id}: {error}; the old worker keeps serving"
                ));
                return;
            }
            Self::commit_listener_handoff(
                client_token,
                server,
                client,
                old_worker_token,
                old_worker_id,
                transfer_id,
                listeners,
            );
            return;
        }

        let expected_count = active_listener_count(&server.state);
        let staged_count = listener_count(listeners.as_listeners());
        let received_count = listener_count(&received);
        if staged_count
            .checked_add(received_count)
            .is_none_or(|count| count > expected_count)
        {
            received.close();
            client.finish_failure(format!(
                "Could not stage listener batch {batch} from worker {old_worker_id}: the handoff exceeded the current {expected_count}-listener manifest; the old worker keeps serving"
            ));
            return;
        }
        listeners.append(received);
        let Some(next_batch) = batch.checked_add(1) else {
            client.finish_failure(format!(
                "Could not stage listeners from worker {old_worker_id}: listener batch index overflow; the old worker keeps serving"
            ));
            return;
        };
        Self::request_listener_batch(
            client_token,
            server,
            client,
            old_worker,
            transfer_id,
            next_batch,
            listeners,
        );
    }

    fn launch_replacement(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        (old_worker_token, old_worker_id): (Token, WorkerId),
        listeners: Listeners,
        transfer_id: Option<String>,
    ) {
        if let Some(id) = &transfer_id
            && let Err(error) = validate_listener_manifest(&server.state, &listeners)
        {
            listeners.close();
            return Self::rollback_listener_handoff(
                client_token,
                server,
                client,
                old_worker_id,
                id.to_owned(),
                format!(
                    "Could not launch the replacement after worker {old_worker_id}'s listener handoff: {error}"
                ),
            );
        }

        let launched = server.launch_worker_awaiting_status(
            Some(listeners),
            transfer_id.as_deref().map(|id| (old_worker_id, id)),
            |new_worker_id| {
                Self::job(
                    client_token,
                    UpgradeWorkerProgress::AwaitingReadiness {
                        old_worker_token,
                        old_worker_id,
                        new_worker_id,
                        transfer_id: transfer_id.to_owned(),
                    },
                )
            },
        );
        match launched {
            Ok((new_worker_id, _)) => {
                server.retain_listener_handoff_replacement(
                    old_worker_id,
                    new_worker_id,
                    transfer_id,
                );
                client.return_processing(format!("Launched a new worker with id {new_worker_id}"));
            }
            Err(error) => {
                let abort = format!("could not launch new worker: {error}");
                if let Some(transfer_id) = transfer_id {
                    if let Some(replacement) =
                        server.listener_handoff_replacements.get(&old_worker_id)
                    {
                        let new_worker_id = replacement.worker_id;
                        return Self::fence_replacement(
                            client_token,
                            server,
                            client,
                            (old_worker_id, new_worker_id),
                            abort,
                        );
                    }
                    // A launch can fail before a registered replacement
                    // owns the handoff.
                    Self::rollback_listener_handoff(
                        client_token,
                        server,
                        client,
                        old_worker_id,
                        transfer_id,
                        abort,
                    );
                } else {
                    Self::abort_keeping_old_worker(
                        client_token,
                        server,
                        client,
                        old_worker_id,
                        abort,
                    );
                }
            }
        }
    }

    fn job(client_token: Option<Token>, progress: UpgradeWorkerProgress) -> Box<Self> {
        Box::new(Self {
            client_token,
            progress,
            ok: 0,
            errors: 0,
            responses: Vec::new(),
            expected_responses: 0,
        })
    }

    fn resume_order(transfer_id: String) -> RequestType {
        RequestType::ListenerHandoff(ListenerHandoff {
            transfer_id,
            batch: None,
            prepare: Some(false),
            resume: Some(true),
        })
    }

    fn request_replacement_activation(
        client_token: Option<Token>,
        server: &mut Server,
        (old_worker_id, new_worker_id): (WorkerId, WorkerId),
        transfer_id: String,
        reconciling: bool,
    ) {
        let replacement = server
            .listener_handoff_replacements
            .get_mut(&old_worker_id)
            .expect("activation retains the replacement");
        debug_assert_eq!(replacement.worker_id, new_worker_id);
        debug_assert_eq!(
            replacement.transfer_id.as_deref(),
            Some(transfer_id.as_str())
        );
        // Mark before queueing: the worker can consume ingress before replying.
        replacement.activation_requested = true;
        server.scatter(
            Self::resume_order(transfer_id).into(),
            Self::job(
                client_token,
                UpgradeWorkerProgress::ActivatingReplacement {
                    old_worker_id,
                    new_worker_id,
                    reconciling,
                },
            ),
            Timeout::Default,
            Some(new_worker_id),
        );
    }

    fn reconcile_activation(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        workers: (WorkerId, WorkerId),
        transfer_id: String,
    ) {
        let (_, new_worker_id) = workers;
        if server.is_worker_reachable(new_worker_id) {
            client.return_processing(format!(
                "Rechecking listener activation on replacement worker {new_worker_id}"
            ));
            Self::request_replacement_activation(client_token, server, workers, transfer_id, true);
        } else {
            Self::wait_for_replacement_exit(
                client_token,
                server,
                client,
                workers,
                format!(
                    "Replacement worker {new_worker_id} disconnected with listener activation unconfirmed"
                ),
            );
        }
    }

    fn rollback_listener_handoff(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        old_worker_id: WorkerId,
        transfer_id: String,
        abort: String,
    ) {
        if server.run_state != ServerState::Running {
            client.finish_failure(format!(
                "{abort}; skipping listener restoration on worker {old_worker_id} during supervisor shutdown"
            ));
            return;
        }
        let Some(worker) = server
            .workers
            .values_mut()
            .find(|worker| worker.id == old_worker_id && worker.is_active())
        else {
            client.finish_failure(format!(
                "{abort}; worker {old_worker_id} is stopping or stopped"
            ));
            return;
        };
        worker.listener_handoff_recovery =
            Some(ListenerHandoffRecovery::Resume(transfer_id.to_owned()));
        client.return_processing(format!(
            "Asking worker {old_worker_id} to resume its original listeners"
        ));
        server.scatter(
            Self::resume_order(transfer_id).into(),
            Self::job(
                client_token,
                UpgradeWorkerProgress::RestoringOldWorker {
                    old_worker_id,
                    abort,
                    reversible: true,
                },
            ),
            Timeout::Default,
            Some(old_worker_id),
        );
    }

    fn fence_replacement(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        (old_worker_id, new_worker_id): (WorkerId, WorkerId),
        abort: String,
    ) {
        debug_assert!(
            !server.listener_handoff_replacements[&old_worker_id].activation_may_have_run(),
            "fencing may discard ingress consumed by a reversible replacement"
        );
        let _ = server.fence_worker(new_worker_id);
        Self::wait_for_replacement_exit(
            client_token,
            server,
            client,
            (old_worker_id, new_worker_id),
            abort,
        );
    }

    fn wait_for_replacement_exit(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        workers: (WorkerId, WorkerId),
        abort: String,
    ) {
        let deadline =
            server.now() + Duration::from_secs(server.config.worker_timeout.max(1) as u64);
        Self::finish_replacement_fence(client_token, server, client, workers, deadline, abort);
    }

    fn finish_replacement_fence(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        (old_worker_id, new_worker_id): (WorkerId, WorkerId),
        deadline: Instant,
        abort: String,
    ) {
        let replacement = &server.listener_handoff_replacements[&old_worker_id];
        debug_assert_eq!(replacement.worker_id, new_worker_id);
        // An ambiguous activation only permits observing a natural exit.
        let may_have_activated = replacement.activation_may_have_run();
        if server.replacement_has_exited(new_worker_id, !may_have_activated) {
            let replacement = server
                .listener_handoff_replacements
                .remove(&old_worker_id)
                .expect("fencing retains the listener handoff until replacement exit");
            let abort = format!("{abort}; confirmed exit of replacement worker {new_worker_id}");
            if let Some(transfer_id) = replacement.transfer_id {
                Self::rollback_listener_handoff(
                    client_token,
                    server,
                    client,
                    old_worker_id,
                    transfer_id,
                    abort,
                );
            } else {
                Self::abort_keeping_old_worker(client_token, server, client, old_worker_id, abort);
            }
        } else if server.now() < deadline {
            server.new_task(
                Self::job(
                    client_token,
                    UpgradeWorkerProgress::FencingReplacement {
                        old_worker_id,
                        new_worker_id,
                        deadline,
                        abort,
                    },
                ),
                Timeout::Custom(Duration::from_millis(20)),
            );
        } else {
            let recovery = if may_have_activated {
                "checking exit"
            } else {
                "fencing"
            };
            client.finish_failure(format!("{abort}; exit of replacement worker {new_worker_id} remains unconfirmed. Retry the upgrade of worker {old_worker_id} to continue {recovery}"));
        }
    }

    fn receive_listen_sockets(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        old_worker: (Token, WorkerId),
        requested: Option<&ListenerManifest>,
    ) {
        let (old_worker_token, old_worker_id) = old_worker;
        let worker = match server.workers.get_mut(&old_worker_token) {
            Some(worker) => worker,
            None => {
                client.finish_failure(format!("Worker {old_worker_id} died while upgrading, it should be restarted automatically"));
                return;
            }
        };

        // The legacy ACK or the later Status orders the entire send before
        // this read. A late legacy return can hold the only listening copies.
        let received = worker.receive_listener_batch();
        let received = received.map(|listeners| StagedListeners(Some(listeners)));
        let reconciled = match worker.discard_listener_transfer() {
            Ok(false) => received
                .map_err(|error| error.to_string())
                .and_then(|staged| {
                    let current = listener_manifest(&active_listener_manifest(&server.state));
                    reconcile_legacy_listeners(staged, requested, &current)
                }),
            Ok(true) => Err("unexpected trailing data on the legacy listener endpoint".to_owned()),
            Err(error) => Err(format!("could not drain the SCM endpoint: {error}")),
        };
        match reconciled {
            Ok(listeners) => {
                Self::launch_replacement(client_token, server, client, old_worker, listeners, None)
            }
            Err(error) => Self::abort_keeping_old_worker(
                client_token,
                server,
                client,
                old_worker_id,
                format!("Could not recover listen sockets from worker {old_worker_id}: {error}"),
            ),
        }
    }

    /// End an upgrade that cannot reach a ready replacement, after phase one.
    ///
    /// `ReturnListenSockets` took every listening socket away from the old
    /// worker for good: it handed the descriptors over, kept none, and reset
    /// the `active` flag of its listeners. The only other copy went to the
    /// replacement (main closes its own as soon as it forwards them), so a
    /// replacement that is fenced, or never launched, leaves the old worker
    /// `Running` with nothing to accept on. The old worker is therefore asked to
    /// bind and activate again every listener the state holds as active, the
    /// requests `stop_old_activate_new` sends to a replacement; the worker
    /// binds a fresh socket with `SO_REUSEPORT`, and answers `Ok` to a repeat
    /// for a listener that is already active.
    ///
    /// `abort` is the head of the answer. The client is told the old worker
    /// keeps serving only when it is asked nothing or confirms every
    /// activation.
    fn abort_keeping_old_worker(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        old_worker_id: WorkerId,
        abort: String,
    ) {
        if server.run_state != ServerState::Running
            || server.get_active_worker_by_id(old_worker_id).is_none()
        {
            // Stopping or stopped: a listener must not be reopened on a worker
            // that drains, and a stopped one is restarted from the main state
            // when automatic restart is on.
            client.finish_failure(format!(
                "{abort}; worker {old_worker_id} is stopping or stopped, its listeners were not restored"
            ));
            return;
        }

        let requests = server.state.generate_activate_requests();
        if requests.is_empty() {
            client.finish_failure(format!("{abort}; worker {old_worker_id} keeps serving"));
            return;
        }

        client.return_processing(format!(
            "Upgrade of worker {old_worker_id} aborted, asking it to listen again on {} listener(s)",
            requests.len()
        ));
        let task = server.new_task(
            Box::new(UpgradeWorkerTask {
                client_token,
                progress: UpgradeWorkerProgress::RestoringOldWorker {
                    old_worker_id,
                    abort,
                    reversible: false,
                },
                ok: 0,
                errors: 0,
                responses: Vec::new(),
                expected_responses: 0,
            }),
            Timeout::Default,
        );
        server.have_worker_listen(old_worker_id, requests, task, 0);
    }

    /// The new worker answered its initial `Status` with `Ok`: only now does
    /// the old worker stop, and the new one activate its listeners.
    fn stop_old_activate_new(
        client_token: Option<Token>,
        server: &mut Server,
        client: &mut OptionalClient,
        old_worker_id: WorkerId,
        new_worker_id: WorkerId,
        already_activated: bool,
    ) {
        let mut task = Self {
            client_token,
            progress: UpgradeWorkerProgress::StopOldActivateNew {
                old_worker_id,
                new_worker_id,
            },
            ok: 0,
            errors: 0,
            responses: Vec::new(),
            expected_responses: 0,
        };
        let stop_source = match server
            .workers
            .values_mut()
            .find(|worker| worker.id == old_worker_id)
        {
            Some(worker) if worker.run_state != RunState::Stopped => {
                worker.run_state = RunState::Stopping;
                true
            }
            worker => {
                if worker.is_some_and(|worker| worker.stop_is_unconfirmed()) {
                    task.inc_expected_responses(1);
                    task.on_message(
                        server,
                        client,
                        old_worker_id,
                        WorkerResponse {
                            id: String::new(),
                            status: ResponseStatus::Failure.into(),
                            message: "source termination is unconfirmed; use a controlled restart if the worker remains active".to_owned(),
                            content: None,
                        },
                    );
                }
                false
            }
        };
        // The source answers once its sessions are gone: it has the time that
        // its listeners leave them, and then the usual one for an answer.
        let timeout = if already_activated {
            let answer = Duration::from_secs(server.config.worker_timeout.into());
            Timeout::Custom(answer.saturating_add(longest_drain(&server.state)))
        } else {
            Timeout::None
        };
        let finish_task = server.new_task(Box::new(task), timeout);

        // Stop the old worker
        if stop_source {
            client.return_processing(format!("Soft stopping worker with id {old_worker_id}"));
            server.scatter_on(
                RequestType::SoftStop(SoftStop {}).into(),
                finish_task,
                0,
                Some(old_worker_id),
            );
        }

        if already_activated {
            return;
        }

        // activate new worker
        let requests = server.state.generate_activate_requests();
        server.have_worker_listen(new_worker_id, requests, finish_task, 1);
    }
}

/// How long a worker with the listeners of `state` can keep sessions that wait
/// for their client once it stops.
fn longest_drain(state: &ConfigState) -> Duration {
    let http = state.http_listeners.values();
    let https = state.https_listeners.values();
    let tcp = state.tcp_listeners.values();
    let drains = http
        .map(|listener| listener.drain_timeout_seconds)
        .chain(https.map(|listener| listener.drain_timeout_seconds))
        .map(|seconds| seconds.unwrap_or(DEFAULT_IDLE_DRAIN_TIMEOUT))
        .chain(tcp.filter_map(|listener| listener.drain_timeout_seconds));
    Duration::from_secs(drains.max().unwrap_or_default().into())
}

/// The first stage of `upgrade --worker`, which waits for the old worker to
/// hand its listening sockets over, for the fixtures of `command::server`.
#[cfg(test)]
pub(crate) fn requesting_listen_sockets_task(
    client_token: Token,
    old_worker_token: Token,
    old_worker_id: WorkerId,
) -> Box<dyn GatheringTask> {
    Box::new(UpgradeWorkerTask {
        client_token: Some(client_token),
        progress: UpgradeWorkerProgress::RequestingListenSockets {
            old_worker_token,
            old_worker_id,
            manifest: None,
        },
        ok: 0,
        errors: 0,
        responses: Vec::new(),
        expected_responses: 0,
    })
}

/// The readiness stage of `upgrade --worker`, for the fixtures of
/// `command::server` whose `UpgradeWorkerTask` cannot be named.
#[cfg(test)]
pub(crate) fn awaiting_readiness_task(
    client_token: Token,
    old_worker_token: Token,
    old_worker_id: WorkerId,
    new_worker_id: WorkerId,
    transfer_id: Option<String>,
) -> Box<dyn GatheringTask> {
    Box::new(UpgradeWorkerTask {
        client_token: Some(client_token),
        progress: UpgradeWorkerProgress::AwaitingReadiness {
            old_worker_token,
            old_worker_id,
            new_worker_id,
            transfer_id,
        },
        ok: 0,
        errors: 0,
        responses: Vec::new(),
        expected_responses: 0,
    })
}

impl GatheringTask for UpgradeWorkerTask {
    fn client_token(&self) -> Option<Token> {
        self.client_token
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        self
    }

    fn holds_listener_set(&self) -> bool {
        match self.progress {
            UpgradeWorkerProgress::PreparingListenerHandoff { .. }
            | UpgradeWorkerProgress::RequestingListenerBatch { .. }
            | UpgradeWorkerProgress::CommittingListenerHandoff { .. }
            | UpgradeWorkerProgress::AwaitingReadiness {
                transfer_id: Some(_),
                ..
            }
            | UpgradeWorkerProgress::ActivatingReplacement { .. }
            | UpgradeWorkerProgress::FencingReplacement { .. }
            | UpgradeWorkerProgress::RestoringOldWorker {
                reversible: true, ..
            } => true,
            UpgradeWorkerProgress::RequestingListenSockets { .. }
            | UpgradeWorkerProgress::ReconcilingListenerHandoff { .. }
            | UpgradeWorkerProgress::AwaitingReadiness {
                transfer_id: None, ..
            }
            | UpgradeWorkerProgress::RestoringOldWorker {
                reversible: false, ..
            }
            | UpgradeWorkerProgress::StopOldActivateNew { .. } => false,
        }
    }

    fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        let progress = match self.progress {
            UpgradeWorkerProgress::AwaitingReadiness { .. }
            | UpgradeWorkerProgress::ActivatingReplacement { .. }
            | UpgradeWorkerProgress::FencingReplacement { .. } => {
                return Err(TaskSnapshotError::WorkerReadinessInFlight);
            }
            UpgradeWorkerProgress::RestoringOldWorker { .. } => {
                return Err(TaskSnapshotError::OldWorkerRestoreInFlight);
            }
            UpgradeWorkerProgress::ReconcilingListenerHandoff { .. }
            | UpgradeWorkerProgress::PreparingListenerHandoff { .. }
            | UpgradeWorkerProgress::RequestingListenerBatch { .. }
            | UpgradeWorkerProgress::CommittingListenerHandoff { .. } => {
                return Err(TaskSnapshotError::ListenerHandoffInFlight);
            }
            UpgradeWorkerProgress::RequestingListenSockets {
                old_worker_token,
                old_worker_id,
                ref manifest,
            } => UpgradeWorkerProgressSnapshot::RequestingListenSockets {
                old_worker_token: old_worker_token.0,
                old_worker_id,
                manifest: manifest.to_owned(),
            },
            UpgradeWorkerProgress::StopOldActivateNew {
                old_worker_id,
                new_worker_id,
            } => UpgradeWorkerProgressSnapshot::StopOldActivateNew {
                old_worker_id,
                new_worker_id,
            },
        };
        // The stages that go on without a client are refused above.
        let client_token = self
            .client_token
            .ok_or(TaskSnapshotError::ListenerHandoffInFlight)?;
        Ok(TaskSnapshot::UpgradeWorker(UpgradeWorkerTaskSnapshot {
            client_token: client_token.0,
            progress,
            ok: self.ok,
            errors: self.errors,
            responses: self.responses.clone(),
            expected_responses: self.expected_responses,
        }))
    }

    fn retained_worker_token(&self) -> Option<Token> {
        match self.progress {
            UpgradeWorkerProgress::RequestingListenSockets {
                old_worker_token, ..
            }
            | UpgradeWorkerProgress::ReconcilingListenerHandoff {
                old_worker_token, ..
            }
            | UpgradeWorkerProgress::PreparingListenerHandoff {
                old_worker_token, ..
            }
            | UpgradeWorkerProgress::RequestingListenerBatch {
                old_worker_token, ..
            }
            | UpgradeWorkerProgress::CommittingListenerHandoff {
                old_worker_token, ..
            }
            | UpgradeWorkerProgress::AwaitingReadiness {
                old_worker_token, ..
            } => Some(old_worker_token),
            UpgradeWorkerProgress::ActivatingReplacement { .. }
            | UpgradeWorkerProgress::FencingReplacement { .. }
            | UpgradeWorkerProgress::RestoringOldWorker { .. }
            | UpgradeWorkerProgress::StopOldActivateNew { .. } => None,
        }
    }

    /// Every stage of the upgrade names its old worker, and the upgrade is in
    /// flight until the last one ends: a stage that ends without chaining the
    /// next (an abort, a failure, the final answer) is what frees the worker.
    fn upgrading_worker_id(&self) -> Option<WorkerId> {
        match self.progress {
            UpgradeWorkerProgress::RequestingListenSockets { old_worker_id, .. }
            | UpgradeWorkerProgress::ReconcilingListenerHandoff { old_worker_id, .. }
            | UpgradeWorkerProgress::PreparingListenerHandoff { old_worker_id, .. }
            | UpgradeWorkerProgress::RequestingListenerBatch { old_worker_id, .. }
            | UpgradeWorkerProgress::CommittingListenerHandoff { old_worker_id, .. }
            | UpgradeWorkerProgress::AwaitingReadiness { old_worker_id, .. }
            | UpgradeWorkerProgress::ActivatingReplacement { old_worker_id, .. }
            | UpgradeWorkerProgress::FencingReplacement { old_worker_id, .. }
            | UpgradeWorkerProgress::RestoringOldWorker { old_worker_id, .. }
            | UpgradeWorkerProgress::StopOldActivateNew { old_worker_id, .. } => {
                Some(old_worker_id)
            }
        }
    }

    fn give_recovery_to(&mut self, client: Token, worker: WorkerId) -> bool {
        let is_free = self.client_token.is_none()
            && matches!(
                self.progress,
                UpgradeWorkerProgress::ReconcilingListenerHandoff { old_worker_id, .. }
                    if old_worker_id == worker
            );
        if is_free {
            self.client_token = Some(client);
        }
        is_free
    }

    /// Keep the replacement until readiness, activation or exit is known.
    /// Activation also needs the source's termination state to order its drain.
    fn retained_worker_ids(&self) -> Vec<WorkerId> {
        match self.progress {
            UpgradeWorkerProgress::AwaitingReadiness { new_worker_id, .. }
            | UpgradeWorkerProgress::FencingReplacement { new_worker_id, .. } => {
                vec![new_worker_id]
            }
            UpgradeWorkerProgress::ActivatingReplacement {
                old_worker_id,
                new_worker_id,
                ..
            } => vec![old_worker_id, new_worker_id],
            UpgradeWorkerProgress::RequestingListenSockets { .. }
            | UpgradeWorkerProgress::ReconcilingListenerHandoff { .. }
            | UpgradeWorkerProgress::PreparingListenerHandoff { .. }
            | UpgradeWorkerProgress::RequestingListenerBatch { .. }
            | UpgradeWorkerProgress::CommittingListenerHandoff { .. }
            | UpgradeWorkerProgress::RestoringOldWorker { .. }
            | UpgradeWorkerProgress::StopOldActivateNew { .. } => Vec::new(),
        }
    }

    fn on_finish(
        self: Box<Self>,
        server: &mut Server,
        client: &mut OptionalClient,
        timed_out: bool,
    ) {
        // From begin_stop onward, shutdown owns all registered replacements
        // and their exit checks. An upgrade must neither activate nor fence
        // a replacement while the fleet stop is draining it.
        if server.run_state != ServerState::Running
            && !matches!(
                self.progress,
                UpgradeWorkerProgress::StopOldActivateNew { .. }
            )
        {
            client.finish_failure("Worker upgrade interrupted by supervisor shutdown");
            return;
        }
        match self.progress {
            UpgradeWorkerProgress::RequestingListenSockets {
                old_worker_token,
                old_worker_id,
                manifest,
            } => {
                if self.ok == 1 {
                    Self::receive_listen_sockets(
                        self.client_token,
                        server,
                        client,
                        (old_worker_token, old_worker_id),
                        manifest.as_ref(),
                    );
                    return;
                }
                let mut abort = format!(
                    "Could not get listen sockets from worker {old_worker_id}: {:?}",
                    self.responses
                );
                if let Some(worker) = server.workers.get_mut(&old_worker_token) {
                    if timed_out {
                        worker.listener_handoff_recovery =
                            Some(ListenerHandoffRecovery::ReceiveLegacy(manifest));
                        Self::reconcile_listener_handoff(
                            self.client_token,
                            server,
                            client,
                            (old_worker_token, old_worker_id),
                        );
                        return;
                    }
                    if let Err(error) = worker.discard_listener_transfer() {
                        abort.push_str(&format!("; could not drain its SCM endpoint: {error}"));
                    }
                }
                // Older workers could detach their listeners even when the send failed.
                Self::abort_keeping_old_worker(
                    self.client_token,
                    server,
                    client,
                    old_worker_id,
                    abort,
                );
            }
            UpgradeWorkerProgress::ReconcilingListenerHandoff {
                old_worker_token,
                old_worker_id,
            } => {
                if self.ok != 1 {
                    let reason = if timed_out {
                        "timeout"
                    } else {
                        "barrier failed"
                    };
                    let mut failure = format!(
                        "Could not reconcile the listener handoff from worker {old_worker_id}: {reason}; {:?}",
                        self.responses
                    );
                    if server
                        .workers
                        .get(&old_worker_token)
                        .is_some_and(WorkerSession::may_be_deaf)
                    {
                        failure.push_str(&format!(
                            "; worker {old_worker_id} may accept no new connection until it answers, and is then asked to listen again"
                        ));
                    }
                    client.finish_failure(failure);
                    return;
                }
                let Some(worker) = server
                    .workers
                    .get_mut(&old_worker_token)
                    .filter(|worker| worker.is_active())
                else {
                    client.finish_failure(format!(
                        "Worker {old_worker_id} stopped during listener handoff reconciliation"
                    ));
                    return;
                };
                let old_worker = (old_worker_token, old_worker_id);
                // Status is ordered behind the old send on the worker's
                // command channel. Only now may we read or drain its SCM data.
                match worker.listener_handoff_recovery.take() {
                    Some(ListenerHandoffRecovery::ReceiveLegacy(_))
                        if self.client_token.is_none() =>
                    {
                        // Its client knows that this upgrade failed: the
                        // worker gets listening sockets back, not a successor.
                        let mut abort = format!("Upgrade of worker {old_worker_id} was given up");
                        if let Err(error) = worker.discard_listener_transfer() {
                            abort.push_str(&format!("; could not drain its SCM endpoint: {error}"));
                        }
                        Self::abort_keeping_old_worker(None, server, client, old_worker_id, abort);
                    }
                    Some(ListenerHandoffRecovery::ReceiveLegacy(manifest)) => {
                        Self::receive_listen_sockets(
                            self.client_token,
                            server,
                            client,
                            old_worker,
                            manifest.as_ref(),
                        );
                    }
                    Some(recovery @ ListenerHandoffRecovery::Resume(_)) => {
                        worker.listener_handoff_recovery = Some(recovery);
                        client.finish_failure(format!(
                            "Worker {old_worker_id} has an unresolved reversible listener handoff"
                        ));
                    }
                    Some(ListenerHandoffRecovery::Discard) => {
                        if let Err(error) = worker.discard_listener_transfer() {
                            client.finish_failure(format!(
                                "Could not drain the SCM endpoint of worker {old_worker_id}: {error}"
                            ));
                            return;
                        }
                        // With no client, nobody asks for this upgrade any more.
                        if self.client_token.is_some() {
                            Self::start_listener_handoff(
                                self.client_token,
                                server,
                                client,
                                old_worker,
                            );
                        }
                    }
                    None => {
                        client.finish_failure(format!(
                            "Worker {old_worker_id} has no listener handoff to reconcile"
                        ));
                    }
                }
            }
            UpgradeWorkerProgress::PreparingListenerHandoff {
                old_worker_token,
                old_worker_id,
                transfer_id,
            } => {
                if self.ok != 1 {
                    client.finish_failure(format!(
                        "Could not prepare batched listener handoff {transfer_id} from worker {old_worker_id}: {}{:?}; the old worker keeps serving",
                        if timed_out { "timeout waiting for a response; " } else { "" },
                        self.responses,
                    ));
                    return;
                }

                let Some(worker) = server.workers.get_mut(&old_worker_token) else {
                    client.finish_failure(format!(
                        "Worker {old_worker_id} died after preparing listener handoff {transfer_id}"
                    ));
                    return;
                };
                // The prepare ACK is a command-channel barrier: a frame now
                // pending can only belong to a timed-out earlier attempt.
                if let Err(error) = worker.discard_listener_transfer() {
                    client.finish_failure(format!(
                        "Could not drain the SCM endpoint of worker {old_worker_id}: {error}"
                    ));
                    return;
                }
                Self::request_listener_batch(
                    self.client_token,
                    server,
                    client,
                    (old_worker_token, old_worker_id),
                    transfer_id,
                    0,
                    StagedListeners::default(),
                );
            }
            UpgradeWorkerProgress::RequestingListenerBatch {
                old_worker_token,
                old_worker_id,
                transfer_id,
                batch,
                listeners,
            } => {
                if self.ok == 1 {
                    Self::receive_listener_batch(
                        self.client_token,
                        server,
                        client,
                        (old_worker_token, old_worker_id),
                        transfer_id,
                        batch,
                        listeners,
                    );
                    return;
                }

                if let Some(worker) = server.workers.get_mut(&old_worker_token) {
                    worker.listener_handoff_recovery = Some(ListenerHandoffRecovery::Discard);
                }
                client.finish_failure(format!(
                    "Could not receive listener batch {batch} for handoff {transfer_id} from worker {old_worker_id}: {}{:?}; the old worker keeps serving",
                    if timed_out { "timeout waiting for a response; " } else { "" },
                    self.responses,
                ));
            }
            UpgradeWorkerProgress::CommittingListenerHandoff {
                old_worker_token,
                old_worker_id,
                transfer_id,
                listeners,
            } => {
                if self.ok == 1 {
                    Self::launch_replacement(
                        self.client_token,
                        server,
                        client,
                        (old_worker_token, old_worker_id),
                        listeners.into_listeners(),
                        Some(transfer_id),
                    );
                    return;
                }

                // An ordered resume also covers a commit that ran with a
                // delayed or lost acknowledgement. No replacement was launched.
                drop(listeners);
                let abort = format!(
                    "Could not commit listener handoff {transfer_id} from worker {old_worker_id}: {:?}{}",
                    self.responses,
                    if timed_out { " (timeout)" } else { "" }
                );
                Self::rollback_listener_handoff(
                    self.client_token,
                    server,
                    client,
                    old_worker_id,
                    transfer_id,
                    abort,
                );
            }
            UpgradeWorkerProgress::AwaitingReadiness {
                old_worker_id,
                new_worker_id,
                transfer_id,
                ..
            } => {
                if let Some(transfer_id) = transfer_id {
                    if self.ok == 1 && server.is_worker_reachable(new_worker_id) {
                        Self::request_replacement_activation(
                            self.client_token,
                            server,
                            (old_worker_id, new_worker_id),
                            transfer_id,
                            false,
                        );
                    } else {
                        Self::fence_replacement(
                            self.client_token,
                            server,
                            client,
                            (old_worker_id, new_worker_id),
                            format!(
                                "Replacement worker {new_worker_id} never confirmed its startup readiness"
                            ),
                        );
                    }
                    return;
                }
                if self.ok == 1
                    && server
                        .get_active_worker_by_id(new_worker_id)
                        .is_some_and(Server::command_channel_open)
                {
                    let replacement = server.listener_handoff_replacements.remove(&old_worker_id);
                    debug_assert_eq!(
                        replacement.map(|replacement| replacement.worker_id),
                        Some(new_worker_id)
                    );
                    Self::stop_old_activate_new(
                        self.client_token,
                        server,
                        client,
                        old_worker_id,
                        new_worker_id,
                        false,
                    );
                    return;
                }
                // Replay enabled ingress before the supervisor saw Status.
                // Keep the child owned until confirmed exit releases the
                // original sockets, then ask the source to bind again.
                Self::fence_replacement(
                    self.client_token,
                    server,
                    client,
                    (old_worker_id, new_worker_id),
                    format!(
                        "Upgrade of worker {old_worker_id} aborted: new worker {new_worker_id} never confirmed it was ready ({})",
                        server.why_not_ready(new_worker_id, timed_out),
                    ),
                );
            }
            UpgradeWorkerProgress::ActivatingReplacement {
                old_worker_id,
                new_worker_id,
                reconciling,
            } => {
                if self.ok == 1 && server.mark_worker_ready(new_worker_id) {
                    let replacement = server.listener_handoff_replacements.remove(&old_worker_id);
                    debug_assert!(
                        replacement
                            .is_some_and(|replacement| replacement.worker_id == new_worker_id)
                    );
                    Self::stop_old_activate_new(
                        self.client_token,
                        server,
                        client,
                        old_worker_id,
                        new_worker_id,
                        true,
                    );
                } else if !reconciling
                    && (self.expected_responses == 0
                        || (self.errors == 1 && server.is_worker_reachable(new_worker_id)))
                {
                    // A live session's failure is either the worker's
                    // rejection before resume or a local queue failure.
                    // Channel-close failures come after it is marked Stopped.
                    server
                        .listener_handoff_replacements
                        .get_mut(&old_worker_id)
                        .expect("rejection retains the replacement")
                        .activation_requested = false;
                    Self::fence_replacement(
                        self.client_token,
                        server,
                        client,
                        (old_worker_id, new_worker_id),
                        format!(
                            "Replacement worker {new_worker_id} rejected listener activation or the request could not be queued"
                        ),
                    );
                } else if !reconciling || !server.is_worker_reachable(new_worker_id) {
                    let transfer_id = server.listener_handoff_replacements[&old_worker_id]
                        .transfer_id
                        .to_owned()
                        .expect("activation belongs to a reversible handoff");
                    Self::reconcile_activation(
                        self.client_token,
                        server,
                        client,
                        (old_worker_id, new_worker_id),
                        transfer_id,
                    );
                } else {
                    client.finish_failure(format!(
                        "Listener activation on replacement worker {new_worker_id} remains unconfirmed. The replacement may be serving and source worker {old_worker_id} stays paused. Retry the upgrade of worker {old_worker_id} to reconcile activation"
                    ));
                }
            }
            UpgradeWorkerProgress::FencingReplacement {
                old_worker_id,
                new_worker_id,
                deadline,
                abort,
            } => {
                Self::finish_replacement_fence(
                    self.client_token,
                    server,
                    client,
                    (old_worker_id, new_worker_id),
                    deadline,
                    abort,
                );
            }
            UpgradeWorkerProgress::RestoringOldWorker {
                old_worker_id,
                ref abort,
                reversible,
            } => {
                let mut reasons: Vec<&str> = Vec::new();
                for (worker_id, response) in &self.responses {
                    if *worker_id == old_worker_id
                        && ResponseStatus::try_from(response.status) == Ok(ResponseStatus::Failure)
                        && !reasons.contains(&response.message.as_str())
                    {
                        reasons.push(response.message.as_str());
                    }
                }
                // `ok > 0` guards the vacuous case of an old worker that left
                // the fan-out before it was asked anything.
                if !timed_out && self.errors == 0 && self.ok > 0 {
                    if reversible
                        && let Some(worker) = server
                            .workers
                            .values_mut()
                            .find(|worker| worker.id == old_worker_id)
                    {
                        worker.listener_handoff_recovery = None;
                    }
                    client.finish_failure(format!(
                        "{abort}; worker {old_worker_id} listens again and keeps serving"
                    ));
                } else if reasons.is_empty() {
                    client.finish_failure(format!(
                        "{abort}; worker {old_worker_id} did not confirm that it listens again ({})",
                        if timed_out { "timeout" } else { "no answer" }
                    ));
                } else {
                    client.finish_failure(format!(
                        "{abort}; worker {old_worker_id} could not listen again: {}",
                        reasons.join("; ")
                    ));
                }
            }
            UpgradeWorkerProgress::StopOldActivateNew {
                old_worker_id,
                new_worker_id,
            } => {
                // A failure is attributed by the worker that produced it: a
                // rejected or unanswered `SoftStop` of the old worker
                // (`CommandHub::fail_in_flight_requests_of_worker` synthesizes
                // "worker N closed before answering" when it exits first), or
                // a rejected activation request of the new worker. A worker
                // that dies fails every request it owes with the same reason,
                // so identical reasons are reported once.
                let failure_reasons = |target: WorkerId| {
                    let mut reasons: Vec<&str> = Vec::new();
                    for (worker_id, response) in &self.responses {
                        if *worker_id == target
                            && ResponseStatus::try_from(response.status)
                                == Ok(ResponseStatus::Failure)
                            && !reasons.contains(&response.message.as_str())
                        {
                            reasons.push(response.message.as_str());
                        }
                    }
                    reasons
                };
                let old_failures = failure_reasons(old_worker_id);
                let new_failures = failure_reasons(new_worker_id);
                if timed_out {
                    client.finish_failure(format!(
                        "Replacement worker {new_worker_id} confirmed listener activation. Source worker {old_worker_id} did not confirm completion of its soft stop before the deadline"
                    ));
                    return;
                }
                let source_stop = if self.responses.iter().any(|(id, _)| *id == old_worker_id) {
                    format!("finished soft stop of worker {old_worker_id}")
                } else {
                    format!("worker {old_worker_id} was already stopped")
                };

                if old_failures.is_empty() && new_failures.is_empty() {
                    client.finish_ok(format!(
                        "Upgrade successful:\n- {source_stop}\n- finished activation of new worker {new_worker_id}"
                    ));
                    return;
                }

                let mut message = format!("Upgrade of worker {old_worker_id} failed:");
                if old_failures.is_empty() {
                    message.push_str(&format!("\n- {source_stop}"));
                } else {
                    message.push_str(&format!(
                        "\n- old worker {old_worker_id} did not finish its soft stop: {}",
                        old_failures.join("; ")
                    ));
                }
                if new_failures.is_empty() {
                    message.push_str(&format!(
                        "\n- new worker {new_worker_id} is serving: its activation finished"
                    ));
                } else {
                    message.push_str(&format!(
                        "\n- new worker {new_worker_id} activation failed: {}",
                        new_failures.join("; ")
                    ));
                }
                client.finish_failure(message);
            }
        }
    }
}

impl Gatherer for UpgradeWorkerTask {
    fn inc_expected_responses(&mut self, count: usize) {
        self.expected_responses += count;
    }

    fn has_finished(&self) -> bool {
        !matches!(
            self.progress,
            UpgradeWorkerProgress::FencingReplacement { .. }
        ) && self.ok + self.errors >= self.expected_responses
    }

    fn on_message(
        &mut self,
        server: &mut Server,
        client: &mut OptionalClient,
        worker_id: WorkerId,
        message: WorkerResponse,
    ) {
        if let UpgradeWorkerProgress::AwaitingReadiness {
            new_worker_id,
            ref transfer_id,
            ..
        } = self.progress
        {
            // Only the exact terminal answer to the initial `Status` of the
            // new worker counts; anything else waits for the deadline.
            match judge_initial_status(new_worker_id, worker_id, &message) {
                InitialStatusVerdict::Ready => {
                    if transfer_id.is_some() || server.mark_worker_ready(new_worker_id) {
                        self.ok += 1;
                    } else {
                        self.errors += 1;
                    }
                }
                InitialStatusVerdict::Rejected => {
                    server.note_start_refusal(worker_id, message.message.to_owned());
                    self.errors += 1;
                }
                InitialStatusVerdict::Ignored => {
                    debug!(
                        "worker {}: ignoring response {} to the initial status of worker {}",
                        worker_id, message.id, new_worker_id
                    );
                    return;
                }
            }
            self.responses.push((worker_id, message));
            return;
        }
        match ResponseStatus::try_from(message.status) {
            Ok(ResponseStatus::Ok) => {
                self.ok += 1;
                match self.progress {
                    UpgradeWorkerProgress::RequestingListenSockets { .. }
                    | UpgradeWorkerProgress::ReconcilingListenerHandoff { .. }
                    | UpgradeWorkerProgress::PreparingListenerHandoff { .. }
                    | UpgradeWorkerProgress::RequestingListenerBatch { .. }
                    | UpgradeWorkerProgress::CommittingListenerHandoff { .. }
                    | UpgradeWorkerProgress::AwaitingReadiness { .. }
                    | UpgradeWorkerProgress::ActivatingReplacement { .. }
                    | UpgradeWorkerProgress::FencingReplacement { .. }
                    | UpgradeWorkerProgress::RestoringOldWorker { .. } => {}
                    UpgradeWorkerProgress::StopOldActivateNew { .. } => {
                        client.return_processing(format!(
                            "Worker {worker_id} answered OK to {}. {}",
                            message.id, message.message
                        ))
                    }
                }
            }
            Ok(ResponseStatus::Failure) => self.errors += 1,
            Ok(ResponseStatus::Processing) => client.return_processing(format!(
                "Worker {worker_id} is processing {}. {}",
                message.id, message.message
            )),
            Err(e) => warn!("error decoding response status: {}", e),
        }
        self.responses.push((worker_id, message));
    }
}

//===============================================
// Upgrade the main process

/// Protocol 2: the 2.3.1 tempfile transport of a JSON [`UpgradeData`]. It is
/// only ever read by this binary; the outgoing side uses protocol 3.
pub const UPGRADE_PROTOCOL_V2: u16 = 2;

/// Protocol 3: the 2.3.2 transport. The same JSON [`UpgradeData`] (its own
/// envelope stays at protocol 2) and the confirmed protected health check
/// state cross a dedicated Unix socket as one bounded frame, never a file.
pub const UPGRADE_PROTOCOL_V3: u16 = 3;

/// Whether this binary can receive a main upgrade handed over with `protocol`.
pub const fn supports_upgrade_protocol(protocol: u16) -> bool {
    matches!(protocol, UPGRADE_PROTOCOL_V2 | UPGRADE_PROTOCOL_V3)
}

/// Exact descriptor-only worker shape emitted by Sōzu 2.2.1.
#[derive(Debug, Deserialize)]
pub(crate) struct LegacySerializedWorkerSession {
    pub(crate) channel_fd: i32,
    pub(crate) pid: pid_t,
    pub(crate) id: WorkerId,
    pub(crate) run_state: RunState,
    pub(crate) scm_fd: i32,
}

/// Exact flat main-upgrade payload emitted by Sōzu 2.2.1.
///
/// The absent protocol marker selects this compatibility path. The payload
/// intentionally carries no command-client sessions, tasks, or userspace
/// channel buffers, so callers must keep the legacy control plane quiescent.
#[derive(Debug, Deserialize)]
pub(crate) struct LegacyUpgradeData {
    pub(crate) command_socket_fd: i32,
    pub(crate) config: Config,
    pub(crate) next_client_id: ClientId,
    pub(crate) next_session_id: SessionId,
    pub(crate) next_task_id: TaskId,
    pub(crate) next_worker_id: WorkerId,
    pub(crate) workers: Vec<LegacySerializedWorkerSession>,
    pub(crate) state: ConfigState,
    #[serde(default)]
    pub(crate) boot_generation: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum UpgradeStage {
    Prepared = 0,
    Commit = 1,
    Activated = 2,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UpgradeCounts {
    pub clients: u64,
    pub workers: u64,
    pub tasks: u64,
    pub routes: u64,
    pub buffered_bytes: u64,
    pub pending_requests: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct UpgradeHandshake {
    #[prost(enumeration = "UpgradeStage", tag = "1")]
    pub stage: i32,
    #[prost(uint32, tag = "2")]
    pub protocol: u32,
    #[prost(uint64, tag = "3")]
    pub clients: u64,
    #[prost(uint64, tag = "4")]
    pub workers: u64,
    #[prost(uint64, tag = "5")]
    pub tasks: u64,
    #[prost(uint64, tag = "6")]
    pub routes: u64,
    #[prost(uint64, tag = "7")]
    pub buffered_bytes: u64,
    #[prost(uint64, tag = "8")]
    pub pending_requests: u64,
    /// Count validated by the candidate, absent in older PREPARED messages.
    #[prost(uint64, optional, tag = "9")]
    pub worker_exit_handles: Option<u64>,
}

impl UpgradeHandshake {
    pub fn new(stage: UpgradeStage, protocol: u16) -> Self {
        Self {
            stage: stage as i32,
            protocol: u32::from(protocol),
            clients: 0,
            workers: 0,
            tasks: 0,
            routes: 0,
            buffered_bytes: 0,
            pending_requests: 0,
            worker_exit_handles: None,
        }
    }

    pub fn prepared(counts: UpgradeCounts, protocol: u16, worker_exit_handles: u64) -> Self {
        Self {
            stage: UpgradeStage::Prepared as i32,
            protocol: u32::from(protocol),
            clients: counts.clients,
            workers: counts.workers,
            tasks: counts.tasks,
            routes: counts.routes,
            buffered_bytes: counts.buffered_bytes,
            pending_requests: counts.pending_requests,
            worker_exit_handles: Some(worker_exit_handles),
        }
    }

    pub fn counts(&self) -> UpgradeCounts {
        UpgradeCounts {
            clients: self.clients,
            workers: self.workers,
            tasks: self.tasks,
            routes: self.routes,
            buffered_bytes: self.buffered_bytes,
            pending_requests: self.pending_requests,
        }
    }
}

#[derive(Deserialize, Serialize, Debug)]
pub struct UpgradeData {
    protocol: u16,
    snapshot: UpgradeSnapshot,
}

impl UpgradeData {
    pub(crate) fn new(snapshot: UpgradeSnapshot) -> Self {
        Self {
            protocol: UPGRADE_PROTOCOL_V2,
            snapshot,
        }
    }

    pub(crate) fn into_snapshot(self) -> Result<UpgradeSnapshot, UpgradeDataError> {
        if self.protocol != UPGRADE_PROTOCOL_V2 {
            return Err(UpgradeDataError::UnsupportedProtocol(self.protocol));
        }
        Ok(self.snapshot)
    }

    pub(crate) fn snapshot(&self) -> &UpgradeSnapshot {
        &self.snapshot
    }

    pub fn counts(&self) -> UpgradeCounts {
        UpgradeCounts {
            clients: self.snapshot.clients.len() as u64,
            workers: self.snapshot.workers.len() as u64,
            tasks: self
                .snapshot
                .tasks
                .len()
                .saturating_add(self.snapshot.queued_tasks.len()) as u64,
            routes: self.snapshot.in_flight.len() as u64,
            buffered_bytes: self
                .snapshot
                .clients
                .iter()
                .map(ClientSessionSnapshot::buffered_bytes)
                .chain(
                    self.snapshot
                        .workers
                        .iter()
                        .map(WorkerSessionSnapshot::buffered_bytes),
                )
                .fold(0usize, usize::saturating_add) as u64,
            pending_requests: self
                .snapshot
                .workers
                .iter()
                .map(WorkerSessionSnapshot::pending_len)
                .fold(0usize, usize::saturating_add) as u64,
        }
    }
}

#[derive(thiserror::Error, Debug)]
pub enum UpgradeDataError {
    #[error("unsupported main-upgrade protocol {0}")]
    UnsupportedProtocol(u16),
    #[error("could not sample CLOCK_MONOTONIC: {0}")]
    MonotonicClock(String),
    #[error("CLOCK_MONOTONIC moved backwards across main upgrade")]
    MonotonicClockWentBackwards,
    #[error(transparent)]
    Task(#[from] TaskSnapshotError),
}

pub(crate) fn monotonic_nanos() -> Result<u64, UpgradeDataError> {
    let mut timespec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `timespec` is a valid writable pointer for the duration of the
    // call; CLOCK_MONOTONIC has no side effects and survives exec.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut timespec) } != 0 {
        return Err(UpgradeDataError::MonotonicClock(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    let seconds = u64::try_from(timespec.tv_sec)
        .map_err(|_| UpgradeDataError::MonotonicClock("negative seconds".to_owned()))?;
    let nanos = u64::try_from(timespec.tv_nsec)
        .map_err(|_| UpgradeDataError::MonotonicClock("negative nanoseconds".to_owned()))?;
    seconds
        .checked_mul(1_000_000_000)
        .and_then(|value| value.checked_add(nanos))
        .ok_or_else(|| UpgradeDataError::MonotonicClock("timestamp overflow".to_owned()))
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum UpgradeServerState {
    Running,
}

#[derive(Deserialize, Serialize, Debug)]
pub(crate) struct UpgradeSnapshot {
    /// file descriptor of the unix command socket
    pub command_socket_fd: i32,
    pub config: Config,
    pub captured_monotonic_nanos: u64,
    pub server_state: UpgradeServerState,
    pub next_client_id: ClientId,
    pub next_session_id: SessionId,
    pub next_task_id: TaskId,
    pub next_worker_id: WorkerId,
    /// Client whose `UpgradeMain` request caused this handoff. The replacement
    /// main owns its one terminal response after COMMIT.
    pub upgrade_client_token: usize,
    pub clients: Vec<ClientSessionSnapshot>,
    pub workers: Vec<WorkerSessionSnapshot>,
    pub event_subscribers: Vec<usize>,
    pub in_flight: HashMap<RequestId, TaskId>,
    pub tasks: HashMap<TaskId, TaskContainerSnapshot>,
    pub queued_tasks: HashMap<TaskId, TaskContainerSnapshot>,
    pub pending_audit_events: VecDeque<Event>,
    pub state: ConfigState,
    /// Boot-generation counter, bumped each time a `MAIN_UPGRADED` re-exec
    /// happens. Stamps every audit line so SOC tooling can disambiguate
    /// post-upgrade sessions from pre-upgrade ones (PIDs reset, but the
    /// audit log keeps generation+session_ulid as the durable correlation
    /// pair). `0` on first boot.
    #[serde(default)]
    pub boot_generation: u32,
    /// File descriptor of the dedicated events listener, carried across the
    /// re-exec exactly as `command_socket_fd` is.
    ///
    /// `None` when the feature is off, and also when the snapshot came from a
    /// main that predates it — the replacement then binds the socket itself,
    /// which is safe in that direction because no old listener exists to
    /// orphan.
    ///
    /// Carried rather than re-bound because a failed upgrade leaves the OLD
    /// main running (`restore_cloexec_after_failed_upgrade`). A replacement
    /// that had already unlinked the path before failing would leave that main
    /// listening on a deleted inode, with no code path to re-bind: every later
    /// reader would get ENOENT against a process that is still serving. The
    /// command socket is carried for the same reason.
    #[serde(default)]
    pub events_socket_fd: Option<i32>,
    /// Publication counter of the events socket, carried so a reader's gap
    /// detection survives the handoff: an upgrade then shows as a gap (the
    /// events published while nobody was connected) rather than as a restart,
    /// which is the honest signal. `0` from a main that predates the field.
    #[serde(default)]
    pub events_sequence: u64,
    /// When that count began (`Server::events_counted_since`). `None` from a main
    /// that predates the field: the new one then says that it began with it.
    #[serde(default)]
    pub events_counted_since: Option<u64>,
    /// The orders that may still have to be undone (`Server::rollbacks`). Empty from
    /// a main that predates the field, whose tasks hold no claim on them either.
    #[serde(default)]
    pub rollbacks: RollbackLedgerSnapshot,
    /// The file of `saved_state` whose records are all in `state`
    /// (`crates/bin/src/command/state_save.rs`). `None` from a main that predates the
    /// field: `automatic_state_save` then copies the file before it replaces it.
    #[serde(default)]
    pub loaded_state_file: Option<PathBuf>,
}

/// The old main keeps running after a failed main upgrade: close again what
/// `generate_upgrade_data` and `disable_cloexec_before_upgrade` opened to
/// `exec`, or every worker it forks from then on inherits them.
fn restore_cloexec_after_failed_upgrade(hub: &mut CommandHub) {
    if let Err(err) = hub.enable_cloexec_after_upgrade() {
        error!(
            "could not restore close-on-exec after a failed upgrade: {}",
            err
        );
    }
}

fn close_reload_window_after_failed_upgrade() {
    if let Err(error) = sd_notify::notify(sd_notify::STATE_READY) {
        warn!(
            "could not notify systemd READY=1 after aborted main upgrade: {}",
            error
        );
    }
}

fn validate_prepared(
    message: &UpgradeHandshake,
    expected_counts: UpgradeCounts,
    expected_exit_handles: u64,
    protocol: u16,
) -> Result<(), String> {
    if message.stage() != UpgradeStage::Prepared
        || message.protocol != u32::from(protocol)
        || message.counts() != expected_counts
    {
        return Err(format!(
            "unexpected child PREPARED message: {message:?}; expected counts {expected_counts:?}"
        ));
    }
    if message.worker_exit_handles != Some(expected_exit_handles)
        && !(message.worker_exit_handles.is_none() && expected_counts.workers == 0)
    {
        return Err(format!(
            "the candidate returned worker exit handle acknowledgement {:?}, expected {expected_exit_handles}; arrange a controlled service restart or use a candidate that supports the handle acknowledgement",
            message.worker_exit_handles
        ));
    }
    Ok(())
}

/// Cross the irreversible parent-side fence before attempting the first byte
/// of COMMIT, then wait for the replacement's post-activation acknowledgement.
/// Every error from this function is fail-stop: callers must never resume the
/// old Hub after entry.
///
/// Past the fence, and before COMMIT, this process tells systemd that
/// `new_main_pid` is the main process now ([`hand_main_pid_to_replacement`]).
fn commit_and_wait_for_activation(
    hub: &mut CommandHub,
    channel: &mut sozu_command_lib::channel::Channel<UpgradeHandshake, UpgradeHandshake>,
    timeout: Duration,
    protocol: u16,
    new_main_pid: pid_t,
) -> Result<(), String> {
    hub.server.run_state = ServerState::Stopping;
    hub.server.upgrading = true;
    hand_main_pid_to_replacement(new_main_pid);
    channel
        .write_message(&UpgradeHandshake::new(UpgradeStage::Commit, protocol))
        .map_err(|error| format!("failed to send irreversible main-upgrade commit: {error}"))?;

    let message = hub
        .server
        .system
        .read_handshake(channel, timeout)
        .map_err(|error| format!("replacement main failed after commit: {error}"))?;
    if message.stage() != UpgradeStage::Activated || message.protocol != u32::from(protocol) {
        return Err(format!(
            "replacement main returned unexpected post-commit message: {message:?}"
        ));
    }
    Ok(())
}

/// Tell systemd that the replacement main process is the service's main
/// process: `MAINPID=<new_main_pid>`, sent by this process.
///
/// Under `Type=notify` with `NotifyAccess=main`, as in the packaged units,
/// systemd takes a notification only from the main PID it knows, which is this
/// process until it hears otherwise. The `MAINPID=` and `READY=1` that the
/// replacement sends itself once it runs (`PreparedMain::take_over`,
/// `crates/bin/src/upgrade.rs`) used to be its first word to systemd, and were
/// refused: the unit stayed `reloading` after the `RELOADING=1` this process
/// sent, until systemd's reload timeout. Sent from here, the hand-over is
/// accepted, and it is queued on systemd's socket before the replacement's
/// `READY=1`, which the replacement sends only after reading the COMMIT that
/// follows.
///
/// Only called past the fence of [`commit_and_wait_for_activation`]: this
/// process stops whatever happens next, so it must no longer be the main PID.
/// A no-op when `$NOTIFY_SOCKET` is unset.
fn hand_main_pid_to_replacement(new_main_pid: pid_t) {
    debug_assert!(new_main_pid > 0, "the replacement is a real process");
    let Ok(pid) = u32::try_from(new_main_pid) else {
        warn!(
            "not handing the main pid over to replacement main {}: not a process id",
            new_main_pid
        );
        return;
    };
    match sd_notify::main_pid(pid) {
        Ok(true) => debug!("notified systemd MAINPID={} before COMMIT", pid),
        Ok(false) => {}
        Err(error) => warn!(
            "could not notify systemd MAINPID={} for the replacement main: {}",
            pid, error
        ),
    }
}

/// Close and reap the candidate, restore the old Hub's descriptors and answer
/// the initiating client. Only valid before the first attempt to send COMMIT.
fn abort_before_commit(
    hub: &mut CommandHub,
    client_token: Token,
    confirmation: sozu_command_lib::channel::Channel<UpgradeHandshake, UpgradeHandshake>,
    new_main_pid: i32,
    message: String,
) {
    drop(confirmation);
    hub.server
        .system
        .kill_and_reap(new_main_pid, "replacement main");
    restore_cloexec_after_failed_upgrade(hub);
    close_reload_window_after_failed_upgrade();
    hub.fail_upgrade(client_token, message);
}

/// Time left before `deadline`, or `None` once it has passed.
fn time_left(hub: &CommandHub, deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(hub.server.now())
        .filter(|left| !left.is_zero())
}

pub fn upgrade_main(hub: &mut CommandHub, client_token: Token) {
    hub.server.observe_unconfirmed_stopped_workers();
    if hub
        .server
        .workers
        .values()
        .any(|worker| !worker.exit_is_confirmed() && worker.exit_handle.is_none())
    {
        hub.fail_upgrade(client_token, HubError::MissingWorkerExitHandles.to_string());
        return;
    }

    let system = Rc::clone(&hub.server.system);
    // A candidate that cannot receive protocol 3 is refused here, before any
    // descriptor, key, journal or Hub state changes: there is no fallback to an
    // older transport, since a partial frame in a channel buffer may already
    // hold a protected value.
    if let Err(error) = system.probe_new_main(&hub.server.executable_path) {
        hub.fail_upgrade(client_token, error.to_string());
        return;
    }
    hub.notify_upgrade_processing(client_token);

    // One absolute deadline covers the payload write and read, PREPARED,
    // COMMIT and ACTIVATED.
    let handoff_timeout = Duration::from_secs(hub.server.config.worker_timeout.max(1) as u64);
    let deadline = system.now() + handoff_timeout;

    let upgrade_data = match hub.generate_upgrade_data(client_token) {
        Ok(data) => data,
        Err(error) => {
            hub.fail_upgrade(client_token, error.to_string());
            return;
        }
    };
    let expected_counts = upgrade_data.counts();
    let mut payload = match hub
        .export_protected_for_upgrade()
        .map_err(|error| error.to_string())
        .and_then(|protected| {
            UpgradePayload::encode(&upgrade_data, &protected).map_err(|error| error.to_string())
        }) {
        Ok(payload) => payload,
        Err(error) => {
            hub.fail_upgrade(client_token, error);
            return;
        }
    };

    if let Err(error) = hub.disable_cloexec_before_upgrade() {
        hub.fail_upgrade(client_token, error.to_string());
        return;
    }
    if let Err(error) = sd_notify::notify(sd_notify::STATE_RELOADING) {
        warn!(
            "could not notify systemd RELOADING=1 for main upgrade: {}",
            error
        );
    }

    let mut new_main = match system.launch_new_main(&hub.server.executable_path, &upgrade_data) {
        Ok(new_main) => new_main,
        Err(error) => {
            restore_cloexec_after_failed_upgrade(hub);
            close_reload_window_after_failed_upgrade();
            hub.fail_upgrade(
                client_token,
                format!("Could not start a new main process: {error}"),
            );
            return;
        }
    };
    // The Hub is still frozen. Use the same worker order as the JSON snapshot
    // to transfer the kernel handles alongside it.
    let exit_handles = upgrade_data
        .snapshot()
        .workers
        .iter()
        .filter(|worker| worker.has_exit_handle())
        .map(|worker| {
            hub.server.workers[&worker.token()]
                .exit_handle
                .as_ref()
                .expect("the frozen worker owns its snapshotted exit handle")
                .as_raw_fd()
        })
        .collect::<Vec<_>>();
    drop(upgrade_data);
    let new_main_pid = new_main.pid;

    let sent = system.send_payload(&mut new_main, &mut payload, &exit_handles, deadline);
    drop(payload);
    drop(new_main.transfer);
    if let Err(error) = sent {
        abort_before_commit(
            hub,
            client_token,
            new_main.confirmation,
            new_main_pid,
            format!("Upgrade of main process failed before commit: {error}"),
        );
        return;
    }
    let mut fork_confirmation_channel = new_main.confirmation;

    let Some(wait) = time_left(hub, deadline) else {
        abort_before_commit(
            hub,
            client_token,
            fork_confirmation_channel,
            new_main_pid,
            "Upgrade of main process failed before commit: handoff deadline exceeded".to_owned(),
        );
        return;
    };
    let prepared = system
        .read_handshake(&mut fork_confirmation_channel, wait)
        .map_err(|error| error.to_string())
        .and_then(|message| {
            validate_prepared(
                &message,
                expected_counts,
                exit_handles.len() as u64,
                UPGRADE_PROTOCOL_V3,
            )
        });
    if let Err(error) = prepared {
        abort_before_commit(
            hub,
            client_token,
            fork_confirmation_channel,
            new_main_pid,
            format!("Upgrade of main process failed before commit: {error}"),
        );
        return;
    }

    match hub.sigterm_pending() {
        Ok(false) => {}
        Ok(true) => {
            abort_before_commit(
                hub,
                client_token,
                fork_confirmation_channel,
                new_main_pid,
                "Main upgrade aborted before commit because SIGTERM is pending".to_owned(),
            );
            return;
        }
        Err(error) => {
            abort_before_commit(
                hub,
                client_token,
                fork_confirmation_channel,
                new_main_pid,
                format!("Main upgrade aborted before commit: could not inspect SIGTERM: {error}"),
            );
            return;
        }
    }

    let Some(wait) = time_left(hub, deadline) else {
        abort_before_commit(
            hub,
            client_token,
            fork_confirmation_channel,
            new_main_pid,
            "Main upgrade aborted before commit: handoff deadline exceeded".to_owned(),
        );
        return;
    };
    match commit_and_wait_for_activation(
        hub,
        &mut fork_confirmation_channel,
        wait,
        UPGRADE_PROTOCOL_V3,
        new_main_pid,
    ) {
        Ok(()) => info!(
            "replacement main {} activated; old main will exit without touching transferred descriptors",
            new_main_pid
        ),
        Err(error) => error!("{}; old main remains fenced and will stop", error),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        collections::{HashMap, VecDeque},
        net::SocketAddr,
        ops::ControlFlow,
        os::fd::IntoRawFd,
        rc::Rc,
        sync::mpsc,
        thread,
        time::Instant,
    };

    use std::sync::Arc;

    use mio::{Token, net::UnixListener};
    use prost::Message;
    use serde_json::Value;

    use super::{
        LegacyUpgradeData, StagedListeners, UPGRADE_PROTOCOL_V2, UPGRADE_PROTOCOL_V3,
        UpgradeCounts, UpgradeData, UpgradeHandshake, UpgradeServerState, UpgradeSnapshot,
        UpgradeStage, UpgradeWorkerProgress, UpgradeWorkerTask, active_listener_manifest,
        commit_and_wait_for_activation, listener_manifest, reconcile_legacy_listeners,
        upgrade_main, validate_listener_manifest, validate_prepared,
    };
    use crate::command::{
        rollback::RollbackLedgerSnapshot,
        server::{CommandHub, PeerCred, ServerState, WorkerId},
        sessions::ClientSession,
        system::{
            PreparedMain, System, UpgradeError,
            tests::{NEW_MAIN_PID, Scripted, UpgradeFailure, scripted_hub},
        },
        tasks::{GatheringTask, TaskRestoreTiming, TaskSnapshotTiming},
    };
    use sozu_command_lib::channel::Channel;
    use sozu_command_lib::{
        config::Config,
        scm_socket::{Listeners, validate_listener_batch},
        state::ConfigState,
    };
    use sozu_command_lib::{
        proto::command::{
            HttpListenerConfig, Request, Response, ResponseStatus, RunState, WorkerResponse,
        },
        ready::Ready,
    };

    /// A snapshot to encode and decode. Nothing holds its descriptors, they are numbers only: a
    /// test that has a main process use them puts descriptors of its own in their place.
    pub(crate) fn sample_upgrade_data() -> UpgradeData {
        UpgradeData::new(UpgradeSnapshot {
            command_socket_fd: 11,
            config: Config::default(),
            captured_monotonic_nanos: 1,
            server_state: UpgradeServerState::Running,
            next_client_id: 12,
            next_session_id: 13,
            next_task_id: 14,
            next_worker_id: 15,
            upgrade_client_token: 1,
            clients: Vec::new(),
            workers: Vec::new(),
            event_subscribers: Vec::new(),
            in_flight: HashMap::new(),
            tasks: HashMap::new(),
            queued_tasks: HashMap::new(),
            pending_audit_events: VecDeque::new(),
            state: ConfigState::new(),
            boot_generation: 16,
            events_socket_fd: Some(17),
            events_sequence: 18,
            events_counted_since: Some(1_798_883_899_000),
            rollbacks: RollbackLedgerSnapshot::default(),
            loaded_state_file: None,
        })
    }

    #[test]
    fn legacy_flat_upgrade_payload_deserializes_without_v2_envelope() {
        let payload = serde_json::json!({
            "command_socket_fd": 11,
            "config": Config::default(),
            "next_client_id": 12,
            "next_session_id": 13,
            "next_task_id": 14,
            "next_worker_id": 15,
            "workers": [{
                "channel_fd": 16,
                "pid": 17,
                "id": 18,
                "run_state": RunState::Stopping,
                "scm_fd": 19
            }],
            "state": ConfigState::new()
        });
        assert!(payload.get("protocol").is_none());
        assert!(payload.get("snapshot").is_none());

        let parsed: LegacyUpgradeData =
            serde_json::from_value(payload).expect("the legacy flat DTO should deserialize");
        assert_eq!(parsed.command_socket_fd, 11);
        assert_eq!(parsed.next_client_id, 12);
        assert_eq!(parsed.next_session_id, 13);
        assert_eq!(parsed.next_task_id, 14);
        assert_eq!(parsed.next_worker_id, 15);
        assert_eq!(parsed.boot_generation, 0);
        assert_eq!(parsed.workers.len(), 1);
        assert_eq!(parsed.workers[0].channel_fd, 16);
        assert_eq!(parsed.workers[0].pid, 17);
        assert_eq!(parsed.workers[0].id, 18);
        assert_eq!(parsed.workers[0].run_state, RunState::Stopping);
        assert_eq!(parsed.workers[0].scm_fd, 19);
    }

    #[test]
    fn prepared_requires_exact_stage_protocol_and_snapshot_counts() {
        let counts = UpgradeCounts {
            clients: 1,
            workers: 2,
            tasks: 3,
            routes: 4,
            buffered_bytes: 5,
            pending_requests: 6,
        };
        let prepared = UpgradeHandshake::prepared(counts, UPGRADE_PROTOCOL_V2, counts.workers);
        let validate = |message: &UpgradeHandshake| {
            validate_prepared(message, counts, counts.workers, UPGRADE_PROTOCOL_V2)
        };
        assert!(validate(&prepared).is_ok());

        let mut wrong_stage = prepared.clone();
        wrong_stage.stage = UpgradeStage::Activated as i32;
        assert!(validate(&wrong_stage).is_err());

        let mut wrong_protocol = prepared.clone();
        wrong_protocol.protocol += 1;
        assert!(validate(&wrong_protocol).is_err());

        for field in 0..6 {
            let mut wrong_counts = prepared.clone();
            match field {
                0 => wrong_counts.clients += 1,
                1 => wrong_counts.workers += 1,
                2 => wrong_counts.tasks += 1,
                3 => wrong_counts.routes += 1,
                4 => wrong_counts.buffered_bytes += 1,
                5 => wrong_counts.pending_requests += 1,
                _ => unreachable!(),
            }
            assert!(
                validate(&wrong_counts).is_err(),
                "PREPARED count field {field} was not validated"
            );
        }
    }

    #[test]
    fn older_candidate_prepared_without_exit_handles_is_refused() {
        let counts = UpgradeCounts {
            workers: 2,
            ..UpgradeCounts::default()
        };
        // This is the same acknowledgement an older v3 receiver sends after
        // reading the frame with ordinary reads that discard SCM_RIGHTS.
        let protocol = super::UPGRADE_PROTOCOL_V3;
        let mut prepared = UpgradeHandshake::prepared(counts, protocol, 0);
        for incomplete in [None, Some(0), Some(1), Some(3)] {
            prepared.worker_exit_handles = incomplete;
            assert!(validate_prepared(&prepared, counts, 2, protocol).is_err());
        }
        prepared.worker_exit_handles = Some(2);
        assert!(validate_prepared(&prepared, counts, 2, protocol).is_ok());

        // With retained stopped records, zero handles is valid only when the
        // receiver explicitly acknowledges the new contract.
        prepared.worker_exit_handles = None;
        assert!(validate_prepared(&prepared, counts, 0, protocol).is_err());
        let workerless = UpgradeCounts::default();
        let mut prepared = UpgradeHandshake::prepared(workerless, protocol, 0);
        prepared.worker_exit_handles = None;
        assert!(validate_prepared(&prepared, workerless, 0, protocol).is_ok());
        prepared.worker_exit_handles = Some(1);
        assert!(validate_prepared(&prepared, workerless, 0, protocol).is_err());
        let prepared = UpgradeHandshake::prepared(counts, protocol, 0);
        use prost::Message;
        let roundtrip = UpgradeHandshake::decode(prepared.encode_to_vec().as_slice())
            .expect("decode an explicit zero");
        assert!(validate_prepared(&roundtrip, counts, 0, protocol).is_ok());
    }

    fn test_hub() -> CommandHub {
        let directory = tempfile::tempdir().expect("create command-hub tempdir");
        let listener =
            UnixListener::bind(directory.path().join("sozu.sock")).expect("bind command listener");
        CommandHub::new(listener, None, Config::default(), "sozu".to_owned())
            .expect("create command Hub")
    }

    #[test]
    fn legacy_worker_handoff_preflight_counts_only_active_listeners() {
        let mut state = ConfigState::new();
        for index in 0_u16..201 {
            let address = SocketAddr::from(([127, 0, 0, 1], 10_000 + index));
            let listener = HttpListenerConfig {
                address: address.into(),
                active: index < 200,
                ..Default::default()
            };
            state
                .http_listeners
                .insert(listener.listener_key(), listener);
        }

        validate_listener_batch(&active_listener_manifest(&state))
            .expect("200 active listeners fit the legacy descriptor envelope");

        state
            .http_listeners
            .values_mut()
            .find(|listener| !listener.active)
            .expect("one listener starts inactive")
            .active = true;
        assert!(
            validate_listener_batch(&active_listener_manifest(&state)).is_err(),
            "201 active listeners must be refused before a legacy worker is asked to hand them off"
        );
    }

    /// Listen on `address`, which nothing should hold any more. A child forked by another
    /// test can still have a copy of the descriptor that did, until it calls exec.
    fn bind_once_free(address: std::net::SocketAddr) -> std::io::Result<std::net::TcpListener> {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match std::net::TcpListener::bind(address) {
                Err(error)
                    if error.kind() == std::io::ErrorKind::AddrInUse
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                bound => return bound,
            }
        }
    }

    #[test]
    fn legacy_reconciliation_forwards_original_tcp_and_udp_queues() {
        use std::{
            net::{TcpListener, TcpStream, UdpSocket},
            os::{
                fd::{AsRawFd, FromRawFd},
                unix::net::UnixStream,
            },
        };

        use sozu_command_lib::scm_socket::ScmSocket;

        let retained = TcpListener::bind("127.0.0.1:0").unwrap();
        retained.set_nonblocking(true).unwrap();
        let retained_addr = super::ListenerKey::from(retained.local_addr().unwrap());
        let queued = TcpStream::connect(retained.local_addr().unwrap()).unwrap();

        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_nonblocking(true).unwrap();
        let udp_addr = super::ListenerKey::from(udp.local_addr().unwrap());
        let udp_client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let payload = b"queued before handoff";
        udp_client
            .send_to(payload, udp.local_addr().unwrap())
            .unwrap();

        let removed = TcpListener::bind("127.0.0.1:0").unwrap();
        let removed_addr = removed.local_addr().unwrap();
        let added = TcpListener::bind("127.0.0.1:0").unwrap();
        let added_addr = added.local_addr().unwrap();

        let returned = Listeners {
            http: vec![
                (retained_addr.to_owned(), retained.as_raw_fd()),
                (removed_addr.into(), removed.as_raw_fd()),
            ],
            udp: vec![(udp_addr.to_owned(), udp.as_raw_fd())],
            ..Listeners::default()
        };
        let requested = listener_manifest(&returned);
        let (old_worker, main) = UnixStream::pair().unwrap();
        let old_scm = ScmSocket::new(old_worker.as_raw_fd()).unwrap();
        let main_scm = ScmSocket::new(main.as_raw_fd()).unwrap();
        old_scm.send_listeners(&returned).unwrap();
        drop((retained, removed, udp));

        let mut current = [
            vec![retained_addr.to_owned(), added_addr.into()],
            vec![],
            vec![],
            vec![udp_addr.to_owned()],
        ];
        current[0].sort_unstable();
        let staged = StagedListeners(Some(main_scm.receive_listener_batch().unwrap()));
        let filtered = StagedListeners(Some(
            reconcile_legacy_listeners(staged, Some(&requested), &current).unwrap(),
        ));

        // Use the same batched SCM transport as replacement worker bootstrap.
        let (main, replacement) = UnixStream::pair().unwrap();
        let main_scm = ScmSocket::new(main.as_raw_fd()).unwrap();
        let replacement_scm = ScmSocket::new(replacement.as_raw_fd()).unwrap();
        main_scm
            .send_listener_batches(
                filtered.as_listeners(),
                Instant::now() + std::time::Duration::from_secs(5),
            )
            .unwrap();
        drop(filtered);
        let mut received =
            StagedListeners(Some(replacement_scm.receive_listener_batches().unwrap()));
        assert_eq!(received.as_listeners().http.len(), 1);
        assert_eq!(received.as_listeners().udp.len(), 1);

        let received = received.0.as_mut().unwrap();
        let tcp_fd = received.get_http(&retained_addr).unwrap();
        let udp_fd = received.get_udp(&udp_addr).unwrap();
        // SAFETY: get_http and get_udp removed ownership from the staged frame.
        let listener = unsafe { TcpListener::from_raw_fd(tcp_fd) };
        let udp = unsafe { UdpSocket::from_raw_fd(udp_fd) };
        let (_, peer) = listener.accept().expect("original TCP queue survived SCM");
        assert_eq!(peer, queued.local_addr().unwrap());
        let mut buffer = [0; 64];
        let (size, peer) = udp
            .recv_from(&mut buffer)
            .expect("original UDP queue survived SCM");
        assert_eq!(&buffer[..size], payload);
        assert_eq!(peer, udp_client.local_addr().unwrap());

        bind_once_free(removed_addr).expect("the removed listening descriptor was closed");
        drop(added);
        bind_once_free(added_addr).expect("the newly active address can bind normally");
    }

    /// A TCP listener and a UDP socket bound to the same loopback address, so
    /// that a descriptor's address alone cannot tell them apart. The kernel
    /// picks the TCP port without looking at UDP, and another test running
    /// in parallel may hold that port in UDP: `UdpSocket::bind` then fails
    /// with `AddrInUse` (seen in CI, fips cell). Such a port is skipped for a
    /// fresh one rather than failing the test.
    fn tcp_and_udp_on_one_loopback_port() -> (std::net::TcpListener, std::net::UdpSocket) {
        use std::{
            io::ErrorKind,
            net::{TcpListener, UdpSocket},
        };

        const ATTEMPTS: usize = 64;
        for _ in 0..ATTEMPTS {
            let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = tcp.local_addr().unwrap();
            match UdpSocket::bind(address) {
                Ok(udp) => {
                    assert_eq!(udp.local_addr().unwrap(), address);
                    return (tcp, udp);
                }
                Err(error) if error.kind() == ErrorKind::AddrInUse => continue,
                Err(error) => panic!("binding UDP on {address}: {error}"),
            }
        }
        panic!("no loopback port was free in both TCP and UDP in {ATTEMPTS} attempts");
    }

    #[test]
    fn legacy_reconciliation_rejects_unproven_or_mislabeled_descriptors() {
        use std::net::TcpListener;

        let (tcp, udp) = tcp_and_udp_on_one_loopback_port();
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        let key = super::ListenerKey::from(tcp.local_addr().unwrap());
        let requested = [vec![key], vec![], vec![], vec![]];
        for (fd, original) in [
            (tcp.try_clone().unwrap().into_raw_fd(), None),
            (other.into_raw_fd(), Some(&requested)),
            (udp.into_raw_fd(), Some(&requested)),
        ] {
            let returned = Listeners {
                http: vec![(requested[0][0].to_owned(), fd)],
                ..Listeners::default()
            };
            assert!(
                reconcile_legacy_listeners(StagedListeners(Some(returned)), original, &requested)
                    .is_err()
            );
        }
    }

    /// A worker of an older version puts a label on each socket that it hands back, and the
    /// next worker serves the listener that this label names. The kernel has to agree.
    ///
    /// To SEE THIS RED, drop one of the conditions of `legacy_socket_matches`.
    #[cfg(target_os = "linux")]
    #[test]
    fn legacy_reconciliation_asks_the_kernel_what_each_socket_is() {
        use std::{
            net::TcpListener,
            os::{fd::OwnedFd, unix::net::UnixStream},
        };

        use socket2::{Domain, Socket, Type};

        use super::ListenerKey;

        let at = |ip: [u8; 4], port: u16| ListenerKey::from(SocketAddr::from((ip, port)));
        let listening = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listening.local_addr().unwrap();
        let copy = || OwnedFd::from(listening.try_clone().unwrap());
        let bound = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        bound
            .bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())
            .unwrap();
        let bound_to = bound.local_addr().unwrap().as_socket().unwrap();
        let unbound = Socket::new(Domain::IPV4, Type::DGRAM, None).unwrap();
        let (unix, _peer) = UnixStream::pair().unwrap();

        let of_another_ip = at([127, 0, 0, 2], address.port());
        let of_an_interface = ListenerKey::new(address, Some("lo"));
        for (socket, key, fd, is_udp, is_taken) in [
            ("the right one", address.into(), copy(), false, true),
            ("on any port", at([127, 0, 0, 1], 0), copy(), false, true),
            ("on another IP", of_another_ip, copy(), false, false),
            ("on no interface", of_an_interface, copy(), false, false),
            ("that is deaf", bound_to.into(), bound.into(), false, false),
            ("on no port", at([0; 4], 0), unbound.into(), true, false),
            ("of no IP", address.into(), unix.into(), false, false),
        ] {
            let mut returned = Listeners::default();
            let entries = if is_udp {
                &mut returned.udp
            } else {
                &mut returned.http
            };
            entries.push((key, fd.into_raw_fd()));
            let manifest = listener_manifest(&returned);
            let staged = StagedListeners(Some(returned));
            let taken = reconcile_legacy_listeners(staged, Some(&manifest), &manifest)
                .map(|listeners| StagedListeners(Some(listeners)));
            assert_eq!(taken.is_ok(), is_taken, "a socket {socket}");
            if let Err(reason) = taken {
                assert!(reason.contains("does not match"), "{socket}: {reason}");
            }
        }
    }

    #[test]
    fn batched_worker_handoff_manifest_is_exact_per_listener_protocol() {
        let mut state = ConfigState::new();
        let address = SocketAddr::from(([127, 0, 0, 1], 10_000));
        let listener = HttpListenerConfig {
            address: address.into(),
            active: true,
            ..Default::default()
        };
        state
            .http_listeners
            .insert(listener.listener_key(), listener);

        let mut received = active_listener_manifest(&state);
        validate_listener_manifest(&state, &received)
            .expect("the exact active listener manifest must be accepted");
        let entry = received.http.pop().expect("one HTTP listener");
        received.tcp.push(entry);
        assert!(
            validate_listener_manifest(&state, &received).is_err(),
            "moving the same key and FD count to another protocol must be rejected"
        );
    }

    #[test]
    fn dropping_staged_listener_batches_closes_every_received_descriptor() {
        use std::io::{ErrorKind, Write as _};

        let (owned, mut peer) = std::os::unix::net::UnixStream::pair().expect("create descriptor");
        let fd = owned.into_raw_fd();
        let key = "127.0.0.1:10000".parse().expect("parse listener key");
        {
            let _staged = StagedListeners(Some(Listeners {
                http: vec![(key, fd)],
                ..Listeners::default()
            }));
        }

        // Observe the original socket through its peer. Another test may
        // already have reused the closed descriptor number.
        assert_eq!(
            peer.write(&[1])
                .expect_err("the staged socket must be closed")
                .kind(),
            ErrorKind::BrokenPipe,
        );
    }

    fn upgradable_config() -> Config {
        Config {
            worker_timeout: 10,
            command_buffer_size: 4096,
            max_command_buffer_size: 65536,
            ..Config::default()
        }
    }

    /// A main process with one client, whose upgrade fails at `failure`, once
    /// the client has asked for it.
    fn upgrade_failing_at(
        failure: Option<UpgradeFailure>,
    ) -> (Rc<Scripted>, CommandHub, Channel<Request, Response>) {
        let (system, mut hub) = scripted_hub(upgradable_config());
        hub.handle_sigterm().expect("the signal is watched");
        let (peer, accepted) = mio::net::UnixStream::pair().expect("a client");
        hub.register_client(accepted);
        system.upgrade_failure.set(failure);
        let client = hub.only_client_token();
        upgrade_main(&mut hub, client);
        (system, hub, Channel::new(peer, 4096, 65536))
    }

    /// Until COMMIT, whatever goes wrong leaves the old main process in service:
    /// the new one is killed, the descriptors it would have inherited close on
    /// `exec` again, and the client is told why.
    ///
    /// TO SEE THIS RED: in `abort_before_commit`, delete any of its calls.
    #[test]
    fn an_upgrade_that_fails_before_commit_leaves_the_old_main_in_service() {
        for (failure, reason) in [
            (UpgradeFailure::Probe, "did not answer the protocol probe"),
            (UpgradeFailure::Launch, "Could not start a new main process"),
            (UpgradeFailure::Payload, "truncated payload"),
            (UpgradeFailure::SlowPayload, "handoff deadline exceeded"),
            (UpgradeFailure::Prepared, "Timeout is reached: 10s"),
            (UpgradeFailure::Counts, "unexpected child PREPARED message"),
            (UpgradeFailure::Sigterm, "SIGTERM is pending"),
            (UpgradeFailure::SlowPrepared, "handoff deadline exceeded"),
        ] {
            let (system, mut hub, mut peer) = upgrade_failing_at(Some(failure));
            assert_eq!(hub.server.run_state, ServerState::Running, "{failure:?}");
            assert!(!hub.server.upgrading, "{failure:?}");
            let killed: &[_] = match failure {
                UpgradeFailure::Probe | UpgradeFailure::Launch => &[],
                _ => &[NEW_MAIN_PID],
            };
            assert_eq!(*system.killed.borrow(), killed, "{failure:?}");
            let token = hub.only_client_token();
            let (_, client) = hub.get_client_mut(&token).expect("the client is there");
            // SAFETY: F_GETFD only reads a flag of a descriptor the client owns.
            let flags = unsafe { libc::fcntl(client.channel.fd(), libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC, "{failure:?}");
            let stops = hub.sigterm_pending().expect("the signal is watched");
            assert_eq!(stops, failure == UpgradeFailure::Sigterm, "{failure:?}");

            assert_eq!(hub.turn(), ControlFlow::Continue(()), "{failure:?}");
            peer.handle_events(Ready::READABLE);
            let answer = crate::command::sessions::extract_messages(&mut peer)
                .pop()
                .expect("the client is answered");
            assert_eq!(answer.status(), ResponseStatus::Failure, "{failure:?}");
            assert!(answer.message.contains(reason), "{failure:?}: {answer:?}");
        }
    }

    /// From COMMIT on, the old main process stops, whether or not the new one
    /// says that it took over, and leaves the answer to it.
    ///
    /// TO SEE THIS RED: in `upgrade_main`, call `abort_before_commit` if
    /// `commit_and_wait_for_activation` fails.
    #[test]
    fn an_upgrade_that_reaches_commit_never_gives_the_service_back() {
        for failure in [None, Some(UpgradeFailure::Activated)] {
            let (system, hub, mut peer) = upgrade_failing_at(failure);
            assert_eq!(hub.server.run_state, ServerState::Stopping, "{failure:?}");
            assert!(hub.server.upgrading, "{failure:?}");
            assert!(system.killed.borrow().is_empty(), "{failure:?}");
            peer.handle_events(Ready::READABLE);
            let told = crate::command::sessions::extract_messages(&mut peer);
            assert!(told.is_empty(), "{failure:?}: {told:?}");
        }
    }

    /// The new main process watches `SIGTERM` before it answers PREPARED, and
    /// takes over only once it is told COMMIT.
    ///
    /// TO SEE THIS RED: in `PreparedMain::prepare` (`crates/bin/src/upgrade.rs`),
    /// delete the call to `handle_sigterm`; in `PreparedMain::take_over`, go on
    /// whatever `read_handshake` returns.
    #[test]
    fn a_new_main_takes_over_only_on_commit() {
        for committed in [true, false] {
            let (_, mut hub) = scripted_hub(upgradable_config());
            let (peer, accepted) = mio::net::UnixStream::pair().expect("a client");
            hub.register_client(accepted);
            let data = hub
                .generate_upgrade_data(hub.only_client_token())
                .expect("a snapshot");
            // The descriptors that the snapshot names now belong to the new main.
            std::mem::forget(hub);

            let system = Rc::new(Scripted::default());
            let (mut old_main, mut confirmation) =
                Channel::generate(4096, 65536).expect("a pair of channels");
            confirmation.blocking().expect("a blocking channel");
            let new_main = PreparedMain::prepare(
                Rc::clone(&system) as Rc<dyn System>,
                confirmation,
                data,
                None,
                Vec::new(),
                UPGRADE_PROTOCOL_V3,
                None,
            )
            .expect("the new main is prepared");
            assert!(system.sigterm.borrow().is_some(), "the signal is watched");
            let prepared = old_main.read_message().expect("PREPARED");
            assert_eq!(prepared.stage(), UpgradeStage::Prepared);

            let mut peer = Channel::<Request, Response>::new(peer, 4096, 65536);
            if committed {
                old_main
                    .write_message(&UpgradeHandshake::new(
                        UpgradeStage::Commit,
                        UPGRADE_PROTOCOL_V3,
                    ))
                    .expect("COMMIT leaves");
                let mut hub = new_main.take_over().expect("the new main takes over");
                let activated = old_main.read_message().expect("ACTIVATED");
                assert_eq!(activated.stage(), UpgradeStage::Activated);
                assert_eq!(hub.turn(), ControlFlow::Continue(()));
                peer.handle_events(Ready::READABLE);
                let answer = crate::command::sessions::extract_messages(&mut peer)
                    .pop()
                    .expect("the client is answered");
                assert_eq!(answer.status(), ResponseStatus::Ok, "{answer:?}");
            } else {
                drop(old_main);
                assert!(matches!(
                    new_main.take_over(),
                    Err(UpgradeError::SendConfirmation { .. })
                ));
            }
        }
    }

    #[test]
    fn commit_write_failure_leaves_the_old_hub_irreversibly_fenced() {
        let mut hub = test_hub();
        let (mut parent, peer): (
            Channel<UpgradeHandshake, UpgradeHandshake>,
            Channel<UpgradeHandshake, UpgradeHandshake>,
        ) = Channel::generate(4096, 65536).expect("create handshake channel");
        drop(peer);

        let result = commit_and_wait_for_activation(
            &mut hub,
            &mut parent,
            std::time::Duration::from_millis(10),
            UPGRADE_PROTOCOL_V2,
            4242,
        );

        assert!(result.is_err(), "closed peer must reject COMMIT");
        assert_eq!(hub.server.run_state, ServerState::Stopping);
        assert!(hub.server.upgrading, "old Hub must stay fenced");
    }

    #[test]
    fn activated_eof_after_a_complete_commit_never_unfences_the_old_hub() {
        let mut hub = test_hub();
        let (mut parent, mut child): (
            Channel<UpgradeHandshake, UpgradeHandshake>,
            Channel<UpgradeHandshake, UpgradeHandshake>,
        ) = Channel::generate(4096, 65536).expect("create handshake channel");
        let child = thread::spawn(move || {
            child.blocking().expect("make child handshake blocking");
            let message = child.read_message().expect("child must receive COMMIT");
            assert_eq!(message.stage(), UpgradeStage::Commit);
            assert_eq!(message.protocol, u32::from(UPGRADE_PROTOCOL_V2));
            // Drop without ACTIVATED to model a post-COMMIT child failure.
        });

        let result = commit_and_wait_for_activation(
            &mut hub,
            &mut parent,
            std::time::Duration::from_secs(1),
            UPGRADE_PROTOCOL_V2,
            4242,
        );
        child.join().expect("child handshake witness");

        assert!(result.is_err(), "missing ACTIVATED must fail-stop");
        assert_eq!(hub.server.run_state, ServerState::Stopping);
        assert!(hub.server.upgrading, "old Hub must stay fenced");
    }

    #[test]
    fn activated_timeout_after_a_complete_commit_never_unfences_the_old_hub() {
        let mut hub = test_hub();
        let (mut parent, mut child): (
            Channel<UpgradeHandshake, UpgradeHandshake>,
            Channel<UpgradeHandshake, UpgradeHandshake>,
        ) = Channel::generate(4096, 65536).expect("create handshake channel");
        let (commit_seen_tx, commit_seen_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let child = thread::spawn(move || {
            child.blocking().expect("make child handshake blocking");
            let message = child.read_message().expect("child must receive COMMIT");
            assert_eq!(message.stage(), UpgradeStage::Commit);
            commit_seen_tx.send(()).expect("publish COMMIT witness");
            release_rx.recv().expect("hold the child without ACTIVATED");
        });

        let result = commit_and_wait_for_activation(
            &mut hub,
            &mut parent,
            std::time::Duration::from_millis(20),
            UPGRADE_PROTOCOL_V2,
            4242,
        );
        commit_seen_rx
            .recv()
            .expect("the child must have received COMMIT before the timeout");
        release_tx.send(()).expect("release child witness");
        child.join().expect("child handshake witness");

        assert!(result.is_err(), "missing ACTIVATED must time out");
        assert_eq!(hub.server.run_state, ServerState::Stopping);
        assert!(hub.server.upgrading, "old Hub must stay fenced");
    }

    /// The events listener's descriptor and the publication counter must
    /// survive the re-exec, or an upgraded main would re-bind the socket — and
    /// a rollback, which leaves the OLD main running, would strand that main's
    /// listener on an inode this process had already unlinked.
    #[test]
    fn the_events_listener_fd_and_sequence_round_trip_through_the_snapshot() {
        let encoded = serde_json::to_value(sample_upgrade_data()).unwrap();
        let snapshot = encoded.get("snapshot").expect("the v2 envelope");

        assert_eq!(snapshot.get("events_socket_fd"), Some(&Value::from(17)));
        assert_eq!(snapshot.get("events_sequence"), Some(&Value::from(18)));

        let parsed = serde_json::from_value::<UpgradeData>(encoded)
            .expect("the snapshot must round-trip")
            .into_snapshot()
            .expect("a valid snapshot");
        assert_eq!(parsed.events_socket_fd, Some(17));
        assert_eq!(parsed.events_sequence, 18);
        assert_eq!(parsed.events_counted_since, Some(1_798_883_899_000));
    }

    /// A main process predating the feature writes neither field. Its snapshot
    /// must still parse: `events_socket_fd: None` then means "bind it
    /// yourself", which is safe in that direction because no old listener
    /// exists to orphan.
    #[test]
    fn a_snapshot_without_the_events_fields_parses() {
        let mut encoded = serde_json::to_value(sample_upgrade_data()).unwrap();
        let snapshot = encoded
            .get_mut("snapshot")
            .and_then(Value::as_object_mut)
            .expect("the v2 envelope");
        assert!(snapshot.remove("events_socket_fd").is_some());
        assert!(snapshot.remove("events_sequence").is_some());
        assert!(snapshot.remove("events_counted_since").is_some());

        let parsed = serde_json::from_value::<UpgradeData>(encoded)
            .expect("an older snapshot must still parse")
            .into_snapshot()
            .expect("a valid snapshot");
        assert_eq!(parsed.events_socket_fd, None);
        assert_eq!(parsed.events_sequence, 0);
        assert_eq!(parsed.events_counted_since, None);
    }
    #[test]
    fn v2_upgrade_wire_has_an_incompatible_top_level_envelope() {
        let encoded = serde_json::to_value(sample_upgrade_data()).unwrap();

        assert_eq!(encoded.get("protocol"), Some(&Value::from(2)));
        assert!(encoded.get("snapshot").is_some());
        assert!(encoded.get("command_socket_fd").is_none());
    }

    #[test]
    fn handshake_wire_distinguishes_prepared_commit_and_activated() {
        for stage in [
            UpgradeStage::Prepared,
            UpgradeStage::Commit,
            UpgradeStage::Activated,
        ] {
            let encoded = UpgradeHandshake::new(stage, UPGRADE_PROTOCOL_V2).encode_to_vec();
            let decoded = UpgradeHandshake::decode(encoded.as_slice()).unwrap();
            assert_eq!(decoded.stage(), stage);
            assert_eq!(decoded.protocol, u32::from(UPGRADE_PROTOCOL_V2));
        }
    }

    #[test]
    fn both_upgrade_worker_phases_round_trip_without_running_the_completed_callback() {
        let now = Instant::now();
        let timing = TaskSnapshotTiming { now };
        let tasks = [
            UpgradeWorkerTask {
                client_token: Some(Token(7)),
                progress: UpgradeWorkerProgress::RequestingListenSockets {
                    old_worker_token: Token(8),
                    old_worker_id: 9,
                    manifest: Some([
                        vec!["127.0.0.1:8080".parse().unwrap()],
                        vec![],
                        vec![],
                        vec![],
                    ]),
                },
                ok: 1,
                errors: 0,
                responses: Vec::new(),
                expected_responses: 1,
            },
            UpgradeWorkerTask {
                client_token: Some(Token(10)),
                progress: UpgradeWorkerProgress::StopOldActivateNew {
                    old_worker_id: 11,
                    new_worker_id: 12,
                },
                ok: 3,
                errors: 1,
                responses: Vec::new(),
                expected_responses: 4,
            },
        ];

        for task in tasks {
            let snapshot = task.snapshot(timing).expect("worker task should snapshot");
            let expected = serde_json::to_value(&snapshot).expect("snapshot should serialize");
            let restored = snapshot
                .restore(TaskRestoreTiming {
                    now,
                    handoff_elapsed: std::time::Duration::ZERO,
                })
                .expect("snapshot should restore directly");
            let actual = serde_json::to_value(
                restored
                    .snapshot(timing)
                    .expect("restored task should snapshot again"),
            )
            .expect("restored snapshot should serialize");
            assert_eq!(actual, expected);
        }
    }

    fn worker_response(id: &str, status: ResponseStatus, message: &str) -> WorkerResponse {
        WorkerResponse {
            id: id.to_owned(),
            status: status.into(),
            message: message.to_owned(),
            content: None,
        }
    }

    /// Runs the `StopOldActivateNew` completion of `upgrade --worker 11` (new
    /// worker 12) over `responses` and returns the single terminal answer its
    /// client receives, at the deadline if it `timed_out`. The arm reads no
    /// worker session, so no worker process is registered.
    fn finish_stop_old_activate_new(
        timed_out: bool,
        responses: Vec<(WorkerId, WorkerResponse)>,
    ) -> Response {
        let mut hub = test_hub();
        let (channel, mut peer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(4096, 65536).expect("create client channels");
        let mut client = ClientSession::new(
            channel,
            1,
            Token(1),
            PeerCred::default(),
            None,
            None,
            Arc::from("/tmp/sozu-upgrade-worker-test.sock"),
        );
        let ok = responses
            .iter()
            .filter(|(_, response)| response.status == ResponseStatus::Ok as i32)
            .count();
        let task = Box::new(UpgradeWorkerTask {
            client_token: Some(client.token),
            progress: UpgradeWorkerProgress::StopOldActivateNew {
                old_worker_id: 11,
                new_worker_id: 12,
            },
            ok,
            errors: responses.len() - ok,
            expected_responses: responses.len(),
            responses,
        });

        task.on_finish(&mut hub.server, &mut Some(&mut client), timed_out);

        client.channel.handle_events(Ready::WRITABLE);
        client.channel.run().expect("client response should flush");
        peer.handle_events(Ready::READABLE);
        peer.run().expect("peer should buffer the client response");
        let response = peer
            .read_message()
            .expect("the task must answer its client");
        assert!(
            peer.read_message().is_err(),
            "the task must answer its client exactly once"
        );
        response
    }

    /// The old worker exits without answering its `SoftStop`:
    /// `CommandHub::fail_in_flight_requests_of_worker` synthesizes a failure
    /// for it. The client used to read "Upgrade successful".
    #[test]
    fn upgrade_worker_reports_an_old_worker_closing_before_its_soft_stop_as_a_failure() {
        let response = finish_stop_old_activate_new(
            false,
            vec![
                (
                    11,
                    worker_response(
                        "UPGRADE-11-0",
                        ResponseStatus::Failure,
                        "worker 11 closed before answering",
                    ),
                ),
                (12, worker_response("UPGRADE-12-1", ResponseStatus::Ok, "")),
                (12, worker_response("UPGRADE-12-2", ResponseStatus::Ok, "")),
            ],
        );

        assert_eq!(
            response.status,
            ResponseStatus::Failure as i32,
            "{response:?}"
        );
        assert!(
            response.message.contains("old worker 11")
                && response
                    .message
                    .contains("worker 11 closed before answering"),
            "the failure must name the old worker and its reason: {response:?}"
        );
        assert!(
            response.message.contains("new worker 12 is serving"),
            "the new worker activated fully and must be reported serving: {response:?}"
        );
    }

    /// A rejected activation of the new worker used to be ignored and
    /// reported as "finished activation of new worker".
    #[test]
    fn upgrade_worker_reports_a_failed_new_worker_activation_as_a_failure() {
        let response = finish_stop_old_activate_new(
            false,
            vec![
                (11, worker_response("UPGRADE-11-0", ResponseStatus::Ok, "")),
                (12, worker_response("UPGRADE-12-1", ResponseStatus::Ok, "")),
                (
                    12,
                    worker_response(
                        "UPGRADE-12-2",
                        ResponseStatus::Failure,
                        "could not activate listener 127.0.0.1:8080",
                    ),
                ),
            ],
        );

        assert_eq!(
            response.status,
            ResponseStatus::Failure as i32,
            "{response:?}"
        );
        assert!(
            response.message.contains("new worker 12")
                && response
                    .message
                    .contains("could not activate listener 127.0.0.1:8080"),
            "the failure must name the new worker and its reason: {response:?}"
        );
        assert!(
            !response.message.contains("is serving"),
            "a partially activated worker must not be reported serving: {response:?}"
        );
    }

    /// The old worker can drain its sessions for longer than the client waits, after a
    /// handoff in several messages. The client is never told that the upgrade succeeded.
    ///
    /// TO SEE THIS RED: in the `StopOldActivateNew` arm of `UpgradeWorkerTask::on_finish`,
    /// do not look at `timed_out`.
    #[test]
    fn upgrade_worker_reports_an_old_worker_that_drains_at_the_deadline_as_a_failure() {
        let response = finish_stop_old_activate_new(true, vec![]);

        assert_eq!(response.status(), ResponseStatus::Failure, "{response:?}");
        let reason = "worker 11 did not confirm completion of its soft stop";
        assert!(response.message.contains(reason), "{response:?}");
    }

    #[test]
    fn upgrade_worker_reports_success_when_both_workers_answer_ok() {
        let response = finish_stop_old_activate_new(
            false,
            vec![
                (11, worker_response("UPGRADE-11-0", ResponseStatus::Ok, "")),
                (12, worker_response("UPGRADE-12-1", ResponseStatus::Ok, "")),
                (12, worker_response("UPGRADE-12-2", ResponseStatus::Ok, "")),
            ],
        );

        assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");
        assert_eq!(
            response.message,
            "Upgrade successful:\n- finished soft stop of worker 11\n- finished activation of new worker 12"
        );
    }

    #[test]
    fn reversible_rollback_does_not_resume_ingress_during_supervisor_shutdown() {
        let mut hub = test_hub();
        let (channel, _peer) =
            Channel::generate_nonblocking(4096, 65536).expect("worker command channel");
        let (scm, _scm_peer) = std::os::unix::net::UnixStream::pair().expect("worker SCM pair");
        let scm = sozu_command_lib::scm_socket::ScmSocket::new(scm.into_raw_fd())
            .expect("worker SCM socket");
        let worker = hub
            .server
            .register_worker(11, 0, channel, scm)
            .expect("register source worker");
        worker.run_state = RunState::Running;
        hub.server.run_state = ServerState::WorkersStopping;

        UpgradeWorkerTask::rollback_listener_handoff(
            Some(Token(1)),
            &mut hub.server,
            &mut None,
            11,
            "reversible-transfer".to_owned(),
            "replacement forwarding interrupted".to_owned(),
        );

        assert!(
            !hub.server.worker_upgrade_in_flight(11),
            "supervisor shutdown must not schedule a source resume"
        );
        assert!(
            hub.server
                .get_active_worker_by_id(11)
                .expect("source worker is still registered")
                .listener_handoff_recovery
                .is_none(),
            "there must be no rollback to reconcile after shutdown starts"
        );
    }

    #[test]
    fn phases_that_can_fence_retain_the_replacement_worker() {
        let task = |progress| UpgradeWorkerTask {
            client_token: Some(Token(1)),
            progress,
            ok: 0,
            errors: 0,
            responses: Vec::new(),
            expected_responses: 0,
        };

        let activating = UpgradeWorkerProgress::ActivatingReplacement {
            old_worker_id: 11,
            new_worker_id: 12,
            reconciling: false,
        };
        assert_eq!(task(activating).retained_worker_ids(), vec![11, 12]);
        for progress in [
            UpgradeWorkerProgress::AwaitingReadiness {
                old_worker_token: Token(2),
                old_worker_id: 11,
                new_worker_id: 12,
                transfer_id: None,
            },
            UpgradeWorkerProgress::FencingReplacement {
                old_worker_id: 11,
                new_worker_id: 12,
                deadline: Instant::now(),
                abort: String::new(),
            },
        ] {
            assert_eq!(task(progress).retained_worker_ids(), vec![12]);
        }
        for progress in [
            UpgradeWorkerProgress::RequestingListenSockets {
                old_worker_token: Token(2),
                old_worker_id: 11,
                manifest: None,
            },
            UpgradeWorkerProgress::RestoringOldWorker {
                old_worker_id: 11,
                abort: String::new(),
                reversible: false,
            },
            UpgradeWorkerProgress::StopOldActivateNew {
                old_worker_id: 11,
                new_worker_id: 12,
            },
        ] {
            assert!(
                task(progress).retained_worker_ids().is_empty(),
                "no other phase fences the replacement"
            );
        }
    }
}
