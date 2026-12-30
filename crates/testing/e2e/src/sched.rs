//! Scheduler accounting for tests that time a round trip on a shared host.
//!
//! A round trip timed with `Instant` includes every moment a thread on its
//! path was runnable but waiting for a CPU. On an idle host that is close to
//! nothing; on a loaded one (a CI runner, the parallel `cargo test` harness, a
//! busy workstation) it alone can exceed a budget written for sozu. Linux
//! reports that wait per thread as the second field of
//! `/proc/self/task/<tid>/schedstat`, "time spent waiting on a runqueue" in
//! nanoseconds (`Documentation/scheduler/sched-stats.rst`), so a test can take
//! it out of what it measures.
//!
//! What it does NOT remove is time a thread spent blocked: a `sleep`, a wait
//! in `epoll_wait` for a timer, a connect that the kernel has not completed.
//! Those are exactly what a latency budget on sozu is meant to catch.

use std::time::{Duration, Instant};

/// Kernel id of the calling thread, to pass to [`run_queue_delay`]. `None`
/// where the kernel offers no per-thread scheduler statistics.
pub fn current_tid() -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: gettid(2) takes no argument and cannot fail.
        Some(unsafe { libc::gettid() })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Cumulative time the threads `tids` have spent runnable but not running.
///
/// A thread whose statistics cannot be read (`None`, an exited thread, a
/// kernel built without `CONFIG_SCHED_INFO`) counts as zero, so the caller
/// subtracts less, never more: the difference of two readings is the delay to
/// take out of the span between them, and with `saturating_sub` a thread that
/// exits in between only shrinks it. To count a worker that stops within the
/// span, take its own total from
/// [`Worker::server_end`](crate::sozu::worker::Worker::server_end).
pub fn run_queue_delay(tids: &[Option<i32>]) -> Duration {
    let nanos = tids
        .iter()
        .flatten()
        .filter_map(|tid| std::fs::read_to_string(format!("/proc/self/task/{tid}/schedstat")).ok())
        .filter_map(|stat| stat.split_whitespace().nth(1)?.parse::<u64>().ok())
        .sum();
    Duration::from_nanos(nanos)
}

/// How long the threads of a path may take, without what they wait for a CPU.
///
/// [`run_queue_delay`] alone is not enough for a test that gives up: the kernel
/// adds a wait to the total of a thread when that wait ends. A thread that has
/// been queued for seconds, which happens on a loaded host, still shows none.
pub struct Patience {
    threads: Vec<(Option<i32>, ThreadTimes)>,
    limit: Duration,
    spent: Duration,
    seen_at: Instant,
}

impl Patience {
    pub fn new(limit: Duration, tids: &[Option<i32>]) -> Self {
        Self {
            threads: tids
                .iter()
                .map(|tid| (*tid, ThreadTimes::of(*tid)))
                .collect(),
            limit,
            spent: Duration::ZERO,
            seen_at: Instant::now(),
        }
    }

    /// Whether some of the limit is left. Call it often: a thread that is queued
    /// between two calls is taken to have been so for the whole time between them.
    pub fn is_left(&mut self) -> bool {
        let elapsed = self.seen_at.elapsed();
        if elapsed < SHORTEST_SLICE {
            return self.spent < self.limit;
        }
        self.seen_at += elapsed;
        let waited: Duration = self
            .threads
            .iter_mut()
            .map(|(tid, before)| {
                let now = ThreadTimes::of(*tid);
                let waited = now.waited_since(before, elapsed);
                *before = now;
                waited
            })
            .sum();
        self.spent += elapsed.saturating_sub(waited);
        self.spent < self.limit
    }
}

/// The kernel updates the times of a running thread at its clock tick, 10 ms at
/// most. Looked at more often, a thread that runs looks like one that is queued.
const SHORTEST_SLICE: Duration = Duration::from_millis(20);

/// What the kernel says of a thread. All zero if it says nothing: no wait is
/// then taken out.
#[derive(Clone, Copy, Debug, Default)]
struct ThreadTimes {
    /// Running, or waiting for a CPU.
    runnable: bool,
    ran: Duration,
    waited: Duration,
}

impl ThreadTimes {
    fn of(tid: Option<i32>) -> Self {
        let read = |file| {
            let tid = tid?;
            std::fs::read_to_string(format!("/proc/self/task/{tid}/{file}")).ok()
        };
        let schedstat = read("schedstat").unwrap_or_default();
        let mut times = schedstat
            .split_whitespace()
            .map(|nanos| Duration::from_nanos(nanos.parse().unwrap_or_default()));
        let ran = times.next().unwrap_or_default();
        let waited = times.next().unwrap_or_default();
        // A kernel without these times gives none, or zero, whatever the state. The
        // state follows the name, which is between parentheses and can hold some.
        let runnable = !ran.is_zero()
            && read("stat")
                .is_some_and(|stat| stat.rsplit(") ").next().is_some_and(|s| s.starts_with('R')));
        Self {
            runnable,
            ran,
            waited,
        }
    }

    /// What the thread waited for a CPU during the last `elapsed`, `before` being
    /// how it was then.
    fn waited_since(&self, before: &Self, elapsed: Duration) -> Duration {
        if self.runnable && self.ran == before.ran && self.waited == before.waited {
            return elapsed;
        }
        self.waited.saturating_sub(before.waited).min(elapsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLICE: Duration = Duration::from_millis(100);

    fn times(runnable: bool, ran: u64, waited: u64) -> ThreadTimes {
        ThreadTimes {
            runnable,
            ran: Duration::from_millis(ran),
            waited: Duration::from_millis(waited),
        }
    }

    #[test]
    fn a_wait_for_a_cpu_is_counted_before_it_ends_and_only_once() {
        let before = times(true, 5, 88);
        let queued = times(true, 5, 88);
        assert_eq!(queued.waited_since(&before, SLICE), SLICE);
        // Its wait of four seconds ends within this slice.
        let running = times(true, 6, 4088);
        assert_eq!(running.waited_since(&queued, SLICE), SLICE);
        let later = times(false, 7, 4118);
        assert_eq!(
            later.waited_since(&running, SLICE),
            Duration::from_millis(30)
        );
    }

    #[test]
    fn a_thread_that_blocks_or_runs_does_not_wait_for_a_cpu() {
        let before = times(false, 5, 88);
        assert_eq!(
            times(false, 5, 88).waited_since(&before, SLICE),
            Duration::ZERO
        );
        assert_eq!(
            times(true, 105, 88).waited_since(&before, SLICE),
            Duration::ZERO
        );
    }

    /// To SEE THIS RED: set [`SHORTEST_SLICE`] to zero.
    #[test]
    fn patience_runs_out_on_a_thread_that_never_blocks() {
        let limit = Duration::from_millis(100);
        let before = ThreadTimes::of(current_tid());
        let mut patience = Patience::new(limit, &[current_tid()]);
        while patience.is_left() {}
        let ran = ThreadTimes::of(current_tid()).ran - before.ran;
        assert!(ran < 5 * limit, "ran {ran:?} for a limit of {limit:?}");
    }

    /// A path that is blocked, not queued, loses patience at the limit.
    #[test]
    fn patience_runs_out_on_a_thread_that_sleeps() {
        let limit = Duration::from_millis(200);
        let started = Instant::now();
        let mut patience = Patience::new(limit, &[current_tid()]);
        while patience.is_left() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started.elapsed() >= limit);
    }
}
