//! What the main process asks of the operating system: the time, the wait of its
//! event loop, the life of its worker processes, the signal that stops it, and
//! the main process that replaces it.
//!
//! `CommandHub` and `Server` (`crates/bin/src/command/server.rs`) open their own
//! sockets, which any program can do. They go through [`System`] for what a test
//! cannot decide otherwise: the time it is, how long a wait lasts, and how
//! another process starts, answers, dies and is collected. [`Kernel`] is the
//! implementation Sōzu runs on.
//!
//! The wall-clock dates of the audit log and of the events are only labels: no
//! decision reads them, and they do not go through here.

use std::{
    cell::RefCell,
    io::Error as IoError,
    os::fd::{IntoRawFd, OwnedFd, RawFd},
    sync::atomic::{AtomicI32, Ordering},
    time::{Duration, Instant},
};

use libc::pid_t;
use mio::{Events, Interest, Poll, Token, net::UnixStream};
use nix::{
    errno::Errno,
    sys::{
        signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, kill, sigaction},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::Pid,
};
use sozu_command_lib::{
    channel::{Channel, ChannelError},
    config::Config,
    proto::command::{WorkerRequest, WorkerResponse},
    ready::Ready,
    scm_socket::{Listeners, ScmSocket},
    state::ConfigState,
};

use crate::{
    command::{
        server::{CommandHub, HubError, ServerError, WorkerId},
        upgrade::{UpgradeData, UpgradeDataError, UpgradeHandshake, monotonic_nanos},
    },
    upgrade::{fork_main_into_new_main, probe_main_upgrade_candidate, send_upgrade_transfer},
    util::{ensure_waitable_children, kill_and_reap_child},
    worker::{ListenerBootstrap, fork_main_into_worker},
};
// `PreparedMain` is the other end of a main upgrade: the simulator runs it. The
// binary compiles this module as its own and does not use this path.
#[allow(unused_imports)]
pub use crate::upgrade::PreparedMain;
pub use crate::{
    upgrade::{NewMain, UpgradeError, UpgradePayload},
    worker::WorkerError,
};

/// The operating system, as the main process sees it.
///
/// A worker process is named by its pid, which the caller must own: the main
/// process that launched a worker is the only one that can wait for it, and a
/// pid is free for another process once [`Self::reap_worker`] has returned the
/// end of this one.
pub trait System {
    /// The current time. Every deadline of the main process is set from it and
    /// compared with it.
    fn now(&self) -> Instant;

    /// `CLOCK_MONOTONIC` in nanoseconds. An old main process and the new one
    /// that replaces it both read this clock, while an [`Instant`] means
    /// nothing outside its process.
    fn monotonic_nanos(&self) -> Result<u64, UpgradeDataError>;

    /// Wait until a source registered in `poll` is ready, for `timeout` at most
    /// (without limit if `None`), and return the sources that are, with what
    /// each is ready for. A source can come twice, once to read and once to
    /// write.
    ///
    /// The wait may return early with nothing ready. A signal ends it with an
    /// error of kind `Interrupted`.
    fn wait(
        &self,
        poll: &mut Poll,
        timeout: Option<Duration>,
    ) -> Result<Vec<(Token, Ready)>, IoError>;

    /// Start a worker process. A failed launch leaves no process and no open
    /// descriptor behind.
    fn launch_worker(&self, launch: WorkerLaunch<'_>) -> Result<LaunchedWorker, WorkerError>;

    /// Open a handle on the running process `pid`: a descriptor that becomes
    /// readable when the process has exited, and that another main process can
    /// inherit. `None` on a platform that has none.
    fn open_exit_handle(&self, pid: pid_t) -> Result<Option<OwnedFd>, IoError>;

    /// Refuse a descriptor another main process handed over as an exit handle
    /// if it is not one.
    fn check_exit_handle(&self, handle: &OwnedFd) -> Result<(), HubError>;

    /// Send `SIGKILL` to the worker process `pid`.
    fn kill_worker(&self, pid: pid_t) -> Result<(), Errno>;

    /// Ask for the wait status of the worker process `pid`, without blocking.
    fn reap_worker(&self, pid: pid_t) -> Result<WaitStatus, Errno>;

    /// Kill the child process `pid`, which nothing else watches, and wait for
    /// its end. `description` names it in the log.
    fn kill_and_reap(&self, pid: pid_t, description: &str);

    /// Have each `SIGTERM` this process receives write one byte to a pair of
    /// sockets, and return the end to read, registered in `poll` under `token`.
    /// Called once per process.
    fn watch_sigterm(&self, poll: &Poll, token: Token) -> Result<UnixStream, ServerError>;

    /// Ask the executable at `executable_path` if it can take over from this
    /// main process, which has not changed anything yet.
    fn probe_new_main(&self, executable_path: &str) -> Result<(), UpgradeError>;

    /// Start the main process that will take over from this one. It inherits
    /// the descriptors `upgrade_data` names, and waits for the payload. A failed
    /// launch leaves no process and no open descriptor behind.
    fn launch_new_main(
        &self,
        executable_path: &str,
        upgrade_data: &UpgradeData,
    ) -> Result<NewMain, UpgradeError>;

    /// Send `payload` and the exit handles of the workers to the new main
    /// process, before `deadline`. The payload is wiped, whatever the outcome.
    fn send_payload(
        &self,
        new_main: &mut NewMain,
        payload: &mut UpgradePayload,
        exit_handles: &[RawFd],
        deadline: Instant,
    ) -> Result<(), UpgradeError>;

    /// Wait for the next message of the other main process, for `timeout` at
    /// most.
    fn read_handshake(
        &self,
        channel: &mut Channel<UpgradeHandshake, UpgradeHandshake>,
        timeout: Duration,
    ) -> Result<UpgradeHandshake, ChannelError>;
}

/// What a worker process starts from.
pub struct WorkerLaunch<'a> {
    pub id: WorkerId,
    pub config: &'a Config,
    /// Path of the Sōzu executable.
    pub executable_path: &'a str,
    /// The configuration of the main process. The worker starts with a copy.
    pub state: &'a ConfigState,
    /// Listening sockets to send to the worker in one message. The launch owns
    /// them and closes the copies of the main process, whether it succeeds or
    /// not.
    pub listeners: Option<Listeners>,
    /// The transfer that will bring the listening sockets later, in batches.
    /// The worker accepts no connection before it is told to resume it.
    pub paused_transfer: Option<&'a str>,
}

/// A worker process that has just started, and the main process's ends of the
/// two sockets that lead to it. The caller owns all three.
pub struct LaunchedWorker {
    pub pid: pid_t,
    pub channel: Channel<WorkerRequest, WorkerResponse>,
    pub scm_socket: ScmSocket,
}

/// The kernel Sōzu runs on.
pub struct Kernel {
    /// Where `mio` writes the ready sources, kept from one wait to the next.
    events: RefCell<Events>,
}

impl Default for Kernel {
    fn default() -> Self {
        Self {
            events: RefCell::new(Events::with_capacity(100)),
        }
    }
}

impl System for Kernel {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn monotonic_nanos(&self) -> Result<u64, UpgradeDataError> {
        monotonic_nanos()
    }

    fn wait(
        &self,
        poll: &mut Poll,
        timeout: Option<Duration>,
    ) -> Result<Vec<(Token, Ready)>, IoError> {
        let mut events = self.events.borrow_mut();
        poll.poll(&mut events, timeout)?;
        Ok(events
            .iter()
            .map(|event| (event.token(), Ready::from(event)))
            .collect())
    }

    fn launch_worker(&self, launch: WorkerLaunch<'_>) -> Result<LaunchedWorker, WorkerError> {
        let (pid, channel, scm_socket) = fork_main_into_worker(
            &launch.id.to_string(),
            launch.config,
            launch.executable_path.to_owned(),
            launch.state,
            launch.listeners,
            ListenerBootstrap {
                paused_transfer: launch.paused_transfer,
                ..ListenerBootstrap::default()
            },
        )?;
        Ok(LaunchedWorker {
            pid,
            channel,
            scm_socket,
        })
    }

    #[cfg(target_os = "linux")]
    fn open_exit_handle(&self, pid: pid_t) -> Result<Option<OwnedFd>, IoError> {
        crate::util::open_pidfd(pid).map(Some)
    }

    #[cfg(not(target_os = "linux"))]
    fn open_exit_handle(&self, _pid: pid_t) -> Result<Option<OwnedFd>, IoError> {
        Ok(None)
    }

    #[cfg(target_os = "linux")]
    fn check_exit_handle(&self, handle: &OwnedFd) -> Result<(), HubError> {
        CommandHub::validate_worker_exit_handle(handle)
    }

    #[cfg(not(target_os = "linux"))]
    fn check_exit_handle(&self, _handle: &OwnedFd) -> Result<(), HubError> {
        Err(HubError::MissingWorkerExitHandles)
    }

    fn kill_worker(&self, pid: pid_t) -> Result<(), Errno> {
        #[cfg(test)]
        if DENIED_WORKER_KILL.with(|denied| denied.get() == Some(pid)) {
            return Err(Errno::EPERM);
        }
        kill(signal_target(pid)?, Signal::SIGKILL)
    }

    fn reap_worker(&self, pid: pid_t) -> Result<WaitStatus, Errno> {
        waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG))
    }

    fn kill_and_reap(&self, pid: pid_t, description: &str) {
        kill_and_reap_child(pid, description);
    }

    fn watch_sigterm(&self, poll: &Poll, token: Token) -> Result<UnixStream, ServerError> {
        let (sender, mut receiver) = UnixStream::pair().map_err(ServerError::SigtermPipe)?;
        poll.registry()
            .register(&mut receiver, token, Interest::READABLE)
            .map_err(ServerError::SigtermPipe)?;
        let previous = SIGTERM_WRITE_FD.swap(sender.into_raw_fd(), Ordering::Relaxed);
        debug_assert_eq!(
            previous, -1,
            "the SIGTERM handler is installed once per process"
        );

        let action = SigAction::new(
            SigHandler::Handler(sigterm_handler),
            SaFlags::SA_RESTART,
            SigSet::empty(),
        );
        // SAFETY: `sigterm_handler` only performs async-signal-safe operations.
        unsafe { sigaction(Signal::SIGTERM, &action) }.map_err(ServerError::SigtermHandler)?;
        Ok(receiver)
    }

    fn probe_new_main(&self, executable_path: &str) -> Result<(), UpgradeError> {
        // The protocol probe and the replacement main both need waitable status.
        ensure_waitable_children().map_err(UpgradeError::ResetSigchld)?;
        probe_main_upgrade_candidate(executable_path)
    }

    fn launch_new_main(
        &self,
        executable_path: &str,
        upgrade_data: &UpgradeData,
    ) -> Result<NewMain, UpgradeError> {
        fork_main_into_new_main(executable_path.to_owned(), upgrade_data)
    }

    fn send_payload(
        &self,
        new_main: &mut NewMain,
        payload: &mut UpgradePayload,
        exit_handles: &[RawFd],
        deadline: Instant,
    ) -> Result<(), UpgradeError> {
        send_upgrade_transfer(&mut new_main.transfer, payload, exit_handles, deadline)
    }

    fn read_handshake(
        &self,
        channel: &mut Channel<UpgradeHandshake, UpgradeHandshake>,
        timeout: Duration,
    ) -> Result<UpgradeHandshake, ChannelError> {
        channel.read_message_blocking_timeout(Some(timeout))
    }
}

/// Write end of the `SIGTERM` self-pipe, `-1` until [`System::watch_sigterm`]
/// installs the handler. The descriptor is never closed, so the handler can
/// never write into a recycled one.
static SIGTERM_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

/// `SIGTERM` handler of the main process. It only wakes the event loop, which
/// turns the signal into a stop (`CommandHub::on_sigterm`). Everything here is
/// async-signal-safe: an atomic load and one non-blocking `send(2)`, with
/// `errno` restored for the code the signal interrupted. A full socket buffer
/// drops the byte, which is harmless: the loop has a wake-up pending anyway.
extern "C" fn sigterm_handler(_signal: libc::c_int) {
    let errno = Errno::last_raw();
    let fd = SIGTERM_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: `fd` is the write end of the self-pipe, which stays open for
        // the life of the process, and `byte` outlives the call.
        unsafe {
            libc::send(fd, (&raw const byte).cast(), 1, libc::MSG_NOSIGNAL);
        }
    }
    Errno::set_raw(errno);
}

#[cfg(test)]
thread_local! {
    pub(super) static DENIED_WORKER_KILL: std::cell::Cell<Option<pid_t>> = const { std::cell::Cell::new(None) };
}

/// The process a signal to `pid` reaches. A pid that is not strictly positive
/// names a process group (`0`, `-n`) or every process (`-1`) to `kill(2)`, so
/// it is refused and nothing is signalled.
pub(super) fn signal_target(pid: pid_t) -> Result<Pid, Errno> {
    if pid <= 0 {
        return Err(Errno::EINVAL);
    }
    Ok(Pid::from_raw(pid))
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        cell::Cell,
        io::{ErrorKind, Write},
        os::fd::IntoRawFd,
        rc::Rc,
    };

    use mio::{
        Interest,
        net::{UnixListener, UnixStream},
    };

    use super::*;
    use crate::command::{
        requests::begin_stop,
        server::{MessageClient, Server},
        sessions::OptionalClient,
        tasks::{
            DefaultGatherer, Gatherer, GatheringTask, TaskSnapshot, TaskSnapshotError,
            TaskSnapshotTiming, Timeout,
        },
        upgrade::{UPGRADE_PROTOCOL_V3, UpgradeCounts, UpgradeStage},
    };

    /// The pid of the scripted worker, which no process can have: a call that
    /// goes past the system finds nobody.
    pub(in crate::command) const WORKER_PID: pid_t = pid_t::MAX;
    pub(in crate::command) const NEW_MAIN_PID: pid_t = WORKER_PID - 1;

    /// A system without a real process, whose clock moves when the test says so
    /// and whose wait never sleeps: the clock jumps to its end.
    pub(in crate::command) struct Scripted {
        now: Cell<Instant>,
        waits: RefCell<Vec<Option<Duration>>>,
        /// The worker's ends of the two sockets of each launch.
        pub(in crate::command) launched:
            RefCell<Vec<(Channel<WorkerResponse, WorkerRequest>, UnixStream)>>,
        pub(in crate::command) killed: RefCell<Vec<pid_t>>,
        /// What a worker process is found to be.
        pub(in crate::command) status: Cell<WaitStatus>,
        /// The other end of the pair that tells of a `SIGTERM`.
        pub(in crate::command) sigterm: RefCell<Option<UnixStream>>,
        pub(in crate::command) upgrade_failure: Cell<Option<UpgradeFailure>>,
        /// The new main process: its end of the handshake, and what it was sent.
        new_main: RefCell<Option<(Channel<UpgradeHandshake, UpgradeHandshake>, UpgradeCounts)>>,
        /// Whether it has been asked for PREPARED.
        prepared: Cell<bool>,
        kernel: Kernel,
    }

    impl Scripted {
        pub(in crate::command) fn advance(&self, duration: Duration) {
            self.now.set(self.now.get() + duration);
        }
    }

    impl System for Scripted {
        fn now(&self) -> Instant {
            self.now.get()
        }

        fn monotonic_nanos(&self) -> Result<u64, UpgradeDataError> {
            Ok(0)
        }

        fn wait(
            &self,
            poll: &mut Poll,
            timeout: Option<Duration>,
        ) -> Result<Vec<(Token, Ready)>, IoError> {
            self.waits.borrow_mut().push(timeout);
            let ready = self.kernel.wait(poll, Some(Duration::ZERO))?;
            if ready.is_empty() {
                self.advance(timeout.expect("a wait that nothing would end"));
            }
            Ok(ready)
        }

        fn launch_worker(&self, launch: WorkerLaunch<'_>) -> Result<LaunchedWorker, WorkerError> {
            let ceiling = launch.config.max_command_buffer_size.max(4096);
            let (channel, worker_channel) =
                Channel::generate_nonblocking(4096, ceiling).expect("a pair of channels");
            let (scm_socket, worker_scm_socket) =
                UnixStream::pair().expect("a pair of SCM sockets");
            self.launched
                .borrow_mut()
                .push((worker_channel, worker_scm_socket));
            Ok(LaunchedWorker {
                pid: WORKER_PID,
                channel,
                scm_socket: ScmSocket::new(scm_socket.into_raw_fd()).expect("an SCM socket"),
            })
        }

        fn open_exit_handle(&self, pid: pid_t) -> Result<Option<OwnedFd>, IoError> {
            assert_eq!(pid, WORKER_PID);
            Ok(None)
        }

        fn check_exit_handle(&self, _handle: &OwnedFd) -> Result<(), HubError> {
            Ok(())
        }

        fn kill_worker(&self, pid: pid_t) -> Result<(), Errno> {
            self.killed.borrow_mut().push(pid);
            Ok(())
        }

        fn reap_worker(&self, pid: pid_t) -> Result<WaitStatus, Errno> {
            assert_eq!(pid, WORKER_PID);
            Ok(self.status.get())
        }

        fn kill_and_reap(&self, pid: pid_t, _description: &str) {
            assert_eq!(pid, NEW_MAIN_PID, "every launched worker is registered");
            self.killed.borrow_mut().push(pid);
        }

        fn watch_sigterm(&self, poll: &Poll, token: Token) -> Result<UnixStream, ServerError> {
            let (sender, mut receiver) = UnixStream::pair().expect("a pair of sockets");
            poll.registry()
                .register(&mut receiver, token, Interest::READABLE)
                .expect("the pair joins the poll");
            assert!(self.sigterm.replace(Some(sender)).is_none());
            Ok(receiver)
        }

        fn probe_new_main(&self, _executable_path: &str) -> Result<(), UpgradeError> {
            match self.upgrade_failure.get() {
                Some(UpgradeFailure::Probe) => Err(UpgradeError::ProbeTimeout(Duration::ZERO)),
                _ => Ok(()),
            }
        }

        fn launch_new_main(
            &self,
            executable_path: &str,
            upgrade_data: &UpgradeData,
        ) -> Result<NewMain, UpgradeError> {
            if self.upgrade_failure.get() == Some(UpgradeFailure::Launch) {
                return Err(UpgradeError::LaunchNewMain {
                    executable_path: executable_path.to_owned(),
                    error: IoError::from(Errno::EAGAIN),
                });
            }
            let (confirmation, mut candidate) =
                Channel::generate(4096, 65536).expect("a pair of channels");
            candidate.blocking().expect("a blocking channel");
            let (transfer, _) = std::os::unix::net::UnixStream::pair().expect("a pair of sockets");
            self.new_main
                .replace(Some((candidate, upgrade_data.counts())));
            Ok(NewMain {
                pid: NEW_MAIN_PID,
                confirmation,
                transfer,
            })
        }

        fn send_payload(
            &self,
            _new_main: &mut NewMain,
            _payload: &mut UpgradePayload,
            _exit_handles: &[RawFd],
            deadline: Instant,
        ) -> Result<(), UpgradeError> {
            match self.upgrade_failure.get() {
                Some(UpgradeFailure::Payload) => return Err(UpgradeError::TransferTruncated),
                Some(UpgradeFailure::SlowPayload) => self.now.set(deadline),
                _ => {}
            }
            Ok(())
        }

        fn read_handshake(
            &self,
            channel: &mut Channel<UpgradeHandshake, UpgradeHandshake>,
            timeout: Duration,
        ) -> Result<UpgradeHandshake, ChannelError> {
            let mut new_main = self.new_main.borrow_mut();
            let Some((candidate, counts)) = new_main.as_mut() else {
                // This is the new main process: the old one has said all it will.
                return channel.read_message();
            };
            let prepared = self.prepared.replace(true);
            let failure = self.upgrade_failure.get();
            match failure {
                Some(UpgradeFailure::Prepared) if !prepared => {
                    self.advance(timeout);
                    return Err(ChannelError::TimeoutReached(timeout));
                }
                Some(UpgradeFailure::Activated) if prepared => {
                    self.advance(timeout);
                    return Err(ChannelError::TimeoutReached(timeout));
                }
                Some(UpgradeFailure::SlowPrepared) => self.advance(timeout),
                Some(UpgradeFailure::Sigterm) => {
                    let mut sigterm = self.sigterm.borrow_mut();
                    let sender = sigterm.as_mut().expect("the signal is watched");
                    sender.write_all(&[1]).expect("the signal is noted");
                }
                _ => {}
            }
            let answer = if prepared {
                UpgradeHandshake::new(UpgradeStage::Activated, UPGRADE_PROTOCOL_V3)
            } else {
                if failure == Some(UpgradeFailure::Counts) {
                    counts.clients += 1;
                }
                UpgradeHandshake::prepared(*counts, UPGRADE_PROTOCOL_V3, 0)
            };
            candidate.write_message(&answer).expect("the answer leaves");
            channel.read_message()
        }
    }

    /// Where the upgrade of the main process fails, in the order of its steps.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(in crate::command) enum UpgradeFailure {
        /// The executable cannot take over.
        Probe,
        /// No process starts.
        Launch,
        /// The payload does not reach the new process.
        Payload,
        /// The payload takes all the time there is.
        SlowPayload,
        /// The new process does not answer PREPARED.
        Prepared,
        /// It restored another number of sessions.
        Counts,
        /// This process is asked to stop while it waits for PREPARED.
        Sigterm,
        /// PREPARED takes all the time that is left.
        SlowPrepared,
        /// The new process does not answer COMMIT.
        Activated,
    }

    impl Default for Scripted {
        fn default() -> Self {
            Self {
                now: Cell::new(Instant::now()),
                waits: RefCell::default(),
                launched: RefCell::default(),
                killed: RefCell::default(),
                status: Cell::new(WaitStatus::StillAlive),
                sigterm: RefCell::default(),
                upgrade_failure: Cell::default(),
                new_main: RefCell::default(),
                prepared: Cell::default(),
                kernel: Kernel::default(),
            }
        }
    }

    pub(in crate::command) fn scripted_hub(config: Config) -> (Rc<Scripted>, CommandHub) {
        let system = Rc::new(Scripted::default());
        let dir = tempfile::tempdir().expect("a temporary directory");
        let listener = UnixListener::bind(dir.path().join("sozu.sock")).expect("a command socket");
        let hub = CommandHub::with_system(
            Rc::clone(&system) as Rc<dyn System>,
            listener,
            None,
            config,
            "sozu".to_owned(),
        )
        .expect("a hub");
        (system, hub)
    }

    /// The whole life of a worker that never answers goes through the system:
    /// its launch, the deadline of its first order, its kill, the proof of its
    /// exit. The worker is killed right after its deadline and is replaced only
    /// once its process is known to have ended.
    ///
    /// TO SEE THIS RED: make `Server::deadline`
    /// (`crates/bin/src/command/server.rs`) read `Instant::now()`. The deadline
    /// then differs from the one the scripted clock reaches.
    #[test]
    fn a_silent_worker_dies_at_its_deadline_on_the_clock_of_the_system() {
        let (system, mut hub) = scripted_hub(Config {
            worker_count: 1,
            worker_timeout: 10,
            worker_automatic_restart: true,
            ..Config::default()
        });
        system.advance(Duration::from_secs(3600));
        let token = hub
            .launch_new_worker(None)
            .expect("the system launches a worker")
            .token;
        assert_eq!(system.launched.borrow().len(), 1);

        let now = system.now();
        hub.finish_ready_tasks(now);
        system.advance(Duration::from_secs(10));
        hub.finish_ready_tasks(system.now());
        assert!(system.killed.borrow().is_empty(), "it still has time left");

        system.advance(Duration::from_nanos(1));
        hub.finish_ready_tasks(system.now());
        assert_eq!(*system.killed.borrow(), [WORKER_PID], "its time is over");
        assert!(hub.observe_unconfirmed_stopped_workers(), "it still runs");
        assert_eq!(hub.workers_to_spawn(), 0, "its slot is taken");

        let killed = WaitStatus::Signaled(Pid::from_raw(WORKER_PID), Signal::SIGKILL, false);
        system.status.set(killed);
        assert!(!hub.observe_unconfirmed_stopped_workers());
        assert!(hub.workers[&token].exit_is_confirmed());
        assert_eq!(hub.workers_to_spawn(), 1, "its slot is free");
    }

    /// The event loop has one wait, that of the system, and asks it to last
    /// until the next deadline: an hour here, for the flush of a client that
    /// stopped reading while the main process stops.
    ///
    /// TO SEE THIS RED: make `CommandHub::turn`
    /// (`crates/bin/src/command/server.rs`) poll with `poll_timeout` before it
    /// waits through the system. The test then takes an hour.
    #[test]
    fn the_event_loop_waits_only_through_the_system() {
        const FLUSH: Duration = Duration::from_secs(3600);

        let (system, mut hub) = scripted_hub(Config {
            worker_timeout: 3600,
            command_buffer_size: 4096,
            max_command_buffer_size: 4096,
            ..Config::default()
        });
        let (_peer, accepted) = UnixStream::pair().expect("a client");
        hub.register_client(accepted);
        let token = hub.only_client_token();
        let (_, client) = hub.get_client_mut(&token).expect("the client");
        loop {
            match client.channel.sock.write(&[0; 4096]) {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => panic!("could not fill the client's socket: {error}"),
            }
        }
        client.return_processing("the client never reads this");

        begin_stop(&mut hub.server, None, false);
        let stopped_at = system.now();
        assert!(!hub.run(), "the main process stops for good");
        assert_eq!(system.now() - stopped_at, FLUSH);
        assert_eq!(system.waits.borrow().last(), Some(&Some(FLUSH)));
    }

    const HOUR: Duration = Duration::from_secs(3600);

    /// Ends at once and queues another task, which waits for `next` answers.
    #[derive(Debug)]
    struct Relay {
        next: Option<usize>,
        ended: Rc<Cell<u32>>,
        gatherer: DefaultGatherer,
    }

    impl GatheringTask for Relay {
        fn client_token(&self) -> Option<Token> {
            None
        }

        fn get_gatherer(&mut self) -> &mut dyn Gatherer {
            &mut self.gatherer
        }

        fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
            Err(TaskSnapshotError::UnsupportedTestTask("Relay"))
        }

        fn on_finish(
            mut self: Box<Self>,
            server: &mut Server,
            _client: &mut OptionalClient,
            _timed_out: bool,
        ) {
            self.ended.set(self.ended.get() + 1);
            if let Some(answers) = self.next.take() {
                self.gatherer.inc_expected_responses(answers);
                server.new_task(self, Timeout::Custom(HOUR));
            }
        }
    }

    /// A task that ends can queue an order for a worker that has left. Nobody
    /// answers it and no event follows, so the loop does not sleep before it has
    /// ended that order too. It does when somebody has to answer.
    ///
    /// TO SEE THIS RED: in `CommandHub::turn`
    /// (`crates/bin/src/command/server.rs`), leave `TaskTable::has_finished_task`
    /// out of the reasons not to sleep, or have it count every task in the queue.
    #[test]
    fn a_task_that_waits_for_nobody_ends_without_an_event() {
        for (answers, sleep) in [(0, Duration::ZERO), (1, HOUR)] {
            let (system, mut hub) = scripted_hub(Config::default());
            let ended = Rc::new(Cell::new(0));
            let task = Relay {
                next: Some(answers),
                ended: Rc::clone(&ended),
                gatherer: DefaultGatherer::default(),
            };
            hub.new_task(Box::new(task), Timeout::None);
            assert!(hub.turn().is_continue());
            assert_eq!(ended.get(), 1);
            assert_eq!(*system.waits.borrow(), [Some(sleep)]);

            hub.finish_ready_tasks(system.now());
            assert_eq!(ended.get(), if answers == 0 { 2 } else { 1 });
        }
    }

    #[test]
    fn the_kernel_reports_what_is_ready_or_waits_until_the_timeout() {
        let kernel = Kernel::default();
        let mut poll = Poll::new().expect("a poll");
        let (mut here, mut there) = UnixStream::pair().expect("a pair of sockets");
        poll.registry()
            .register(&mut here, Token(7), Interest::READABLE)
            .expect("a registration");
        let mut wait = |timeout| kernel.wait(&mut poll, timeout).expect("a wait");

        assert_eq!(wait(Some(Duration::ZERO)), []);
        there.write_all(b"x").expect("a byte");
        assert_eq!(wait(None), [(Token(7), Ready::READABLE)]);

        let started_at = Instant::now();
        let timeout = Duration::from_millis(20);
        assert_eq!(wait(Some(timeout)), [], "a readiness is reported once");
        assert!(started_at.elapsed() >= timeout);
    }
}
