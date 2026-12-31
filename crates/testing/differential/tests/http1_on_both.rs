//! HTTP/1.1 through a worker on mio, then through a worker on Moonpool: requests of every
//! size and framing on kept connections, pipelined or not, interim answers, a tunnel behind
//! a `101`, backends that cut, refuse or go silent, clients that leave in every way.

use sozu_differential::{Campaign, Scenario};

const CAMPAIGN: Campaign = Campaign {
    test: env!("CARGO_CRATE_NAME"),
    knob: "HTTP1_ON_BOTH",
    seeds: 100,
    draw: Scenario::http,
};

#[test]
fn seed_sweep() {
    CAMPAIGN.sweep();
}

#[test]
fn one_seed_tells_one_story() {
    CAMPAIGN.tells_one_story("one_seed_tells_one_story");
}
