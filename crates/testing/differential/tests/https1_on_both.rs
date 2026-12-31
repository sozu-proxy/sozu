//! The traffic of `http1_on_both.rs`, over TLS: 1.2 and 1.3, small records and large ones, a
//! second ClientHello, clients that say goodbye (`close_notify`) and clients that do not.

use sozu_differential::{Campaign, Scenario};

const CAMPAIGN: Campaign = Campaign {
    test: env!("CARGO_CRATE_NAME"),
    knob: "HTTPS1_ON_BOTH",
    seeds: 100,
    draw: Scenario::https,
};

#[test]
fn seed_sweep() {
    CAMPAIGN.sweep();
}

/// The keys of TLS are others each time, and nothing that the worker sees depends on them.
#[test]
fn one_seed_tells_one_story() {
    CAMPAIGN.tells_one_story("one_seed_tells_one_story");
}
