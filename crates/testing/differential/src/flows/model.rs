//! What comes of each datagram, for an operator who reads the documentation.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use moonpool_walk::Rng;
use sozu_lib::metrics::names::udp as names;

use super::{
    A_REST, Act, BRIEF, CLIENTS, CLUSTERS, CROWD, Contract, FRONTS, Flows, Header, LARGEST, LEAST,
    Order, Patch, Policy, THE_REST_OF_IT, Who,
};
use crate::changes::{BACKENDS, Says};

/// What a [`Model`] counts.
pub const COUNTED: [&str; 17] = [
    names::DATAGRAMS_IN,
    names::DATAGRAMS_OUT,
    names::BYTES_IN,
    names::BYTES_OUT,
    names::ACTIVE_FLOWS,
    names::FLOWS_CREATED,
    names::FLOWS_EVICTED,
    names::FLOWS_EVICTED_TABLE_FULL,
    names::FLOWS_SHED,
    names::FLOWS_SHED_SOURCE_LIMIT,
    names::DATAGRAMS_DROPPED,
    names::DROPPED_INVALID,
    names::DROPPED_TRUNCATED,
    names::DROPPED_NO_BACKEND,
    names::DROPPED_SHED,
    names::DROPPED_UNKNOWN_FLOW,
    names::DROPPED_SEND_ERROR,
];

impl Flows {
    /// What the worker is told before it starts, and what is needed to go on from there.
    pub fn begin(&self, seed: u64) -> (Vec<Order>, Model, Rng) {
        let mut rng = Rng::new(seed ^ 0x666c_6f77);
        let mut model = Model {
            are_brief: self.are_brief,
            are_few: self.are_few,
            ..Model::default()
        };
        // Most often it has what it takes to serve somebody.
        let known = (0..self.known).filter_map(|_| {
            let order = match model.what_is_missing(&mut rng) {
                Some(order) if rng.chance(3, 4) => order,
                _ => model.draw_order(&mut rng),
            };
            (model.obey(order) == Says::Yes).then_some(order)
        });
        (known.collect(), model, rng)
    }
}

/// What comes of a datagram that a client sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fate {
    /// Nobody listens there.
    Unheard,
    /// The worker drops it.
    Dropped,
    /// It opens a flow to one of these backends. [`Model::opens`] says which.
    Opens(BTreeSet<usize>),
    Reaches(Reach),
}

/// Where a datagram of a client goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reach {
    /// The number of its flow.
    pub flow: usize,
    pub backend: usize,
    /// It says where its client is, and where this one sent it.
    pub is_presented: bool,
    /// The backend has a socket. The datagram is refused otherwise.
    pub is_heard: bool,
}

#[derive(Clone, Copy, Debug)]
struct Listener {
    is_active: bool,
    most: Option<usize>,
    largest: usize,
    is_elsewhere: bool,
}

#[derive(Clone, Debug)]
struct Cluster {
    contract: Contract,
    backends: BTreeSet<usize>,
    /// It changes whenever the backends do.
    version: usize,
}

#[derive(Clone, Copy, Debug)]
struct Flow {
    number: usize,
    who: Who,
    front: usize,
    cluster: usize,
    backend: usize,
    contract: Contract,
    requests: u32,
    replies: u32,
    /// Its backend heard of it.
    is_known: bool,
    /// Its client spoke behind an answer: it keeps its place in a full table.
    is_conversation: bool,
    /// The act that used it last.
    used: usize,
    /// Its client spoke last, not its backend.
    waits_for_its_backend: bool,
    /// For how long nothing happened.
    rested: Duration,
    /// Its backend was not removed since it began.
    is_counted: bool,
}

/// Where a client goes, by how it is told from the others.
#[derive(Clone, Copy, Debug)]
struct Home {
    backend: usize,
    version: usize,
}

/// Who is one client for the choice of a backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Address(usize),
    Port(Who),
}

/// What a worker does with datagrams, for who reads the documentation.
#[derive(Clone, Debug, Default)]
pub struct Model {
    are_brief: bool,
    are_few: bool,
    listeners: BTreeMap<usize, Listener>,
    /// The cluster of each listener.
    lines: BTreeMap<usize, usize>,
    clusters: BTreeMap<usize, Cluster>,
    flows: Vec<Flow>,
    /// Who served each client, by the policy and the cluster.
    homes: BTreeMap<(Policy, usize, Source), Home>,
    /// The backends that served nobody where [`Home`] was chosen.
    sets: BTreeMap<(usize, usize), BTreeSet<usize>>,
    /// The backend that does not listen.
    shut: Option<usize>,
    counts: BTreeMap<&'static str, i64>,
    /// The flows of a crowd that found too few places.
    blurred: BTreeSet<usize>,
    /// How many acts there were, flows, clients of a crowd, and versions of a cluster.
    now: usize,
    opened: usize,
    passed_by: usize,
    versions: usize,
    /// How many acts there were since everybody rested.
    since_a_rest: usize,
    /// What comes next, whatever is drawn.
    next: Vec<Act>,
}

impl Who {
    /// The number of its address. Two clients share one, and so does everybody of a crowd.
    pub fn address(self) -> usize {
        match self {
            Who::Client(number) => number / 2,
            Who::PasserBy(_) => CLIENTS / 2,
        }
    }

    /// The number of its network.
    pub fn network(self) -> usize {
        self.address() / 2
    }
}

impl Contract {
    pub fn draw(rng: &mut Rng) -> Self {
        let few = |rng: &mut Rng| match rng.chance(1, 2) {
            true => 0,
            false => 1 + rng.below(3) as u32,
        };
        let limit = |rng: &mut Rng| rng.chance(1, 4).then(|| rng.below(4));
        Contract {
            policy: [
                Policy::RoundRobin,
                Policy::LeastLoaded,
                Policy::Hrw,
                Policy::Maglev,
            ][rng.below(4) as usize],
            by_port: rng.chance(1, 3),
            replies: few(rng),
            requests: few(rng),
            header: [Header::None, Header::First, Header::Every][rng.below(3) as usize],
            per_source: limit(rng),
            per_network: limit(rng),
        }
    }
}

impl Model {
    /// What the worker has to count, of the names in [`COUNTED`].
    pub fn counts(&self) -> &BTreeMap<&'static str, i64> {
        &self.counts
    }

    /// Whether a listener says another address than its own.
    pub fn is_elsewhere(&self, front: usize) -> bool {
        self.listeners[&front].is_elsewhere
    }

    fn count(&mut self, name: &'static str, how_many: i64) {
        *self.counts.entry(name).or_default() += how_many;
    }

    fn drop_one(&mut self, reason: &'static str) {
        self.count(names::DATAGRAMS_DROPPED, 1);
        self.count(reason, 1);
    }

    fn position(&self, who: Who, front: usize) -> Option<usize> {
        let is_it = |its: &Flow| (its.who, its.front) == (who, front);
        self.flows.iter().position(is_it)
    }

    /// The flow of a client there: its number and its backend.
    pub fn flow(&self, who: Who, front: usize) -> Option<(usize, usize)> {
        let flow = self.flows[self.position(who, front)?];
        Some((flow.number, flow.backend))
    }

    /// A flow of [`Model::is_blurred`] is none: it may be another one that lives.
    pub fn is_live(&self, flow: usize) -> bool {
        !self.blurred.contains(&flow) && self.flows.iter().any(|its| its.number == flow)
    }

    /// Of the crowd that filled a table, the worker keeps as many as this does, but not always
    /// the same: those that it reads at one instant are equally old. Nothing drawn may depend
    /// on who they are.
    fn is_blurred(&self, flow: usize) -> bool {
        self.blurred.contains(&flow)
    }

    fn end(&mut self, at: usize) {
        self.flows.remove(at);
        self.count(names::FLOWS_EVICTED, 1);
        self.count(names::ACTIVE_FLOWS, -1);
    }

    fn end_all(&mut self, is_one: impl Fn(&Flow) -> bool) {
        while let Some(at) = self.flows.iter().position(&is_one) {
            self.end(at);
        }
    }

    // ---- datagrams ----

    /// A client sends `size` bytes to a listener.
    pub fn speaks(&mut self, who: Who, front: usize, size: usize) -> Fate {
        let listener = match self.listeners.get(&front) {
            Some(its) if its.is_active => *its,
            _ => return Fate::Unheard,
        };
        if size > listener.largest {
            self.drop_one(names::DROPPED_TRUNCATED);
            return Fate::Dropped;
        }
        if size == 0 {
            self.drop_one(names::DROPPED_INVALID);
            return Fate::Dropped;
        }
        if let Some(at) = self.position(who, front) {
            return Fate::Reaches(self.forwards(at, size));
        }
        let Some(&cluster) = self.lines.get(&front) else {
            self.drop_one(names::DROPPED_NO_BACKEND);
            return Fate::Dropped;
        };
        if self.is_at_its_limit(who, front, cluster) {
            self.count(names::FLOWS_SHED_SOURCE_LIMIT, 1);
            self.count(names::FLOWS_SHED, 1);
            self.drop_one(names::DROPPED_SHED);
            return Fate::Dropped;
        }
        if self.is_full(front) && self.who_gives_its_place(front).is_none() {
            self.count(names::FLOWS_SHED, 1);
            self.drop_one(names::DROPPED_SHED);
            return Fate::Dropped;
        }
        let candidates = self.candidates(who, cluster);
        if candidates.is_empty() {
            self.drop_one(names::DROPPED_NO_BACKEND);
            return Fate::Dropped;
        }
        Fate::Opens(candidates)
    }

    /// The datagram of [`Fate::Opens`] went to `backend`.
    pub fn opens(&mut self, who: Who, front: usize, size: usize, backend: usize) -> Reach {
        let cluster = self.lines[&front];
        let its = &self.clusters[&cluster];
        let (contract, version) = (its.contract, its.version);
        self.sets.insert((cluster, version), its.backends.clone());
        let home = (contract.policy, cluster, Self::source(who, &contract));
        self.homes.insert(home, Home { backend, version });
        if self.is_full(front) {
            let at = self.who_gives_its_place(front);
            self.end(at.expect("somebody does"));
            self.count(names::FLOWS_EVICTED_TABLE_FULL, 1);
        }
        self.opened += 1;
        if self.are_few && matches!(who, Who::PasserBy(_)) {
            self.blurred.insert(self.opened);
        }
        self.flows.push(Flow {
            number: self.opened,
            who,
            front,
            cluster,
            backend,
            contract,
            requests: 0,
            replies: 0,
            is_known: false,
            is_conversation: false,
            used: self.now,
            waits_for_its_backend: true,
            rested: Duration::ZERO,
            is_counted: true,
        });
        self.count(names::FLOWS_CREATED, 1);
        self.count(names::ACTIVE_FLOWS, 1);
        self.forwards(self.flows.len() - 1, size)
    }

    fn forwards(&mut self, at: usize, size: usize) -> Reach {
        self.count(names::DATAGRAMS_IN, 1);
        self.count(names::BYTES_IN, size as i64);
        let (now, shut) = (self.now, self.shut);
        let flow = &mut self.flows[at];
        flow.requests += 1;
        flow.is_conversation |= flow.replies > 0;
        flow.used = now;
        flow.waits_for_its_backend = true;
        flow.rested = Duration::ZERO;
        let reach = Reach {
            flow: flow.number,
            backend: flow.backend,
            is_presented: match flow.contract.header {
                Header::None => false,
                Header::First => flow.requests == 1,
                Header::Every => true,
            },
            is_heard: shut != Some(flow.backend),
        };
        flow.is_known |= reach.is_heard;
        if flow.contract.requests == flow.requests {
            // Nobody hears then that it was refused.
            self.end(at);
        } else if !reach.is_heard {
            self.drop_one(names::DROPPED_SEND_ERROR);
        }
        reach
    }

    /// The backend of the flow of this client sends `size` bytes. Whether the client hears it.
    pub fn answers(&mut self, who: Who, front: usize, size: usize) -> bool {
        let Some(at) = self.position(who, front) else {
            return false;
        };
        if size > self.listeners[&front].largest {
            self.drop_one(names::DROPPED_TRUNCATED);
            return false;
        }
        self.count(names::DATAGRAMS_OUT, 1);
        self.count(names::BYTES_OUT, size as i64);
        let now = self.now;
        let flow = &mut self.flows[at];
        flow.replies += 1;
        flow.used = now;
        flow.waits_for_its_backend = false;
        flow.rested = Duration::ZERO;
        if flow.contract.replies == flow.replies {
            self.end(at);
        }
        true
    }

    /// Nobody did anything for `time`.
    pub fn rests(&mut self, time: Duration) {
        for flow in &mut self.flows {
            flow.rested += time;
        }
        self.end_all(|its| {
            let (front, back) = BRIEF;
            let most = if its.waits_for_its_backend {
                front
            } else {
                back
            };
            its.rested >= Duration::from_secs(most.into())
        });
    }

    fn is_full(&self, front: usize) -> bool {
        let most = self.listeners[&front].most;
        let count = self.flows.iter().filter(|its| its.front == front).count();
        most.is_some_and(|most| count >= most)
    }

    /// The flow that ends for another in a full table: the one that nobody used for the
    /// longest time, but no conversation. In a table that holds more than it should, nobody
    /// gives its place.
    fn who_gives_its_place(&self, front: usize) -> Option<usize> {
        let there = self.flows.iter().filter(|its| its.front == front);
        if self.listeners[&front].most != Some(there.count()) {
            return None;
        }
        let flows = self.flows.iter().enumerate();
        let flows = flows.filter(|(_, its)| its.front == front && !its.is_conversation);
        flows.min_by_key(|(_, its)| its.used).map(|(at, _)| at)
    }

    fn is_at_its_limit(&self, who: Who, front: usize, cluster: usize) -> bool {
        let Some(its) = self.clusters.get(&cluster) else {
            return false;
        };
        let is_over = |most: Option<u64>, is_one: &dyn Fn(Who) -> bool| {
            let flows = self.flows.iter();
            let flows = flows.filter(|its| (its.front, its.cluster) == (front, cluster));
            let count = flows.filter(|its| is_one(its.who)).count() as u64;
            most.is_some_and(|most| most > 0 && count >= most)
        };
        is_over(its.contract.per_source, &|its| {
            its.address() == who.address()
        }) || is_over(its.contract.per_network, &|its| {
            its.network() == who.network()
        })
    }

    fn source(who: Who, contract: &Contract) -> Source {
        match contract.by_port {
            true => Source::Port(who),
            false => Source::Address(who.address()),
        }
    }

    /// Who may serve a new flow.
    fn candidates(&self, who: Who, cluster: usize) -> BTreeSet<usize> {
        let Some(its) = self.clusters.get(&cluster) else {
            return BTreeSet::new();
        };
        let policy = its.contract.policy;
        match policy {
            Policy::RoundRobin => its.backends.clone(),
            Policy::LeastLoaded => {
                let load = |backend: usize| {
                    let flows = self.flows.iter().filter(|its| its.is_counted);
                    let is_its = |its: &&Flow| (its.cluster, its.backend) == (cluster, backend);
                    flows.filter(is_its).count()
                };
                let least = its.backends.iter().map(|its| load(*its)).min();
                let all = its.backends.iter().copied();
                all.filter(|its| Some(load(*its)) == least).collect()
            }
            Policy::Hrw | Policy::Maglev => {
                let home = (policy, cluster, Self::source(who, &its.contract));
                let Some(home) = self.homes.get(&home) else {
                    return its.backends.clone();
                };
                if home.version == its.version {
                    return BTreeSet::from([home.backend]);
                }
                let before = &self.sets[&(cluster, home.version)];
                // Another one takes a client only when it is new, or when who served it left.
                let is_kept = policy == Policy::Hrw && its.backends.contains(&home.backend);
                let is_one =
                    |its: &usize| !is_kept || *its == home.backend || !before.contains(its);
                its.backends.iter().copied().filter(is_one).collect()
            }
        }
    }

    // ---- orders ----

    /// Do what `order` says, and say what comes of it.
    fn obey(&mut self, order: Order) -> Says {
        match order {
            Order::AddListener(front, most) => {
                if self.listeners.contains_key(&front) {
                    return Says::MainRefuses;
                }
                let its = Listener {
                    is_active: false,
                    most,
                    largest: LARGEST,
                    is_elsewhere: false,
                };
                self.listeners.insert(front, its);
            }
            Order::RemoveListener(front) => {
                if self.listeners.remove(&front).is_none() {
                    return Says::MainRefuses;
                }
                self.end_all(|its| its.front == front);
            }
            Order::Activate(front) | Order::Deactivate(front) => {
                let Some(listener) = self.listeners.get_mut(&front) else {
                    return Says::MainRefuses;
                };
                let is_active = matches!(order, Order::Activate(_));
                if !is_active && !listener.is_active {
                    return Says::WorkerRefuses;
                }
                listener.is_active = is_active;
                self.end_all(|its| !is_active && its.front == front);
            }
            Order::Patch(front, patch) => {
                let Some(listener) = self.listeners.get_mut(&front) else {
                    return Says::MainRefuses;
                };
                listener.most = patch.most.or(listener.most);
                listener.largest = patch.largest.unwrap_or(listener.largest);
                listener.is_elsewhere |= patch.is_elsewhere;
            }
            Order::AddCluster(number, contract) => {
                let version = self.next_version();
                let cluster = self.clusters.entry(number).or_insert_with(|| Cluster {
                    contract,
                    backends: BTreeSet::new(),
                    version,
                });
                cluster.contract = contract;
            }
            Order::RemoveCluster(cluster) => {
                if self.clusters.remove(&cluster).is_none() {
                    return Says::MainRefuses;
                }
                self.lines.retain(|_, its| *its != cluster);
                self.forget(|its| its.cluster == cluster);
            }
            Order::AddLine(front, cluster) => {
                if self.lines.contains_key(&front) {
                    return Says::MainRefuses;
                }
                if !self.listeners.contains_key(&front) {
                    return Says::WorkerRefuses;
                }
                self.lines.insert(front, cluster);
            }
            Order::RemoveLine(front, cluster) => {
                if self.lines.get(&front) != Some(&cluster) {
                    return Says::MainRefuses;
                }
                self.lines.remove(&front);
            }
            Order::AddBackend(cluster, backend) => {
                let version = self.next_version();
                let Some(its) = self.clusters.get_mut(&cluster) else {
                    return Says::MainRefuses;
                };
                if its.backends.insert(backend) {
                    its.version = version;
                }
            }
            Order::RemoveBackend(cluster, backend) => {
                let version = self.next_version();
                let its = self.clusters.get_mut(&cluster);
                let Some(its) = its.filter(|its| its.backends.contains(&backend)) else {
                    return Says::MainRefuses;
                };
                its.backends.remove(&backend);
                its.version = version;
                self.forget(|its| (its.cluster, its.backend) == (cluster, backend));
            }
        }
        Says::Yes
    }

    fn next_version(&mut self) -> usize {
        self.versions += 1;
        self.versions
    }

    /// The backends of these flows are removed. The flows go on.
    fn forget(&mut self, is_one: impl Fn(&Flow) -> bool) {
        for flow in self.flows.iter_mut().filter(|its| is_one(its)) {
            flow.is_counted = false;
        }
    }

    // ---- what happens ----

    /// What happens next.
    pub fn draw(&mut self, rng: &mut Rng) -> Act {
        self.now += 1;
        match self.next.pop() {
            // Those that are still there are used again, and stay.
            Some(Act::Rests(THE_REST_OF_IT)) if rng.chance(1, 2) => self.use_all(rng),
            Some(act) => return act,
            None => {}
        }
        if let Some(act) = self.next.pop() {
            return act;
        }
        self.since_a_rest += 1;
        if self.are_brief && self.since_a_rest > 5 {
            self.since_a_rest = 0;
            return self.draw_a_rest(rng);
        }
        loop {
            let act = match rng.below(20) {
                0..5 => Some(self.draw_orders(rng)),
                5..12 => self.draw_words(rng),
                12..16 => self.draw_answers(rng),
                16 => (self.opened > 0).then(|| {
                    // One of the last ones.
                    let back = rng.below(8) as usize;
                    Act::AnswersTooLate(self.opened.saturating_sub(back).max(1))
                }),
                17 => self.draw_a_crowd(rng),
                _ => Some(match self.shut {
                    None => Act::Shuts(rng.below(BACKENDS as u64) as usize),
                    Some(backend) => Act::Opens(backend),
                }),
            };
            match act {
                Some(Act::AnswersTooLate(flow)) if self.is_live(flow) || self.is_blurred(flow) => {}
                Some(act) => {
                    match act {
                        Act::Shuts(backend) => self.shut = Some(backend),
                        Act::Opens(_) => self.shut = None,
                        _ => {}
                    }
                    return act;
                }
                None => {}
            }
        }
    }

    /// Every flow is used, by its client or by its backend, and then nobody does anything.
    fn draw_a_rest(&mut self, rng: &mut Rng) -> Act {
        self.next.push(Act::Rests(THE_REST_OF_IT));
        self.next.push(Act::Rests(A_REST));
        self.use_all(rng);
        self.next.pop().expect("a rest")
    }

    /// Next, every flow is used once, by its client or by its backend.
    fn use_all(&mut self, rng: &mut Rng) {
        let sizes = vec![LEAST];
        for its in &self.flows {
            let (front, Who::Client(client)) = (its.front, its.who) else {
                continue;
            };
            let sizes = sizes.clone();
            let is_answered = self.may_answer(its) && rng.chance(1, 2);
            self.next.push(match is_answered {
                true => Act::Answers {
                    client,
                    front,
                    sizes,
                },
                false => Act::Speaks {
                    client,
                    front,
                    sizes,
                },
            });
        }
    }

    fn draw_orders(&mut self, rng: &mut Rng) -> Act {
        let order = match self.what_is_missing(rng) {
            Some(order) if rng.chance(2, 3) => order,
            _ => self.draw_order(rng),
        };
        let says = self.obey(order);
        if says == Says::MainRefuses && self.changes_nothing(order) && rng.chance(1, 2) {
            return Act::Insists(order);
        }
        Act::Orders(order, says)
    }

    /// Whether a worker goes on as before when it is given an `order` that its main process
    /// refuses. Told to remove a cluster that nobody added, it drops what comes for this
    /// cluster without a look at its table. When this one is full, it counts another reason.
    fn changes_nothing(&self, order: Order) -> bool {
        let is_named = |cluster| self.lines.values().any(|its| *its == cluster);
        !matches!(order, Order::RemoveCluster(cluster) if is_named(cluster))
    }

    /// An order that brings a listener closer to a client that is served.
    fn what_is_missing(&self, rng: &mut Rng) -> Option<Order> {
        let front = rng.below(FRONTS as u64) as usize;
        match self.listeners.get(&front) {
            None => return Some(Order::AddListener(front, self.draw_room(rng))),
            Some(its) if !its.is_active => return Some(Order::Activate(front)),
            Some(_) => {}
        }
        let Some(&cluster) = self.lines.get(&front) else {
            return Some(Order::AddLine(front, rng.below(CLUSTERS as u64) as usize));
        };
        match self.clusters.get(&cluster) {
            None => Some(Order::AddCluster(cluster, self.draw_contract(rng, cluster))),
            Some(its) if its.backends.len() < 2 => {
                let backend = rng.below(BACKENDS as u64) as usize;
                Some(Order::AddBackend(cluster, backend))
            }
            Some(_) => None,
        }
    }

    fn draw_room(&self, rng: &mut Rng) -> Option<usize> {
        self.are_few.then(|| 1 + rng.below(5) as usize)
    }

    fn draw_contract(&self, rng: &mut Rng, cluster: usize) -> Contract {
        let mut contract = Contract::draw(rng);
        let is_blurred = |its: &Flow| {
            (its.cluster, its.is_counted) == (cluster, true) && self.is_blurred(its.number)
        };
        // How many each backend serves is not known.
        if contract.policy == Policy::LeastLoaded && self.flows.iter().any(is_blurred) {
            contract.policy = Policy::RoundRobin;
        }
        contract
    }

    fn draw_order(&mut self, rng: &mut Rng) -> Order {
        let front = rng.below(FRONTS as u64) as usize;
        let cluster = rng.below(CLUSTERS as u64) as usize;
        let backend = rng.below(BACKENDS as u64) as usize;
        match rng.below(24) {
            0 | 1 => Order::AddListener(front, self.draw_room(rng)),
            2 => Order::RemoveListener(front),
            3 | 4 => Order::Activate(front),
            5 => Order::Deactivate(front),
            6..9 => {
                let patch = Patch {
                    most: self.draw_room(rng).filter(|_| rng.chance(1, 2)),
                    largest: rng.chance(1, 3).then(|| 100 + rng.below(3_000) as usize),
                    is_elsewhere: rng.chance(1, 4),
                };
                Order::Patch(front, patch)
            }
            9..13 => Order::AddCluster(cluster, self.draw_contract(rng, cluster)),
            13 => Order::RemoveCluster(cluster),
            14..16 => Order::AddLine(front, cluster),
            16 | 17 => {
                let known = self.lines.get(&front).copied();
                Order::RemoveLine(front, known.unwrap_or(cluster))
            }
            18..21 => Order::AddBackend(cluster, backend),
            _ => Order::RemoveBackend(cluster, backend),
        }
    }

    /// A client speaks, most often one that has a flow.
    fn draw_words(&mut self, rng: &mut Rng) -> Option<Act> {
        let mut client = rng.below(CLIENTS as u64) as usize;
        let mut front = rng.below(FRONTS as u64) as usize;
        if rng.chance(1, 2)
            && let Some(its) = rng.pick(&self.flows)
            && let Who::Client(number) = its.who
        {
            (client, front) = (number, its.front);
        }
        let largest = self
            .listeners
            .get(&front)
            .map_or(LARGEST, |its| its.largest);
        // The system tells one refusal at a time, so how many it tells depends on who is
        // faster when there are more.
        let count = match rng.below(12) {
            _ if self.shut.is_some() => 1,
            0 if self.are_brief => 1,
            0 => 60 + rng.below(40) as usize,
            1..4 => 2 + rng.below(6) as usize,
            _ => 1,
        };
        let size = |_| Self::draw_size(rng, largest, count);
        let sizes = (0..count).map(size).collect();
        Some(Act::Speaks {
            client,
            front,
            sizes,
        })
    }

    fn draw_size(rng: &mut Rng, largest: usize, count: usize) -> usize {
        // The queue of a socket holds that many bytes on every machine.
        let most = if count > 10 { 200 } else { largest };
        match rng.below(16) {
            0 => 0,
            1 if count < 10 => largest + 1,
            2 if count < 10 => largest,
            _ => LEAST + rng.below((most - LEAST) as u64) as usize,
        }
    }

    /// The backend of `flow` listens, and knows where to send something.
    fn may_answer(&self, flow: &Flow) -> bool {
        flow.is_known && self.shut != Some(flow.backend)
    }

    fn draw_answers(&mut self, rng: &mut Rng) -> Option<Act> {
        let flows = self.flows.iter().filter(|its| self.may_answer(its));
        let flows: Vec<_> = flows.collect();
        let its = rng.pick(&flows)?;
        let (front, Who::Client(client)) = (its.front, its.who) else {
            return None;
        };
        let largest = self.listeners[&front].largest;
        let count = match rng.below(12) {
            0 => 60 + rng.below(40) as usize,
            1..4 => 2 + rng.below(6) as usize,
            _ => 1,
        };
        let size = |_| Self::draw_size(rng, largest, count);
        let sizes = (0..count).map(size).collect();
        Some(Act::Answers {
            client,
            front,
            sizes,
        })
    }

    fn draw_a_crowd(&mut self, rng: &mut Rng) -> Option<Act> {
        let front = rng.below(FRONTS as u64) as usize;
        // Which of them have a place, and are counted where they go, would depend on who is
        // faster.
        let policy = self
            .lines
            .get(&front)
            .and_then(|its| self.clusters.get(its));
        let is_told_apart = policy.is_some_and(|its| its.contract.policy != Policy::LeastLoaded);
        if self.are_brief || self.shut.is_some() || !is_told_apart {
            return None;
        }
        let first = self.passed_by;
        self.passed_by += CROWD;
        Some(Act::Crowds {
            front,
            first,
            count: CROWD,
            are_answered: !self.are_few && rng.chance(2, 3),
        })
    }
}
