//! The peers of a worker, on any runtime that gives the traits of `moonpool-core`.

mod calls;
mod changes;
mod flows;
mod frames;
mod http;
mod logs;
mod losses;
mod orders;
mod probes;
mod talk;
mod udp;
mod wire;
mod written;

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    pin::pin,
    rc::Rc,
    task::{Poll, Waker},
    time::Duration,
};

use futures::{
    FutureExt, StreamExt,
    future::{self, join_all},
    select_biased,
    stream::FuturesUnordered,
};
use moonpool_core::{LocalNetworkProvider, LocalProviders, LocalTcpListener, LocalTimeProvider};
use sozu_command_lib::proto::command::{
    Event, ListenerType, QueryMetricsOptions, ResponseStatus, SoftStop, WorkerResponse,
    request::RequestType, response_content::ContentType,
};
use sozu_lib::metrics::names;

use crate::{
    changes::{BACKENDS, FRONTS},
    record::{self, Counters, Log, Record, is_id, plain},
    scenario::{Scenario, Traffic},
};

pub(crate) use flows::proxy_header as proxy_datagram;
pub(crate) use http::{SERVED, refused};
pub(crate) use losses::play as play_losses;
pub use talk::proxy_header;
pub use udp::{Datagrams, Udp};
use wire::{Ear, Ending, Mouth};

pub type Stream<P> = <<P as LocalProviders>::Network as LocalNetworkProvider>::TcpStream;
pub type Listener<P> = <<P as LocalProviders>::Network as LocalNetworkProvider>::TcpListener;

/// How many times a peer pauses in one message.
const PAUSES: usize = 12;

/// How long a connection takes to reach its listener, at the most.
const LAST_ACCEPT: Duration = Duration::from_millis(10);

/// What depends on it over HTTP/2: how many frames carry a body, or open a window for one, and
/// whether a reset comes while the worker reads.
const WHO_IS_FASTER: [&str; 12] = [
    // What the last answers left of it, on the connections to the backend that rest.
    "h2.connection.window_bytes",
    "h2.flow_control_stall",
    "h2.frames.rx.data",
    // One for each frame of a block, and a block is shorter when an answer before it left the
    // same fields in the table.
    "h2.frames.rx.headers",
    "h2.frames.rx.window_update",
    "h2.frames.tx.data",
    "h2.frames.tx.window_update",
    "h2.signal.writable.rearmed.peer_data",
    "h2.signal.writable.rearmed.peer_headers",
    "tcp.read.reset",
    "backend.flow_control.paused",
    "served bytes_in",
];

/// The size of a WINDOW_UPDATE frame.
const OF_A_CREDIT: i64 = 13;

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
    /// The network of the clients that send datagrams, in a run that has some.
    pub senders: Option<Ipv4Addr>,
    pub sites: Sites,
}

/// The other places of a run whose worker is told where to listen and whom to serve.
#[derive(Clone, Copy, Debug)]
pub struct Sites {
    /// Nobody listens there, unless the worker does.
    pub fronts: [SocketAddr; FRONTS],
    /// Each one has a machine of its own.
    pub backends: [SocketAddr; BACKENDS],
    /// The port where each of them may listen beside, for probes only.
    pub beside: u16,
}

impl Sites {
    /// Where `backend` listens beside.
    pub(crate) fn beside_of(&self, backend: usize) -> SocketAddr {
        SocketAddr::new(self.backends[backend].ip(), self.beside)
    }
}

impl Places {
    /// Whose address this is.
    pub(crate) fn name(&self, address: Ipv4Addr) -> Option<&'static str> {
        let is = |place: SocketAddr| place.ip() == address;
        let is_on = |network: Ipv4Addr| network.octets()[..3] == address.octets()[..3];
        if is(self.front) || is(self.sites.fronts[0]) {
            Some("FRONT")
        } else if is_on(self.clients) || self.senders.is_some_and(is_on) {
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
    /// Time only passes while everybody waits, so what takes some is late.
    pub is_exact: bool,
    log: Log,
    heard: Bytes,
    /// Over HTTP/2.
    said: Bytes,
    talks: RefCell<BTreeMap<usize, Rc<Shared<talk::Progress>>>>,
    /// How many heads of an answer came, by client and exchange.
    heads: Shared<BTreeMap<(usize, usize), usize>>,
    /// The id that the worker gave to each request.
    ids: RefCell<BTreeMap<(usize, usize), String>>,
    /// The ids that came in a conversation, in this order.
    named: RefCell<Vec<String>>,
    calls: Shared<calls::Progress>,
    /// An HTTP/2 backend had no answer to what it said for its connection, at rest, when that
    /// one ended: see [`Record::is_torn`].
    is_torn: Cell<bool>,
}

/// How many bytes clients and backends heard, or said.
#[derive(Default)]
struct Bytes {
    clients: Cell<i64>,
    backends: Cell<i64>,
}

/// The worker that a run plays against, seen from its main process.
pub trait Worker {
    /// What it answers to `order`, in the end.
    fn ask(&mut self, order: RequestType) -> impl Future<Output = WorkerResponse>;

    /// The events that it told since the last call. To look at them does not wake it.
    fn news(&mut self) -> Vec<Event>;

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
        counters = metrics(worker).await;
        if is_quiet(&counters) {
            break;
        }
        world.sleep(Duration::from_millis(2)).await;
    }
    counters
}

/// What `worker` counts.
async fn metrics(worker: &mut impl Worker) -> Counters {
    let query = RequestType::QueryMetrics(QueryMetricsOptions::default());
    let answer = worker.ask(query).await.content;
    match answer.and_then(|content| content.content_type) {
        Some(ContentType::WorkerMetrics(metrics)) => record::counters(metrics),
        _ => panic!("a worker answers with its metrics"),
    }
}

/// Play `scenario`. The backends accept on `listener`, or on the ones of the [`Sites`].
pub async fn play<P: LocalProviders, W: Worker>(
    world: &World<P>,
    udp: &impl Udp,
    scenario: &Scenario,
    listener: Listener<P>,
    sites: [Listener<P>; BACKENDS],
    start: impl FnOnce() -> W,
) -> Record {
    let over = Shared::<bool>::default();
    let clients = async {
        let worker = match &scenario.traffic {
            Traffic::Http(clients) => {
                let worker = start();
                let all = clients.iter().enumerate();
                join_all(all.map(|(n, client)| http::client(world, n, client))).await;
                worker
            }
            Traffic::Http2(calls) => {
                let worker = start();
                let all = calls.callers.iter().enumerate();
                join_all(all.map(|(n, caller)| calls::caller(world, n, caller))).await;
                worker
            }
            Traffic::Tcp(_, relays) => {
                let worker = start();
                let all = relays.iter().enumerate();
                let all = all.map(|(n, relay)| talk::client(world, n, relay));
                join_all(all).await;
                worker
            }
            Traffic::Written(conversation) => {
                let left = written::play(world, udp, conversation, &listener, &sites, start).await;
                return match left {
                    Some(worker) => stop(world, worker).await,
                    // Nobody answers for a worker that stopped.
                    None => Counters::default(),
                };
            }
            Traffic::Changed(changes) => {
                return changes::play(world, scenario, changes, &sites, start).await;
            }
            Traffic::Flows(flows) => {
                return flows::play(world, udp, scenario, flows, &listener, start).await;
            }
            Traffic::Losses(_) => unreachable!("only `play_losses` can lose something"),
        };
        let counters = stop(world, worker).await;
        over.change(|over| *over = true);
        counters
    };
    let mut counters = match &scenario.traffic {
        Traffic::Written(_) | Traffic::Changed(_) | Traffic::Flows(_) | Traffic::Losses(_) => {
            clients.await
        }
        Traffic::Http(_) | Traffic::Http2(_) | Traffic::Tcp(..) => {
            let serve = accept(world, scenario, &listener, &over);
            future::join(clients, serve).await.0
        }
    };
    // What the worker says that it sent, less what came. The length of a request depends on
    // the addresses that the worker writes in it, and the one of a cut answer on its client.
    if scenario.traffic.listener() != ListenerType::Tcp {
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
    check_evictions(world, &counters);
    // The 504 of a silent backend comes after `back_timeout`, when the connections that the
    // other calls of its client left at rest close too: the next calls may find them or not,
    // and so may the end.
    if scenario.traffic.shares_connections() || scenario.traffic.has_a_silent_backend() {
        let is_served_in_http2 = scenario.traffic.is_served_in_http2();
        forget_who_shares(world, is_served_in_http2, &mut counters);
        forget_who_rests(world, &mut counters);
    } else if scenario.traffic.has_a_call_given_up() {
        // Its connection rests once the backend speaks again (`Position::hear_backend`, in
        // `crates/proto/src/protocol/mux/mod.rs`), or closes with the client when that one
        // leaves first.
        forget_who_rests(world, &mut counters);
    }
    if scenario.traffic.has_http2() {
        let depends = |name: &str| WHO_IS_FASTER.iter().any(|its| name.ends_with(its));
        counters.retain(|name, _| !depends(name));
        // What a connection sends for itself is counted for the streams it has by then, and
        // the credit for the last answer may leave behind the last of them. Nothing of it is
        // lost: `back_bytes_out` holds every byte.
        if let Some(count) = counters.get_mut("served bytes_out") {
            *count %= OF_A_CREDIT;
        }
    }
    if let Traffic::Http2(_) = scenario.traffic {
        let said = [
            ("bytes_in", &world.said.clients),
            ("back_bytes_in", &world.said.backends),
        ];
        for (name, said) in said {
            if let Some(count) = counters.get_mut(name) {
                *count -= said.get();
            }
        }
    }
    count_resets_once(&mut counters);
    if scenario.resets_behind_an_answer() {
        // Without TLS, only the worker that reads it counts it.
        counters.remove(names::tcp::READ_RESET);
    }
    if scenario.cuts_an_answer() {
        // Before it closes behind such an answer, the worker waits for a client that may
        // still be sending (`ConnectionH1::linger_behind`, in
        // `crates/proto/src/protocol/mux/h1.rs`), and this only counts a close without that
        // wait. An event that the socket has yet to tell is enough for one, so it depends
        // on who is faster.
        counters.remove(names::h2::CLOSE_WITH_ACTIVE_STREAMS);
    }
    if scenario.crosses_an_end() {
        // A worker that has seen the end takes another connection at once. One that has not
        // takes the kept one, and sends the request again once it sees it.
        let depends = [
            names::backend::POOL_HIT,
            names::backend::RETRY_CAPTURES_ARMED,
            names::backend::RETRY_STALE_UPSTREAM,
        ];
        counters.retain(|name, _| !depends.iter().any(|its| name.ends_with(its)));
    }
    if scenario.closes_on_bytes() {
        // The worker counts what it read and wrote until then.
        counters.retain(|name, _| !name.contains("bytes_"));
    }
    // What it read from the backends, less what they said: one that wrote on a connection
    // which was closed meanwhile does not count that.
    let has_unread = counters.get("back_bytes_in").is_some_and(|left| *left != 0);
    Record {
        is_torn: world.is_torn.get() && has_unread,
        ..world.leaves(counters)
    }
}

/// Keep what does not depend on which request finds a connection to a backend at rest, when
/// several clients ask or when those at rest close meanwhile.
///
/// Each request that the worker sends looks for one. A backend may end its connection
/// without a byte of an answer: the worker sends a request again, once, that it wrote on a
/// connection at rest, and gives up one for which it opened the connection. The client
/// hears the same either way.
fn forget_who_shares<P: LocalProviders>(
    world: &World<P>,
    is_served_in_http2: bool,
    counters: &mut Counters,
) {
    let looks = [names::backend::POOL_HIT, names::backend::POOL_MISS];
    let looks: i64 = looks.iter().filter_map(|name| counters.remove(*name)).sum();
    let again = format!("served {}", names::backend::RETRY_STALE_UPSTREAM);
    let again = counters.remove(&again).unwrap_or(0);
    counters.insert("backend.pool.hit or miss".to_owned(), looks - again);
    // A backend that has just ended its connection hears nothing of what comes on it.
    let repeats = world.log.forget_repeats("backend of ");
    let twice: usize = repeats.iter().sum();
    if repeats.iter().any(|count| *count > 1) || twice as i64 > again {
        let why = format!("{again} requests left again, and came again {repeats:?} times");
        world.fail("the worker", why);
    }
    // Only a request on a connection that was at rest is kept for this.
    let kept = counters.remove(names::backend::RETRY_CAPTURES_ARMED);
    if kept.is_some_and(|kept| kept != 0) {
        world.fail("the worker", format!("keeps {kept:?} requests"));
    }
    if is_served_in_http2 {
        // Each connection begins with a few frames of its own.
        for name in [
            "h2.frames.rx.settings",
            "h2.frames.tx.settings",
            "served bytes_out",
        ] {
            counters.remove(name);
        }
    }
}

/// Keep that the gauges of the connections to the backend agree, and not how many are still
/// at rest in the end.
fn forget_who_rests<P: LocalProviders>(world: &World<P>, counters: &mut Counters) {
    let open = [
        names::backend::CONNECTIONS.to_owned(),
        names::backend::POOL_SIZE.to_owned(),
        format!("served {}", names::backend::CONNECTIONS_PER_BACKEND),
    ];
    let open = open.map(|name| counters.remove(&name).unwrap_or(0));
    let idle = counters.remove(names::backend::POOL_IDLE).unwrap_or(0);
    if open.iter().any(|count| *count != open[0]) || idle > open[0] {
        let why = format!("{open:?} connections are open, and {idle} at rest");
        world.fail("the worker", why);
    }
}

/// Each connection that closed at rest did so for one reason. How many there were, and for
/// which one, is not compared ([`Record::difference`]).
fn check_evictions<P: LocalProviders>(world: &World<P>, counters: &Counters) {
    let evicted = names::backend::POOL_EVICTED;
    let all = counters.get(evicted).copied().unwrap_or(0);
    let of_a_reason = |name: &str| name.starts_with(evicted) && name != evicted;
    let reasons = counters.iter().filter(|(name, _)| of_a_reason(name));
    let reasons: i64 = reasons.map(|(_, count)| count).sum();
    if all != reasons {
        let why = format!("closed {all} connections at rest, for {reasons} reasons");
        world.fail("the worker", why);
    }
}

/// Put the resets of clients over TLS together, whoever finds them.
///
/// A client may reset its connection before the worker is done with the turn that sent the last
/// answer. Then the worker reads the reset as it looks for another request. Else an event tells
/// it, and the goodbye that it writes before it closes finds the reset.
fn count_resets_once(counters: &mut Counters) {
    let Some(written) = counters.remove(names::rustls::WRITE_RESET) else {
        return;
    };
    let read = counters.entry(names::rustls::READ_RESET.to_owned());
    *read.or_default() += written;
    // Each of them counts as an error too.
    let errors = counters.remove(names::rustls::WRITE_ERROR).unwrap_or(0) - written;
    if errors != 0 {
        counters.insert(names::rustls::WRITE_ERROR.to_owned(), errors);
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
        // `select!` starts where a number says that all the threads of the process share, so a
        // seed would tell another story beside other tests.
        select_biased! {
            accepted = next => {
                let (stream, _) = accepted.expect("a listener accepts");
                serving.push(async {
                    match &scenario.traffic {
                        Traffic::Http(clients) => http::backend(world, clients, stream).await,
                        Traffic::Http2(calls) => calls::callee(world, calls, stream).await,
                        Traffic::Tcp(proxied, relays) => {
                            talk::backend(world, *proxied, relays, stream).await;
                        }
                        Traffic::Written(_)
                        | Traffic::Changed(_)
                        | Traffic::Flows(_)
                        | Traffic::Losses(_) => {
                            unreachable!("their steps accept")
                        }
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
        is_exact: bool,
    ) -> Self {
        World {
            providers,
            places,
            reset,
            patience,
            is_exact,
            log: Log::default(),
            heard: Bytes::default(),
            said: Bytes::default(),
            talks: RefCell::default(),
            heads: Shared::default(),
            ids: RefCell::default(),
            named: RefCell::default(),
            is_torn: Cell::default(),
            calls: Shared::default(),
        }
    }

    fn say(&self, who: &str, line: impl AsRef<str>) {
        self.log.say(who, self.plain(line.as_ref()));
    }

    /// `text` without what no two runs share.
    fn plain(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for (number, id) in self.named.borrow().iter().enumerate() {
            text = text.replace(id, &format!("ID-{number}"));
        }
        plain(&text, &self.places)
    }

    /// The same for a head of a conversation, where an id has its number from the first head
    /// that has it. So a request and its answer show whether they have the same.
    fn plain_head(&self, head: &str) -> String {
        for word in head.split(|c: char| !c.is_ascii_alphanumeric()) {
            let mut named = self.named.borrow_mut();
            if is_id(word) && named.iter().all(|its| its != word) {
                named.push(word.to_owned());
            }
        }
        self.plain(head)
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

    /// What is left to compare, once everybody left.
    fn leaves(&self, counters: Counters) -> Record {
        let (mut seen, failures) = self.log.take();
        // Those of one client may end in any order.
        let connections = seen.iter_mut();
        let connections = connections.filter(|(who, _)| who.starts_with("connections of "));
        connections.for_each(|(_, lines)| lines.sort());
        Record {
            seen,
            logs: Vec::new(),
            counters,
            failures,
            is_torn: false,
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Client,
    Backend,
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
pub(crate) struct Shared<T> {
    value: RefCell<T>,
    waiting: RefCell<Vec<Waker>>,
}

impl<T> Shared<T> {
    fn new(value: T) -> Self {
        Shared {
            value: RefCell::new(value),
            waiting: RefCell::default(),
        }
    }

    pub(crate) fn change<R>(&self, change: impl FnOnce(&mut T) -> R) -> R {
        let result = change(&mut self.value.borrow_mut());
        self.waiting.take().into_iter().for_each(Waker::wake);
        result
    }

    pub(crate) async fn until(&self, is_so: impl Fn(&T) -> bool) {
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
