//! How the backends answer the probes of a worker, and what a right worker does with them.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    pin::pin,
    time::Duration,
};

use futures::{FutureExt, StreamExt, select_biased, stream::FuturesUnordered};
use moonpool_core::{LocalNetworkProvider, LocalProviders, LocalTcpListener, LocalTimeProvider};
use sozu_sim::{
    http1::Kind,
    peer::{
        Head, Part,
        http1::{Reader, head},
    },
};

use super::{
    Ear, Mouth, Shared, Side, World,
    wire::{self, HANDSHAKE},
};
use crate::{
    certificates::{PROBED as ITS_OWN, STRANGER},
    changes::{BACKENDS, Check, Mood, Order, Secrecy},
    orders::{PROBED, PROBED_NAME},
    scenario::{Goodbye, Pace},
};

/// How late something may be where no time passes but on the network.
const SOON: Duration = Duration::from_millis(50);

/// The probes that came to one backend for one check.
#[derive(Clone, Copy, Debug)]
struct Visits {
    count: usize,
    /// When the last one came, and when it ended.
    came: Duration,
    ended: Option<Duration>,
}

/// A check that a cluster has, or had.
#[derive(Clone, Copy, Debug)]
struct Known {
    cluster: usize,
    check: Check,
    /// When the worker dropped it.
    dropped: Option<Duration>,
}

/// What the backends know of the checks.
#[derive(Default)]
pub(super) struct Probes {
    moods: Cell<[Mood; BACKENDS]>,
    /// By their numbers.
    checks: RefCell<BTreeMap<usize, Known>>,
    /// By the number of the check and the backend, since an order changed a cluster.
    visits: RefCell<BTreeMap<(usize, usize), Visits>>,
    /// Which backends listen beside.
    beside: Shared<[bool; BACKENDS]>,
    is_over: Shared<bool>,
    /// When another check took the place of one, until its last probes came.
    replaced: Cell<Option<Duration>>,
    /// The worker was told to stop.
    stops: Cell<bool>,
}

impl Probes {
    pub fn new(moods: [Mood; BACKENDS]) -> Self {
        Probes {
            moods: Cell::new(moods),
            ..Probes::default()
        }
    }

    /// The worker is about to do as `order` says, and may send a probe before it answers.
    pub fn expects(&self, order: Order) {
        if let Order::SetCheck(cluster, check) = order {
            let its = Known {
                cluster,
                check,
                dropped: None,
            };
            self.checks.borrow_mut().insert(check.number, its);
        }
    }

    /// The worker did as `order` says.
    pub fn follow<P: LocalProviders>(&self, world: &World<P>, order: Order) {
        let (cluster, new) = match order {
            Order::SetCheck(cluster, check) => (cluster, Some(check.number)),
            Order::RemoveCheck(cluster)
            | Order::AddCluster(cluster)
            | Order::RemoveCluster(cluster) => (cluster, None),
            Order::AddBackend(..) | Order::RemoveBackend(..) => {
                return self.visits.borrow_mut().clear();
            }
            _ => return,
        };
        self.visits.borrow_mut().clear();
        for (number, its) in self.checks.borrow_mut().iter_mut() {
            if its.cluster == cluster && Some(*number) != new && its.dropped.is_none() {
                its.dropped = Some(now(world));
                if new.is_some() {
                    self.replaced.set(its.dropped);
                }
            }
        }
    }

    pub fn stops(&self) {
        self.stops.set(true);
    }

    /// Have `backend` do as `mood` says, once it listens beside or does not.
    pub async fn turns<P: LocalProviders>(&self, world: &World<P>, backend: usize, mood: Mood) {
        // A probe on its way counts as the check that it left with says, even once another took
        // its place, and nobody would expect what it says of this mood.
        if let Some(replaced) = self.replaced.take() {
            let left = (replaced + SOON).saturating_sub(now(world));
            world.sleep(left).await;
        }
        let mut moods = self.moods.get();
        let before = std::mem::replace(&mut moods[backend], mood);
        self.moods.set(moods);
        // It does not see who comes in vain.
        let sees = |number: &usize| {
            let check = self.checks.borrow()[number].check;
            check.is_heard(before) && check.is_heard(mood)
        };
        self.visits
            .borrow_mut()
            .retain(|(number, its), _| *its != backend || sees(number));
        self.beside.change(|_| {});
        self.is_ready().await;
    }

    /// Wait until who has to listen beside does, and nobody else.
    pub async fn is_ready(&self) {
        let wanted = self.moods.get().map(|mood| mood != Mood::IsShut);
        self.beside.until(|its| *its == wanted).await;
    }

    pub fn end(&self) {
        self.is_over.change(|its| *its = true);
        self.beside.change(|_| {});
    }

    /// Serve the probes that come beside `backend`, whenever it listens there.
    pub async fn serve<P: LocalProviders>(&self, world: &World<P>, backend: usize) {
        let place = world.places.sites.beside_of(backend);
        let network = world.providers.network().clone();
        let mut serving = FuturesUnordered::new();
        let mut is_over = pin!(self.is_over.until(|its| *its).fuse());
        loop {
            let is_shut = |moods: [Mood; BACKENDS]| moods[backend] == Mood::IsShut;
            let mut opens = pin!(self.beside.until(|_| !is_shut(self.moods.get())).fuse());
            select_biased! {
                () = opens => {}
                () = serving.select_next_some() => continue,
                () = is_over => return,
            }
            let listener = network.bind(&place.to_string()).await;
            let listener = listener.expect("a free address");
            self.beside.change(|its| its[backend] = true);
            let mut shuts = pin!(self.beside.until(|_| is_shut(self.moods.get())).fuse());
            loop {
                let mut next = pin!(listener.accept().fuse());
                select_biased! {
                    accepted = next => {
                        let (stream, _) = accepted.expect("a listener accepts");
                        serving.push(async move {
                            let came = now(world);
                            let (ear, mouth) = wire::open(world, Side::Backend, stream, Pace::QUICK);
                            self.meets(backend, came, ear, mouth).await;
                        });
                    }
                    () = serving.select_next_some() => {}
                    () = shuts => break,
                    () = is_over => return,
                }
            }
            drop(listener);
            self.beside.change(|its| its[backend] = false);
        }
    }

    /// Somebody came beside `backend`: only a probe does.
    async fn meets<P: LocalProviders>(
        &self,
        backend: usize,
        came: Duration,
        mut ear: Ear<'_, P>,
        mut mouth: Mouth<P>,
    ) {
        let world = ear.world;
        let mut reader = Reader::new(Kind::Request);
        let first = match ear.hear().await {
            Ok(bytes) => bytes.to_vec(),
            Err(_) => return self.only_connected(world, came),
        };
        // The one that it shows a certificate in, for the whole probe.
        let mood = self.mood(backend);
        if mood == Mood::IsShut {
            // It came right before the listener closes, which resets who waits there.
            return wire::reset(ear, mouth);
        } else if first[0] != HANDSHAKE {
            reader.push(&first);
        } else if matches!(mood, Mood::HangsUp | Mood::Resets) {
            return self.leaves(mood, came, ear, mouth).await;
        } else {
            let shows = match mood {
                Mood::IsAnother => STRANGER,
                _ => ITS_OWN,
            };
            let served = ear.serve(&mut mouth, shows, Goodbye::WithTheEnd, first);
            if served.await.is_err() {
                return self.only_connected(world, came);
            }
        }
        loop {
            match reader.next(|_| false) {
                Ok(Some(Part::Head(head))) => {
                    return self.answers(backend, mood, came, &head, ear, mouth).await;
                }
                Ok(Some(_)) => {}
                Ok(None) => match ear.hear().await {
                    Ok(bytes) => reader.push(bytes),
                    Err(_) if reader.close() => return self.only_connected(world, came),
                    Err(end) => return world.fail("a probe", format!("half a request, {end}")),
                },
                Err(error) => return world.fail("a probe", format!("no HTTP: {error}")),
            }
        }
    }

    /// A probe that connected and left.
    pub fn only_connected<P: LocalProviders>(&self, world: &World<P>, came: Duration) {
        self.is_on_time(world, "a probe that only connects leaves", came, SOON);
    }

    pub fn mood(&self, backend: usize) -> Mood {
        self.moods.get()[backend]
    }

    /// Answer the probe that asks for `head`, as a backend in this `mood` does.
    pub async fn answers<P: LocalProviders>(
        &self,
        backend: usize,
        mood: Mood,
        came: Duration,
        head: &Head,
        mut ear: Ear<'_, P>,
        mut mouth: Mouth<P>,
    ) {
        let world = ear.world;
        let number = number(head).unwrap_or_default();
        let known = self.checks.borrow().get(&number).copied();
        let Some(Known { check, dropped, .. }) = known else {
            return world.fail("a probe", format!("asks for {head:?}"));
        };
        if let Some(dropped) = dropped {
            // It was on its way.
            self.is_on_time(world, "a probe comes behind its check", dropped, SOON);
        }
        self.is_right(world, backend, &check, head);
        let count = self.comes(world, backend, &check, came);
        let answer = match mood {
            Mood::IsShut | Mood::IsAnother => answer(200, count),
            Mood::Says(status) => answer(status, count),
            Mood::Stops => vec![b"HTTP/1.1 2".to_vec()],
            Mood::IsSilent | Mood::HangsUp | Mood::Resets => Vec::new(),
        };
        for part in answer {
            // A worker that knows enough takes the connection with it.
            let _ = mouth.say(world, &part, Pace::QUICK).await;
            world.sleep(Duration::from_millis(1)).await;
        }
        let answered = now(world);
        match mood {
            Mood::Resets | Mood::HangsUp | Mood::Stops => {
                self.leaves(mood, answered, ear, mouth).await;
            }
            Mood::IsSilent => {
                ear.hear_the_end().await;
                let most = Duration::from_secs(check.timeout.into()) + SOON;
                self.is_on_time(world, "a probe without an answer ends", came, most);
            }
            Mood::Says(_) | Mood::IsShut | Mood::IsAnother => {
                ear.hear_the_end().await;
                self.is_on_time(world, "a probe that has its answer leaves", answered, SOON);
            }
        }
        let mut visits = self.visits.borrow_mut();
        if let Some(its) = visits.get_mut(&(number, backend))
            && its.came == came
        {
            its.ended = Some(now(world));
        }
    }

    /// A backend in this `mood` leaves the probe there.
    async fn leaves<P: LocalProviders>(
        &self,
        mood: Mood,
        since: Duration,
        mut ear: Ear<'_, P>,
        mut mouth: Mouth<P>,
    ) {
        if mood == Mood::Resets {
            return wire::reset(ear, mouth);
        }
        let _ = mouth.end(ear.world).await;
        ear.hear_the_end().await;
        self.is_on_time(ear.world, "a probe that was left leaves", since, SOON);
    }

    /// The request is the one of its check.
    fn is_right<P: LocalProviders>(
        &self,
        world: &World<P>,
        backend: usize,
        check: &Check,
        head: &Head,
    ) {
        let sites = &world.places.sites;
        let place = match check.beside {
            true => sites.beside_of(backend),
            false => sites.backends[backend],
        };
        let method = if check.is_brief { "HEAD" } else { "GET" };
        let target = format!("{PROBED}{}", check.number);
        let host = match check.secrecy {
            Secrecy::None => place.to_string(),
            _ => format!("{PROBED_NAME}:{}", place.port()),
        };
        let is_right = head.start == [method, &target, "HTTP/1.1"]
            && head.field("host") == Some(&host)
            && head.field("connection") == Some("close");
        if !is_right || !check.asks {
            world.fail(
                "a probe",
                format!("{head:?} comes to {place} for {check:?}"),
            );
        }
    }

    /// A probe of `check` came to `backend`. It gives how many came before.
    fn comes<P: LocalProviders>(
        &self,
        world: &World<P>,
        backend: usize,
        check: &Check,
        came: Duration,
    ) -> usize {
        let mut visits = self.visits.borrow_mut();
        let before = visits.get(&(check.number, backend)).copied();
        let count = before.map_or(0, |its| its.count + 1);
        visits.insert(
            (check.number, backend),
            Visits {
                count,
                came,
                ended: None,
            },
        );
        drop(visits);
        let Some(before) = before.filter(|_| world.is_exact) else {
            return count;
        };
        let Some(ended) = before.ended else {
            world.fail("a probe", format!("comes to {backend} beside another"));
            return count;
        };
        let since = came - before.came;
        if since + SOON < Duration::from_secs(check.interval.into()) {
            world.fail("a probe", format!("comes {since:?} after another"));
        }
        self.is_on_time(
            world,
            "the next probe comes",
            ended,
            check.longest_rest() + SOON,
        );
        count
    }

    /// `what` happens now, `within` that time of `since`.
    fn is_on_time<P: LocalProviders>(
        &self,
        world: &World<P>,
        what: &str,
        since: Duration,
        within: Duration,
    ) {
        let passed = now(world).saturating_sub(since);
        if world.is_exact && !self.stops.get() && passed > within {
            world.fail("a probe", format!("{what} after {passed:?}"));
        }
    }
}

fn now<P: LocalProviders>(world: &World<P>) -> Duration {
    world.providers.time().now()
}

/// The number of the check that asks for `head`. `None` for what a client asks.
pub(super) fn number(head: &Head) -> Option<usize> {
    head.start[1].strip_prefix(PROBED)?.parse().ok()
}

/// An answer with `status`, in the parts in which it leaves: at once, cut, or behind an
/// interim one.
fn answer(status: u16, count: usize) -> Vec<Vec<u8>> {
    let mut whole = head(
        &format!("HTTP/1.1 {status} Of some kind"),
        &[("content-length", "0".to_owned())],
    );
    match count % 3 {
        0 => vec![whole],
        1 => {
            let rest = whole.split_off(11);
            vec![whole, rest]
        }
        _ => {
            let hint = head("HTTP/1.1 103 Early Hints", &[("link", "</a>".to_owned())]);
            vec![[hint, whole].concat()]
        }
    }
}
