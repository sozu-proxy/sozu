//! The peers of a [`Conversation`].

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    time::Duration,
};

use futures::{
    FutureExt,
    future::{self, LocalBoxFuture},
    io::{AsyncReadExt, AsyncWriteExt, WriteHalf},
};
use moonpool_core::{LocalNetworkProvider, LocalProviders, LocalTcpListener, LocalTimeProvider};
use sozu_command_lib::proto::command::{HardStop, ResponseStatus, SoftStop, request::RequestType};

use super::talk::{PROXY_HEADER, read_proxy_header};
use super::{Ear, Ending, LAST_ACCEPT, Listener, Side, Stream, Worker, World};
use crate::{
    conversation::{Conversation, Does, Expected, Halt, Step, Who},
    scenario::Pace,
};

/// How long a peer that writes in pieces waits between two of them.
const BETWEEN_PIECES: Duration = Duration::from_millis(1);

/// The same, for one that writes until the worker has enough.
const UNTIL_A_CLOSE: Duration = Duration::from_millis(20);

/// Everybody in a conversation.
struct Stage<'a, P: LocalProviders, W> {
    world: &'a World<P>,
    listener: &'a Listener<P>,
    /// `None` once it stopped.
    worker: RefCell<Option<W>>,
    /// Whether a hard stop ended it.
    was_cut: Cell<bool>,
    ears: RefCell<BTreeMap<Who, Listens<'a, P>>>,
    mouths: RefCell<BTreeMap<Who, WriteHalf<Stream<P>>>>,
}

/// The side of a connection that a peer reads.
struct Listens<'a, P: LocalProviders> {
    ear: Ear<'a, P>,
    /// What came, and that no step read.
    held: Vec<u8>,
    ending: Option<Ending>,
}

/// Why a conversation cannot go on.
type Failure = String;

/// Play `conversation`, and give the worker back if it still runs.
pub async fn play<P: LocalProviders, W: Worker>(
    world: &World<P>,
    conversation: &Conversation,
    listener: &Listener<P>,
    worker: W,
) -> Option<W> {
    let stage = Stage {
        world,
        listener,
        worker: RefCell::new(Some(worker)),
        was_cut: Cell::new(false),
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

impl Who {
    fn name(self) -> String {
        match self {
            Who::Client(number) => format!("client {number}"),
            Who::Backend(number) => format!("backend {number}"),
        }
    }
}

impl<'a, P: LocalProviders, W: Worker> Stage<'a, P, W> {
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
                    Step::Order(order) => {
                        let mut worker = self.worker.take().ok_or("the worker stopped")?;
                        let front = self.world.places.front.into();
                        let answer = worker.ask(order(front)).await;
                        self.worker.replace(Some(worker));
                        if answer.status() != ResponseStatus::Ok {
                            return Err(format!("the worker refuses an order: {answer:?}"));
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

    async fn patiently(&self, who: Who, does: &Does) -> Result<(), Failure> {
        let time = self.world.providers.time();
        let done = time
            .timeout(self.world.patience, self.step(who, does))
            .await;
        let why = match done {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(why)) => why,
            Err(_) => "is stuck".to_owned(),
        };
        let does: String = format!("{does:?}").chars().take(100).collect();
        Err(format!("{} {why}, at {does}", who.name()))
    }

    /// Connect a client, or wait for a connection to a backend, unless it is there.
    async fn meet(&self, who: Who) -> Result<(), Failure> {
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
            Who::Backend(_) => {
                let (stream, _) = self.listener.accept().await.expect("a listener accepts");
                (stream, Side::Backend)
            }
        };
        let (read, write) = stream.split();
        let listens = Listens {
            ear: Ear::new(world, side, read, Pace::QUICK),
            held: Vec::new(),
            ending: None,
        };
        self.ears.borrow_mut().insert(who, listens);
        self.mouths.borrow_mut().insert(who, write);
        Ok(())
    }

    async fn step(&self, who: Who, does: &Does) -> Result<(), Failure> {
        self.meet(who).await?;
        match does {
            Does::Connects => Ok(()),
            Does::Sends(bytes, by) => {
                let pace = Pace {
                    writes: *by,
                    pause: BETWEEN_PIECES,
                    ..Pace::QUICK
                };
                let mut mouth = self.mouth(who)?;
                let wrote = self.world.write(&mut mouth, bytes, pace).await;
                self.mouths.borrow_mut().insert(who, mouth);
                wrote.map_err(|error| format!("cannot write: {:?}", error.kind()))
            }
            Does::SendsUntilAClose(size) => {
                let mut mouth = self.mouth(who)?;
                while mouth.write_all(&vec![b'x'; *size]).await.is_ok() {
                    self.world.sleep(UNTIL_A_CLOSE).await;
                }
                self.mouths.borrow_mut().insert(who, mouth);
                Ok(())
            }
            Does::Ends => {
                let mut mouth = self.mouth(who)?;
                let ended = mouth.close().await;
                self.mouths.borrow_mut().insert(who, mouth);
                ended.map_err(|error| format!("cannot end: {:?}", error.kind()))
            }
            Does::Resets => {
                let (listens, mouth) = (self.listens(who)?, self.mouth(who)?);
                let half = listens.ear.half;
                (self.world.reset)(half.reunite(mouth).expect("the halves of one stream"));
                self.world.say(&who.name(), "resets");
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

    fn mouth(&self, who: Who) -> Result<WriteHalf<Stream<P>>, Failure> {
        let mouth = self.mouths.borrow_mut().remove(&who);
        mouth.ok_or_else(|| "is gone".to_owned())
    }

    fn listens(&self, who: Who) -> Result<Listens<'a, P>, Failure> {
        let listens = self.ears.borrow_mut().remove(&who);
        listens.ok_or_else(|| "is gone".to_owned())
    }

    /// Have every connection end, clients first, with nothing that nobody expected.
    async fn finish(&self) -> Result<(), Failure> {
        if self.was_cut.get() {
            return Ok(());
        }
        let open = |ears: &BTreeMap<Who, Listens<P>>| -> Vec<Who> {
            let open = ears.iter().filter(|(_, listens)| listens.ending.is_none());
            open.map(|(who, _)| *who).collect()
        };
        let open = open(&self.ears.borrow());
        for who in open {
            if matches!(who, Who::Client(_)) {
                self.patiently(who, &Does::Ends).await?;
            }
            self.patiently(who, &Does::HearsAClose).await?;
        }
        let time = self.world.providers.time();
        match time.timeout(LAST_ACCEPT, self.listener.accept()).await {
            Ok(_) => Err("the worker opened a connection that no step speaks of".to_owned()),
            Err(_) => Ok(()),
        }
    }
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
                expected.check(&head)?;
                // On mio this port is any free one.
                let port = self.ear.world.places.front.port();
                let port = format!("X-Forwarded-Port: {port}\r\n");
                let head = head.replace(&port, "X-Forwarded-Port: PORT\r\n");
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
            Does::HearsAProxyHeader => {
                while self.held.len() < PROXY_HEADER {
                    self.more().await?;
                }
                let header: Vec<u8> = self.held.drain(..PROXY_HEADER).collect();
                Ok(read_proxy_header(&header))
            }
            Does::HearsNothingFor(time) | Does::HearsNoByteFor(time) => {
                let world = self.ear.world;
                let more = world.providers.time().timeout(*time, self.more()).await;
                match (more, self.held.is_empty()) {
                    (Err(_), true) => Ok(format!("nothing for {time:?}")),
                    (Ok(Err(_)), true) if matches!(does, Does::HearsNoByteFor(_)) => {
                        Ok(format!("nothing for {time:?}"))
                    }
                    (Ok(Err(why)), _) => Err(why),
                    _ => Err(format!("hears {:?}", String::from_utf8_lossy(&self.held))),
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
            Does::HearsTheEnd | Does::HearsAReset | Does::HearsAClose => {
                while self.more().await.is_ok() {}
                if !self.held.is_empty() {
                    let surplus: String = String::from_utf8_lossy(&self.held).into_owned();
                    let surplus: String = surplus.chars().take(200).collect();
                    return Err(format!("hears {surplus:?} before the end"));
                }
                let ending = self.ending.expect("it ended");
                match (does, ending) {
                    (Does::HearsAClose, _) => Ok("a close".to_owned()),
                    (Does::HearsTheEnd, Ending::End) | (Does::HearsAReset, Ending::Reset) => {
                        Ok(ending.to_string())
                    }
                    _ => Err(format!("hears {ending}")),
                }
            }
            _ => unreachable!("{does:?} is no way to listen"),
        }
    }

    /// Hold more bytes.
    async fn more(&mut self) -> Result<(), Failure> {
        let heard = match self.ending {
            Some(ending) => Err(ending),
            None => self.ear.hear().await,
        };
        match heard {
            Ok(bytes) => self.held.extend_from_slice(bytes),
            Err(ending) => {
                self.ending = Some(ending);
                let held: String = String::from_utf8_lossy(&self.held)
                    .chars()
                    .take(200)
                    .collect();
                return Err(format!("hears {ending} behind {held:?}"));
            }
        }
        Ok(())
    }
}

impl Expected {
    fn check(&self, head: &str) -> Result<(), Failure> {
        let is_there = |line: &str| head.split("\r\n").any(|its| its == line);
        let has = |name: &str| {
            let names = head
                .split("\r\n")
                .skip(1)
                .filter_map(|line| line.split_once(':'));
            names
                .into_iter()
                .any(|(its, _)| its.eq_ignore_ascii_case(name))
        };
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
