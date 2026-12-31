//! Clients that send datagrams to a worker, what its main process changes meanwhile, and
//! what has to come of it.
//!
//! As for the orders of [`changes`](crate::changes), a run is a list of [`Act`]s, and one is
//! over before the next one starts. All the datagrams of one act leave at once.
//!
//! [`Model`] draws each act. It holds what the documentation says of a flow
//! (`doc/configure.md`, "UDP listeners" and "UDP clusters"), says what has to come of each
//! datagram, and what the worker has to count.

mod model;
#[cfg(test)]
mod tests;

use std::time::Duration;

use moonpool_walk::Rng;

pub use model::{COUNTED, Fate, Model, Reach};

use crate::changes::Says;

/// Where the worker may listen for datagrams.
pub const FRONTS: usize = 2;

const CLUSTERS: usize = 3;

/// Two of them share an address, and two addresses share a network.
pub const CLIENTS: usize = 8;

/// How many clients come at once: more than what the worker reads from one socket before it
/// looks at the others (`DATAGRAMS_PER_PASS`, `crates/proto/src/udp.rs`).
const CROWD: usize = 80;

/// How many flows a listener has when nobody says it: more than ever come.
pub const PLENTY: u32 = 1_000;

/// How many connections the worker takes. With the flows of a crowd among them, nobody would
/// be served beside it.
pub const CONNECTIONS: u64 = 10;

/// How long the prefix of a network is.
pub const PREFIX: u32 = 28;

/// The largest datagram that a listener takes when it is not told.
const LARGEST: usize = 1_500;

/// The fewest bytes of a datagram that says who sent it.
pub const LEAST: usize = 6;

/// How long everybody rests: longer than a flow whose client spoke last, and shorter than one
/// whose backend did.
const A_REST: Duration = Duration::from_millis(2_500);
/// What is missing behind it for the others.
const THE_REST_OF_IT: Duration = Duration::from_millis(1_000);

/// How long a flow lasts where they do rest, in seconds: once its client spoke, and once its
/// backend did.
pub const BRIEF: (u32, u32) = (2, 3);

/// What a seed draws before the run starts.
#[derive(Clone, Copy, Debug)]
pub struct Flows {
    /// How many orders the worker finds in its initial state.
    pub known: usize,
    pub acts: usize,
    /// Flows end when nothing happens, and everybody rests now and then.
    pub are_brief: bool,
    /// Listeners have room for a few flows only.
    pub are_few: bool,
    /// The worker is told to stop at once in the end.
    pub is_cut: bool,
}

impl Flows {
    pub fn draw(rng: &mut Rng) -> Self {
        let are_brief = rng.chance(1, 4);
        Flows {
            known: rng.below(30) as usize,
            acts: match are_brief {
                true => 5 + rng.below(20) as usize,
                false => 10 + rng.below(90) as usize,
            },
            are_brief,
            are_few: !are_brief && rng.chance(1, 2),
            is_cut: rng.chance(1, 4),
        }
    }
}

/// How the backend of a flow is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Policy {
    RoundRobin,
    LeastLoaded,
    /// By who the client is.
    Hrw,
    Maglev,
}

/// Which datagrams say where their client is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Header {
    None,
    First,
    Every,
}

/// What a cluster says of its flows. A flow keeps what was said when it began.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contract {
    pub policy: Policy,
    /// Two ports of one address are two clients for [`Policy`].
    pub by_port: bool,
    /// How many datagrams of the backend, and of the client, end the flow. Any number when it
    /// is 0.
    pub replies: u32,
    pub requests: u32,
    pub header: Header,
    /// How many flows one address may have, and one network.
    pub per_source: Option<u64>,
    pub per_network: Option<u64>,
}

/// What a listener of datagrams may be told. The rest stays as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Patch {
    /// How many flows it may have.
    pub most: Option<usize>,
    pub largest: Option<usize>,
    /// It is known elsewhere, and says that address in its headers.
    pub is_elsewhere: bool,
}

/// What the main process may ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// With room for so many flows.
    AddListener(usize, Option<usize>),
    RemoveListener(usize),
    Activate(usize),
    Deactivate(usize),
    Patch(usize, Patch),
    AddCluster(usize, Contract),
    RemoveCluster(usize),
    /// What a listener leads to.
    AddLine(usize, usize),
    RemoveLine(usize, usize),
    AddBackend(usize, usize),
    RemoveBackend(usize, usize),
}

/// Who sends datagrams to the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Who {
    Client(usize),
    /// One of a crowd, that comes once.
    PasserBy(usize),
}

/// One thing that happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    Orders(Order, Says),
    /// The worker is given an order that its main process does not take, and keeps what it
    /// has.
    Insists(Order),
    /// A client sends datagrams of these sizes to a listener.
    Speaks {
        client: usize,
        front: usize,
        sizes: Vec<usize>,
    },
    /// The backend of the flow that this client has there does.
    Answers {
        client: usize,
        front: usize,
        sizes: Vec<usize>,
    },
    /// The backend of a flow that is over still sends something. Nobody hears it.
    AnswersTooLate(usize),
    /// Many clients send one datagram each, and one asks something over HTTP. Then each of
    /// them gets an answer, unless the backends say nothing.
    Crowds {
        front: usize,
        first: usize,
        count: usize,
        are_answered: bool,
    },
    /// A backend stops listening. The next datagram that comes is refused.
    Shuts(usize),
    Opens(usize),
    /// Nobody does anything.
    Rests(Duration),
}
