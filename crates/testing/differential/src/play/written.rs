//! The peers of a [`Conversation`].

mod datagrams;

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    pin::pin,
    time::Duration,
};

use futures::{
    FutureExt,
    future::{self, Either, LocalBoxFuture},
};
use moonpool_core::{LocalNetworkProvider, LocalProviders, LocalTcpListener, LocalTimeProvider};
use sozu_command_lib::proto::command::{
    CloseSessions, ClosedSessions, Event, EventKind, HardStop, ResponseStatus, SoftStop,
    request::RequestType, response_content::ContentType,
};

use self::datagrams::Sockets;
use super::talk::read_proxy_header;
use super::{
    BACKENDS, Ear, Ending, LAST_ACCEPT, Listener, Mouth, SERVED, Side, Stream, Udp, Worker, World,
    frames::Frames,
    is_quiet, last_counters, metrics, refused,
    wire::{self, Refusal},
};
use crate::{
    conversation::{Act, Conversation, Does, Expected, Front, Halt, Place, Reply, Step, Who},
    scenario::{Pace, Tls},
};

/// How long a peer that writes in pieces waits between two of them.
pub(super) const BETWEEN_PIECES: Duration = Duration::from_millis(1);

/// The same, for one that writes until the worker has enough.
const UNTIL_A_CLOSE: Duration = Duration::from_millis(20);

/// How long the main process waits before it looks for news again.
const BETWEEN_NEWS: Duration = Duration::from_millis(5);

/// Everybody in a conversation.
struct Stage<'a, P: LocalProviders, U: Udp, W> {
    world: &'a World<P>,
    listener: &'a Listener<P>,
    /// The one of the backend that [`Other::Serves`](crate::conversation::Other).
    other: &'a Listener<P>,
    /// `None` where everybody speaks over connections.
    sockets: Option<Sockets<'a, P, U>>,
    /// How a client greets that no step says it of, over TLS.
    greets: Option<Tls>,
    /// `None` once it stopped.
    worker: RefCell<Option<W>>,
    /// Whether a hard stop ended it.
    was_cut: Cell<bool>,
    /// Whether some step hears what it tells.
    is_heard: Cell<bool>,
    /// Whether a connection to a backend may outlive the client that it served.
    may_keep_connections: bool,
    ears: RefCell<BTreeMap<Who, Listens<'a, P>>>,
    mouths: RefCell<BTreeMap<Who, Mouth<P>>>,
}

/// The side of a connection that a peer reads.
pub(super) struct Listens<'a, P: LocalProviders> {
    pub(super) ear: Ear<'a, P>,
    /// What came, and that no step read.
    held: Vec<u8>,
    /// The same for a peer that speaks HTTP/2, where `held` is empty.
    pub(super) frames: Option<Frames>,
    ending: Option<Ending>,
}

/// Why a conversation cannot go on.
pub(super) type Failure = String;

/// Play `conversation`, and give the worker back if it still runs.
pub async fn play<P: LocalProviders, U: Udp, W: Worker>(
    world: &World<P>,
    udp: &U,
    conversation: &Conversation,
    listener: &Listener<P>,
    sites: &[Listener<P>; BACKENDS],
    start: impl FnOnce() -> W,
) -> Option<W> {
    // A probe leaves as the worker starts, and has to find who hears it.
    let sockets = matches!(conversation.front, Front::Udp).then(|| {
        let steps = &conversation.steps;
        Sockets::open(world, udp, steps)
    });
    let mut worker = start();
    let [first, second, _] = sites;
    // A probe of a backend that exchanges datagrams may open a connection.
    let (listener, other) = match sockets {
        Some(_) => (first, second),
        None => (listener, first),
    };
    if sockets.is_some() {
        // The worker opened its own once it answers.
        metrics(&mut worker).await;
    }
    let stage = Stage {
        world,
        listener,
        other,
        sockets,
        greets: matches!(conversation.front, Front::Https).then(|| {
            let mut tls = Tls::default();
            if conversation.speaks_http2 {
                tls.offer.protocols = vec!["h2"];
            }
            tls
        }),
        worker: RefCell::new(Some(worker)),
        was_cut: Cell::new(false),
        is_heard: Cell::new(false),
        may_keep_connections: !matches!(conversation.front, Front::Tcp(_)),
        ears: RefCell::default(),
        mouths: RefCell::default(),
    };
    let played = async {
        stage.follow(&conversation.steps).await?;
        stage.finish().await
    };
    if let Err(failure) = played.await {
        world.log.fail(failure);
        // It stops when nobody is left to give it orders.
        stage.worker.take();
    }
    stage.worker.into_inner()
}

/// The first letters of `text`.
fn start(text: &str) -> String {
    text.chars().take(200).collect()
}

impl Who {
    fn name(self) -> String {
        match self {
            Who::Client(number) => format!("client {number}"),
            Who::Backend(number) => format!("backend {number}"),
            Who::Probe(number) => format!("probe {number}"),
        }
    }
}

impl<'a, P: LocalProviders, U: Udp, W: Worker> Stage<'a, P, U, W> {
    /// Take `steps` one after the other.
    fn follow<'b>(&'b self, steps: &'b [Step]) -> LocalBoxFuture<'b, Result<(), Failure>> {
        async move {
            for step in steps {
                match step {
                    Step::Peer(who, does) => self.patiently(*who, does).await?,
                    Step::Wait(time) => self.world.sleep(*time).await,
                    Step::Both(some, others) => {
                        let both = future::join(self.follow(some), self.follow(others)).await;
                        both.0.and(both.1)?;
                    }
                    Step::Counts(expected) => self.counts(expected).await?,
                    Step::Order(place, order, reply) => {
                        let mut worker = self.worker.take().ok_or("the worker stopped")?;
                        let places = &self.world.places;
                        let place = match (place, &self.sockets) {
                            (Place::Front, None) => places.front,
                            (Place::Front, Some(_)) => places.sites.fronts[0],
                            (Place::Backend, None) => places.backend,
                            (Place::Backend, Some(_)) => places.sites.backends[0],
                        };
                        let answer = worker.ask(order(place.into())).await;
                        self.worker.replace(Some(worker));
                        let content = answer.content.as_ref();
                        let content = content.and_then(|its| its.content_type.as_ref());
                        let is_right = match reply {
                            Reply::Yes => answer.status() == ResponseStatus::Ok,
                            Reply::No => answer.status() == ResponseStatus::Failure,
                            Reply::With(is_it) => content.is_some_and(is_it),
                        };
                        if !is_right {
                            return Err(format!("{answer:?} answers an order"));
                        }
                    }
                    Step::Tells(expected) => self.tells(expected).await?,
                    Step::NobodyComesFor(time) => {
                        let clock = self.world.providers.time();
                        if clock.timeout(*time, self.accept()).await.is_ok() {
                            return Err("the worker opens a connection too soon".to_owned());
                        }
                    }
                    Step::Stop(halt, meanwhile) => {
                        let mut worker = self.worker.take().ok_or("the worker stopped")?;
                        self.was_cut.set(*halt == Halt::Hard);
                        let order = match halt {
                            Halt::Soft => RequestType::SoftStop(SoftStop {}),
                            Halt::Hard => RequestType::HardStop(HardStop {}),
                        };
                        worker.tell(order).await;
                        self.worker.replace(Some(worker));
                        self.follow(meanwhile).await?;
                        // A stop in these steps is over by now.
                        let Some(worker) = self.worker.take() else {
                            continue;
                        };
                        let time = self.world.providers.time();
                        let gone = time.timeout(self.world.patience, worker.gone()).await;
                        gone.map_err(|_| "the worker does not stop")?;
                    }
                }
            }
            Ok(())
        }
        .boxed_local()
    }

    /// Have the worker, which knows of no client any more, close the sessions of the clusters
    /// that have a backend.
    async fn close_sessions(&self) -> Result<(), Failure> {
        let Some(mut worker) = self.worker.take() else {
            return Ok(());
        };
        // A session whose client already heard the end may still wait for its deadline.
        let time = self.world.providers.time();
        let since = time.now();
        while !is_quiet(&last_counters(self.world, &mut worker).await)
            && time.now() - since < self.world.patience
        {}
        let mut wrong = None;
        for cluster_id in [SERVED.to_owned(), refused(0)] {
            let answer = worker.ask(RequestType::CloseSessions(CloseSessions {
                cluster_id,
                ..Default::default()
            }));
            let answer = answer.await;
            let content = answer.content.as_ref();
            let content = content.and_then(|its| its.content_type.as_ref());
            if !content.is_some_and(closed_nobody) {
                wrong = Some(format!("the worker has sessions of nobody: {answer:?}"));
            }
        }
        self.worker.replace(Some(worker));
        wrong.map_or(Ok(()), Err)
    }

    /// Hear of so many of what the worker counts.
    async fn counts(&self, expected: &[(&'static str, i64)]) -> Result<(), Failure> {
        let time = self.world.providers.time();
        let since = time.now();
        loop {
            let mut worker = self.worker.take().ok_or("the worker stopped")?;
            let counters = metrics(&mut worker).await;
            self.worker.replace(Some(worker));
            let count = |name: &str| counters.get(name).copied().unwrap_or(0);
            let wrong = expected.iter().find(|(name, its)| count(name) != *its);
            let Some((name, its)) = wrong else {
                return Ok(());
            };
            if time.now() - since > self.world.patience {
                return Err(format!(
                    "the worker counts {} {name}, not {its}",
                    count(name)
                ));
            }
            self.world.sleep(BETWEEN_NEWS).await;
        }
    }

    /// Hear of what happened to the backends.
    async fn tells(&self, expected: &[EventKind]) -> Result<(), Failure> {
        self.is_heard.set(true);
        let time = self.world.providers.time();
        let since = time.now();
        let mut told = Vec::new();
        loop {
            let news = self.worker.borrow_mut().as_mut().map(Worker::news);
            let news = news.ok_or("the worker stopped")?;
            told.extend(news.iter().map(Event::kind));
            if told == expected {
                return Ok(());
            }
            if !expected.starts_with(&told) || time.now() - since > self.world.patience {
                return Err(format!("the worker tells {told:?}, not {expected:?}"));
            }
            self.world.sleep(BETWEEN_NEWS).await;
        }
    }

    async fn patiently(&self, who: Who, does: &Does) -> Result<(), Failure> {
        let time = self.world.providers.time();
        let patience = self.world.patience + does.takes();
        let done = time.timeout(patience, self.step(who, does)).await;
        let why = match done {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(why)) => why,
            Err(_) => "is stuck".to_owned(),
        };
        let does: String = format!("{does:?}").chars().take(100).collect();
        Err(format!("{} {why}, at {does}", who.name()))
    }

    /// Connect a client, or wait for a connection to a backend, unless it is there.
    async fn meet(&self, who: Who, does: &Does) -> Result<(), Failure> {
        if self.ears.borrow().contains_key(&who) {
            return Ok(());
        }
        let world = self.world;
        let (stream, side) = match who {
            Who::Client(_) => {
                let front = world.places.front.to_string();
                let stream = world.providers.network().connect(&front).await;
                let stream =
                    stream.map_err(|error| format!("cannot connect: {:?}", error.kind()))?;
                (stream, Side::Client)
            }
            Who::Backend(_) | Who::Probe(_) => {
                let (stream, is_first) = self.accept().await;
                if !is_first {
                    world.say(&who.name(), "is the other one");
                }
                (stream, Side::Backend)
            }
        };
        let (ear, mouth) = wire::open(world, side, stream, Pace::QUICK);
        let listens = Listens {
            ear,
            held: Vec::new(),
            frames: None,
            ending: None,
        };
        self.ears.borrow_mut().insert(who, listens);
        self.mouths.borrow_mut().insert(who, mouth);
        match &self.greets {
            Some(tls) if side == Side::Client && !does.comes_before_tls() => {
                self.greet(who, tls).await?.map_err(|why| why.to_string())
            }
            _ => Ok(()),
        }
    }

    /// The next connection to a backend, and whether it came to the first one of `served`.
    async fn accept(&self) -> (Stream<P>, bool) {
        let (first, other) = (self.listener.accept(), self.other.accept());
        let (accepted, is_first) = match future::select(pin!(first), pin!(other)).await {
            Either::Left((accepted, _)) => (accepted, true),
            Either::Right((accepted, _)) => (accepted, false),
        };
        (accepted.expect("a listener accepts").0, is_first)
    }

    /// Go through the handshake of `tls`. When one side refuses the other, the worker has to
    /// close the connection.
    async fn greet(&self, who: Who, tls: &Tls) -> Result<Result<(), Refusal>, Failure> {
        let (mut listens, mut mouth) = (self.listens(who)?, self.mouth(who)?);
        let greeted = listens.ear.greet(&mut mouth, tls).await;
        let greeted = match greeted {
            Ok(agreed) => {
                self.world.say(&who.name(), agreed);
                Ok(())
            }
            Err(refusal) => {
                self.world.say(&who.name(), refusal.to_string());
                while listens.more().await.is_ok() {}
                self.world.say(&who.name(), "a close");
                Err(refusal)
            }
        };
        self.ears.borrow_mut().insert(who, listens);
        self.mouths.borrow_mut().insert(who, mouth);
        Ok(greeted)
    }

    async fn step(&self, who: Who, does: &Does) -> Result<(), Failure> {
        if let (Some(sockets), Who::Client(_) | Who::Backend(_)) = (&self.sockets, who) {
            let line = sockets.step(who, does).await?;
            self.world.say(&who.name(), line);
            return Ok(());
        }
        if matches!(does, Does::ConnectsInVain) {
            return match self.meet(who, does).await {
                Ok(()) => Err("finds somebody".to_owned()),
                Err(why) => {
                    self.world.say(&who.name(), why);
                    Ok(())
                }
            };
        }
        self.meet(who, does).await?;
        match does {
            Does::Connects => Ok(()),
            Does::Greets(tls) => self.greet(who, tls).await?.map_err(|why| why.to_string()),
            Does::GreetsInVain(tls, told) => match self.greet(who, tls).await? {
                Ok(()) => Err("is not refused".to_owned()),
                Err(why) if why.to_string() == *told => Ok(()),
                Err(why) => Err(format!("{why}, not {told:?}")),
            },
            Does::Sends(bytes, by) => {
                let pace = Pace {
                    writes: *by,
                    pause: BETWEEN_PIECES,
                    ..Pace::QUICK
                };
                let mut mouth = self.mouth(who)?;
                let wrote = mouth.say(self.world, bytes, pace).await;
                self.mouths.borrow_mut().insert(who, mouth);
                wrote.map_err(|error| format!("cannot write: {:?}", error.kind()))
            }
            Does::SendsUntilAClose(size) => {
                let mut mouth = self.mouth(who)?;
                let bytes = vec![b'x'; *size];
                while mouth.say(self.world, &bytes, Pace::QUICK).await.is_ok() {
                    self.world.sleep(UNTIL_A_CLOSE).await;
                }
                self.mouths.borrow_mut().insert(who, mouth);
                Ok(())
            }
            Does::Ends | Does::EndsAtOnce | Does::SaysGoodbye | Does::SaysNonsense => {
                let mut mouth = self.mouth(who)?;
                let ended = match does {
                    Does::EndsAtOnce => mouth.end_at_once().await,
                    Does::SaysGoodbye => mouth.say_goodbye(self.world).await,
                    Does::SaysNonsense => mouth.say_nonsense(self.world).await,
                    _ => mouth.end(self.world).await,
                };
                self.mouths.borrow_mut().insert(who, mouth);
                ended.map_err(|error| format!("cannot end: {:?}", error.kind()))
            }
            Does::Resets => {
                let (listens, mouth) = (self.listens(who)?, self.mouth(who)?);
                wire::reset(listens.ear, mouth);
                self.world.say(&who.name(), "resets");
                Ok(())
            }
            Does::Acts(stream, act) => {
                let (mut listens, mut mouth) = (self.listens(who)?, self.mouth(who)?);
                if listens.frames.is_none() {
                    let (settings, style) = match act {
                        Act::Speaks(settings, style) => (*settings, *style),
                        _ => Default::default(),
                    };
                    let (side, is_secure) = match who {
                        Who::Client(_) => (Side::Client, self.greets.is_some()),
                        Who::Backend(_) | Who::Probe(_) => (Side::Backend, false),
                    };
                    listens.frames = Some(Frames::new(side, is_secure, settings, style));
                }
                let heard = listens.act(&mut mouth, *stream, act).await;
                self.ears.borrow_mut().insert(who, listens);
                self.mouths.borrow_mut().insert(who, mouth);
                if let Some(heard) = heard? {
                    self.world.say(&who.name(), heard);
                }
                Ok(())
            }
            _ => {
                let mut listens = self.listens(who)?;
                let heard = listens.listen(does).await;
                self.ears.borrow_mut().insert(who, listens);
                self.world.say(&who.name(), heard?);
                Ok(())
            }
        }
    }

    fn mouth(&self, who: Who) -> Result<Mouth<P>, Failure> {
        let mouth = self.mouths.borrow_mut().remove(&who);
        mouth.ok_or_else(|| "is gone".to_owned())
    }

    fn listens(&self, who: Who) -> Result<Listens<'a, P>, Failure> {
        let listens = self.ears.borrow_mut().remove(&who);
        listens.ok_or_else(|| "is gone".to_owned())
    }

    /// Have every connection end, clients first, with nothing that nobody expected. The worker
    /// may keep those that serve nobody any more, for whoever comes next, until it closes the
    /// sessions of their clusters. There is no session left then.
    async fn finish(&self) -> Result<(), Failure> {
        if self.was_cut.get() {
            return Ok(());
        }
        let open = |ears: &BTreeMap<Who, Listens<P>>| -> Vec<Who> {
            let open = ears.iter().filter(|(_, listens)| listens.ending.is_none());
            open.map(|(who, _)| *who).collect()
        };
        let (clients, backends): (Vec<Who>, Vec<Who>) = open(&self.ears.borrow())
            .into_iter()
            .partition(|who| matches!(who, Who::Client(_)));
        for who in clients {
            self.patiently(who, &Does::Ends).await?;
            self.patiently(who, &Does::HearsAClose).await?;
        }
        if !backends.is_empty() && self.may_keep_connections {
            self.close_sessions().await?;
        }
        for who in backends {
            self.patiently(who, &Does::HearsAClose).await?;
        }
        let time = self.world.providers.time();
        let last = time.timeout(LAST_ACCEPT, self.accept()).await;
        if last.is_ok() {
            return Err("the worker opened a connection that no step speaks of".to_owned());
        }
        if let Some(sockets) = &self.sockets {
            sockets.finish()?;
        }
        if let (true, Some(worker)) = (self.is_heard.get(), &mut *self.worker.borrow_mut())
            && let Some(event) = worker.news().first()
        {
            return Err(format!("the worker tells {:?} too", event.kind()));
        }
        Ok(())
    }
}

/// Whether the answer to an order to close sessions says that there was none.
fn closed_nobody(content: &ContentType) -> bool {
    let nobody = ClosedSessions {
        closed: 0,
        draining: 0,
    };
    matches!(content, ContentType::ClosedSessions(closed) if *closed == nobody)
}

impl<P: LocalProviders> Listens<'_, P> {
    /// Hear what `does` says, and put it in words.
    async fn listen(&mut self, does: &Does) -> Result<String, Failure> {
        match does {
            Does::HearsHead(expected) => {
                let end = loop {
                    let end = self.held.windows(4).position(|four| four == b"\r\n\r\n");
                    if let Some(at) = end {
                        break at + 4;
                    }
                    self.more().await?;
                };
                let head: Vec<u8> = self.held.drain(..end).collect();
                let head = String::from_utf8_lossy(&head).into_owned();
                // On mio this port is any free one.
                let world = self.ear.world;
                let port = format!("X-Forwarded-Port: {}\r\n", world.places.front.port());
                let head = head.replace(&port, "X-Forwarded-Port: PORT\r\n");
                let head = world.plain_head(&head);
                expected.check(&head)?;
                Ok(head.trim_end().replace("\r\n", " | "))
            }
            Does::Hears(bytes) => {
                while self.held.len() < bytes.len() {
                    self.more().await?;
                }
                let same = self
                    .held
                    .iter()
                    .zip(bytes)
                    .position(|(its, mine)| its != mine);
                if let Some(at) = same {
                    let wrong = self.held[at..].iter().take(60).copied().collect::<Vec<_>>();
                    let wrong = String::from_utf8_lossy(&wrong).into_owned();
                    return Err(format!("hears {wrong:?} at the byte {at}"));
                }
                self.held.drain(..bytes.len());
                Ok(format!("{} bytes, as expected", bytes.len()))
            }
            Does::HearsUpTo(bytes) => {
                let is_there = |held: &[u8]| held.windows(bytes.len()).position(|its| its == bytes);
                let at = loop {
                    match is_there(&self.held) {
                        Some(at) => break at,
                        None => self.more().await?,
                    }
                };
                self.held.drain(..at + bytes.len());
                Ok(format!("{} bytes, as expected, behind others", bytes.len()))
            }
            Does::HearsSomething => {
                while self.held.is_empty() {
                    self.more().await?;
                }
                self.held.clear();
                Ok("some bytes".to_owned())
            }
            Does::HearsAProxyHeader => loop {
                if let Some((said, length)) = read_proxy_header(&self.held) {
                    self.held.drain(..length);
                    break Ok(said);
                }
                self.more().await?;
            },
            Does::HearsNothingFor(time) | Does::HearsNoByteFor(time) => {
                let world = self.ear.world;
                // What a side acknowledges by itself is nothing.
                let more = async {
                    while self.held.is_empty() && self.frames.as_ref().is_none_or(Frames::is_empty)
                    {
                        self.more().await?;
                    }
                    Ok(())
                };
                let more = world.providers.time().timeout(*time, more).await;
                let (_, left) = self.left();
                match (more, left.is_empty()) {
                    (Err(_), true) => Ok(format!("nothing for {time:?}")),
                    (Ok(Err(_)), true) if matches!(does, Does::HearsNoByteFor(_)) => {
                        Ok(format!("nothing for {time:?}"))
                    }
                    (Ok(Err(why)), _) => Err(why),
                    _ => Err(format!("hears {left:?}")),
                }
            }
            Does::HearsAPage => {
                while self.more().await.is_ok() {}
                let page = String::from_utf8_lossy(&self.held).into_owned();
                self.held.clear();
                Ok(format!("{page:?}, then {}", self.ending.expect("it ended")))
            }
            Does::HearsAnything => {
                while self.more().await.is_ok() {
                    self.held.clear();
                }
                Ok("some bytes, then a close".to_owned())
            }
            Does::HearsAHeadAtMost(expected) => {
                while self.more().await.is_ok() {}
                let held = String::from_utf8_lossy(&self.held).into_owned();
                self.held.clear();
                if !held.is_empty() {
                    expected.check(&held)?;
                    if held.find("\r\n\r\n") != Some(held.len() - 4) {
                        return Err(format!("hears {:?}, not one head", start(&held)));
                    }
                }
                match self.ending.expect("it ended") {
                    Ending::End => Ok("a head at most, then the end".to_owned()),
                    ending => Err(format!("hears {ending}")),
                }
            }
            Does::HearsTheEnd | Does::HearsAReset | Does::HearsAClose | Does::HearsTheAlert(_) => {
                while self.more().await.is_ok() {}
                let (goodbyes, left) = self.left();
                if !left.is_empty() {
                    return Err(format!("hears {:?} before the end", start(&left)));
                }
                let ending = self.ending.expect("it ended");
                match (does, ending) {
                    (Does::HearsAClose, _) => Ok(goodbyes + "a close"),
                    (Does::HearsTheEnd, Ending::End) | (Does::HearsAReset, Ending::Reset) => {
                        Ok(goodbyes + &ending.to_string())
                    }
                    (Does::HearsTheAlert(its), Ending::Alert(alert)) if *its == alert => {
                        Ok(ending.to_string())
                    }
                    _ => Err(format!("hears {ending}")),
                }
            }
            _ => unreachable!("{does:?} is no way to listen"),
        }
    }

    /// What came and no step heard, in words, behind the goodbyes of HTTP/2 there.
    fn left(&mut self) -> (String, String) {
        match &mut self.frames {
            Some(frames) => {
                let (goodbyes, left) = frames.is_left();
                (goodbyes, left.join(", "))
            }
            None => (
                String::new(),
                String::from_utf8_lossy(&self.held).into_owned(),
            ),
        }
    }

    /// Hold more bytes.
    pub(super) async fn more(&mut self) -> Result<(), Failure> {
        let heard = match self.ending {
            Some(ending) => Err(ending),
            None => self.ear.hear().await,
        };
        match heard {
            Ok(bytes) => {
                self.held.extend_from_slice(bytes);
                if let Some(frames) = &mut self.frames {
                    frames.receive(&mut self.held)?;
                }
            }
            Err(ending) => {
                self.ending = Some(ending);
                let held = start(&String::from_utf8_lossy(&self.held));
                return Err(format!("hears {ending} behind {held:?}"));
            }
        }
        Ok(())
    }
}

impl Does {
    /// How long it takes at most when the worker does its part at once.
    fn takes(&self) -> Duration {
        const A_BYTE: Duration = Duration::from_micros(10);
        let many = |count: usize, each| each * u32::try_from(count).expect("few bytes");
        match self {
            Does::HearsNothingFor(time) | Does::HearsNoByteFor(time) => *time,
            Does::Sends(bytes, at_once) => {
                many(bytes.len(), A_BYTE) + many(bytes.len() / at_once, BETWEEN_PIECES)
            }
            Does::Hears(bytes)
            | Does::HearsUpTo(bytes)
            | Does::Acts(
                _,
                Act::Body(bytes, _) | Act::BodyUntilAClose(bytes) | Act::HearsBody(bytes),
            ) => many(bytes.len(), A_BYTE),
            _ => Duration::ZERO,
        }
    }
}

impl Expected {
    pub(super) fn check(&self, head: &str) -> Result<(), Failure> {
        let lines = || {
            head.split("\r\n")
                .skip(1)
                .filter_map(|line| Some((line, line.split_once(':')?.0)))
        };
        // The only one of its name.
        let is_there = |line: &str| {
            let name = line.split(':').next().unwrap_or_default();
            let its = lines().filter(|(_, its)| its.eq_ignore_ascii_case(name));
            its.map(|(line, _)| line).eq([line])
        };
        let has = |name: &str| lines().any(|(_, its)| its.eq_ignore_ascii_case(name));
        if !head.starts_with(self.start) {
            return Err(format!("hears {head:?}, not {:?}", self.start));
        }
        if let Some(line) = self.with.iter().find(|line| !is_there(line)) {
            return Err(format!("does not hear {line:?} in {head:?}"));
        }
        if let Some(name) = self.without.iter().find(|name| has(name)) {
            return Err(format!("hears the field {name} in {head:?}"));
        }
        Ok(())
    }
}
