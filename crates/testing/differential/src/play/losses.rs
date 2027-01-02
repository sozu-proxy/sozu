//! Clients and backends that nobody waits for, on a network that loses what they say.

use std::{
    cell::{Cell, RefCell},
    net::SocketAddr,
    pin::pin,
    time::Duration,
};

use futures::{
    FutureExt, StreamExt,
    future::{self, join_all},
    select_biased,
    stream::FuturesUnordered,
};
use moonpool_core::LocalProviders;
use moonpool_walk::Rng;
use sozu_runtime_moonpool::{DatagramNetwork, DatagramSocket, Quality};

use super::{Counters, Datagrams, Record, Udp, Worker, World, flows::payload, metrics, stop};
use crate::{
    changes::BACKENDS,
    flows::{LEAST, Who},
    losses::{Judge, LARGEST, LASTS, Losses},
    scenario::Scenario,
};

/// How long a datagram takes once the network is well.
const QUICK: u64 = 100;

/// Longer than any flow lasts, and than what is still on its way takes.
const A_LONG_REST: Duration = Duration::from_secs(LASTS.1 as u64 + 2);

/// How long a backend stays, and how long it is away, at the most, in milliseconds.
const STAYS: u64 = 3_000;
const IS_AWAY: u64 = 2_000;

/// How long a backend thinks at the most before it answers, in milliseconds.
const SLOWEST: u64 = 700;

struct Stage<'a, P: LocalProviders> {
    world: &'a World<P>,
    network: &'a DatagramNetwork<P>,
    losses: &'a Losses,
    judge: RefCell<Judge<'a>>,
    said: Cell<u32>,
    /// Nothing is lost any more, and every backend answers everybody.
    is_calm: Cell<bool>,
    is_wrong: Cell<bool>,
}

/// Play `losses`. The record says what no right worker does.
pub async fn play<P: LocalProviders, W: Worker>(
    world: &World<P>,
    network: &DatagramNetwork<P>,
    scenario: &Scenario,
    losses: &Losses,
    start: impl FnOnce() -> W,
) -> Record {
    let front = world.places.sites.fronts[0];
    let stage = Stage {
        world,
        network,
        judge: RefCell::new(Judge::new(losses, front, &world.places.sites.backends)),
        losses,
        said: Cell::new(0),
        is_calm: Cell::new(false),
        is_wrong: Cell::new(false),
    };
    network.take_crossings();
    network.set_queues(front.ip(), losses.received, losses.sent);
    let mut worker = start();
    let rng = |who: usize| Rng::new(scenario.seed ^ ((who as u64 + 1) << 32));
    let mut backends = pin!(join_all((0..BACKENDS).map(|its| stage.backend(its, rng(its)))).fuse());
    let clients = join_all((0..losses.clients).map(|its| stage.client(its, rng(BACKENDS + its))));
    let mut acts = pin!(future::join(clients, stage.weather()).fuse());
    select_biased! {
        _ = acts => {}
        _ = backends => unreachable!("they never leave"),
    }
    let recovered = {
        let mut recovers = pin!(stage.recovers(&mut worker).fuse());
        select_biased! {
            recovered = recovers => recovered,
            _ = backends => unreachable!("they never leave"),
        }
    };
    if let Err(why) = recovered {
        world.log.fail(why);
        return world.leaves(Counters::default());
    }
    let counters = stop(world, worker).await;
    world.leaves(counters)
}

impl<P: LocalProviders> Stage<'_, P> {
    fn number(&self) -> u32 {
        self.said.set(self.said.get() + 1);
        self.said.get()
    }

    /// The network is as the seed says, one weather after the other.
    async fn weather(&self) {
        for (time, quality) in &self.losses.weathers {
            self.network.set_quality(quality.clone());
            self.world.sleep(*time).await;
            self.judges();
        }
    }

    /// Whether the worker may do what it did since the last call.
    fn judges(&self) {
        if self.is_wrong.get() {
            return;
        }
        for crossing in self.network.take_crossings() {
            self.world.say("the worker", crossing.to_string());
            if let Err(why) = self.judge.borrow_mut().sees(crossing) {
                // What comes behind it would be judged by what is wrong.
                self.is_wrong.set(true);
                return self.world.log.fail(why);
            }
        }
    }

    /// A client sends what it has to say, and does not look at what comes back: the judge
    /// does.
    async fn client(&self, number: usize, mut rng: Rng) {
        let to = self.world.places.sites.fronts[0];
        let socket = self.open(self.world.places.of(Who::Client(number)));
        for _ in 0..self.losses.words {
            let (first, last) = (self.losses.pauses.start(), self.losses.pauses.end());
            let pause = first + rng.below(last - first + 1);
            self.world.sleep(Duration::from_millis(pause)).await;
            // Now and then several leave at once.
            let count = if rng.chance(1, 8) {
                1 + rng.below(6)
            } else {
                1
            };
            for _ in 0..count {
                say(&socket, &payload(b'>', self.number(), size(&mut rng)), to);
            }
            while socket.hear().is_some() {}
        }
    }

    fn open(&self, at: SocketAddr) -> DatagramSocket<P> {
        Udp::open(self.network, at)
    }

    /// A backend, which leaves for a while now and then.
    async fn backend(&self, number: usize, mut rng: Rng) {
        let at = self.world.places.sites.backends[number];
        let mut stays = rng.fork();
        loop {
            let leaves = async {
                while self.is_calm.get() || !self.losses.is_shaky {
                    self.world.sleep(Duration::from_millis(100)).await;
                }
                let time = Duration::from_millis(stays.below(STAYS));
                self.world.sleep(time).await;
            };
            select_biased! {
                () = pin!(leaves.fuse()) => {}
                () = pin!(self.listens(at, &mut rng).fuse()) => {}
            }
            // One that comes back at once answers beside what was refused.
            let longest = if rng.chance(1, 2) { IS_AWAY } else { 50 };
            let away = Duration::from_millis(rng.below(longest));
            self.world.sleep(away).await;
        }
    }

    /// A backend answers each time with some datagrams, or with none. It never ends.
    async fn listens(&self, at: SocketAddr, rng: &mut Rng) {
        let socket = self.open(at);
        // Nobody asked this one anything.
        let stranger = self.open(SocketAddr::new(at.ip(), at.port() + 1));
        let mut answers = FuturesUnordered::new();
        loop {
            let heard = select_biased! {
                heard = pin!(socket.hear_the_next().fuse()) => heard,
                () = answers.select_next_some() => continue,
            };
            let is_calm = self.is_calm.get();
            let count = if is_calm { 1 } else { rng.below(4) };
            for _ in 0..count {
                let is_strange = !is_calm && rng.chance(1, 10);
                let from = if is_strange { &stranger } else { &socket };
                let late = if is_calm { 0 } else { rng.below(SLOWEST) };
                let size = if is_calm { LEAST } else { size(rng) };
                let answer = payload(b'<', self.number(), size);
                answers.push(async move {
                    self.world.sleep(Duration::from_millis(late)).await;
                    say(from, &answer, heard.from);
                });
            }
        }
    }

    /// Once the network is well, the worker has forgotten everybody, has counted everything,
    /// and serves each client as if it were the first one.
    async fn recovers(&self, worker: &mut impl Worker) -> Result<(), String> {
        self.is_calm.set(true);
        self.network.set_quality(Quality::perfect(QUICK));
        // Every backend is back, and then every flow is over.
        let is_back = Duration::from_millis(STAYS + IS_AWAY);
        self.world.sleep(is_back + A_LONG_REST).await;
        self.judges();
        if self.is_wrong.get() {
            return Err("the rest is not judged".to_owned());
        }
        let counters = metrics(worker).await;
        self.judge.borrow().counts(&counters)?;
        for client in 0..self.losses.clients {
            let socket = self.open(self.world.places.of(Who::Client(client)));
            let front = self.world.places.sites.fronts[0];
            let word = payload(b'>', self.number(), LEAST);
            let before = self.judge.borrow().passed_on();
            say(&socket, &word, front);
            // A flow of one datagram is over before the answer.
            if self.losses.contract.requests != 1 {
                let answer = self.world.patiently("a client", socket.hear_the_next());
                let answer = answer.await.ok_or("nobody answers any more")?;
                if answer.from != front {
                    return Err(format!("{} answers", answer.from));
                }
            }
            self.world.sleep(A_LONG_REST).await;
            self.judges();
            if self.judge.borrow().passed_on() != before + 1 {
                return Err("nobody hears a client any more".to_owned());
            }
        }
        self.judges();
        let counters = metrics(worker).await;
        self.judge.borrow().counts(&counters)
    }
}

fn say(socket: &impl Datagrams, payload: &[u8], to: SocketAddr) {
    socket.send(payload, to);
}

/// How long a datagram is: nothing, or more than what the listener takes, now and then.
fn size(rng: &mut Rng) -> usize {
    match rng.below(16) {
        0 => 0,
        1 => LARGEST + 1 + rng.below(800) as usize,
        2 => LARGEST,
        _ => LEAST + rng.below((LARGEST - LEAST) as u64) as usize,
    }
}
