//! What the seeds draw, watched without a worker.

use std::collections::{BTreeMap, BTreeSet};

use sozu_lib::metrics::names::udp as names;

use super::*;

/// What a run does without a worker, where a new flow goes to the first backend that may
/// have it. It gives the kinds of its acts, and what the worker would count.
fn play(seed: u64) -> (BTreeSet<String>, BTreeMap<&'static str, i64>) {
    let flows = Flows::draw(&mut Rng::new(seed));
    let (_, mut model, mut rng) = flows.begin(seed);
    let mut kinds = BTreeSet::new();
    let speaks = |model: &mut Model, who, front, sizes: &[usize]| {
        for size in sizes {
            let fate = model.speaks(who, front, *size);
            if let Fate::Opens(backends) = &fate {
                let first = *backends.first().expect("one of them");
                model.opens(who, front, *size, first);
            }
        }
    };
    for _ in 0..flows.acts {
        let act = model.draw(&mut rng);
        let word = |text: String| {
            let end = text.find(|c: char| !c.is_ascii_alphabetic());
            text[..end.unwrap_or(text.len())].to_owned()
        };
        let name = word(format!("{act:?}"));
        kinds.insert(match &act {
            Act::Orders(order, says) => format!("{} {says:?}", word(format!("{order:?}"))),
            Act::Crowds { are_answered, .. } => format!("{name} {are_answered}"),
            Act::Rests(time) => format!("{name} {time:?}"),
            _ => name,
        });
        match act {
            Act::Speaks {
                client,
                front,
                sizes,
            } => speaks(&mut model, Who::Client(client), front, &sizes),
            Act::Answers {
                client,
                front,
                sizes,
            } => sizes.iter().for_each(|size| {
                model.answers(Who::Client(client), front, *size);
            }),
            Act::Crowds {
                front,
                first,
                count,
                are_answered,
            } => {
                let crowd = (first..first + count).map(Who::PasserBy);
                for who in crowd.clone() {
                    speaks(&mut model, who, front, &[LEAST]);
                }
                for who in crowd.filter(|_| are_answered) {
                    model.answers(who, front, LEAST);
                }
            }
            Act::Rests(time) => model.rests(time),
            _ => {}
        }
    }
    (kinds, model.counts().clone())
}

/// What is rare, or takes several acts to come to.
const RARE: [&str; 21] = [
    "Activate MainRefuses",
    "Activate Yes",
    "AddCluster Yes",
    "AddLine MainRefuses",
    "AddLine WorkerRefuses",
    "AnswersTooLate",
    "Crowds false",
    "Crowds true",
    "Deactivate WorkerRefuses",
    "Deactivate Yes",
    "Insists",
    "Opens",
    "Patch MainRefuses",
    "Patch Yes",
    "RemoveBackend Yes",
    "RemoveCluster Yes",
    "RemoveLine Yes",
    "RemoveListener Yes",
    "Rests 1s",
    "Rests 2.5s",
    "Shuts",
];

#[test]
fn the_seeds_draw_what_is_rare() {
    let mut kinds = BTreeSet::new();
    let mut counts = BTreeMap::<_, i64>::new();
    for seed in 0..1_500 {
        let run = play(seed);
        kinds.extend(run.0);
        for (name, count) in run.1 {
            *counts.entry(name).or_default() += count;
        }
    }
    let missing: Vec<_> = RARE.iter().filter(|its| !kinds.contains(**its)).collect();
    assert!(missing.is_empty(), "no seed draws {missing:?}: {kinds:#?}");
    let count = |name: &&&str| counts.get(**name).copied().unwrap_or(0);
    let missing: Vec<_> = COUNTED.iter().filter(|its| count(its) == 0).collect();
    // A datagram that waits for a flow which ends takes a socket that is full: `losses` has
    // some.
    assert_eq!(missing, [&names::DROPPED_UNKNOWN_FLOW]);
}
