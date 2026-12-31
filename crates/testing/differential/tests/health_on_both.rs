//! Clusters that check their backends while clients are served, on mio then on Moonpool:
//! backends fall ill in every way and recover, checks come, change and go. The worker says
//! what it learns and nothing else, and no request goes to a backend that is out, unless
//! they all are.

use sozu_differential::{Campaign, Scenario};

const CAMPAIGN: Campaign = Campaign {
    test: env!("CARGO_CRATE_NAME"),
    knob: "HEALTH_ON_BOTH",
    seeds: 100,
    draw: Scenario::checked,
};

#[test]
fn seed_sweep() {
    CAMPAIGN.sweep();
}

#[test]
fn one_seed_tells_one_story() {
    CAMPAIGN.tells_one_story("one_seed_tells_one_story");
}
