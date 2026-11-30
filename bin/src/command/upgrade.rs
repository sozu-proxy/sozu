use std::{
    collections::{HashMap, VecDeque},
    os::fd::{BorrowedFd, FromRawFd, OwnedFd, RawFd},
    time::{Duration, Instant},
};

use libc::pid_t;
use mio::Token;
use serde::{Deserialize, Serialize};
use socket2::{SockRef, Type};
use sozu_command_lib::{
    config::Config,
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
        server::{
            ClientId, CommandHub, Gatherer, GatheringTask, InitialStatusVerdict, MessageClient,
            RequestId, Server, ServerState, SessionId, TaskContainerSnapshot, TaskId, TaskSnapshot,
            TaskSnapshotError, TaskSnapshotTiming, Timeout, WorkerId, judge_initial_status,
        },
        sessions::{
            ClientSession, ClientSessionSnapshot, ListenerHandoffRecovery, OptionalClient,
            WorkerSessionSnapshot,
        },
    },
    upgrade::{
        UpgradePayload, fork_main_into_new_main, probe_main_upgrade_candidate,
        send_upgrade_transfer,
    },
    util,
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
    /// The end marker and exact manifest have been observed. Only this command
    /// allows the old worker to detach its listeners.
    CommittingListenerHandoff {
        old_worker_token: Token,
        old_worker_id: WorkerId,
        transfer_id: String,
        listeners: StagedListeners,
    },
    /// 3. wait for the new worker to answer its initial `Status`. Phase one
    ///    left the old worker with no listening socket, so it only keeps
    ///    serving what it already accepted until that answer is `Ok`; if it
    ///    never is, step 3b gives the listeners back
    AwaitingReadiness {
        old_worker_token: Token,
        old_worker_id: WorkerId,
        new_worker_id: WorkerId,
    },
    /// 3b. the upgrade was abandoned after phase one: wait for the old worker
    ///     to bind and activate its listeners again. `abort` is the head of
    ///     the answer, why the upgrade was abandoned
    RestoringOldWorker {
        old_worker_id: WorkerId,
        abort: String,
    },
    /// 4. soft stop the old worker
    /// 5. activate the listeners of the new worker
    StopOldActivateNew {
        old_worker_id: WorkerId,
        new_worker_id: WorkerId,
    },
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
            client_token: Token(self.client_token),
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
    pub client_token: Token,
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

    let worker = match server.get_active_worker_by_id(old_worker_id) {
        Some(session) => session,
        None => {
            client.finish_failure(format!(
                "Worker {old_worker_id} does not exist, or is stopping / stopped"
            ));
            return;
        }
    };

    // One upgrade at a time per worker, up to the moment it stops: until then
    // the worker is still `Running`, so the check above admits a second one.
    if server.worker_upgrade_in_flight(old_worker_id) {
        client.finish_failure(format!(
            "Worker {old_worker_id} is already being upgraded, wait for that upgrade to finish"
        ));
        return;
    }

    let old_worker = (worker.token, old_worker_id);
    let client_token = client.token;
    if worker.listener_handoff_recovery.is_some() {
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

impl UpgradeWorkerTask {
    fn start_listener_handoff(
        client_token: Token,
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
                    prepare: Some(true),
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
        client_token: Token,
        server: &mut Server,
        client: &mut OptionalClient,
        (old_worker_token, old_worker_id): (Token, WorkerId),
    ) {
        client.return_processing(format!(
            "Waiting for worker {old_worker_id} to finish its previous listener handoff"
        ));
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
        client_token: Token,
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
        client_token: Token,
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
        client_token: Token,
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
            let received = old_worker
                .scm_socket
                .set_blocking(false)
                .and_then(|()| old_worker.scm_socket.receive_listener_batch());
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
        client_token: Token,
        server: &mut Server,
        client: &mut OptionalClient,
        (old_worker_token, old_worker_id): (Token, WorkerId),
        listeners: Listeners,
        batched: bool,
    ) {
        if batched && let Err(error) = validate_listener_manifest(&server.state, &listeners) {
            listeners.close();
            return Self::abort_keeping_old_worker(
                client_token,
                server,
                client,
                old_worker_id,
                format!(
                    "Could not launch the replacement after worker {old_worker_id}'s listener handoff: {error}"
                ),
            );
        }

        let (new_worker_id, _) =
            match server.launch_worker_awaiting_status(Some(listeners), batched, |new_worker_id| {
                Box::new(UpgradeWorkerTask {
                    client_token,
                    progress: UpgradeWorkerProgress::AwaitingReadiness {
                        old_worker_token,
                        old_worker_id,
                        new_worker_id,
                    },
                    ok: 0,
                    errors: 0,
                    responses: Vec::new(),
                    expected_responses: 0,
                })
            }) {
                Ok(launched) => launched,
                Err(worker_err) => {
                    return Self::abort_keeping_old_worker(
                        client_token,
                        server,
                        client,
                        old_worker_id,
                        format!("could not launch new worker: {worker_err}"),
                    );
                }
            };
        client.return_processing(format!("Launched a new worker with id {new_worker_id}"));
    }

    fn receive_listen_sockets(
        client_token: Token,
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
        let received = worker
            .scm_socket
            .set_blocking(false)
            .and_then(|()| worker.scm_socket.receive_listener_batch());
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
                Self::launch_replacement(client_token, server, client, old_worker, listeners, false)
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
        client_token: Token,
        server: &mut Server,
        client: &mut OptionalClient,
        old_worker_id: WorkerId,
        abort: String,
    ) {
        if server.get_active_worker_by_id(old_worker_id).is_none() {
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
                },
                ok: 0,
                errors: 0,
                responses: Vec::new(),
                expected_responses: 0,
            }),
            Timeout::Default,
        );
        for (count, request) in requests.into_iter().enumerate() {
            server.scatter_on(request, task, count, Some(old_worker_id));
        }
    }

    /// The new worker answered its initial `Status` with `Ok`: only now does
    /// the old worker stop, and the new one activate its listeners.
    fn stop_old_activate_new(
        client_token: Token,
        server: &mut Server,
        client: &mut OptionalClient,
        old_worker_token: Token,
        old_worker_id: WorkerId,
        new_worker_id: WorkerId,
    ) {
        if let Some(old_worker) = server.workers.get_mut(&old_worker_token) {
            old_worker.run_state = RunState::Stopping;
        }

        let finish_task = server.new_task(
            Box::new(UpgradeWorkerTask {
                client_token,
                progress: UpgradeWorkerProgress::StopOldActivateNew {
                    old_worker_id,
                    new_worker_id,
                },

                ok: 0,
                errors: 0,
                responses: Vec::new(),
                expected_responses: 0,
            }),
            Timeout::None,
        );

        // Stop the old worker
        client.return_processing(format!("Soft stopping worker with id {old_worker_id}"));
        server.scatter_on(
            RequestType::SoftStop(SoftStop {}).into(),
            finish_task,
            0,
            Some(old_worker_id),
        );

        // activate new worker
        for (count, request) in server
            .state
            .generate_activate_requests()
            .into_iter()
            .enumerate()
        {
            server.scatter_on(request, finish_task, count + 1, Some(new_worker_id));
        }
    }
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
        client_token,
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
) -> Box<dyn GatheringTask> {
    Box::new(UpgradeWorkerTask {
        client_token,
        progress: UpgradeWorkerProgress::AwaitingReadiness {
            old_worker_token,
            old_worker_id,
            new_worker_id,
        },
        ok: 0,
        errors: 0,
        responses: Vec::new(),
        expected_responses: 0,
    })
}

impl GatheringTask for UpgradeWorkerTask {
    fn client_token(&self) -> Option<Token> {
        Some(self.client_token)
    }

    fn get_gatherer(&mut self) -> &mut dyn super::server::Gatherer {
        self
    }

    fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        let progress = match self.progress {
            UpgradeWorkerProgress::AwaitingReadiness { .. } => {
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
        Ok(TaskSnapshot::UpgradeWorker(UpgradeWorkerTaskSnapshot {
            client_token: self.client_token.0,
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
            UpgradeWorkerProgress::RestoringOldWorker { .. }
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
            | UpgradeWorkerProgress::RestoringOldWorker { old_worker_id, .. }
            | UpgradeWorkerProgress::StopOldActivateNew { old_worker_id, .. } => {
                Some(old_worker_id)
            }
        }
    }

    /// The replacement is fenced when it never answers its initial `Status`
    /// with `Ok`, and the abort says whether it was proven stopped.
    fn retained_worker_ids(&self) -> Vec<WorkerId> {
        match self.progress {
            UpgradeWorkerProgress::AwaitingReadiness { new_worker_id, .. } => vec![new_worker_id],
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
                    client.finish_failure(format!(
                        "Could not reconcile the listener handoff from worker {old_worker_id}: {reason}; {:?}",
                        self.responses
                    ));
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
                    Some(ListenerHandoffRecovery::ReceiveLegacy(manifest)) => {
                        Self::receive_listen_sockets(
                            self.client_token,
                            server,
                            client,
                            old_worker,
                            manifest.as_ref(),
                        );
                    }
                    Some(ListenerHandoffRecovery::Discard) => {
                        if let Err(error) = worker.discard_listener_transfer() {
                            client.finish_failure(format!(
                                "Could not drain the SCM endpoint of worker {old_worker_id}: {error}"
                            ));
                            return;
                        }
                        Self::start_listener_handoff(self.client_token, server, client, old_worker);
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
                        true,
                    );
                    return;
                }

                // A timed-out commit is indeterminate: the old worker may
                // already have detached. Activation is idempotent and follows
                // the commit on the same command channel, so it is safe for an
                // explicit NACK as well and restores service in both cases.
                Self::abort_keeping_old_worker(
                    self.client_token,
                    server,
                    client,
                    old_worker_id,
                    format!(
                        "Could not commit listener handoff {transfer_id} from worker {old_worker_id}: {:?}{}",
                        self.responses,
                        if timed_out { " (timeout)" } else { "" }
                    ),
                );
            }
            UpgradeWorkerProgress::AwaitingReadiness {
                old_worker_token,
                old_worker_id,
                new_worker_id,
            } => {
                if self.ok > 0 {
                    Self::stop_old_activate_new(
                        self.client_token,
                        server,
                        client,
                        old_worker_token,
                        old_worker_id,
                        new_worker_id,
                    );
                    return;
                }
                // Never `Running`: fence the child so it cannot serve, then
                // give the old worker back the listeners phase one took from
                // it, since the child held the only other copy.
                let fenced = server.fence_worker(new_worker_id);
                Self::abort_keeping_old_worker(
                    self.client_token,
                    server,
                    client,
                    old_worker_id,
                    format!(
                        "Upgrade of worker {old_worker_id} aborted: new worker {new_worker_id} never confirmed it was ready ({}), {}",
                        if timed_out { "timeout" } else { "rejected" },
                        if fenced {
                            "it was stopped"
                        } else {
                            "it could not be proven stopped"
                        },
                    ),
                );
            }
            UpgradeWorkerProgress::RestoringOldWorker {
                old_worker_id,
                ref abort,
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

                if old_failures.is_empty() && new_failures.is_empty() {
                    client.finish_ok(
                        format!(
                            "Upgrade successful:\n- finished soft stop of worker {old_worker_id:?}\n- finished activation of new worker {new_worker_id:?}"
                        )
                    );
                    return;
                }

                let mut message = format!("Upgrade of worker {old_worker_id} failed:");
                if old_failures.is_empty() {
                    message.push_str(&format!(
                        "\n- finished soft stop of old worker {old_worker_id}"
                    ));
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
        self.ok + self.errors >= self.expected_responses
    }

    fn on_message(
        &mut self,
        server: &mut Server,
        client: &mut OptionalClient,
        worker_id: WorkerId,
        message: WorkerResponse,
    ) {
        if let UpgradeWorkerProgress::AwaitingReadiness { new_worker_id, .. } = self.progress {
            // Only the exact terminal answer to the initial `Status` of the
            // new worker counts; anything else waits for the deadline.
            match judge_initial_status(new_worker_id, worker_id, &message) {
                InitialStatusVerdict::Ready => {
                    if server.mark_worker_ready(new_worker_id) {
                        self.ok += 1;
                    } else {
                        self.errors += 1;
                    }
                }
                InitialStatusVerdict::Rejected => self.errors += 1,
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
        }
    }

    pub fn prepared(counts: UpgradeCounts, protocol: u16) -> Self {
        Self {
            stage: UpgradeStage::Prepared as i32,
            protocol: u32::from(protocol),
            clients: counts.clients,
            workers: counts.workers,
            tasks: counts.tasks,
            routes: counts.routes,
            buffered_bytes: counts.buffered_bytes,
            pending_requests: counts.pending_requests,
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
    Ok(())
}

/// Cross the irreversible parent-side fence before attempting the first byte
/// of COMMIT, then wait for the replacement's post-activation acknowledgement.
/// Every error from this function is fail-stop: callers must never resume the
/// old Hub after entry.
fn commit_and_wait_for_activation(
    hub: &mut CommandHub,
    channel: &mut sozu_command_lib::channel::Channel<UpgradeHandshake, UpgradeHandshake>,
    timeout: Duration,
    protocol: u16,
) -> Result<(), String> {
    hub.server.run_state = ServerState::Stopping;
    hub.server.upgrading = true;
    channel
        .write_message(&UpgradeHandshake::new(UpgradeStage::Commit, protocol))
        .map_err(|error| format!("failed to send irreversible main-upgrade commit: {error}"))?;

    let message = channel
        .read_message_blocking_timeout(Some(timeout))
        .map_err(|error| format!("replacement main failed after commit: {error}"))?;
    if message.stage() != UpgradeStage::Activated || message.protocol != u32::from(protocol) {
        return Err(format!(
            "replacement main returned unexpected post-commit message: {message:?}"
        ));
    }
    Ok(())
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
    util::kill_and_reap_child(new_main_pid, "replacement main");
    restore_cloexec_after_failed_upgrade(hub);
    close_reload_window_after_failed_upgrade();
    hub.fail_upgrade(client_token, message);
}

/// Time left before `deadline`, or `None` once it has passed.
fn time_left(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
}

pub fn upgrade_main(hub: &mut CommandHub, client_token: Token) {
    // The protocol probe and the replacement main both need waitable status.
    if let Err(error) = util::ensure_waitable_children() {
        hub.fail_upgrade(client_token, format!("could not reset SIGCHLD: {error}"));
        return;
    }

    // A candidate that cannot receive protocol 3 is refused here, before any
    // descriptor, key, journal or Hub state changes: there is no fallback to an
    // older transport, since a partial frame in a channel buffer may already
    // hold a protected value.
    if let Err(error) = probe_main_upgrade_candidate(&hub.server.executable_path) {
        hub.fail_upgrade(client_token, error.to_string());
        return;
    }
    hub.notify_upgrade_processing(client_token);

    // One absolute deadline covers the payload write and read, PREPARED,
    // COMMIT and ACTIVATED.
    let handoff_timeout = Duration::from_secs(hub.server.config.worker_timeout.max(1) as u64);
    let deadline = Instant::now() + handoff_timeout;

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

    let mut new_main =
        match fork_main_into_new_main(hub.server.executable_path.clone(), &upgrade_data) {
            Ok(new_main) => new_main,
            Err(fork_error) => {
                restore_cloexec_after_failed_upgrade(hub);
                close_reload_window_after_failed_upgrade();
                hub.fail_upgrade(
                    client_token,
                    format!("Could not start a new main process by forking: {fork_error}"),
                );
                return;
            }
        };
    // The candidate is running: only the payload carries the snapshot now.
    drop(upgrade_data);
    let new_main_pid = new_main.pid;

    let sent = send_upgrade_transfer(&mut new_main.transfer, &mut payload, deadline);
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

    let Some(wait) = time_left(deadline) else {
        abort_before_commit(
            hub,
            client_token,
            fork_confirmation_channel,
            new_main_pid,
            "Upgrade of main process failed before commit: handoff deadline exceeded".to_owned(),
        );
        return;
    };
    match fork_confirmation_channel.read_message_blocking_timeout(Some(wait)) {
        Ok(message)
            if validate_prepared(&message, expected_counts, UPGRADE_PROTOCOL_V3).is_ok() => {}
        Ok(message) => {
            abort_before_commit(
                hub,
                client_token,
                fork_confirmation_channel,
                new_main_pid,
                format!(
                    "Upgrade of main process failed before commit: unexpected child message {message:?}"
                ),
            );
            return;
        }
        Err(error) => {
            abort_before_commit(
                hub,
                client_token,
                fork_confirmation_channel,
                new_main_pid,
                format!("Upgrade of main process failed before commit: {error}"),
            );
            return;
        }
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

    let Some(wait) = time_left(deadline) else {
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
        os::fd::IntoRawFd,
        sync::mpsc,
        thread,
        time::Instant,
    };

    use std::sync::Arc;

    use mio::{Token, net::UnixListener};
    use prost::Message;
    use serde_json::Value;

    use super::{
        LegacyUpgradeData, StagedListeners, UPGRADE_PROTOCOL_V2, UpgradeCounts, UpgradeData,
        UpgradeHandshake, UpgradeServerState, UpgradeSnapshot, UpgradeStage, UpgradeWorkerProgress,
        UpgradeWorkerTask, active_listener_manifest, commit_and_wait_for_activation,
        listener_manifest, reconcile_legacy_listeners, validate_listener_manifest,
        validate_prepared,
    };
    use crate::command::{
        server::{
            CommandHub, GatheringTask, PeerCred, ServerState, TaskRestoreTiming,
            TaskSnapshotTiming, WorkerId,
        },
        sessions::ClientSession,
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
        let prepared = UpgradeHandshake::prepared(counts, UPGRADE_PROTOCOL_V2);
        assert!(validate_prepared(&prepared, counts, UPGRADE_PROTOCOL_V2).is_ok());

        let mut wrong_stage = prepared.clone();
        wrong_stage.stage = UpgradeStage::Activated as i32;
        assert!(validate_prepared(&wrong_stage, counts, UPGRADE_PROTOCOL_V2).is_err());

        let mut wrong_protocol = prepared.clone();
        wrong_protocol.protocol += 1;
        assert!(validate_prepared(&wrong_protocol, counts, UPGRADE_PROTOCOL_V2).is_err());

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
                validate_prepared(&wrong_counts, counts, UPGRADE_PROTOCOL_V2).is_err(),
                "PREPARED count field {field} was not validated"
            );
        }
    }

    fn test_hub() -> CommandHub {
        let directory = tempfile::tempdir().expect("create command-hub tempdir");
        let listener =
            UnixListener::bind(directory.path().join("sozu.sock")).expect("bind command listener");
        CommandHub::new(listener, Config::default(), "sozu".to_owned()).expect("create command Hub")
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

        TcpListener::bind(removed_addr).expect("the removed listening descriptor was closed");
        drop(added);
        TcpListener::bind(added_addr).expect("the newly active address can bind normally");
    }

    #[test]
    fn legacy_reconciliation_rejects_unproven_or_mislabeled_descriptors() {
        use std::net::{TcpListener, UdpSocket};

        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = UdpSocket::bind(tcp.local_addr().unwrap()).unwrap();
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
                client_token: Token(7),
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
                client_token: Token(10),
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
    /// client receives. The arm reads no worker session, so no worker process
    /// is registered.
    fn finish_stop_old_activate_new(responses: Vec<(WorkerId, WorkerResponse)>) -> Response {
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
            client_token: client.token,
            progress: UpgradeWorkerProgress::StopOldActivateNew {
                old_worker_id: 11,
                new_worker_id: 12,
            },
            ok,
            errors: responses.len() - ok,
            expected_responses: responses.len(),
            responses,
        });

        task.on_finish(&mut hub.server, &mut Some(&mut client), false);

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
        let response = finish_stop_old_activate_new(vec![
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
        ]);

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
        let response = finish_stop_old_activate_new(vec![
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
        ]);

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

    #[test]
    fn upgrade_worker_reports_success_when_both_workers_answer_ok() {
        let response = finish_stop_old_activate_new(vec![
            (11, worker_response("UPGRADE-11-0", ResponseStatus::Ok, "")),
            (12, worker_response("UPGRADE-12-1", ResponseStatus::Ok, "")),
            (12, worker_response("UPGRADE-12-2", ResponseStatus::Ok, "")),
        ]);

        assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");
        assert_eq!(
            response.message,
            "Upgrade successful:\n- finished soft stop of worker 11\n- finished activation of new worker 12"
        );
    }

    /// The replacement is fenced when it never answers its initial `Status`,
    /// and the abort says whether it was proven stopped from its session:
    /// only that phase keeps the session of the replacement.
    #[test]
    fn only_the_readiness_phase_retains_the_replacement_worker_by_id() {
        let task = |progress| UpgradeWorkerTask {
            client_token: Token(1),
            progress,
            ok: 0,
            errors: 0,
            responses: Vec::new(),
            expected_responses: 0,
        };

        assert_eq!(
            task(UpgradeWorkerProgress::AwaitingReadiness {
                old_worker_token: Token(2),
                old_worker_id: 11,
                new_worker_id: 12,
            })
            .retained_worker_ids(),
            vec![12]
        );
        for progress in [
            UpgradeWorkerProgress::RequestingListenSockets {
                old_worker_token: Token(2),
                old_worker_id: 11,
                manifest: None,
            },
            UpgradeWorkerProgress::RestoringOldWorker {
                old_worker_id: 11,
                abort: String::new(),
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
