//! The main process and the peers of a worker that is told to change.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{Ipv4Addr, SocketAddr},
    pin::pin,
    time::Duration,
};

use futures::{
    FutureExt, StreamExt,
    future::{self, Either},
    select_biased,
    stream::FuturesUnordered,
};
use moonpool_core::{LocalNetworkProvider, LocalProviders, LocalTcpListener, LocalTimeProvider};
use sozu_command_lib::{
    proto::command::{
        EventKind, HardStop, QueryClustersHashes, ResponseStatus, SoftStop, Status, WorkerResponse,
        request::RequestType, response_content::ContentType,
    },
    state::ConfigState,
};
use sozu_lib::metrics::names;
use sozu_sim::{
    http1::Kind,
    opening::{PROXY, proxy_header},
    peer::{
        Part,
        http1::{Reader, head},
    },
};

use super::{
    Counters, Ear, Listener, Mouth, Shared, Side, Stream, Tally, Worker, World,
    http::words,
    metrics,
    probes::{Probes, number},
    speech, wire,
};
use crate::{
    changes::{
        Act, BACKENDS, Changes, Finale, Gets, Hold, Model, Order, Says, Source, Verdict,
        speaks_http,
    },
    orders,
    scenario::{Pace, Scenario},
};

/// How many bytes an answer has.
const SHORT: usize = 700;

/// How many the answer has that others act beside: more than what waits in the sockets and in
/// the buffers of the worker, on Moonpool.
const LONG: usize = 300_000;

/// How long nobody does anything: longer than two probes are apart.
const A_REST: Duration = Duration::from_secs(4);

/// A client and the number of its request.
type Exchange = (usize, usize);

/// Why a run cannot go on.
type Failure = String;

/// The backends, and what they tell to each other and to the clients.
#[derive(Default)]
struct Backends {
    /// Where each request came, and whether it is the first one of its connection.
    came: Shared<BTreeMap<Exchange, (usize, bool)>>,
    /// Who may have the rest of its answer.
    released: Shared<BTreeSet<Exchange>>,
    is_over: Shared<bool>,
    /// The worker is told to stop at once in the end. It closes nothing then: the end of its
    /// process does, and on mio it is a thread of this one. So nobody says how a connection
    /// ends.
    is_cut: bool,
    /// Clusters check them.
    are_checked: bool,
    probes: Probes,
}

/// A client.
struct Guest<'a, P: LocalProviders> {
    who: String,
    number: usize,
    front: usize,
    source: Source,
    ear: Ear<'a, P>,
    mouth: Mouth<P>,
    reader: Reader,
    /// How many requests it began.
    asked: usize,
    /// The end of a head.
    rest: Vec<u8>,
    /// How many bytes the answer to the last one has.
    size: usize,
    body: Tally,
}

/// Everybody.
struct Stage<'a, P: LocalProviders, W> {
    world: &'a World<P>,
    scenario: &'a Scenario,
    changes: &'a Changes,
    backends: &'a Backends,
    worker: Option<W>,
    /// What the main process holds.
    state: ConfigState,
    guests: BTreeMap<usize, Guest<'a, P>>,
    /// The clusters where a backend came back while another one went. Whether nobody was
    /// left in between depends on which probe ended first.
    crossed: BTreeSet<usize>,
}

/// Play `changes`, and give the last counters of the worker.
pub async fn play<P: LocalProviders, W: Worker>(
    world: &World<P>,
    scenario: &Scenario,
    changes: &Changes,
    listeners: &[Listener<P>; BACKENDS],
    start: impl FnOnce() -> W,
) -> Counters {
    let (known, model, _) = changes.begin(scenario.seed);
    let backends = Backends {
        is_cut: matches!(changes.finale, Finale::SoftThenHard | Finale::Hard),
        are_checked: changes.checks,
        probes: Probes::new(model.moods()),
        ..Backends::default()
    };
    for order in known {
        backends.probes.expects(order);
        backends.probes.follow(world, order);
    }
    let mut stage = Stage {
        world,
        scenario,
        changes,
        backends: &backends,
        worker: None,
        state: orders::state(scenario, &world.places, false),
        guests: BTreeMap::new(),
        crossed: BTreeSet::new(),
    };
    let acts = async {
        if changes.checks {
            // Its first probes leave at once.
            backends.probes.is_ready().await;
        }
        stage.worker = Some(start());
        let counters = stage.follow().await;
        backends.is_over.change(|its| *its = true);
        backends.probes.end();
        counters
    };
    let numbered = listeners.iter().enumerate();
    let serve = numbered.map(|(number, its)| backends.serve(world, number, its));
    let beside = (0..BACKENDS).filter(|_| changes.checks);
    let beside = beside.map(|number| backends.probes.serve(world, number));
    let serve = future::join(future::join_all(serve), future::join_all(beside));
    let (counters, _) = future::join(acts, serve).await;
    counters.unwrap_or_else(|failure| {
        world.log.fail(failure);
        Counters::default()
    })
}

impl<'a, P: LocalProviders, W: Worker> Stage<'a, P, W> {
    async fn follow(mut self) -> Result<Counters, Failure> {
        let (_, mut model, mut rng) = self.changes.begin(self.scenario.seed);
        self.is_as_told().await?;
        for number in 0..self.changes.acts {
            let act = model.draw(&mut rng);
            self.act(number, act, &mut model).await?;
            // To ask is to wake the worker: what has to come of the act has to come first.
            if model.is_over() {
                self.settles(&model).await?;
                self.learns(BTreeSet::new(), Duration::ZERO).await?;
            }
        }
        let finale = self.changes.finale;
        let mut numbers = self.changes.acts..;
        for act in model.rest() {
            let number = numbers.next().expect("no end");
            self.act(number, act, &mut model).await?;
        }
        // A worker that is told to stop has to know who is there.
        self.settles(&model).await?;
        for act in model.end(finale) {
            let number = numbers.next().expect("no end");
            self.act(number, act, &mut model).await?;
        }
        if matches!(finale, Finale::Quiet) {
            self.are_well(&model).await?;
        }
        let worker = self.worker.take().expect("it runs");
        match finale {
            Finale::Quiet => {
                let stops = super::stop(self.world, worker);
                let mut counters = self.in_time(stops).await?;
                // How many probes there were depends on how long it took.
                let of_probes = [
                    names::health_check::SUCCESS,
                    names::health_check::FAILURE,
                    names::health_check::HEALTHY_BACKENDS,
                ];
                counters.retain(|name, _| !of_probes.iter().any(|its| name.ends_with(its)));
                for cluster in &self.crossed {
                    for of_who_is_left in [
                        names::backend::AVAILABLE,
                        names::cluster::AVAILABLE_RECOVERED,
                        names::cluster::NO_AVAILABLE_BACKENDS,
                    ] {
                        counters.remove(&format!("cluster-{cluster} {of_who_is_left}"));
                    }
                }
                // The requests that the worker writes hold addresses, which have no length.
                counters.retain(|name, _| !name.ends_with(" bytes_out"));
                counters.remove("back_bytes_out");
                Ok(counters)
            }
            // Nobody answers for a worker that stopped.
            Finale::Soft | Finale::SoftThenHard | Finale::Hard => {
                self.in_time(worker.gone()).await?;
                Ok(Counters::default())
            }
        }
    }

    /// The gauges have to say what the checks found. The one of the probes says it once the
    /// next one ended.
    async fn are_well(&mut self, model: &Model) -> Result<(), Failure> {
        let time = self.world.providers.time().clone();
        let since = time.now();
        loop {
            let counters = super::metrics(self.worker.as_mut().expect("it runs")).await;
            let mut late = None;
            for (cluster, [total, well, found_well]) in model.health() {
                let gauge = |what| counters.get(&format!("cluster-{cluster} {what}")).copied();
                let served = [
                    names::cluster::TOTAL_BACKENDS,
                    names::cluster::AVAILABLE_BACKENDS,
                ];
                let found = served.map(gauge);
                if total > 0 && found != [Some(total), Some(well)] {
                    return Err(format!(
                        "{well} of the {total} backends of cluster {cluster} are well, not {found:?}"
                    ));
                }
                // Without a verdict yet, nothing says how many are well.
                let found = gauge(names::health_check::HEALTHY_BACKENDS).unwrap_or(found_well);
                if total > 0 && found != found_well {
                    late = Some(format!(
                        "{found} of cluster {cluster} were found well, not {found_well}"
                    ));
                }
            }
            match late {
                None => return Ok(()),
                Some(late) if time.now() - since > A_REST => return Err(late),
                Some(_) => self.world.sleep(Duration::from_millis(100)).await,
            }
        }
    }

    async fn in_time<T>(&self, future: impl Future<Output = T>) -> Result<T, Failure> {
        let time = self.world.providers.time();
        let done = time.timeout(self.world.patience, future).await;
        done.map_err(|_| "somebody is stuck".to_owned())
    }

    async fn act(&mut self, number: usize, act: Act, model: &mut Model) -> Result<(), Failure> {
        let what = format!("{number}: {act:?}");
        self.world.say("the acts", &what);
        let time = self.world.providers.time().clone();
        // A long answer takes its time.
        let patience = match act {
            Act::Meets(_) => 10 * self.world.patience,
            Act::Learns { within, .. } => within + self.world.patience,
            Act::Rests => A_REST + self.world.patience,
            _ => self.world.patience,
        };
        let done = time.timeout(patience, self.play(act, model)).await;
        let done = done.unwrap_or_else(|_| Err("somebody is stuck".to_owned()));
        done.map_err(|why| format!("{why}, at {what}"))
    }

    async fn play(&mut self, act: Act, model: &mut Model) -> Result<(), Failure> {
        match act {
            Act::Orders(order, says) => self.order(order, says).await,
            Act::Insists(order) => {
                let answer = self.ask(self.request(order)).await;
                self.world
                    .say("the worker", format!("{:?}", answer.status()));
                self.is_as_told().await
            }
            Act::Turns(backend, mood) => {
                self.backends.probes.turns(self.world, backend, mood).await;
                Ok(())
            }
            Act::Learns { verdicts, within } => self.learns(verdicts, within).await,
            Act::Rests => {
                self.world.sleep(A_REST).await;
                self.learns(BTreeSet::new(), Duration::ZERO).await
            }
            Act::KnocksInVain(front) => match self.connect(front).await {
                Ok(_) => Err("somebody listens".to_owned()),
                Err(why) => {
                    self.world.say("nobody", why);
                    Ok(())
                }
            },
            Act::Arrives {
                client,
                front,
                source,
                is_mute,
            } => {
                self.connects(client, front, source).await?;
                match is_mute {
                    true => Ok(()),
                    false => self.presents(client).await,
                }
            }
            Act::Speaks(client) => self.presents(client).await,
            Act::IsRefused(client, front, source) => {
                self.connects(client, front, source).await?;
                self.is_turned_away(client).await
            }
            Act::WaitsOutside {
                client,
                front,
                source,
                rule,
                asks,
            } => {
                self.connects(client, front, source).await?;
                self.presents(client).await?;
                let time = self.world.providers.time().clone();
                let guest = self.guest(client);
                if !asks {
                } else if speaks_http(front) {
                    guest
                        .asks(rule.host, rule.is_deep, Hold::Nothing, SHORT)
                        .await?;
                    guest.asks_the_rest().await?;
                } else {
                    guest.calls().await?;
                }
                // Moonpool forgets a client that leaves before it reaches the queue of the
                // listener, and nothing says that this one did.
                let heard = time.timeout(Duration::from_millis(10), guest.hears()).await;
                heard.map_or(Ok(()), |heard| Err(format!("{heard:?} comes")))
            }
            Act::ComesIn { client, gets } => {
                if gets == Gets::Close {
                    return self.is_cut_off(client).await;
                }
                self.gets(client, gets, model).await?;
                match self.guests.get_mut(&client) {
                    Some(guest) if speaks_http(guest.front) => guest.hears_everything().await,
                    Some(guest) => guest.hears_a_line().await,
                    None => Ok(()),
                }
            }
            Act::IsShutOut(client) => self.is_cut_off(client).await,
            Act::Calls(client, front, source, gets) => {
                self.connects(client, front, source).await?;
                if gets == Gets::Close {
                    return self.is_turned_away(client).await;
                }
                self.presents(client).await?;
                self.guest(client).calls().await?;
                self.is_served(client, gets, model).await?;
                self.guest(client).hears_a_line().await
            }
            Act::Talks(client) => {
                self.guest(client).calls().await?;
                self.guest(client).hears_a_line().await
            }
            Act::Asks {
                client,
                host,
                is_deep,
                hold,
                gets,
            } => {
                self.guest(client).asks(host, is_deep, hold, SHORT).await?;
                self.guest(client).asks_the_rest().await?;
                self.gets(client, gets, model).await?;
                match hold {
                    _ if !self.guests.contains_key(&client) => Ok(()),
                    Hold::Nothing => self.guest(client).hears_everything().await,
                    Hold::Everything => Ok(()),
                    Hold::TheRest => self.guest(client).hears_until(SHORT / 2).await,
                }
            }
            Act::AsksHalf {
                client,
                host,
                is_deep,
            } => {
                let read = self.counts(names::backend::BYTES_IN).await;
                let guest = self.guest(client);
                let size = guest.asks(host, is_deep, Hold::Nothing, SHORT).await?;
                // Nothing else says that the worker has it.
                while self.counts(names::backend::BYTES_IN).await < read + size {
                    self.world.sleep(Duration::from_millis(1)).await;
                }
                Ok(())
            }
            Act::AsksTheRest { client, gets } => {
                self.guest(client).asks_the_rest().await?;
                self.gets(client, gets, model).await?;
                match self.guests.contains_key(&client) {
                    true => self.guest(client).hears_everything().await,
                    false => Ok(()),
                }
            }
            Act::GetsTheRest { client, is_last } => {
                let exchange = (client, self.guest(client).asked - 1);
                let released = &self.backends.released;
                released.change(|its| its.extend([exchange]));
                self.guest(client).hears_everything().await?;
                match is_last {
                    true => self.is_closed(client).await,
                    false => Ok(()),
                }
            }
            Act::Streams {
                client,
                host,
                is_deep,
                gets,
            } => {
                let guest = self.guest(client);
                guest.asks(host, is_deep, Hold::Nothing, LONG).await?;
                guest.asks_the_rest().await?;
                self.gets(client, gets, model).await?;
                match self.guests.contains_key(&client) {
                    true => self.guest(client).hears_until(1).await,
                    false => Ok(()),
                }
            }
            Act::Meets(client) => self.guest(client).hears_everything().await,
            Act::Leaves { client, resets } => {
                let mut guest = self.guests.remove(&client).expect("it is there");
                if resets {
                    wire::reset(guest.ear, guest.mouth);
                    // The worker must hear that before it accepts this client, or before
                    // anything else comes: when another one comes in for it, the count of
                    // the clients does not say so.
                    self.world.sleep(Duration::from_millis(10)).await;
                    return Ok(());
                }
                let ended = guest.mouth.end(self.world).await;
                ended.map_err(|error| format!("cannot end: {:?}", error.kind()))?;
                let end = guest.ear.hear_the_end().await;
                self.world.say(&guest.who, end);
                Ok(())
            }
            Act::Loses(client) => self.is_closed(client).await,
            Act::Stops { at_once, goes_on } => {
                self.backends.probes.stops();
                let order = match at_once {
                    true => RequestType::HardStop(HardStop {}),
                    false => RequestType::SoftStop(SoftStop {}),
                };
                self.worker.as_mut().expect("it runs").tell(order).await;
                if goes_on {
                    // Once it answers this, it knows that it stops.
                    self.ask(RequestType::Status(Status {})).await;
                }
                Ok(())
            }
        }
    }

    fn guest(&mut self, client: usize) -> &mut Guest<'a, P> {
        self.guests.get_mut(&client).expect("it is there")
    }

    fn request(&self, order: Order) -> RequestType {
        let sites = &self.world.places.sites;
        orders::request(order, self.changes, sites, self.scenario.timeouts)
    }

    async fn ask(&mut self, order: RequestType) -> WorkerResponse {
        self.worker.as_mut().expect("it runs").ask(order).await
    }

    /// Do as the main process of Sōzu: the state takes the order first, and takes it back
    /// when the worker does not.
    async fn order(&mut self, order: Order, says: Says) -> Result<(), Failure> {
        let request = self.request(order);
        let undo = self.state.undo_for(&request);
        let heard = match self.state.dispatch(&request.clone().into()) {
            Err(_) => Says::MainRefuses,
            Ok(()) => {
                self.backends.probes.expects(order);
                let answer = self.ask(request).await;
                let content = answer.content.and_then(|its| its.content_type);
                match (ResponseStatus::try_from(answer.status), content) {
                    (Ok(ResponseStatus::Ok), None) => Says::Yes,
                    (Ok(ResponseStatus::Ok), Some(ContentType::ClosedSessions(its))) => {
                        Says::Closed {
                            closed: its.closed,
                            draining: its.draining,
                        }
                    }
                    (Ok(ResponseStatus::Ok), Some(ContentType::MaxConnectionsPerIpLimit(its))) => {
                        Says::Limit(its.limit)
                    }
                    (
                        Ok(ResponseStatus::Ok),
                        Some(ContentType::MaxConnectionsPerSubnetLimit(its)),
                    ) => Says::Limit(its.limit),
                    (Ok(ResponseStatus::Failure), None) => {
                        if let Some(undo) = undo {
                            let undone = self.state.undo(&undo);
                            undone.map_err(|why| format!("cannot take it back: {why}"))?;
                        }
                        self.world.say("the worker", answer.message);
                        Says::WorkerRefuses
                    }
                    _ => return Err("an answer that no order has".to_owned()),
                }
            }
        };
        if heard != says {
            return Err(format!("{heard:?} comes of it"));
        }
        if says == Says::Yes {
            self.backends.probes.follow(self.world, order);
        }
        self.is_as_told().await
    }

    /// The worker has to say these `verdicts` of the backends, and no other.
    async fn learns(
        &mut self,
        mut verdicts: BTreeSet<Verdict>,
        within: Duration,
    ) -> Result<(), Failure> {
        if !self.changes.checks {
            return Ok(());
        }
        let goes = |cluster| {
            verdicts
                .iter()
                .any(|its| !its.is_up && its.cluster == cluster)
        };
        let back = verdicts.iter().filter(|its| its.is_up);
        let crossed = back.map(|its| its.cluster).filter(|&cluster| goes(cluster));
        self.crossed.extend(crossed);
        let since = self.world.providers.time().now();
        loop {
            for event in self.worker.as_mut().expect("it runs").news() {
                let is_up = match event.kind() {
                    EventKind::HealthCheckHealthy => true,
                    EventKind::HealthCheckUnhealthy => false,
                    _ => continue,
                };
                let number = |name: Option<String>| {
                    let name = name?;
                    name.split_once('-')?.1.parse().ok()
                };
                let verdict = number(event.cluster_id).zip(number(event.backend_id));
                let (cluster, backend) = verdict.ok_or("a verdict on nobody")?;
                let verdict = Verdict {
                    cluster,
                    backend,
                    is_up,
                };
                if !verdicts.remove(&verdict) {
                    return Err(format!("the worker says {verdict:?}"));
                }
            }
            let passed = self.world.providers.time().now() - since;
            if verdicts.is_empty() {
                return Ok(());
            }
            if passed > within + self.world.patience {
                return Err(format!("the worker never says {verdicts:?}"));
            }
            self.world.sleep(Duration::from_millis(5)).await;
        }
    }

    /// The worker has to hold what the main process holds.
    async fn is_as_told(&mut self) -> Result<(), Failure> {
        let query = RequestType::QueryClustersHashes(QueryClustersHashes {});
        let answer = self.ask(query).await.content;
        let mine = self.state.hash_state().into_iter();
        let mine = mine.map(|(cluster, hash)| (cluster.to_string(), hash));
        match answer.and_then(|content| content.content_type) {
            Some(ContentType::ClusterHashes(its)) if its.map == mine.collect() => Ok(()),
            _ => Err("the worker holds another state than its main process".to_owned()),
        }
    }

    async fn counts(&mut self, name: &str) -> i64 {
        let counters = metrics(self.worker.as_mut().expect("it runs")).await;
        counters.get(name).copied().unwrap_or(0)
    }

    /// The worker has to serve who is there, and nobody else.
    async fn settles(&mut self, model: &Model) -> Result<(), Failure> {
        let count = |counters: &Counters, name: &str| counters.get(name).copied().unwrap_or(0);
        let wanted = [model.count(), model.count_the_mute(), model.lines()];
        let wanted = wanted.map(|count| count as i64);
        let mut found = [0; 3];
        for _ in 0..1_000 {
            let counters = metrics(self.worker.as_mut().expect("it runs")).await;
            found = [
                names::client::CONNECTIONS,
                names::protocol::PROXY_EXPECT,
                names::backend::CONNECTIONS,
            ]
            .map(|name| count(&counters, name));
            if found == wanted {
                return Ok(());
            }
            self.world.sleep(Duration::from_millis(2)).await;
        }
        Err(format!(
            "the worker counts {found:?} clients, mute ones and connections to backends, not \
             {wanted:?}"
        ))
    }

    async fn connect(&self, front: usize) -> Result<Stream<P>, String> {
        let front = self.world.places.sites.fronts[front].to_string();
        let stream = self.world.providers.network().connect(&front).await;
        stream.map_err(|error| format!("cannot connect: {:?}", error.kind()))
    }

    /// `client` connects, and says nothing.
    async fn connects(
        &mut self,
        client: usize,
        front: usize,
        source: Source,
    ) -> Result<(), Failure> {
        let stream = self.connect(front).await?;
        let (ear, mouth) = wire::open(self.world, Side::Client, stream, Pace::QUICK);
        let guest = Guest {
            who: format!("client {client}"),
            number: client,
            front,
            source,
            ear,
            mouth,
            reader: Reader::new(Kind::Response),
            asked: 0,
            rest: Vec::new(),
            size: 0,
            body: Tally::new(0),
        };
        self.guests.insert(client, guest);
        Ok(())
    }

    /// `client` says where it comes from, if it has to.
    async fn presents(&mut self, client: usize) -> Result<(), Failure> {
        if !self.changes.proxied {
            return Ok(());
        }
        let guest = self.guests.get_mut(&client).expect("it is there");
        let its = Ipv4Addr::new(10, 1, guest.source.network, guest.source.host);
        let its = SocketAddr::new(its.into(), 4_000 + client as u16);
        let front = self.world.places.sites.fronts[guest.front];
        guest.says(&proxy_header(PROXY, its, front, &[])).await
    }

    /// The worker has to close the connection of `client`, who just came.
    async fn is_turned_away(&mut self, client: usize) -> Result<(), Failure> {
        // It may be closed already.
        let _ = self.presents(client).await;
        self.is_cut_off(client).await
    }

    /// The worker has to close the connection of `client`. What it sent may be read or not,
    /// and that makes two kinds of ends.
    async fn is_cut_off(&mut self, client: usize) -> Result<(), Failure> {
        let mut guest = self.guests.remove(&client).expect("it is there");
        let end = guest.ear.hear_the_end().await;
        self.world.say(&guest.who, "a close");
        match end.contains("bytes") {
            true => Err(end),
            false => Ok(()),
        }
    }

    /// The worker has to close the connection of `client`, and to say nothing more.
    async fn is_closed(&mut self, client: usize) -> Result<(), Failure> {
        let mut guest = self.guests.remove(&client).expect("it is there");
        let end = guest.ear.hear_the_end().await;
        self.world.say(&guest.who, end);
        Ok(())
    }

    /// `client` asked for something. When Sōzu answers itself, it is over.
    async fn gets(&mut self, client: usize, gets: Gets, model: &mut Model) -> Result<(), Failure> {
        match gets {
            Gets::Page(status) => {
                let guest = self.guests.remove(&client).expect("it is there");
                guest.hears_a_page(status).await
            }
            Gets::Close => self.is_closed(client).await,
            gets => self.is_served(client, gets, model).await,
        }
    }

    /// The last request of `client` has to come to one of those that `gets` says.
    async fn is_served(
        &mut self,
        client: usize,
        gets: Gets,
        model: &mut Model,
    ) -> Result<(), Failure> {
        let exchange = (client, self.guest(client).asked - 1);
        let came = &self.backends.came;
        came.until(|its| its.contains_key(&exchange)).await;
        let (backend, is_first) = came.value.borrow()[&exchange];
        self.world
            .say(&self.guests[&client].who, format!("at {backend}"));
        let is_right = match &gets {
            Gets::From(them) => is_first && them.contains(&backend),
            Gets::Again(it) => !is_first && *it == backend,
            _ => false,
        };
        if !is_right {
            return Err(format!(
                "comes to {backend}, over a new connection: {is_first}"
            ));
        }
        if is_first {
            model.is_served_by(client, backend);
        }
        Ok(())
    }
}

/// The first byte of the body of an answer.
fn tag((client, n): Exchange) -> u8 {
    (client * 7 + n) as u8
}

impl<P: LocalProviders> Guest<'_, P> {
    async fn says(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        let said = self.mouth.say(self.ear.world, bytes, Pace::QUICK).await;
        said.map_err(|error| format!("cannot write: {:?}", error.kind()))
    }

    /// Begin a request, and write the first half of its head. It gives the size of that.
    async fn asks(
        &mut self,
        host: usize,
        is_deep: bool,
        hold: Hold,
        size: usize,
    ) -> Result<i64, Failure> {
        let exchange = (self.number, self.asked);
        self.asked += 1;
        (self.size, self.body) = (size, Tally::new(tag(exchange)));
        let path = if is_deep { "/deep/page" } else { "/page" };
        let fields = [
            ("host", format!("host-{host}")),
            ("x-exchange", format!("{}.{}", exchange.0, exchange.1)),
            ("x-hold", format!("{hold:?}")),
            ("x-size", size.to_string()),
        ];
        let mut first = head(&format!("GET {path} HTTP/1.1"), &fields);
        self.rest = first.split_off(first.len() / 2);
        self.says(&first).await?;
        Ok(first.len() as i64)
    }

    async fn asks_the_rest(&mut self) -> Result<(), Failure> {
        let rest = std::mem::take(&mut self.rest);
        self.says(&rest).await
    }

    /// Say a line over TCP.
    async fn calls(&mut self) -> Result<(), Failure> {
        let line = format!("{CALL}{}.{}\n", self.number, self.asked);
        self.asked += 1;
        self.says(line.as_bytes()).await
    }

    async fn hears_a_line(&mut self) -> Result<(), Failure> {
        let mut line = Vec::new();
        while !line.ends_with(b"\n") {
            line.extend(self.hears().await?);
        }
        let line = String::from_utf8_lossy(&line);
        self.ear.world.say(&self.who, line.trim_end());
        let mine = format!("{CALL}{}.{}", self.number, self.asked - 1);
        match line.trim_end().ends_with(&mine) {
            true => Ok(()),
            false => Err(format!("{line:?} answers {mine:?}")),
        }
    }

    async fn hears(&mut self) -> Result<Vec<u8>, Failure> {
        match self.ear.hear().await {
            Ok(bytes) => Ok(bytes.to_vec()),
            Err(end) => Err(format!("{} hears {end}", self.who)),
        }
    }

    /// The next part of the answer.
    async fn part(&mut self) -> Result<Part, Failure> {
        loop {
            match self.reader.next(|_| false) {
                Err(error) => return Err(format!("no HTTP: {error}")),
                Ok(Some(part)) => return Ok(part),
                Ok(None) => {
                    let bytes = self.hears().await?;
                    self.reader.push(&bytes);
                }
            }
        }
    }

    /// Take a part of the answer of a backend, and say whether it is the last one.
    async fn hears_a_part(&mut self) -> Result<bool, Failure> {
        let n = self.asked - 1;
        let world = self.ear.world;
        match self.part().await? {
            Part::Head(head) => {
                world.say(&self.who, format!("{n}: {}", words(&head)));
                match exchange(head.field("x-exchange")) == (self.number, n) && head.status() == 200
                {
                    true => Ok(false),
                    false => Err(format!("{head:?} answers {n}")),
                }
            }
            Part::Body(bytes) => {
                self.body.hear(&bytes);
                Ok(false)
            }
            Part::End(_) => {
                world.weigh(&self.who, format!("{n}: {}, whole", self.body), &self.body);
                Ok(true)
            }
        }
    }

    async fn hears_everything(&mut self) -> Result<(), Failure> {
        while !self.hears_a_part().await? {}
        match self.body.size == self.size {
            true => Ok(()),
            false => Err(format!("{} of {} bytes came", self.body.size, self.size)),
        }
    }

    /// Hear the answer until `size` bytes of its body came.
    async fn hears_until(&mut self, size: usize) -> Result<(), Failure> {
        while self.body.size < size {
            if self.hears_a_part().await? {
                return Err(format!("only {} bytes came", self.body.size));
            }
        }
        Ok(())
    }

    /// Hear a page of Sōzu, and the end of the connection behind it.
    async fn hears_a_page(mut self, status: u16) -> Result<(), Failure> {
        let mut page = Vec::new();
        let world = self.ear.world;
        let end = loop {
            match self.reader.next(|_| false) {
                Err(error) => return Err(format!("no HTTP: {error}")),
                Ok(Some(Part::Head(head))) => {
                    world.say(&self.who, words(&head));
                    if head.status() != status {
                        return Err(format!("{head:?} is no {status}"));
                    }
                }
                Ok(Some(Part::Body(bytes))) => page.extend(bytes),
                Ok(Some(Part::End(_))) => {}
                Ok(None) => match self.ear.hear().await {
                    Ok(bytes) => self.reader.push(bytes),
                    Err(end) => break end,
                },
            }
        };
        world.say(&self.who, String::from_utf8_lossy(&page));
        world.say(&self.who, end.to_string());
        match self.reader.close() {
            true => Ok(()),
            false => Err("a page that is not whole".to_owned()),
        }
    }
}

/// How a line of TCP starts, which no request does.
const CALL: &str = "call ";

/// The exchange that `text` names, `<client>.<number>`.
fn exchange(text: Option<&str>) -> Exchange {
    let numbers = text.and_then(|text| text.split_once('.'));
    let (client, n) = numbers.expect("a peer names its exchange");
    let number = |text: &str| text.parse().expect("a number");
    (number(client), number(n))
}

impl Backends {
    /// Serve the connections that come to `listener`, until it is over.
    async fn serve<P: LocalProviders>(
        &self,
        world: &World<P>,
        number: usize,
        listener: &Listener<P>,
    ) {
        let mut serving = FuturesUnordered::new();
        let mut is_over = pin!(self.is_over.until(|its| *its).fuse());
        loop {
            let mut next = pin!(listener.accept().fuse());
            select_biased! {
                accepted = next => {
                    let (stream, _) = accepted.expect("a listener accepts");
                    serving.push(self.backend(world, number, stream));
                }
                () = serving.select_next_some() => {}
                () = is_over => break,
            }
        }
        if self.is_cut {
            return;
        }
        // The worker is gone, and so are its connections.
        let left = async { while serving.next().await.is_some() {} };
        world.patiently(&format!("backend {number}"), left).await;
    }

    /// One connection of the worker. Its first bytes say what it speaks.
    async fn backend<P: LocalProviders>(&self, world: &World<P>, number: usize, stream: Stream<P>) {
        let came = world.providers.time().now();
        let (mut ear, mouth) = wire::open(world, Side::Backend, stream, Pace::QUICK);
        let mut first = Vec::new();
        while first.len() < CALL.len() {
            match ear.hear().await {
                Ok(bytes) => first.extend_from_slice(bytes),
                Err(_) if self.are_checked && first.is_empty() => {
                    return self.probes.only_connected(world, came);
                }
                Err(end) => return world.say("a silent connection", end.to_string()),
            }
        }
        let ended = match first.starts_with(CALL.as_bytes()) {
            true => Some(self.echoes(number, ear, mouth, first).await),
            false => self.answers(number, came, ear, mouth, first).await,
        };
        if let Some((who, end)) = ended
            && !self.is_cut
        {
            world.say(&who, end);
        }
    }

    /// Give each line back.
    async fn echoes<P: LocalProviders>(
        &self,
        number: usize,
        mut ear: Ear<'_, P>,
        mut mouth: Mouth<P>,
        mut line: Vec<u8>,
    ) -> (String, String) {
        let world = ear.world;
        let mut who = None;
        loop {
            while !line.ends_with(b"\n") {
                match ear.hear().await {
                    Ok(bytes) => line.extend_from_slice(bytes),
                    Err(end) => return (who.unwrap_or_default(), end.to_string()),
                }
            }
            let words = String::from_utf8(std::mem::take(&mut line)).expect("a line of a client");
            let exchange = exchange(words.trim_end().strip_prefix(CALL));
            self.comes(exchange, number, who.is_none());
            let who = who.get_or_insert_with(|| name(exchange));
            let echo = format!("{number} hears {words}");
            world.say(who, echo.trim_end());
            // A client that left takes the connection with it.
            let _ = mouth.say(world, echo.as_bytes(), Pace::QUICK).await;
        }
    }

    /// Answer each request, or the only one of a probe.
    async fn answers<P: LocalProviders>(
        &self,
        backend: usize,
        came: Duration,
        mut ear: Ear<'_, P>,
        mut mouth: Mouth<P>,
        first: Vec<u8>,
    ) -> Option<(String, String)> {
        let world = ear.world;
        let mut reader = Reader::new(Kind::Request);
        reader.push(&first);
        let mut who = None;
        let end = loop {
            let asked = match reader.next(|_| false) {
                Ok(Some(Part::Head(head))) => head,
                Ok(Some(_)) => continue,
                Ok(None) => match ear.hear().await {
                    Ok(bytes) => {
                        reader.push(bytes);
                        continue;
                    }
                    Err(end) => break end.to_string(),
                },
                Err(error) => break format!("no HTTP: {error}"),
            };
            if number(&asked).is_some() {
                let mood = self.probes.mood(backend);
                let answers = self.probes.answers(backend, mood, came, &asked, ear, mouth);
                answers.await;
                return None;
            }
            let exchange = exchange(asked.field("x-exchange"));
            self.comes(exchange, backend, who.is_none());
            let who = who.get_or_insert_with(|| name(exchange));
            world.say(who, format!("at {backend}: {}", words(&asked)));
            let size = asked.field("x-size").unwrap_or_default();
            let size = size.parse().expect("a number");
            let fields = [
                ("x-exchange", format!("{}.{}", exchange.0, exchange.1)),
                ("content-length", format!("{size}")),
            ];
            let mut answer = head("HTTP/1.1 200 OK", &fields);
            answer.extend(speech(tag(exchange), size));
            let rest = match asked.field("x-hold") {
                Some("Everything") => std::mem::take(&mut answer),
                Some("TheRest") => answer.split_off(answer.len() - size / 2),
                _ => Vec::new(),
            };
            // A client that left takes the connection with it.
            let _ = mouth.say(world, &answer, Pace::QUICK).await;
            if rest.is_empty() {
                continue;
            }
            let released = pin!(self.released.until(|its| its.contains(&exchange)));
            let more = pin!(ear.hear());
            match future::select(released, more).await {
                Either::Left(_) => {}
                Either::Right((Err(end), _)) => break end.to_string(),
                Either::Right((Ok(_), _)) => break "a request before its answer".to_owned(),
            }
            let _ = mouth.say(world, &rest, Pace::QUICK).await;
        };
        Some((who.unwrap_or_default(), end))
    }

    fn comes(&self, exchange: Exchange, backend: usize, is_first: bool) {
        self.came
            .change(|its| its.extend([(exchange, (backend, is_first))]));
    }
}

fn name((client, n): Exchange) -> String {
    format!("backend of {client}.{n}")
}
