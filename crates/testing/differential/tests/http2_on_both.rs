//! HTTP/2 in front of a worker, behind it, or both, in the clear and over TLS: many calls on
//! one connection, small windows, trailers, calls that one side gives up on, and connections
//! that take no more of them.

use sozu_differential::{Campaign, Scenario};

const CAMPAIGN: Campaign = Campaign {
    test: env!("CARGO_CRATE_NAME"),
    knob: "HTTP2_ON_BOTH",
    seeds: 100,
    draw: Scenario::http2,
};

#[test]
fn seed_sweep() {
    CAMPAIGN.sweep();
}

#[test]
fn one_seed_tells_one_story() {
    CAMPAIGN.tells_one_story("one_seed_tells_one_story");
}
