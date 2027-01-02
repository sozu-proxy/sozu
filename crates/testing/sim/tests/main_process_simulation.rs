//! A random walk ([`moonpool_walk`]) over the main process of Sōzu, whole
//! ([`CommandHub`](sozu::command::server::CommandHub)), between its workers, its
//! clients and the system that runs it, while visitors come to the workers.
//!
//! # What must hold
//!
//! 1. Once nothing moves any more, every worker has the configuration of the main
//!    process, which is made of all the changes that nobody undid. A worker only
//!    differs on what it was asked to change and did not, although another one did.
//! 2. An order gets one last answer, and a true one: it is a success when every
//!    worker did it, and said so before the main process gave up, and only then. The
//!    counts and the contents that come with it are those of the workers.
//! 3. A change that no worker accepted is undone, the newest one of an object first,
//!    and also on the workers that started with it, or that had not answered when its
//!    time was over. One that a worker accepted stays. A frontend that comes back takes
//!    its place among the rules again.
//! 4. A worker gets the orders in the order in which they were accepted. The main
//!    process waits for the answers that are due, and for no other one.
//! 5. It sleeps when it has nothing left to do, and wakes up for its next deadline at
//!    the latest.
//! 6. A worker that dies is replaced at once. After a launch that failed, or a worker
//!    that ended before it was ready, the next launch waits, twice as long each time
//!    that no worker could start, until one is ready. There are never more workers than
//!    the configuration says, but for the replacements under way. A new worker gets the
//!    listening sockets of the one that it replaces, and no other descriptor.
//! 7. A worker is replaced on order: the new one listens, then the old one leaves. This
//!    fails for a reason only. The old one then listens again before a client is told so.
//!    One that says nothing does as soon as it answers. The main process keeps none of
//!    the listening sockets for itself, and leaves none unread. When they take several
//!    messages, one worker at a time accepts connections on them, and no order changes a
//!    listener before the new one does.
//! 8. A new main process knows all that the old one had to see through. If it does
//!    not take over, the old one goes on.
//! 9. The main process stops once its workers have ended, and stays, and says so, when
//!    it cannot tell that they have. No client is left without an answer: the orders
//!    under way end as if their time were over.
//! 10. A saved state holds the whole configuration. With `automatic_state_save`, so does
//!     the file of `saved_state` once a client changed something and nothing moves any
//!     more, and when the main process stops. If the main process could not read that
//!     file to its end when it started, a copy of it stays beside. There is no more than
//!     one copy each time that a record was not read, was refused or was undone.
//! 11. The audit trail says what each client asked for, then how it ended, once and in
//!     the name of this client, even if it has left.
//! 12. A client that listens to the events is told once, and in order, of each line of
//!     the trail that has one, of each worker that dies or starts without an order, and
//!     of what each worker says of its backends. A new main process goes on. Who reads the
//!     socket of the events (`events_socket`) is told of the backends only, and each time
//!     with the next number, which counts also what nobody read. It has to come again when
//!     the main process is replaced, and the new one goes on with the numbers. One reader too
//!     many is turned away.
//! 13. A visitor who comes while a worker is replaced finds a door: a listening socket is
//!     always open, and a worker accepts on it. Whoever has a session gets an answer to what
//!     it asked, also when the worker is told to leave meanwhile: the page of a server that
//!     the configuration of this worker gives, or the page of Sōzu that says why there is
//!     none. A worker that is told to leave still gives a session to who it has just
//!     accepted, but for a TCP one. One that is told to remove a listener gives none to who
//!     has just come there.
//! 14. A worker that is told to leave does so once its visitors are served, and no later, and
//!     tells each of them that it is the last answer, unless the server had sent this one
//!     already. Who had an answer over HTTP/1.1, and asks for nothing, may stay for as long as
//!     the listener says, five seconds if it says nothing, and what it asks by then has its
//!     answer. If it says zero, the connection ends right behind the last answer, even if this
//!     one does not say so. The worker keeps nothing for a visitor who left without waiting. It
//!     tells that a server is out of use once nobody uses it, and not before.
//! 15. A worker counts what its visitors went through since it started: who came and who is
//!     there, what it was asked, what it has yet to answer, what it answered for each
//!     cluster since this one was last removed, and its connections to the servers. It goes on
//!     as long as it has visitors, also when it was told to leave. A client that asks for the
//!     metrics gets the sum of what the workers say, or what each of them says, and is told
//!     how many of them said nothing.
//! 16. A visitor of a TCP listener speaks to one server from the beginning to the end: one of
//!     the cluster that the listener was for when the session began. This one ends when the
//!     visitor leaves, or keeps quiet for too long. When the worker is told to leave, it goes
//!     on for as long as the listener says, and for no time at all if it says nothing. Whoever
//!     comes in the meantime is served by another worker.
//! 17. A visitor of the HTTPS listener names a server, and is shown the certificate that the
//!     worker has for it then, or the default one. From the end of the handshake on, the worker
//!     answers for the names of the certificate that it has for it at that moment, and refuses
//!     the others. It says when nothing comes any more, so that nobody takes a page that was
//!     cut for a whole one. One that is told to leave waits for the handshakes that are not
//!     over: for two seconds, and no longer than that for a word of the visitor.
//! 18. A visitor over HTTP/2 asks for several pages at once, and has each of them, but for one
//!     that it said it does not want any more. A worker that is told to leave says so at once,
//!     then answers all that it was asked, and last says what the last question was that it
//!     looked at. It leaves once the visitor has ended its side as well.
//! 19. A datagram that waits at a listening socket of UDP is read once, by one of the workers
//!     that have this socket in the end. None reads it while the socket goes from one to
//!     another. The worker brings it to a server of the cluster that the listener is for then,
//!     and the next ones of the same client to the same server, as long as this flow lasts.
//!     The answers go back to this client. A flow ends once nobody has said anything for as
//!     long as the listener said when it began. It also ends with the listener, and at once
//!     when the worker is told to leave: an answer may be lost then, and another worker hears
//!     the client who writes again. A flow never goes to another worker, and keeps none from
//!     leaving. Once nobody writes any more, they all end, and no worker counts any.
//!
//! # How it is driven
//!
//! `CommandHub::turn` runs as it does in production, over the real sockets of a
//! simulated machine (`machine.rs`). There is no other process and no thread: a worker
//! and a new main process are objects, and the clock only moves when the walk says so, or
//! when the main process waits. The kernel says which sockets are ready, and the seed
//! draws in which order.
//!
//! A worker is the one of production (`real.rs`), behind what may go wrong between the main
//! process and it (`worker.rs`). There is also the rule of what a worker makes of an order,
//! and the one of production is held to it: what it answers, the configuration that it has
//! then, the sockets that it listens on, the events that it tells of and the metrics that it
//! collects.
//!
//! The workers of the machine share a network held in memory (`network.rs`), with an epoll
//! for each. A listening socket goes from one worker to the next as its descriptor does, with
//! the visitors that wait on it. A visitor (`visitor.rs`) comes to a listener that a client
//! was told of, asks for a page, waits for it or not, and asks again on the same connection or
//! leaves. A server (`traffic.rs`) answers at once, or late. One listener is of TCP: what a
//! visitor says there goes to a server as it is. Another one is of HTTPS (`secured.rs`), with
//! certificates that the clients add, replace and remove. A visitor speaks HTTP/1.1 there, or
//! HTTP/2. The last one is of UDP (`letters.rs`): a few clients write there, and a server
//! answers each datagram once, at once or late, or has nothing to say. This network loses none.
//!
//! The walk decides what the clients ask, when a worker works, and what goes wrong
//! (`actors.rs`): a worker refuses an order, does it and does not say so, answers
//! twice or for another worker, or dies in the middle; a launch fails; the main process
//! gets no processor time for a while; a new one dies, hangs or is late; a file is cut
//! (`files.rs`). The model (`world.rs`) is a list of orders (`history.rs`) with what the
//! workers made of them. The changes that stand give the configuration (`objects.rs`),
//! and the orders give the lines of the audit trail (`trail.rs`).
//!
//! A message arrives whole or not at all: `command_channel_walk.rs` cuts them. What only
//! the kernel can say (`fork`, `exec`, the signals) is up to `crates/bin/tests/`. Left
//! out: the health checks with protected values.

use std::{
    convert::Infallible,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
};

use moonpool_walk::{Cx, Model, Phase, Walk};
use sozu_command_lib::logging::setup_default_logging;
use sozu_sim::Campaign;

#[path = "main_process_simulation/actors.rs"]
mod actors;
#[path = "main_process_simulation/events.rs"]
mod events;
#[path = "main_process_simulation/files.rs"]
mod files;
#[path = "main_process_simulation/history.rs"]
mod history;
#[path = "main_process_simulation/letters.rs"]
mod letters;
#[path = "main_process_simulation/machine.rs"]
mod machine;
#[path = "main_process_simulation/metrics.rs"]
mod metrics;
#[path = "main_process_simulation/network.rs"]
mod network;
#[path = "main_process_simulation/objects.rs"]
mod objects;
#[path = "main_process_simulation/real.rs"]
mod real;
#[path = "main_process_simulation/secured.rs"]
mod secured;
#[path = "main_process_simulation/traffic.rs"]
mod traffic;
#[path = "main_process_simulation/trail.rs"]
mod trail;
#[path = "main_process_simulation/visitor.rs"]
mod visitor;
#[path = "main_process_simulation/worker.rs"]
mod worker;
#[path = "main_process_simulation/world.rs"]
mod world;

use machine::Event;
use world::World;

/// `SOZU_MAIN_PROCESS_SIM_SEED`, `SOZU_MAIN_PROCESS_SIM_SEEDS` and
/// `SOZU_MAIN_PROCESS_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "MAIN_PROCESS",
    seeds: 256,
    steps: 400,
};

const REFUSED_BY_ALL: &str = "a change that no worker accepts is undone";
const MIXED: &str = "one worker accepts a change that another refuses";
const EXPIRED: &str = "an order ends at its deadline";
const HELD_BACK: &str = "a change is undone only after a newer one on the same object";
const SUPERSEDED: &str = "a change stays because a newer one on the same object was accepted";
const BACK_IN_PLACE: &str = "a frontend comes back ahead of another one";
const UNDONE_LATE: &str = "a worker got from the main process a change that nobody accepts";
const UNDONE_BEHIND: &str = "a late worker is told to undo what it has yet to do";
const NEVER_ANSWERED: &str = "the main process waits for a worker until this one leaves";
const UPGRADED: &str = "a worker is replaced on order";
const LISTENS_AGAIN: &str = "a worker is asked to listen again after its upgrade was given up";
const MAIN_UPGRADED: &str = "the main process is replaced while it waits for answers";
const MAIN_KEPT: &str = "the new main process is ready, and the old one stays";
const MAIN_STOPPED: &str = "the main process stops after its workers";
const STOP_GIVEN_UP: &str = "the main process stays because a worker does not end";
const LOADED: &str = "a saved state is loaded";
const RELOADED: &str = "a reload replaces a frontend that changed in its file";
const HELD_FOR_A_SKIP: &str = "a reload that skips a frontend holds a risky replacement back";
const FOLLOWED: &str = "the file of the saved state follows the changes of the clients";
const KEPT: &str = "a state file that was not all loaded is kept beside the new one";
const KEPT_AT_START: &str = "a change of a file that no worker acknowledges stays at the start";
const SAVED_LAST: &str = "the main process stops with a change that it has yet to save";
const LEFT_UNANSWERED: &str = "the main process stops before the order of a client is over";
const LEASED_BY_SOME: &str = "some workers take a lease that another one refuses";
const NONE_STARTS: &str = "the main process waits longest before it launches a worker again";
const TWO_AT_ONCE: &str = "the main process reads the orders of two clients in one turn";
const LEFT_UNREAD: &str = "a client leaves before the main process reads its order";
const GIVEN_IN_PARTS: &str = "a worker with too many sockets for one message is replaced";
const TAKEN_BACK: &str = "a worker takes back sockets that it gave in several messages";
const LISTENERS_HELD: &str = "no listener changes while a worker gives its sockets";
const HEARD_OF_WORKER: &str = "a client is told of a worker that dies or starts";
const SPARED: &str = "a worker that finished its stop is asked nothing more";
const LEFT_OUT: &str = "a worker that drains is not asked to open or to close a socket";
const STOPPED_ALREADY: &str = "a worker leaves without an answer to a second order to stop";
const HEARD_FROM_BOTH: &str = "a client listens to a main process, then to the next one";
const NUMBERS_GO_ON: &str = "the next main process goes on with the numbers of the events";
const ONE_TOO_MANY: &str = "somebody who comes for the events is turned away, one too many";
const SERVED_BY_HEIR: &str = "a visitor waits for the worker that replaces the one it came to";
const FINISHED: &str = "a worker serves its visitors before it leaves";
const AT_REST: &str = "a worker keeps a connection to a server when nobody is there";
const PASSED_ON: &str = "a visitor gets the connection that another one gave back";
const OUTLIVES: &str = "a TCP session goes on while its worker leaves";
const CUT_OFF: &str = "a TCP session is cut once the time of its listener is over";
const SERVED_LAST: &str = "a visitor asks a worker that leaves for something, and has it";
const LET_GO: &str = "a visitor who asks for nothing goes once the time of its listener is over";
const COUNTED: &str = "a worker that leaves says what it counted";
const MISDIRECTED: &str = "a visitor asks for a server that its certificate does not name";
const CUT_IN_HANDSHAKE: &str = "a worker leaves in the middle of the handshake of a visitor";
const AWAITED: &str = "a worker that leaves waits for the first question of a visitor";
const ANSWERS_ALL: &str = "a visitor waits for several pages when its worker leaves";
const READ_BY_HEIR: &str = "a datagram waits for a worker that is yet to start";
const READ_AT_LAST: &str = "a datagram waits while no worker accepts anything";
const IN_TWO_WORKERS: &str = "a client of UDP has a flow in two workers";
const ANSWERED_BY_ANOTHER: &str = "a worker answers over UDP in place of one that is gone";
const NOBODY_SPEAKS: &str = "a flow of UDP ends because nobody says anything";

/// More turns than the main process ever needs before it sleeps.
const PATIENCE: usize = 200;
/// The clients that ask, and those that listen.
const CLIENTS: usize = 4;
const LISTENERS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// A client sends an order that changes the configuration.
    ClientChanges,
    /// A client asks something of every worker.
    ClientAsks,
    /// A client has the main process save its configuration, or change it as a file says.
    ClientUsesFile,
    /// A client has a worker replaced.
    ClientUpgradesWorker,
    /// A client asks again for the upgrade that failed, where the answer tells it to.
    ClientRetriesUpgrade,
    /// A client has the main process replaced.
    ClientUpgradesMain,
    /// A client listens to the events from now on.
    ClientListens,
    /// Somebody reads the socket of the events from now on, or leaves it.
    ReaderComes,
    /// A client stops the service.
    ClientStops,
    /// A client leaves, without the answer it waits for if there is one.
    ClientLeaves,
    /// The system stops the service.
    SystemStops,
    WorkerDies,
    /// The next workers are not launched, or cannot start.
    LaunchesFail,
    /// Somebody asks for a page.
    VisitorComes,
    /// Somebody writes over UDP.
    SomebodyWrites,
    TimePasses,
}

impl Model for World {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        World::new(cx.rng())
    }

    fn actions() -> &'static [Action] {
        &[
            Action::ClientChanges,
            Action::ClientAsks,
            Action::ClientUsesFile,
            Action::ClientUpgradesWorker,
            Action::ClientRetriesUpgrade,
            Action::ClientUpgradesMain,
            Action::ClientListens,
            Action::ReaderComes,
            Action::ClientStops,
            Action::ClientLeaves,
            Action::SystemStops,
            Action::WorkerDies,
            Action::LaunchesFail,
            Action::VisitorComes,
            Action::SomebodyWrites,
            Action::TimePasses,
        ]
    }

    fn weight(action: Action, phase: Phase) -> u32 {
        match (action, phase) {
            (
                Action::TimePasses
                | Action::ClientRetriesUpgrade
                | Action::ClientStops
                | Action::WorkerDies,
                Phase::Settle,
            ) => 1,
            (_, Phase::Settle | Phase::Quiet) => 0,
            (Action::ClientChanges, _) => 40,
            (Action::VisitorComes, _) => 30,
            (Action::TimePasses, _) => 20,
            (Action::SomebodyWrites, _) => 15,
            (
                Action::ClientAsks
                | Action::ClientUsesFile
                | Action::ClientUpgradesWorker
                | Action::ClientRetriesUpgrade
                | Action::ClientUpgradesMain,
                _,
            ) => 8,
            (Action::ClientListens | Action::ReaderComes, _) => 3,
            (Action::ClientLeaves | Action::WorkerDies | Action::LaunchesFail, _) => 2,
            (Action::ClientStops | Action::SystemStops, _) => 1,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        self.machine.rng.replace(cx.rng().fork());
        let is_settling = cx.phase() == Phase::Settle;
        let played = catch_unwind(AssertUnwindSafe(|| {
            match action {
                Action::ClientChanges => self.client_changes(),
                Action::ClientAsks => self.client_asks(),
                Action::ClientUsesFile => self.client_uses_file(),
                Action::ClientUpgradesWorker => self.client_upgrades_worker(),
                Action::ClientRetriesUpgrade => self.client_retries_upgrade(),
                Action::ClientUpgradesMain => self.client_upgrades_main(),
                Action::ClientListens => self.client_listens(),
                Action::ReaderComes => self.reader_comes(),
                Action::ClientStops => self.client_stops(is_settling),
                Action::ClientLeaves => self.client_leaves(),
                Action::SystemStops => self.system_stops(),
                Action::WorkerDies => self.worker_dies(is_settling),
                Action::LaunchesFail => {
                    let mut rng = self.machine.rng.borrow_mut();
                    let which = if rng.chance(1, 2) {
                        &self.machine.launch_failures
                    } else {
                        &self.machine.false_starts
                    };
                    which.set(1 + rng.below(8) as u32);
                }
                Action::VisitorComes => self.visitor_comes(),
                Action::SomebodyWrites => self.somebody_writes(8),
                Action::TimePasses => self.time_passes(is_settling),
            }
            self.machine.exits_complete(is_settling);
            // Now and then, something else happens before the main process runs again.
            let runs = is_settling || !self.machine.rng.borrow_mut().chance(1, 8);
            if runs {
                self.run_main(is_settling);
            }
            self.workers_work(is_settling);
            if runs {
                self.run_main(is_settling);
            }
            self.check_losses();
            if is_settling {
                self.check_accounts();
            }
        }));
        for event in self.machine.log.take() {
            cx.record(event);
        }
        if let Err(panic) = played {
            resume_unwind(panic);
        }
    }

    fn calm(&mut self, _cx: &mut Cx<'_, Self>) {
        self.machine.launch_failures.set(0);
        self.machine.false_starts.set(0);
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    fn converged(&self) -> Result<(), String> {
        World::converged(self)
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            REFUSED_BY_ALL,
            MIXED,
            EXPIRED,
            HELD_BACK,
            SUPERSEDED,
            BACK_IN_PLACE,
            UNDONE_LATE,
            UNDONE_BEHIND,
            KEPT_AT_START,
            NEVER_ANSWERED,
            UPGRADED,
            LISTENS_AGAIN,
            MAIN_UPGRADED,
            MAIN_KEPT,
            MAIN_STOPPED,
            STOP_GIVEN_UP,
            LOADED,
            RELOADED,
            HELD_FOR_A_SKIP,
            FOLLOWED,
            KEPT,
            SAVED_LAST,
            LEFT_UNANSWERED,
            LEASED_BY_SOME,
            NONE_STARTS,
            GIVEN_IN_PARTS,
            TAKEN_BACK,
            LISTENERS_HELD,
            HEARD_OF_WORKER,
            HEARD_FROM_BOTH,
            NUMBERS_GO_ON,
            ONE_TOO_MANY,
            SPARED,
            LEFT_OUT,
            STOPPED_ALREADY,
            SERVED_BY_HEIR,
            FINISHED,
            AT_REST,
            PASSED_ON,
            OUTLIVES,
            CUT_OFF,
            SERVED_LAST,
            LET_GO,
            COUNTED,
            MISDIRECTED,
            CUT_IN_HANDSHAKE,
            AWAITED,
            ANSWERS_ALL,
            READ_BY_HEIR,
            READ_AT_LAST,
            IN_TWO_WORKERS,
            ANSWERED_BY_ANOTHER,
            NOBODY_SPEAKS,
        ]
    }
}

fn walk() -> Walk<World> {
    setup_default_logging(false, "off", "SIM").expect("could not silence the logger");
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        .settle_rounds(500)
}

#[test]
fn main_process_simulation_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn main_process_simulation_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}

/// A client over HTTP/2 gives up on a page, then asks for nothing more. The worker says goodbye
/// `front_timeout` after the last question or answer: the reset gives the client no more time.
///
/// The seed comes to it when every action is there, and the known seeds
/// (`seeds/known-failing.toml`) run with some of them left out.
#[test]
fn a_client_that_gives_up_on_a_page_has_no_more_time_to_ask() {
    let walk = walk().env_prefix(None).chaos_steps(400).swarm(false);
    if let Err(failure) = walk.replay(4_006_055) {
        panic!("{failure}");
    }
}
