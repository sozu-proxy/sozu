//! What a run leaves to compare.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use sozu_command_lib::proto::command::{WorkerMetrics, filtered_metrics::Inner};
use sozu_lib::metrics::names;

use crate::play::Places;

/// The counters and the gauges of a worker, by the cluster, the backend and the name.
pub type Counters = BTreeMap<String, i64>;

/// What happened, in words that do not depend on the runtime: who saw what, in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub seen: BTreeMap<String, Vec<String>>,
    /// What the worker wrote in its access log, sorted.
    pub logs: Vec<String>,
    pub counters: Counters,
    /// What no right worker does, even if both do the same.
    pub failures: Vec<String>,
}

impl Record {
    /// What differs from `other`, `None` when nothing does. `-` is what `self` has.
    pub fn difference(&self, other: &Record) -> Option<String> {
        let mut lines = Vec::new();
        let who = self.seen.keys().chain(other.seen.keys());
        for who in who.collect::<BTreeSet<_>>() {
            let nothing = Vec::new();
            let mine = self.seen.get(who).unwrap_or(&nothing);
            let theirs = other.seen.get(who).unwrap_or(&nothing);
            for at in 0..mine.len().max(theirs.len()) {
                let (mine, theirs) = (mine.get(at), theirs.get(at));
                if mine != theirs {
                    let or_nothing = |line: Option<&String>| line.cloned().unwrap_or_default();
                    lines.push(format!("{who}, {at}\n  - {}", or_nothing(mine)));
                    lines.push(format!("  + {}", or_nothing(theirs)));
                    break;
                }
            }
        }
        let logs = (&self.logs, &other.logs);
        for (sign, mine, theirs) in [('-', logs.0, logs.1), ('+', logs.1, logs.0)] {
            let mut left = theirs.clone();
            for line in mine {
                match left.iter().position(|other| other == line) {
                    Some(at) => drop(left.swap_remove(at)),
                    None => lines.push(format!("access log\n  {sign} {line}")),
                }
            }
        }
        let names = self.counters.keys().chain(other.counters.keys());
        for name in names.collect::<BTreeSet<_>>() {
            let (mine, theirs) = (self.counters.get(name), other.counters.get(name));
            if mine != theirs {
                lines.push(format!("{name}: {mine:?}, {theirs:?}"));
            }
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

impl fmt::Display for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (who, lines) in &self.seen {
            writeln!(f, "{who}")?;
            for line in lines {
                writeln!(f, "  {line}")?;
            }
        }
        if !self.logs.is_empty() {
            writeln!(f, "access log")?;
        }
        for line in &self.logs {
            writeln!(f, "  {line}")?;
        }
        for (name, value) in &self.counters {
            writeln!(f, "{name} = {value}")?;
        }
        Ok(())
    }
}

/// Where the peers write what they see.
#[derive(Default)]
pub(crate) struct Log {
    seen: RefCell<BTreeMap<String, Vec<String>>>,
    failures: RefCell<Vec<String>>,
}

impl Log {
    pub fn say(&self, who: &str, line: String) {
        let mut seen = self.seen.borrow_mut();
        seen.entry(who.to_owned()).or_default().push(line);
    }

    pub fn fail(&self, line: String) {
        self.failures.borrow_mut().push(line);
    }

    /// What everybody said, and what failed.
    pub fn take(&self) -> (BTreeMap<String, Vec<String>>, Vec<String>) {
        (self.seen.take(), self.failures.take())
    }
}

/// `text` without what no two runs share: the addresses of `places`, and the ids that the
/// worker draws.
pub(crate) fn plain(text: &str, places: &Places) -> String {
    let is_in_a_word = |c: char| c.is_ascii_alphanumeric() || c == '.';
    let mut plain = String::new();
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let size = rest.find(|c| !is_in_a_word(c)).unwrap_or(rest.len());
        let (word, behind) = rest.split_at(size.max(first.len_utf8()));
        rest = behind;
        let name = word.parse().ok().and_then(|address| places.name(address));
        match name {
            None if is_id(word) => plain += "ID",
            None => plain += word,
            Some(name) => {
                plain += name;
                let digits = |port: &str| port.bytes().take_while(u8::is_ascii_digit).count();
                if let Some(port) = rest.strip_prefix(':')
                    && digits(port) > 0
                {
                    plain += ":PORT";
                    rest = &port[digits(port)..];
                }
            }
        }
    }
    plain
}

/// A ULID.
pub(crate) fn is_id(word: &str) -> bool {
    let mut bytes = word.bytes();
    word.len() == 26 && bytes.all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
}

/// The numbers that a worker answers, without those that measure time or the machine.
pub(crate) fn counters(metrics: WorkerMetrics) -> Counters {
    let mut owners = vec![(String::new(), metrics.proxy)];
    for (id, cluster) in metrics.clusters {
        for backend in cluster.backends {
            owners.push((format!("{id}/{} ", backend.backend_id), backend.metrics));
        }
        owners.push((format!("{id} "), cluster.cluster));
    }
    let mut counters = Counters::new();
    for (owner, metrics) in owners {
        for (name, metric) in metrics {
            // The pool belongs to the process, which runs other workers. The table of the
            // sessions is counted at the end of a turn, and a query comes before it.
            let is_of_the_run = [
                "buffer.",
                "slab.",
                names::process::UPTIME_SECONDS,
                names::accept_queue::SATURATED_SECONDS,
            ];
            if is_of_the_run.iter().any(|its| name.starts_with(its)) {
                continue;
            }
            let value = match metric.inner {
                Some(Inner::Count(count)) => count,
                Some(Inner::Gauge(value)) => value as i64,
                _ => continue,
            };
            // Which bucket a source falls in depends on its address.
            let name = match name.split_once("per_source.bucket_") {
                Some((family, _)) => format!("{family}per_source"),
                None => name,
            };
            *counters.entry(format!("{owner}{name}")).or_default() += value;
        }
    }
    counters
}
