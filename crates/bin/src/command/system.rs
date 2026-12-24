//! What the main process asks of the operating system: the time, the wait of its
//! event loop, and the life of its worker processes.
//!
//! `CommandHub` and `Server` (`crates/bin/src/command/server.rs`) open their own
//! sockets, which any program can do. They go through [`System`] for what a test
//! cannot decide otherwise: the time it is, how long a wait lasts, and how a
//! worker process starts, dies and is collected. [`Kernel`] is the
//! implementation Sōzu runs on.
//!
//! The wall-clock dates of the audit log and of the events are only labels: no
//! decision reads them, and they do not go through here. Nor does the handshake
//! of a main upgrade (`upgrade_main`, `crates/bin/src/command/upgrade.rs`),
//! which blocks on another process.

use std::{
    cell::RefCell,
    io::Error as IoError,
    os::fd::OwnedFd,
    time::{Duration, Instant},
};

use libc::pid_t;
use mio::{Events, Poll, Token};
use nix::{
    errno::Errno,
    sys::{
        signal::{Signal, kill},
        wait::{WaitPidFlag, WaitStatus, waitpid},
    },
    unistd::Pid,
};
use sozu_command_lib::{
    channel::Channel,
    config::Config,
    proto::command::{WorkerRequest, WorkerResponse},
    ready::Ready,
    scm_socket::{Listeners, ScmSocket},
    state::ConfigState,
};

pub use crate::worker::WorkerError;
use crate::{
    command::{
        server::{CommandHub, HubError, WorkerId},
        upgrade::{UpgradeDataError, monotonic_nanos},
    },
    util::kill_and_reap_child,
    worker::{ListenerBootstrap, fork_main_into_worker},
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

    /// Kill the worker process `pid`, which no session owns yet, and wait for
    /// its end. `description` names it in the log.
    fn kill_and_reap_worker(&self, pid: pid_t, description: &str);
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

    fn kill_and_reap_worker(&self, pid: pid_t, description: &str) {
        kill_and_reap_child(pid, description);
    }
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
    use crate::command::{requests::begin_stop, server::MessageClient};

    /// The pid of the scripted worker, which no process can have: a call that
    /// goes past the system finds nobody.
    pub(in crate::command) const WORKER_PID: pid_t = pid_t::MAX;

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
            unreachable!("no main process is upgraded")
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

        fn launch_worker(&self, _launch: WorkerLaunch<'_>) -> Result<LaunchedWorker, WorkerError> {
            let (channel, worker_channel) =
                Channel::generate_nonblocking(4096, 4096).expect("a pair of channels");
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
            unreachable!("no main process is upgraded")
        }

        fn kill_worker(&self, pid: pid_t) -> Result<(), Errno> {
            self.killed.borrow_mut().push(pid);
            Ok(())
        }

        fn reap_worker(&self, pid: pid_t) -> Result<WaitStatus, Errno> {
            assert_eq!(pid, WORKER_PID);
            Ok(self.status.get())
        }

        fn kill_and_reap_worker(&self, _pid: pid_t, _description: &str) {
            unreachable!("every launched worker is registered")
        }
    }

    pub(in crate::command) fn scripted_hub(config: Config) -> (Rc<Scripted>, CommandHub) {
        let system = Rc::new(Scripted {
            now: Cell::new(Instant::now()),
            waits: RefCell::default(),
            launched: RefCell::default(),
            killed: RefCell::default(),
            status: Cell::new(WaitStatus::StillAlive),
            kernel: Kernel::default(),
        });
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
