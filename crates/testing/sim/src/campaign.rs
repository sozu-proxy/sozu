//! Which seeds a harness runs, how the outcome is judged, and how one of them
//! is run again alone.

use std::time::Duration;

use moonpool_sim::{SimulationBuilder, SimulationReport, Workload};

use crate::{campaign_seeds, env_u64, env_usize, seed_base, swarm_enabled};

/// The campaign of one harness: the numbers a sweep takes when the
/// environment says nothing, and the names it goes by.
///
/// | Variable | Meaning |
/// |---|---|
/// | `SOZU_<KNOB>_SIM_SEED` | run this one seed, and print what it does |
/// | `SOZU_<KNOB>_SIM_SEEDS` | how many seeds a sweep runs |
/// | `SOZU_<KNOB>_SIM_STEPS` | how many steps each seed takes |
/// | `SOZU_SIM_SEED_BASE` | the first seed of the sweep, for every harness |
/// | `SOZU_SIM_SWARM` | `0`: every seed runs the full grammar, for every harness |
///
/// A seed or a base is written in decimal or in `0x`-hex.
#[derive(Clone, Copy, Debug)]
pub struct Campaign {
    /// The harness, as Cargo names it: `env!("CARGO_CRATE_NAME")`, which is
    /// `udp_simulation` in `tests/udp_simulation.rs`.
    pub harness: &'static str,
    /// `UDP` for `SOZU_UDP_SIM_SEED`.
    pub knob: &'static str,
    /// How many seeds a sweep runs.
    pub seeds: usize,
    /// How many steps each seed takes.
    pub steps: usize,
}

/// What a [`Campaign`] asks of the workload it runs.
#[derive(Clone, Copy, Debug)]
pub struct Run {
    /// How many steps each seed takes.
    pub steps: usize,
    /// One seed runs alone, for someone to read: print what it does.
    pub verbose: bool,
    /// Draw a [`SwarmConfig`](crate::SwarmConfig) for each seed.
    pub swarm: bool,
    /// The seeds are those of the sweep, so what they reach counts as its
    /// coverage. False for a seed replayed alone.
    pub counted: bool,
}

impl Campaign {
    /// How many seeds a sweep runs.
    ///
    /// # Panics
    ///
    /// When the environment asks for none: such a sweep would always pass.
    pub fn seeds(&self) -> usize {
        self.count("SEEDS", self.seeds)
    }

    /// How many steps each seed takes.
    ///
    /// # Panics
    ///
    /// As [`seeds`](Self::seeds).
    pub fn steps(&self) -> usize {
        self.count("STEPS", self.steps)
    }

    fn count(&self, name: &str, default: usize) -> usize {
        let variable = self.variable(name);
        let count = env_usize(&variable).unwrap_or(default);
        assert!(count > 0, "{variable} must be at least 1");
        count
    }

    /// Run the sweep: what the `*_seed_sweep` test of a harness calls.
    ///
    /// Its report is returned. When the environment names one seed, that one
    /// runs alone and there is no campaign to report.
    ///
    /// `budget` is the simulated time a seed may take for a number of steps,
    /// past which moonpool calls it stalled. It costs no real time.
    ///
    /// # Panics
    ///
    /// When a seed fails, with the command that runs it again. Also when no
    /// seed of the campaign reached a site that the harness marks with
    /// `moonpool_sim::assert_sometimes!` or `assert_reachable!`: a campaign
    /// that never builds the hard case proves nothing about it.
    pub fn sweep<W: Workload>(
        &self,
        budget: impl Fn(usize) -> Duration,
        workload: impl Fn(Run) -> W,
    ) -> Option<SimulationReport> {
        self.run(|seeds, run| self.simulate(seeds, run, budget(run.steps), workload(run)))
    }

    /// Run the one seed the environment names, or the campaign. `judge` runs
    /// some seeds and panics when one fails.
    fn run<R>(&self, judge: impl Fn(Vec<u64>, Run) -> R) -> Option<R> {
        let run = Run {
            steps: self.steps(),
            verbose: false,
            swarm: swarm_enabled(),
            counted: true,
        };
        if let Some(seed) = env_u64(&self.variable("SEED")) {
            let run = Run {
                verbose: true,
                counted: false,
                ..run
            };
            eprintln!(
                "== {}: seed {seed:#x} alone, {} steps ==",
                self.harness, run.steps
            );
            judge(vec![seed], run);
            return None;
        }
        let (seeds, base) = (self.seeds(), seed_base());
        eprintln!(
            "== {}: {} steps for each of {seeds} seeds from {base:#x} ==",
            self.harness, run.steps
        );
        Some(judge(campaign_seeds(base, seeds), run))
    }

    fn simulate(
        &self,
        seeds: Vec<u64>,
        run: Run,
        budget: Duration,
        workload: impl Workload,
    ) -> SimulationReport {
        let builder = if run.counted {
            SimulationBuilder::new().require_declared_sites([self.harness])
        } else {
            SimulationBuilder::new()
        };
        let report = simulate(builder, seeds, budget, workload, |seed| {
            self.replay(seed, run)
        });
        assert!(
            !run.counted || report.coverage_violations.is_empty(),
            "{}: every seed passed, but the campaign has coverage gaps: {:#?}",
            self.harness,
            report.coverage_violations
        );
        report
    }

    /// The line that says how to run `seed` again alone.
    fn replay(&self, seed: u64, run: Run) -> String {
        format!(
            "== {} failed, replay it with: {}{}={seed:#x} {}={} \
             cargo test -p sozu-sim --test {} seed_sweep -- --nocapture\n",
            self.harness,
            if run.swarm { "" } else { "SOZU_SIM_SWARM=0 " },
            self.variable("SEED"),
            self.variable("STEPS"),
            run.steps,
            self.harness,
        )
    }

    fn variable(&self, name: &str) -> String {
        format!("SOZU_{}_SIM_{name}", self.knob)
    }
}

/// Run `workload` once for each of `seeds`, for a test that names its seeds.
/// `budget` is the simulated time each may take.
///
/// # Panics
///
/// When a seed fails.
pub fn run_seeds(seeds: Vec<u64>, budget: Duration, workload: impl Workload) -> SimulationReport {
    simulate(SimulationBuilder::new(), seeds, budget, workload, |_| {
        String::new()
    })
}

/// Run `seeds`, and only those. `replay` says how to run one of them again.
fn simulate(
    builder: SimulationBuilder,
    seeds: Vec<u64>,
    budget: Duration,
    workload: impl Workload,
    replay: impl Fn(u64) -> String,
) -> SimulationReport {
    // Without an iteration count moonpool draws fresh seeds after these ones,
    // until its own coverage is stable.
    let iterations = seeds.len();
    let report = builder
        .workload(workload)
        .set_debug_seeds(seeds)
        .set_iterations(iterations)
        .run_time_budget(budget)
        .run()
        .expect("moonpool refused the simulation configuration");
    let replay: String = report.seeds_failing.iter().map(|s| replay(*s)).collect();
    assert_no_failures(&report, &replay);
    assert_eq!(
        report.successful_runs, iterations,
        "moonpool left some of the seeds out"
    );
    report
}

/// Panic with the error of each seed that failed, after `replay`.
fn assert_no_failures(report: &SimulationReport, replay: &str) {
    // `is_failure` also holds for a violated assertion or a full assertion
    // table that moonpool attributes to no seed.
    if report.failed_runs != 0 || report.is_failure() {
        let errs: Vec<String> = report
            .individual_metrics
            .iter()
            .filter_map(|r| r.as_ref().err().map(|e| format!("{e:?}")))
            .collect();
        panic!(
            "{replay}failed_runs={} seeds_failing={:?}\nassertion_violations={:?}\ncoverage_violations={:?}\nerrors:\n{}",
            report.failed_runs,
            report.seeds_failing,
            report.assertion_violations,
            report.coverage_violations,
            errs.join("\n---\n"),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use moonpool_sim::{SimContext, SimulationResult, assert_sometimes, current_sim_seed};

    use super::*;

    const RUN: Run = Run {
        steps: 7,
        verbose: false,
        swarm: true,
        counted: true,
    };

    const ALONE: Run = Run {
        counted: false,
        ..RUN
    };

    fn budget() -> Duration {
        Duration::from_secs(1)
    }

    type Seen = Arc<Mutex<Vec<(u64, usize, bool)>>>;

    /// Writes down what it is asked to run, and fails on one seed.
    struct Toy {
        run: Run,
        fails_on: Option<u64>,
        seen: Seen,
    }

    #[async_trait]
    impl Workload for Toy {
        fn name(&self) -> &'static str {
            "toy"
        }

        async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> {
            let seed = current_sim_seed();
            assert_ne!(Some(seed), self.fails_on, "the planted bug");
            let mut seen = self.seen.lock().expect("no toy panics with the lock");
            seen.push((seed, self.run.steps, self.run.counted));
            Ok(())
        }
    }

    const TOY: Campaign = Campaign {
        harness: "toy",
        knob: "TOY",
        seeds: 4,
        steps: 7,
    };

    #[test]
    fn a_sweep_runs_its_seeds() {
        let seen = Seen::default();
        TOY.sweep(
            |_| budget(),
            |run| Toy {
                run,
                fails_on: None,
                seen: Arc::clone(&seen),
            },
        );
        let expected: Vec<_> = campaign_seeds(seed_base(), 4)
            .into_iter()
            .map(|s| (s, 7, true))
            .collect();
        assert_eq!(*seen.lock().expect("no toy panics with the lock"), expected);
    }

    #[test]
    #[should_panic(
        expected = "== toy failed, replay it with: SOZU_TOY_SIM_SEED=0x5eed SOZU_TOY_SIM_STEPS=7 \
                    cargo test -p sozu-sim --test toy seed_sweep -- --nocapture\nfailed_runs=1"
    )]
    fn a_failing_seed_comes_with_the_command_that_replays_it() {
        let toy = Toy {
            run: ALONE,
            fails_on: Some(0x5eed),
            seen: Seen::default(),
        };
        TOY.simulate(vec![0x5eed], ALONE, budget(), toy);
    }

    #[test]
    #[should_panic(expected = "SOZU_TOY_SIM_SEEDS must be at least 1")]
    fn a_sweep_of_no_seed_is_refused() {
        Campaign { seeds: 0, ..TOY }.seeds();
    }

    /// In its own module, because sites are matched by module.
    mod unreached {
        use super::*;

        pub(super) struct Easy;

        #[async_trait]
        impl Workload for Easy {
            fn name(&self) -> &'static str {
                "easy"
            }

            async fn run(&mut self, _ctx: &SimContext) -> SimulationResult<()> {
                assert_sometimes!(false, "the hard case was built");
                Ok(())
            }
        }

        pub(super) const CAMPAIGN: Campaign = Campaign {
            harness: module_path!(),
            ..TOY
        };
    }

    #[test]
    #[should_panic(expected = "every seed passed, but the campaign has coverage gaps: [\n    \"")]
    fn a_sweep_that_never_builds_the_hard_case_fails() {
        unreached::CAMPAIGN.simulate(vec![1, 2], RUN, budget(), unreached::Easy);
    }

    #[test]
    fn a_seed_alone_owes_no_coverage() {
        unreached::CAMPAIGN.simulate(vec![1], ALONE, budget(), unreached::Easy);
    }
}
