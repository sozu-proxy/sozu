//! Conversations written step by step, where a [`Scenario`](crate::Scenario) that a seed
//! draws could miss the one case that matters.

use std::time::Duration;

use rustls::AlertDescription;
use sozu_command_lib::proto::command::{
    EventKind, ServerConfig, SocketAddress, request::RequestType, response_content::ContentType,
};
use sozu_sim::{
    peer::{
        Chat,
        http2::{Settings, Style},
    },
    tls::{Offer, TlsClient},
};

use crate::{
    orders::remove_backend,
    scenario::{Goodbye, Proxied, Timeouts, Tls},
};

/// What some clients, some backends and the main process do, in this order. A step starts
/// once the one before is over, so nothing depends on who is faster.
///
/// A client connects at its first step. The backend `n` is the `n`th connection that the
/// worker opens, and its first step waits for it. Behind the last step the clients end
/// their streams, and the worker has to close every connection, with nothing before it: to a
/// backend, at the latest when it is told to close the sessions of the clusters. A
/// connection that no step speaks of is a failure too. So a conversation where a backend is
/// never named shows that the worker connected to none.
#[derive(Clone, Debug)]
pub struct Conversation {
    /// What `ci/parity/behaviours/` calls it.
    pub name: &'static str,
    pub(crate) front: Front,
    /// Whether clients say so in the handshake of TLS, and the listener takes them without it.
    pub(crate) speaks_http2: bool,
    /// Whether the backends do.
    pub(crate) is_served_in_http2: bool,
    pub(crate) timeouts: Timeouts,
    /// Whether a step only comes once a deadline of the worker is over.
    pub(crate) waits_for_a_deadline: bool,
    /// What changes in the configuration of the worker.
    pub(crate) change: fn(&mut RequestType),
    pub(crate) refused: Refused,
    /// The backends that `served` has beside its first one, which come behind it.
    pub(crate) others: Vec<Other>,
    /// What the worker has that no order gives.
    pub(crate) has: fn(&mut ServerConfig),
    /// How often the worker looks for sessions where nothing happens, in seconds.
    pub(crate) looks_for_zombies: Option<u32>,
    pub(crate) arrives_whole: bool,
    /// What each line of the access log has, or that nobody looks.
    pub(crate) logs: Option<Vec<&'static str>>,
    /// What the worker counted once nobody is left.
    pub(crate) counts: Vec<(&'static str, i64)>,
    pub(crate) steps: Vec<Step>,
}

/// One more backend of the host `served`. A cluster gives each of its backends a turn, and the
/// next one the turn of a backend that refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Other {
    /// It serves, at an address of its own.
    Serves,
    /// It refuses a connection, since nobody listens there.
    Refuses,
}

/// What the backend of the host `refused-0` does with a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// It refuses it, since nobody listens there.
    AtOnce,
    /// It never answers: its queue is full, and it accepts nobody.
    Never,
    /// It takes it, since it listens where the one of `served` does.
    NotAtAll,
}

/// What the worker listens for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Front {
    /// The host `served` has a backend, and `refused-0` the one that [`Refused`] says.
    Http,
    /// The same, over TLS.
    Https,
    Tcp(Proxied),
    /// Datagrams.
    Udp,
}

/// A conversation on an HTTP listener.
pub fn http(name: &'static str, steps: Vec<Step>) -> Conversation {
    Conversation {
        name,
        front: Front::Http,
        speaks_http2: false,
        is_served_in_http2: false,
        timeouts: Timeouts {
            front: 60,
            back: 30,
            request: 10,
        },
        waits_for_a_deadline: false,
        change: |_| {},
        refused: Refused::AtOnce,
        has: |_| {},
        looks_for_zombies: None,
        arrives_whole: false,
        others: Vec::new(),
        logs: None,
        counts: Vec::new(),
        steps,
    }
}

/// The same on an HTTPS listener. Before its first step a client goes through the handshake
/// of [`Offer::to`] with the host `served`, unless this step is about the handshake.
pub fn https(name: &'static str, steps: Vec<Step>) -> Conversation {
    Conversation {
        front: Front::Https,
        ..http(name, steps)
    }
}

/// A conversation with clients that speak HTTP/2 without TLS. What they do is said by
/// [`Who::on`], and one that never does it speaks HTTP/1.1.
pub fn http2(name: &'static str, steps: Vec<Step>) -> Conversation {
    Conversation {
        speaks_http2: true,
        ..http(name, steps)
    }
}

/// The same over TLS, where the client offers nothing else.
pub fn https2(name: &'static str, steps: Vec<Step>) -> Conversation {
    Conversation {
        front: Front::Https,
        ..http2(name, steps)
    }
}

/// A conversation on a TCP listener.
pub fn tcp(name: &'static str, proxied: Proxied, steps: Vec<Step>) -> Conversation {
    Conversation {
        front: Front::Tcp(proxied),
        ..http(name, steps)
    }
}

/// A conversation on a UDP listener, whose cluster has the first backend. Here a peer has a
/// socket instead of a connection: a backend from the start, a client from its first step.
///
/// - The backend `n` is the `n`th machine, not the `n`th connection. It sends to whoever sent
///   it the last datagram that it heard.
/// - What a peer [`sends`](Who::sends) is one datagram, and it [`hears`](Who::hears) one, or
///   what is behind the header of one.
/// - One that [`ends`](Who::ends) closes its socket, and has another at its next step.
/// - The clients 0 and 1 share an address, 2 and 3 another one of the same /28, and the next
///   ones are in another /28.
pub fn udp(name: &'static str, steps: Vec<Step>) -> Conversation {
    Conversation {
        front: Front::Udp,
        ..http(name, steps)
    }
}

impl Conversation {
    /// With these deadlines, in seconds.
    pub fn within(mut self, front: u32, back: u32, request: u32) -> Self {
        self.timeouts = Timeouts {
            front,
            back,
            request,
        };
        self.waits_for_a_deadline = true;
        self
    }

    /// With a step that only comes once a deadline of the worker is over. On Moonpool every step
    /// of the others has to follow at once, or the worker missed an event.
    pub fn waits_for_a_deadline(mut self) -> Self {
        self.waits_for_a_deadline = true;
        self
    }

    /// Behind `step`.
    pub fn after(mut self, step: Step) -> Self {
        self.steps.insert(0, step);
        self
    }

    /// With backends that speak HTTP/2.
    pub fn served_in_http2(mut self) -> Self {
        self.is_served_in_http2 = true;
        self
    }

    /// With a backend for the host `refused-0` too.
    pub fn where_every_host_is_served(mut self) -> Self {
        self.refused = Refused::NotAtAll;
        self
    }

    /// With a worker that closes a session where nothing happened for so many seconds.
    pub fn where_zombies_last(mut self, seconds: u32) -> Self {
        self.looks_for_zombies = Some(seconds);
        self.waits_for_a_deadline = true;
        self
    }

    /// On a network that brings each write in one part. They all do on real sockets, and one
    /// in two at most does on Moonpool.
    pub fn where_a_write_arrives_whole(mut self) -> Self {
        self.arrives_whole = true;
        self
    }

    /// With a backend for the host `refused-0` that never accepts a connection.
    pub fn where_a_host_never_accepts(mut self) -> Self {
        self.refused = Refused::Never;
        self
    }

    /// With these backends for the host `served` too.
    pub fn beside(mut self, others: &[Other]) -> Self {
        self.others = others.to_vec();
        self
    }

    /// With an access log that has as many lines as `parts`, and each of them in one line.
    pub fn is_logged(mut self, parts: &[&'static str]) -> Self {
        self.logs = Some(parts.to_vec());
        self
    }

    /// With these counters and gauges, once nobody is left. One that a cluster has starts with
    /// the name of the cluster, and one that is not there is 0. When a connection to a backend
    /// is still open, an order closes those at rest first, and each of them counts as
    /// `backend.pool.evicted.ordered`.
    pub fn ends_with_counts(mut self, counts: &[(&'static str, i64)]) -> Self {
        self.counts = counts.to_vec();
        self
    }

    /// With a worker that is configured otherwise: `change` sees each order.
    pub fn where_the_worker(mut self, change: fn(&mut RequestType)) -> Self {
        self.change = change;
        self
    }

    /// With a worker that has other limits.
    pub fn where_the_worker_has(mut self, has: fn(&mut ServerConfig)) -> Self {
        self.has = has;
        self
    }
}

impl Step {
    /// Whether a peer that takes this step, or one inside it, does something that `is_it`.
    pub(crate) fn has(&self, is_it: fn(&Does) -> bool) -> bool {
        let any = |steps: &[Step]| steps.iter().any(|step| step.has(is_it));
        match self {
            Step::Peer(_, does) => is_it(does),
            Step::Both(some, others) => any(some) || any(others),
            Step::Stop(_, meanwhile) => any(meanwhile),
            Step::Wait(_)
            | Step::Order(..)
            | Step::Tells(_)
            | Step::Counts(_)
            | Step::NobodyComesFor(_) => false,
        }
    }

    /// Add whoever takes this step, or one inside it.
    pub(crate) fn names(&self, all: &mut Vec<Who>) {
        match self {
            Step::Peer(who, _) => all.push(*who),
            Step::Both(some, others) => some.iter().chain(others).for_each(|its| its.names(all)),
            Step::Stop(_, meanwhile) => meanwhile.iter().for_each(|its| its.names(all)),
            Step::Wait(_)
            | Step::Order(..)
            | Step::Tells(_)
            | Step::Counts(_)
            | Step::NobodyComesFor(_) => {}
        }
    }
}

/// Who takes a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Who {
    Client(usize),
    Backend(usize),
    /// A connection of the worker to the first backend, where the others exchange datagrams.
    Probe(usize),
}

pub fn client(number: usize) -> Who {
    Who::Client(number)
}

pub fn backend(number: usize) -> Who {
    Who::Backend(number)
}

/// The `number`th connection that the worker opens in a conversation over datagrams.
pub fn probe(number: usize) -> Who {
    Who::Probe(number)
}

#[derive(Clone, Debug)]
pub enum Step {
    /// A peer does something.
    Peer(Who, Does),
    /// Nobody does anything.
    Wait(Duration),
    /// Two series of steps, at the same time.
    Both(Vec<Step>, Vec<Step>),
    /// The main process gives an order, about this place.
    Order(Place, fn(SocketAddress) -> RequestType, Reply),
    /// The worker counts so many of these, or will.
    Counts(Vec<(&'static str, i64)>),
    /// The worker says that these happened to its backends, in this order, and nothing else
    /// since the last time. Behind the last step of a conversation that has this one, it has
    /// nothing more to say.
    Tells(Vec<EventKind>),
    /// The worker opens no connection for that long.
    NobodyComesFor(Duration),
    /// The main process has the worker stop, which it has done once the steps are over.
    Stop(Halt, Vec<Step>),
}

/// What the main process knows the address of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Where the worker listens.
    Front,
    /// Where the backends do.
    Backend,
}

/// What the worker has to answer to an order.
#[derive(Clone, Copy, Debug)]
pub enum Reply {
    Yes,
    With(fn(&ContentType) -> bool),
    No,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Halt {
    Soft,
    Hard,
}

#[derive(Clone, Debug)]
pub enum Does {
    Connects,
    /// Nobody listens.
    ConnectsInVain,
    /// It goes through the handshake of TLS.
    Greets(Tls),
    /// It tries, and one side refuses the other, which it says so.
    GreetsInVain(Tls, &'static str),
    /// It writes so many bytes, a pause, and so on.
    Sends(Vec<u8>, usize),
    /// It writes so many bytes, a pause, and so on until the worker closes the connection.
    SendsUntilAClose(usize),
    HearsHead(Expected),
    Hears(Vec<u8>),
    /// These, and all that comes before them.
    HearsUpTo(Vec<u8>),
    /// At least one byte, and what comes with it.
    HearsSomething,
    /// Everything until the end of the stream.
    HearsAPage,
    /// The same, but how much there is depends on who is faster.
    HearsAnything,
    /// One head or nothing, then the end of the stream.
    HearsAHeadAtMost(Expected),
    HearsTheEnd,
    HearsAReset,
    /// Any end of the connection.
    HearsAClose,
    HearsTheAlert(AlertDescription),
    /// Nothing comes for that long.
    HearsNothingFor(Duration),
    /// The same, or the end of the stream.
    HearsNoByteFor(Duration),
    /// A PROXY header, version 2.
    HearsAProxyHeader,
    Ends,
    /// It ends its stream without the `close_notify` of TLS.
    EndsAtOnce,
    /// It says that nothing comes behind (`close_notify`), and leaves its stream open.
    SaysGoodbye,
    /// It writes a record that nobody can open.
    SaysNonsense,
    Resets,
    /// Something of HTTP/2, on this stream, or on the whole connection (0).
    Acts(u32, Act),
}

/// What a peer that speaks HTTP/2 does. It acknowledges what it has to at its next step.
#[derive(Clone, Debug)]
pub enum Act {
    /// It says this first. Without it, it says the defaults.
    Speaks(Settings, Style),
    /// From now on it writes so many bytes, a pause, and so on.
    Dribbles(usize),
    /// It writes a head: the words of the first line that HTTP/1.1 has, the fields, and
    /// whether nothing follows.
    Head([&'static str; 3], Vec<(&'static str, String)>, bool),
    /// It asks for `/` of these hosts, each on its stream, in one write.
    AsksAtOnce(Vec<(u32, &'static str)>),
    /// It writes a piece of a body, and the trailers behind the last one, as the windows allow.
    Body(Vec<u8>, Option<Vec<(&'static str, String)>>),
    /// The same, for as long as the worker lets it.
    BodyUntilAClose(Vec<u8>),
    HearsHead(Expected),
    /// The next bytes of a body. It opens a window that is used up when more have to come.
    HearsBody(Vec<u8>),
    /// These bytes of a body, or only the start of them before a reset. It opens no window.
    HearsAtMost(Vec<u8>),
    /// The end of a message, with these trailers.
    HearsTheEnd(Vec<(&'static str, &'static str)>),
    /// A body that Sōzu writes itself, and the end.
    HearsAPage,
    /// Why the other side gives up on a stream (`RST_STREAM`).
    HearsAReset(u32),
    /// The last stream that the other side looks at, and why (`GOAWAY`).
    HearsGoAway(u32, u32),
    Resets(u32),
    GoesAway(u32, u32),
    /// It has a window hold at least so many bytes.
    Opens(u32),
    /// It says something else.
    Chats(Chat),
    /// It hears that the other side read all that it wrote.
    IsRead,
}

/// Who takes a step on a stream.
#[derive(Clone, Copy, Debug)]
pub struct On {
    who: Who,
    stream: u32,
}

impl On {
    pub fn does(self, act: Act) -> Step {
        Step::Peer(self.who, Does::Acts(self.stream, act))
    }

    /// Ask for the target of `line`, which starts with a method, with no body.
    pub fn asks(self, line: &'static str) -> Step {
        self.asks_with(line, &[], true)
    }

    /// The same with these fields. `is_all` says that no body follows.
    pub fn asks_with(
        self,
        line: &'static str,
        fields: &[(&'static str, &str)],
        is_all: bool,
    ) -> Step {
        let (method, target) = line.split_once(' ').expect("a method and a target");
        let mut all = vec![("host", "served")];
        all.extend(fields);
        self.head([method, target, "HTTP/1.1"], &all, is_all)
    }

    /// Answer with `status`, and no body.
    pub fn answers(self, status: &'static str) -> Step {
        self.answers_with(status, &[], true)
    }

    pub fn answers_with(
        self,
        status: &'static str,
        fields: &[(&'static str, &str)],
        is_all: bool,
    ) -> Step {
        self.head(["HTTP/1.1", status, ""], fields, is_all)
    }

    fn head(self, start: [&'static str; 3], fields: &[(&'static str, &str)], is_all: bool) -> Step {
        let owned = |(name, value): &(&'static str, &str)| (*name, (*value).to_owned());
        self.does(Act::Head(start, fields.iter().map(owned).collect(), is_all))
    }

    /// Write a piece of a body.
    pub fn sends(self, bytes: impl Into<Vec<u8>>) -> Step {
        self.does(Act::Body(bytes.into(), None))
    }

    /// Write the last one.
    pub fn ends_with(self, bytes: impl Into<Vec<u8>>) -> Step {
        self.ends_with_trailers(bytes, &[])
    }

    /// Write `bytes`, up to a close by the worker that comes before the last of them, or not.
    pub fn sends_until_a_close(self, bytes: impl Into<Vec<u8>>) -> Step {
        self.does(Act::BodyUntilAClose(bytes.into()))
    }

    pub fn ends_with_trailers(
        self,
        bytes: impl Into<Vec<u8>>,
        trailers: &[(&'static str, &str)],
    ) -> Step {
        let owned = |(name, value): &(&'static str, &str)| (*name, (*value).to_owned());
        let trailers = trailers.iter().map(owned).collect();
        self.does(Act::Body(bytes.into(), Some(trailers)))
    }

    /// Hear a head that starts with `start`: `GET /`, or `HTTP/2 200`.
    pub fn hears_head(self, start: &'static str) -> Step {
        self.hears_head_with(start, &[], &[])
    }

    /// The same with the lines `with`, whose names are in lower case, and none of the fields
    /// `without`.
    pub fn hears_head_with(
        self,
        start: &'static str,
        with: &[&'static str],
        without: &[&'static str],
    ) -> Step {
        self.does(Act::HearsHead(Expected {
            start,
            with: with.to_vec(),
            without: without.to_vec(),
        }))
    }

    /// Hear the next bytes of a body.
    pub fn hears(self, bytes: impl Into<Vec<u8>>) -> Step {
        self.does(Act::HearsBody(bytes.into()))
    }

    /// Hear these bytes, or as many of them as come before a reset. For what a peer says too
    /// late: how much of it the worker has when it judges the stream depends on the network.
    pub fn hears_at_most(self, bytes: impl Into<Vec<u8>>) -> Step {
        self.does(Act::HearsAtMost(bytes.into()))
    }

    /// Hear that nothing more comes.
    pub fn hears_the_end(self) -> Step {
        self.does(Act::HearsTheEnd(Vec::new()))
    }

    pub fn hears_a_page(self) -> Step {
        self.does(Act::HearsAPage)
    }

    pub fn hears_a_reset(self, code: u32) -> Step {
        self.does(Act::HearsAReset(code))
    }

    pub fn resets(self, code: u32) -> Step {
        self.does(Act::Resets(code))
    }

    /// Let the other side send `size` bytes.
    pub fn opens(self, size: u32) -> Step {
        self.does(Act::Opens(size))
    }

    /// Write `bytes`, which `to` hears at the same time, and end the message.
    pub fn ends_with_to(self, to: On, bytes: impl Into<Vec<u8>>) -> Step {
        let bytes = bytes.into();
        both(
            vec![self.ends_with(bytes.clone())],
            vec![to.hears(bytes), to.hears_the_end()],
        )
    }
}

impl Does {
    /// Whether a client does it before any handshake.
    pub(crate) fn comes_before_tls(&self) -> bool {
        let is_the_handshake = matches!(self, Does::Greets(_) | Does::GreetsInVain(..));
        is_the_handshake || matches!(self, Does::Connects)
    }
}

/// The head that a peer has to hear.
#[derive(Clone, Debug)]
pub struct Expected {
    /// How it starts.
    pub start: &'static str,
    /// Lines that it has.
    pub with: Vec<&'static str>,
    /// Names of fields that it has not.
    pub without: Vec<&'static str>,
}

impl Who {
    /// On this stream of HTTP/2.
    pub fn on(self, stream: u32) -> On {
        On { who: self, stream }
    }

    /// Speak HTTP/2 with these settings, in that style.
    pub fn speaks(self, settings: Settings, style: Style) -> Step {
        self.on(0).does(Act::Speaks(settings, style))
    }

    /// Ask for `/` of these hosts, each on its stream, in one write: the worker reads them
    /// together.
    pub fn asks_at_once(self, requests: &[(u32, &'static str)]) -> Step {
        self.on(0).does(Act::AsksAtOnce(requests.to_vec()))
    }

    /// Write `size` bytes at a time from now on.
    pub fn dribbles(self, size: usize) -> Step {
        self.on(0).does(Act::Dribbles(size))
    }

    /// Look at no stream above `last` (`GOAWAY`).
    pub fn goes_away(self, last: u32, code: u32) -> Step {
        self.on(0).does(Act::GoesAway(last, code))
    }

    pub fn hears_go_away(self, last: u32, code: u32) -> Step {
        self.on(0).does(Act::HearsGoAway(last, code))
    }

    /// Let the other side send `size` bytes on all of its streams.
    pub fn opens(self, size: u32) -> Step {
        self.on(0).opens(size)
    }

    pub fn chats(self, words: Chat) -> Step {
        self.on(0).does(Act::Chats(words))
    }

    /// Hear that the other side read everything (`PING`).
    pub fn is_read(self) -> Step {
        self.on(0).does(Act::IsRead)
    }

    /// Connect, and nothing else: over TLS, what it sends next is no record.
    pub fn connects(self) -> Step {
        Step::Peer(self, Does::Connects)
    }

    /// Find that nobody listens.
    pub fn connects_in_vain(self) -> Step {
        Step::Peer(self, Does::ConnectsInVain)
    }

    /// Go through the handshake that `offer` starts. What both sides agree on is in the
    /// record.
    pub fn greets(self, offer: Offer) -> Step {
        let tls = Tls {
            offer,
            ..Tls::default()
        };
        Step::Peer(self, Does::Greets(tls))
    }

    /// The same, but its last word there waits for the first thing that the client says,
    /// and leaves with it.
    pub fn greets_eagerly(self, offer: Offer) -> Step {
        let tls = Tls {
            offer,
            is_eager: true,
            ..Tls::default()
        };
        Step::Peer(self, Does::Greets(tls))
    }

    /// Start the same, which ends with `told`, and the worker closes the connection.
    pub fn greets_in_vain(self, offer: Offer, told: &'static str) -> Step {
        let tls = Tls {
            offer,
            goodbye: Goodbye::Nothing,
            ..Tls::default()
        };
        Step::Peer(self, Does::GreetsInVain(tls, told))
    }

    /// Hear this alert, and nothing before.
    pub fn hears_the_alert(self, alert: AlertDescription) -> Step {
        Step::Peer(self, Does::HearsTheAlert(alert))
    }

    pub fn says_goodbye(self) -> Step {
        Step::Peer(self, Does::SaysGoodbye)
    }

    pub fn says_nonsense(self) -> Step {
        Step::Peer(self, Does::SaysNonsense)
    }

    pub fn ends_at_once(self) -> Step {
        Step::Peer(self, Does::EndsAtOnce)
    }

    /// Write all of it. See [`Who::sends_to`] for more than a few thousand bytes.
    pub fn sends(self, bytes: impl Into<Vec<u8>>) -> Step {
        self.sends_by(usize::MAX, bytes)
    }

    /// The same, `size` bytes at a time.
    pub fn sends_by(self, size: usize, bytes: impl Into<Vec<u8>>) -> Step {
        Step::Peer(self, Does::Sends(bytes.into(), size))
    }

    /// Read a head of HTTP/1, which starts with `start`.
    pub fn hears_head(self, start: &'static str) -> Step {
        self.hears_head_with(start, &[], &[])
    }

    /// Read a head that has the lines `with`, and none of the fields `without`.
    pub fn hears_head_with(
        self,
        start: &'static str,
        with: &[&'static str],
        without: &[&'static str],
    ) -> Step {
        let expected = Expected {
            start,
            with: with.to_vec(),
            without: without.to_vec(),
        };
        Step::Peer(self, Does::HearsHead(expected))
    }

    /// Read as many bytes, which have to be the same.
    pub fn hears(self, bytes: impl Into<Vec<u8>>) -> Step {
        Step::Peer(self, Does::Hears(bytes.into()))
    }

    /// Read whatever comes, until `bytes` did.
    pub fn hears_up_to(self, bytes: impl Into<Vec<u8>>) -> Step {
        Step::Peer(self, Does::HearsUpTo(bytes.into()))
    }

    /// Read some bytes, whatever they are.
    pub fn hears_something(self) -> Step {
        Step::Peer(self, Does::HearsSomething)
    }

    /// Read what Sōzu writes of its own behind a head, until the end of the stream.
    pub fn hears_a_page(self) -> Step {
        Step::Peer(self, Does::HearsAPage)
    }

    /// Write `size` bytes again and again, until the worker closes the connection.
    pub fn sends_until_a_close(self, size: usize) -> Step {
        Step::Peer(self, Does::SendsUntilAClose(size))
    }

    /// Read whatever comes, until the worker closes the connection.
    pub fn hears_anything(self) -> Step {
        Step::Peer(self, Does::HearsAnything)
    }

    /// Hear the end of the stream, and before it one head that starts with `start`, or nothing.
    /// For a request that may cross the end of this side: whether the worker has seen that end
    /// when it writes depends on the network. What it counts of that is not compared.
    pub fn hears_a_head_at_most(self, start: &'static str) -> Step {
        let expected = Expected {
            start,
            with: Vec::new(),
            without: Vec::new(),
        };
        Step::Peer(self, Does::HearsAHeadAtMost(expected))
    }

    /// Hear the end of the stream, and nothing before.
    pub fn hears_the_end(self) -> Step {
        Step::Peer(self, Does::HearsTheEnd)
    }

    pub fn hears_a_reset(self) -> Step {
        Step::Peer(self, Does::HearsAReset)
    }

    /// Hear the end of the stream, an alert or a reset, and nothing before. A worker that closes on
    /// bytes that it did not read sends a reset, on Linux too, and whether it read them
    /// depends on when they came.
    pub fn hears_a_close(self) -> Step {
        Step::Peer(self, Does::HearsAClose)
    }

    /// Send `bytes` to `to`, who reads them at the same time: there may be too many for the
    /// network to hold.
    pub fn sends_to(self, to: Who, bytes: impl Into<Vec<u8>>) -> Step {
        let bytes = bytes.into();
        both(vec![self.sends(bytes.clone())], vec![to.hears(bytes)])
    }

    /// Hear nothing for `time`, not even the end of the stream.
    pub fn hears_nothing_for(self, time: Duration) -> Step {
        Step::Peer(self, Does::HearsNothingFor(time))
    }

    /// Hear no byte for `time`, whether the connection is closed or not.
    pub fn hears_no_byte_for(self, time: Duration) -> Step {
        Step::Peer(self, Does::HearsNoByteFor(time))
    }

    /// Read a PROXY header. Whose addresses it has is in the record.
    pub fn hears_a_proxy_header(self) -> Step {
        Step::Peer(self, Does::HearsAProxyHeader)
    }

    /// End its stream. It still reads.
    pub fn ends(self) -> Step {
        Step::Peer(self, Does::Ends)
    }

    pub fn resets(self) -> Step {
        Step::Peer(self, Does::Resets)
    }
}

pub fn wait(time: Duration) -> Step {
    Step::Wait(time)
}

pub fn both(some: Vec<Step>, others: Vec<Step>) -> Step {
    Step::Both(some, others)
}

/// The worker does as it is told.
pub fn order(order: fn(SocketAddress) -> RequestType) -> Step {
    Step::Order(Place::Front, order, Reply::Yes)
}

/// The same, for an order about the backend.
pub fn order_about_the_backend(order: fn(SocketAddress) -> RequestType) -> Step {
    Step::Order(Place::Backend, order, Reply::Yes)
}

/// The same, and its answer holds what `is_it` looks for.
pub fn order_that_tells(
    order: fn(SocketAddress) -> RequestType,
    is_it: fn(&ContentType) -> bool,
) -> Step {
    Step::Order(Place::Front, order, Reply::With(is_it))
}

/// The first backend of `served` goes, and its connections stay.
pub fn backend_is_removed() -> Step {
    order_about_the_backend(remove_backend)
}

/// The worker counts so many of these. To ask it is to wake it, so this comes behind what it
/// has to do by itself.
pub fn counts(counters: &[(&'static str, i64)]) -> Step {
    Step::Counts(counters.to_vec())
}

/// The worker refuses the order.
pub fn order_in_vain(order: fn(SocketAddress) -> RequestType) -> Step {
    Step::Order(Place::Front, order, Reply::No)
}

/// The worker says that these happened to its backends, and nothing else since the last time.
pub fn tells(events: &[EventKind]) -> Step {
    Step::Tells(events.to_vec())
}

/// The worker opens no connection for `time`.
pub fn nobody_comes_for(time: Duration) -> Step {
    Step::NobodyComesFor(time)
}

/// The worker stops once its sessions are over, or at its drain deadline.
pub fn soft_stop(meanwhile: Vec<Step>) -> Step {
    Step::Stop(Halt::Soft, meanwhile)
}

/// The worker stops at once. In production its process exits, which closes its connections,
/// and so does the worker on Moonpool. The one on mio is a thread here: they stay open, and
/// nobody serves them. So the end of such a conversation asks for no close.
pub fn hard_stop() -> Step {
    Step::Stop(Halt::Hard, Vec::new())
}

/// The first bytes of a client that makes `offer`.
pub fn hello(offer: &Offer) -> Vec<u8> {
    TlsClient::hello(offer).outgoing().to_vec()
}

pub use crate::play::proxy_header;

/// `size` bytes that say where they are, for a body.
pub fn speech(size: usize) -> Vec<u8> {
    crate::play::speech(0, size)
}
