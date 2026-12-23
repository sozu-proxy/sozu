//! `sozu-sim` — home for moonpool-driven deterministic simulations of Sōzu's
//! sans-io cores.
//!
//! The harnesses themselves live in `tests/` (`udp_simulation.rs`,
//! `tcp_preread_sim.rs`, `h2_simulation.rs`, `metrics_lease_sim.rs`,
//! `backend_selection_sim.rs`, `mutable_commands_simulation.rs`). They are
//! test-only and pull the async moonpool / tokio closure (which must never
//! enter `sozu-lib`, per the no-`async fn`-in-`crates/lib/` rule), so this library
//! deliberately has no runtime surface: it only holds the std-only seed
//! campaign helpers every harness shares. See `doc/udp_simulation.md` and
//! `doc/testing.md`.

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
/// same range in all six harnesses.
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
