//! TCP through a worker on mio, then through a worker on Moonpool, for connections that end in
//! every way: with and without a PROXY header on either side, and to a listener that chooses
//! the backend by the name in the first bytes of its client.

use sozu_differential::{Campaign, Scenario};

const CAMPAIGN: Campaign = Campaign {
    test: env!("CARGO_CRATE_NAME"),
    knob: "TCP_ON_BOTH",
    seeds: 150,
    draw: Scenario::tcp,
};

#[test]
fn seed_sweep() {
    CAMPAIGN.sweep();
}

#[test]
fn one_seed_tells_one_story() {
    CAMPAIGN.tells_one_story("one_seed_tells_one_story");
}
