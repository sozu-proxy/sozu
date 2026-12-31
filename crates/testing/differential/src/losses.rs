//! Datagrams on a network that loses some, doubles others and lets them cross, for a worker
//! on Moonpool alone: on real sockets nobody could say what was lost.
//!
//! Nobody waits for anybody here, so nothing says in advance what comes of a datagram. The
//! network tells what came to the worker and what left it instead ([`Crossing`]), and
//! [`Judge`] says whether a worker that read `doc/configure.md` ("UDP listeners" and "UDP
//! clusters") may do that: it makes no datagram, it mixes no two flows, and it ends a flow
//! for a reason only.

mod judge;

use std::{ops::RangeInclusive, time::Duration};

use moonpool_walk::Rng;
use sozu_runtime_moonpool::Quality;

pub use judge::Judge;

use crate::{
    changes::BACKENDS,
    flows::{Contract, Order, Patch},
};

/// How long a flow lasts once its client spoke, and once its backend did, in seconds.
pub const LASTS: (u32, u32) = (2, 3);

/// The largest datagram that the listener takes, which is less than some that come.
pub const LARGEST: usize = 600;

/// More datagrams than ever wait for one socket.
const ENOUGH: usize = 256;

/// What a seed draws before the run starts.
#[derive(Clone, Debug)]
pub struct Losses {
    pub clients: usize,
    /// How many datagrams each client sends.
    pub words: usize,
    /// How long a client waits before it sends the next one, in milliseconds.
    pub pauses: RangeInclusive<u64>,
    pub contract: Contract,
    /// How many flows the listener has room for.
    pub most: Option<usize>,
    /// How many datagrams each socket of the worker holds, once they came and before they
    /// leave.
    pub received: usize,
    pub sent: usize,
    /// The backends stop, and come back.
    pub is_shaky: bool,
    /// What the network does, for as long as they last, one after the other.
    pub weathers: Vec<(Duration, Quality)>,
}

impl Losses {
    pub fn draw(rng: &mut Rng) -> Self {
        let ends_at_rest = rng.chance(1, 3);
        let contract = Contract::draw(rng);
        let contract = match ends_at_rest {
            true => Contract {
                replies: 0,
                requests: 0,
                per_source: None,
                per_network: None,
                ..contract
            },
            false => contract,
        };
        let pick = |rng: &mut Rng, them: [usize; 3]| them[rng.below(3) as usize];
        let longest = [20, 400, 2_500][rng.below(3) as usize];
        Losses {
            clients: 1 + rng.below(crate::flows::CLIENTS as u64) as usize,
            words: 5 + rng.below(60) as usize,
            pauses: 0..=longest,
            contract,
            most: (!ends_at_rest && rng.chance(1, 2)).then(|| 1 + rng.below(5) as usize),
            received: pick(rng, [1, 4, ENOUGH]),
            sent: pick(rng, [1, 2, ENOUGH]),
            is_shaky: rng.chance(1, 2),
            weathers: (0..1 + rng.below(5)).map(|_| weather(rng)).collect(),
        }
    }

    /// A flow only ends because nothing happens there.
    pub fn ends_at_rest(&self) -> bool {
        (self.contract.replies, self.contract.requests, self.most) == (0, 0, None)
    }

    /// The worker cannot always send what it takes: it has too little room, or nobody listens
    /// where it goes.
    pub fn may_lose(&self) -> bool {
        self.sent < ENOUGH || self.is_shaky
    }

    /// What the worker is told before it starts.
    pub fn orders(&self) -> Vec<Order> {
        let patch = Patch {
            largest: Some(LARGEST),
            ..Patch::default()
        };
        let mut orders = vec![
            Order::AddListener(0, self.most),
            Order::Patch(0, patch),
            Order::AddCluster(0, self.contract),
            Order::AddLine(0, 0),
            Order::Activate(0),
        ];
        orders.extend((0..BACKENDS).map(|backend| Order::AddBackend(0, backend)));
        orders
    }
}

fn weather(rng: &mut Rng) -> (Duration, Quality) {
    let often = |rng: &mut Rng| [0.0, 0.02, 0.3][rng.below(3) as usize];
    let slowest = [50, 2_000, 200_000][rng.below(3) as usize];
    let quality = Quality {
        micros: 1..=slowest,
        // Now and then nothing passes.
        lost: if rng.chance(1, 8) { 1.0 } else { often(rng) },
        doubled: often(rng),
        grain: [1, 1_000, 100_000][rng.below(3) as usize],
    };
    (Duration::from_millis(50 + rng.below(4_000)), quality)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each of these makes a rule of [`Judge`] matter, or lets it be strict.
    #[test]
    fn the_seeds_draw_every_kind_of_run() {
        type Is = fn(&Losses) -> bool;
        let kinds: [(&str, Is); 10] = [
            ("a flow that only rest ends", |its| {
                its.ends_at_rest() && !its.may_lose()
            }),
            ("one whose backend stops", |its| {
                its.ends_at_rest() && its.is_shaky
            }),
            ("a table that is full", |its| {
                its.most.is_some_and(|most| most < its.clients)
            }),
            ("a socket that holds one datagram", |its| its.received == 1),
            ("one that sends one at a time", |its| its.sent == 1),
            ("backends that stop", |its| its.is_shaky),
            ("clients that rest longer than a flow", |its| {
                *its.pauses.end() > 1_000 * u64::from(LASTS.0)
            }),
            ("nothing that passes", |its| {
                its.weathers.iter().any(|(_, its)| its.lost == 1.0)
            }),
            ("datagrams that cross", |its| {
                let mut weathers = its.weathers.iter();
                weathers.any(|(_, its)| its.doubled > 0.0 && *its.micros.end() > 10_000)
            }),
            ("datagrams that come together", |its| {
                its.weathers.iter().any(|(_, its)| its.grain > 10_000)
            }),
        ];
        let draw = |seed| Losses::draw(&mut Rng::new(seed));
        let drawn: Vec<_> = (0..200).map(draw).collect();
        for (kind, is_it) in kinds {
            assert!(drawn.iter().any(is_it), "no seed draws {kind}");
        }
    }
}
