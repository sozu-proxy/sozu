//! Which part of its grammar a seed may use.
//!
//! Swarm testing (Groce et al., ISSTA 2012): a seed that may draw every action
//! repairs the rare states it builds, because the grammar also holds the
//! actions that undo them. So most seeds draw only a random subset, and one in
//! four keeps the full grammar, since a bug that needs `k` actions together
//! is in a coin-toss subset with probability `1/2^k`. The configuration is a
//! function of the seed alone, so a replayed seed draws it again.

use std::{fmt::Debug, marker::PhantomData};

use moonpool_sim::{RandomProvider, SimContext};

/// Whether seeds draw a configuration. `SOZU_SIM_SWARM=0` turns it off: every
/// seed then runs the full grammar, and draws nothing for it.
pub fn swarm_enabled() -> bool {
    !matches!(std::env::var("SOZU_SIM_SWARM"), Ok(v) if v.trim() == "0")
}

/// Whether `seed` is one of those that keep the full grammar: one in four, so
/// that every campaign holds its share of them
/// ([`align_seed_base`](crate::align_seed_base)).
pub fn inclusive_seed(seed: u64) -> bool {
    seed.is_multiple_of(4)
}

/// The weighted actions a workload draws from.
pub trait Grammar<const N: usize>: Copy + Debug + PartialEq + 'static {
    /// The simulator, in the `swarm-config` line of a seed.
    const SIM: &'static str;

    /// How many actions, from the top of [`TABLE`](Self::TABLE), every seed
    /// keeps: the ones without which no invariant has anything to check.
    const MANDATORY: usize;

    /// Each action and its weight. A roll walks the table in this order, so
    /// reordering it changes what every seed does.
    const TABLE: [(Self, u32); N];

    /// Which actions a seed keeps, by index in the table. Never called for an
    /// [`inclusive_seed`].
    fn draw(ctx: &SimContext) -> [bool; N] {
        let mut enabled = [true; N];
        for slot in enabled.iter_mut().skip(Self::MANDATORY) {
            *slot = ctx.random().random_bool(0.5);
        }
        proper_subset(enabled, Self::MANDATORY)
    }
}

/// Repair the two draws that are not a proper subset: nothing beyond the
/// `mandatory` actions gets the first optional one, and everything loses the
/// last one.
fn proper_subset<const N: usize>(mut enabled: [bool; N], mandatory: usize) -> [bool; N] {
    if !enabled.iter().skip(mandatory).any(|e| *e) {
        enabled[mandatory] = true;
    } else if enabled.iter().all(|e| *e) {
        enabled[N - 1] = false;
    }
    debug_assert!(enabled.iter().take(mandatory).all(|e| *e));
    debug_assert!(enabled.iter().skip(mandatory).any(|e| *e));
    enabled
}

/// The actions one seed may draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwarmConfig<A, const N: usize> {
    /// `enabled[i]` is for `A::TABLE[i]`.
    pub enabled: [bool; N],
    grammar: PhantomData<A>,
}

impl<A: Grammar<N>, const N: usize> SwarmConfig<A, N> {
    /// The full grammar.
    pub fn full() -> Self {
        SwarmConfig {
            enabled: [true; N],
            grammar: PhantomData,
        }
    }

    /// The configuration of `seed`. Call it before the first action.
    pub fn draw(ctx: &SimContext, seed: u64) -> Self {
        const { assert!(A::MANDATORY < N, "a subset needs an optional action") };
        if inclusive_seed(seed) {
            return Self::full();
        }
        let config = SwarmConfig {
            enabled: A::draw(ctx),
            grammar: PhantomData,
        };
        debug_assert!(
            config.enabled.iter().take(A::MANDATORY).all(|e| *e),
            "a mandatory action must stay enabled"
        );
        debug_assert!(
            !config.enabled.iter().all(|e| *e),
            "only a reserved seed may use the full grammar"
        );
        config
    }

    /// Whether the seed may draw `action`.
    pub fn is_enabled(&self, action: A) -> bool {
        self.actions().any(|(enabled, _)| enabled == action)
    }

    /// The sum of the weights a roll is drawn below.
    pub fn total_weight(&self) -> u32 {
        self.actions().map(|(_, weight)| weight).sum()
    }

    /// Draw one action by weight, with one draw of the generator.
    pub fn pick(&self, ctx: &SimContext) -> A {
        let roll = ctx.random().random_range(0..self.total_weight());
        let mut remaining = roll;
        for (action, weight) in self.actions() {
            if remaining < weight {
                return action;
            }
            remaining -= weight;
        }
        unreachable!("roll {roll} is below the total weight, so it lands on an enabled action")
    }

    /// The line that describes the configuration, the same for every run of
    /// the seed. `swarm` says whether seeds draw one at all.
    pub fn log_line(&self, seed: u64, swarm: bool) -> String {
        let mode = if !swarm {
            "off"
        } else if self.enabled.iter().all(|e| *e) {
            "full"
        } else {
            "subset"
        };
        let features: Vec<String> = self
            .actions()
            .map(|(action, weight)| format!("{action:?}:{weight}"))
            .collect();
        format!(
            "swarm-config sim={} seed={seed:#x} mode={mode} features=[{}] total_weight={}",
            A::SIM,
            features.join(","),
            self.total_weight(),
        )
    }

    /// The enabled actions with their weights, in the order of the table.
    fn actions(&self) -> impl Iterator<Item = (A, u32)> {
        A::TABLE
            .into_iter()
            .zip(self.enabled)
            .filter(|(_, enabled)| *enabled)
            .map(|(entry, _)| entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Step {
        Open,
        Send,
        Close,
    }

    impl Grammar<3> for Step {
        const SIM: &'static str = "test";
        const MANDATORY: usize = 1;
        const TABLE: [(Self, u32); 3] = [(Step::Open, 5), (Step::Send, 3), (Step::Close, 2)];
    }

    fn config(enabled: [bool; 3]) -> SwarmConfig<Step, 3> {
        SwarmConfig {
            enabled,
            grammar: PhantomData,
        }
    }

    #[test]
    fn a_draw_that_is_not_a_proper_subset_is_repaired() {
        for (drawn, repaired) in [
            ([true, false, false], [true, true, false]),
            ([true, true, true], [true, true, false]),
            ([true, false, true], [true, false, true]),
            ([true, true, false], [true, true, false]),
        ] {
            assert_eq!(proper_subset(drawn, 1), repaired, "drawn={drawn:?}");
        }
    }

    #[test]
    fn a_disabled_action_counts_for_nothing() {
        let subset = config([true, false, true]);
        assert!(subset.is_enabled(Step::Open) && subset.is_enabled(Step::Close));
        assert!(!subset.is_enabled(Step::Send));
        assert_eq!(subset.total_weight(), 7);
        assert_eq!(SwarmConfig::<Step, 3>::full().total_weight(), 10);
    }

    #[test]
    fn the_log_line_names_the_mode_and_the_enabled_actions() {
        let full = SwarmConfig::<Step, 3>::full();
        assert_eq!(
            full.log_line(0x10, true),
            "swarm-config sim=test seed=0x10 mode=full features=[Open:5,Send:3,Close:2] \
             total_weight=10"
        );
        assert!(full.log_line(0x10, false).contains(" mode=off "));
        assert_eq!(
            config([true, false, true]).log_line(0x11, true),
            "swarm-config sim=test seed=0x11 mode=subset features=[Open:5,Close:2] total_weight=7"
        );
    }
}
