//! The main process that runs, its clients, and the rules that it must keep.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, remove_file},
    ops::ControlFlow,
    rc::Rc,
    time::Duration,
};

use mio::{Token, net::UnixListener};
use moonpool_walk::{Rng, sometimes};
use serde_json::Value;
use sozu::command::server::{CommandHub, ServerState, Unsettled, WorkerId};
use sozu_command_lib::{
    channel::Channel,
    config::Config,
    proto::command::{
        ClusterHashes, EventKind, HardStop, Request, Response, ResponseStatus, RunState, SoftStop,
        WorkerResponses, request::RequestType, response_content::ContentType,
    },
    state::ConfigState,
};

use crate::{
    FOLLOWED, GIVEN_IN_PARTS, HEARD_FROM_BOTH, KEPT, LEASED_BY_SOME, LEFT_OUT, LISTENERS_HELD,
    LISTENS_AGAIN, LOADED, MAIN_STOPPED, MAIN_UPGRADED, NEVER_ANSWERED, NONE_STARTS, NUMBERS_GO_ON,
    ONE_TOO_MANY, SAVED_LAST, SPARED, STOP_GIVEN_UP, STOPPED_ALREADY, TWO_AT_ONCE, UPGRADED,
    actors::is_stop,
    events::{Fate, Numbers, Reader, SUBSCRIBED, Subscriber, Unseen},
    files::{self, CONFIGURATION, SAVED_STATE, read_records},
    history::{History, Kind, STOP_TASK, Tally},
    machine::{
        Event, Host, LAUNCH_PACE, LONGEST_PAUSE, LOOK_PACE, Machine, Sleep, Stage, TICK,
        is_inheritable,
    },
    metrics::Figures,
    objects::{
        Listener, active_listeners, assert_same, clusters, hashes, label, listener_of, object,
        opens_or_closes, rules, whole,
    },
    trail::{Trail, tells},
    worker::{Exit, Worker, open_sockets, read_all},
};

/// The signal handler of the main process, among the sockets that it watches.
const SIGTERM: Token = Token(usize::MAX);
/// The task that undoes changes on the workers.
const UNDO_TASK: &str = "sozu::command::requests::UndoTask";
/// The one that replaces a worker.
const UPGRADE_TASK: &str = "sozu::command::upgrade::UpgradeWorkerTask";
/// The one that first gives a worker what it needs for its protected health checks: that of
/// the worker which replaces another one goes on with the upgrade.
const BOOTSTRAP_TASK: &str = "sozu::command::protected::WorkerBootstrapTask";
/// The one that waits for the first answer of any other worker.
const START_TASK: &str = "sozu::command::server::workers::WorkerReadinessTask";

/// What a task of the main process is about.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Task {
    /// An order of [`History::orders`].
    Order(usize),
    /// The undo of some changes on the workers that got them from the main process.
    Undo,
    /// The workers themselves: that they start, leave, or listen again.
    Upkeep,
}

/// What a client waits for.
#[derive(Debug)]
pub enum Waiting {
    /// That the main process reads its request.
    Unread(Box<Request>),
    /// The end of an order, by its place in [`History::orders`].
    Order(usize),
    /// The end of the replacement of a worker.
    Upgrade(Upgrade),
    /// The word of the main process that takes over.
    TakeOver,
    /// The end of the stop under way.
    Stop,
    /// It was refused, or there was nothing to do: the answer is known.
    Known(ResponseStatus),
    /// The main process refused to look at it for now, or did not manage to hand over.
    TurnedAway,
    /// Nothing more: it listens to the events.
    Events(Box<Subscriber>),
}

/// The replacement of a worker that a client asked for.
#[derive(Debug)]
pub struct Upgrade {
    worker: WorkerId,
    /// How many processes had been launched by then.
    launches: u32,
    /// Whether a worker that should have exited may still be there. The main process
    /// then turns the order away, unless it already holds a replacement for this one.
    pub may_be_refused: bool,
    /// Whether it can fail although nothing goes wrong from now on.
    may_fail: bool,
    /// Whether another client asked for the same one, and it goes on.
    is_second: bool,
    /// The tasks under way by then.
    tasks: BTreeSet<usize>,
    /// [`Machine::troubles`] by then.
    troubles: usize,
    /// [`Machine::deactivations`] by then.
    deactivations: usize,
    deadline: Duration,
}

/// The stop of the workers, then of the main process.
pub struct Stop {
    is_hard: bool,
    /// What the workers were told, in [`History::orders`]. The last order decides, and
    /// what went wrong with the ones before counts too.
    orders: Vec<usize>,
    /// The workers that the main process had killed, and that it counts as failures: it
    /// sent them the stop before it read that they had ended, or knew that they had when a
    /// hard stop took over from this one, which was soft.
    lost: BTreeSet<WorkerId>,
    /// The main process stayed, because a worker may still be there.
    pub is_given_up: bool,
    /// The main process knew that its workers had ended. It only sends its last answers.
    is_over: bool,
}

pub struct Client {
    pub channel: Channel<Request, Response>,
    pub waiting: Option<Waiting>,
}

impl Client {
    /// The worker that it had replaced, while it waits for the end of that.
    pub fn upgrades(&self) -> Option<WorkerId> {
        match &self.waiting {
            Some(Waiting::Upgrade(upgrade)) => Some(upgrade.worker),
            _ => None,
        }
    }

    /// Whether it listens to the events, or asked to.
    pub fn listens(&self) -> bool {
        match &self.waiting {
            Some(Waiting::Unread(request)) => {
                matches!(request.request_type, Some(RequestType::SubscribeEvents(_)))
            }
            waiting => matches!(waiting, Some(Waiting::Events(_))),
        }
    }
}

/// What the main process had when it began to read what its clients ask in a turn.
struct Reading {
    /// How many orders it had accepted.
    earlier_orders: usize,
    /// The listeners that accept traffic in each configuration that it has had since.
    always_active: BTreeSet<Listener>,
}

pub struct World {
    pub machine: Rc<Machine>,
    pub hub: CommandHub,
    /// The one that the main process started with. A reload does not change it.
    config: Config,
    pub timeout: Duration,
    pub clients: BTreeMap<usize, Client>,
    /// How many clients ever came.
    pub arrivals: usize,
    /// The one whose token the main process has not used yet.
    pub newcomer: Option<usize>,
    tokens: BTreeMap<Token, usize>,
    pub history: History,
    trail: Trail,
    /// The tasks of the main process since the last rest.
    pub tasks: BTreeMap<usize, Task>,
    /// The number of the next one.
    next_task: usize,
    /// The orders of its own that the main process sent to its workers since then.
    upkeep: BTreeSet<String>,
    pub stop: Option<Stop>,
    /// The workers that the main process had killed before it woke up, and whose end comes
    /// behind what it reads now.
    dying: BTreeSet<WorkerId>,
    /// The workers whose end the main process had read when the last turn ended.
    cut_off: BTreeSet<WorkerId>,
    /// The workers that the main process finds dead as it reads the orders of this turn,
    /// and that it had to take for alive until then.
    unproven: BTreeSet<WorkerId>,
    /// The workers whose link the main process that left in this turn had closed. The
    /// new one closes it again, and is owed nothing.
    closed: BTreeSet<WorkerId>,
    /// Until when the main process launches no worker by itself.
    pause: Option<Duration>,
    /// How many pauses in a row are due to workers that could not start.
    false_starts: u32,
    /// The workers that took orders, and had not left, when the last turn ended.
    were_there: BTreeSet<WorkerId>,
    /// The main process handed over in this turn, after it had read its orders.
    has_handed_over: bool,
    /// Those that the main process had not given up by then.
    were_kept: BTreeSet<WorkerId>,
    /// The workers that died or were launched without an order, as the main process
    /// learnt it.
    fates: Vec<Fate>,
    /// How many of these it had learnt before this turn.
    earlier_fates: usize,
    /// `None` between two turns.
    reading: Option<Reading>,
    /// What the clients that listen were told in this turn.
    heard: Vec<(usize, Response)>,
    /// Those who read the socket of the events.
    pub readers: Vec<Reader>,
    /// What the main process has yet to see of them.
    pub unseen: Option<Unseen>,
    numbers: Numbers,
    /// The main process goes on with the numbers of the one that it replaced.
    goes_on: bool,
    /// The workers that a client had replaced since the last rest, and how many
    /// processes had been launched by the first time.
    upgraded: BTreeMap<WorkerId, u32>,
    /// Those whose client left before it was told of the end.
    pub abandoned: BTreeSet<WorkerId>,
    /// What the main process had yet to see through when the last turn began.
    doubts: Unsettled,
    /// The same, since that turn ended.
    pub unsettled: Unsettled,
    /// Something happened that the main process has yet to look at.
    pub is_stirred: bool,
    /// The configuration may have changed since it was last looked at.
    has_moved: bool,
    /// A client changed it since the main process started, or this one replaced
    /// another. With `automatic_state_save`, the file of `saved_state` then follows.
    has_diverged: bool,
    /// What the file of `saved_state` held when the main process started, if it could
    /// not read it to its end. An order to save the state there may lose it.
    unloaded: Option<Vec<u8>>,
    /// How many times a main process lost a record of a saved state that it loaded.
    losses: usize,
    /// For each worker, the objects on which it may differ from the main process,
    /// because they did not decide alike.
    pub excused: BTreeMap<u32, BTreeSet<String>>,
}

/// Whether `request` may change the listeners of the workers.
pub fn changes_listeners(request: &RequestType) -> bool {
    let is_file = matches!(
        request,
        RequestType::LoadState(_) | RequestType::ReloadConfiguration(_)
    );
    is_file || listener_of(request).is_some()
}

/// The system starts a main process.
fn start(machine: &Rc<Machine>) -> (CommandHub, Config) {
    let config = Config::load_from_path(&machine.path(CONFIGURATION)).expect("a configuration");
    machine.note(Event::Booted {
        workers: config.worker_count,
        timeout: config.worker_timeout,
        faults: machine.faults.borrow().to_owned(),
    });
    let listener = UnixListener::bind(&config.command_socket).expect("a command socket");
    let events = config.events_socket_path().expect("a path");
    let events = events.map(|path| UnixListener::bind(path).expect("a socket for the events"));
    let host = Host::new(machine, machine.generation.get());
    let executable = "/usr/bin/sozu".to_owned();
    let mut hub = CommandHub::with_system(host, listener, events, config.to_owned(), executable)
        .expect("a main process");
    hub.handle_sigterm().expect("the signal is watched");
    hub.boot().expect("the workers start");
    (hub, config)
}

impl World {
    pub fn new(rng: &mut Rng) -> World {
        let machine = Machine::new(rng);
        files::write_configuration(&machine, CONFIGURATION, rng, false);
        let (hub, config) = start(&machine);
        let mut world = World {
            trail: Trail::new(&machine),
            machine,
            hub,
            config,
            timeout: Duration::ZERO,
            clients: BTreeMap::new(),
            arrivals: 0,
            newcomer: None,
            tokens: BTreeMap::new(),
            history: History::default(),
            tasks: BTreeMap::new(),
            next_task: 0,
            stop: None,
            dying: BTreeSet::new(),
            cut_off: BTreeSet::new(),
            unproven: BTreeSet::new(),
            closed: BTreeSet::new(),
            pause: None,
            false_starts: 0,
            were_there: BTreeSet::new(),
            has_handed_over: false,
            were_kept: BTreeSet::new(),
            fates: Vec::new(),
            earlier_fates: 0,
            reading: None,
            heard: Vec::new(),
            readers: Vec::new(),
            unseen: None,
            numbers: Numbers::default(),
            goes_on: false,
            upkeep: BTreeSet::new(),
            upgraded: BTreeMap::new(),
            abandoned: BTreeSet::new(),
            doubts: Unsettled::default(),
            unsettled: Unsettled::default(),
            is_stirred: true,
            has_moved: true,
            has_diverged: false,
            unloaded: None,
            losses: 0,
            excused: BTreeMap::new(),
        };
        world.has_booted();
        world
    }

    /// The main process gave its workers the configuration, then the saved state.
    fn has_booted(&mut self) {
        self.timeout = Duration::from_secs(self.config.worker_timeout.into());
        let now = self.machine.clock.get();
        self.push(Kind::Configuration, files::orders_of(&self.config), now);
        self.unloaded = None;
        let saved_state = self.config.saved_state.to_owned();
        if let Some(path) = saved_state
            && let Some((requests, is_whole)) = read_records(&path)
        {
            self.count_loss(&requests, is_whole);
            let order = self.push(Kind::SavedState, requests, now);
            if !is_whole {
                self.history.forget(order);
                self.unloaded = fs::read(&path).ok();
            }
        }
        for order in &mut self.history.orders {
            order.is_of_start = true;
        }
        self.unsettled = self.hub.unsettled();
        let first = self.unsettled.tasks.keys().next();
        self.next_task = *first.expect("the workers are awaited");
        self.learn_tasks(0);
        self.ask_workers(0, &BTreeSet::new());
        self.collect();
    }

    /// The main process is gone, with its workers. The system starts another one,
    /// maybe on other files.
    fn restart(&mut self) {
        for (id, client) in &self.clients {
            assert!(
                matches!(
                    client.waiting,
                    None | Some(Waiting::Unread(_) | Waiting::Events(_))
                ),
                "the main process leaves, and client {id} waits: {:?}",
                client.waiting
            );
        }
        self.machine.note(Event::Ended);
        // Its workers see the end of their command sockets.
        close_descriptors(&mut self.hub);
        let mut old = self.machine.workers.take();
        for worker in old.values_mut().filter(|worker| worker.is_running()) {
            let (_, is_over) = worker.read();
            assert!(is_over, "worker {} outlives the main process", worker.id);
            worker.leave(self.machine.clock.get());
        }
        self.machine.next_generation(true);
        remove_file(&self.hub.config.command_socket).expect("the command socket");
        if let Some(path) = self.events_socket() {
            remove_file(path).expect("the socket of the events");
        }
        self.readers.clear();
        self.unseen = None;
        self.numbers = Numbers::default();
        self.goes_on = false;
        let mut rng = self.machine.rng.borrow_mut().fork();
        if rng.chance(1, 2) {
            files::write_configuration(&self.machine, CONFIGURATION, &mut rng, false);
        }
        if rng.chance(1, 4) {
            files::write_state(&self.machine, SAVED_STATE, &mut rng);
        }
        (self.hub, self.config) = start(&self.machine);
        self.clients.clear();
        self.newcomer = None;
        self.tokens.clear();
        self.trail.restart(self.arrivals);
        self.history = History::default();
        self.has_diverged = false;
        self.tasks.clear();
        self.upkeep.clear();
        self.stop = None;
        self.has_a_start();
        self.were_kept.clear();
        self.fates.clear();
        self.upgraded.clear();
        self.abandoned.clear();
        self.excused.clear();
        self.has_booted();
    }

    /// The main process accepts an order at the time `now`.
    fn push(&mut self, kind: Kind, requests: Vec<Request>, now: Duration) -> usize {
        self.has_moved = true;
        let order = self.history.push(kind, requests, now, self.timeout);
        if let Some(reading) = &mut self.reading {
            let active = active_listeners(&self.history.state);
            reading
                .always_active
                .retain(|listener| active.contains(listener));
        }
        order
    }

    /// The main process is about to read what its clients ask in this turn.
    fn begin_reading(&mut self) {
        self.reading = Some(Reading {
            earlier_orders: self.history.orders.len(),
            always_active: active_listeners(&self.history.state),
        });
    }

    /// The main process is about to load the saved state that holds `requests`. It loses
    /// what comes after a record that is not whole, and a record that even an empty
    /// configuration refuses.
    fn count_loss(&mut self, requests: &[Request], is_whole: bool) {
        let mut state = self.history.state.clone();
        let is_lost = |request: &Request| {
            state.dispatch(request).is_err() && ConfigState::default().dispatch(request).is_err()
        };
        if !is_whole || requests.iter().any(is_lost) {
            self.losses += 1;
        }
    }

    /// The main process ends the orders that are over at the time `now`, or all those of
    /// its clients if it stops.
    fn conclude(&mut self, now: Duration, stops: bool) {
        for order in self.history.conclude(now, stops, &self.machine) {
            self.has_moved = true;
            let order_that_ended = &self.history.orders[order];
            self.trail.ends(order, order_that_ended);
            let is_success = order_that_ended
                .tally
                .is_some_and(|tally| tally.is_success());
            if matches!(order_that_ended.kind, Kind::SavedState) && !is_success {
                self.losses += 1;
            }
        }
    }

    /// One turn of the event loop, and what the rules say of it.
    pub fn turn(&mut self) {
        if self.end_of_patience() == Some(self.machine.clock.get()) {
            // What it does at this very instant depends on when it looked last.
            self.machine.pass(TICK);
        }
        let began = self.machine.clock.get();
        let gives_up = self.end_of_patience().is_some_and(|end| end < began) && self.may_be_there();
        self.machine.woke_at.set(None);
        let flow = self.hub.turn();
        self.doubts = std::mem::replace(&mut self.unsettled, self.hub.unsettled());
        self.check_pace(began);
        self.conclude(began, false);
        self.closed.clear();
        self.begin_reading();
        let successor = (flow == ControlFlow::Break(true)).then(|| self.replace_main());
        for fd in self.machine.handed_over.take() {
            // It is closed when its client has left since.
            assert_ne!(
                is_inheritable(fd),
                Some(true),
                "the next worker inherits descriptor {fd}"
            );
        }
        let first = self.history.orders.len();
        if self.hub.run_state == ServerState::Stopping {
            // It no longer reads what its workers and its clients write.
            self.machine.reported.take();
            self.conclude(began, true);
            self.check_end();
            self.learn_tasks(first);
        } else {
            assert_ne!(flow, ControlFlow::Break(false), "nobody asked it to stop");
            if gives_up {
                self.main_gives_up();
            }
            let unread = self.main_reads(successor);
            self.learn_tasks(first);
            self.ask_workers(first, &unread);
            self.check_stop();
            self.check_routes();
            self.check_count();
        }
        self.collect();
        self.reading = None;
        self.tell_events();
        self.tell_readers(successor.is_some());
        self.machine.is_stopping.set(self.stop.is_some());
        if flow == ControlFlow::Break(false) {
            sometimes!(self.doubts.state_to_save, SAVED_LAST);
            assert!(!self.unsettled.state_to_save, "a change is lost");
            self.check_followed();
            self.check_events();
            self.restart();
        }
        let workers = self.machine.workers.borrow();
        let sessions = self.hub.workers.values();
        let ids = sessions.filter_map(|session| {
            let is_there = session.run_state == RunState::Running
                && workers[&self.machine.number(session.id)].is_running();
            is_there.then_some(session.id)
        });
        self.were_there = ids.collect();
        let sessions = self.hub.workers.values();
        let cut_off = sessions.filter(|session| session.channel.readiness.is_hup());
        self.cut_off = cut_off.map(|session| session.id).collect();
        self.were_kept = self.kept().collect();
    }

    /// The main process ends, and the one that it launched goes on in its place.
    /// Returns the client that asked for it.
    fn replace_main(&mut self) -> Token {
        let new_main = self.machine.new_main.take().expect("a new main process");
        let Stage::Running(hub) = new_main.stage else {
            unreachable!("it has said that it runs, or was given the time to")
        };
        let mut old = std::mem::replace(&mut self.hub, *hub);
        let before = std::mem::replace(&mut self.unsettled, self.hub.unsettled());
        let after = &self.unsettled;
        assert!(
            before.tasks.keys().eq(after.tasks.keys())
                && before.unanswered == after.unanswered
                && before.undecided_orders == after.undecided_orders
                && before.held_undos == after.held_undos,
            "the new main process forgets what the old one had to do:\n{before:?}\n{after:?}"
        );
        assert!(
            self.stop.is_none() && self.machine.signals.get() == 0,
            "the main process is replaced while it is told to stop"
        );
        assert_eq!(self.hub.boot_generation, old.boot_generation + 1);
        self.has_handed_over = true;
        let sessions = old.workers.values();
        let closed = sessions.filter(|session| session.channel_close_handled);
        self.closed = closed.map(|session| session.id).collect();
        close_descriptors(&mut old);
        let is_busy = self.history.open_entries().next().is_some();
        sometimes!(is_busy, MAIN_UPGRADED);
        let mut clients = self.clients.values();
        sometimes!(clients.any(Client::listens), HEARD_FROM_BOTH);
        self.history.hand_over(self.machine.restored_at.get());
        self.has_diverged = true;
        self.machine.note(Event::TookOver);
        self.machine.next_generation(false);
        self.has_a_start();
        // The numbers that it handed over are free again.
        self.machine.handed_over.take();
        new_main.client
    }

    /// The main process reads what the last wait reported: all that its workers and
    /// its clients wrote before. The new one, if a client asked for it, sees what
    /// comes after this order. Returns the workers that it has not looked at.
    fn main_reads(&mut self, successor: Option<Token>) -> BTreeSet<u32> {
        let mut reported = self.machine.reported.take();
        if let Some(client) = successor {
            let last = reported.iter().position(|token| *token == client);
            reported.truncate(last.expect("the client that asked") + 1);
        }
        let is_interrupted = self.machine.is_interrupted.get();
        if let Some(Unseen::Leaves { may_be_known }) = &mut self.unseen {
            *may_be_known |= is_interrupted;
        }
        let sessions = self.hub.workers.iter();
        let unread: BTreeSet<u32> = sessions
            .filter(|(token, session)| {
                // A wait cut short reports nothing. The main process still finds that a
                // worker has left when it writes to it, and then reads its last answers.
                let has_ended = session.channel.readiness.is_hup();
                (is_interrupted && !has_ended) || (successor.is_some() && !reported.contains(token))
            })
            .map(|(_, session)| self.machine.number(session.id))
            .collect();
        for entry in self.history.open_entries() {
            for (number, reception) in &mut entry.asked {
                if let Some(answer) = &mut reception.answer {
                    answer.is_read |= !unread.contains(number);
                }
            }
        }
        let woke_at = self.machine.woke_at.get();
        let mut now = woke_at.expect("the main process waited");
        self.dying = self.killed_before(&reported, now);
        self.unproven = self.machine.found_dead.take();
        let unproven = &self.doubts.unproven_exits;
        self.unproven.retain(|worker| unproven.contains(worker));
        let requests = self.unread_requests();
        self.earlier_fates = self.fates.len();
        self.learn_fates(&reported);
        for token in reported {
            if let Some(session) = self.hub.workers.get(&token) {
                let id = session.id;
                self.dying.remove(&id);
                self.learn_end(id);
                continue;
            }
            if token == Token(0) {
                continue;
            }
            if token == SIGTERM {
                for _ in 0..self.machine.signals.take() {
                    // The first one lets the workers finish, the next one does not.
                    self.main_stops(self.stop.is_some(), now);
                }
                continue;
            }
            if self.unseen.is_some() && !self.tokens.contains_key(&token) {
                // Who reads says nothing until it leaves.
                if self.unseen.take() == Some(Unseen::Comes) {
                    self.main_sees_reader();
                }
                continue;
            }
            let client = *self.tokens.entry(token).or_insert_with(|| {
                let client = self.newcomer.take().expect("a client that just came");
                self.machine.note(Event::Accepted { client });
                client
            });
            self.main_reads_client(client, successor == Some(token), &mut now);
        }
        self.unproven.clear();
        sometimes!(requests > self.unread_requests() + 1, TWO_AT_ONCE);
        // Once it has cut its link with a worker that runs, it reads nothing more of it.
        let sessions = self.hub.workers.values();
        let cut_off = sessions.filter(|session| session.channel.readiness.is_hup());
        let cut_off: BTreeSet<u32> = cut_off
            .map(|session| self.machine.number(session.id))
            .collect();
        for (number, worker) in self.machine.workers.borrow_mut().iter_mut() {
            worker.is_cut_off |= worker.is_running() && cut_off.contains(number);
            if !unread.contains(number) && !worker.is_cut_off {
                worker.events_read = worker.events.len();
            }
        }
        unread
    }

    /// The workers that the main process has not given up.
    fn kept(&self) -> impl Iterator<Item = WorkerId> {
        let sessions = self.hub.workers.values();
        let kept = sessions.filter(|session| session.run_state != RunState::Stopped);
        kept.map(|session| session.id)
    }

    /// What became of the workers in this turn, but for those whose end the main process
    /// learns from what was `reported`.
    fn learn_fates(&mut self, reported: &[Token]) {
        let launched = self.machine.relaunched.take().into_iter();
        self.fates.extend(launched.map(|worker| Fate {
            kind: EventKind::WorkerRelaunched,
            worker,
            is_told: Some(true),
        }));
        let sessions = reported.iter().map(|token| self.hub.workers.get(token));
        let ids = sessions.flatten().map(|session| session.id);
        let read: BTreeSet<_> = ids.filter(|id| !self.dying.contains(id)).collect();
        let known: Vec<_> = self.were_kept.difference(&read).copied().collect();
        for worker in known {
            self.learn_end(worker);
        }
    }

    /// The main process may have learnt in this turn that `worker` has died, or had it
    /// killed.
    fn learn_end(&mut self, worker: WorkerId) {
        let is_kept = self.kept().any(|id| id == worker);
        if is_kept || !self.were_kept.remove(&worker) {
            return;
        }
        // One that was told to leave ends as it should.
        let workers = self.machine.workers.borrow();
        let has_farewell = workers[&self.machine.number(worker)].farewell.is_some();
        self.fates.push(Fate {
            kind: EventKind::WorkerKilled,
            worker,
            is_told: if self.stop.is_some() || has_farewell {
                Some(false)
            } else {
                (!self.upgraded.contains_key(&worker)).then_some(true)
            },
        });
    }

    /// The workers among `reported` that the main process had already killed at the time
    /// `now`: this is the end of their link. The system reports it once more when the main
    /// process has closed its own side, which tells nothing new.
    fn killed_before(&self, reported: &[Token], now: Duration) -> BTreeSet<WorkerId> {
        let workers = self.machine.workers.borrow();
        let sessions = reported.iter().map(|token| self.hub.workers.get(token));
        let ids = sessions.flatten().map(|session| session.id);
        ids.filter(|id| !self.cut_off.contains(id))
            .filter(|id| workers[&self.machine.number(*id)].was_killed_before(now))
            .collect()
    }

    /// The main process reads the request of a client, which `is_replaced` says
    /// replaced it.
    fn main_reads_client(&mut self, id: usize, is_replaced: bool, now: &mut Duration) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let request = match client.waiting.take() {
            Some(Waiting::Unread(request)) => *request,
            other => {
                client.waiting = other;
                return;
            }
        };
        let waiting = self.main_treats(request.to_owned(), is_replaced, *now);
        let request = request.request_type.expect("a request");
        self.trail.begins(id, &request, &waiting);
        if matches!(request, RequestType::UpgradeMain(_)) {
            // It waited for the new main process.
            *now = self.machine.clock.get();
        }
        self.clients.get_mut(&id).expect("the client").waiting = Some(waiting);
    }

    /// What the main process makes of `request` at the time `now`, and what the client
    /// waits for from then on.
    fn main_treats(&mut self, request: Request, is_replaced: bool, now: Duration) -> Waiting {
        let refusal = Waiting::Known(ResponseStatus::Failure);
        let kind = match request.request_type.as_ref().expect("a request") {
            RequestType::UpgradeMain(_) if is_replaced => return Waiting::TakeOver,
            RequestType::UpgradeMain(_) => {
                assert!(
                    self.may_stay(),
                    "nothing kept the main process from its upgrade"
                );
                return Waiting::TurnedAway;
            }
            RequestType::SoftStop(_) => {
                self.main_stops(false, now);
                return Waiting::Stop;
            }
            RequestType::HardStop(_) => {
                self.main_stops(true, now);
                return Waiting::Stop;
            }
            RequestType::SaveState(path) => {
                self.check_saved(path);
                self.unloaded = None;
                return Waiting::Known(ResponseStatus::Ok);
            }
            RequestType::SubscribeEvents(_) => {
                let workers = self.machine.workers.borrow();
                let missed = self.earlier_fates..self.fates.len();
                let subscriber = Subscriber::new(workers.iter(), missed);
                return Waiting::Events(Box::new(subscriber));
            }
            RequestType::QueryClustersHashes(_) => Kind::Hashes(hashes(&self.history.state)),
            RequestType::Status(_) => {
                let sessions = self.hub.workers.values();
                Kind::Status(sessions.map(|s| (s.id, s.run_state)).collect())
            }
            RequestType::QueryMetrics(options) => Kind::Metrics {
                is_merged: !options.workers,
            },
            RequestType::UpgradeWorker(_) if self.stop.is_some() => return Waiting::TurnedAway,
            RequestType::UpgradeWorker(worker) => {
                if let Some(replacement) = self.doubts.unfenced_replacements.get(worker) {
                    // It looks for the replacement that it had to kill.
                    self.unproven.remove(replacement);
                }
                return Waiting::Upgrade(self.upgrade_of(*worker, now));
            }
            _ if self.has_unproven_exit() => return Waiting::TurnedAway,
            request if self.unsettled.holds_listener_set && changes_listeners(request) => {
                sometimes!(true, LISTENERS_HELD);
                return Waiting::TurnedAway;
            }
            RequestType::SetMetricDetail(_) => Kind::Lease,
            RequestType::LoadState(path) => return self.main_loads(path, now),
            RequestType::ReloadConfiguration(path) => {
                let path = match path.as_str() {
                    "" => &self.config.config_path,
                    path => path,
                };
                let Ok(config) = Config::load_from_path(path) else {
                    return refusal;
                };
                let orders = files::orders_of(&config);
                self.has_diverged = true;
                return Waiting::Order(self.push(Kind::Configuration, orders, now));
            }
            _ => {
                let state = &self.history.state;
                match state.clone().dispatch(&request) {
                    Ok(()) => {
                        self.has_diverged = true;
                        Kind::Change
                    }
                    Err(error) if state.removed_with_its_cluster(&request, &error) => {
                        return Waiting::Known(ResponseStatus::Ok);
                    }
                    Err(_) => return refusal,
                }
            }
        };
        Waiting::Order(self.push(kind, vec![request], now))
    }

    /// The main process reads a file of changes. When the file is cut, those that come
    /// before stay, and nobody looks at what the workers say of them.
    fn main_loads(&mut self, path: &str, now: Duration) -> Waiting {
        let Some((requests, is_whole)) = read_records(path) else {
            return Waiting::Known(ResponseStatus::Failure);
        };
        self.count_loss(&requests, is_whole);
        let order = self.push(Kind::SavedState, requests, now);
        self.has_diverged = true;
        if is_whole {
            sometimes!(!self.history.orders[order].entries.is_empty(), LOADED);
            return Waiting::Order(order);
        }
        self.history.forget(order);
        Waiting::Known(ResponseStatus::Failure)
    }

    /// The main process is told to stop. It joins the stop under way, unless this one
    /// is the first hard one.
    fn main_stops(&mut self, is_hard: bool, now: Duration) {
        let under_way = self.stop.take().filter(|stop| !stop.is_given_up);
        let mut stop = match under_way {
            Some(stop) if stop.is_hard || !is_hard => {
                self.stop = Some(stop);
                return;
            }
            Some(mut stop) => {
                self.history.give_up(*stop.orders.last().expect("an order"));
                let workers = self.machine.workers.borrow();
                let gone = workers.values().filter(|w| w.is_killed && w.is_reaped);
                stop.lost.extend(gone.map(|worker| worker.id));
                stop
            }
            None => Stop {
                is_hard,
                orders: Vec::new(),
                lost: BTreeSet::new(),
                is_given_up: false,
                is_over: false,
            },
        };
        let request = if is_hard {
            RequestType::HardStop(HardStop {})
        } else {
            RequestType::SoftStop(SoftStop {})
        };
        let order = self.push(Kind::Stop { is_hard }, vec![request.into()], now);
        stop.is_hard = is_hard;
        let workers = self.machine.workers.borrow();
        // One that still waits to be told to serve is not asked.
        let is_asked = |id: &&WorkerId| {
            let worker = &workers[&self.machine.number(**id)];
            worker.heir_of.is_none() || worker.told_to_listen.is_some()
        };
        stop.lost.extend(self.dying.iter().filter(is_asked));
        drop(workers);
        stop.orders.push(order);
        self.stop = Some(stop);
        // It interrupts the replacements of workers.
        self.machine.go_wrong();
    }

    /// The main process gave a task to each order that it accepted, in turn: those
    /// from the index `first` on are new.
    fn learn_tasks(&mut self, first: usize) {
        let orders = first..self.history.orders.len();
        // The task of a load that went wrong is gone already.
        let is_gone = |order: &usize| self.history.orders[*order].tally.is_some();
        let (mut gone, mut accepted): (VecDeque<usize>, VecDeque<usize>) =
            orders.partition(is_gone);
        let kind_of = |order: &usize| self.history.orders[*order].kind.task();
        let new: Vec<_> = self.unsettled.tasks.range(self.next_task..).collect();
        // Before it reads the orders of the turn, it looks at the stop under way.
        let stops = accepted.iter().filter(|order| kind_of(order) == STOP_TASK);
        let mut looks = new.iter().filter(|(_, task)| **task == STOP_TASK).count() - stops.count();
        let mut learnt = Vec::new();
        for (id, kind) in new {
            while self.next_task < *id {
                let order = gone.pop_front().expect("a task that nobody asked for");
                learnt.push((self.next_task, Task::Order(order)));
                self.next_task += 1;
            }
            self.next_task += 1;
            let is_look = *kind == STOP_TASK && looks > 0;
            looks -= usize::from(is_look);
            let is_next = |order: &mut usize| !is_look && kind_of(order) == *kind;
            let task = match accepted.pop_front_if(is_next) {
                Some(order) => Task::Order(order),
                None if *kind == UNDO_TASK => Task::Undo,
                None => Task::Upkeep,
            };
            learnt.push((*id, task));
        }
        for order in gone {
            learnt.push((self.next_task, Task::Order(order)));
            self.next_task += 1;
        }
        assert!(accepted.is_empty(), "an accepted order has no task");
        for (id, task) in learnt {
            if let Task::Order(order) = task {
                self.history.orders[order].task = Some(id);
            }
            self.tasks.insert(id, task);
        }
    }

    /// The main process sends the orders from the index `first` on to every worker
    /// that has not left, but nothing except a stop to one that has finished its own.
    /// The others will never answer: it knows that once it has looked at them, which it
    /// has not for those of `unread`.
    fn ask_workers(&mut self, first: usize, unread: &BTreeSet<u32>) {
        let mut workers = self.machine.workers.borrow_mut();
        let mut open = BTreeSet::new();
        let unsettled = &self.unsettled;
        let has_handed_over = std::mem::take(&mut self.has_handed_over);
        let mut sessions = self.hub.workers.values();
        let one_stays = sessions.any(|session| {
            let number = self.machine.number(session.id);
            let worker = &workers[&number];
            let has_spoken = !unread.contains(&number) && worker.has_spoken;
            let has_finished = has_spoken && worker.finished.is_some();
            session.is_active() && !worker.is_known_to_have_finished && !has_finished
        });
        for session in self.hub.workers.values() {
            let number = self.machine.number(session.id);
            let has_left = session.run_state == RunState::Stopped;
            // It listens to a channel until it has seen its end, or knows that the
            // process has ended.
            let is_gone = has_left && !unsettled.unproven_exits.contains(&session.id);
            let is_unread = unread.contains(&number);
            let worker = workers.get_mut(&number).expect("a worker");
            // It reads the last answers first. It sees the end in its next turn, or at
            // once if it had something to write to this worker.
            let has_spoken = !is_unread && std::mem::take(&mut worker.has_spoken);
            let is_closed = session.channel_close_handled || self.closed.contains(&session.id);
            if !is_closed && (!is_gone || is_unread || has_spoken) {
                open.insert(number);
            }
            // It says nothing more after that answer.
            worker.is_known_to_have_finished |= has_spoken && worker.finished.is_some();
            for order in &self.history.orders[first..] {
                // A stop is also for the replacement of a worker that it finds dying.
                let task = order.task.expect("the task of an order");
                let is_asked = match order.kind {
                    Kind::Stop { .. } => {
                        let id = format!("{}-{task}-0", session.id);
                        !has_left || unsettled.unanswered.contains(&id)
                    }
                    _ => {
                        let is_spared = !has_left && worker.is_known_to_have_finished;
                        sometimes!(is_spared, SPARED);
                        !has_left && !is_spared
                    }
                };
                if !is_asked {
                    continue;
                }
                for entry in order.entries.clone() {
                    // One that drains has no socket to open or to close any more.
                    if one_stays
                        && !session.is_active()
                        && opens_or_closes(self.history.entries[entry].request())
                    {
                        sometimes!(true, LEFT_OUT);
                        continue;
                    }
                    worker.due.push_back(entry);
                    let asked = &mut self.history.entries[entry].asked;
                    asked.insert(number, Default::default());
                }
            }
        }
        for entry in self.history.open_entries() {
            let is_stop = is_stop(entry.request());
            for (number, reception) in &mut entry.asked {
                if reception.answer.is_none() && !open.contains(number) {
                    let is_done = is_stop && workers[number].is_known_to_have_finished;
                    sometimes!(is_done, STOPPED_ALREADY);
                    reception.has_left(is_done);
                }
            }
        }
        if has_handed_over {
            // The new main process does not know what the old one had read.
            for worker in workers.values_mut() {
                worker.is_known_to_have_finished = false;
            }
        }
        for order in &unsettled.unanswered {
            let (worker, task, _) = parts_of(order);
            if self.tasks[&task] != Task::Upkeep {
                continue;
            }
            self.upkeep.insert(order.to_owned());
            if self.doubts.deaf_workers.contains(&worker) {
                assert!(
                    !self.machine.is_stopping.get(),
                    "worker {worker} is asked to listen again while all stop"
                );
                sometimes!(!self.is_waited_for(worker), LISTENS_AGAIN);
            }
        }
        let upkeep = self.upkeep.iter().map(|order| parts_of(order));
        let under_way = upkeep.filter(|(_, task, _)| unsettled.tasks.contains_key(task));
        let in_upkeep: BTreeSet<_> = under_way.map(|(worker, ..)| worker).collect();
        for (number, worker) in workers.iter_mut() {
            let is_heard = !unread.contains(number) && std::mem::take(&mut worker.has_answered);
            worker.is_silent &= !is_heard || in_upkeep.contains(&worker.id);
        }
    }

    /// Whether the main process has a reason not to hand over in this turn: something
    /// went wrong, or a worker is about to start, to stop or to be replaced.
    fn may_stay(&self) -> bool {
        let has_upkeep = |unsettled: &Unsettled| {
            let mut kinds = unsettled.tasks.values();
            kinds.any(|kind| *kind != UNDO_TASK && !Kind::HANDED_OVER.contains(kind))
                || !unsettled.unready_workers.is_empty()
                || !unsettled.unproven_exits.is_empty()
                || !unsettled.upgrades_to_retry.is_empty()
        };
        self.machine.mishap.get().is_some()
            || self.machine.signals.get() > 0
            || self.stop.is_some()
            || has_upkeep(&self.doubts)
            || has_upkeep(&self.unsettled)
    }

    /// The main process reads the order to replace `worker`.
    fn upgrade_of(&mut self, worker: WorkerId, now: Duration) -> Upgrade {
        // Two upgrades of one worker exclude each other.
        let is_first = !self.upgraded.contains_key(&worker);
        let launches = self.machine.launches.get();
        self.upgraded.entry(worker).or_insert(launches);
        let workers = self.machine.workers.borrow();
        let mut sessions = self.hub.workers.values();
        let is_sound = sessions.any(|session| {
            session.id == worker
                && self.were_there.contains(&worker)
                && session.run_state == RunState::Running
                && workers[&self.machine.number(session.id)].is_sound
        });
        let may_be_refused = self.has_unproven_exit();
        Upgrade {
            worker,
            launches,
            may_be_refused,
            may_fail: !is_sound || !is_first || may_be_refused,
            is_second: self.is_waited_for(worker) || self.abandoned.contains(&worker),
            tasks: self.unsettled.tasks.keys().copied().collect(),
            troubles: self.machine.troubles.get(),
            deactivations: self.machine.deactivations.get(),
            deadline: now + self.timeout,
        }
    }

    /// Whether a client waits for the replacement of `worker`.
    fn is_waited_for(&self, worker: WorkerId) -> bool {
        let mut clients = self.clients.values();
        clients.any(|client| client.upgrades() == Some(worker))
    }

    /// The main process has the worker `old` leave, since a client had it replaced.
    fn check_replacement(&self, old: WorkerId) {
        assert!(
            self.is_waited_for(old) || self.abandoned.contains(&old),
            "worker {old} is replaced, and nobody asked for it, or was told that it is not"
        );
        let launches = self.upgraded[&old];
        let workers = self.machine.workers.borrow();
        let mut new = workers.range(launches + 1..);
        assert!(
            new.any(|(_, worker)| {
                self.were_there.contains(&worker.id) || worker.has_taken_over()
            }),
            "worker {old} is told to leave, and no new one is there"
        );
    }

    /// The main process has `worker` accept traffic again on the sockets that it gave in the
    /// `handoff`.
    fn check_return(&self, worker: WorkerId, handoff: &str) {
        let workers = self.machine.workers.borrow();
        let mut heirs = workers
            .values()
            .filter(|heir| heir.heir_of.as_deref() == Some(handoff));
        assert!(
            heirs.all(|heir| !heir.is_running()),
            "worker {worker} takes its sockets back, and a new one has them"
        );
    }

    /// A client is told that the replacement of a worker is over, and `message`.
    fn check_upgrade(&self, upgrade: &Upgrade, status: ResponseStatus, message: &str) {
        let workers = self.machine.workers.borrow();
        if status == ResponseStatus::Ok {
            let mut old = workers.values().filter(|w| w.id == upgrade.worker);
            let old = old.next().expect("a worker to replace");
            assert!(
                !old.is_running() || old.lingers(),
                "the old worker still runs"
            );
            let is_over = match &old.farewell {
                Some(order) => old.done.contains(order),
                // It died before.
                None => message.contains("was already stopped"),
            };
            assert!(
                is_over,
                "the old worker did not say that its sessions are over"
            );
            let orders = |id| {
                let orders = self.upkeep.iter();
                orders.filter(move |order| parts_of(order).0 == id)
            };
            // One that has the sockets of the old one goes on, whoever asked for it.
            let has_its_sockets =
                |worker: &Worker| worker.heir_of.is_some() && worker.heir_of == old.paused;
            let new = workers.iter().find(|(number, worker)| {
                let is_new = **number > upgrade.launches || has_its_sockets(worker);
                // One that says nothing when it is told to accept traffic is told again:
                // what it makes of the first order no longer counts.
                let has_done_all = worker.has_taken_over()
                    || orders(worker.id).all(|order| worker.done.contains(order));
                // An upgrade of the new worker can have failed since.
                is_new
                    && worker.is_ready
                    && (has_done_all || self.upgraded.contains_key(&worker.id))
            });
            let (_, new) = new.expect("a new worker that did all that it was asked");
            sometimes!(new.has_taken_over(), GIVEN_IN_PARTS);
            return;
        }
        // The worker gives the socket of a listener that the main process stopped wanting
        // meanwhile.
        let gives_too_much = self.machine.deactivations.get() > upgrade.deactivations
            && message.contains("listener manifest");
        assert!(
            upgrade.may_fail
                || gives_too_much
                || self.machine.troubles.get() > upgrade.troubles
                || self.machine.clock.get() > upgrade.deadline,
            "an upgrade fails, and nothing went wrong"
        );
        let old = || &workers[&self.machine.number(upgrade.worker)];
        if message.ends_with("keeps serving") {
            self.check_kept(old(), message);
        }
        if message.ends_with("wait for that upgrade to finish") {
            // It may be told to listen again, after an upgrade that went wrong.
            let is_restored = |task| upgrade.tasks.contains(&task);
            assert!(
                upgrade.is_second || old().told_to_listen.is_some_and(is_restored),
                "nobody else has worker {} replaced",
                upgrade.worker
            );
        }
    }

    /// A client is told that the worker `old`, that it had replaced, keeps serving.
    fn check_kept(&self, old: &Worker, message: &str) {
        let serves = if message.ends_with("listens again and keeps serving") {
            // It said so. It can have died since.
            let mut orders = self.upkeep.iter().filter(|order| {
                let (worker, task, _) = parts_of(order);
                worker == old.id && Some(task) == old.told_to_listen
            });
            old.told_to_listen.is_some() && orders.all(|order| old.done.contains(order))
        } else {
            self.serves(old)
        };
        assert!(
            serves,
            "a client is told that worker {} serves, and it does not: {message}",
            old.id
        );
    }

    /// Whether the main process, which did not ask the worker `old` to listen again, could
    /// say in this turn that it serves.
    ///
    /// The model does not know between which orders of the turn it decided so. It holds it
    /// only to the listeners that were active all along. An order of this turn that
    /// activates one of these changes nothing, and is no excuse.
    fn serves(&self, old: &Worker) -> bool {
        let reading = self.reading.as_ref();
        let reading = reading.expect("the listeners of this turn were not recorded");
        let mut wanted = reading.always_active.clone();
        // It may still be at the orders that it was launched with, or the main process
        // may not have sent it yet some that it accepted.
        let received = old.inbox.iter().filter_map(|order| {
            let (_, task, _) = parts_of(&order.id);
            // The main process undoes nothing by activating a listener.
            let is_earlier = matches!(
                self.tasks[&task],
                Task::Order(order) if order < reading.earlier_orders
            );
            order.content.request_type.as_ref().filter(|_| is_earlier)
        });
        let earlier = &self.history.orders[..reading.earlier_orders];
        let earlier = earlier.last().map_or(0, |order| order.entries.end);
        let due = old.due.iter().filter(|entry| **entry < earlier);
        let due = due.map(|entry| self.history.entries[*entry].request());
        for request in received.chain(due) {
            if let RequestType::ActivateListener(activate) = request {
                wanted.remove(&(activate.proxy, activate.listener_key()));
            }
        }
        // The main process may not know that it died.
        !old.is_running() || old.paused.is_none() && old.missing(&wanted).is_empty()
    }

    /// The main process keeps none of the listening sockets that a worker gave, and leaves
    /// none unread: the kernel would have new connections wait there, and nobody would
    /// accept them. Once it stops, that holds each time that it sleeps, whether or not the
    /// worker answers. Until then, it holds `at_rest`, and for a worker that is gone each time
    /// that it sleeps without an upgrade of any worker under way, or a bootstrap.
    fn check_given_sockets(&self, at_rest: bool) {
        let bound = self.machine.street.borrow().sockets();
        let (Some(open), Some(bound)) = (open_sockets(), bound) else {
            return;
        };
        let workers = self.machine.workers.borrow();
        let mut held = BTreeMap::new();
        for socket in workers.values().flat_map(|w| w.sockets.values().copied()) {
            *held.entry(socket).or_insert(0) += 1;
        }
        // It cannot know that a worker sent some, unless this one says so, and may have yet to
        // look. They can be those that a worker which is gone gave before.
        let surprising = workers
            .values()
            .filter(|w| self.stop.is_none() && w.is_running() && (w.is_silent || !at_rest));
        let unread: BTreeSet<_> = surprising.flat_map(|w| &w.given).collect();
        let is_due = at_rest || self.stop.is_some();
        let mut tasks = self.unsettled.tasks.values();
        let is_upgrading = tasks.any(|kind| [UPGRADE_TASK, BOOTSTRAP_TASK].contains(kind));
        for (worker, socket) in workers
            .values()
            .filter(|w| is_due || !(w.is_running() || is_upgrading))
            .flat_map(|w| w.given.iter().map(|s| (w.id, s)))
        {
            assert_eq!(
                open.get(socket),
                held.get(socket),
                "the main process keeps a listening socket of worker {worker}"
            );
            assert!(
                held.contains_key(socket) || unread.contains(socket) || !bound.contains(socket),
                "a listening socket of worker {worker} waits unread, and nobody accepts its connections"
            );
        }
    }

    /// Whether a worker has left, or was told to, and the main process has no proof
    /// that its process has ended. It collects its own children, and watches those of
    /// the main process that it replaced.
    fn has_unproven_exit(&self) -> bool {
        if !self.unproven.is_empty() {
            return true;
        }
        let generation = self.machine.generation.get();
        let workers = self.machine.workers.borrow();
        self.hub.workers.values().any(|session| {
            let worker = &workers[&self.machine.number(session.id)];
            let is_proven = if worker.parent == generation {
                worker.is_reaped
            } else {
                worker.exit == Exit::Done
            };
            session.run_state == RunState::Stopped && !is_proven
        })
    }

    /// The main process saved its configuration in the file `path`.
    fn check_saved(&self, path: &str) {
        let (requests, is_whole) = read_records(path).expect("a saved state");
        assert!(is_whole, "the saved state is cut");
        let mut saved = ConfigState::default();
        for request in requests {
            saved.dispatch(&request).expect("a change that it accepts");
        }
        let expected = &self.history.state;
        assert_same("the saved state", expected, &saved, &BTreeSet::new());
        assert_eq!(
            rules(&saved),
            rules(expected),
            "the order of the saved rules"
        );
    }

    /// With `automatic_state_save`, the file holds what the clients made of the
    /// configuration.
    fn check_followed(&self) {
        let path = self.config.saved_state.as_ref();
        let path = path.filter(|_| self.config.automatic_state_save && self.has_diverged);
        if let Some(path) = path {
            sometimes!(true, FOLLOWED);
            self.check_saved(path);
            let copies = (1..).map_while(|n| fs::read(format!("{path}.kept-{n}")).ok());
            let copies: Vec<Vec<u8>> = copies.collect();
            assert!(copies.len() <= self.losses, "a copy for nothing");
            if let Some(unloaded) = &self.unloaded {
                sometimes!(true, KEPT);
                assert!(
                    copies.contains(unloaded),
                    "the records that the main process could not read are lost"
                );
            }
        }
    }

    /// The main process stays although it was told to stop, if a worker has not ended
    /// by then: as long after the last answer as the workers had to answer.
    fn end_of_patience(&self) -> Option<Duration> {
        let stop = self.stop.as_ref().filter(|stop| !stop.is_given_up)?;
        Some(self.last_tally(stop)?.at + self.timeout)
    }

    /// Whether the process of a worker that has left, or was told to, still is there.
    fn may_be_there(&self) -> bool {
        let workers = self.machine.workers.borrow();
        self.hub.workers.values().any(|session| {
            let worker = &workers[&self.machine.number(session.id)];
            session.run_state == RunState::Stopped && worker.exit != Exit::Done
        })
    }

    /// Whether the main process may cut its link with a worker that still runs: when the
    /// time of a hard stop is over, and the worker `number` did not answer.
    fn may_cut(&self, number: u32) -> bool {
        let Some(stop) = self.stop.as_ref().filter(|stop| stop.is_hard) else {
            return false;
        };
        let order = &self.history.orders[*stop.orders.last().expect("an order")];
        let told = &self.history.entries[order.entries.clone()];
        order.tally.is_some_and(|tally| !tally.is_complete)
            && told.iter().any(|entry| {
                let reception = entry.asked.get(&number);
                reception.is_some_and(|reception| reception.heard().is_none())
            })
    }

    /// The main process stays, and says so to those who asked it to stop.
    fn main_gives_up(&mut self) {
        sometimes!(true, STOP_GIVEN_UP);
        self.stop.as_mut().expect("the stop").is_given_up = true;
        for client in self.clients.values_mut() {
            if matches!(client.waiting, Some(Waiting::Stop)) {
                client.waiting = Some(Waiting::Known(ResponseStatus::Failure));
            }
        }
    }

    /// The main process sees the stop through, if there is one.
    fn check_stop(&self) {
        let state = self.hub.run_state;
        let is_under_way = self.unsettled.is_stopping;
        let Some(stop) = &self.stop else {
            assert_eq!((state, is_under_way), (ServerState::Running, false));
            return;
        };
        assert_eq!(state, ServerState::WorkersStopping);
        assert_eq!(
            is_under_way, !stop.is_given_up,
            "whether it waits for its workers to end"
        );
    }

    /// The main process stops: its workers have.
    fn check_end(&mut self) {
        let stop = self.stop.as_ref().expect("nobody asked it to stop");
        assert!(!stop.is_given_up, "it said that it stayed");
        let tally = self.last_tally(stop);
        assert!(tally.is_some(), "it does not wait for its workers");
        // Behind that, it may still kill one that never said that it was ready.
        let may_be_there = !stop.is_over && self.has_unproven_exit();
        assert!(!may_be_there, "a worker may still be there");
        self.stop.as_mut().expect("the stop").is_over = true;
        sometimes!(true, MAIN_STOPPED);
    }

    /// How the last order of a stop ended, if it has.
    fn last_tally(&self, stop: &Stop) -> Option<Tally> {
        let order = *stop.orders.last().expect("an order");
        self.history.orders[order].tally
    }

    /// The workers that the main process had to kill, as it says in `message`.
    fn killed(&self, message: &str) -> Vec<WorkerId> {
        let workers = self.machine.workers.borrow();
        let killed = message.split_once("SIGKILL for worker(s) {");
        let killed: Vec<WorkerId> = killed
            .map(|(_, ids)| ids.trim_end_matches("}.").split(", "))
            .into_iter()
            .flatten()
            .map(|id| id.parse().expect("the id of a worker"))
            .collect();
        for id in &killed {
            let mut all = workers.values().filter(|worker| worker.is_killed);
            assert!(all.any(|worker| worker.id == *id), "nobody killed {id}");
        }
        killed
    }

    /// What a client is told of the stop that is over.
    fn end_of_stop(&self, message: &str) -> ResponseStatus {
        let stop = self.stop.as_ref().expect("a stop");
        let killed = self.killed(message);
        let tallies: Vec<_> = stop
            .orders
            .iter()
            .map(|order| {
                self.history.orders[*order]
                    .tally
                    .expect("a stop that is over")
            })
            .collect();
        // The sessions of a worker that had to be killed did not finish. That is the
        // failure of a soft stop, and of a hard one only if it counts that worker as lost.
        let is_lost = |worker: &WorkerId| !stop.is_hard || stop.lost.contains(worker);
        let is_success = !killed.iter().any(is_lost)
            && tallies.iter().all(|tally| tally.errors == 0)
            && tallies.last().is_some_and(|tally| tally.is_complete);
        if !is_success {
            return ResponseStatus::Failure;
        }
        let workers = self.machine.workers.borrow();
        assert!(!workers.values().any(|w| w.is_running()), "a worker runs");
        ResponseStatus::Ok
    }

    /// The main process waits for the answers that it has not read, and for no other
    /// one.
    fn check_routes(&self) {
        let workers = self.machine.workers.borrow();
        let mut due = BTreeMap::new();
        let under_way = self.history.orders.iter().filter(|o| o.tally.is_none());
        for order in under_way {
            let task = order.task.expect("the task of an order");
            for entry in &self.history.entries[order.entries.clone()] {
                let silent = entry.asked.iter().filter(|(_, r)| r.heard().is_none());
                for (number, _) in silent {
                    due.insert((workers[number].id, task, entry.index), &entry.label);
                }
            }
        }
        let awaited = self
            .unsettled
            .unanswered
            .iter()
            .map(|order| parts_of(order));
        let mut awaited: BTreeSet<_> = awaited.collect();
        awaited.retain(|(_, task, _)| matches!(self.tasks[task], Task::Order(_)));
        assert!(
            due.keys().eq(&awaited),
            "the main process waits for {awaited:?}, and these are due: {due:?}"
        );
    }

    /// There are never more workers than the configuration says, but for the
    /// replacements under way.
    fn check_count(&self) {
        let tasks = self.unsettled.tasks.values();
        let under_way = tasks.filter(|kind| **kind == UPGRADE_TASK).count();
        let replacements = under_way + self.unsettled.upgrades_to_retry.len();
        let sessions = self.hub.workers.values();
        let active = sessions
            .filter(|s| matches!(s.run_state, RunState::Running | RunState::NotAnswering))
            .count();
        let wanted = usize::from(self.config.worker_count);
        assert!(
            active <= wanted + replacements,
            "{active} workers instead of {wanted}, and {replacements} replacements"
        );
    }

    /// The main process has no reason to believe that the next worker will not start.
    fn has_a_start(&mut self) {
        self.pause = None;
        self.false_starts = 0;
    }

    /// The pace at which the main process launches workers by itself. At the top of its
    /// turn, which began at `began`, it ends the tasks that are over, in their order: it
    /// learns there that a worker will never be ready, or that one uses the sockets that it
    /// was given in several messages. It launches the missing ones, then reads what the
    /// others say.
    fn check_pace(&mut self, began: Duration) {
        let (before, after) = (&self.doubts, &self.unsettled);
        let workers = self.machine.workers.borrow();
        let worker = |id| &workers[&self.machine.number(id)];
        // Whether each start that is over by now gave a worker, and whether one was read.
        let (mut starts, mut is_one_ready) = (BTreeMap::new(), false);
        for order in &self.upkeep {
            let (id, task, index) = parts_of(order);
            let is_awaited = before.unanswered.contains(order);
            let has_done = || worker(id).done.contains(order);
            let is_unready = index == 0 && before.unready_workers.contains(&id);
            if after.tasks.contains_key(&task) {
                is_one_ready |= is_unready
                    && is_awaited
                    && !after.unanswered.contains(order)
                    && has_done()
                    // It has yet to be told to use its sockets.
                    && worker(id).heir_of.is_none();
            } else if before.tasks.get(&task) == Some(&START_TASK) {
                if is_awaited || !has_done() {
                    starts.insert(task, false);
                }
            } else if before.tasks.contains_key(&task)
                && is_unready
                && !is_awaited
                && has_done()
                && worker(id).has_taken_over()
            {
                starts.insert(task, true);
            }
        }
        drop(workers);
        for is_ready in starts.into_values() {
            if is_ready {
                self.has_a_start();
            } else if self.pause.is_none_or(|end| end <= began) {
                let pause = LAUNCH_PACE * 2u32.pow(self.false_starts.min(5));
                self.pause = Some(began + pause.min(LONGEST_PAUSE));
                self.false_starts += 1;
                sometimes!(pause > LONGEST_PAUSE, NONE_STARTS);
            }
        }
        if let Some((at, has_failed)) = self.machine.replacement.take() {
            assert!(
                self.pause.is_none_or(|end| end <= at),
                "a worker is launched at {at:?}, and none was to be until {:?}",
                self.pause
            );
            self.pause = has_failed.then(|| at + LAUNCH_PACE);
        }
        if is_one_ready {
            self.has_a_start();
        }
    }

    /// Read all that the main process wrote.
    fn collect(&mut self) {
        let (mut replaced, mut taken_back, mut given) = (Vec::new(), Vec::new(), Vec::new());
        for (number, worker) in self.machine.workers.borrow_mut().iter_mut() {
            let (orders, is_cut) = worker.read();
            for order in orders {
                let request = order.content.request_type.expect("an order");
                let (id, task, index) = parts_of(&order.id);
                assert_eq!(id, worker.id, "worker {} gets {}", worker.id, order.id);
                match self.tasks[&task] {
                    Task::Order(order) => {
                        let entry = self.history.entry(order, index);
                        let label = label(&request);
                        assert_eq!(label, self.history.entries[entry].label);
                        // It gets the orders in the order in which they were
                        // accepted.
                        let due = worker.due.pop_front();
                        assert_eq!(due, Some(entry), "{label} on worker {id}");
                    }
                    Task::Undo => {
                        assert!(
                            self.history.undo_on(*number, &request),
                            "worker {id} is told to undo {:?}, which stands",
                            object(&request)
                        );
                    }
                    Task::Upkeep => match request {
                        RequestType::SoftStop(_) => {
                            worker.farewell = Some(order.id);
                            replaced.push(id);
                        }
                        RequestType::ActivateListener(_) => {
                            worker.told_to_listen = Some(task);
                            // It has to open its sockets again, after an upgrade that was
                            // given up. The others are closed, and nobody listened meanwhile.
                            if worker.returned.is_some() {
                                self.machine.sure.borrow_mut().clear();
                            }
                        }
                        RequestType::ListenerHandoff(step) if step.resume() => {
                            worker.told_to_listen = Some(task);
                            if worker.heir_of.as_ref() != Some(&step.transfer_id) {
                                taken_back.push((id, step.transfer_id));
                            }
                        }
                        _ => {}
                    },
                }
            }
            if is_cut && self.may_cut(*number) {
                // What it had not been sent yet is lost.
                worker.due.clear();
            }
            if let Some(sockets) = worker.receive_sockets() {
                given.push((worker.id, sockets, worker.state.clone()));
            }
        }
        for (worker, sockets, state) in given {
            self.machine.check_inherited(worker, &sockets, &state);
        }
        for worker in replaced {
            self.check_replacement(worker);
        }
        for (worker, handoff) in taken_back {
            self.check_return(worker, &handoff);
        }
        let mut answers = Vec::new();
        for (id, client) in &mut self.clients {
            let responses = read_all(&mut client.channel).into_iter();
            answers.extend(responses.map(|response| (*id, response)));
        }
        for (id, response) in answers {
            self.client_reads(id, response);
        }
    }

    fn client_reads(&mut self, id: usize, response: Response) {
        let status = ResponseStatus::try_from(response.status).expect("a status");
        let client = self.clients.get_mut(&id).expect("a client");
        if status == ResponseStatus::Processing {
            assert!(client.waiting.is_some(), "client {id} waits for nothing");
            if client.listens() {
                self.heard.push((id, response));
            }
            return;
        }
        let waiting = client.waiting.take();
        self.machine.note(Event::Answered {
            client: id,
            status,
            message: match waiting {
                // The new main process gives its pid, which is a real one.
                Some(Waiting::TakeOver) => String::new(),
                _ => self.machine.without_paths(&response.message),
            },
        });
        let expected = match waiting {
            None => panic!("client {id} had its answer already"),
            Some(Waiting::Unread(_)) => panic!("client {id} is answered before it is read"),
            Some(Waiting::Known(status)) => {
                self.killed(&response.message);
                status
            }
            Some(Waiting::Events(_)) => panic!("client {id} is told that its events are over"),
            Some(Waiting::TurnedAway) => ResponseStatus::Failure,
            Some(Waiting::TakeOver) => ResponseStatus::Ok,
            Some(Waiting::Stop) => self.end_of_stop(&response.message),
            Some(Waiting::Upgrade(upgrade)) => {
                self.check_upgrade(&upgrade, status, &response.message);
                sometimes!(status == ResponseStatus::Ok, UPGRADED);
                status
            }
            Some(Waiting::Order(order)) => self.end_of_order(order, &response),
        };
        let message = &response.message;
        assert_eq!(status, expected, "client {id} is told {message:?}");
    }

    /// The main process wrote the trail, and told the clients that listen of it, and of the
    /// workers.
    fn tell_events(&mut self) {
        let (lines, of_workers) = self.trail.check();
        self.check_levels(&of_workers);
        let is_start = |line: &Value| line["verb"] == SUBSCRIBED;
        for (id, client) in &mut self.clients {
            if let Some(Waiting::Events(subscriber)) = &mut client.waiting {
                for line in &lines {
                    subscriber.follows(line, is_start(line) && self.trail.is_of(line, *id));
                }
            }
        }
        let workers = self.machine.workers.borrow();
        let told = |worker| {
            let number = self.machine.number(worker);
            (number, &*workers[&number].events)
        };
        for (id, response) in self.heard.drain(..) {
            let client = self.clients.get_mut(&id).expect("a client");
            let Some(Waiting::Events(subscriber)) = &mut client.waiting else {
                panic!("client {id} is told of an event before it listens");
            };
            subscriber.hears(response, told, &self.fates);
        }
    }

    /// The main process sees who came to read the events, or that somebody who did has left.
    fn main_sees_reader(&mut self) {
        let known = self.readers.iter().filter(|reader| !reader.waits()).count();
        if let Some(reader) = self.readers.iter_mut().find(|reader| reader.waits()) {
            let has_too_many = known == self.config.events_socket_max_readers;
            sometimes!(has_too_many, ONE_TOO_MANY);
            reader.is_seen(has_too_many);
            // It gives a number to those that it accepts, as it does to its clients.
            self.arrivals += usize::from(!has_too_many);
        }
    }

    /// Where the main process tells of the servers, if it does.
    pub fn events_socket(&self) -> Option<String> {
        self.config.events_socket_path().expect("a path")
    }

    /// The main process ended a turn, and told those who read the socket of the events. When it
    /// ends, they have to come again to the one that takes its place.
    fn tell_readers(&mut self, is_replaced: bool) {
        let has_ended = is_replaced || self.hub.run_state == ServerState::Stopping;
        let workers = self.machine.workers.borrow();
        let told = |worker| {
            let number = self.machine.number(worker);
            (number, &*workers[&number].events)
        };
        let known = self.numbers.told.len();
        let numbers = &mut self.numbers;
        (self.readers).retain_mut(|reader| reader.hears(workers.iter(), told, numbers, has_ended));
        sometimes!(
            self.goes_on && self.numbers.told.len() > known,
            NUMBERS_GO_ON
        );
        self.goes_on |= is_replaced && !self.numbers.told.is_empty();
        // The next one has yet to see those who wait, and knows nothing of the others.
        self.unseen
            .take_if(|unseen| has_ended && *unseen != Unseen::Comes);
    }

    /// The main process put these `lines` on the trail, one for each change of the metrics
    /// that a worker collects, once it has read of it.
    fn check_levels(&self, lines: &[Value]) {
        let mut workers = self.machine.workers.borrow_mut();
        for line in lines {
            let id = line["worker_id"].as_str().and_then(|id| id.parse().ok());
            let number = self.machine.number(id.expect("the id of a worker"));
            let levels = &mut workers.get_mut(&number).expect("a worker").levels;
            let change = levels.pop_front();
            assert!(
                change.is_some_and(|(_, change)| tells(line, &change)),
                "the trail says {line}, which the worker did not"
            );
        }
        for worker in workers.values() {
            let next = worker.levels.front();
            assert!(
                next.is_none_or(|(number, _)| *number >= worker.events_read),
                "the trail does not say {next:?} of worker {}",
                worker.id
            );
        }
    }

    /// The main process has told the clients that listen all that it knows.
    fn check_events(&self) {
        let workers = self.machine.workers.borrow();
        for client in self.clients.values() {
            if let Some(Waiting::Events(subscriber)) = &client.waiting {
                subscriber.check(workers.iter(), &self.fates);
            }
        }
    }

    /// What a client is told of the order `index`, which is over: whether it is a
    /// success, how many answers it got, or what they are.
    fn end_of_order(&self, index: usize, response: &Response) -> ResponseStatus {
        let order = &self.history.orders[index];
        let tally = order.tally.expect("the order is not over");
        if tally.is_cut_short {
            return ResponseStatus::Failure;
        }
        let status = if tally.is_success() {
            ResponseStatus::Ok
        } else {
            ResponseStatus::Failure
        };
        if matches!(order.kind, Kind::Change | Kind::Lease) && status == ResponseStatus::Failure {
            let silent = tally.asked - tally.ok - tally.errors;
            let says = format!("{silent} of {} workers did not answer in time", tally.asked);
            let message = &response.message;
            assert_eq!(message.ends_with(&says), !tally.is_complete, "{message}");
        }
        let workers = self.machine.workers.borrow();
        let entries = &self.history.entries[order.entries.clone()];
        // What the workers that did not refuse answered in time.
        let answers = entries
            .iter()
            .flat_map(|entry| &entry.asked)
            .filter_map(|(number, asked)| Some((workers[number].id, asked.heard()?)))
            .filter(|(_, answer)| answer.is_ok);
        match &order.kind {
            Kind::SavedState | Kind::Configuration => {
                let message = self.machine.without_paths(&response.message);
                let mut counts = message
                    .split(|c: char| !c.is_ascii_digit())
                    .filter_map(|count| count.parse().ok());
                let counts = (counts.next(), counts.next());
                let expected = (Some(tally.ok), Some(tally.errors));
                assert_eq!(counts, expected, "{message}");
                status
            }
            Kind::Hashes(main) => {
                let main = ContentType::ClusterHashes(ClusterHashes {
                    map: main.to_owned(),
                });
                let theirs = answers.map(|(worker, answer)| {
                    let content = answer.content.to_owned();
                    (worker.to_string(), content.expect("the hashes"))
                });
                let map = theirs.chain([("main".to_owned(), main.into())]).collect();
                let expected = ContentType::WorkerResponses(WorkerResponses { map });
                let expected = tally.is_success().then(|| expected.into());
                assert_eq!(response.content, expected, "the hashes of all");
                status
            }
            Kind::Status(states) => {
                let content = response.content.to_owned();
                let Some(ContentType::Workers(infos)) = content.and_then(|c| c.content_type) else {
                    panic!("the client is told {:?}", response.content);
                };
                let alive: BTreeSet<WorkerId> = answers.map(|(worker, _)| worker).collect();
                let expected: BTreeMap<WorkerId, RunState> = states
                    .iter()
                    .map(|(id, state)| match state {
                        RunState::Stopping | RunState::Stopped => (*id, *state),
                        _ if alive.contains(id) => (*id, RunState::Running),
                        _ => (*id, RunState::NotAnswering),
                    })
                    .collect();
                let infos = infos.vec.iter();
                let told = infos.map(|info| (info.id, info.run_state()));
                assert_eq!(told.collect::<BTreeMap<_, _>>(), expected);
                ResponseStatus::Ok
            }
            Kind::Lease => {
                let taken = answers.map(|(worker, answer)| {
                    let content = answer.content.to_owned();
                    let Some(ContentType::WorkerMetricDetailStatus(theirs)) =
                        content.and_then(|c| c.content_type)
                    else {
                        panic!("worker {worker} answered something else");
                    };
                    (worker.to_string(), theirs)
                });
                let taken: BTreeMap<_, _> = taken.collect();
                let content = response.content.to_owned();
                let Some(ContentType::MetricDetailStatus(told)) =
                    content.and_then(|c| c.content_type)
                else {
                    panic!("the client is told {:?}", response.content);
                };
                assert_eq!(told.workers, taken, "the workers that took the lease");
                sometimes!(tally.errors > 0 && !taken.is_empty(), LEASED_BY_SOME);
                status
            }
            Kind::Metrics { is_merged } => {
                let theirs = answers.map(|(worker, answer)| {
                    let content = answer.content.to_owned();
                    let Some(ContentType::WorkerMetrics(metrics)) =
                        content.and_then(|c| c.content_type)
                    else {
                        panic!("worker {worker} answered something else");
                    };
                    (worker.to_string(), metrics)
                });
                let theirs: BTreeMap<_, _> = theirs.collect();
                let content = response.content.to_owned();
                let Some(ContentType::Metrics(told)) = content.and_then(|c| c.content_type) else {
                    panic!("the client is told {:?}", response.content);
                };
                let says = if theirs.len() < tally.asked {
                    let (some, all) = (theirs.len(), tally.asked);
                    format!("Aggregated the metrics of {some} out of {all} workers, ")
                } else {
                    "Successfully aggregated all metrics".to_owned()
                };
                let message = &response.message;
                assert!(message.starts_with(&says), "{message}, and not {says}");
                let mut sum = Figures::default();
                let expected = if *is_merged {
                    theirs
                        .values()
                        .map(Figures::of_worker)
                        .for_each(|its| sum.add(&its));
                    BTreeMap::new()
                } else {
                    theirs
                };
                assert_eq!(told.workers, expected, "what each worker counted");
                assert_eq!(Figures::of_all(&told), sum, "what all the workers counted");
                assert!(told.main.is_empty(), "nobody comes to the main process");
                ResponseStatus::Ok
            }
            Kind::Change | Kind::Stop { .. } => status,
        }
    }

    /// The main process sleeps: it has done all that it could.
    pub fn check_asleep(&mut self, sleep: Sleep) {
        for worker in self.machine.workers.borrow().values() {
            assert!(
                !worker.is_running() || worker.due.is_empty(),
                "worker {} was not sent {:?}",
                worker.id,
                worker.due
            );
        }
        if std::mem::take(&mut self.has_moved) {
            let (expected, actual) = (&self.history.state, &self.hub.state);
            assert_same("the main process", expected, actual, &BTreeSet::new());
            assert_eq!(rules(actual), rules(expected), "the order of the rules");
        }
        assert_ne!(self.hub.run_state, ServerState::Stopping, "it stops");
        for (id, client) in &self.clients {
            let may_wait = match &client.waiting {
                None | Some(Waiting::Unread(_) | Waiting::Events(_)) => true,
                Some(Waiting::Known(_) | Waiting::TurnedAway | Waiting::TakeOver) => false,
                Some(Waiting::Upgrade(_)) => self.stop.is_none(),
                Some(Waiting::Stop) => self.stop.as_ref().is_some_and(|s| !s.is_given_up),
                Some(Waiting::Order(order)) => self.history.orders[*order].tally.is_none(),
            };
            let waiting = &client.waiting;
            assert!(may_wait, "client {id} was not told: {waiting:?}");
        }
        self.check_events();
        for reader in &self.readers {
            reader.check(self.machine.workers.borrow().iter());
        }
        let unseen = self.unseen.take();
        assert!(
            matches!(unseen, None | Some(Unseen::Leaves { may_be_known: true })),
            "the main process does not see who reads its events: {unseen:?}"
        );
        self.check_alarm(sleep);
        self.check_given_sockets(false);
        self.machine.note(Event::Slept {
            at: self.machine.clock.get(),
            until: sleep.deadline,
        });
        if sleep.deadline.is_none() && self.is_quiet() {
            self.check_rest();
        }
    }

    /// The main process wakes up in time for all that it has to do by itself.
    fn check_alarm(&self, sleep: Sleep) {
        let is_early = |deadline: Duration| sleep.deadline.is_some_and(|wake| wake <= deadline);
        let deadline = self.history.next_deadline();
        assert!(
            deadline.is_none_or(is_early),
            "an order ends at {deadline:?}, and it sleeps until {:?}",
            sleep.deadline
        );
        let unsettled = &self.unsettled;
        let awaited = unsettled.unanswered.iter().map(|order| parts_of(order).1);
        let awaited: BTreeSet<usize> = awaited.collect();
        let mut tasks = unsettled.tasks.iter();
        let alone = tasks.find(|(id, _)| !awaited.contains(id));
        assert!(
            alone.is_none() || is_early(self.machine.clock.get() + LOOK_PACE),
            "nobody owes an answer to {alone:?}, and it sleeps until {:?}",
            sleep.deadline
        );
        // Those that start count, and those that may still be there.
        let unproven = &unsettled.unproven_exits;
        let sessions = self.hub.workers.values();
        let present = sessions.filter(|session| {
            session.run_state != RunState::Stopped || unproven.contains(&session.id)
        });
        if self.stop.is_none() && present.count() < usize::from(self.config.worker_count) {
            assert!(
                self.pause.is_some_and(is_early),
                "a worker is missing, none is to be launched until {:?}, and it sleeps until {:?}",
                self.pause,
                sleep.deadline
            );
        }
        assert!(
            self.end_of_patience().is_none_or(is_early),
            "it does not look for the end of its workers"
        );
    }

    /// The workers have nothing more to do.
    pub fn is_quiet(&self) -> bool {
        let workers = self.machine.workers.borrow();
        workers.values().all(|worker| !worker.is_busy())
    }

    /// The visitors who left without an answer had to: their worker was cut short, or their
    /// listener closed. HTTP/1.1 also lets a server close a connection on which it waited for
    /// a request for too long, and one may be on its way.
    pub fn check_losses(&self) {
        let workers = self.machine.workers.borrow();
        let mut street = self.machine.street.borrow_mut();
        street.settles(self.machine.now());
        for loss in street.take_losses() {
            let has_to = match loss.worker {
                None => !self.machine.sure.borrow().contains(&loss.address),
                Some(number) => {
                    // Those of a main process that ended went with it.
                    let is_cut_short = |worker: &Worker| worker.is_cut_short;
                    workers.get(&number).is_none_or(is_cut_short)
                        || loss.is_turned_away
                        || loss.is_sent_away
                        || (loss.was_quiet && !loss.is_read)
                }
            };
            assert!(has_to, "nobody answers: {loss:?}");
        }
    }

    /// The visitors who wait although every worker did what it had to. A worker that does
    /// nothing more may have them, or their listener.
    fn left_waiting(&self) -> Vec<String> {
        let workers = self.machine.workers.borrow();
        let is_stuck = |worker: &Worker| worker.is_running() && worker.is_frozen;
        let mut waiting = self.machine.street.borrow().waiting();
        waiting.retain(|(worker, _)| match worker {
            Some(number) => !is_stuck(&workers[number]),
            None => !workers.values().any(is_stuck),
        });
        waiting.into_iter().map(|(_, visitor)| visitor).collect()
    }

    /// Whether a worker still waits for the end of a flow of UDP, or for a visitor who takes
    /// their time. One that does nothing more sees neither.
    fn waits_for_time(&self) -> bool {
        let workers = self.machine.workers.borrow();
        let street = self.machine.street.borrow();
        let mut at_work = (workers.iter()).filter(|(_, it)| it.is_running() && !it.is_frozen);
        at_work.any(|(number, _)| {
            !street.flows_of(*number).is_empty() || street.next_word(*number).is_some()
        })
    }

    /// Every worker that is still there has counted what it had to.
    pub fn check_accounts(&self) {
        for worker in self.machine.workers.borrow_mut().values_mut() {
            worker.check_accounts();
        }
    }

    /// Every worker has served its visitors.
    fn check_visitors(&self) {
        let waiting = self.left_waiting();
        assert!(waiting.is_empty(), "nobody answers {}", waiting.join("\n"));
    }

    /// The main process sleeps for ever, and so does everyone else. Either all that
    /// was asked is done and everyone agrees, or it waits for something that only a
    /// client or the end of a worker can bring.
    fn check_rest(&mut self) {
        if self.workers_serve() {
            return;
        }
        let unsettled = &self.unsettled;
        let workers = self.machine.workers.borrow();
        if self.stop.is_none() {
            for deaf in &unsettled.deaf_workers {
                assert!(
                    workers[&self.machine.number(*deaf)].is_silent,
                    "worker {deaf} answers, and is not asked to listen again"
                );
            }
            self.check_given_sockets(true);
        }
        if !unsettled.unanswered.is_empty() {
            let swallowed = |order| workers.values().any(|worker| worker.has_swallowed(order));
            for order in &unsettled.unanswered {
                assert!(swallowed(order), "{order} was answered, or never sent");
            }
            sometimes!(true, NEVER_ANSWERED);
            return;
        }
        if !unsettled.upgrades_to_retry.is_empty()
            || self.stop.as_ref().is_some_and(|stop| stop.is_given_up)
        {
            return;
        }
        assert_eq!(*unsettled, Unsettled::default(), "it sleeps for ever");
        self.check_followed();
        for (id, client) in &self.clients {
            let is_served = matches!(client.waiting, None | Some(Waiting::Events(_)));
            assert!(is_served, "client {id} waits for ever");
        }
        self.machine.note(Event::AtRest {
            at: self.machine.clock.get(),
        });
        for (number, names) in self.history.excused() {
            self.excused.entry(number).or_default().extend(names);
        }
        self.history.settle();
        self.tasks.clear();
        self.upkeep.clear();
        self.upgraded.clear();
        self.abandoned.clear();

        let our_hashes = hashes(&self.hub.state);
        let wanted = active_listeners(&self.hub.state);
        let mut running = 0;
        for session in self.hub.workers.values() {
            let number = self.machine.number(session.id);
            let worker = &workers[&number];
            if session.run_state == RunState::Stopping {
                // Its sessions never end, and the main process gave up on them.
                let farewell = worker.farewell.as_ref();
                assert!(
                    farewell.is_some_and(|order| worker.has_swallowed(order)),
                    "worker {} is told to leave, and has yet to",
                    session.id
                );
                continue;
            }
            assert!(
                worker.paused.is_none(),
                "worker {} accepts nothing at rest",
                session.id
            );
            assert_eq!(
                (session.run_state, worker.exit),
                (RunState::Running, Exit::Running),
                "worker {} at rest",
                session.id
            );
            assert!(worker.is_ready, "worker {} never was ready", session.id);
            running += 1;
            let excused = self.excused.entry(number).or_default();
            let who = format!("worker {}", session.id);
            let (ours, theirs) = assert_same(&who, &self.hub.state, &worker.state, excused);
            let differs = |name: &str| ours.contains_key(name) || theirs.contains_key(name);
            excused.retain(|name| differs(name) || differs(whole(name)));
            // A client compares the workers by the hashes of their clusters.
            let their_hashes = hashes(&worker.state);
            let (our_clusters, their_clusters) = (clusters(&ours), clusters(&theirs));
            for cluster in our_hashes.keys().chain(their_hashes.keys()) {
                let cluster = cluster.as_str();
                assert_eq!(
                    our_hashes.get(cluster) == their_hashes.get(cluster),
                    our_clusters.get(cluster) == their_clusters.get(cluster),
                    "whether {who} has the hash of {cluster}, then whether it has the cluster"
                );
            }
            let active = active_listeners(&worker.state);
            let listening: BTreeSet<_> = worker.sockets.keys().cloned().collect();
            assert!(
                listening.is_subset(&active),
                "worker {} listens on {listening:?}, and not on {active:?} only",
                session.id
            );
            let missing = worker.missing(&wanted);
            assert!(
                missing.is_empty(),
                "worker {} does not listen on {missing:?}",
                session.id
            );
        }
        assert_eq!(running, self.config.worker_count, "workers at rest");
        self.check_visitors();
        self.check_losses();
        // The main process gives the replacement of a worker up when it does not get all the
        // sockets that it asks for. That worker opens others, and nobody listens meanwhile.
        let listens = |worker: &Worker| worker.sockets.keys().eq(&wanted);
        let mut running = workers.values().filter(|worker| worker.is_running());
        if self.unread_requests() == 0 && running.all(listens) {
            let sure = self.machine.street.borrow_mut().open_doors();
            self.machine.sure.replace(sure);
        }
    }

    pub fn converged(&self) -> Result<(), String> {
        let sleeps = self.machine.asleep.get();
        let is_asleep = sleeps.is_some_and(|sleep| sleep.deadline.is_none());
        let unsettled = &self.unsettled;
        if is_asleep
            && self.is_quiet()
            && self.stop.is_none()
            && *unsettled == Unsettled::default()
            && self.left_waiting().is_empty()
            && !self.waits_for_time()
        {
            Ok(())
        } else {
            Err(format!("{:?}, {unsettled:?}", self.hub.run_state))
        }
    }
}

/// A main process ends. The kernel closes the SCM sockets of its workers, which its
/// sessions hold by number.
fn close_descriptors(hub: &mut CommandHub) {
    for session in std::mem::take(&mut hub.workers).into_values() {
        session.close_descriptors().expect("an open socket");
    }
}

impl Drop for World {
    fn drop(&mut self) {
        close_descriptors(&mut self.hub);
    }
}

/// The worker, the task and the entry that an order belongs to.
pub fn parts_of(order: &str) -> (WorkerId, usize, usize) {
    let mut parts = order.split('-');
    let mut part = || parts.next().expect("a part of the id of an order");
    (
        part().parse().expect("the id of a worker"),
        part().parse().expect("the number of a task"),
        part().parse().expect("the index of an entry"),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        net::UdpSocket,
        panic::{AssertUnwindSafe, catch_unwind},
    };

    use sozu_command_lib::proto::command::{
        ActivateListener, DeactivateListener, HttpListenerConfig, ListenerType, SocketAddress,
        WorkerRequest,
    };

    use super::*;
    use crate::worker::{Draining, identity};

    fn address() -> SocketAddress {
        SocketAddress::new_v4(127, 0, 0, 1, 80)
    }

    fn activate() -> Request {
        let activate = ActivateListener {
            address: address(),
            proxy: ListenerType::Http.into(),
            ..Default::default()
        };
        RequestType::ActivateListener(activate).into()
    }

    fn deactivate() -> Request {
        let deactivate = DeactivateListener {
            address: address(),
            proxy: ListenerType::Http.into(),
            ..Default::default()
        };
        RequestType::DeactivateListener(deactivate).into()
    }

    /// A main process whose only listener accepts traffic if `is_active`, in a turn that
    /// begins, and a worker that gave the socket of this listener and did not take it back.
    fn world_with_a_deaf_worker(is_active: bool) -> (World, Worker) {
        let mut world = World::new(&mut Rng::new(0));
        let mut state = ConfigState::default();
        let listener = HttpListenerConfig {
            address: address(),
            ..Default::default()
        };
        let add = RequestType::AddHttpListener(listener);
        state.dispatch(&add.into()).expect("a new listener");
        state.dispatch(&activate()).expect("a known listener");
        let mut worker = {
            let mut workers = world.machine.workers.borrow_mut();
            workers.pop_first().expect("a worker").1
        };
        worker.state = state.clone();
        worker.has_started = true;
        worker.sockets.clear();
        worker.inbox.clear();
        worker.due.clear();
        if !is_active {
            state.dispatch(&deactivate()).expect("a known listener");
        }
        world.history = History::default();
        world.history.state = state;
        world.begin_reading();
        (world, worker)
    }

    /// The main process accepts `request`. Returns the order, and its only entry.
    fn accept(world: &mut World, request: Request) -> (usize, usize) {
        let order = world.push(Kind::Change, vec![request], Duration::ZERO);
        (order, world.history.orders[order].entries.start)
    }

    #[test]
    fn a_worker_without_the_socket_of_an_active_listener_does_not_serve() {
        let (world, worker) = world_with_a_deaf_worker(true);
        assert!(!world.serves(&worker), "nobody asked it to listen again");

        let (world, mut worker) = world_with_a_deaf_worker(false);
        assert!(world.serves(&worker), "there is nothing to listen on");
        worker.paused = Some("a handoff".to_owned());
        assert!(
            !world.serves(&worker),
            "it accepts nothing until it resumes"
        );
    }

    #[test]
    fn a_worker_that_is_due_an_activation_serves() {
        let (mut world, mut worker) = world_with_a_deaf_worker(false);
        let (order, entry) = accept(&mut world, activate());
        world.begin_reading();
        assert!(!world.serves(&worker), "the worker is due nothing");
        worker.due.push_back(entry);
        assert!(world.serves(&worker), "it has yet to be sent the order");

        worker.due.clear();
        let task = world.next_task;
        worker.inbox.push_back(WorkerRequest {
            id: format!("{}-{task}-0", worker.id),
            content: activate(),
        });
        world.tasks.insert(task, Task::Order(order));
        assert!(world.serves(&worker), "it has yet to do the order");
        world.tasks.insert(task, Task::Upkeep);
        assert!(!world.serves(&worker), "it has yet to listen again");
    }

    #[test]
    fn an_order_of_this_turn_excuses_a_worker_only_if_it_changes_the_listener() {
        let (mut world, mut worker) = world_with_a_deaf_worker(true);
        let (order, entry) = accept(&mut world, activate());
        worker.due.push_back(entry);
        assert!(!world.serves(&worker), "the listener was active before");

        worker.due.clear();
        let task = world.next_task;
        worker.inbox.push_back(WorkerRequest {
            id: format!("{}-{task}-0", worker.id),
            content: activate(),
        });
        world.tasks.insert(task, Task::Order(order));
        assert!(!world.serves(&worker), "the same, once it is sent");

        accept(&mut world, deactivate());
        accept(&mut world, activate());
        assert!(world.serves(&worker), "it may have been decided in between");

        let (mut world, worker) = world_with_a_deaf_worker(false);
        accept(&mut world, activate());
        assert!(world.serves(&worker), "it may have been decided before");
    }

    #[test]
    fn a_retry_finds_only_the_replacement_of_its_worker() {
        let mut world = World::new(&mut Rng::new(0));
        world.unproven = BTreeSet::from([7]);
        world.doubts.upgrades_to_retry = BTreeSet::from([0, 2]);
        world.doubts.unfenced_replacements = BTreeMap::from([(0, 7)]);
        let mut may_be_refused = |worker| {
            let request = RequestType::UpgradeWorker(worker).into();
            match world.main_treats(request, false, Duration::ZERO) {
                Waiting::Upgrade(upgrade) => upgrade.may_be_refused,
                _ => panic!("the client waits for its upgrade"),
            }
        };
        assert!(may_be_refused(2), "nobody looked for worker 7 yet");
        assert!(!may_be_refused(0), "it finds that worker 7 is dead");
        assert!(!may_be_refused(2), "worker 7 is known to be dead");
    }

    #[test]
    fn a_worker_whose_link_was_closed_before_a_main_upgrade_owes_nothing() {
        let mut world = World::new(&mut Rng::new(0));
        let (order, entry) = accept(&mut world, activate());
        let task = world.next_task;
        world.history.orders[order].task = Some(task);
        world.tasks.insert(task, Task::Order(order));
        world.ask_workers(order, &BTreeSet::new());
        let owes = |world: &World, id: WorkerId| {
            let number = world.machine.number(id);
            let reception = &world.history.entries[entry].asked[&number];
            reception.heard().is_none()
        };
        let ids: Vec<_> = world.hub.workers.values().map(|s| s.id).collect();
        assert!(!ids.is_empty(), "there are workers");
        assert!(ids.iter().all(|id| owes(&world, *id)), "all were asked");

        world.closed.insert(ids[0]);
        world.ask_workers(order + 1, &BTreeSet::new());
        assert!(!owes(&world, ids[0]), "the main process gave its answer up");
        assert!(ids[1..].iter().all(|id| owes(&world, *id)), "it alone left");
    }

    /// What the panic of `check` says.
    fn refusal(check: impl FnOnce()) -> String {
        let panic = catch_unwind(AssertUnwindSafe(check)).expect_err("a panic");
        match panic.downcast::<String>() {
            Ok(message) => *message,
            Err(panic) => (*panic.downcast::<&str>().expect("a message")).to_owned(),
        }
    }

    #[test]
    fn an_upgrade_does_not_succeed_while_the_old_worker_serves() {
        let mut world = World::new(&mut Rng::new(0));
        let old = world.kept().next().expect("a worker");
        let upgrade = world.upgrade_of(old, Duration::ZERO);
        let change = |change: &dyn Fn(&mut Worker)| {
            let mut workers = world.machine.workers.borrow_mut();
            let worker = workers.get_mut(&world.machine.number(old));
            change(worker.expect("the old worker"));
        };
        let refusal =
            || refusal(|| world.check_upgrade(&upgrade, ResponseStatus::Ok, "was already stopped"));
        let runs = "the old worker still runs";
        let farewell = || Some("a farewell".to_owned());

        assert_eq!(refusal(), runs, "nobody told it to leave");
        change(&|worker| {
            worker.farewell = farewell();
            worker.drain(Draining {
                order: "a farewell".to_owned(),
                says_so: true,
                is_endless: false,
                has_visitors: false,
            });
        });
        assert_eq!(refusal(), runs, "it drains");
        change(&|worker| {
            worker.draining = None;
            worker.finished = Some("another order".to_owned());
        });
        assert_eq!(refusal(), runs, "it answered another order");
        change(&|worker| {
            worker.finished = farewell();
            let socket = UdpSocket::bind("127.0.0.1:0").expect("a free port");
            let address = socket.local_addr().expect("its address");
            let listener = (ListenerType::Udp.into(), address.into());
            worker.sockets.insert(listener, identity(&socket.into()));
        });
        assert_eq!(refusal(), runs, "it still listens");
        change(&|worker| worker.sockets.clear());
        assert_ne!(refusal(), runs, "it only has to leave");
    }

    #[test]
    fn an_upgrade_may_fail_once_the_activation_of_a_listener_is_undone() {
        let mut world = World::new(&mut Rng::new(0));
        let old = world.kept().next().expect("a worker");
        let upgrade = Upgrade {
            may_fail: false,
            ..world.upgrade_of(old, Duration::ZERO)
        };
        let is_explained = |world: &World, reason| {
            let verdict = catch_unwind(AssertUnwindSafe(|| {
                world.check_upgrade(&upgrade, ResponseStatus::Failure, reason);
            }));
            verdict.is_ok()
        };
        let is_undone = |world: &mut World, request: Request, is_sent: bool| {
            let (order, entry) = accept(world, request);
            let task = world.next_task;
            world.next_task += 1;
            world.history.orders[order].task = Some(task);
            world.tasks.insert(task, Task::Order(order));
            if is_sent {
                world.ask_workers(order, &BTreeSet::new());
            }
            world.conclude(2 * world.timeout, false);
            world.history.entries[entry].is_undone
        };
        let other_listeners = "listener manifest changed or did not match the worker snapshot";

        let listener = HttpListenerConfig {
            address: address(),
            ..Default::default()
        };
        let add = Request::from(RequestType::AddHttpListener(listener));
        assert!(
            is_undone(&mut world, add.to_owned(), true),
            "nobody answers"
        );
        assert!(
            !is_explained(&world, other_listeners),
            "the listener that is gone never had a socket"
        );

        assert!(!is_undone(&mut world, add, false), "nobody is asked");
        assert!(is_undone(&mut world, activate(), true), "nobody answers");
        assert!(is_explained(&world, other_listeners));
        assert!(
            !is_explained(&world, "the worker gave up"),
            "it is told once it is done"
        );
    }

    #[test]
    fn the_service_does_not_stop_while_a_worker_runs() {
        let mut world = World::new(&mut Rng::new(0));
        let order = world.push(Kind::Stop { is_hard: false }, vec![], Duration::ZERO);
        world.history.orders[order].tally = Some(Tally {
            is_complete: true,
            ..Tally::default()
        });
        world.stop = Some(Stop {
            is_hard: false,
            orders: vec![order],
            lost: BTreeSet::new(),
            is_given_up: false,
            is_over: false,
        });
        for worker in world.machine.workers.borrow_mut().values_mut() {
            worker.sockets.clear();
            worker.farewell = Some("a farewell".to_owned());
            worker.finished = worker.farewell.to_owned();
        }
        let refusal = refusal(|| {
            world.end_of_stop("");
        });
        assert_eq!(refusal, "a worker runs");
        for worker in world.machine.workers.borrow_mut().values_mut() {
            worker.leave(Duration::ZERO);
        }
        assert_eq!(world.end_of_stop(""), ResponseStatus::Ok);
    }
}
