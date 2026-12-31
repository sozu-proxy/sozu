//! The clients and the backends of a worker that carries datagrams, and its main process.

use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::pin,
    time::Duration,
};

use futures::future::{self, select_all};
use moonpool_core::{LocalNetworkProvider, LocalProviders, LocalTcpListener, LocalTimeProvider};
use sozu_command_lib::{proto::command::request::RequestType, state::ConfigState};
use sozu_lib::metrics::names::udp as names;

use super::{
    Counters, Datagrams, Listener, Side, Udp, Worker, World, metrics,
    orders::{give, is_as_told},
    udp::Heard,
    wire,
};
use crate::{
    changes::{BACKENDS, Says},
    flows::{Act, CLIENTS, COUNTED, Fate, Flows, LEAST, Model, Order, Reach, Who},
    orders,
    scenario::{Pace, Scenario},
};

/// How long what was sent travels at the most, where time is simulated. On real sockets a
/// datagram is there once it left.
const ON_ITS_WAY: Duration = Duration::from_millis(5);

/// Why a run cannot go on.
type Failure = String;

/// A datagram that a client sends.
#[derive(Clone, Copy, Debug)]
struct Word {
    who: Who,
    /// How many datagrams somebody sent before.
    number: u32,
    size: usize,
}

/// Where the backend of a flow answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Line {
    backend: usize,
    /// The socket of the worker.
    at: SocketAddr,
}

/// Everybody.
struct Stage<'a, P: LocalProviders, U: Udp, W> {
    world: &'a World<P>,
    scenario: &'a Scenario,
    udp: &'a U,
    worker: W,
    /// What the main process holds.
    state: ConfigState,
    model: Model,
    clients: Vec<U::Socket>,
    backends: [Option<U::Socket>; BACKENDS],
    /// The backend that somebody asks over HTTP.
    beside: &'a Listener<P>,
    /// By the number of the flow, those that are over too.
    lines: BTreeMap<usize, Line>,
    said: u32,
}

/// Play `flows`, and give the last counters of the worker.
pub async fn play<P: LocalProviders, U: Udp, W: Worker>(
    world: &World<P>,
    udp: &U,
    scenario: &Scenario,
    flows: &Flows,
    beside: &Listener<P>,
    start: impl FnOnce() -> W,
) -> Counters {
    let (_, model, mut rng) = flows.begin(scenario.seed);
    let open = |at| udp.open(at);
    let mut stage = Stage {
        world,
        scenario,
        udp,
        worker: start(),
        state: orders::state(scenario, &world.places, false),
        model,
        clients: (0..CLIENTS)
            .map(|its| open(world.places.of(Who::Client(its))))
            .collect(),
        backends: world.places.sites.backends.map(|at| Some(open(at))),
        beside,
        lines: BTreeMap::new(),
        said: 0,
    };
    let acts = async {
        // It answers once it listens.
        is_as_told(&stage.state, &mut stage.worker).await?;
        for number in 0..flows.acts {
            let act = stage.model.draw(&mut rng);
            let what = format!("{number}: {act:?}");
            world.say("the acts", &what);
            let done = stage.act(act).await;
            done.map_err(|why| format!("{why}, at {what}"))?;
        }
        Ok::<_, Failure>(())
    };
    if let Err(why) = acts.await {
        world.log.fail(why);
        return Counters::default();
    }
    let stops = async {
        match flows.is_cut {
            // The flows that are left do not hold the worker.
            true => {
                let counters = super::last_counters(world, &mut stage.worker).await;
                let order = RequestType::HardStop(Default::default());
                stage.worker.tell(order).await;
                stage.worker.gone().await;
                counters
            }
            false => super::stop(world, stage.worker).await,
        }
    };
    let Some(mut counters) = world.patiently("the main process", stops).await else {
        return Counters::default();
    };
    // The requests that the worker writes over HTTP hold addresses, which have no length.
    counters.retain(|name, _| !name.ends_with(" bytes_out"));
    counters.remove("back_bytes_out");
    counters
}

impl super::Places {
    /// The clients and the backends that exchange datagrams are on this network, and `worker`
    /// is where the worker listens for them.
    pub(crate) fn are_on(&mut self, [first, second, third]: [u8; 3], worker: IpAddr) {
        let at = |machine: usize| Ipv4Addr::new(first, second, third, machine as u8);
        self.senders = Some(at(0));
        self.sites.fronts =
            std::array::from_fn(|number| SocketAddr::new(worker, 5_300 + number as u16));
        self.sites.backends =
            std::array::from_fn(|number| SocketAddr::new(at(11 + number).into(), 9_001));
    }

    /// Where a client sends its datagrams from.
    pub(super) fn of(&self, who: Who) -> SocketAddr {
        let network = self.senders.expect("a run with datagrams");
        let mut address = network.octets();
        // Networks are `PREFIX` long.
        address[3] = 64 + 16 * who.network() as u8 + (who.address() % 2) as u8;
        let port = match who {
            Who::Client(number) => 7_000 + number % 2,
            Who::PasserBy(number) => 10_000 + number,
        };
        SocketAddr::new(address.into(), port as u16)
    }
}

impl<P: LocalProviders, U: Udp, W: Worker> Stage<'_, P, U, W> {
    async fn act(&mut self, act: Act) -> Result<(), Failure> {
        match act {
            Act::Orders(order, says) => self.order(order, says).await?,
            Act::Insists(order) => {
                let answer = self.worker.ask(self.request(order)).await;
                self.world
                    .say("the worker", format!("{:?}", answer.status()));
                is_as_told(&self.state, &mut self.worker).await?;
            }
            Act::Speaks {
                client,
                front,
                sizes,
            } => {
                let who = Who::Client(client);
                let words: Vec<_> = sizes.iter().map(|size| self.word(who, *size)).collect();
                for word in &words {
                    let to = self.world.places.sites.fronts[front];
                    self.clients[client].send(&word.bytes(), to);
                }
                self.are_carried(front, &words).await?;
            }
            Act::Answers {
                client,
                front,
                sizes,
            } => {
                let who = Who::Client(client);
                let (flow, _) = self.model.flow(who, front).expect("a flow");
                let sent = self.answer(flow, &sizes);
                let heard = sizes.into_iter().zip(sent);
                let heard = heard.filter(|(size, _)| self.model.answers(who, front, *size));
                let heard: Vec<_> = heard.map(|(_, payload)| payload).collect();
                self.hears(&self.clients[client], front, &heard).await?;
            }
            Act::AnswersTooLate(flow) => self.answers_too_late(flow),
            Act::Crowds {
                front,
                first,
                count,
                are_answered,
            } => self.crowds(front, first, count, are_answered).await?,
            Act::Shuts(backend) => self.backends[backend] = None,
            Act::Opens(backend) => {
                let at = self.world.places.sites.backends[backend];
                self.backends[backend] = Some(self.udp.open(at));
            }
            Act::Rests(time) => {
                self.world.sleep(time).await;
                self.model.rests(time);
            }
        }
        self.settles().await?;
        self.nobody_hears_more().await
    }

    fn request(&self, order: Order) -> RequestType {
        orders::flow_request(order, &self.world.places.sites, self.scenario.timeouts)
    }

    async fn order(&mut self, order: Order, says: Says) -> Result<(), Failure> {
        let request = self.request(order);
        let given = give(&mut self.state, &mut self.worker, request, || {});
        let (heard, message) = given.await?;
        if heard == Says::WorkerRefuses {
            self.world.say("the worker", message);
        }
        if heard != says {
            return Err(format!("{heard:?} comes of it"));
        }
        is_as_told(&self.state, &mut self.worker).await
    }

    fn word(&mut self, who: Who, size: usize) -> Word {
        self.said += 1;
        Word {
            who,
            number: self.said,
            size,
        }
    }

    /// The backend of a flow sends datagrams of these sizes. It gives them.
    fn answer(&mut self, flow: usize, sizes: &[usize]) -> Vec<Vec<u8>> {
        let line = self.lines[&flow];
        let socket = self.backends[line.backend].as_ref().expect("it listens");
        let mut sent = Vec::new();
        for size in sizes {
            self.said += 1;
            let payload = payload(b'<', self.said, *size);
            socket.send(&payload, line.at);
            sent.push(payload);
        }
        sent
    }

    fn answers_too_late(&mut self, flow: usize) {
        // Nobody knows where it was, when its only datagram was refused.
        let Some(&line) = self.lines.get(&flow) else {
            return;
        };
        if self.backends[line.backend].is_none() {
            return;
        }
        // Another flow may have the port by now: the system gives it to whom it likes.
        let mut others = self.lines.iter();
        let is_taken = others.any(|(its, at)| *at == line && self.model.is_live(*its));
        if is_taken {
            // It has its number all the same, or the next ones would differ between the runtimes.
            self.said += 1;
        } else {
            self.answer(flow, &[LEAST]);
        }
    }

    /// Clients that nobody knows send one datagram each, and one asks something over HTTP
    /// behind them.
    async fn crowds(
        &mut self,
        front: usize,
        first: usize,
        count: usize,
        are_answered: bool,
    ) -> Result<(), Failure> {
        let to = self.world.places.sites.fronts[front];
        let crowd: Vec<_> = (first..first + count).map(Who::PasserBy).collect();
        let open = |who: &Who| self.udp.open(self.world.places.of(*who));
        let sockets: Vec<_> = crowd.iter().map(open).collect();
        let words: Vec<_> = crowd.iter().map(|who| self.word(*who, LEAST)).collect();
        for (socket, word) in sockets.iter().zip(&words) {
            socket.send(&word.bytes(), to);
        }
        let asks = self.asks_over_http();
        let served = self
            .world
            .patiently("who asks over HTTP beside a crowd", asks);
        served.await.ok_or("nobody is served beside")??;
        self.are_carried(front, &words).await?;
        if !are_answered {
            return Ok(());
        }
        let mut wanted = Vec::new();
        for (who, socket) in crowd.into_iter().zip(&sockets) {
            if let Some((flow, _)) = self.model.flow(who, front) {
                wanted.push((who, socket, self.answer(flow, &[LEAST])));
            }
        }
        for (who, socket, payload) in wanted {
            self.model.answers(who, front, LEAST);
            self.hears(socket, front, &payload).await?;
        }
        Ok(())
    }

    /// A client is served over HTTP, by a backend of its own.
    async fn asks_over_http(&self) -> Result<(), Failure> {
        let world = self.world;
        let network = world.providers.network();
        let serves = async {
            let (stream, _) = self.beside.accept().await.expect("a listener accepts");
            let (mut ear, mut mouth) = wire::open(world, Side::Backend, stream, Pace::QUICK);
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.extend(ear.hear().await.map_err(|end| end.to_string())?);
            }
            let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nthere";
            let said = mouth.say(world, answer, Pace::QUICK).await;
            said.map_err(|error| error.to_string())?;
            ear.hear_the_end().await;
            Ok(())
        };
        let asks = async {
            let front = world.places.front.to_string();
            let stream = network.connect(&front).await;
            let stream = stream.map_err(|error| error.to_string())?;
            let (mut ear, mut mouth) = wire::open(world, Side::Client, stream, Pace::QUICK);
            let request = b"GET / HTTP/1.1\r\nHost: served\r\nConnection: close\r\n\r\n";
            let said = mouth.say(world, request, Pace::QUICK).await;
            said.map_err(|error| error.to_string())?;
            let mut answer = Vec::new();
            while let Ok(bytes) = ear.hear().await {
                answer.extend(bytes);
            }
            let is_whole = answer.starts_with(b"HTTP/1.1 200 ") && answer.ends_with(b"there");
            is_whole.then_some(()).ok_or("another answer".to_owned())
        };
        // Who is refused says why at once, and does not wait for a backend that nobody asks.
        future::try_join(asks, serves).await.map(drop)
    }

    /// The worker takes in every one of `words`, and does with each what the model says.
    async fn are_carried(&mut self, front: usize, words: &[Word]) -> Result<(), Failure> {
        let arrivals = |counts: &BTreeMap<&'static str, i64>| -> i64 {
            let arrivals = [
                names::DATAGRAMS_IN,
                names::DROPPED_INVALID,
                names::DROPPED_TRUNCATED,
                names::DROPPED_NO_BACKEND,
                names::DROPPED_SHED,
            ];
            arrivals.iter().filter_map(|name| counts.get(name)).sum()
        };
        let before = arrivals(self.model.counts());
        // To ask the worker something is to wake it, so what is certain comes first.
        let mut came = BTreeMap::new();
        for _ in 0..self.count_of_the_certain(front, words) {
            let next = self.next_of_a_backend();
            let next = self.world.patiently("a datagram", next).await;
            let (backend, heard) = next.ok_or("a datagram never comes")?;
            self.keep(&mut came, words, backend, heard)?;
        }
        let expected = match self.model_hears(front) {
            true => before + words.len() as i64,
            false => before,
        };
        let taken = self.until(|counters| {
            let count = |name: &&'static str| (*name, counters.get(*name).copied().unwrap_or(0));
            let counts = COUNTED.iter().map(count).collect();
            arrivals(&counts) == expected
        });
        taken.await.ok_or("the worker misses a datagram")?;
        self.travels().await;
        for backend in 0..BACKENDS {
            while let Some(heard) = self.backends[backend].as_ref().and_then(U::Socket::hear) {
                self.keep(&mut came, words, backend, heard)?;
            }
        }
        for word in words {
            let reach = match self.model.speaks(word.who, front, word.size) {
                Fate::Unheard | Fate::Dropped => continue,
                Fate::Reaches(reach) => reach,
                Fate::Opens(backends) => {
                    let backend = match came.get(&word.number) {
                        Some((backend, _)) => Some(*backend),
                        // It was refused.
                        None => (0..BACKENDS).find(|its| self.backends[*its].is_none()),
                    };
                    let backend = backend.filter(|its| backends.contains(its));
                    let backend = backend
                        .ok_or_else(|| format!("{word:?} does not go to one of {backends:?}"))?;
                    self.model.opens(word.who, front, word.size, backend)
                }
            };
            let heard = came.remove(&word.number);
            self.is_right(front, *word, reach, heard)?;
        }
        match came.pop_first() {
            None => Ok(()),
            Some((number, (backend, _))) => Err(format!("{backend} hears {number}")),
        }
    }

    fn model_hears(&self, front: usize) -> bool {
        // An empty datagram is dropped where somebody listens.
        self.model.clone().speaks(Who::Client(0), front, 0) != Fate::Unheard
    }

    /// How many of `words` have to reach a backend, whichever it is.
    fn count_of_the_certain(&self, front: usize, words: &[Word]) -> usize {
        let mut model = self.model.clone();
        let is_heard = |word: &&Word| {
            let reach = match model.speaks(word.who, front, word.size) {
                Fate::Unheard | Fate::Dropped => return false,
                Fate::Reaches(reach) => reach,
                Fate::Opens(backends) => {
                    let is_shut = |its: &&usize| self.backends[**its].is_none();
                    let backend = backends.iter().find(is_shut).or(backends.first());
                    let backend = *backend.expect("one of them");
                    model.opens(word.who, front, word.size, backend)
                }
            };
            reach.is_heard
        };
        words.iter().filter(is_heard).count()
    }

    /// The next datagram that a backend hears.
    async fn next_of_a_backend(&self) -> (usize, Heard) {
        let sockets = self.backends.iter().enumerate();
        let sockets = sockets.filter_map(|(number, its)| Some((number, its.as_ref()?)));
        let next = sockets.map(|(number, its)| {
            Box::pin(async move { (number, U::Socket::hear_the_next(its).await) })
        });
        select_all(next).await.0
    }

    /// `heard` came to `backend`: it is one of `words`.
    fn keep(
        &self,
        came: &mut BTreeMap<u32, (usize, Heard)>,
        words: &[Word],
        backend: usize,
        heard: Heard,
    ) -> Result<(), Failure> {
        let is_it = |word: &&Word| word.size > 0 && heard.payload.ends_with(&word.bytes());
        let Some(word) = words.iter().find(is_it) else {
            return Err(format!("{backend} hears {} bytes", heard.payload.len()));
        };
        match came.insert(word.number, (backend, heard)) {
            None => Ok(()),
            Some(_) => Err(format!("{word:?} comes twice")),
        }
    }

    /// What became of `word` is what the model says.
    fn is_right(
        &mut self,
        front: usize,
        word: Word,
        reach: Reach,
        heard: Option<(usize, Heard)>,
    ) -> Result<(), Failure> {
        let Some((backend, heard)) = heard else {
            return match reach.is_heard {
                true => Err(format!("{word:?} never reaches {}", reach.backend)),
                false => Ok(()),
            };
        };
        let places = &self.world.places;
        let mut wanted = Vec::new();
        if reach.is_presented {
            let to = match self.model.is_elsewhere(front) {
                true => orders::ELSEWHERE,
                false => places.sites.fronts[front],
            };
            wanted = proxy_header(places.of(word.who), to);
        }
        wanted.extend(word.bytes());
        if backend != reach.backend || heard.payload != wanted {
            return Err(format!(
                "{backend} hears {:?}, not {} {wanted:?}",
                heard.payload, reach.backend
            ));
        }
        let line = Line {
            backend,
            at: heard.from,
        };
        self.world
            .say(&format!("backend {backend}"), format!("{}", word.number));
        let known = self.lines.insert(reach.flow, line);
        if known.is_some_and(|known| known != line) {
            return Err(format!("the flow of {word:?} comes from another socket"));
        }
        let mut others = self.lines.iter();
        let is_shared = others
            .any(|(flow, its)| *flow != reach.flow && *its == line && self.model.is_live(*flow));
        match is_shared {
            true => Err(format!("the socket of {word:?} is the one of another flow")),
            false => Ok(()),
        }
    }

    /// The client at `socket` hears these from the worker, in this order.
    async fn hears(
        &self,
        socket: &U::Socket,
        front: usize,
        wanted: &[Vec<u8>],
    ) -> Result<(), Failure> {
        let from = self.world.places.sites.fronts[front];
        for payload in wanted {
            let next = pin!(socket.hear_the_next());
            let next = self.world.patiently("a client", next).await;
            let heard = next.ok_or("an answer never comes")?;
            if heard.payload != *payload || heard.from != from {
                return Err(format!("a client hears {heard:?}, not {payload:?}"));
            }
        }
        Ok(())
    }

    /// The worker counts what the model does.
    async fn settles(&mut self) -> Result<(), Failure> {
        let wanted = self.model.counts().clone();
        let mut found = Counters::new();
        let settled = self.until(|counters| {
            let of = |name: &str| counters.get(name).copied().unwrap_or(0);
            found = COUNTED
                .iter()
                .map(|its| ((*its).to_owned(), of(its)))
                .collect();
            let is_right = |name: &&str| of(name) == wanted.get(name).copied().unwrap_or(0);
            COUNTED.iter().all(is_right)
        });
        if settled.await.is_some() {
            return Ok(());
        }
        found.retain(|name, count| wanted.get(name.as_str()).copied().unwrap_or(0) != *count);
        let wanted = |name: &String| wanted.get(name.as_str()).copied().unwrap_or(0);
        let wanted: Vec<_> = found.keys().map(wanted).collect();
        Err(format!("the worker counts {found:?}, not {wanted:?}"))
    }

    /// Ask the worker for its counters until they satisfy `is_so`, or for too long.
    async fn until(&mut self, mut is_so: impl FnMut(&Counters) -> bool) -> Option<()> {
        let since = self.world.providers.time().now();
        loop {
            if is_so(&metrics(&mut self.worker).await) {
                return Some(());
            }
            if self.world.providers.time().now() - since > self.world.patience {
                return None;
            }
            self.world.sleep(Duration::from_millis(1)).await;
        }
    }

    /// Everything that was sent is where it goes.
    async fn travels(&self) {
        if self.world.is_exact {
            self.world.sleep(ON_ITS_WAY).await;
        }
    }

    async fn nobody_hears_more(&self) -> Result<(), Failure> {
        self.travels().await;
        let backends = self.backends.iter().flatten();
        let mut all = self.clients.iter().chain(backends);
        match all.find_map(U::Socket::hear) {
            None => Ok(()),
            Some(heard) => Err(format!("somebody hears {heard:?}")),
        }
    }
}

impl Word {
    fn bytes(self) -> Vec<u8> {
        payload(b'>', self.number, self.size)
    }
}

/// A datagram of `size` bytes that says which one it is, or an empty one.
pub fn payload(tag: u8, number: u32, size: usize) -> Vec<u8> {
    if size == 0 {
        return Vec::new();
    }
    assert!(size >= LEAST, "it cannot say which one it is");
    let mut payload = vec![tag];
    payload.extend(number.to_be_bytes());
    payload.extend((LEAST - 1..size).map(|at| (at as u32 * 31 + number) as u8));
    payload
}

/// The header of the PROXY protocol, version 2, for UDP over IPv4 (section 2.2 of its
/// specification).
pub fn proxy_header(client: SocketAddr, to: SocketAddr) -> Vec<u8> {
    let (IpAddr::V4(from), IpAddr::V4(at)) = (client.ip(), to.ip()) else {
        unreachable!("the addresses of a run are of IPv4");
    };
    let mut header = b"\r\n\r\n\0\r\nQUIT\n\x21\x12\x00\x0c".to_vec();
    header.extend(from.octets());
    header.extend(at.octets());
    header.extend(client.port().to_be_bytes());
    header.extend(to.port().to_be_bytes());
    header
}
