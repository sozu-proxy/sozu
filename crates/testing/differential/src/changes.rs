//! What a main process changes while its worker serves clients, and what has to come of it.
//!
//! A run is a list of [`Act`]s: an order, or what a client does. One is over before the next
//! one starts, so nothing depends on who is faster, but for the answers that cross the
//! network meanwhile ([`Act::Streams`]), which no order may change.
//!
//! [`Model`] draws each act and says what has to come of it.

mod health;
mod model;

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use moonpool_walk::Rng;

pub use health::{Check, Mood, Secrecy, Verdict};
pub use model::Model;

/// Where the worker may listen. The first ones speak HTTP, the others TCP.
pub const FRONTS: usize = 4;
const HTTP_FRONTS: usize = 2;

/// Where the backends listen. Each one serves every cluster.
pub const BACKENDS: usize = 3;

/// The first ones speak HTTP, the others TCP.
const CLUSTERS: usize = 5;
const HTTP_CLUSTERS: usize = 3;

const HOSTS: usize = 2;
const MOST_CLIENTS: usize = 6;

/// What a seed draws before the run starts.
#[derive(Clone, Copy, Debug)]
pub struct Changes {
    /// Every client says where it comes from in a PROXY header. The limits of a source need
    /// it, since only such an address is the same on both runtimes.
    pub proxied: bool,
    /// How many orders the worker finds in its initial state.
    pub known: usize,
    /// How many acts come next, before the last ones.
    pub acts: usize,
    pub finale: Finale,
    /// The worker has room for everybody without one.
    pub room: Option<Room>,
    /// Clusters check their backends, which are not always well.
    pub checks: bool,
}

/// How many clients the worker may hold, fewer than those that come.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    pub most: usize,
    /// It is short of buffers, and of connections otherwise.
    pub is_of_buffers: bool,
    /// Once it is full of clients that spoke, it closes the connection that rests for the
    /// longest time. It refuses who comes otherwise.
    pub evicts: bool,
}

/// How the worker ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finale {
    /// Every client left before.
    Quiet,
    /// It is told to stop once its sessions are over.
    Soft,
    /// The same, then to stop at once while some go on.
    SoftThenHard,
    /// It is told to stop at once.
    Hard,
}

impl Changes {
    pub fn draw(rng: &mut Rng) -> Self {
        Changes {
            proxied: rng.chance(1, 2),
            known: rng.below(60) as usize,
            acts: 10 + rng.below(90) as usize,
            finale: match rng.below(8) {
                0..3 => Finale::Quiet,
                3..6 => Finale::Soft,
                6 => Finale::SoftThenHard,
                _ => Finale::Hard,
            },
            room: rng.chance(1, 2).then(|| Room {
                most: 2 + rng.below(4) as usize,
                is_of_buffers: rng.chance(1, 2),
                evicts: rng.chance(1, 2),
            }),
            checks: false,
        }
    }

    /// The same, where backends fall ill. It has fewer acts, since a worker takes seconds to
    /// know.
    pub fn draw_with_checks(rng: &mut Rng) -> Self {
        Changes {
            acts: 5 + rng.below(20) as usize,
            room: None,
            checks: true,
            ..Changes::draw(rng)
        }
    }

    /// Whether the worker may close a connection to a backend that rests, whenever it is
    /// short of descriptors: it has as few as its clients need.
    pub fn is_short_of_connections(&self) -> bool {
        self.room.is_some_and(|room| !room.is_of_buffers)
    }
}

/// Whether a cluster serves nobody once all its backends are out. It uses them all
/// otherwise.
pub fn fails_closed(cluster: usize) -> bool {
    cluster % 2 == 1
}

pub fn speaks_http(front: usize) -> bool {
    front < HTTP_FRONTS
}

/// What a frontend of HTTP takes: a host, on a listener, below a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rule {
    pub front: usize,
    pub host: usize,
    /// It takes what is below `/deep`, and not the rest.
    pub is_deep: bool,
}

/// Where a client comes from, as its PROXY header says. The two of one network have one
/// limit there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Source {
    pub network: u8,
    pub host: u8,
}

/// What the main process may ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    AddListener(usize),
    RemoveListener(usize),
    Activate(usize),
    Deactivate(usize),
    /// Change a listener. One of HTTP calls the field that names a request `x-named-<n>`
    /// from there on. When the worker stops, one of TCP lets its sessions go on, and one of
    /// HTTP waits for the next request of its clients, if the number is odd.
    Patch(usize, u64),
    AddCluster(usize),
    RemoveCluster(usize),
    AddRule(Rule, usize),
    RemoveRule(Rule, usize),
    /// From one cluster to another.
    MoveRule(Rule, usize, usize),
    /// What a listener of TCP leads to.
    AddLine(usize, usize),
    RemoveLine(usize, usize),
    AddBackend(usize, usize),
    RemoveBackend(usize, usize),
    /// How many connections one source may have to one cluster. No limit when it is 0.
    LimitSources(u64),
    LimitNetworks(u64),
    AskLimitOfSources,
    AskLimitOfNetworks,
    LimitAttempts(u32),
    /// Close the sessions of a cluster, or those that hold a connection to one backend.
    CloseSessions(usize, Option<usize>),
    /// Have a cluster check its backends, as this says from there on.
    SetCheck(usize, Check),
    RemoveCheck(usize),
}

/// What comes of an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Says {
    /// The main process takes it, and so does the worker.
    Yes,
    Closed {
        closed: u64,
        draining: u64,
    },
    Limit(u64),
    /// The main process takes it and the worker does not, so the main process takes it back.
    WorkerRefuses,
    /// The main process does not take it.
    MainRefuses,
}

/// What a backend does with a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// It answers.
    Nothing,
    /// It waits before it answers.
    Everything,
    /// It writes the head and half of the body, and waits.
    TheRest,
    /// It writes all of it but the last byte, and waits.
    TheEnd,
}

/// A client and the number of its request.
pub type Exchange = (usize, usize);

/// What a client gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gets {
    /// One of these backends, over the first connection of the worker that is there among
    /// those that these exchanges opened, whoever they were with, or else over a new one.
    From(BTreeMap<usize, Vec<Exchange>>),
    /// A page of Sōzu, which then closes the connection.
    Page(u16),
    /// The end of its connection.
    Close,
}

/// One thing that happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    Orders(Order, Says),
    /// The worker is given an order that its main process does not take, and keeps what it
    /// has.
    Insists(Order),
    /// A backend does something else with the probes.
    Turns(usize, Mood),
    /// The worker says this of the backends, within that time, and nothing else.
    Learns {
        verdicts: BTreeSet<Verdict>,
        within: Duration,
    },
    /// Nobody does anything for some seconds, and the worker says nothing of the backends.
    Rests,
    /// Nobody listens there.
    KnocksInVain(usize),
    /// A client connects to a listener of HTTP, and asks nothing. One that `is_mute` does not
    /// even say where it comes from.
    Arrives {
        client: usize,
        front: usize,
        source: Source,
        is_mute: bool,
    },
    /// A mute client says where it comes from.
    Speaks(usize),
    /// The worker is full: it closes the connection of who comes.
    IsRefused(usize, usize, Source),
    /// The worker accepts nobody. Who comes asks at once, unless it asks nothing, and nobody
    /// hears it.
    WaitsOutside {
        client: usize,
        front: usize,
        source: Source,
        rule: Rule,
        asks: bool,
    },
    /// The worker has room again for a client that waited outside.
    ComesIn {
        client: usize,
        gets: Gets,
    },
    /// The listener where a client waited is closed, or the worker refuses it in the end.
    IsShutOut(usize),
    /// One connects to a listener of TCP, and speaks.
    Calls(usize, usize, Source, Gets),
    Asks {
        client: usize,
        host: usize,
        is_deep: bool,
        hold: Hold,
        gets: Gets,
    },
    /// The first half of the head.
    AsksHalf {
        client: usize,
        host: usize,
        is_deep: bool,
    },
    /// The other one.
    AsksTheRest {
        client: usize,
        gets: Gets,
    },
    /// The backend goes on, and the client gets everything. When it is `last`, the worker
    /// then closes the connection.
    GetsTheRest {
        client: usize,
        is_last: bool,
    },
    /// A client asks for something long, and reads it while others act. Its backend keeps the
    /// last byte until then ([`Hold::TheEnd`]): real sockets may hold the rest, and then the
    /// connection to the backend would serve somebody else.
    Streams {
        client: usize,
        host: usize,
        is_deep: bool,
        gets: Gets,
    },
    /// The client that streams has everything.
    Meets(usize),
    /// Two peers of TCP speak.
    Talks(usize),
    Leaves {
        client: usize,
        resets: bool,
    },
    /// The worker closed the connection of this client.
    Loses(usize),
    /// The worker is told to stop.
    Stops {
        at_once: bool,
        /// Somebody is served behind it.
        goes_on: bool,
    },
}

#[cfg(test)]
mod tests;
