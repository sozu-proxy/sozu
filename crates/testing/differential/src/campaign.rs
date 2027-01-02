//! Which seeds are compared, and how one of them is compared again alone.

use std::{
    any::Any,
    env,
    panic::{AssertUnwindSafe, catch_unwind},
    process::Command,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use sozu_sim::{campaign_seeds, env_u64, env_usize, seed_base};

use crate::{Conversation, Record, Scenario, mio, moonpool};

/// A sweep that finds so many failures stops there: they have one cause, and a worker that is
/// stuck on real sockets takes twenty seconds to show it.
const ENOUGH_FAILURES: usize = 10;

/// How many conversations play at the same time. Most of them wait for a deadline.
const CONVERSATIONS_AT_ONCE: usize = 16;

/// How many seeds [`Campaign::tells_one_story`] plays again.
const REPLAYED: usize = 100;

/// The variable that has a test print its stories instead.
const TELLS: &str = "SOZU_TELLS_ITS_STORIES";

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
        self.play_all(|seed| compare(&(self.draw)(seed)));
    }

    /// Play every seed of the sweep on Moonpool alone, for what nobody could compare: real
    /// sockets do not say what a network lost. The peers say what no right worker does.
    ///
    /// # Panics
    ///
    /// When the worker fails its peers on a seed: with what it did, and the command that
    /// plays that seed again.
    pub fn sweep_alone(&self) {
        if let Some(seed) = env_u64(&self.variable("SEED")) {
            let scenario = (self.draw)(seed);
            println!("{scenario:#?}");
            let record = moonpool::run(&scenario).0;
            println!("== on Moonpool ==\n{record}");
            let failures = record.failures.join("\n");
            return assert!(failures.is_empty(), "{}{failures}", self.replay(seed));
        }
        self.play_all(|seed| {
            let record = record("on Moonpool", || moonpool::run(&(self.draw)(seed)).0)?;
            match record.failures.is_empty() {
                true => Ok(()),
                false => Err(record.failures.join("\n")),
            }
        });
    }

    /// `play` every seed of the sweep, and report those that fail.
    fn play_all(&self, play: impl Fn(u64) -> Result<(), String> + Sync) {
        let count = env_usize(&self.variable("SEEDS")).unwrap_or(self.seeds);
        assert!(count > 0, "a sweep of no seed proves nothing");
        let seeds = campaign_seeds(seed_base(), count);
        println!("== {}: {count} seeds from {:#x} ==", self.test, seeds[0]);
        let width = (self.draw)(seeds[0]).at_once();
        report(at_once(width, &seeds, |seed| {
            play(*seed).map_err(|why| format!("{}{why}", self.replay(*seed)))
        }));
    }

    /// A seed that fails is worth something if it fails again: in another process, with other
    /// addresses in memory, other hash keys and other seeds before it, the worker on Moonpool
    /// is told the same things at the same times, and does the same. `test` is the name of the
    /// test that calls this, which plays the seeds again, from the last to the first.
    ///
    /// # Panics
    ///
    /// When two stories of a seed differ.
    pub fn tells_one_story(&self, test: &str) {
        let tell = |seed| {
            let (record, story) = moonpool::run(&(self.draw)(seed));
            format!("STORY {seed}: {story:?} {record:?}\n")
        };
        let mut seeds = campaign_seeds(seed_base(), REPLAYED);
        if env::var_os(TELLS).is_some() {
            seeds.reverse();
            let stories: String = seeds.into_iter().map(tell).collect();
            return print!("\n{stories}");
        }
        let mut other = Command::new(env::current_exe().expect("a test is a program"));
        other.args(["--exact", test, "--nocapture"]).env(TELLS, "1");
        let (mine, again) = thread::scope(|scope| {
            let again = scope.spawn(|| other.output().expect("a test runs twice"));
            let mine: Vec<String> = seeds.into_iter().map(tell).collect();
            (mine, again.join().expect("no panic"))
        });
        let again = String::from_utf8(again.stdout).expect("text");
        let again: Vec<&str> = again.lines().filter(|l| l.starts_with("STORY")).collect();
        assert_eq!(again.len(), mine.len());
        for (mine, again) in mine.iter().zip(again.into_iter().rev()) {
            assert_eq!(mine.trim_end(), again);
        }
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

/// `play` each of `items`, `width` at a time, and give what is wrong.
fn at_once<T: Sync>(
    width: usize,
    items: &[T],
    play: impl Fn(&T) -> Result<(), String> + Sync,
) -> Vec<String> {
    let next = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..width.min(items.len()) {
            scope.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let Err(why) = play(item) else {
                        continue;
                    };
                    let mut failures = failures.lock().expect("no panic");
                    failures.push(format!("{why}\n"));
                    if failures.len() >= ENOUGH_FAILURES {
                        next.store(items.len(), Ordering::Relaxed);
                    }
                }
            });
        }
    });
    failures.into_inner().expect("no panic")
}

/// # Panics
///
/// When there are `failures`.
fn report(failures: Vec<String>) {
    let count = failures.len();
    assert!(count == 0, "{count} failed\n{}", failures.concat());
}

/// Play each of `conversations` on mio once, and on Moonpool over a few networks, which
/// changes nothing. The variables of a [`Campaign`] whose knob is `CONVERSATION` say which
/// networks, and `SOZU_CONVERSATION` names the only conversation to play, and to print.
///
/// # Panics
///
/// When a peer does not hear what a conversation says, or when two runs of one differ.
pub fn play_conversations(conversations: Vec<Conversation>) {
    let only = env::var("SOZU_CONVERSATION").ok();
    let is_played = |its: &Conversation| only.as_ref().is_none_or(|only| *only == its.name);
    let played: Vec<_> = conversations.into_iter().filter(is_played).collect();
    assert!(!played.is_empty(), "no conversation is called {only:?}");
    let networks = match env_u64("SOZU_CONVERSATION_SIM_SEED") {
        Some(seed) => vec![seed],
        None => {
            let count = env_usize("SOZU_CONVERSATION_SIM_SEEDS").unwrap_or(3);
            assert!(count > 0, "mio alone proves nothing");
            campaign_seeds(seed_base(), count)
        }
    };
    let counts = (played.len(), networks.len());
    println!(
        "== {} conversations over {} networks ==",
        counts.0, counts.1
    );
    report(at_once(CONVERSATIONS_AT_ONCE, &played, |conversation| {
        let name = conversation.name;
        let replay = |seed: u64| {
            format!(
                "== {name} failed, replay it with: SOZU_CONVERSATION={name} \
                 SOZU_CONVERSATION_SIM_SEED={seed:#x} cargo test -p sozu-differential \
                 --test conversations seed_sweep -- --nocapture\n"
            )
        };
        let scenario = |seed| Scenario::written(conversation.clone(), seed);
        let on_mio = record("on mio", || mio::run(&scenario(0)));
        let on_mio = on_mio.and_then(followed);
        let on_mio = on_mio.map_err(|why| format!("{}on mio\n{why}", replay(0)))?;
        if only.is_some() {
            println!("{on_mio}");
        }
        for seed in &networks {
            let on_moonpool = record("on Moonpool", || moonpool::run(&scenario(*seed)).0);
            let on_moonpool = on_moonpool.and_then(followed);
            let judged = on_moonpool.and_then(|its| judge(&[on_mio.clone(), its]));
            judged.map_err(|why| format!("{}{why}", replay(*seed)))?;
        }
        Ok(())
    }));
}

/// `record`, unless its conversation went otherwise than written.
fn followed(record: Record) -> Result<Record, String> {
    match record.failures.is_empty() {
        true => Ok(record),
        false => Err(format!("{}\n{record}", record.failures.join("\n"))),
    }
}

/// What `run` gives, or its panic.
fn record(on: &str, run: impl FnOnce() -> Record) -> Result<Record, String> {
    catch_unwind(AssertUnwindSafe(run)).map_err(|panic| format!("{on}: {}", words(&*panic)))
}

/// Play `scenario` on both, and say what is wrong.
fn compare(scenario: &Scenario) -> Result<(), String> {
    let on_mio = record("on mio", || mio::run(scenario))?;
    let on_moonpool = record("on Moonpool", || moonpool::run(scenario).0)?;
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

    /// These tests are out of the reach of the one of `sozu-sim` that says the same of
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
            // The conversations are a directory, and `play_conversations` reads their knob.
            let knob = if test.is_dir() {
                "CONVERSATION".to_owned()
            } else {
                let source = fs::read_to_string(&test).expect("a comparison");
                let (_, knob) = source.split_once("knob: \"").expect("a campaign");
                let (knob, _) = knob.split_once('"').expect("the end of the name");
                knob.to_owned()
            };
            let test = test.file_stem().expect("a name").display();
            let line = format!("{{package: sozu-differential, harness: {test}, knob: {knob},");
            assert!(nightly.contains(&line), "no `{line}` in the workflow");
            found += 1;
        }
        assert_eq!(found, 9);
    }
}
