//! A worker that is told to change while it serves clients, on mio then on Moonpool: every
//! listener, cluster, frontend and backend comes, changes and goes, with sources that have
//! limits and sessions that are closed. After each order the worker holds what its main
//! process holds, and each client gets what the orders add up to.

use sozu_differential::{Campaign, Scenario};

const CAMPAIGN: Campaign = Campaign {
    test: env!("CARGO_CRATE_NAME"),
    knob: "ORDERS_ON_BOTH",
    seeds: 100,
    draw: Scenario::changed,
};

#[test]
fn seed_sweep() {
    CAMPAIGN.sweep();
}

#[test]
fn one_seed_tells_one_story() {
    CAMPAIGN.tells_one_story("one_seed_tells_one_story");
}
