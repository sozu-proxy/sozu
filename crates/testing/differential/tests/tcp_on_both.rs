//! TCP through a worker on mio, then through a worker on Moonpool, with and without a PROXY
//! header on either side, for connections that end in every way.

use sozu_differential::{Campaign, Scenario};

#[test]
fn seed_sweep() {
    Campaign {
        test: env!("CARGO_CRATE_NAME"),
        knob: "TCP_ON_BOTH",
        seeds: 150,
        draw: Scenario::tcp,
    }
    .sweep();
}
