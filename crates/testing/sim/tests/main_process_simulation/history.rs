//! What the main process asked of its workers, what became of it, and the
//! configuration that is left.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    time::Duration,
};

use moonpool_walk::sometimes;
use sozu::command::server::WorkerId;
use sozu_command_lib::{
    proto::command::{Request, ResponseContent, RunState, request::RequestType},
    state::ConfigState,
};

use crate::{
    BACK_IN_PLACE, EXPIRED, HELD_BACK, KEPT_AT_START, LEFT_UNANSWERED, MIXED, REFUSED_BY_ALL,
    SUPERSEDED, UNDONE_BEHIND, UNDONE_LATE,
    files::reloaded,
    machine::{Event, Machine},
    objects::{
        Undo, active_listeners, are_alike, label, object, removes_a_frontend_of, rules, subject,
        touched, whole,
    },
};

/// The task that waits for the workers to stop, then for the end of their processes.
pub const STOP_TASK: &str = "sozu::command::requests::StopTask";

/// What a worker answered.
#[derive(Debug)]
pub struct Answer {
    /// The main process has read it.
    pub is_read: bool,
    pub is_ok: bool,
    /// The worker left before it answered, and the main process answers in its place.
    pub is_of_dead: bool,
    pub content: Option<ResponseContent>,
}

/// What a worker made of a request.
#[derive(Debug, Default)]
pub struct Reception {
    pub answer: Option<Answer>,
    /// Whether its state has the change. `None` while the request waits.
    pub is_applied: Option<bool>,
    pub touched: BTreeSet<String>,
}

impl Reception {
    /// The answer, once the main process has read it.
    pub fn heard(&self) -> Option<&Answer> {
        self.answer.as_ref().filter(|answer| answer.is_read)
    }

    /// The worker has left, and nobody will answer. That counts as a refusal, with two
    /// exceptions: an order that it had already carried out (`is_done`), and the start of
    /// the main process (see [`Entry::is_kept_at_start`]).
    pub fn has_left(&mut self, is_done: bool) {
        self.answer = Some(Answer {
            is_read: true,
            is_ok: is_done,
            is_of_dead: true,
            content: None,
        });
    }
}

/// A request that goes to every worker.
pub struct Entry {
    /// Its place in the order: the last part of the id that the workers are given.
    pub index: usize,
    request: Request,
    pub label: String,
    /// See [`subject`].
    subject: Option<(String, Undo)>,
    pub asked: BTreeMap<u32, Reception>,
    /// Whether a worker acknowledged it, once the main process has concluded.
    verdict: Option<bool>,
    pub is_undone: bool,
    /// The workers that had not answered when its time was over. They may do it later, so
    /// they are told to undo it if it is undone.
    silent: BTreeSet<u32>,
    /// The workers that were told to undo it.
    undone_on: BTreeSet<u32>,
}

impl Entry {
    /// What it asks of every worker.
    pub fn request(&self) -> &RequestType {
        self.request.request_type.as_ref().expect("an order")
    }

    /// The object that it is about, if it changes one.
    fn object(&self) -> Option<String> {
        object(self.request())
    }

    /// The worker that made this of it may differ from the main process on what it
    /// touches: it did not do what stands, or it did what was undone, unless it had not
    /// answered in time: it is then told to undo it. It may also have kept a listener. The
    /// main process, which forgot this listener, then has nothing left to undo.
    fn excuses(&self, number: u32, reception: &Reception) -> bool {
        let request = &self.request.request_type;
        let is_to_undo = self.is_undone && self.silent.contains(&number);
        (reception.is_applied == Some(self.is_undone) && !is_to_undo)
            || (self.is_undone && matches!(request, Some(RequestType::RemoveListener(_))))
    }

    /// Whether the worker `number` may hold it although it was not late, and nobody
    /// acknowledged it: it got it from the main process, or was made to listen again.
    fn came_with_the_state(&self, number: u32) -> bool {
        !self.asked.contains_key(&number)
            || matches!(self.request(), RequestType::ActivateListener(_))
    }

    /// Whether the main process, which no client waits for as it starts, keeps this change
    /// of a file although no worker acknowledged it. A worker that died refused nothing.
    /// One that is slow may still apply what the configuration file holds, but the end of
    /// the time undoes what the saved state holds.
    fn is_kept_at_start(&self, kind: &Kind) -> bool {
        let mut alive = (self.asked.values())
            .filter(|reception| !reception.heard().is_some_and(|answer| answer.is_of_dead));
        matches!(self.subject, Some((_, Undo::Full)))
            && match kind {
                Kind::Configuration => alive.all(|reception| reception.heard().is_none()),
                _ => alive.next().is_none(),
            }
    }

    /// Whether it adds a frontend to the listener that `listener` adds.
    fn is_served_by(&self, listener: &Entry) -> bool {
        let added = |entry: &Entry| {
            let is_addition = entry.label.starts_with("Add");
            entry.object().filter(|_| is_addition).unwrap_or_default()
        };
        let (name, listener) = (added(self), added(listener));
        listener.contains(" listener ")
            && name.starts_with(&listener.replacen(" listener ", " frontend ", 1))
    }
}

/// A frontend that no worker acknowledged goes with the listener that was refused.
fn refuse_without_listener(entries: &mut [Entry]) {
    for index in 0..entries.len() {
        let is_acknowledged = |entry: &Entry| {
            let mut answers = entry.asked.values().filter_map(Reception::heard);
            answers.any(|answer| answer.is_ok)
        };
        let entry = &entries[index];
        let is_lost = !entry.asked.is_empty()
            && !is_acknowledged(entry)
            && (entries.iter())
                .any(|listener| listener.verdict == Some(false) && entry.is_served_by(listener));
        if is_lost {
            entries[index].verdict = Some(false);
        }
    }
}

/// What the main process has its workers do.
#[derive(Debug)]
pub enum Kind {
    /// One change of the configuration.
    Change,
    /// Those that a saved state holds.
    SavedState,
    /// Those that a configuration file holds.
    Configuration,
    /// Say what their clusters are. The main process has these ones.
    Hashes(BTreeMap<String, u64>),
    /// Say that they are there. The main process knew this of them.
    Status(BTreeMap<WorkerId, RunState>),
    /// Give more details in their metrics for a while, and say how many.
    Lease,
    /// Say what they counted. The client gets the sum, or what each of them says.
    Metrics {
        is_merged: bool,
    },
    Stop {
        is_hard: bool,
    },
}

impl Kind {
    /// The tasks that the main process hands over to the one that replaces it.
    pub const HANDED_OVER: [&str; 7] = [
        "sozu::command::requests::WorkerTask",
        "sozu::command::requests::LoadStateTask",
        "sozu::command::requests::LoadStaticConfigTask",
        "sozu::command::requests::QueryClustersTask",
        "sozu::command::requests::StatusTask",
        "sozu::command::requests::SetMetricDetailTask",
        "sozu::command::requests::QueryMetricsTask",
    ];

    /// The task of the main process that gathers the answers.
    pub fn task(&self) -> &'static str {
        match self {
            Kind::Change => Kind::HANDED_OVER[0],
            Kind::SavedState => Kind::HANDED_OVER[1],
            Kind::Configuration => Kind::HANDED_OVER[2],
            Kind::Hashes(_) => Kind::HANDED_OVER[3],
            Kind::Status(_) => Kind::HANDED_OVER[4],
            Kind::Lease => Kind::HANDED_OVER[5],
            Kind::Metrics { .. } => Kind::HANDED_OVER[6],
            Kind::Stop { .. } => STOP_TASK,
        }
    }

    fn is_file(&self) -> bool {
        matches!(self, Kind::SavedState | Kind::Configuration)
    }

    /// How long the main process waits for the answers to `entries` requests, those of
    /// a file that it did not send included.
    fn patience(&self, timeout: Duration, entries: usize) -> Option<Duration> {
        let entries = u32::try_from(entries).expect("a small file");
        match self {
            Kind::Stop { is_hard: false } => None,
            kind if kind.is_file() => {
                Some((timeout + Duration::from_millis(10) * entries).min(timeout * 10))
            }
            _ => Some(timeout),
        }
    }
}

/// How an order ended.
#[derive(Clone, Copy, Debug, Default)]
pub struct Tally {
    pub at: Duration,
    /// How many answers the main process waited for.
    pub asked: usize,
    pub ok: usize,
    pub errors: usize,
    /// How many of its changes were undone then.
    pub undone: usize,
    /// Everyone answered.
    pub is_complete: bool,
    /// The main process stopped before the deadline.
    pub is_cut_short: bool,
}

impl Tally {
    pub fn is_success(&self) -> bool {
        self.is_complete && self.errors == 0
    }
}

pub struct Order {
    pub kind: Kind,
    /// The number of its task, once it is known.
    pub task: Option<usize>,
    /// When the main process accepted it.
    pub since: Duration,
    pub deadline: Option<Duration>,
    /// Those of [`History::entries`] that it is made of.
    pub entries: Range<usize>,
    pub tally: Option<Tally>,
    /// The main process gives it to its workers as it starts: no client asked for it.
    pub is_of_start: bool,
}

/// The orders since the last time that the main process was at rest, on top of the
/// configuration that it had then.
#[derive(Default)]
pub struct History {
    base: ConfigState,
    /// The configuration, with the changes that nobody undid.
    pub state: ConfigState,
    pub orders: Vec<Order>,
    pub entries: Vec<Entry>,
}

impl History {
    /// Make the changes that nobody undid again, in the order in which they came.
    fn replay(&mut self) {
        self.state = self.base.clone();
        for entry in self.entries.iter().filter(|entry| !entry.is_undone) {
            // A change can fail here because another one, before it, was undone. A
            // question does.
            let _ = self.state.dispatch(&entry.request);
        }
    }

    /// The main process has its workers do `requests`, at the time `now`. It leaves out
    /// what its configuration refuses of a file. Returns the place of the order in
    /// [`Self::orders`].
    pub fn push(
        &mut self,
        kind: Kind,
        requests: Vec<Request>,
        now: Duration,
        timeout: Duration,
    ) -> usize {
        let first = self.entries.len();
        let total = requests.len();
        let requests = match kind {
            Kind::Configuration => reloaded(&self.state, requests),
            _ => requests.into_iter().enumerate().collect(),
        };
        for (position, request) in requests {
            let verb = request.request_type.as_ref().expect("an order");
            let (label, mut subject) = (label(verb), subject(verb, kind.is_file()));
            let was = self.state.clone();
            if self.state.dispatch(&request).is_err() && kind.is_file() {
                continue;
            }
            if let Some((_, undo)) = &mut subject
                && are_alike(&was, &self.state)
                && !matches!(
                    verb,
                    RequestType::ReplaceHttpFrontend(_) | RequestType::ReplaceHttpsFrontend(_)
                )
            {
                // It changed nothing: there is nothing to undo. The main process does
                // not look at what a replacement changes, and undoes it all the same.
                *undo = Undo::None;
            }
            if let RequestType::RemoveCluster(cluster) = verb {
                self.forgets(cluster);
            }
            let index = match kind {
                Kind::SavedState => self.entries.len() - first + 1,
                _ => position,
            };
            self.entries.push(Entry {
                index,
                request,
                label,
                subject,
                asked: BTreeMap::new(),
                verdict: None,
                is_undone: false,
                silent: BTreeSet::new(),
                undone_on: BTreeSet::new(),
            });
        }
        let entries = first..self.entries.len();
        let counted = match kind {
            Kind::SavedState => entries.len(),
            _ => total,
        };
        self.orders.push(Order {
            deadline: kind.patience(timeout, counted).map(|wait| now + wait),
            kind,
            task: None,
            since: now,
            entries,
            tally: None,
            is_of_start: false,
        });
        self.orders.len() - 1
    }

    /// The main process is told to remove `cluster`, for good. From now on, nothing puts back a
    /// frontend that was removed from it before.
    fn forgets(&mut self, cluster: &str) {
        for entry in &mut self.entries {
            if removes_a_frontend_of(entry.request(), cluster)
                && let Some((_, undo)) = &mut entry.subject
            {
                *undo = Undo::None;
            }
        }
    }

    /// The main process sent the order `index`, and does not look at the answers.
    pub fn forget(&mut self, index: usize) {
        let order = &mut self.orders[index];
        order.tally = Some(Tally::default());
        for entry in &mut self.entries[order.entries.clone()] {
            entry.verdict = Some(true);
        }
    }

    /// The main process has the order `index` end at once, whoever answered.
    pub fn give_up(&mut self, index: usize) {
        self.orders[index].deadline = Some(Duration::ZERO);
    }

    /// The place in [`Self::entries`] of the entry `index` of the order `order`.
    pub fn entry(&self, order: usize, index: usize) -> usize {
        let mut entries = self.orders[order].entries.clone();
        entries
            .find(|entry| self.entries[*entry].index == index)
            .expect("an entry that the main process sent")
    }

    /// The entries whose answers the main process still counts.
    pub fn open_entries(&mut self) -> impl Iterator<Item = &mut Entry> {
        self.entries
            .iter_mut()
            .filter(|entry| entry.verdict.is_none())
    }

    /// Another main process has taken over the orders under way, as it was ready at the
    /// time `now`: those that were out of time end there.
    pub fn hand_over(&mut self, now: Duration) {
        let under_way = self.orders.iter_mut().filter(|order| order.tally.is_none());
        for deadline in under_way.filter_map(|order| order.deadline.as_mut()) {
            *deadline = now.max(*deadline);
        }
    }

    /// When the main process gives up on the first of the orders under way.
    pub fn next_deadline(&self) -> Option<Duration> {
        let under_way = self.orders.iter().filter(|order| order.tally.is_none());
        under_way.filter_map(|order| order.deadline).min()
    }

    /// The main process looks for what is over, at the time `now`. When it stops, it ends
    /// the orders of its clients that are left as if their time were over, so what nobody
    /// acknowledged is undone, and leaves those of its start as they are. Returns the
    /// orders that ended, in turn.
    pub fn conclude(&mut self, now: Duration, stops: bool, machine: &Machine) -> Vec<usize> {
        let mut ended = Vec::new();
        for index in 0..self.orders.len() {
            let order = &mut self.orders[index];
            if order.tally.is_some() {
                continue;
            }
            let entries = &mut self.entries[order.entries.clone()];
            let mut receptions = entries.iter().flat_map(|entry| entry.asked.values());
            let is_complete = receptions.all(|asked| asked.heard().is_some());
            let is_expired = order.deadline.is_some_and(|deadline| deadline < now);
            let is_cut_short = stops && !order.is_of_start && !is_complete && !is_expired;
            if !is_complete && !is_expired && !is_cut_short {
                continue;
            }
            sometimes!(is_cut_short, LEFT_UNANSWERED);
            sometimes!(!is_complete && is_expired, EXPIRED);
            let (mut asked, mut ok, mut errors) = (0, 0, 0);
            for entry in entries.iter_mut() {
                asked += entry.asked.len();
                let mut is_acknowledged = false;
                let mut is_refused = false;
                for (number, reception) in &entry.asked {
                    match reception.heard() {
                        Some(answer) if answer.is_ok => {
                            ok += 1;
                            is_acknowledged = true;
                        }
                        Some(_) => {
                            errors += 1;
                            is_refused = true;
                        }
                        None => {
                            machine.is_unsound(*number);
                            if is_expired {
                                entry.silent.insert(*number);
                            }
                        }
                    }
                }
                sometimes!(is_acknowledged && is_refused, MIXED);
                let is_kept = order.is_of_start
                    && !is_acknowledged
                    && !entry.asked.is_empty()
                    && entry.is_kept_at_start(&order.kind);
                sometimes!(is_kept, KEPT_AT_START);
                entry.verdict = Some(is_acknowledged || is_kept || entry.asked.is_empty());
                machine.note(Event::Decided {
                    order: entry.label.to_owned(),
                    is_acknowledged,
                });
            }
            if order.is_of_start {
                refuse_without_listener(entries);
            }
            let own = order.entries.clone();
            let mut undone = 0;
            for entry in own.clone() {
                undone += self.undo(entry, &own, machine);
            }
            self.orders[index].tally = Some(Tally {
                at: now,
                asked,
                ok,
                errors,
                undone,
                is_complete,
                is_cut_short,
            });
            ended.push(index);
        }
        ended
    }

    /// The entry `index` is over. From the newest change of its object to the oldest,
    /// undo those that nobody acknowledged: the first one that somebody acknowledged
    /// stands, with all that came before it, and what came before one in flight waits.
    /// Returns how many of them are in `own`, those of the same order.
    fn undo(&mut self, index: usize, own: &Range<usize>, machine: &Machine) -> usize {
        let Some((subject, _)) = self.entries[index].subject.to_owned() else {
            return 0;
        };
        let mut count = 0;
        let is_about = |entry: &Entry| entry.subject.as_ref().is_some_and(|(s, _)| *s == subject);
        for older in (0..self.entries.len()).rev() {
            if !is_about(&self.entries[older]) {
                continue;
            }
            match self.entries[older].verdict {
                None => {
                    sometimes!(self.entries[index].verdict == Some(false), HELD_BACK);
                    return count;
                }
                Some(true) => {
                    let mut older = self.entries[..older].iter().filter(|e| is_about(e));
                    sometimes!(older.any(|e| e.verdict == Some(false)), SUPERSEDED);
                    return count;
                }
                Some(false) => {}
            }
            let entry = &mut self.entries[older];
            if entry.is_undone || matches!(entry.subject, Some((_, Undo::None))) {
                continue;
            }
            sometimes!(true, REFUSED_BY_ALL);
            machine.note(Event::Undone(entry.label.to_owned()));
            // The object is as it was before, whatever the newer changes, which nobody
            // acknowledged either, made of it.
            let undone = entry.object();
            let newer = self.entries[older..].iter_mut();
            newer
                .filter(|entry| entry.object() == undone)
                .for_each(|entry| entry.is_undone = true);
            let was = std::mem::take(&mut self.state);
            self.replay();
            if !active_listeners(&was).is_subset(&active_listeners(&self.state)) {
                machine.deactivations.set(machine.deactivations.get() + 1);
            }
            let (before, after) = (rules(&was), rules(&self.state));
            let mut from_the_first_back = after.iter().skip_while(|rule| before.contains(rule));
            sometimes!(
                from_the_first_back.any(|rule| before.contains(rule)),
                BACK_IN_PLACE
            );
            // It may have been gone already: a cluster takes its frontends along.
            // A replacement by the same frontend is undone as long as this one is there.
            let is_put_back = match self.entries[older].request() {
                RequestType::ReplaceHttpFrontend(replace) => {
                    let key = replace.frontend.to_string();
                    self.state.http_fronts.contains_key(&key)
                }
                RequestType::ReplaceHttpsFrontend(replace) => {
                    let key = replace.frontend.to_string();
                    self.state.https_fronts.contains_key(&key)
                }
                _ => false,
            };
            let is_undone = is_put_back || !are_alike(&was, &self.state);
            count += usize::from(own.contains(&older) && is_undone);
        }
        count
    }

    /// The main process tells the worker `number` to undo a change with `request`.
    /// Returns whether it should: this worker got the change from the main process, or was
    /// late for it or for a newer one on the same object.
    pub fn undo_on(&mut self, number: u32, request: &RequestType) -> bool {
        let undone = object(request).expect("the undo of a change");
        let is_late = |entry: &Entry| {
            let subject = entry.subject.as_ref();
            subject.is_some_and(|(subject, _)| subject == whole(&undone))
                && entry.silent.contains(&number)
        };
        let last_late = self.entries.iter().rposition(is_late);
        let told = (self.entries.iter_mut().enumerate()).find(|(place, entry)| {
            entry.is_undone
                && entry.object().as_ref() == Some(&undone)
                && (last_late >= Some(*place) || entry.came_with_the_state(number))
                && !entry.undone_on.contains(&number)
        });
        let Some((_, entry)) = told else {
            return false;
        };
        entry.undone_on.insert(number);
        let reception = entry.asked.get(&number);
        sometimes!(reception.is_none(), UNDONE_LATE);
        let is_yet_to_come = reception.is_some_and(|reception| reception.is_applied.is_none());
        sometimes!(is_yet_to_come, UNDONE_BEHIND);
        true
    }

    /// The objects on which each worker may differ from the main process, because they
    /// did not make the same of an order.
    pub fn excused(&self) -> BTreeMap<u32, BTreeSet<String>> {
        let mut excused: BTreeMap<u32, BTreeSet<String>> = BTreeMap::new();
        let mut state = self.base.clone();
        for entry in &self.entries {
            let request = entry.request.request_type.as_ref().expect("an order");
            // The frontends that a cluster takes along are those that are left once
            // everything is undone, whatever they were when it was removed.
            let touched = touched(&state, request);
            if !entry.is_undone {
                let _ = state.dispatch(&entry.request);
            }
            for (number, reception) in &entry.asked {
                if entry.excuses(*number, reception) {
                    let names = reception.touched.union(&touched).cloned();
                    excused.entry(*number).or_default().extend(names);
                }
            }
        }
        excused
    }

    /// The main process is at rest: the past no longer matters.
    pub fn settle(&mut self) {
        let state = std::mem::take(&mut self.state);
        *self = History {
            base: state.clone(),
            state,
            ..History::default()
        };
    }
}
