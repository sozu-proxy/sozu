//! Which seeds a harness runs, how the outcome is judged, and how one of them
//! is run again alone.

use std::time::Duration;

use moonpool_sim::{SimulationBuilder, SimulationReport, Workload};
use moonpool_walk::{Model, Walk, WalkError};

use crate::{
    KnownSeed, campaign_seeds, env_u64, env_usize, registry::known_failing, seed_base,
    swarm_enabled,
};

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
    /// coverage. False for a seed replayed alone and for a known one.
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
    /// The seeds of `seeds/known-failing.toml` come first, then the campaign,
    /// whose report is returned. When the environment names one seed, it runs
    /// alone and there is no campaign to report.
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
        self.run(&known_failing(self.harness), |seeds, run| {
            self.simulate(seeds, run, budget(run.steps), workload(run))
        })
    }

    /// [`sweep`](Self::sweep), for a harness over a state machine that needs
    /// neither network nor clock. `walk` is its schedule; the seeds, the steps
    /// and the swarm are set here, and its sites are those of
    /// `moonpool_walk::sometimes!` and `reachable!`.
    ///
    /// # Panics
    ///
    /// As [`sweep`](Self::sweep).
    pub fn walk<M: Model>(&self, walk: impl Fn() -> Walk<M>) {
        self.run(&known_failing(self.harness), |seeds, run| {
            self.walk_seeds(&seeds, run, walk());
        });
    }

    /// Run the one seed the environment names, or the seeds of `known` then
    /// the campaign. `judge` runs some seeds and panics when one fails.
    fn run<R>(&self, known: &[KnownSeed], judge: impl Fn(Vec<u64>, Run) -> R) -> Option<R> {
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
        for entry in known {
            let run = Run {
                steps: entry.steps,
                verbose: false,
                swarm: true,
                counted: false,
            };
            eprintln!("== {}: known seed, {entry} ==", self.harness);
            judge(vec![entry.seed], run);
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

    fn walk_seeds<M: Model>(&self, seeds: &[u64], run: Run, walk: Walk<M>) {
        let count = |n: usize| u64::try_from(n).expect("a count fits in u64");
        let mut walk = walk
            .env_prefix(None)
            .first_seed(seeds[0])
            .seeds(count(seeds.len()))
            .chaos_steps(count(run.steps))
            .swarm(run.swarm);
        if run.verbose {
            walk = walk.failure_tail(usize::MAX);
        }
        let outcome = walk.run_each(|passed| {
            if run.verbose {
                passed.log.iter().for_each(|entry| eprintln!("{entry:?}"));
            }
        });
        match outcome {
            Ok(report) => eprint!("{report}"),
            // Only the sweep owes some coverage.
            Err(WalkError::Coverage(_)) if !run.counted => {}
            Err(WalkError::Seed(failure)) => panic!("{}{failure}", self.replay(failure.seed, run)),
            Err(error) => panic!("{}: {error}", self.harness),
        }
    }

    /// The line that says how to run `seed` again alone. The nightly sweep
    /// looks for it (`.github/workflows/simulation-sweep.yml`).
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
    use std::{
        convert::Infallible,
        sync::{Arc, Mutex},
    };

    use async_trait::async_trait;
    use moonpool_sim::{SimContext, SimulationResult, assert_sometimes, current_sim_seed};
    use moonpool_walk::{Cx, Phase};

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

    fn known(seed: u64) -> KnownSeed {
        KnownSeed {
            harness: "toy".to_owned(),
            seed,
            steps: 3,
            moonpool: "0.9.0".to_owned(),
            commit: "0123abc".to_owned(),
            issue: "#1".to_owned(),
            note: "a toy".to_owned(),
        }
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

    fn run_toy(known: &[KnownSeed], fails_on: Option<u64>) -> Vec<(u64, usize, bool)> {
        let seen = Seen::default();
        TOY.run(known, |seeds, run| {
            let toy = Toy {
                run,
                fails_on,
                seen: Arc::clone(&seen),
            };
            TOY.simulate(seeds, run, budget(), toy)
        });
        let seen = seen.lock().expect("no toy panics with the lock");
        seen.to_owned()
    }

    #[test]
    fn a_sweep_runs_the_known_seeds_then_its_own() {
        let mut expected = vec![(0x5eed, 3, false), (0xbad, 3, false)];
        expected.extend(
            campaign_seeds(seed_base(), 4)
                .into_iter()
                .map(|s| (s, 7, true)),
        );
        assert_eq!(run_toy(&[known(0x5eed), known(0xbad)], None), expected);
    }

    #[test]
    #[should_panic(
        expected = "== toy failed, replay it with: SOZU_TOY_SIM_SEED=0x5eed SOZU_TOY_SIM_STEPS=3 \
                    cargo test -p sozu-sim --test toy seed_sweep -- --nocapture\nfailed_runs=1"
    )]
    fn a_failing_seed_comes_with_the_command_that_replays_it() {
        run_toy(&[known(0x5eed)], Some(0x5eed));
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
        TOY.walk_seeds(&[1], ALONE, Walk::<Steps>::new());
    }

    #[test]
    #[should_panic(
        expected = "toy: every seed passed, but the campaign has coverage gaps:\n  'the hard"
    )]
    fn so_does_a_walk() {
        TOY.walk_seeds(&[1, 2], RUN, Walk::<Steps>::new());
    }

    #[test]
    #[should_panic(
        expected = "== toy failed, replay it with: SOZU_SIM_SWARM=0 SOZU_TOY_SIM_SEED=0x5eed \
                    SOZU_TOY_SIM_STEPS=8 cargo test -p sozu-sim --test toy seed_sweep -- \
                    --nocapture\nseed 24301 failed"
    )]
    fn a_failing_walk_comes_with_the_command_that_replays_it() {
        let run = Run {
            steps: 8,
            swarm: false,
            ..ALONE
        };
        let walk = Walk::<Steps>::new()
            .deliver_weights(0, 0)
            .crash_weights(0, 0);
        TOY.walk_seeds(&[0x5eed], run, walk);
    }

    /// Fails at its eighth step.
    struct Steps {
        taken: usize,
    }

    impl Model for Steps {
        type Msg = Infallible;
        type Node = ();
        type Action = ();
        type Event = ();

        fn new(_cx: &mut Cx<'_, Self>) -> Self {
            Self { taken: 0 }
        }

        fn actions() -> &'static [()] {
            &[()]
        }

        fn weight((): (), phase: Phase) -> u32 {
            u32::from(phase == Phase::Chaos)
        }

        fn act(&mut self, (): (), _cx: &mut Cx<'_, Self>) {
            self.taken += 1;
            assert_ne!(self.taken, 8, "the planted bug");
        }

        fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
            match message {}
        }

        fn sometimes_sites() -> &'static [&'static str] {
            &["the hard case was built"]
        }
    }

    #[test]
    fn every_harness_has_one_sweep_and_the_night_runs_it() {
        let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let nightly = crate_dir.join("../../../.github/workflows/simulation-sweep.yml");
        let nightly = std::fs::read_to_string(nightly).expect("the nightly workflow");
        let mut harnesses = 0;
        for file in std::fs::read_dir(crate_dir.join("tests")).expect("the harnesses") {
            let file = file.expect("a harness").path();
            let harness = file.file_stem().and_then(|stem| stem.to_str());
            let harness = harness.expect("a harness has a plain name");
            if file.is_dir() {
                let owner = file.with_extension("rs");
                assert!(owner.is_file(), "{harness}/ holds modules of no harness");
                continue;
            }
            let source = std::fs::read_to_string(&file).expect("a harness");
            // What selects it, here and in the command that replays a seed.
            let sweeps = source.matches("_seed_sweep() {").count();
            assert_eq!(sweeps, 1, "{harness} must have one *_seed_sweep test");
            assert!(
                nightly.contains(&format!("harness: {harness},")),
                "{harness} is missing from the matrix of simulation-sweep.yml"
            );
            harnesses += 1;
        }
        assert!(harnesses >= 6, "found only {harnesses} harnesses");
    }
}
