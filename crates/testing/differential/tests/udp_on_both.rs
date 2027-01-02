//! Clients that send datagrams, on mio then on Moonpool: flows begin, last and end as their
//! cluster says, a full table keeps the conversations, backends stop and come back, and
//! orders of every kind come meanwhile. Each datagram goes where it has to, and the worker
//! counts it once.

use sozu_differential::{Campaign, Scenario};

const CAMPAIGN: Campaign = Campaign {
    test: env!("CARGO_CRATE_NAME"),
    knob: "UDP_ON_BOTH",
    seeds: 200,
    draw: Scenario::with_datagrams,
};

#[test]
fn seed_sweep() {
    CAMPAIGN.sweep();
}

#[test]
fn one_seed_tells_one_story() {
    CAMPAIGN.tells_one_story("one_seed_tells_one_story");
}
