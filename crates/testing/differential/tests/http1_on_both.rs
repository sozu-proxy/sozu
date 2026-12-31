//! HTTP/1.1 through a worker on mio, then through a worker on Moonpool: requests of every
//! size and framing on kept connections, pipelined or not, interim answers, a tunnel behind
//! a `101`, backends that cut, refuse or go silent, clients that leave in every way.

use std::{env, process::Command};

use sozu_differential::{Campaign, Scenario, moonpool};
use sozu_sim::{campaign_seeds, seed_base};

const CAMPAIGN: Campaign = Campaign {
    test: env!("CARGO_CRATE_NAME"),
    knob: "HTTP1_ON_BOTH",
    seeds: 200,
    draw: Scenario::http,
};

#[test]
fn seed_sweep() {
    CAMPAIGN.sweep();
}

/// How many seeds [`one_seed_tells_one_story`] plays again.
const REPLAYED: usize = 40;

/// The variable that has this test print its stories instead.
const TELLS: &str = "SOZU_TELLS_ITS_STORIES";

/// A seed that fails is worth something if it fails again: in another process, with other
/// addresses in memory and other hash keys, the worker on Moonpool is told the same things
/// at the same times, and does the same.
#[test]
fn one_seed_tells_one_story() {
    let tell = |seed| {
        let (record, story) = moonpool::run(&Scenario::http(seed));
        format!("STORY {seed}: {story:?} {record:?}\n")
    };
    let seeds = campaign_seeds(seed_base(), REPLAYED);
    let mine: String = seeds.into_iter().map(tell).collect();
    if env::var_os(TELLS).is_some() {
        return print!("\n{mine}");
    }
    let again = Command::new(env::current_exe().expect("a test is a program"))
        .args(["--exact", "one_seed_tells_one_story", "--nocapture"])
        .env(TELLS, "1")
        .output()
        .expect("a test runs twice");
    let again = String::from_utf8(again.stdout).expect("text");
    let again: Vec<&str> = again.lines().filter(|l| l.starts_with("STORY")).collect();
    assert_eq!(again.len(), mine.lines().count());
    for (mine, again) in mine.lines().zip(again) {
        assert_eq!(mine, again);
    }
}
