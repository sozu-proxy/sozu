//! Which seeds are compared, and how one of them is compared again alone.

use std::{
    any::Any,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use sozu_sim::{campaign_seeds, env_u64, env_usize, seed_base};

use crate::{Record, Scenario, mio, moonpool};

/// How many scenarios play at the same time. Most of them wait for a peer that pauses.
const AT_ONCE: usize = 6;

/// A sweep that finds so many failures stops there: they have one cause, and a worker that is
/// stuck on real sockets takes twenty seconds to show it.
const ENOUGH_FAILURES: usize = 10;

/// The scenarios that one test compares. As for the simulations of `sozu-sim`:
///
/// | Variable | Meaning |
/// |---|---|
/// | `SOZU_<KNOB>_SIM_SEED` | compare this one seed, and print what both workers did |
/// | `SOZU_<KNOB>_SIM_SEEDS` | how many seeds a sweep compares |
/// | `SOZU_SIM_SEED_BASE` | the first seed of the sweep, for every test |
#[derive(Clone, Copy, Debug)]
pub struct Campaign {
    /// The test, as Cargo names it: `env!("CARGO_CRATE_NAME")`.
    pub test: &'static str,
    /// `TCP_ON_BOTH` for `SOZU_TCP_ON_BOTH_SIM_SEED`.
    pub knob: &'static str,
    /// How many seeds a sweep compares.
    pub seeds: usize,
    pub draw: fn(u64) -> Scenario,
}

impl Campaign {
    /// Compare every seed of the sweep, or the one that the environment names.
    ///
    /// # Panics
    ///
    /// When the two workers differ on a seed, or when one of them fails its peers: with what
    /// differs, and the command that compares that seed again.
    pub fn sweep(&self) {
        if let Some(seed) = env_u64(&self.variable("SEED")) {
            let scenario = (self.draw)(seed);
            println!("{scenario:#?}");
            let both = [mio::run(&scenario), moonpool::run(&scenario).0];
            println!("== on mio ==\n{}\n== on Moonpool ==\n{}", both[0], both[1]);
            let verdict = judge(&both);
            return verdict.unwrap_or_else(|why| panic!("{}{why}", self.replay(seed)));
        }
        let count = env_usize(&self.variable("SEEDS")).unwrap_or(self.seeds);
        assert!(count > 0, "a sweep of no seed proves nothing");
        let seeds = campaign_seeds(seed_base(), count);
        println!("== {}: {count} seeds from {:#x} ==", self.test, seeds[0]);
        let next = AtomicUsize::new(0);
        let failures = Mutex::new(Vec::new());
        thread::scope(|scope| {
            for _ in 0..AT_ONCE {
                scope.spawn(|| {
                    while let Some(&seed) = seeds.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let Err(why) = compare(&(self.draw)(seed)) else {
                            continue;
                        };
                        let mut failures = failures.lock().expect("no panic");
                        failures.push(format!("{}{why}\n", self.replay(seed)));
                        if failures.len() >= ENOUGH_FAILURES {
                            next.store(count, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        let failures = failures.into_inner().expect("no panic");
        assert!(
            failures.is_empty(),
            "{} seeds failed\n{}",
            failures.len(),
            failures.concat()
        );
    }

    /// The line that says how to compare `seed` again. The nightly sweep looks for it
    /// (`.github/workflows/simulation-sweep.yml`).
    fn replay(&self, seed: u64) -> String {
        format!(
            "== {} failed, replay it with: {}={seed:#x} cargo test -p sozu-differential \
             --test {} seed_sweep -- --nocapture\n",
            self.test,
            self.variable("SEED"),
            self.test,
        )
    }

    fn variable(&self, name: &str) -> String {
        format!("SOZU_{}_SIM_{name}", self.knob)
    }
}

/// Play `scenario` on both, and say what is wrong.
fn compare(scenario: &Scenario) -> Result<(), String> {
    let play = |on: &str, run: &dyn Fn() -> Record| {
        catch_unwind(AssertUnwindSafe(run)).map_err(|panic| format!("{on}: {}", words(&*panic)))
    };
    let on_mio = play("on mio", &|| mio::run(scenario))?;
    let on_moonpool = play("on Moonpool", &|| moonpool::run(scenario).0)?;
    judge(&[on_mio, on_moonpool])
}

/// What is wrong with the runs of one scenario, on mio and on Moonpool.
fn judge([on_mio, on_moonpool]: &[Record; 2]) -> Result<(), String> {
    let mut wrong = Vec::new();
    for (on, record) in [("mio", on_mio), ("Moonpool", on_moonpool)] {
        let failures = record.failures.iter();
        wrong.extend(failures.map(|failure| format!("on {on}, {failure}")));
    }
    if let Some(difference) = on_mio.difference(on_moonpool) {
        wrong.push(format!("- on mio, + on Moonpool\n{difference}"));
    }
    match wrong.is_empty() {
        true => Ok(()),
        false => Err(wrong.join("\n")),
    }
}

fn words(panic: &(dyn Any + Send)) -> &str {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    text.or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("a panic without words")
}

#[cfg(test)]
mod tests {
    use std::fs;

    /// The two tests are out of the reach of the one of `sozu-sim` that says the same of
    /// its harnesses.
    #[test]
    fn the_night_runs_every_comparison() {
        let here = env!("CARGO_MANIFEST_DIR");
        let nightly = format!("{here}/../../../.github/workflows/simulation-sweep.yml");
        let nightly = fs::read_to_string(nightly).expect("the nightly workflow");
        let tests = fs::read_dir(format!("{here}/tests")).expect("the comparisons");
        let mut found = 0;
        for test in tests {
            let test = test.expect("a comparison").path();
            let source = fs::read_to_string(&test).expect("a comparison");
            let (_, knob) = source.split_once("knob: \"").expect("a campaign");
            let (knob, _) = knob.split_once('"').expect("the end of the name");
            let test = test.file_stem().expect("a name").display();
            let line = format!("{{package: sozu-differential, harness: {test}, knob: {knob},");
            assert!(nightly.contains(&line), "no `{line}` in the workflow");
            found += 1;
        }
        assert_eq!(found, 2);
    }
}
