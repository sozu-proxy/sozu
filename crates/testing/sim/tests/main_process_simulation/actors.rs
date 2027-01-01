//! What the workers, the clients, the system and the time do to the main process.

use std::{net::SocketAddr, rc::Rc, time::Duration};

use moonpool_walk::{Rng, sometimes};
use sozu::command::server::WorkerId;
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        HardStop, MetricDetail, QueryClustersHashes, QueryMetricsOptions, Request, RunState,
        SetMetricDetail, SoftStop, Status, SubscribeEvents, UpgradeMain, WorkerRequest,
        request::RequestType,
    },
};

use crate::{
    CLIENTS, LEFT_UNREAD, LISTENERS, PATIENCE,
    events::{Reader, Unseen, backend_down},
    files::{self, CONFIGURATION, OTHER_STATE, RELOAD, SAVED_STATE, draw_change, is_about_crowd},
    history::{Answer, Reception},
    machine::{Event, Fault, shuffle},
    metrics,
    objects::{label, listener_of, touched},
    traffic::Street,
    worker::{Draining, Outcome, Worker, write},
    world::{Client, Task, Waiting, World, changes_listeners, parts_of},
};

/// More times than the main process has to wake up while a worker takes long to end.
const WAKE_UPS: usize = 400;
/// How many things a worker does before the main process reads: a socket has room for
/// more answers.
const WORK: usize = 64;

/// Whether the main process reads or writes a file for `request`.
fn is_about_file(request: &RequestType) -> bool {
    matches!(
        request,
        RequestType::SaveState(_) | RequestType::LoadState(_) | RequestType::ReloadConfiguration(_)
    )
}

pub fn is_stop(request: &RequestType) -> bool {
    matches!(request, RequestType::SoftStop(_) | RequestType::HardStop(_))
}

fn is_hard_stop(order: &WorkerRequest) -> bool {
    matches!(order.content.request_type, Some(RequestType::HardStop(_)))
}

impl World {
    /// Let the main process run until it sleeps, or for a few turns only: the others
    /// then act while it is busy.
    pub fn run_main(&mut self, until_asleep: bool) {
        let is_due = self.machine.asleep.get().is_none_or(|sleep| {
            sleep
                .wake
                .is_some_and(|wake| self.machine.clock.get() >= wake)
        });
        if !is_due && !self.is_stirred {
            return;
        }
        self.is_stirred = false;
        let few = {
            let mut rng = self.machine.rng.borrow_mut();
            let few = 1 + rng.index(4).expect("not empty");
            (!until_asleep && rng.chance(1, 2)).then_some(few)
        };
        for _ in 0..few.unwrap_or(PATIENCE) {
            self.turn();
            if let Some(sleep) = self.machine.asleep.get() {
                self.check_asleep(sleep);
                return;
            }
        }
        assert!(few.is_some(), "the main process does not sleep");
    }

    /// Whether nothing is on its way to the main process. A worker leaves only then:
    /// which of the two the main process sees first decides who gets its orders.
    fn has_read_requests(&self) -> bool {
        self.machine.signals.get() == 0 && self.unread_requests() == 0
    }

    /// How many requests are on their way to the main process.
    pub fn unread_requests(&self) -> usize {
        let waiting = self.clients.values().map(|client| &client.waiting);
        let unread = waiting.filter(|waiting| matches!(waiting, Some(Waiting::Unread(_))));
        unread.count()
    }

    /// Whether the main process knows of each worker that left, and of each one that has
    /// finished and is about to.
    fn has_seen_departures(&self) -> bool {
        let workers = self.machine.workers.borrow();
        self.hub.workers.values().all(|session| {
            let worker = &workers[&self.machine.number(session.id)];
            session.run_state == RunState::Stopped
                || (worker.is_running()
                    && (worker.finished.is_none() || worker.is_known_to_have_finished))
        })
    }

    /// Every worker does some of its work.
    pub fn workers_work(&mut self, at_once: bool) {
        let mut numbers: Vec<u32> = self.machine.workers.borrow().keys().copied().collect();
        shuffle(&mut numbers, &mut self.machine.rng.borrow_mut());
        for number in numbers {
            let few = *(self.machine.rng.borrow_mut())
                .pick(&[0, 1, 2, 4, 8])
                .expect("not empty");
            self.worker_lives(number, (!at_once).then_some(few));
            for _ in 0..WORK {
                if !self.is_at_work(number, at_once) {
                    break;
                }
                self.worker_works(number, !at_once);
            }
            if !at_once {
                self.worker_tells(number);
            }
        }
    }

    /// Time has passed for the worker `number` too. It serves its visitors, for a `few`
    /// turns or as long as they ask for something. Returns whether it said something.
    fn worker_lives(&mut self, number: u32, few: Option<usize>) -> bool {
        let mut workers = self.machine.workers.borrow_mut();
        let worker = workers.get_mut(&number).expect("a worker");
        let told = worker.events.len();
        worker.live(self.machine.now(), few);
        let has_spoken = worker.events.len() > told;
        self.is_stirred |= has_spoken;
        has_spoken
    }

    /// Every worker serves all its visitors, and the main process does nothing in the
    /// meantime. Returns whether one of them said something.
    pub fn workers_serve(&mut self) -> bool {
        let numbers: Vec<u32> = self.machine.workers.borrow().keys().copied().collect();
        let mut has_spoken = false;
        for number in numbers {
            has_spoken |= self.worker_lives(number, None);
        }
        let now = self.machine.now();
        self.machine.street.borrow_mut().settles(now);
        has_spoken
    }

    /// Somebody comes to the service, or somebody who is there asks for something else.
    pub fn visitor_comes(&mut self) {
        self.comes(Street::arrive);
    }

    /// Somebody writes to the UDP listener: a heap of letters once in so `often`.
    pub fn somebody_writes(&mut self, often: u64) {
        self.comes(|street, rng, last_launch| street.somebody_writes(often, rng, last_launch));
    }

    fn comes(&self, how: impl FnOnce(&mut Street, &mut Rng, u32) -> Option<SocketAddr>) {
        let machine = &self.machine;
        let mut rng = machine.rng.borrow_mut().fork();
        let refused = how(
            &mut machine.street.borrow_mut(),
            &mut rng,
            machine.launches.get(),
        );
        if let Some(address) = refused {
            assert!(
                !machine.sure.borrow().contains(&address),
                "nobody listens at {address} any more"
            );
        }
    }

    /// Now and then, a backend of the worker `number` goes away.
    fn worker_tells(&mut self, number: u32) {
        let mut workers = self.machine.workers.borrow_mut();
        let worker = workers.get_mut(&number).expect("a worker");
        let is_there = worker.is_running() && worker.finished.is_none();
        let is_serving = is_there && worker.is_ready && !worker.is_frozen;
        if is_serving && self.machine.rng.borrow_mut().chance(1, 8) {
            worker.tell(backend_down());
            self.is_stirred = true;
        }
    }

    /// Whether a worker has something to do.
    fn has_work(&self) -> bool {
        let numbers: Vec<u32> = self.machine.workers.borrow().keys().copied().collect();
        let mut numbers = numbers.into_iter();
        numbers.any(|number| self.is_at_work(number, true))
    }

    fn is_at_work(&self, number: u32, at_once: bool) -> bool {
        let may_leave = self.has_read_requests();
        let workers = self.machine.workers.borrow();
        let worker = &workers[&number];
        if worker.finished.is_some() {
            // The main process has read that first, or never will.
            let mut sessions = self.hub.workers.values();
            let is_awaited = worker.has_spoken
                && sessions.any(|session| {
                    session.id == worker.id && session.run_state != RunState::Stopped
                });
            return worker.is_running()
                && may_leave
                && !is_awaited
                && (at_once || self.machine.rng.borrow_mut().chance(1, 4));
        }
        let has_order = worker
            .inbox
            .front()
            .is_some_and(|order| may_leave || !is_hard_stop(order));
        let is_leaving =
            |draining: &Draining| may_leave && !draining.is_endless && worker.visitors() == 0;
        worker.is_running()
            && !worker.is_frozen
            && !worker.awaits_sockets()
            && (has_order
                || worker.unfinished.is_some()
                || worker.draining.as_ref().is_some_and(is_leaving))
            && (at_once || self.machine.rng.borrow_mut().chance(1, worker.pace))
    }

    /// The worker `number` does one thing.
    fn worker_works(&mut self, number: u32, may_fail: bool) {
        self.is_stirred = true;
        let may_leave = self.has_read_requests();
        let machine = Rc::clone(&self.machine);
        let now = machine.now();
        let mut workers = machine.workers.borrow_mut();
        let worker = workers.get_mut(&number).expect("a worker");
        if worker.finished.is_some() {
            worker.leave(machine.clock.get());
            machine.note(Event::Drained(worker.id));
            return;
        }
        let mut sessions = self.hub.workers.values();
        let other = sessions.find(|session| session.id != worker.id);
        let other = other.map(|session| session.id);
        if let Some((order, outcome)) = worker.unfinished.take() {
            self.worker_answers(number, worker, &order, &outcome);
            return;
        }
        let is_over = worker.inbox.is_empty() || machine.rng.borrow_mut().chance(1, 3);
        if may_leave
            && is_over
            && worker.visitors() == 0
            && let Some(draining) = worker.draining.take_if(|draining| !draining.is_endless)
        {
            // Its last session is over. It does not read the orders that follow.
            worker.lose_client(&draining, now);
            if draining.says_so {
                self.worker_answers(number, worker, &draining.order, &Ok(None));
                worker.finished = Some(draining.order);
                if worker.lingers() && number.is_multiple_of(4) {
                    return;
                }
            }
            worker.leave(machine.clock.get());
            machine.note(Event::Drained(worker.id));
            return;
        }
        let order = worker.inbox.pop_front().expect("an order");
        let request = order.content.request_type.as_ref().expect("an order");
        let (_, task_id, _) = parts_of(&order.id);
        let task = self.tasks[&task_id];
        let fault = self.draw_fault(worker, task, request, may_fail);
        if !matches!(fault, None | Some(Fault::Repeats | Fault::Dawdles)) {
            worker.is_sound = false;
            machine.go_wrong();
        }
        if is_stop(request) {
            self.worker_stops(number, worker, order, fault);
            return;
        }
        let touched = touched(&worker.state, request);
        // It says that it has removed a cluster that it does not have, and keeps the
        // frontends that name it. Or it shows a certificate that its configuration leaves out:
        // that one replaces nothing.
        let is_in_vain = match request {
            RequestType::RemoveCluster(id) => !worker.state.clusters.contains_key(id.as_str()),
            RequestType::ReplaceCertificate(replace) => {
                let address = SocketAddr::from(replace.address);
                !worker.state.certificates.contains_key(&address)
            }
            _ => false,
        };
        let is_repeated = fault == Some(Fault::Repeats);
        let goes_wrong = match request {
            RequestType::ReturnListenSockets(_) => is_repeated || worker.is_in_crowd(),
            RequestType::ListenerHandoff(_) => is_repeated,
            _ => false,
        };
        if goes_wrong {
            machine.go_wrong();
        }
        let gives_up_its_place = match request {
            RequestType::ReturnListenSockets(_) => true,
            RequestType::ListenerHandoff(step) => {
                (step.prepare, step.batch, step.resume()) == (None, None, false)
            }
            _ => false,
        };
        if gives_up_its_place {
            // Somebody may write so much just before that it only reads a part of it.
            worker.live(now, Some(0));
            self.somebody_writes(2);
            worker.live(now, Some(1));
        }
        let done = match fault {
            // It still starts, and only then says so.
            Some(Fault::Refuses | Fault::Forgets) if worker.has_started => None,
            _ => Some(worker.obey(&order, is_repeated, now)),
        };
        let outcome = match (fault, done) {
            (Some(Fault::Refuses), _) => Err("it does not want to".to_owned()),
            (_, Some(outcome)) if fault != Some(Fault::Forgets) => outcome,
            _ => Err("it forgot".to_owned()),
        };
        match request {
            RequestType::Status(_) => worker.is_ready |= outcome.is_ok(),
            RequestType::ActivateListener(activate) => {
                let listener = (activate.proxy, activate.listener_key());
                if outcome.is_ok() {
                    worker.closed.remove(&listener);
                } else if !worker.sockets.contains_key(&listener) {
                    worker.closed.insert(listener);
                }
            }
            _ => {}
        }
        machine.note(Event::Did {
            worker: worker.id,
            order: label(request),
            refusal: outcome.as_ref().err().cloned(),
            fault,
        });
        let has_given_up_its_place = match request {
            RequestType::ReturnListenSockets(_) => worker.returned.is_some(),
            RequestType::ListenerHandoff(_) => worker.paused.is_some(),
            _ => false,
        };
        if has_given_up_its_place {
            // The next worker is not there yet. Whoever comes now waits for it.
            self.visitor_comes();
            self.somebody_writes(8);
        }
        if let Some(reception) = self.reception(number, &order.id) {
            reception.is_applied = Some(outcome.is_ok() && !is_in_vain);
            reception.touched = touched;
        } else if task == Task::Undo && outcome.is_err() {
            // It keeps what the main process undoes.
            self.excused.entry(number).or_default().extend(touched);
        }
        if task == Task::Upkeep {
            let is_refused = matches!(request, RequestType::Status(_)) && outcome.is_err();
            worker.is_silent =
                is_refused || matches!(fault, Some(Fault::KeepsQuiet | Fault::Forgets));
        }
        match fault {
            Some(Fault::KeepsQuiet | Fault::Forgets) => {
                worker.swallowed.insert(order.id);
            }
            Some(Fault::Dies) => {
                drop(workers);
                machine.end(number);
            }
            Some(Fault::Dawdles) => {
                worker.stall(&order.id);
                worker.unfinished = Some((order.id, outcome));
            }
            Some(Fault::Repeats) => {
                self.worker_answers(number, worker, &order.id, &outcome);
                worker.answer(&order.id, &outcome);
                if let Some(other) = other {
                    let (_, task, index) = parts_of(&order.id);
                    worker.answer(&format!("{other}-{task}-{index}"), &outcome);
                }
            }
            Some(Fault::Refuses) | None => {
                self.worker_answers(number, worker, &order.id, &outcome);
            }
        }
    }

    /// What goes wrong with an order, if anything does.
    fn draw_fault(
        &self,
        worker: &Worker,
        task: Task,
        request: &RequestType,
        may_fail: bool,
    ) -> Option<Fault> {
        let may_leave = self.has_read_requests();
        let false_starts = self.machine.false_starts.get();
        if may_fail && !worker.is_ready && false_starts > 0 {
            self.machine.false_starts.set(false_starts - 1);
            return Some(if may_leave {
                Fault::Dies
            } else {
                Fault::Refuses
            });
        }
        let mut rng = self.machine.rng.borrow_mut();
        // A real worker loses the answers that it did not send before it reads that
        // it must stop at once (`Worker::read_channel_messages_and_notify`,
        // `crates/proto/src/server.rs`).
        if worker.inbox.iter().any(is_hard_stop) && rng.chance(1, 2) {
            return Some(Fault::KeepsQuiet);
        }
        // The main process waits for these ones without a deadline.
        let is_awaited = matches!(request, RequestType::SoftStop(_))
            || (task == Task::Upkeep && matches!(request, RequestType::ActivateListener(_)));
        let odds = match request {
            // No worker would have a whole crowd if each of its listeners had the odds of
            // the others.
            _ if is_about_crowd(request) => 4 * self.machine.crowd,
            _ if is_awaited => 2,
            // A worker that gives a crowd of sockets gets many of these.
            RequestType::ListenerHandoff(_) => 12,
            _ => 4,
        };
        let is_struck = may_fail && rng.chance(1, odds);
        let faults = self.machine.faults.borrow();
        let fault = is_struck.then(|| rng.pick(&faults).copied()).flatten();
        fault.filter(|fault| *fault != Fault::Dies || may_leave)
    }

    /// The worker `number` is told to stop, which nothing keeps it from.
    fn worker_stops(
        &mut self,
        number: u32,
        worker: &mut Worker,
        order: WorkerRequest,
        fault: Option<Fault>,
    ) {
        let machine = Rc::clone(&self.machine);
        machine.note(Event::Did {
            worker: worker.id,
            order: label(order.content.request_type.as_ref().expect("an order")),
            refusal: None,
            fault,
        });
        let says_so = !matches!(fault, Some(Fault::KeepsQuiet | Fault::Dies));
        let is_stuck = fault == Some(Fault::Forgets);
        if is_stuck && is_hard_stop(&order) {
            worker.is_frozen = true;
            return;
        }
        if fault != Some(Fault::Dies) {
            worker.stop(&order, machine.now());
        }
        if !is_hard_stop(&order) && fault != Some(Fault::Dies) {
            // It answers the last of these orders only.
            let is_endless = is_stuck || worker.draining.as_ref().is_some_and(|d| d.is_endless);
            let is_first = worker.draining.is_none();
            let had_visitors = worker.draining.as_ref().is_some_and(|d| d.has_visitors);
            worker.drain(Draining {
                order: order.id,
                says_so,
                is_endless,
                has_visitors: had_visitors || (is_first && worker.visitors() > 0),
            });
            return;
        }
        if says_so {
            self.worker_answers(number, worker, &order.id, &Ok(None));
            worker.finished = Some(order.id);
        }
        worker.leave(machine.clock.get());
        machine.note(Event::Drained(worker.id));
    }

    /// The worker `number` answers an order.
    fn worker_answers(&mut self, number: u32, worker: &mut Worker, order: &str, outcome: &Outcome) {
        worker.answer(order, outcome);
        if let Some(reception) = self.reception(number, order) {
            reception.answer = Some(Answer {
                is_read: false,
                is_ok: outcome.is_ok(),
                is_of_dead: false,
                content: outcome.to_owned().ok().flatten(),
            });
        }
    }

    pub fn client_changes(&mut self) {
        let mut rng = self.machine.rng.borrow_mut().fork();
        // Few machines have so many listeners that a worker gives them in several messages.
        if self.machine.crowd > 0 && rng.chance(1, 8) {
            return self.client_upgrades_worker();
        }
        let change = draw_change(&self.machine, &mut rng);
        self.client_sends(change, &mut rng);
    }

    pub fn client_asks(&mut self) {
        let mut rng = self.machine.rng.borrow_mut().fork();
        let question = match rng.below(4) {
            0 => RequestType::QueryClustersHashes(QueryClustersHashes {}),
            1 => RequestType::Status(Status {}),
            2 => RequestType::QueryMetrics(QueryMetricsOptions {
                metric_names: metrics::names(),
                no_clusters: rng.chance(1, 4),
                workers: rng.chance(1, 4),
                ..QueryMetricsOptions::default()
            }),
            _ => RequestType::SetMetricDetail(SetMetricDetail {
                client_id: "top".to_owned(),
                detail: Some(MetricDetail::DetailBackend.into()),
                ..SetMetricDetail::default()
            }),
        };
        self.client_sends(question, &mut rng);
    }

    /// A client has the main process save its configuration, or change it as a file
    /// says.
    pub fn client_uses_file(&mut self) {
        if self.has_unread(is_about_file) {
            // It must find the file as it was when it was asked.
            return;
        }
        let machine = Rc::clone(&self.machine);
        let mut rng = machine.rng.borrow_mut().fork();
        let request = match rng.weighted(&[2, 1, 3, 1, 3]) {
            Some(0) => RequestType::SaveState(machine.path(SAVED_STATE)),
            Some(1) => RequestType::LoadState(machine.path(SAVED_STATE)),
            Some(2) => {
                files::write_state(&machine, OTHER_STATE, &mut rng);
                RequestType::LoadState(machine.path(OTHER_STATE))
            }
            Some(3) => {
                if rng.chance(1, 2) {
                    files::write_configuration(&machine, CONFIGURATION, &mut rng, false);
                }
                RequestType::ReloadConfiguration(String::new())
            }
            _ => {
                files::write_configuration(&machine, RELOAD, &mut rng, true);
                RequestType::ReloadConfiguration(machine.path(RELOAD))
            }
        };
        self.client_sends(request, &mut rng);
    }

    pub fn client_upgrades_worker(&mut self) {
        let mut rng = self.machine.rng.borrow_mut().fork();
        let sessions = self.hub.workers.values();
        let workers: Vec<WorkerId> = sessions.map(|session| session.id).collect();
        // Now and then, one that is gone, or that never was.
        let worker = if rng.chance(1, 8) {
            Some(rng.below(8) as WorkerId)
        } else {
            rng.pick(&workers).copied()
        };
        if let Some(worker) = worker {
            self.client_sends(RequestType::UpgradeWorker(worker), &mut rng);
        }
    }

    /// The main process gave up on an upgrade before it knew whether the replacement
    /// runs, or where the listening sockets of a worker that says nothing are. Another
    /// upgrade of the same worker finds out, or a stop.
    pub fn client_retries_upgrade(&mut self) {
        if self.stop.is_some() {
            return;
        }
        let mut rng = self.machine.rng.borrow_mut().fork();
        let workers = &self.unsettled.upgrades_to_retry;
        let workers: Vec<WorkerId> = workers.iter().copied().collect();
        if let Some(worker) = rng.pick(&workers) {
            self.client_sends(RequestType::UpgradeWorker(*worker), &mut rng);
        }
    }

    pub fn client_upgrades_main(&mut self) {
        if !self.has_unread(|request| matches!(request, RequestType::UpgradeMain(_))) {
            let mut rng = self.machine.rng.borrow_mut().fork();
            self.client_sends(RequestType::UpgradeMain(UpgradeMain {}), &mut rng);
        }
    }

    pub fn client_listens(&mut self) {
        let clients = self.clients.values();
        if clients.filter(|client| client.listens()).count() < LISTENERS {
            let mut rng = self.machine.rng.borrow_mut().fork();
            self.client_sends(RequestType::SubscribeEvents(SubscribeEvents {}), &mut rng);
        }
    }

    /// Somebody reads the socket of the events from now on, or somebody who did leaves.
    pub fn reader_comes(&mut self) {
        let Some(path) = self.events_socket() else {
            return;
        };
        if self.has_newcomer() {
            return;
        }
        let number = self.machine.rng.borrow_mut().index(LISTENERS);
        if let Some(leaves) = number.filter(|number| *number < self.readers.len()) {
            self.readers.swap_remove(leaves);
            let may_be_known = false;
            self.unseen = Some(Unseen::Leaves { may_be_known });
        } else {
            let workers = self.machine.workers.borrow();
            self.readers.push(Reader::new(&path, workers.iter()));
            self.unseen = Some(Unseen::Comes);
        }
        self.is_stirred = true;
    }

    /// Whether the main process has yet to see somebody come, or a reader leave. They do it
    /// one at a time, so that the model knows who it sees.
    fn has_newcomer(&self) -> bool {
        self.newcomer.is_some() || self.unseen.is_some()
    }

    /// The workers that still run although the main process gave up on the stop of the
    /// service, since it cannot tell that they have ended.
    fn workers_in_the_way(&self) -> Vec<u32> {
        if !self.stop.as_ref().is_some_and(|stop| stop.is_given_up) {
            return Vec::new();
        }
        let workers = self.machine.workers.borrow();
        let unproven = &self.unsettled.unproven_exits;
        unproven
            .iter()
            .map(|worker| self.machine.number(*worker))
            .filter(|number| workers[number].is_running())
            .collect()
    }

    /// A client stops the service. Once the walk settles, only one that the main
    /// process gave up on, when no worker is in the way any more.
    pub fn client_stops(&mut self, is_settling: bool) {
        let can_retry = self.stop.as_ref().is_some_and(|stop| stop.is_given_up)
            && self.workers_in_the_way().is_empty();
        if is_settling && !can_retry {
            return;
        }
        let mut rng = self.machine.rng.borrow_mut().fork();
        let request = if rng.chance(1, 2) {
            RequestType::HardStop(HardStop {})
        } else {
            RequestType::SoftStop(SoftStop {})
        };
        self.client_sends(request, &mut rng);
    }

    /// The system stops the service.
    pub fn system_stops(&mut self) {
        if self.has_seen_departures() {
            self.machine.signal();
            self.is_stirred = true;
        }
    }

    /// Whether a request on its way to the main process `is_such`.
    fn has_unread(&self, is_such: impl Fn(&RequestType) -> bool) -> bool {
        self.clients.values().any(|client| {
            let Some(Waiting::Unread(request)) = &client.waiting else {
                return false;
            };
            request.request_type.as_ref().is_some_and(&is_such)
        })
    }

    /// Whether the main process must not read `request` in the same turn as another one: a
    /// worker that gives its sockets in several messages has it turn away what changes a
    /// listener, and the model learns only at the end of a turn that it does.
    fn has_to_wait(&self, request: &RequestType) -> bool {
        let is_upgrade = |request: &RequestType| matches!(request, RequestType::UpgradeWorker(_));
        let is_held =
            |request: &RequestType| listener_of(request).is_some() || is_about_file(request);
        self.machine.crowd > 0
            && ((is_upgrade(request) && self.has_unread(is_held))
                || (is_held(request) && self.has_unread(is_upgrade)))
    }

    /// A client that waits for nothing sends `request`, or a new one does.
    fn client_sends(&mut self, request: RequestType, rng: &mut Rng) {
        if !self.has_seen_departures() || self.has_to_wait(&request) {
            return;
        }
        let clients = self.clients.iter();
        let idle: Vec<usize> = clients
            .filter(|(_, client)| client.waiting.is_none())
            .map(|(id, _)| *id)
            .collect();
        let asking = self.clients.values().filter(|client| !client.listens());
        let is_full = asking.count() == CLIENTS;
        let id = match rng.pick(&idle) {
            Some(id) if is_full || rng.chance(3, 4) => *id,
            _ if self.has_newcomer() || is_full => return,
            _ => {
                let id = self.arrivals;
                self.arrivals += 1;
                self.newcomer = Some(id);
                let path = &self.hub.config.command_socket;
                let channel = Channel::from_path(path, 4_096, 1 << 20).expect("a command socket");
                let client = Client {
                    channel,
                    waiting: None,
                };
                self.clients.insert(id, client);
                id
            }
        };
        self.machine.note(Event::Sent {
            client: id,
            order: label(&request),
        });
        if is_stop(&request) || changes_listeners(&request) {
            self.machine.sure.borrow_mut().clear();
        }
        let request: Request = request.into();
        let client = self.clients.get_mut(&id).expect("a client");
        write(&mut client.channel, &request);
        client.waiting = Some(Waiting::Unread(Box::new(request)));
        self.is_stirred = true;
    }

    /// A client leaves, without the answer it waits for if there is one.
    pub fn client_leaves(&mut self) {
        let clients = self.clients.iter();
        let ids: Vec<usize> = clients
            .filter(|(id, _)| self.newcomer != Some(**id))
            .map(|(id, _)| *id)
            .collect();
        let id = self.machine.rng.borrow_mut().pick(&ids).copied();
        if let Some(id) = id {
            let client = self.clients.remove(&id).expect("a client");
            // The main process does not look at the order of a client that has left.
            sometimes!(
                matches!(client.waiting, Some(Waiting::Unread(_))),
                LEFT_UNREAD
            );
            self.abandoned.extend(client.upgrades());
            self.machine.note(Event::Left { client: id });
            self.is_stirred = true;
        }
    }

    /// A worker dies. Once the walk settles, only one for which the main process
    /// waits in vain: for its answer, without a deadline, or for its end, when it has
    /// told that the service cannot stop before.
    pub fn worker_dies(&mut self, is_settling: bool) {
        if !self.has_read_requests() {
            return;
        }
        let awaited = &self.unsettled.unanswered;
        let sleep = self.machine.asleep.get();
        let sleeps_for_ever = sleep.is_some_and(|sleep| sleep.deadline.is_none());
        let is_awaited = |worker: &Worker| awaited.iter().any(|order| worker.has_swallowed(order));
        let mut workers: Vec<u32> = {
            let workers = self.machine.workers.borrow();
            let running = workers.iter().filter(|(_, worker)| worker.is_running());
            running
                .filter(|(_, worker)| !is_settling || (sleeps_for_ever && is_awaited(worker)))
                .map(|(number, _)| *number)
                .collect()
        };
        if is_settling {
            workers.extend(self.workers_in_the_way());
        }
        let number = self.machine.rng.borrow_mut().pick(&workers).copied();
        if let Some(number) = number {
            self.machine.end(number);
            self.is_stirred = true;
        }
    }

    /// Time passes. The main process wakes up on its way as often as it asked to.
    pub fn time_passes(&mut self, is_settling: bool) {
        self.run_main(true);
        while is_settling && self.has_work() {
            // An upgrade takes many orders, one behind the other.
            self.workers_work(true);
            self.run_main(true);
        }
        let start = self.machine.clock.get();
        let sleep = self.machine.asleep.get().expect("the main process sleeps");
        let target = {
            let mut rng = self.machine.rng.borrow_mut();
            let scale = *rng.pick(&[1, 50, 1_000, 20_000]).expect("not empty");
            let jump = Duration::from_micros(rng.below(scale * 1_000));
            match sleep.wake {
                _ if is_settling => start + self.timeout,
                Some(wake) if rng.chance(1, 4) => wake.max(start),
                _ => start + jump,
            }
        };
        for _ in 0..WAKE_UPS {
            let sleep = self.machine.asleep.get().expect("the main process sleeps");
            let now = self.machine.clock.get();
            let Some(wake) = sleep.wake.filter(|wake| *wake <= target) else {
                self.machine.clock.set(target.max(now));
                return;
            };
            self.machine.clock.set(wake.max(now));
            self.machine.exits_complete(is_settling);
            self.run_main(true);
        }
    }

    /// What the worker `number` made of an order, if the rules follow it.
    fn reception(&mut self, number: u32, order: &str) -> Option<&mut Reception> {
        let (_, task, index) = parts_of(order);
        let Task::Order(order) = self.tasks[&task] else {
            return None;
        };
        let entry = self.history.entry(order, index);
        self.history.entries[entry].asked.get_mut(&number)
    }
}
