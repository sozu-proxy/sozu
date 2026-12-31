//! Conversations written step by step, where a [`Scenario`](crate::Scenario) that a seed
//! draws could miss the one case that matters.

use std::time::Duration;

use rustls::AlertDescription;
use sozu_command_lib::proto::command::{SocketAddress, request::RequestType};
use sozu_sim::tls::{Offer, TlsClient};

use crate::scenario::{Goodbye, Proxied, Timeouts, Tls};

/// What some clients, some backends and the main process do, in this order. A step starts
/// once the one before is over, so nothing depends on who is faster.
///
/// A client connects at its first step. The backend `n` is the `n`th connection that the
/// worker opens, and its first step waits for it. Behind the last step the clients end
/// their streams, and the worker has to close every connection, with nothing before it.
/// A connection that no step speaks of is a failure too. So a conversation where a backend
/// is never named shows that the worker connected to none.
#[derive(Clone, Debug)]
pub struct Conversation {
    /// What `ci/parity/behaviours/` calls it.
    pub name: &'static str,
    pub(crate) front: Front,
    pub(crate) timeouts: Timeouts,
    /// What changes in the configuration of the worker.
    pub(crate) change: fn(&mut RequestType),
    pub(crate) refused: Refused,
    /// How often the worker looks for sessions where nothing happens, in seconds.
    pub(crate) looks_for_zombies: Option<u32>,
    pub(crate) steps: Vec<Step>,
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
}

/// A conversation on an HTTP listener.
pub fn http(name: &'static str, steps: Vec<Step>) -> Conversation {
    Conversation {
        name,
        front: Front::Http,
        timeouts: Timeouts {
            front: 60,
            back: 30,
            request: 10,
        },
        change: |_| {},
        refused: Refused::AtOnce,
        looks_for_zombies: None,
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

/// A conversation on a TCP listener.
pub fn tcp(name: &'static str, proxied: Proxied, steps: Vec<Step>) -> Conversation {
    Conversation {
        front: Front::Tcp(proxied),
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
        self
    }

    /// Behind `step`.
    pub fn after(mut self, step: Step) -> Self {
        self.steps.insert(0, step);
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
        self
    }

    /// With a backend for the host `refused-0` that never accepts a connection.
    pub fn where_a_host_never_accepts(mut self) -> Self {
        self.refused = Refused::Never;
        self
    }

    /// With a worker that is configured otherwise: `change` sees each order.
    pub fn where_the_worker(mut self, change: fn(&mut RequestType)) -> Self {
        self.change = change;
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
            Step::Wait(_) | Step::Order(_) => false,
        }
    }
}

/// Who takes a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Who {
    Client(usize),
    Backend(usize),
}

pub fn client(number: usize) -> Who {
    Who::Client(number)
}

pub fn backend(number: usize) -> Who {
    Who::Backend(number)
}

#[derive(Clone, Debug)]
pub enum Step {
    /// A peer does something.
    Peer(Who, Does),
    /// Nobody does anything.
    Wait(Duration),
    /// Two series of steps, at the same time.
    Both(Vec<Step>, Vec<Step>),
    /// The main process gives an order, which succeeds. It knows where the worker listens.
    Order(fn(SocketAddress) -> RequestType),
    /// The main process has the worker stop, which it has done once the steps are over.
    Stop(Halt, Vec<Step>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Halt {
    Soft,
    Hard,
}

#[derive(Clone, Debug)]
pub enum Does {
    Connects,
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
    /// At least one byte, and what comes with it.
    HearsSomething,
    /// Everything until the end of the stream.
    HearsAPage,
    /// The same, but how much there is depends on who is faster.
    HearsAnything,
    HearsTheEnd,
    HearsAReset,
    /// Any end of the connection.
    HearsAClose,
    HearsTheAlert(AlertDescription),
    /// Nothing comes for that long.
    HearsNothingFor(Duration),
    /// The same, or the end of the stream.
    HearsNoByteFor(Duration),
    /// The 28 bytes of a PROXY header, version 2, for TCP over IPv4.
    HearsAProxyHeader,
    Ends,
    /// It ends its stream without the `close_notify` of TLS.
    EndsAtOnce,
    /// It says that nothing comes behind (`close_notify`), and leaves its stream open.
    SaysGoodbye,
    /// It writes a record that nobody can open.
    SaysNonsense,
    Resets,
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
    /// Connect, and nothing else: over TLS, what it sends next is no record.
    pub fn connects(self) -> Step {
        Step::Peer(self, Does::Connects)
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

    /// Read the header that the worker writes. Whose addresses it has is in the record.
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

pub fn order(order: fn(SocketAddress) -> RequestType) -> Step {
    Step::Order(order)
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
