//! The peers of a worker, on any runtime that gives the traits of `moonpool-core`.

mod http;
mod talk;
mod written;

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    io::{self, ErrorKind},
    net::{Ipv4Addr, SocketAddr},
    pin::pin,
    rc::Rc,
    task::{Poll, Waker},
    time::Duration,
};

use futures::{
    FutureExt, StreamExt,
    future::{self, join_all},
    io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf},
    select,
    stream::FuturesUnordered,
};
use moonpool_core::{LocalNetworkProvider, LocalProviders, LocalTcpListener, LocalTimeProvider};
use sozu_command_lib::proto::command::{
    QueryMetricsOptions, ResponseStatus, SoftStop, WorkerResponse, request::RequestType,
    response_content::ContentType,
};
use sozu_lib::metrics::names;

use crate::{
    record::{self, Counters, Log, Record, plain},
    scenario::{Pace, Scenario, Traffic},
};

pub(crate) use http::{SERVED, refused};
pub use talk::proxy_header;

pub type Stream<P> = <<P as LocalProviders>::Network as LocalNetworkProvider>::TcpStream;
pub type Listener<P> = <<P as LocalProviders>::Network as LocalNetworkProvider>::TcpListener;

/// How many times a peer pauses in one message.
const PAUSES: usize = 12;

/// How long a connection takes to reach its listener, at the most.
const LAST_ACCEPT: Duration = Duration::from_millis(10);

/// Where everybody is.
#[derive(Clone, Copy, Debug)]
pub struct Places {
    /// Where the worker listens.
    pub front: SocketAddr,
    /// Where the backends do.
    pub backend: SocketAddr,
    /// Where nobody does.
    pub nobody: SocketAddr,
    /// Where the clients come from. Moonpool shows a worker another address of the same
    /// /24 for each connection.
    pub clients: Ipv4Addr,
}

impl Places {
    /// Whose address this is.
    pub(crate) fn name(&self, address: Ipv4Addr) -> Option<&'static str> {
        let is = |place: SocketAddr| place.ip() == address;
        if is(self.front) {
            Some("FRONT")
        } else if address.octets()[..3] == self.clients.octets()[..3] {
            Some("CLIENT")
        } else {
            None
        }
    }
}

/// What the peers stand on.
pub struct World<P: LocalProviders> {
    pub providers: P,
    pub places: Places,
    /// How to reset a connection, which the traits cannot.
    pub reset: Rc<dyn Fn(Stream<P>)>,
    /// How long a peer waits for a worker before it calls it stuck.
    pub patience: Duration,
    log: Log,
    heard: Heard,
    talks: RefCell<BTreeMap<usize, Rc<Shared<talk::Progress>>>>,
    /// How many heads of an answer came, by client and exchange.
    heads: Shared<BTreeMap<(usize, usize), usize>>,
}

/// How many bytes came to each side.
#[derive(Default)]
struct Heard {
    clients: Cell<i64>,
    backends: Cell<i64>,
}

/// The worker that a run plays against, seen from its main process.
pub trait Worker {
    /// What it answers to `order`, in the end.
    fn ask(&mut self, order: RequestType) -> impl Future<Output = WorkerResponse>;

    /// Have it do `order`, without a wait for its answer.
    async fn tell(&mut self, order: RequestType) {
        // The first poll sends it.
        let mut answer = pin!(self.ask(order));
        let _ = futures::poll!(answer.as_mut());
    }

    /// Wait until it stopped.
    fn gone(self) -> impl Future<Output = ()>;
}

/// Have `worker` stop once it knows that no client is left, and give its counters.
async fn stop<P: LocalProviders>(world: &World<P>, mut worker: impl Worker) -> Counters {
    let counters = last_counters(world, &mut worker).await;
    let stopped = worker.ask(RequestType::SoftStop(SoftStop {})).await;
    assert_eq!(stopped.status(), ResponseStatus::Ok, "{stopped:?}");
    worker.gone().await;
    counters
}

/// The counters of `worker`, once it knows that no client is left.
async fn last_counters<P: LocalProviders>(world: &World<P>, worker: &mut impl Worker) -> Counters {
    let mut counters = Counters::default();
    for _ in 0..500 {
        let query = RequestType::QueryMetrics(QueryMetricsOptions::default());
        let answer = worker.ask(query).await.content;
        counters = match answer.and_then(|content| content.content_type) {
            Some(ContentType::WorkerMetrics(metrics)) => record::counters(metrics),
            _ => panic!("a worker answers with its metrics"),
        };
        if is_quiet(&counters) {
            break;
        }
        world.sleep(Duration::from_millis(2)).await;
    }
    counters
}

/// Play `scenario`. The backends accept on `listener`.
pub async fn play<P: LocalProviders>(
    world: &World<P>,
    scenario: &Scenario,
    listener: Listener<P>,
    worker: impl Worker,
) -> Record {
    let over = Shared::<bool>::default();
    let clients = async {
        match &scenario.traffic {
            Traffic::Http(clients) => {
                let all = clients.iter().enumerate();
                join_all(all.map(|(n, client)| http::client(world, n, client))).await;
            }
            Traffic::Tcp(proxied, talks) => {
                let all = talks.iter().enumerate();
                let all = all.map(|(n, (talk, paces))| {
                    talk::client(world, n, *proxied, *talk, paces.client)
                });
                join_all(all).await;
            }
            Traffic::Written(conversation) => {
                let left = written::play(world, conversation, &listener, worker).await;
                return match left {
                    Some(worker) => stop(world, worker).await,
                    // Nobody answers for a worker that stopped.
                    None => Counters::default(),
                };
            }
        }
        let counters = stop(world, worker).await;
        over.change(|over| *over = true);
        counters
    };
    let mut counters = match &scenario.traffic {
        Traffic::Written(_) => clients.await,
        _ => {
            let serve = accept(world, scenario, &listener, &over);
            future::join(clients, serve).await.0
        }
    };
    // What the worker says that it sent, less what came. The length of a request depends on
    // the addresses that the worker writes in it, and the one of a cut answer on its client.
    if scenario.traffic.is_http() {
        // The other cluster that has a backend, in a conversation.
        if let Some(sent) = counters.remove("refused-0 bytes_out") {
            *counters.entry("served bytes_out".to_owned()).or_default() += sent;
        }
        let sent = [
            ("back_bytes_out", &world.heard.backends),
            ("served bytes_out", &world.heard.backends),
            ("bytes_out", &world.heard.clients),
        ];
        for (name, came) in sent {
            if let Some(count) = counters.get_mut(name) {
                *count -= came.get();
            }
        }
    }
    if scenario.cuts_an_answer() {
        // Before it closes behind such an answer, the worker waits for a client that may
        // still be sending (`ConnectionH1::linger_behind`, in
        // `crates/proto/src/protocol/mux/h1.rs`), and this only counts a close without that
        // wait. An event that the socket has yet to tell is enough for one, so it depends
        // on who is faster.
        counters.remove(names::h2::CLOSE_WITH_ACTIVE_STREAMS);
    }
    if scenario.closes_on_bytes() {
        // The worker counts what it read and wrote until then.
        counters.retain(|name, _| !name.contains("bytes_"));
    }
    let (seen, failures) = world.log.take();
    Record {
        seen,
        counters,
        failures,
    }
}

/// Whether the worker counts no client any more.
fn is_quiet(counters: &Counters) -> bool {
    let count = counters.get(names::client::CONNECTIONS);
    count.is_none_or(|count| *count == 0)
}

/// Serve the connections of the worker until it is over, and those that were on their way
/// by then.
async fn accept<P: LocalProviders>(
    world: &World<P>,
    scenario: &Scenario,
    listener: &Listener<P>,
    over: &Shared<bool>,
) {
    let mut serving = FuturesUnordered::new();
    let mut is_over = pin!(
        async {
            over.until(|over| *over).await;
            world.sleep(LAST_ACCEPT).await;
        }
        .fuse()
    );
    loop {
        let mut next = pin!(listener.accept().fuse());
        select! {
            accepted = next => {
                let (stream, _) = accepted.expect("a listener accepts");
                serving.push(async {
                    match &scenario.traffic {
                        Traffic::Http(clients) => http::backend(world, clients, stream).await,
                        Traffic::Tcp(proxied, talks) => {
                            talk::backend(world, *proxied, talks, stream).await;
                        }
                        Traffic::Written(_) => unreachable!("its steps accept"),
                    }
                });
            }
            () = serving.select_next_some() => {}
            () = is_over => break,
        }
    }
    while serving.next().await.is_some() {}
}

impl<P: LocalProviders> World<P> {
    pub fn new(
        providers: P,
        places: Places,
        reset: Rc<dyn Fn(Stream<P>)>,
        patience: Duration,
    ) -> Self {
        World {
            providers,
            places,
            reset,
            patience,
            log: Log::default(),
            heard: Heard::default(),
            talks: RefCell::default(),
            heads: Shared::default(),
        }
    }

    fn say(&self, who: &str, line: impl AsRef<str>) {
        self.log.say(who, plain(line.as_ref(), &self.places));
    }

    /// Say what a right worker never does to its peers.
    fn fail(&self, who: &str, line: impl AsRef<str>) {
        self.say(who, &line);
        self.log.fail(format!("{who}: {}", line.as_ref()));
    }

    /// Say what became of a body.
    fn weigh(&self, who: &str, line: String, body: &Tally) {
        self.say(who, line);
        if let Some(at) = body.wrong {
            self.fail(who, format!("the byte {at} of it is wrong"));
        }
    }

    async fn sleep(&self, time: Duration) {
        let slept = self.providers.time().sleep(time).await;
        slept.expect("time passes");
    }

    /// What `future` gives, unless it takes so long that the worker has to be stuck.
    async fn patiently<T>(&self, who: &str, future: impl Future<Output = T>) -> Option<T> {
        let time = self.providers.time();
        let done = time.timeout(self.patience, future).await.ok();
        if done.is_none() {
            self.fail(who, "is stuck");
        }
        done
    }

    /// Write `bytes`, with pauses.
    async fn write(
        &self,
        to: &mut WriteHalf<Stream<P>>,
        bytes: &[u8],
        pace: Pace,
    ) -> io::Result<()> {
        let mut left = bytes;
        for _ in 0..PAUSES {
            if left.len() <= pace.writes {
                break;
            }
            let (piece, rest) = left.split_at(pace.writes);
            to.write_all(piece).await?;
            left = rest;
            self.sleep(pace.pause).await;
        }
        to.write_all(left).await
    }
}

/// Reads one side of a connection, with pauses.
struct Ear<'a, P: LocalProviders> {
    world: &'a World<P>,
    half: ReadHalf<Stream<P>>,
    pace: Pace,
    since_pause: usize,
    pauses: usize,
    side: Side,
    buffer: Vec<u8>,
}

impl<'a, P: LocalProviders> Ear<'a, P> {
    fn new(world: &'a World<P>, side: Side, half: ReadHalf<Stream<P>>, pace: Pace) -> Self {
        Ear {
            world,
            half,
            pace,
            since_pause: 0,
            pauses: 0,
            side,
            buffer: vec![0; 16 * 1024],
        }
    }

    /// The next bytes, or how the stream ended.
    async fn hear(&mut self) -> Result<&[u8], Ending> {
        self.hear_at_most(usize::MAX).await
    }

    async fn hear_at_most(&mut self, most: usize) -> Result<&[u8], Ending> {
        if self.since_pause >= self.pace.reads && self.pauses < PAUSES {
            self.since_pause = 0;
            self.pauses += 1;
            self.world.sleep(self.pace.pause).await;
        }
        let pace = match self.pauses < PAUSES {
            true => self.pace.reads,
            false => usize::MAX,
        };
        let most = most.min(pace).min(self.buffer.len());
        match self.half.read(&mut self.buffer[..most]).await {
            Ok(0) => Err(Ending::End),
            Ok(size) => {
                self.since_pause += size;
                let heard = match self.side {
                    Side::Client => &self.world.heard.clients,
                    Side::Backend => &self.world.heard.backends,
                };
                heard.set(heard.get() + size as i64);
                Ok(&self.buffer[..size])
            }
            Err(error) if error.kind() == ErrorKind::ConnectionReset => Err(Ending::Reset),
            Err(error) => panic!("a read cannot fail with {error:?}"),
        }
    }

    /// Read until the end, which is all that should come.
    async fn hear_the_end(&mut self) -> String {
        let mut surplus = 0;
        loop {
            match self.hear().await {
                Ok(bytes) => surplus += bytes.len(),
                Err(end) if surplus == 0 => return format!("{end}"),
                Err(end) => return format!("{surplus} bytes too many, then {end}"),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Client,
    Backend,
}

/// How the other side ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    End,
    Reset,
}

impl std::fmt::Display for Ending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Ending::End => "the end of the stream",
            Ending::Reset => "a reset",
        })
    }
}

/// The bytes of a body. The first one is `tag`.
pub(crate) fn speech(tag: u8, size: usize) -> Vec<u8> {
    (0..size).map(|at| letter(tag, at)).collect()
}

fn letter(tag: u8, at: usize) -> u8 {
    ((at * 31 + usize::from(tag)) % 251) as u8
}

/// Compares what comes with a [`speech`].
struct Tally {
    tag: u8,
    size: usize,
    wrong: Option<usize>,
}

impl Tally {
    fn new(tag: u8) -> Self {
        Tally {
            tag,
            size: 0,
            wrong: None,
        }
    }

    fn hear(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if *byte != letter(self.tag, self.size) {
                self.wrong.get_or_insert(self.size);
            }
            self.size += 1;
        }
    }
}

impl std::fmt::Display for Tally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} bytes", self.size)
    }
}

/// A value that tasks of one thread wait on.
#[derive(Default)]
struct Shared<T> {
    value: RefCell<T>,
    waiting: RefCell<Vec<Waker>>,
}

impl<T> Shared<T> {
    fn change(&self, change: impl FnOnce(&mut T)) {
        change(&mut self.value.borrow_mut());
        self.waiting.take().into_iter().for_each(Waker::wake);
    }

    async fn until(&self, is_so: impl Fn(&T) -> bool) {
        future::poll_fn(|cx| {
            if is_so(&self.value.borrow()) {
                return Poll::Ready(());
            }
            self.waiting.borrow_mut().push(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }
}
