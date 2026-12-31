//! Clients that send datagrams through a network that loses some, doubles others and lets
//! them cross, on Moonpool alone. The worker makes no datagram, mixes no two flows and ends
//! none without a reason. Once the network is well, it counted everything, forgot everybody
//! and serves each client again.

use sozu_differential::{Campaign, Scenario};

const CAMPAIGN: Campaign = Campaign {
    test: env!("CARGO_CRATE_NAME"),
    knob: "UDP_WITH_LOSSES",
    seeds: 200,
    draw: Scenario::with_losses,
};

#[test]
fn seed_sweep() {
    CAMPAIGN.sweep_alone();
}

#[test]
fn one_seed_tells_one_story() {
    CAMPAIGN.tells_one_story("one_seed_tells_one_story");
}
