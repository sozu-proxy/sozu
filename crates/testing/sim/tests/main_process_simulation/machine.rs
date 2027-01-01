//! The machine that the main process runs on: its clock, its processes, and all that
//! can go wrong with them.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    io::{Error as IoError, ErrorKind, Write as _},
    net::SocketAddr,
    os::{
        fd::{BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    rc::Rc,
    time::{Duration, Instant},
};

use libc::pid_t;
use mio::{Interest, Poll, Token};
use moonpool_walk::{Rng, sometimes};
use nix::{
    errno::Errno,
    sys::{signal::Signal, wait::WaitStatus},
    unistd::Pid,
};
use serde_json::Value;
use sozu::command::{
    server::{CommandHub, HubError, ServerError, WorkerId},
    system::{
        Kernel, LaunchedWorker, NewMain, PreparedMain, System, UpgradeError, UpgradePayload,
        WorkerError, WorkerLaunch,
    },
    upgrade::{UPGRADE_PROTOCOL_V3, UpgradeData, UpgradeDataError, UpgradeHandshake},
};
use sozu_command_lib::{
    channel::{Channel, ChannelError},
    proto::command::ResponseStatus,
    ready::Ready,
    scm_socket::ScmSocket,
    secret::ProtectedTransfer,
    state::ConfigState,
};
use tempfile::TempDir;

use crate::{
    MAIN_KEPT, PATIENCE,
    network::Doors,
    objects::{Listener, active_listeners},
    traffic::Street,
    worker::{Exit, Worker, identities, own},
};

/// The clock moves by this much at each wait: two turns are never simultaneous.
pub const TICK: Duration = Duration::from_micros(1);
/// `epoll` counts in milliseconds, and `mio` rounds up.
const KERNEL_TICK: Duration = Duration::from_millis(1);
/// The main process does not launch a worker again before, once a launch failed or a
/// worker could not start.
pub const LAUNCH_PACE: Duration = Duration::from_secs(1);
/// It waits twice as long each time that a worker could not start, up to this.
pub const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// The main process looks again at least this often at what gives no event, the end of
/// a process above all.
pub const LOOK_PACE: Duration = Duration::from_millis(100);

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
pub enum Event {
    Booted {
        workers: u16,
        timeout: u32,
        faults: Vec<Fault>,
    },
    Launched {
        worker: WorkerId,
        pace: u64,
    },
    LaunchFailed(WorkerId),
    Sent {
        client: usize,
        order: String,
    },
    Accepted {
        client: usize,
    },
    Left {
        client: usize,
    },
    Answered {
        client: usize,
        status: ResponseStatus,
        message: String,
    },
    /// The system asks the main process to stop.
    Signalled,
    Did {
        worker: WorkerId,
        order: String,
        /// Why it did not.
        refusal: Option<String>,
        fault: Option<Fault>,
    },
    Drained(WorkerId),
    Killed(WorkerId),
    Died(WorkerId),
    Reaped(WorkerId),
    /// The main process has itself replaced.
    Handoff {
        generation: u32,
        mishap: Option<Mishap>,
    },
    /// The new main process is killed.
    Discarded,
    TookOver,
    /// The main process leaves with its workers.
    Ended,
    Decided {
        order: String,
        is_acknowledged: bool,
    },
    Undone(String),
    /// Somebody asks for a page of `host`.
    Asked {
        question: usize,
        address: SocketAddr,
        host: &'static str,
        /// The server that it asked for in its handshake, at the HTTPS listener.
        name: Option<&'static str>,
        is_http2: bool,
        /// It had an answer on this connection already.
        is_regular: bool,
    },
    Heard {
        question: usize,
        status: Option<u16>,
    },
    /// It leaves without the answer.
    GivenUp {
        question: usize,
    },
    /// The connection ends without the answer, or while the visitor still wanted it.
    Lost {
        question: Option<usize>,
        /// The number of the process that had accepted it.
        worker: Option<u32>,
    },
    /// Somebody writes to the UDP listener.
    Wrote {
        letter: usize,
        writer: SocketAddr,
    },
    /// The process `worker` reads a letter, and brings it to this server if it has one.
    Brought {
        letter: usize,
        worker: u32,
        server: Option<SocketAddr>,
    },
    /// It has the answer, and tells the writer if it still has a socket for that.
    Replied {
        letter: usize,
        worker: u32,
        is_heard: bool,
    },
    Slept {
        at: Duration,
        until: Option<Duration>,
    },
    AtRest {
        at: Duration,
    },
}

/// What a worker may do wrong with an order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fault {
    /// It refuses what it could do.
    Refuses,
    /// It does what the order says, and does not tell.
    KeepsQuiet,
    /// It neither does it nor answers.
    Forgets,
    /// It gives its answer twice, with its sockets if it was asked for them, then once
    /// more in the name of another worker.
    Repeats,
    /// It says that it is at work, and answers later.
    Dawdles,
    /// It dies in the middle.
    Dies,
}

impl Fault {
    pub const ALL: [Fault; 6] = [
        Fault::Refuses,
        Fault::KeepsQuiet,
        Fault::Forgets,
        Fault::Repeats,
        Fault::Dawdles,
        Fault::Dies,
    ];
}

/// What may go wrong when a new main process replaces the one that runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mishap {
    /// The new executable does not know how to take over.
    Incompatible,
    /// No process starts.
    NotLaunched,
    /// The new process does not get what the old one sends.
    CutOff,
    /// It dies before it is ready.
    Dies,
    /// It never says that it is ready.
    Hangs,
    /// It is ready when the old one no longer waits.
    Late,
    /// It is ready, and the system has asked the old one to stop in the meantime.
    Signalled,
    /// It takes over, and says so when the old one no longer listens.
    Unheard,
}

impl Mishap {
    const ALL: [Mishap; 8] = [
        Mishap::Incompatible,
        Mishap::NotLaunched,
        Mishap::CutOff,
        Mishap::Dies,
        Mishap::Hangs,
        Mishap::Late,
        Mishap::Signalled,
        Mishap::Unheard,
    ];
}

/// The main process sleeps until something happens, or until its next deadline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sleep {
    pub deadline: Option<Duration>,
    /// When the kernel wakes it up for that deadline.
    pub wake: Option<Duration>,
}

/// The simulated machine: its clock, its processes, and what the seed decides.
pub struct Machine {
    /// What the clock counts from. It is a year away from the time it really is, so
    /// a deadline set from another clock falls at once, or never.
    epoch: Instant,
    pub clock: Cell<Duration>,
    pub rng: RefCell<Rng>,
    kernel: Kernel,
    /// Where the command socket and the files of the service are.
    directory: TempDir,
    /// How many listeners more than usual the files of the service hold: a few more than
    /// one message to a new worker takes.
    pub crowd: u64,
    pub workers: RefCell<BTreeMap<u32, Worker>>,
    /// The process of each worker, for the main process that runs.
    pub numbers: RefCell<BTreeMap<WorkerId, u32>>,
    pub launches: Cell<u32>,
    /// How many of the next launches fail.
    pub launch_failures: Cell<u32>,
    /// How many of the next workers cannot start.
    pub false_starts: Cell<u32>,
    /// The workers that it launched by itself.
    pub relaunched: RefCell<Vec<WorkerId>>,
    /// The last launch of this turn that the main process decided by itself: when, and
    /// whether it failed.
    pub replacement: Cell<Option<(Duration, bool)>>,
    pub faults: RefCell<Vec<Fault>>,
    /// How many times something went wrong: an order can fail for that reason only.
    pub troubles: Cell<usize>,
    /// Who comes to the workers, and the servers behind them.
    pub street: Rc<RefCell<Street>>,
    /// The addresses where nobody can be turned away: the service listened there at the last
    /// rest, and since then nothing went wrong and nobody changed a listener.
    pub sure: RefCell<BTreeSet<SocketAddr>>,
    /// How many times the main process lost a listener that accepts traffic, because it undid
    /// its activation or its addition. It no longer wants its socket, which a worker may be
    /// about to hand over.
    pub deactivations: Cell<usize>,
    /// Which main process runs: each one replaces the one before.
    pub generation: Cell<u32>,
    /// What goes wrong with the replacement of the main process.
    pub mishap: Cell<Option<Mishap>>,
    pub new_main: RefCell<Option<NewProcess>>,
    /// The descriptors that a main process had to leave open to its successor, and
    /// that nobody else may inherit once the replacement is over.
    pub handed_over: RefCell<Vec<RawFd>>,
    /// Where the signal handler of each main process writes.
    handlers: RefCell<BTreeMap<u32, mio::net::UnixStream>>,
    /// The signals that the main process has yet to see.
    pub signals: Cell<usize>,
    /// The main process stops its workers: it starts none.
    pub is_stopping: Cell<bool>,
    pub asleep: Cell<Option<Sleep>>,
    /// When the main process began to look at the events of this turn.
    pub woke_at: Cell<Option<Duration>>,
    /// The workers that it found dead since then.
    pub found_dead: RefCell<BTreeSet<WorkerId>>,
    /// When the last new main process was ready.
    pub restored_at: Cell<Duration>,
    /// A signal cut the last wait short: it reported nothing.
    pub is_interrupted: Cell<bool>,
    /// How many times in a row it asked for a wait of no time.
    idle_turns: Cell<usize>,
    /// The sockets that the last wait reported, in order.
    pub reported: RefCell<Vec<Token>>,
    pub log: Rc<RefCell<Vec<Event>>>,
}

/// The process that is to replace the main process.
pub struct NewProcess {
    /// The client that asked for it.
    pub client: Token,
    pub stage: Stage,
}

/// How far a new main process is.
pub enum Stage {
    /// It has its own copy of each descriptor that it inherits, by the number that
    /// the old one gives it, and nothing else.
    Launched {
        confirmation: Channel<UpgradeHandshake, UpgradeHandshake>,
        inherited: BTreeMap<RawFd, OwnedFd>,
    },
    /// It has all that the old one sent.
    Informed {
        confirmation: Channel<UpgradeHandshake, UpgradeHandshake>,
        inherited: BTreeMap<RawFd, OwnedFd>,
        snapshot: Value,
        protected: ProtectedTransfer,
        exit_handles: Vec<OwnedFd>,
        deadline: Instant,
    },
    Prepared(Box<PreparedMain>),
    Running(Box<CommandHub>),
    Dead,
}

/// The pid of a new main process, until it is the one that runs.
const NEW_MAIN: pid_t = pid_t::MAX;

/// The pid of the process launched `number`-th. No process of the real machine
/// has it, so a signal that goes past the simulation finds nobody.
pub fn pid_of(number: u32) -> pid_t {
    pid_t::MAX - pid_t::try_from(number).expect("few processes")
}

fn number_of(pid: pid_t) -> u32 {
    u32::try_from(pid_t::MAX - pid).expect("a pid of the simulation")
}

impl Machine {
    pub fn new(rng: &mut Rng) -> Rc<Machine> {
        let faults: Vec<Fault> = Fault::ALL
            .into_iter()
            .filter(|_| rng.chance(1, 3))
            .collect();
        let crowd = if rng.chance(1, 8) {
            64 + rng.below(8)
        } else {
            0
        };
        let year = Duration::from_secs(365 * 24 * 3_600);
        let log = Rc::default();
        Rc::new(Machine {
            epoch: Instant::now() + year,
            clock: Cell::default(),
            rng: RefCell::new(rng.fork()),
            kernel: Kernel::default(),
            directory: tempfile::tempdir().expect("a temporary directory"),
            crowd,
            workers: RefCell::default(),
            numbers: RefCell::default(),
            launches: Cell::default(),
            launch_failures: Cell::default(),
            false_starts: Cell::default(),
            relaunched: RefCell::default(),
            replacement: Cell::default(),
            faults: RefCell::new(faults),
            troubles: Cell::default(),
            street: Street::new(&log),
            sure: RefCell::default(),
            deactivations: Cell::default(),
            generation: Cell::default(),
            mishap: Cell::default(),
            new_main: RefCell::default(),
            handed_over: RefCell::default(),
            handlers: RefCell::default(),
            signals: Cell::default(),
            is_stopping: Cell::default(),
            asleep: Cell::default(),
            woke_at: Cell::default(),
            found_dead: RefCell::default(),
            restored_at: Cell::default(),
            is_interrupted: Cell::default(),
            idle_turns: Cell::default(),
            reported: RefCell::default(),
            log,
        })
    }

    pub fn note(&self, event: Event) {
        self.log.borrow_mut().push(event);
    }

    /// A file of the service.
    pub fn path(&self, name: &str) -> String {
        let path = self.directory.path().join(name);
        path.to_str().expect("a UTF-8 path").to_owned()
    }

    /// The message without the place of the files of the service, which no seed draws.
    pub fn without_paths(&self, message: &str) -> String {
        message.replace(&self.path(""), "")
    }

    /// The number of the process of a worker. The main process forgets the pid of a
    /// session once its process has ended.
    pub fn number(&self, worker: WorkerId) -> u32 {
        self.numbers.borrow()[&worker]
    }

    pub fn go_wrong(&self) {
        self.troubles.set(self.troubles.get() + 1);
        self.sure.borrow_mut().clear();
    }

    fn with_worker<R>(&self, pid: pid_t, read: impl FnOnce(&mut Worker) -> R) -> R {
        let mut workers = self.workers.borrow_mut();
        read(
            workers
                .get_mut(&number_of(pid))
                .expect("a process of the simulation"),
        )
    }

    /// The new worker `id` is `given` these sockets: a worker gave them back, and no other
    /// one for the listeners that accept traffic in `state`.
    pub fn check_inherited(
        &self,
        id: WorkerId,
        given: &BTreeMap<Listener, u64>,
        state: &ConfigState,
    ) {
        let active = active_listeners(state);
        let workers = self.workers.borrow();
        let mut returned = workers
            .values()
            .filter_map(|worker| worker.returned.as_ref());
        let is_its_due = returned.any(|returned| {
            let returned = returned.iter();
            let wanted = returned.filter(|(listener, _)| active.contains(*listener));
            wanted.eq(given)
        });
        assert!(
            is_its_due,
            "worker {id} gets other sockets than those of the one that it replaces"
        );
    }

    /// The main process did not hear of the worker `number` in time.
    pub fn is_unsound(&self, number: u32) {
        let mut workers = self.workers.borrow_mut();
        workers.get_mut(&number).expect("a worker").is_sound = false;
    }

    pub fn pass(&self, duration: Duration) {
        self.clock.set(self.clock.get() + duration);
    }

    /// What its clock says, to the processes that read one.
    pub fn now(&self) -> Instant {
        self.epoch + self.clock.get()
    }

    /// The process ends: nobody holds its sockets any more.
    pub fn end(&self, number: u32) {
        let mut workers = self.workers.borrow_mut();
        let worker = workers.get_mut(&number).expect("a worker");
        if worker.is_running() {
            worker.leave(self.clock.get());
            self.go_wrong();
            self.note(Event::Died(worker.id));
        }
    }

    /// The dead become waitable, sooner or later.
    pub fn exits_complete(&self, at_once: bool) {
        let now = self.clock.get();
        for worker in self.workers.borrow_mut().values_mut() {
            if let Exit::Underway { since } = worker.exit
                && since + worker.agony <= now
                && (at_once || self.rng.borrow_mut().chance(1, 2))
            {
                worker.exit = Exit::Done;
                worker.watched_by.clear();
            }
        }
    }

    /// The system asks the main process to stop.
    pub fn signal(&self) {
        let mut handlers = self.handlers.borrow_mut();
        let handler = handlers.get_mut(&self.generation.get());
        let written = handler.expect("a signal handler").write(&[1]);
        assert_eq!(written.expect("room for a byte"), 1);
        self.signals.set(self.signals.get() + 1);
        self.go_wrong();
        self.note(Event::Signalled);
    }

    /// The main process that runs is another one, from the start (`is_fresh`) or in the
    /// place of the one before.
    pub fn next_generation(&self, is_fresh: bool) {
        let next = self.generation.get() + 1;
        self.generation.set(next);
        self.handlers
            .borrow_mut()
            .retain(|generation, _| *generation >= next);
        if is_fresh {
            self.numbers.borrow_mut().clear();
            self.relaunched.borrow_mut().clear();
            self.launch_failures.set(0);
            self.false_starts.set(0);
            self.signals.set(0);
            self.is_stopping.set(false);
            self.asleep.set(None);
            self.woke_at.set(None);
            self.reported.borrow_mut().clear();
        }
    }
}

/// A main process, as the machine knows it: the parent of the workers that it
/// launched.
pub struct Host {
    machine: Rc<Machine>,
    generation: u32,
}

impl Host {
    /// The main process that runs, or that comes after it.
    pub fn new(machine: &Rc<Machine>, generation: u32) -> Rc<Host> {
        Rc::new(Host {
            machine: Rc::clone(machine),
            generation,
        })
    }

    /// The new main process gets ready with what the old one sent.
    fn prepare(&self, stage: Stage) -> PreparedMain {
        let Stage::Informed {
            confirmation,
            mut inherited,
            mut snapshot,
            protected,
            exit_handles,
            deadline,
        } = stage
        else {
            unreachable!("the old main process has sent all that it knows")
        };
        let mut numbers = Vec::new();
        for fd in descriptors(&mut snapshot) {
            let copy = inherited
                .remove(&number(fd))
                .expect("a descriptor of its own");
            numbers.push(copy.into_raw_fd());
            *fd = numbers.last().copied().into();
        }
        assert!(inherited.is_empty(), "it does not know of {inherited:?}");
        self.machine.restored_at.set(self.machine.clock.get());
        let new_main = PreparedMain::prepare(
            Host::new(&self.machine, self.generation + 1),
            confirmation,
            serde_json::from_value(snapshot).expect("a snapshot"),
            Some(protected),
            exit_handles,
            UPGRADE_PROTOCOL_V3,
            Some(deadline),
        )
        .expect("the new main process restores what the old one sent");
        for fd in numbers {
            assert_eq!(
                is_inheritable(fd),
                Some(false),
                "the new main process keeps {fd} to itself"
            );
        }
        new_main
    }
}

/// The descriptors that a snapshot names.
fn descriptors(snapshot: &mut Value) -> Vec<&mut Value> {
    let (mut found, mut unseen) = (Vec::new(), vec![snapshot]);
    while let Some(value) = unseen.pop() {
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    let is_descriptor = name.ends_with("_fd") && value.is_number();
                    let list = if is_descriptor {
                        &mut found
                    } else {
                        &mut unseen
                    };
                    list.push(value);
                }
            }
            Value::Array(items) => unseen.extend(items),
            _ => {}
        }
    }
    found
}

fn number(fd: &Value) -> RawFd {
    let fd = fd.as_i64().and_then(|fd| RawFd::try_from(fd).ok());
    fd.expect("a descriptor")
}

/// Whether a process that this one executes gets `fd`, if it is open.
pub fn is_inheritable(fd: RawFd) -> Option<bool> {
    // SAFETY: `F_GETFD` only reads the flags of a descriptor, open or not.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    (flags >= 0).then_some(flags & libc::FD_CLOEXEC == 0)
}

/// What a new process gets of the descriptor `fd` of its parent, and that its own
/// children get too.
fn inherit(fd: RawFd) -> OwnedFd {
    // SAFETY: `dup` takes any number, and nobody else owns the one that it returns.
    let copy = unsafe { libc::dup(fd) };
    assert!(copy >= 0, "descriptor {fd} is not open");
    // SAFETY: as above.
    unsafe { OwnedFd::from_raw_fd(copy) }
}

/// What a process receives when another one sends it the descriptor `fd`.
fn receive(fd: RawFd) -> OwnedFd {
    // SAFETY: the main process keeps `fd` open while its successor starts.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    fd.try_clone_to_owned().expect("an open descriptor")
}

impl System for Host {
    fn now(&self) -> Instant {
        self.machine.now()
    }

    fn monotonic_nanos(&self) -> Result<u64, UpgradeDataError> {
        Ok(u64::try_from(self.machine.clock.get().as_nanos()).expect("a short simulation"))
    }

    fn wait(
        &self,
        poll: &mut Poll,
        timeout: Option<Duration>,
    ) -> Result<Vec<(Token, Ready)>, IoError> {
        let machine = &self.machine;
        let now = machine.clock.get();
        machine.pass(TICK);
        machine.woke_at.set(Some(machine.clock.get()));
        machine.found_dead.take();
        let is_interrupted = machine.rng.borrow_mut().chance(1, 64);
        machine.is_interrupted.set(is_interrupted);
        if is_interrupted {
            machine.asleep.set(None);
            return Err(ErrorKind::Interrupted.into());
        }
        let mut ready = machine.kernel.wait(poll, Some(Duration::ZERO))?;
        // `epoll` reports the sockets in the order in which they got ready. The
        // seed draws another one.
        ready.sort_by_key(|(token, _)| token.0);
        shuffle(&mut ready, &mut machine.rng.borrow_mut());
        // The kernel decides alone when it says that a socket has room again: that
        // must not change what the seed does.
        let is_told_nothing = ready.iter().all(|(_, ready)| *ready == Ready::WRITABLE);
        // It only writes on the sockets that take listeners to a new worker.
        let read = ready.iter().filter(|(_, ready)| ready.is_readable());
        let reported: Vec<Token> = read.map(|(token, _)| *token).collect();
        if !reported.is_empty() && machine.rng.borrow_mut().chance(1, 32) {
            // It gets no processor time for a while, then reads all this.
            let mut rng = machine.rng.borrow_mut();
            let scale = *rng.pick(&[1, 100, 15_000]).expect("not empty");
            machine.pass(Duration::from_millis(1 + rng.below(scale)));
            machine.woke_at.set(Some(machine.clock.get()));
        }
        let sleeps = is_told_nothing && timeout != Some(Duration::ZERO);
        machine.asleep.set(sleeps.then(|| Sleep {
            deadline: timeout.map(|timeout| now + timeout),
            wake: timeout.map(|timeout| {
                let ticks = timeout.as_nanos().div_ceil(KERNEL_TICK.as_nanos());
                now + KERNEL_TICK * u32::try_from(ticks).expect("a short wait")
            }),
        }));
        let idle = if is_told_nothing && !sleeps {
            machine.idle_turns.get() + 1
        } else {
            0
        };
        assert!(
            idle < PATIENCE,
            "the event loop spins: it has nothing to do and does not sleep"
        );
        machine.idle_turns.set(idle);
        machine.reported.borrow_mut().extend(reported);
        Ok(ready)
    }

    fn launch_worker(&self, mut launch: WorkerLaunch<'_>) -> Result<LaunchedWorker, WorkerError> {
        let machine = &self.machine;
        assert!(!machine.is_stopping.get(), "a worker starts while all stop");
        assert_eq!(
            launch.listeners.is_none(),
            launch.paused_transfer.is_some(),
            "worker {} gets its sockets now, or later",
            launch.id
        );
        let inherited = launch.listeners.take().map(own);
        if let Some(inherited) = inherited.as_ref().filter(|sockets| !sockets.is_empty()) {
            machine.check_inherited(launch.id, &identities(inherited), launch.state);
        }
        let failures = machine.launch_failures.get();
        // One that a client had replaced starts before the wait.
        if machine.woke_at.get().is_some() {
            let this = Some((machine.clock.get(), failures > 0));
            let last = machine.replacement.replace(this);
            assert!(
                last.is_none_or(|(_, has_failed)| !has_failed),
                "a launch failed, and here is another one"
            );
        }
        if failures > 0 {
            machine.launch_failures.set(failures - 1);
            machine.go_wrong();
            machine.note(Event::LaunchFailed(launch.id));
            return Err(WorkerError::Fork(Errno::EAGAIN));
        }
        if machine.woke_at.get().is_some() {
            machine.relaunched.borrow_mut().push(launch.id);
        }
        let number = machine.launches.get() + 1;
        machine.launches.set(number);
        let (channel, peer) = Channel::generate_nonblocking(
            launch.config.command_buffer_size,
            launch.config.max_command_buffer_size,
        )
        .expect("a pair of channels");
        let (scm, peer_scm) = UnixStream::pair().expect("a pair of sockets");
        let mut worker = Worker::launch(
            &launch,
            self.generation,
            peer,
            peer_scm,
            inherited,
            Doors::new(&machine.street, number),
        );
        let mut rng = machine.rng.borrow_mut();
        // A slow one would never see the end of so many orders.
        let paces: &[u64] = if machine.crowd > 0 {
            &[1]
        } else {
            &[1, 1, 2, 8]
        };
        worker.pace = *rng.pick(paces).expect("not empty");
        if rng.chance(1, 8) {
            worker.agony = 3 * Duration::from_secs(launch.config.worker_timeout.into());
        }
        machine.note(Event::Launched {
            worker: launch.id,
            pace: worker.pace,
        });
        machine.workers.borrow_mut().insert(number, worker);
        machine.numbers.borrow_mut().insert(launch.id, number);
        Ok(LaunchedWorker {
            pid: pid_of(number),
            channel,
            scm_socket: ScmSocket::new(scm.into_raw_fd()).expect("an open socket"),
        })
    }

    fn open_exit_handle(&self, pid: pid_t) -> Result<Option<OwnedFd>, IoError> {
        let (handle, process) = UnixStream::pair()?;
        self.machine.with_worker(pid, |worker| {
            if worker.exit != Exit::Done {
                worker.watched_by.push(process);
            }
        });
        Ok(Some(handle.into()))
    }

    fn check_exit_handle(&self, _handle: &OwnedFd) -> Result<(), HubError> {
        Ok(())
    }

    fn kill_worker(&self, pid: pid_t) -> Result<(), Errno> {
        let machine = &self.machine;
        let id = machine.with_worker(pid, |worker| {
            assert!(
                worker.parent == self.generation && !worker.is_reaped,
                "another process may have the number of worker {} by now",
                worker.id
            );
            let has_taken_over = worker.is_running() && worker.has_taken_over();
            assert!(
                !has_taken_over || machine.is_stopping.get(),
                "worker {} accepts the traffic of another one, and is killed",
                worker.id
            );
            worker.is_killed |= worker.is_running();
            worker.id
        });
        machine.note(Event::Killed(id));
        machine.end(number_of(pid));
        Ok(())
    }

    fn reap_worker(&self, pid: pid_t) -> Result<WaitStatus, Errno> {
        let machine = &self.machine;
        let (id, status) = machine.with_worker(pid, |worker| {
            if worker.parent != self.generation || worker.is_reaped {
                return (worker.id, Err(Errno::ECHILD));
            }
            if worker.exit != Exit::Done {
                return (worker.id, Ok(WaitStatus::StillAlive));
            }
            worker.is_reaped = true;
            let pid = Pid::from_raw(pid);
            let status = if worker.is_killed {
                WaitStatus::Signaled(pid, Signal::SIGKILL, false)
            } else {
                WaitStatus::Exited(pid, 0)
            };
            (worker.id, Ok(status))
        });
        if status.is_ok_and(|status| status != WaitStatus::StillAlive) {
            machine.found_dead.borrow_mut().insert(id);
            machine.note(Event::Reaped(id));
        }
        status
    }

    fn kill_and_reap(&self, pid: pid_t, _description: &str) {
        let machine = &self.machine;
        if pid == NEW_MAIN {
            let new_main = machine.new_main.take().expect("a new main process");
            sometimes!(matches!(new_main.stage, Stage::Prepared(_)), MAIN_KEPT);
            let mut handlers = machine.handlers.borrow_mut();
            handlers.remove(&(self.generation + 1));
            machine.note(Event::Discarded);
            return;
        }
        self.kill_worker(pid).expect("a process of the simulation");
        machine.with_worker(pid, |worker| {
            worker.exit = Exit::Done;
            worker.is_reaped = true;
        });
    }

    fn watch_sigterm(
        &self,
        poll: &Poll,
        token: Token,
    ) -> Result<mio::net::UnixStream, ServerError> {
        let (sender, mut receiver) = mio::net::UnixStream::pair().expect("a pair of sockets");
        poll.registry()
            .register(&mut receiver, token, Interest::READABLE)
            .expect("a socket joins the poll");
        let mut handlers = self.machine.handlers.borrow_mut();
        assert!(handlers.insert(self.generation, sender).is_none());
        Ok(receiver)
    }

    fn probe_new_main(&self, _executable_path: &str) -> Result<(), UpgradeError> {
        let machine = &self.machine;
        let mishap = {
            let mut rng = machine.rng.borrow_mut();
            rng.chance(1, 2)
                .then(|| *rng.pick(&Mishap::ALL).expect("not empty"))
        };
        machine.mishap.set(mishap);
        if mishap.is_some_and(|mishap| mishap != Mishap::Unheard) {
            machine.go_wrong();
        }
        machine.note(Event::Handoff {
            generation: self.generation + 1,
            mishap,
        });
        match mishap {
            Some(Mishap::Incompatible) => Err(UpgradeError::ProbeTimeout(Duration::ZERO)),
            _ => Ok(()),
        }
    }

    fn launch_new_main(
        &self,
        executable_path: &str,
        upgrade_data: &UpgradeData,
    ) -> Result<NewMain, UpgradeError> {
        let machine = &self.machine;
        let mut snapshot = serde_json::to_value(upgrade_data).expect("a snapshot");
        let numbers: Vec<RawFd> = descriptors(&mut snapshot)
            .into_iter()
            .map(|fd| number(fd))
            .collect();
        for fd in &numbers {
            assert_eq!(is_inheritable(*fd), Some(true), "the new process gets {fd}");
        }
        machine.handed_over.replace(numbers.to_owned());
        if machine.mishap.get() == Some(Mishap::NotLaunched) {
            return Err(UpgradeError::LaunchNewMain {
                executable_path: executable_path.to_owned(),
                error: IoError::from(Errno::EAGAIN),
            });
        }
        let (confirmation, mut candidate) =
            Channel::generate(4_096, 65_536).expect("a pair of channels");
        candidate.blocking().expect("a blocking channel");
        let (transfer, _) = UnixStream::pair().expect("a pair of sockets");
        let client = snapshot["snapshot"]["upgrade_client_token"].as_u64();
        machine.new_main.replace(Some(NewProcess {
            client: Token(client.expect("the client that asked") as usize),
            stage: Stage::Launched {
                confirmation: candidate,
                inherited: numbers.into_iter().map(|fd| (fd, inherit(fd))).collect(),
            },
        }));
        Ok(NewMain {
            pid: NEW_MAIN,
            confirmation,
            transfer,
        })
    }

    fn send_payload(
        &self,
        _new_main: &mut NewMain,
        payload: &mut UpgradePayload,
        exit_handles: &[RawFd],
        deadline: Instant,
    ) -> Result<(), UpgradeError> {
        let machine = &self.machine;
        if machine.mishap.get() == Some(Mishap::CutOff) {
            return Err(UpgradeError::TransferTruncated);
        }
        let NewProcess { client, stage } = machine.new_main.take().expect("a new main process");
        let Stage::Launched {
            confirmation,
            inherited,
        } = stage
        else {
            unreachable!("the main process sends all that it knows once")
        };
        let (upgrade_data, protected) = payload.decode().expect("what was encoded");
        machine.new_main.replace(Some(NewProcess {
            client,
            stage: Stage::Informed {
                confirmation,
                inherited,
                snapshot: serde_json::to_value(&upgrade_data).expect("a snapshot"),
                protected,
                exit_handles: exit_handles.iter().map(|fd| receive(*fd)).collect(),
                deadline,
            },
        }));
        Ok(())
    }

    fn read_handshake(
        &self,
        channel: &mut Channel<UpgradeHandshake, UpgradeHandshake>,
        timeout: Duration,
    ) -> Result<UpgradeHandshake, ChannelError> {
        let machine = &self.machine;
        // Whatever the other end has to say, it has written.
        let read = |channel: &mut Channel<_, _>| {
            channel.read_message_blocking_timeout(Some(Duration::from_secs(5)))
        };
        if self.generation != machine.generation.get() {
            return read(channel);
        }
        let NewProcess { client, stage } = machine.new_main.take().expect("a new main process");
        let mishap = machine.mishap.get();
        let elapsed = {
            let mut rng = machine.rng.borrow_mut();
            let eighths = [0, 0, 0, 1, 3];
            timeout * *rng.pick(&eighths).expect("not empty") / 8
        };
        machine.pass(elapsed);
        let stage = match stage {
            Stage::Prepared(new_main) => {
                let hub = new_main
                    .take_over()
                    .expect("the new main process takes over");
                Stage::Running(Box::new(hub))
            }
            stage if mishap == Some(Mishap::Dies) => {
                drop(stage);
                Stage::Dead
            }
            stage if mishap == Some(Mishap::Hangs) => stage,
            stage => Stage::Prepared(Box::new(self.prepare(stage))),
        };
        let is_running = matches!(stage, Stage::Running(_));
        machine.new_main.replace(Some(NewProcess { client, stage }));
        match mishap {
            Some(Mishap::Hangs) => {}
            Some(Mishap::Unheard) if is_running => {}
            Some(Mishap::Late) => {
                machine.pass(timeout - elapsed);
                return read(channel);
            }
            _ => {
                if mishap == Some(Mishap::Signalled) {
                    machine.signal();
                }
                return read(channel);
            }
        }
        machine.pass(timeout - elapsed);
        Err(ChannelError::TimeoutReached(timeout))
    }
}

pub fn shuffle<T>(items: &mut [T], rng: &mut Rng) {
    for last in (1..items.len()).rev() {
        let other = rng.index(last + 1).expect("not empty");
        items.swap(last, other);
    }
}
