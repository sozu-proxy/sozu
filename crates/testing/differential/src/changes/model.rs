//! What comes of each act. A [`Model`] holds what the orders add up to for an operator who
//! reads the documentation, and none of how Sōzu does it.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::RangeInclusive,
    time::Duration,
};

use moonpool_walk::Rng;

use super::{
    Act, BACKENDS, CLUSTERS, Changes, Check, Exchange, FRONTS, Finale, Gets, HOSTS, HTTP_CLUSTERS,
    HTTP_FRONTS, Hold, MOST_CLIENTS, Mood, Order, Room, Rule, Says, Source, Verdict, fails_closed,
    speaks_http,
};

impl Changes {
    /// What the worker is told before it starts, and what is needed to go on from there.
    pub fn begin(&self, seed: u64) -> (Vec<Order>, Model, Rng) {
        let mut rng = Rng::new(seed ^ 0x6368_616e);
        let mut model = Model {
            proxied: self.proxied,
            room: self.room,
            is_short_of_connections: self.is_short_of_connections(),
            has_checks: self.checks,
            ..Model::default()
        };
        if self.checks {
            model.moods.fill_with(|| Mood::draw(&mut rng));
        }
        // Most often it has what it takes to serve somebody.
        let known = (0..self.known).filter_map(|_| match model.what_is_missing(&mut rng) {
            Some(order) if rng.chance(3, 4) => (model.obey(order) == Says::Yes).then_some(order),
            _ => model.draw_known(&mut rng),
        });
        let known = known.collect();
        model.learns();
        (known, model, rng)
    }
}

/// Where a client is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum At {
    /// It did not say where it comes from.
    IsMute,
    /// It has all its answers.
    Rests,
    /// Its request is on its way.
    AsksHalf(Rule),
    /// Its backend waits.
    Waits,
    Streams,
    /// TCP.
    Talks,
}

#[derive(Clone, Copy, Debug, Default)]
struct Listener {
    listens: bool,
    /// Its sessions of TCP go on when the worker stops, and its clients of HTTP may stay
    /// between two requests. One of HTTP does so unless it is told otherwise.
    drains: bool,
}

/// What a listener was when it was removed. The clients that it has stay with it.
#[derive(Clone, Debug)]
struct Kept {
    rules: BTreeMap<Rule, usize>,
    listener: Listener,
}

/// A connection of the worker to a backend.
#[derive(Clone, Copy, Debug)]
struct Line {
    cluster: usize,
    backend: usize,
    /// The first one that came over it.
    opened_by: Exchange,
    /// The backend was removed while it served: it ends behind the answer. One of TCP goes
    /// on.
    is_retired: bool,
}

impl Line {
    fn leads_to(&self) -> (usize, usize) {
        (self.cluster, self.backend)
    }
}

#[derive(Clone, Debug)]
struct Client {
    front: usize,
    source: Source,
    at: At,
    /// The clusters that count it among the connections of its source.
    counted_in: BTreeSet<usize>,
    /// The same for its network, which only counts who asks while it has a limit.
    network_counted_in: BTreeSet<usize>,
    /// What serves it, until its answer is whole.
    line: Option<Line>,
    /// Where the last connection led that it gave back. An order that closes sessions finds a
    /// client at rest by it.
    answered_by: Option<(usize, usize)>,
    /// The cluster of its last request.
    asks: Option<usize>,
    kept: Option<Kept>,
    /// The worker closes its connection behind the answer that comes.
    is_told_to_close: bool,
    /// It has the head of the answer that it waits for, which does not say that.
    has_head: bool,
    /// The worker heard something from it.
    has_spoken: bool,
    /// The worker had a whole request from it.
    has_asked: bool,
    /// When it did something for the last time.
    acted: usize,
}

impl Client {
    /// It said something over HTTP, and no request came with it yet: a worker that stops waits
    /// for that one.
    fn is_to_ask_first(&self) -> bool {
        matches!(self.at, At::Rests | At::AsksHalf(_)) && self.has_spoken && !self.has_asked
    }
}

/// A client that the worker did not accept.
#[derive(Clone, Copy, Debug)]
struct Outside {
    number: usize,
    front: usize,
    source: Source,
    /// What it asks, over HTTP, if it does.
    rule: Rule,
    asks: bool,
    /// It left, and nobody saw it.
    is_gone: bool,
}

/// What the orders add up to, and who is there.
#[derive(Default)]
pub struct Model {
    proxied: bool,
    has_checks: bool,
    checks: BTreeMap<usize, Check>,
    /// How many checks there were.
    checked: usize,
    moods: [Mood; BACKENDS],
    /// The backends that the check of a cluster keeps out, by the cluster.
    out: BTreeSet<(usize, usize)>,
    /// How many were well as the check of a cluster went.
    found_well: BTreeMap<usize, usize>,
    listeners: BTreeMap<usize, Listener>,
    /// The backends of each cluster.
    clusters: BTreeMap<usize, BTreeSet<usize>>,
    rules: BTreeMap<Rule, usize>,
    /// The cluster of each listener of TCP.
    lines: BTreeMap<usize, usize>,
    most_per_source: u64,
    most_per_network: u64,
    clients: BTreeMap<usize, Client>,
    /// The connections that wait for the next request to their backend, whoever asks. The
    /// last one that served is at the end, and serves first.
    at_rest: Vec<Line>,
    /// How many clients there were.
    came: usize,
    patches: u64,
    room: Option<Room>,
    is_short_of_connections: bool,
    /// The worker refused somebody, and accepts nobody until it has room.
    is_shut: bool,
    outside: Vec<Outside>,
    /// How many clients it served after the act before.
    counted: usize,
    /// How many acts there were.
    now: usize,
    /// What comes next, whatever is drawn.
    next: Vec<Act>,
    /// The client that a worker which stops serves now, and whether its connection to the
    /// backend waits for the next one behind the answer.
    last: Option<(usize, bool)>,
}

impl Model {
    /// How many clients the worker serves.
    pub fn count(&self) -> usize {
        self.clients.len()
    }

    /// How many of them did not say where they come from.
    pub fn count_the_mute(&self) -> usize {
        let clients = self.clients.values();
        clients.filter(|its| its.at == At::IsMute).count()
    }

    /// What each backend does with probes.
    pub fn moods(&self) -> [Mood; BACKENDS] {
        self.moods
    }

    /// How many backends each cluster that checks them has, or had checks, how many of these
    /// are well, and how many the last check found well.
    pub fn health(&self) -> impl Iterator<Item = (usize, [i64; 3])> {
        let clusters = self.checks.keys().chain(self.found_well.keys());
        clusters.map(|cluster| {
            let total = self.clusters[cluster].len();
            let out = self.out.iter().filter(|(its, _)| its == cluster).count();
            let well = total - out;
            let found = self.found_well.get(cluster).copied().unwrap_or(well);
            (*cluster, [total, well, found].map(|count| count as i64))
        })
    }

    /// Nothing more comes of the last act.
    pub fn is_over(&self) -> bool {
        self.next.is_empty()
    }

    /// An order for the initial state. The main process takes it.
    fn draw_known(&mut self, rng: &mut Rng) -> Option<Order> {
        let order = self.draw_order(rng);
        let is_kept = !matches!(
            order,
            Order::LimitSources(_)
                | Order::LimitNetworks(_)
                | Order::LimitAttempts(_)
                | Order::AskLimitOfSources
                | Order::AskLimitOfNetworks
                | Order::CloseSessions(..)
        );
        (is_kept && self.obey(order) == Says::Yes).then_some(order)
    }

    /// What happens next.
    pub fn draw(&mut self, rng: &mut Rng) -> Act {
        if let Some(act) = self.next.pop() {
            return act;
        }
        self.now += 1;
        let act = self.draw_one(rng);
        self.lets_in();
        self.learns();
        act
    }

    fn draw_one(&mut self, rng: &mut Rng) -> Act {
        if self.has_checks && rng.chance(1, 3) {
            return self.draw_turn(rng);
        }
        loop {
            // A worker that is shut is worth more clients.
            let (orders, arrivals) = if self.is_shut { (1, 6) } else { (3, 5) };
            let act = match rng.below(10) {
                number if number < orders => Some(self.draw_orders(rng)),
                number if number < arrivals => self.draw_arrival(rng),
                _ => self.draw_of_a_client(rng),
            };
            if let Some(act) = act {
                return act;
            }
        }
    }

    /// What has still to come of the acts that it drew.
    pub fn rest(&mut self) -> Vec<Act> {
        let mut acts: Vec<_> = self.next.drain(..).rev().collect();
        acts.extend(std::iter::from_fn(|| self.meet_somebody()));
        acts
    }

    /// The last acts, behind the [`Self::rest`] and before [`Self::serves_a_last_one`].
    pub fn end(&mut self, finale: Finale) -> Vec<Act> {
        let mut acts = Vec::new();
        if finale != Finale::Quiet {
            self.stops(finale, &mut acts);
            return acts;
        }
        // Who leaves lets others in.
        while let Some((&client, its)) = self.clients.iter().next() {
            let is_last = its.at == At::Waits && its.is_told_to_close;
            let is_mute = its.at == At::IsMute;
            let is_answered = its.at == At::Waits && !is_last;
            acts.extend(Self::last_words(client, its, is_last));
            if is_answered {
                self.gives_back(client);
            }
            if is_mute {
                self.makes_buffers();
            }
            self.clients.remove(&client);
            self.lets_in();
            acts.extend(self.next.drain(..).rev());
        }
        acts
    }

    /// What a client gets before it leaves.
    fn last_words(client: usize, its: &Client, is_last: bool) -> impl Iterator<Item = Act> {
        let gets = match its.at {
            At::Waits => Some(Act::GetsTheRest { client, is_last }),
            At::Talks => Some(Act::Talks(client)),
            _ => None,
        };
        let leaves = Act::Leaves {
            client,
            resets: false,
        };
        gets.into_iter().chain((!is_last).then_some(leaves))
    }

    /// The worker stops while clients are there.
    fn stops(&mut self, finale: Finale, acts: &mut Vec<Act>) {
        // It gives up a client that has been quiet for two seconds, and nobody knows how long
        // an act takes on a busy machine, or with a health check.
        let few = if self.has_checks { 0 } else { 5 };
        let may_be_quiet = |its: &Client| its.is_to_ask_first() && self.now - its.acted >= few;
        let quiet = self.clients.iter().filter(|(_, its)| may_be_quiet(its));
        for client in quiet.map(|(client, _)| *client).collect::<Vec<_>>() {
            acts.push(self.leaves(client, false));
            self.lets_in();
            acts.extend(self.next.drain(..).rev());
        }
        let goes_on = |its: &Client| match its.at {
            At::Waits => true,
            At::Talks => self.listener_of(its).drains,
            // Its listener has no say in the first request, and has one in the next ones.
            _ if its.has_asked => self.listener_of(its).drains,
            _ => its.is_to_ask_first(),
        };
        let at_once = finale == Finale::Hard;
        let some_go_on = !at_once && self.clients.values().any(goes_on);
        acts.push(Act::Stops {
            at_once,
            goes_on: some_go_on,
        });
        if at_once {
            self.clients.clear();
            return;
        }
        let outside = self.outside.iter().filter(|its| !its.is_gone);
        acts.extend(outside.map(|its| Act::IsShutOut(its.number)));
        let over = self.clients.iter().filter(|(_, its)| !goes_on(its));
        let over: Vec<_> = over.map(|(client, _)| *client).collect();
        self.clients.retain(|client, _| !over.contains(client));
        acts.extend(over.into_iter().map(Act::Loses));
        // Who is between two requests counts for no limit until the next one.
        let is_between =
            |its: &&mut Client| its.has_asked && matches!(its.at, At::Rests | At::AsksHalf(_));
        for its in self.clients.values_mut().filter(is_between) {
            its.counted_in.clear();
            its.network_counted_in.clear();
        }
        if finale == Finale::SoftThenHard {
            acts.extend(some_go_on.then_some(Act::Stops {
                at_once: true,
                goes_on: false,
            }));
            self.clients.clear();
        }
    }

    /// What the next client does that a worker which stops still serves. The one before it is
    /// done: what served it is known by now.
    pub fn serves_a_last_one(&mut self, rng: &mut Rng) -> Option<Vec<Act>> {
        if let Some((client, rests)) = self.last.take() {
            let line = self.clients.remove(&client).and_then(|its| its.line);
            self.at_rest
                .extend(line.filter(|line| rests && !line.is_retired));
        }
        let (&client, its) = self.clients.iter().next()?;
        let drains = self.listener_of(its).drains;
        let may_go_on = drains && !its.is_told_to_close;
        // The next request of a client that was between two tells the backend to close, and
        // the first one of a client does not. A session that has no time left closes its own.
        let rests = match its.at {
            At::Waits => may_go_on,
            At::Rests | At::AsksHalf(_) => may_go_on && !its.has_asked,
            At::IsMute | At::Streams | At::Talks => false,
        };
        self.last = Some((client, rests));
        Some(match its.at {
            // Its time may be over by then, with health checks.
            At::Rests | At::AsksHalf(_) if its.has_asked && self.has_checks => {
                Self::last_words(client, its, false).collect()
            }
            At::Rests | At::AsksHalf(_) => self.asks_once(client, rng).collect(),
            // Who could not be told so may ask once more, in the time that is left.
            At::Waits if its.has_head && may_go_on => {
                Self::last_words(client, its, false).collect()
            }
            _ => Self::last_words(client, its, its.at == At::Waits).collect(),
        })
    }

    /// The first request of `client` is also its last one: the worker stops.
    /// The next one of a client that was between two requests is too.
    fn asks_once(&mut self, client: usize, rng: &mut Rng) -> impl Iterator<Item = Act> + use<> {
        let its = &self.clients[&client];
        let act = if let At::AsksHalf(rule) = its.at {
            let gets = self.ask(client, rule);
            Act::AsksTheRest { client, gets }
        } else {
            let rules = its.kept.as_ref().map_or(&self.rules, |kept| &kept.rules);
            let rule = self.wanted(rng, its.front, rules);
            Act::Asks {
                client,
                host: rule.host,
                is_deep: rule.is_deep,
                hold: Hold::Nothing,
                gets: self.ask(client, rule),
            }
        };
        // Behind a page of Sōzu, it is gone already.
        let its = self.clients.get_mut(&client);
        let is_there = its.map(|its| its.at = At::Waits).is_some();
        std::iter::once(act).chain(is_there.then_some(Act::Loses(client)))
    }

    /// The listener that `client` came through.
    fn listener_of(&self, client: &Client) -> Listener {
        match &client.kept {
            Some(kept) => kept.listener,
            None => self.listeners[&client.front],
        }
    }

    fn draw_orders(&mut self, rng: &mut Rng) -> Act {
        // Often enough of what it takes to serve somebody.
        let order = match self.what_is_missing(rng) {
            Some(order) if rng.chance(1, 2) => order,
            _ => self.draw_order(rng),
        };
        // What these do to a session depends on whether it is served.
        let is_about_sessions = matches!(
            order,
            Order::CloseSessions(..) | Order::RemoveBackend(..) | Order::RemoveCluster(_)
        );
        if is_about_sessions && let Some(act) = self.meet_somebody() {
            return act;
        }
        let there: Vec<_> = self.clients.keys().copied().collect();
        let says = self.obey(order);
        if says == Says::MainRefuses && rng.chance(1, 2) {
            return Act::Insists(order);
        }
        let is_lost = |client: &usize| !self.clients.contains_key(client);
        let lost: Vec<_> = there.into_iter().filter(is_lost).map(Act::Loses).collect();
        self.next.extend(lost);
        let listeners = &self.listeners;
        let is_heard = |its: &Outside| listeners.get(&its.front).is_some_and(|its| its.listens);
        for its in self.outside.extract_if(.., |its| !is_heard(its)) {
            self.next
                .extend((!its.is_gone).then_some(Act::IsShutOut(its.number)));
        }
        Act::Orders(order, says)
    }

    /// An order that brings the worker closer to a client that is served.
    fn what_is_missing(&self, rng: &mut Rng) -> Option<Order> {
        let front = rng.below(FRONTS as u64) as usize;
        match self.listeners.get(&front) {
            None => return Some(Order::AddListener(front)),
            Some(its) if !its.listens => return Some(Order::Activate(front)),
            Some(_) => {}
        }
        let cluster = match speaks_http(front) {
            true => self.rules.iter().find(|(rule, _)| rule.front == front),
            false => None,
        };
        let cluster = cluster.map(|(_, cluster)| *cluster);
        let Some(cluster) = cluster.or_else(|| self.lines.get(&front).copied()) else {
            let cluster = self.any_cluster(rng, speaks_http(front));
            return Some(
                match (self.clusters.contains_key(&cluster), speaks_http(front)) {
                    (false, _) => Order::AddCluster(cluster),
                    (true, true) => Order::AddRule(self.any_rule(rng, front), cluster),
                    (true, false) => Order::AddLine(front, cluster),
                },
            );
        };
        match self.clusters.get(&cluster) {
            None => Some(Order::AddCluster(cluster)),
            Some(backends) if backends.is_empty() => Some(Order::AddBackend(
                cluster,
                rng.below(BACKENDS as u64) as usize,
            )),
            Some(_) => None,
        }
    }

    fn any_cluster(&self, rng: &mut Rng, http: bool) -> usize {
        match http {
            true => rng.below(HTTP_CLUSTERS as u64) as usize,
            false => HTTP_CLUSTERS + rng.below((CLUSTERS - HTTP_CLUSTERS) as u64) as usize,
        }
    }

    /// What a client of `front` asks: most often something that `rules` lead somewhere.
    fn wanted(&self, rng: &mut Rng, front: usize, rules: &BTreeMap<Rule, usize>) -> Rule {
        let known: Vec<_> = rules.keys().filter(|rule| rule.front == front).collect();
        match rng.pick(&known) {
            Some(rule) if rng.chance(5, 6) => **rule,
            _ => self.any_rule(rng, front),
        }
    }

    fn any_rule(&self, rng: &mut Rng, front: usize) -> Rule {
        Rule {
            front,
            host: rng.below(HOSTS as u64) as usize,
            is_deep: rng.chance(1, 3),
        }
    }

    fn draw_order(&mut self, rng: &mut Rng) -> Order {
        if self.has_checks && rng.chance(1, 3) {
            let known: Vec<_> = self.clusters.keys().copied().collect();
            let any = rng.below(CLUSTERS as u64) as usize;
            let cluster = rng.pick(&known).copied().unwrap_or(any);
            if rng.chance(1, 4) {
                return Order::RemoveCheck(cluster);
            }
            self.checked += 1;
            return Order::SetCheck(cluster, Check::draw(rng, self.checked));
        }
        let front = rng.below(FRONTS as u64) as usize;
        let http = rng.chance(3, 5);
        let cluster = self.any_cluster(rng, http);
        let backend = rng.below(BACKENDS as u64) as usize;
        let lines = self.clients.values().filter_map(|its| its.line.as_ref());
        let lines: Vec<_> = lines.chain(&self.at_rest).collect();
        let line = rng.pick(&lines).filter(|_| rng.chance(1, 2));
        let (its, at) = line.map_or((cluster, backend), |line| (line.cluster, line.backend));
        let rule = {
            let front = rng.below(HTTP_FRONTS as u64) as usize;
            self.any_rule(rng, front)
        };
        // Most often what is there.
        let known = self.rules.iter().nth(rng.below(4) as usize);
        let (known, its_cluster) = known.map_or((rule, cluster), |(rule, its)| (*rule, *its));
        let line = HTTP_FRONTS + rng.below((FRONTS - HTTP_FRONTS) as u64) as usize;
        let of_tcp = self.any_cluster(rng, false);
        let of_http = self.any_cluster(rng, true);
        match rng.below(40) {
            0..3 => Order::AddListener(front),
            3 => Order::RemoveListener(front),
            4..7 => Order::Activate(front),
            7 => Order::Deactivate(front),
            8 | 9 => {
                self.patches += 1;
                Order::Patch(front, self.patches)
            }
            10..13 => Order::AddCluster(cluster),
            13 => Order::RemoveCluster(its),
            14..18 => Order::AddRule(rule, of_http),
            18 | 19 => Order::RemoveRule(known, its_cluster),
            20 => Order::RemoveRule(rule, of_http),
            21 => Order::MoveRule(known, its_cluster, of_http),
            22..24 => Order::AddLine(line, of_tcp),
            24 => Order::RemoveLine(line, self.lines.get(&line).copied().unwrap_or(of_tcp)),
            25..29 => Order::AddBackend(cluster, backend),
            29 | 30 => Order::RemoveBackend(its, at),
            31 | 32 if self.proxied => Order::LimitSources(rng.below(3)),
            33 if self.proxied => Order::LimitNetworks(rng.below(4)),
            34 => Order::AskLimitOfSources,
            35 => Order::AskLimitOfNetworks,
            36 => Order::LimitAttempts(1 + rng.below(5) as u32),
            _ => Order::CloseSessions(its, rng.chance(1, 2).then_some(at)),
        }
    }

    /// Do what `order` says, and say what comes of it.
    fn obey(&mut self, order: Order) -> Says {
        match order {
            Order::AddListener(front) => {
                if self.listeners.contains_key(&front) {
                    return Says::MainRefuses;
                }
                let listener = Listener {
                    listens: false,
                    drains: speaks_http(front),
                };
                self.listeners.insert(front, listener);
            }
            Order::RemoveListener(front) => {
                let Some(listener) = self.listeners.remove(&front) else {
                    return Says::MainRefuses;
                };
                for client in self.clients.values_mut().filter(|its| its.front == front) {
                    client.kept.get_or_insert_with(|| Kept {
                        rules: self.rules.clone(),
                        listener,
                    });
                }
            }
            Order::Activate(front) | Order::Deactivate(front) => {
                let Some(listener) = self.listeners.get_mut(&front) else {
                    return Says::MainRefuses;
                };
                let listens = matches!(order, Order::Activate(_));
                if !listens && !listener.listens {
                    return Says::WorkerRefuses;
                }
                listener.listens = listens;
            }
            Order::Patch(front, number) => {
                let Some(listener) = self.listeners.get_mut(&front) else {
                    return Says::MainRefuses;
                };
                listener.drains = number % 2 == 1;
            }
            // It comes without a check, whatever it had.
            Order::AddCluster(cluster) => {
                self.clusters.entry(cluster).or_default();
                self.remove_check(cluster);
            }
            Order::RemoveCluster(cluster) => {
                if self.clusters.remove(&cluster).is_none() {
                    return Says::MainRefuses;
                }
                self.rules.retain(|_, its| *its != cluster);
                self.lines.retain(|_, its| *its != cluster);
                self.remove_check(cluster);
                self.retire(|line| line.cluster == cluster);
            }
            Order::SetCheck(cluster, check) => {
                if !self.clusters.contains_key(&cluster) {
                    return Says::MainRefuses;
                }
                self.checks.insert(cluster, check);
                self.found_well.remove(&cluster);
            }
            Order::RemoveCheck(cluster) => {
                if !self.clusters.contains_key(&cluster) {
                    return Says::MainRefuses;
                }
                self.remove_check(cluster);
            }
            Order::AddRule(rule, cluster) => {
                if self.rules.contains_key(&rule) {
                    return Says::MainRefuses;
                }
                if !self.listeners.contains_key(&rule.front) {
                    return Says::WorkerRefuses;
                }
                self.rules.insert(rule, cluster);
            }
            // What a listener that was removed leaves behind can go or move as well.
            Order::RemoveRule(rule, cluster) => {
                if self.rules.get(&rule) != Some(&cluster) {
                    return Says::MainRefuses;
                }
                self.rules.remove(&rule);
            }
            Order::MoveRule(rule, from, to) => {
                // It may be given twice.
                let its = self.rules.get(&rule).copied();
                if its != Some(from) && its != Some(to) {
                    return Says::MainRefuses;
                }
                self.rules.insert(rule, to);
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
                let Some(backends) = self.clusters.get_mut(&cluster) else {
                    return Says::MainRefuses;
                };
                backends.insert(backend);
            }
            Order::RemoveBackend(cluster, backend) => {
                let backends = self.clusters.get_mut(&cluster);
                if !backends.is_some_and(|backends| backends.remove(&backend)) {
                    return Says::MainRefuses;
                }
                self.out.remove(&(cluster, backend));
                self.retire(|line| line.leads_to() == (cluster, backend));
            }
            // Who was counted stays counted.
            Order::LimitSources(most) => self.most_per_source = most,
            Order::LimitNetworks(most) => self.most_per_network = most,
            Order::AskLimitOfSources => return Says::Limit(self.most_per_source),
            Order::AskLimitOfNetworks => return Says::Limit(self.most_per_network),
            Order::LimitAttempts(_) => {}
            Order::CloseSessions(cluster, backend) => {
                let is_one =
                    |(its, at)| its == cluster && backend.is_none_or(|backend| backend == at);
                // Nobody has these, and nobody counts them.
                self.at_rest.retain(|line| !is_one(line.leads_to()));
                let (mut closed, mut draining) = (0, 0);
                self.clients.retain(|_, client| {
                    let line = client.line.as_ref().map(Line::leads_to);
                    if !line.or(client.answered_by).is_some_and(is_one) {
                        return true;
                    }
                    client.is_told_to_close = client.at == At::Waits;
                    match client.is_told_to_close {
                        true => draining += 1,
                        false => closed += 1,
                    }
                    client.is_told_to_close
                });
                return Says::Closed { closed, draining };
            }
        }
        Says::Yes
    }

    /// Without a check, every backend is well.
    fn remove_check(&mut self, cluster: usize) {
        let had_one = self.checks.remove(&cluster).is_some();
        self.out.retain(|(its, _)| *its != cluster);
        match self.clusters.get(&cluster) {
            // Nobody counts them again.
            Some(backends) if had_one && !backends.is_empty() => {
                self.found_well.insert(cluster, backends.len());
            }
            Some(_) => {}
            None => {
                self.found_well.remove(&cluster);
            }
        }
    }

    /// What the checks have yet to say of the backends.
    fn due(&self) -> BTreeSet<Verdict> {
        let checked = self.checks.iter().flat_map(|(&cluster, check)| {
            let backends = self.clusters[&cluster].iter();
            backends.map(move |&backend| Verdict {
                cluster,
                backend,
                is_up: check.passes(self.moods[backend]),
            })
        });
        let is_known = |its: &Verdict| its.is_up != self.out.contains(&(its.cluster, its.backend));
        checked.filter(|its| !is_known(its)).collect()
    }

    /// The worker learns how the backends are, once the rest of what comes of an act came.
    fn learns(&mut self) {
        let verdicts = self.due();
        if verdicts.is_empty() {
            return;
        }
        for its in &verdicts {
            let place = (its.cluster, its.backend);
            match its.is_up {
                true => self.out.remove(&place),
                false => self.out.insert(place),
            };
        }
        let checks = verdicts.iter().map(|its| &self.checks[&its.cluster]);
        let within = checks.map(Check::patience).max().unwrap_or(Duration::ZERO);
        self.next.insert(0, Act::Learns { verdicts, within });
    }

    /// A backend falls ill or recovers.
    fn draw_turn(&mut self, rng: &mut Rng) -> Act {
        let backend = rng.below(BACKENDS as u64) as usize;
        let mood = Mood::draw(rng);
        let before = std::mem::replace(&mut self.moods[backend], mood);
        let due = self.due();
        // One probe must not be enough to know: the next act comes before the second one.
        let takes_time = |its: &Verdict| {
            let check = &self.checks[&its.cluster];
            2 <= if its.is_up { check.rises } else { check.falls }
        };
        let one = due.iter().nth(rng.below(4) as usize).copied();
        if let Some(Verdict {
            cluster, backend, ..
        }) = one
            && due.iter().all(takes_time)
            && rng.chance(1, 2)
        {
            // The worker does not have the time to learn that.
            let mut clients = self.clients.values();
            let streams = clients.any(|its| its.at == At::Streams);
            let order = match rng.below(4) {
                0 => Some(Order::RemoveCheck(cluster)),
                // What becomes of a session depends on whether it is served.
                1 if !streams => Some(Order::RemoveBackend(cluster, backend)),
                2 => Some(Order::AddCluster(cluster)),
                _ => None,
            };
            let act = match order {
                Some(order) => Act::Orders(order, self.obey(order)),
                None => {
                    self.moods[backend] = before;
                    Act::Turns(backend, before)
                }
            };
            self.next
                .extend(self.due().is_empty().then_some(Act::Rests));
            self.next.push(act);
        }
        Act::Turns(backend, mood)
    }

    /// The backends of some connections were removed.
    fn retire(&mut self, is_one: impl Fn(&Line) -> bool) {
        self.at_rest.retain(|line| !is_one(line));
        let lines = self
            .clients
            .values_mut()
            .filter_map(|its| its.line.as_mut());
        for line in lines.filter(|line| is_one(line)) {
            line.is_retired = true;
        }
    }

    /// The answer to `client` is whole. What served it waits for anybody.
    fn gives_back(&mut self, client: usize) {
        let its = self.clients.get_mut(&client).expect("it is there");
        its.at = At::Rests;
        // One whose backend left closes, and nobody is found by it.
        if let Some(line) = its.line.take().filter(|line| !line.is_retired) {
            its.answered_by = Some(line.leads_to());
            self.at_rest.push(line);
        }
    }

    fn draw_arrival(&mut self, rng: &mut Rng) -> Option<Act> {
        let listen = self.listeners.iter().filter(|(_, its)| its.listens);
        let listen: Vec<_> = listen.map(|(front, _)| *front).collect();
        let mut front = match rng.pick(&listen) {
            Some(front) if rng.chance(15, 16) => *front,
            _ => rng.below(FRONTS as u64) as usize,
        };
        if self
            .outside
            .iter()
            .any(|its| speaks_http(its.front) == speaks_http(front))
        {
            // Only another kind may wait there too.
            front = (front + HTTP_FRONTS) % FRONTS;
        }
        if !self.listeners.get(&front).is_some_and(|its| its.listens) {
            return Some(Act::KnocksInVain(front));
        }
        if self.clients.len() + self.outside.len() >= MOST_CLIENTS {
            return None;
        }
        let source = Source {
            network: rng.below(2) as u8,
            host: 1 + rng.below(2) as u8,
        };
        let number = self.came;
        if self.is_shut {
            // Two that come in at once must not be in the way of each other.
            let is_alone = self.room.is_some_and(|room| room.is_of_buffers);
            let mut others = self.outside.iter();
            if others.any(|its| is_alone || speaks_http(its.front) == speaks_http(front)) {
                return None;
            }
            let rule = self.wanted(rng, front, &self.rules);
            let asks = !speaks_http(front) || rng.chance(2, 3);
            self.came += 1;
            self.outside.push(Outside {
                number,
                front,
                source,
                rule,
                asks,
                is_gone: false,
            });
            return Some(Act::WaitsOutside {
                client: number,
                front,
                source,
                rule,
                asks,
            });
        }
        self.came += 1;
        if self.is_full() && !self.evicts_somebody() {
            self.is_shut = true;
            return Some(Act::IsRefused(number, front, source));
        }
        let is_mute = self.proxied && rng.chance(1, 3);
        if speaks_http(front) {
            let at = if self.proxied { At::IsMute } else { At::Rests };
            self.enters(number, front, source, at, false);
            if self.proxied && !is_mute {
                assert!(self.presents(number), "it was let in with its buffers");
            }
            return Some(Act::Arrives {
                client: number,
                front,
                source,
                is_mute,
            });
        }
        Some(Act::Calls(
            number,
            front,
            source,
            self.calls(number, front, source),
        ))
    }

    fn enters(&mut self, number: usize, front: usize, source: Source, at: At, has_spoken: bool) {
        let client = Client {
            front,
            source,
            at,
            counted_in: BTreeSet::new(),
            network_counted_in: BTreeSet::new(),
            line: None,
            answered_by: None,
            asks: None,
            kept: None,
            is_told_to_close: false,
            has_head: false,
            has_spoken,
            has_asked: false,
            acted: self.now,
        };
        self.clients.insert(number, client);
    }

    /// Somebody speaks TCP. A worker says nothing itself there: where it writes a page of
    /// HTTP, it closes.
    fn calls(&mut self, number: usize, front: usize, source: Source) -> Gets {
        let Some(cluster) = self.lines.get(&front).copied() else {
            return Gets::Close;
        };
        self.enters(number, front, source, At::Talks, true);
        match self.reach(number, cluster) {
            Gets::Page(_) => Gets::Close,
            gets => gets,
        }
    }

    /// It has no room for one more.
    fn is_full(&self) -> bool {
        self.room.is_some_and(|room| self.held(room) >= room.most)
    }

    /// How many clients take room. One that did not say where it comes from has no buffer.
    fn held(&self, room: Room) -> usize {
        match room.is_of_buffers {
            true => self.count() - self.count_the_mute(),
            false => self.count(),
        }
    }

    /// The worker makes room: it closes the connection of who says nothing for the longest
    /// time, or else, if it may, of who rests for the longest time.
    fn evicts_somebody(&mut self) -> bool {
        let Some(room) = self.room else { return false };
        let clients = self.clients.iter();
        let clients = clients.filter(|(_, its)| !room.is_of_buffers || its.at != At::IsMute);
        let clients = clients.filter(|(_, its)| room.evicts || !its.has_spoken);
        let victim = clients.min_by_key(|(_, its)| (its.has_spoken, its.acted));
        let Some((&victim, _)) = victim else {
            return false;
        };
        self.clients.remove(&victim);
        self.next.insert(0, Act::Loses(victim));
        true
    }

    /// The worker makes room for a mute client that does something, before it knows what. One
    /// that would speak HTTP/2 needs three buffers, where the others have two.
    fn makes_buffers(&mut self) {
        if let Some(room) = self.room.filter(|room| room.is_of_buffers) {
            while 2 * (room.most - self.held(room)) < 3 && self.evicts_somebody() {}
        }
    }

    /// `client` says where it comes from, and gets its buffers, or not.
    fn presents(&mut self, client: usize) -> bool {
        self.makes_buffers();
        if self.room.is_some_and(|room| room.is_of_buffers) && self.is_full() {
            self.clients.remove(&client);
            return false;
        }
        let its = self.clients.get_mut(&client).expect("it holds nothing yet");
        (its.at, its.has_spoken) = (At::Rests, true);
        true
    }

    /// The worker accepts again once it has some room, and serves who waits.
    fn lets_in(&mut self) {
        let somebody_left = self.count() < self.counted;
        self.counted = self.count();
        let Some(room) = self.room.filter(|_| self.is_shut) else {
            return;
        };
        let few = match room.is_of_buffers {
            true => room.most,
            false => (room.most * 9 / 10).max(1),
        };
        if self.held(room) >= few {
            // Who had no buffer gives none back. The worker accepts one client all the same,
            // and refuses it.
            if room.is_of_buffers && somebody_left {
                self.is_shut = !self.outside.is_empty();
                let refused = self.outside.pop().filter(|its| !its.is_gone);
                let refused = refused.map(|its| Act::IsShutOut(its.number));
                self.next.splice(0..0, refused);
            }
            return;
        }
        self.is_shut = false;
        for its in std::mem::take(&mut self.outside) {
            if its.is_gone {
                continue;
            }
            let (client, front) = (its.number, its.front);
            if !its.asks {
                self.enters(client, front, its.source, At::Rests, self.proxied);
                continue;
            }
            let gets = match speaks_http(front) {
                true => {
                    self.enters(client, front, its.source, At::Rests, true);
                    self.ask(client, its.rule)
                }
                false => self.calls(client, front, its.source),
            };
            // Behind all that comes of the act that made room.
            self.next.insert(0, Act::ComesIn { client, gets });
        }
        self.counted = self.count();
    }

    fn draw_of_a_client(&mut self, rng: &mut Rng) -> Option<Act> {
        // Whether the worker still does what a client asked before it left depends on who is
        // faster.
        let mut outside = self.outside.iter_mut();
        let silent = outside.find(|its| !its.asks && !its.is_gone);
        if let Some(its) = silent.filter(|_| rng.chance(1, 4)) {
            its.is_gone = true;
            return Some(Act::Leaves {
                client: its.number,
                resets: true,
            });
        }
        let there: Vec<_> = self.clients.keys().copied().collect();
        let client = *rng.pick(&there)?;
        let evicts = self.room.is_some_and(|room| room.evicts);
        let its = self.clients.get_mut(&client).expect("one of them");
        its.acted = self.now;
        its.has_spoken = true;
        let resets = rng.chance(1, 2);
        let its = &self.clients[&client];
        let rules = its.kept.as_ref().map_or(&self.rules, |kept| &kept.rules);
        let rule = self.wanted(rng, its.front, rules);
        let Rule { host, is_deep, .. } = rule;
        let its = self.clients.get_mut(&client).expect("it is there");
        Some(match &its.at {
            At::IsMute => {
                if rng.chance(1, 4) {
                    self.makes_buffers();
                    return Some(self.leaves(client, resets));
                }
                if !self.presents(client) {
                    self.next.insert(0, Act::Loses(client));
                }
                Act::Speaks(client)
            }
            At::Rests => match rng.below(10) {
                0 => {
                    its.at = At::AsksHalf(rule);
                    Act::AsksHalf {
                        client,
                        host,
                        is_deep,
                    }
                }
                1 | 2 => self.leaves(client, resets),
                // What the worker wrote may wait in the network, and then nobody knows who
                // rested for the longest time.
                3 if !evicts => Act::Streams {
                    client,
                    host,
                    is_deep,
                    gets: match self.ask(client, rule) {
                        gets @ (Gets::Page(_) | Gets::Close) => gets,
                        gets => {
                            let its = self.clients.get_mut(&client).expect("it is there");
                            its.at = At::Streams;
                            gets
                        }
                    },
                },
                number => {
                    let hold = match number {
                        4 | 5 => Hold::Everything,
                        6 => Hold::TheRest,
                        _ => Hold::Nothing,
                    };
                    let gets = self.ask(client, rule);
                    // One that gets a page is gone.
                    if hold != Hold::Nothing
                        && let Some(its) = self.clients.get_mut(&client)
                    {
                        its.at = At::Waits;
                        its.has_head = hold == Hold::TheRest;
                    }
                    Act::Asks {
                        client,
                        host,
                        is_deep,
                        hold,
                        gets,
                    }
                }
            },
            At::AsksHalf(rule) => {
                let rule = *rule;
                if rng.chance(1, 4) {
                    return Some(self.leaves(client, resets));
                }
                its.at = At::Rests;
                let gets = self.ask(client, rule);
                Act::AsksTheRest { client, gets }
            }
            At::Waits => {
                if rng.chance(1, 5) {
                    return Some(self.leaves(client, true));
                }
                let is_last = its.is_told_to_close;
                match is_last {
                    true => drop(self.clients.remove(&client)),
                    false => self.gives_back(client),
                }
                Act::GetsTheRest { client, is_last }
            }
            At::Streams => {
                self.gives_back(client);
                Act::Meets(client)
            }
            At::Talks => {
                if rng.chance(1, 3) {
                    return Some(self.leaves(client, resets));
                }
                Act::Talks(client)
            }
        })
    }

    /// `client` leaves, and the worker sees it.
    fn leaves(&mut self, client: usize, resets: bool) -> Act {
        self.clients.remove(&client);
        Act::Leaves { client, resets }
    }

    /// Have a client that streams get everything.
    fn meet_somebody(&mut self) -> Option<Act> {
        let mut clients = self.clients.iter();
        let (&client, _) = clients.find(|(_, its)| its.at == At::Streams)?;
        self.gives_back(client);
        Some(Act::Meets(client))
    }

    /// What `client` gets for a request to what `rule` says.
    fn ask(&mut self, client: usize, rule: Rule) -> Gets {
        let its = self.clients.get_mut(&client).expect("it is there");
        its.has_asked = true;
        let its = &self.clients[&client];
        let rules = its.kept.as_ref().map_or(&self.rules, |kept| &kept.rules);
        let shallow = Rule {
            is_deep: false,
            ..rule
        };
        let deep = rule.is_deep.then(|| rules.get(&rule)).flatten();
        match deep.or_else(|| rules.get(&shallow)).copied() {
            Some(cluster) => self.reach(client, cluster),
            None => {
                self.clients.remove(&client);
                Gets::Page(404)
            }
        }
    }

    /// What `client` gets from `cluster`.
    fn reach(&mut self, client: usize, cluster: usize) -> Gets {
        let its = &self.clients[&client];
        // Who is counted already may go on.
        let is_over = |most: u64,
                       counted_in: fn(&Client) -> &BTreeSet<usize>,
                       is_one: &dyn Fn(Source) -> bool| {
            let others = self.clients.values();
            let others = others.filter(|other| counted_in(other).contains(&cluster));
            let count = others.filter(|other| is_one(other.source)).count() as u64;
            most > 0 && count >= most && !counted_in(its).contains(&cluster)
        };
        let of_source = |source| source == its.source;
        let of_network = |source: Source| source.network == its.source.network;
        if is_over(self.most_per_source, |its| &its.counted_in, &of_source)
            || is_over(
                self.most_per_network,
                |its| &its.network_counted_in,
                &of_network,
            )
        {
            self.clients.remove(&client);
            return Gets::Page(429);
        }
        let mut backends = self.clusters.get(&cluster).cloned().unwrap_or_default();
        let is_well = |backend: &usize| !self.out.contains(&(cluster, *backend));
        if backends.iter().any(is_well) || fails_closed(cluster) {
            backends.retain(is_well);
        }
        if backends.is_empty() {
            self.clients.remove(&client);
            return Gets::Page(503);
        }
        let its = self.clients.get_mut(&client).expect("it is there");
        its.counted_in.insert(cluster);
        if self.most_per_network > 0 {
            its.network_counted_in.insert(cluster);
        }
        its.asks = Some(cluster);
        let over = |backend| {
            let lines = self.at_rest.iter().rev();
            let lines = lines.filter(|line| line.leads_to() == (cluster, backend));
            lines.map(|line| line.opened_by).collect()
        };
        Gets::From(backends.into_iter().map(|its| (its, over(its))).collect())
    }

    /// The connection at rest that serves first.
    fn last_at_rest(&self, cluster: usize, backend: usize) -> Option<usize> {
        let mut lines = self.at_rest.iter();
        lines.rposition(|line| line.leads_to() == (cluster, backend))
    }

    /// The last request of `client` came to `backend`, over the connection that this exchange
    /// opened.
    pub fn is_served_by(&mut self, client: usize, backend: usize, opened_by: Exchange) {
        // It left already where the last acts are known at once.
        let Some(asks) = self.clients.get(&client).map(|its| its.asks) else {
            return;
        };
        let line = Line {
            cluster: asks.expect("it asked"),
            backend,
            opened_by,
            is_retired: false,
        };
        if let Some(last) = self.last_at_rest(line.cluster, backend) {
            match self.at_rest[last].opened_by == opened_by {
                true => drop(self.at_rest.remove(last)),
                // The worker was short of connections: it closed this one, and before that
                // those which rested for longer.
                false => drop(self.at_rest.drain(..=last)),
            }
        }
        let its = self.clients.get_mut(&client).expect("it is there");
        let is_answered = its.at == At::Rests;
        its.line = Some(line);
        if is_answered {
            self.gives_back(client);
        }
    }

    /// How many connections the worker has to the backends.
    pub fn lines(&self) -> RangeInclusive<usize> {
        let clients = self.clients.values();
        let serve = clients.filter(|its| its.line.is_some()).count();
        let all = serve + self.at_rest.len();
        match self.is_short_of_connections {
            true => serve..=all,
            false => all..=all,
        }
    }
}
