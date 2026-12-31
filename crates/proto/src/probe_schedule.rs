//! When the health checkers look at each cluster.
//!
//! A worker polls its checkers at the end of every turn of its event loop, thousands
//! of times a second, and a cluster is probed every few seconds. [`ProbeSchedule`]
//! keeps the clusters in the order of their dates, so a turn only looks at those whose
//! date has come, however many have a check.
//!
//! A cluster can be due and have nothing to probe: it has no backend, or a probe is
//! still in flight for each of them. It is then probed as soon as it has something, so
//! what gives it something must say so. The checkers know when a probe ends, and
//! `ProbedClusters` (`crates/proto/src/backends.rs`) tells them which clusters gained a
//! backend, or a check.
//!
//! Nothing here reads the clock: the caller gives the time.

use std::{
    collections::{BTreeSet, HashMap},
    time::{Duration, Instant},
};

use sozu_command::state::ClusterId;

/// The clusters that a checker probes, and when it looks at each of them next.
#[derive(Debug, Default)]
pub(crate) struct ProbeSchedule {
    clusters: HashMap<ClusterId, Cluster>,
    /// The same clusters in the order of their [`Cluster::next`], `None` first.
    queue: BTreeSet<(Option<Instant>, ClusterId)>,
}

/// The cycles of one cluster.
#[derive(Clone, Copy, Debug)]
struct Cluster {
    /// From the beginning of a cycle to the date of the next one.
    interval: Duration,
    /// When the last cycle began, `None` before the first.
    last: Option<Instant>,
    /// When to look at the cluster, `None` for the next turn. Later than
    /// [`Self::due`] when a turn came after that date and found nothing to probe.
    next: Option<Instant>,
}

impl Cluster {
    /// When the next cycle may begin, `None` for the next turn.
    fn due(&self) -> Option<Instant> {
        self.last.map(|last| last + self.interval)
    }
}

impl ProbeSchedule {
    /// Set the interval of a cluster, which the schedule may not know yet. Its next
    /// cycle is due that long after the last one, or at once when there was none.
    pub(crate) fn set_interval(&mut self, cluster_id: ClusterId, interval: Duration) {
        if let Some(cluster) = self.clusters.get_mut(&cluster_id) {
            cluster.interval = interval;
            self.wake(&cluster_id);
            return;
        }
        let cluster = Cluster {
            interval,
            last: None,
            next: None,
        };
        self.queue.insert((cluster.next, cluster_id.to_owned()));
        self.clusters.insert(cluster_id.to_owned(), cluster);
        #[cfg(debug_assertions)]
        self.check_cluster(&cluster_id);
    }

    /// Look at a cluster when its next cycle is due, even if a turn found it due
    /// already: it may have something to probe now.
    pub(crate) fn wake(&mut self, cluster_id: &ClusterId) {
        let Some(cluster) = self.clusters.get_mut(cluster_id) else {
            return;
        };
        let due = cluster.due();
        let next = std::mem::replace(&mut cluster.next, due);
        if next != due {
            self.queue.remove(&(next, cluster_id.to_owned()));
            self.queue.insert((due, cluster_id.to_owned()));
        }
        #[cfg(debug_assertions)]
        self.check_cluster(cluster_id);
    }

    /// The clusters whose date has come, in the order of their ids.
    ///
    /// The caller begins a cycle ([`Self::begin`]) for each one that has something to
    /// probe. The others stay due, and it says when that changes ([`Self::wake`]).
    /// They come back one interval later all the same: should it forget to say so, it
    /// would probe them late, and not never.
    pub(crate) fn take_due(&mut self, now: Instant) -> Vec<ClusterId> {
        let mut due = Vec::new();
        while self
            .queue
            .first()
            .is_some_and(|(next, _)| *next <= Some(now))
        {
            due.extend(self.queue.pop_first().map(|(_, cluster_id)| cluster_id));
        }
        for cluster_id in &due {
            if let Some(cluster) = self.clusters.get_mut(cluster_id) {
                cluster.next = Some(now + cluster.interval);
                self.queue.insert((cluster.next, cluster_id.to_owned()));
            }
        }
        due.sort_unstable();
        #[cfg(debug_assertions)]
        if !due.is_empty() {
            self.check_invariants();
        }
        due
    }

    /// A cycle of a cluster begins `now`.
    pub(crate) fn begin(&mut self, cluster_id: &ClusterId, now: Instant) {
        let cluster = self.clusters.get_mut(cluster_id);
        debug_assert!(cluster.is_some(), "only a cluster that is due can begin");
        if let Some(cluster) = cluster {
            debug_assert!(
                cluster.due() <= Some(now),
                "{cluster_id} begins a cycle before it is due"
            );
            cluster.last = Some(now);
            self.wake(cluster_id);
        }
    }

    /// Forget when a cluster was last probed: it is due at the next turn, like a new
    /// one.
    pub(crate) fn restart(&mut self, cluster_id: &str) {
        if let Some((cluster_id, cluster)) = self.clusters.remove_entry(cluster_id) {
            self.queue.remove(&(cluster.next, cluster_id.to_owned()));
            self.set_interval(cluster_id, cluster.interval);
        }
    }

    /// Forget a cluster.
    pub(crate) fn forget(&mut self, cluster_id: &str) {
        if let Some((cluster_id, cluster)) = self.clusters.remove_entry(cluster_id) {
            self.queue.remove(&(cluster.next, cluster_id));
        }
        debug_assert!(!self.clusters.contains_key(cluster_id));
        debug_assert_eq!(self.queue.len(), self.clusters.len());
    }

    /// When the last cycle of a cluster began, `None` before the first.
    pub(crate) fn last(&self, cluster_id: &str) -> Option<Instant> {
        self.clusters.get(cluster_id)?.last
    }

    /// The queue holds every cluster as [`Self::check_cluster`] wants it. Once per turn
    /// at most, because a turn can change every cluster.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        for cluster_id in self.clusters.keys() {
            self.check_cluster(cluster_id);
        }
    }

    /// The queue holds a cluster at its date and nowhere else, and that date does not
    /// come before the cycle that it is for.
    #[cfg(debug_assertions)]
    fn check_cluster(&self, cluster_id: &ClusterId) {
        let cluster = self.clusters[cluster_id];
        debug_assert!(
            self.queue.contains(&(cluster.next, cluster_id.to_owned())),
            "the queue holds {cluster_id} at its date"
        );
        debug_assert_eq!(
            self.queue.len(),
            self.clusters.len(),
            "the queue holds each cluster once"
        );
        debug_assert!(
            cluster.next >= cluster.due(),
            "nothing looks at {cluster_id} before its cycle is due"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);
    const INSTANT: Duration = Duration::from_nanos(1);

    /// A schedule of these clusters, whose intervals are in seconds.
    fn schedule(clusters: &[(&str, u64)]) -> ProbeSchedule {
        let mut schedule = ProbeSchedule::default();
        for (cluster_id, seconds) in clusters {
            schedule.set_interval((*cluster_id).into(), Duration::from_secs(*seconds));
        }
        schedule
    }

    /// The clusters that are due.
    fn due(schedule: &mut ProbeSchedule, now: Instant) -> Vec<String> {
        let due = schedule.take_due(now);
        due.iter().map(ToString::to_string).collect()
    }

    /// The clusters that are due, each of which begins a cycle.
    fn begun(schedule: &mut ProbeSchedule, now: Instant) -> Vec<String> {
        let due = due(schedule, now);
        for cluster_id in &due {
            schedule.begin(&cluster_id.as_str().into(), now);
        }
        due
    }

    /// The first cycle comes at once, and each of the next ones exactly one interval
    /// after the one before it.
    #[test]
    fn a_cycle_begins_one_interval_after_the_last_one() {
        let mut schedule = schedule(&[("a", 10)]);
        let start = Instant::now();
        assert_eq!(schedule.last("a"), None);
        assert_eq!(begun(&mut schedule, start), ["a"]);
        assert_eq!(schedule.last("a"), Some(start));

        assert!(begun(&mut schedule, start).is_empty(), "only one");
        let next = start + 10 * SECOND;
        assert!(begun(&mut schedule, next - INSTANT).is_empty());
        assert_eq!(begun(&mut schedule, next), ["a"]);

        // A turn that comes late moves the dates that follow.
        let late = next + 13 * SECOND;
        assert_eq!(begun(&mut schedule, late), ["a"]);
        assert!(begun(&mut schedule, late + 10 * SECOND - INSTANT).is_empty());
        assert_eq!(begun(&mut schedule, late + 10 * SECOND), ["a"]);
    }

    /// Each cluster follows its own interval. Those that are due in the same turn come
    /// in the order of their ids, whatever their dates and the order they were set in.
    #[test]
    fn the_clusters_that_are_due_come_in_the_order_of_their_ids() {
        let mut schedule = schedule(&[("c", 1), ("a", 3), ("d", 2), ("b", 3)]);
        let start = Instant::now();
        assert_eq!(begun(&mut schedule, start), ["a", "b", "c", "d"]);
        assert_eq!(begun(&mut schedule, start + SECOND), ["c"]);
        assert_eq!(begun(&mut schedule, start + 2 * SECOND), ["c", "d"]);
        assert_eq!(begun(&mut schedule, start + 3 * SECOND), ["a", "b", "c"]);
        // `c` and `d` are due since the fourth second, `a` and `b` since the sixth.
        let late = start + 7 * SECOND;
        assert_eq!(begun(&mut schedule, late), ["a", "b", "c", "d"]);
    }

    /// A new interval counts from the last cycle, not from the time it was set at. It
    /// neither begins a cycle nor starts the wait again.
    #[test]
    fn a_new_interval_counts_from_the_last_cycle() {
        let start = Instant::now();
        for (seconds, due) in [(4, 5), (5, 5), (6, 6), (20, 20)] {
            let mut schedule = schedule(&[("a", 10)]);
            assert_eq!(begun(&mut schedule, start), ["a"]);
            assert!(begun(&mut schedule, start + 5 * SECOND - INSTANT).is_empty());
            schedule.set_interval("a".into(), seconds * SECOND);
            assert_eq!(schedule.last("a"), Some(start), "the last cycle stays");
            let due = start + due * SECOND;
            if due > start + 5 * SECOND {
                assert!(begun(&mut schedule, due - INSTANT).is_empty());
            }
            assert_eq!(begun(&mut schedule, due), ["a"], "{seconds} s");
        }
    }

    /// A cluster that is due and has nothing to probe costs no turn anything, until the
    /// caller says that this may have changed. It is then due at once, and a cluster
    /// that was not due still is not.
    #[test]
    fn a_cluster_with_nothing_to_probe_waits_to_be_woken() {
        let mut schedule = schedule(&[("a", 10), ("b", 10)]);
        let (a, b) = (ClusterId::from("a"), ClusterId::from("b"));
        let start = Instant::now();
        assert_eq!(due(&mut schedule, start), ["a", "b"]);
        schedule.begin(&b, start);
        assert!(due(&mut schedule, start + SECOND).is_empty());

        schedule.wake(&a);
        schedule.wake(&b);
        assert_eq!(due(&mut schedule, start + SECOND), ["a"]);
        schedule.begin(&a, start + SECOND);
        assert_eq!(due(&mut schedule, start + 10 * SECOND), ["b"]);
        assert_eq!(due(&mut schedule, start + 11 * SECOND), ["a"]);

        assert!(due(&mut schedule, start + 12 * SECOND).is_empty());
        for cluster_id in [&a, &b, &a] {
            schedule.wake(cluster_id);
        }
        assert_eq!(due(&mut schedule, start + 12 * SECOND), ["a", "b"]);
    }

    /// The caller that forgets to wake a cluster finds it again one interval later.
    #[test]
    fn a_cluster_that_nobody_wakes_comes_back_one_interval_later() {
        let mut schedule = schedule(&[("a", 10)]);
        let start = Instant::now();
        assert_eq!(due(&mut schedule, start), ["a"]);
        assert!(due(&mut schedule, start + 10 * SECOND - INSTANT).is_empty());
        assert_eq!(due(&mut schedule, start + 10 * SECOND), ["a"]);
        assert_eq!(schedule.last("a"), None, "no cycle began");
    }

    /// A cluster that starts again is due at once, whether it was waiting for its next
    /// cycle or for something to probe. One that is forgotten comes back only if it is
    /// set again, and it is then a new one.
    #[test]
    fn a_cluster_starts_again_or_is_forgotten() {
        let start = Instant::now();
        for begins in [false, true] {
            let mut schedule = schedule(&[("a", 10), ("b", 10)]);
            for cluster_id in schedule.take_due(start) {
                if begins {
                    schedule.begin(&cluster_id, start);
                }
            }
            schedule.restart("a");
            assert_eq!(schedule.last("a"), None);
            assert_eq!(begun(&mut schedule, start), ["a"], "with its interval");
            schedule.forget("b");
            assert_eq!(schedule.last("b"), None);
            assert_eq!(begun(&mut schedule, start + 10 * SECOND), ["a"]);
            schedule.set_interval("b".into(), 10 * SECOND);
            assert_eq!(begun(&mut schedule, start + 11 * SECOND), ["b"]);
        }
    }

    /// The schedule ignores what it is told of a cluster that it does not hold.
    #[test]
    fn a_cluster_that_is_not_probed_is_ignored() {
        let mut schedule = schedule(&[("a", 10)]);
        schedule.wake(&"b".into());
        schedule.restart("b");
        schedule.forget("b");
        assert_eq!(schedule.last("b"), None);
        assert_eq!(begun(&mut schedule, Instant::now()), ["a"]);
    }
}
