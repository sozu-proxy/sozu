//! What Sōzu's deterministic simulations share.
//!
//! A harness is one file of `tests/`: it drives one core with a seeded
//! workload and holds it to a simpler model. What does not change from one
//! harness to the next is here:
//!
//! - [`Campaign`] reads from the environment which seeds to run, runs them,
//!   and gives the command that runs a failing one again;
//! - [`Grammar`] and [`SwarmConfig`] draw the actions a seed may use;
//! - `seeds/known-failing.toml` keeps the seeds that failed once
//!   ([`KnownSeed`]), and every sweep runs them again;
//! - [`Socket`] is one end of a pair of Unix sockets held in memory;
//! - [`http1`] reads a whole HTTP/1.1 message as RFC 9112 says, to compare a
//!   parser with, [`http2`] the frames of an HTTP/2 connection as RFC 9113 says,
//!   and [`hpack`] their field blocks as RFC 7541 says; [`message`] is what the
//!   first two have in common, and [`draft`] draws some for either;
//! - [`net`] is a network whose sockets and epoll answer like Linux's, for a core
//!   that holds its connections;
//! - [`event_loop`] drives whole sessions over that network, as a worker does, for a
//!   harness that looks at each of their steps, and [`worker`] is a whole worker over the
//!   same network ([`runtime`]);
//! - [`peer`] is one side of a connection that speaks HTTP/1.1 or HTTP/2: the clients
//!   and the backends of such a worker;
//! - [`opening`] is what a client sends before its own bytes, and [`tls`] both ends of
//!   a TLS connection;
//! - [`Speech`] is what a peer of such a core says, and knows a wrong byte in what
//!   another one hears.
//!
//! Nothing that ships links this crate, only the worker on Moonpool of
//! `crates/runtime-moonpool/` does: moonpool and tokio must never enter `sozu-lib`
//! (no `async fn` in `crates/proto/`). `doc/testing.md` says how to add a
//! harness.

mod campaign;
pub mod draft;
pub mod event_loop;
pub mod hpack;
pub mod http1;
pub mod http2;
pub mod message;
pub mod net;
pub mod opening;
pub mod peer;
mod registry;
pub mod runtime;
mod socket;
mod speech;
mod swarm;
mod text;
pub mod tls;
pub mod worker;

pub use campaign::{Campaign, Run, run_seeds};
pub use registry::KnownSeed;
pub use socket::{Kernel, Socket};
pub use speech::Speech;
pub use swarm::{Grammar, SwarmConfig, inclusive_seed, swarm_enabled};
pub use text::Text;

/// Environment variable naming the first seed of every harness's sweep,
/// decimal or `0x`-hex. Unset, a sweep runs the historical `0..n` campaign.
/// It moves the sweep only: a single-seed replay (`SOZU_*_SIM_SEED`) names
/// its seed itself and ignores this knob.
pub const SEED_BASE_ENV: &str = "SOZU_SIM_SEED_BASE";

/// Round a requested seed base down to a multiple of four.
///
/// The swarm harnesses reserve every seed divisible by four for the inclusive
/// all-features configuration (their `inclusive_seed`), and a campaign of `n`
/// seeds promises `n.div_ceil(4)` of them. Starting the campaign on such a
/// seed keeps that promise wherever the base points, so one base names the
/// same range in every harness.
pub fn align_seed_base(base: u64) -> u64 {
    let aligned = base - base % 4;
    debug_assert!(aligned <= base, "aligning never moves the base up");
    debug_assert!(base - aligned < 4, "aligning moves the base by under four");
    aligned
}

/// The `count` consecutive seeds a sweep runs, starting at `base`.
///
/// # Panics
///
/// When `base` is not a multiple of four (pass it through
/// [`align_seed_base`]), or when the last seed would not fit in a `u64`.
/// Both are harness misconfigurations, never a simulated failure.
pub fn campaign_seeds(base: u64, count: usize) -> Vec<u64> {
    assert!(
        base.is_multiple_of(4),
        "seed base {base:#x} does not start on a multiple of four; align it with align_seed_base"
    );
    let count = u64::try_from(count).expect("campaign seed count fits in u64");
    if let Some(last_offset) = count.checked_sub(1) {
        assert!(
            base.checked_add(last_offset).is_some(),
            "seed base {base:#x} plus {count} seeds overflows u64"
        );
    }
    let seeds: Vec<u64> = (0..count).map(|offset| base + offset).collect();
    debug_assert_eq!(seeds.first().copied(), (count > 0).then_some(base));
    debug_assert_eq!(u64::try_from(seeds.len()).ok(), Some(count));
    seeds
}

/// First seed of a sweep: [`SEED_BASE_ENV`], rounded down to a multiple of
/// four by [`align_seed_base`]; `0` when unset.
pub fn seed_base() -> u64 {
    env_u64(SEED_BASE_ENV).map_or(0, align_seed_base)
}

/// Read a number written in decimal or in `0x`-hex.
pub fn parse_u64(s: &str) -> Option<u64> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        t.parse::<u64>().ok()
    }
}

/// The number the environment variable `key` holds. An empty one is unset.
///
/// # Panics
///
/// When it holds anything else: a mistyped seed would otherwise run the
/// default sweep, which passes and proves nothing about that seed.
pub fn env_u64(key: &str) -> Option<u64> {
    let value = std::env::var(key).ok()?;
    if value.trim().is_empty() {
        return None;
    }
    let number = parse_u64(&value);
    assert!(number.is_some(), "{key}={value} is not a number");
    number
}

/// [`env_u64`], for a count.
///
/// # Panics
///
/// As [`env_u64`], or when the count does not fit.
pub fn env_usize(key: &str) -> Option<usize> {
    env_u64(key).map(|n| usize::try_from(n).expect("a count fits in usize"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_seed_base_rounds_down_to_a_multiple_of_four() {
        for (raw, aligned) in [
            (0, 0),
            (1, 0),
            (3, 0),
            (4, 4),
            (7, 4),
            (0xDEAD_BEEF, 0xDEAD_BEEC),
            (u64::MAX, u64::MAX - 3),
        ] {
            assert_eq!(align_seed_base(raw), aligned, "raw={raw:#x}");
        }
    }

    #[test]
    fn campaign_seeds_are_consecutive_from_the_base() {
        for base in [0, 4, 0xDEAD_BEEC, align_seed_base(u64::MAX - 256)] {
            for count in [0usize, 1, 3, 4, 5, 256] {
                let seeds = campaign_seeds(base, count);
                assert_eq!(seeds.len(), count, "base={base:#x} count={count}");
                assert!(
                    seeds.iter().zip(base..).all(|(seed, want)| *seed == want),
                    "base={base:#x} count={count}: seeds must run base, base+1, …"
                );
                let reserved = seeds.iter().filter(|seed| seed.is_multiple_of(4)).count();
                assert_eq!(
                    reserved,
                    count.div_ceil(4),
                    "base={base:#x} count={count}: one seed in four stays reserved"
                );
            }
        }
    }

    #[test]
    fn campaign_seeds_default_base_is_the_historical_range() {
        assert_eq!(campaign_seeds(0, 5), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    #[should_panic(expected = "does not start on a multiple of four")]
    fn campaign_seeds_refuse_an_unaligned_base() {
        campaign_seeds(5, 1);
    }

    #[test]
    fn campaign_seeds_reach_u64_max() {
        let base = align_seed_base(u64::MAX);
        assert_eq!(
            campaign_seeds(base, 4),
            vec![base, base + 1, base + 2, u64::MAX]
        );
    }

    #[test]
    #[should_panic(expected = "overflows u64")]
    fn campaign_seeds_refuse_a_range_past_u64_max() {
        campaign_seeds(align_seed_base(u64::MAX), 5);
    }
}
