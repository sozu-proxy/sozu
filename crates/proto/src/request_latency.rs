//! How long a backend takes to answer a request, which is what `LEAST_LOADED` and
//! `POWER_OF_TWO` share the requests by under `LoadMetric::RequestLatency`
//! (sozu-proxy/sozu#676).
//!
//! The mux says when a request goes to a backend, when the head of its answer comes, and
//! when it ends without one (`BackendChange::Answer`,
//! `crates/proto/src/protocol/mux/mod.rs`). [`RequestLatency`] makes one figure of it,
//! [`RequestLatency::expected`]: the time that the next request should take. The policies
//! make a share of it (`LatencyShares`, `crates/proto/src/load_balancing.rs`).
//!
//! An average of the answers alone would mislead in three ways:
//!
//! - **A failure is fast.** A backend that answers `503` at once, or that closes each
//!   connection, would be the fastest of all and get every request. So a failure never
//!   makes a backend look faster, each one in a row doubles the time that is expected of it,
//!   and that lasts longer and longer (`Failures`).
//! - **A backend that hangs says nothing.** Its average would stay what it was while its
//!   requests wait, for a connection or for an answer. So its silence counts once a second
//!   request waits with the first one (`Silence`).
//! - **Nothing is known of a new backend**, and little of one that was idle for long. Either
//!   is supposed to be as fast as the fastest one that it is compared with. So it gets the
//!   share of its weight, neither nothing nor everything, and what is known of a backend
//!   fades toward that and not toward zero.
//!
//! It is the mean of the recent answers and not their peak, which
//! `LoadMetric::ConnectionTime` keeps: of two backends that are alike, the one that gets more
//! requests shows the higher peak, and would lose the share that its weight gives it.

use std::time::{Duration, Instant};

/// How fast what is known of a backend fades, in nanoseconds: by 63 % in one second, as its
/// connection times do (`PeakEWMA::new`, `crates/proto/src/lib.rs`).
const DECAY: f64 = 1_000_000_000.0;

/// The least that an answer is taken for, in nanoseconds: one millisecond. An answer is timed
/// in turns of the event loop, so the difference between two that are faster than that is
/// mostly chance. One that came in the turn that sent its request took no time at all, and
/// its backend would be infinitely faster than another one.
pub const SHORTEST: f64 = 1_000_000.0;

/// The most that failures alone make of a time, in nanoseconds: one minute.
const LONGEST_PENALTY: f64 = 60_000_000_000.0;

/// What a backend is supposed to take when nothing is known, neither of it nor of the others,
/// in nanoseconds: 50 ms, as a new one is to connect (`PeakEWMA::new`).
pub const SUPPOSED: f64 = 50_000_000.0;

/// How long the penalty of a failure stays whole before it fades, at least and at most.
const SHORTEST_HOLD: Duration = Duration::from_secs(1);
const LONGEST_HOLD: Duration = Duration::from_secs(300);

/// A time, in nanoseconds, as it was known at an instant.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Known {
    time: f64,
    at: Instant,
    /// How many times it is the mean of, when it was known, where an older one counts for what
    /// is left of it ([`Known::remainder`]).
    answers: f64,
}

impl Known {
    /// What is left of it at `now`, as it fades toward `rest`. Nothing fades before `at`, and a
    /// time that is shorter than `rest` is `rest`.
    fn toward(&self, rest: f64, now: Instant) -> f64 {
        if self.time <= rest {
            return rest;
        }
        let highest = self.time;
        let remainder = self.remainder(now);
        debug_assert!((0.0..=1.0).contains(&remainder), "a time only fades");
        // The difference of two numbers rounds, and its sum with one of them can be a little
        // more than the other.
        let faded = match remainder {
            1.0 => highest,
            _ => rest + (highest - rest) * remainder,
        };
        debug_assert!(
            (rest..=highest).contains(&faded),
            "a time fades to what it rests at, no lower, and never grows"
        );
        faded
    }

    /// From 1 at the instant that the time was known at down to 0: `e^(-elapsed/decay)`.
    fn remainder(&self, now: Instant) -> f64 {
        let elapsed = now.saturating_duration_since(self.at);
        (-nanoseconds(elapsed) / DECAY).exp()
    }

    fn new(time: f64, at: Instant) -> Self {
        let answers = 1.0;
        Self { time, at, answers }
    }

    /// Fold another time into the mean: the older the others are, the more it weighs.
    fn observe(&mut self, time: f64, now: Instant) {
        self.answers = self.answers * self.remainder(now) + 1.0;
        debug_assert!(self.answers >= 1.0, "the last one counts for one");
        let mean = self.time + (time - self.time) / self.answers;
        // The mean of two numbers can round to a little outside of them.
        self.time = mean.clamp(self.time.min(time), self.time.max(time));
        self.at = now;
    }
}

/// The failures of a backend that few answers made up for.
///
/// Each doubles the time that is expected of the backend. What is known fades within seconds,
/// and with little traffic that is before the next request comes: a backend that only fails
/// would then be tried as often as another one. So the penalty first stays whole, for as long
/// as the backend had been failing when it failed last. One that has failed for a minute is
/// tried again a minute later, and two minutes after that.
///
/// A good answer suspends the penalty and takes one failure off the count. So one is enough to
/// bring the backend back, and one that fails every other time is found out all the same: its
/// next failure takes the count up where it was. They are forgotten when as many answers came,
/// when as long went by since the last one as the backend had been failing, or when a health
/// check finds the backend up again ([`RequestLatency::forgive`]).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Failures {
    /// How long the backend should take to answer, as it was known when it began to fail, or
    /// the longest wait since, in nanoseconds.
    supposed: f64,
    /// The failures, less the answers since.
    count: u32,
    since: Instant,
    last: Instant,
    /// Whether an answer came after the last one.
    is_suspended: bool,
}

impl Failures {
    /// How long the penalty stays whole.
    fn hold(&self) -> Duration {
        let failing_for = self.last.saturating_duration_since(self.since);
        failing_for.clamp(SHORTEST_HOLD, LONGEST_HOLD)
    }

    /// The time that the next answer should take, in nanoseconds, when a backend without a
    /// failure should take `rest`.
    fn penalty(&self, rest: f64, now: Instant) -> f64 {
        debug_assert!(self.count > 0, "failures are forgotten when none is left");
        if self.is_suspended {
            return rest;
        }
        // Two to the power of 36 makes more than a minute of a millisecond.
        let doubled = self.supposed.max(rest) * f64::from(2_u8).powi(self.count.min(36) as i32);
        let longest = doubled.min(LONGEST_PENALTY).max(self.supposed);
        let whole = Known::new(longest, self.last + self.hold());
        whole.toward(rest, now)
    }
}

/// A backend that was asked for something and gave no sign since: it opened no connection and
/// answered nothing, not even with a failure.
///
/// A request that waits for long says little of its backend: a long poll waits for a minute
/// beside requests that are answered at once. What tells the two apart is another request, and
/// it takes that one to know. So the silence of a backend counts from the second request on, and
/// one more goes there as on any other backend each time that the silence is [`Silence::PATIENCE`]
/// times as long as when the last one went. A backend that hangs for thirty seconds gets a few
/// requests more, whatever the traffic. One that only has long polls answers the next request,
/// and all that it had before are forgotten, for good.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Silence {
    /// When the first request went that the backend gave no sign after.
    since: Instant,
    /// When the last one went.
    last: Instant,
}

impl Silence {
    const PATIENCE: u32 = 4;

    /// How long the backend has been silent, while that says something of it, and zero
    /// otherwise.
    fn counted(&self, now: Instant) -> Duration {
        let asked_for = self.last.saturating_duration_since(self.since);
        let silence = now.saturating_duration_since(self.since);
        match silence < asked_for.saturating_mul(Self::PATIENCE) {
            true => silence,
            false => Duration::ZERO,
        }
    }
}

/// What one backend showed of the time that it takes to answer.
///
/// It reads no clock: each call takes the instant that it happens at.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RequestLatency {
    /// The mean of the answers, or, while there is none, how long a request waited for
    /// nothing. `None` when nothing is known.
    average: Option<Known>,
    /// Whether the backend answered a request.
    has_answered: bool,
    /// `None` when answers made up for all of them.
    failures: Option<Failures>,
    /// How many requests wait for a connection to open. They are not in flight yet, and
    /// several can wait for one HTTP/2 connection.
    held: usize,
    /// How many requests wait for the head of their answer. Less than the requests in flight:
    /// the body of an answer, or a WebSocket, can follow for long.
    due: usize,
    /// `None` when the backend was asked for nothing since it last gave a sign.
    silence: Option<Silence>,
}

impl RequestLatency {
    /// A request waits for a connection to the backend to open. It ends with one of
    /// [`Self::release`] and [`Self::withdraw`].
    pub fn hold(&mut self, now: Instant) {
        self.held = self.held.saturating_add(1);
        self.asked(now);
    }

    /// The connection that `count` requests waited for is open, and they go to the backend
    /// ([`Self::requests_sent`]).
    pub fn release(&mut self, count: usize) {
        debug_assert!(
            count <= self.held,
            "a request is held before it is released"
        );
        self.held = self.held.saturating_sub(count);
        // The backend gave a sign.
        self.silence = None;
        self.requests_sent(count);
    }

    /// A request waits no longer for a connection that did not open: the dial failed, or its
    /// client left. That is no failure here, because the retry policy of the backend hears of a
    /// dial that fails. But the backend was silent until now, and it is known for it.
    pub fn withdraw(&mut self, now: Instant) {
        debug_assert!(self.held > 0, "a request is held before it is withdrawn");
        let silent_for = self.silence.map_or(Duration::ZERO, |silence| {
            now.saturating_duration_since(silence.since)
        });
        self.waited(nanoseconds(silent_for), now);
        self.held = self.held.saturating_sub(1);
        self.waits_for_less();
    }

    /// How many requests wait for a connection to open.
    pub fn held(&self) -> usize {
        self.held
    }

    /// `count` requests go to the backend. Each of them ends with one of [`Self::answered`],
    /// [`Self::failed`] and [`Self::given_up`]. The backend has nothing to say before the last
    /// of one is there ([`Self::asked`]).
    pub fn requests_sent(&mut self, count: usize) {
        debug_assert!(count > 0, "nothing was sent");
        self.due = self.due.saturating_add(count);
        self.check_invariants();
    }

    /// The backend has one more reason to give a sign: the last of a request went there, or a
    /// connection to it is being opened.
    pub fn asked(&mut self, now: Instant) {
        debug_assert!(self.held + self.due > 0, "nobody waits for a sign");
        let first = Silence {
            since: now,
            last: now,
        };
        self.silence.get_or_insert(first).last = now;
        self.check_invariants();
    }

    /// One request waits no longer. A backend that no request waits for is not silent.
    fn waits_for_less(&mut self) {
        if self.held + self.due == 0 {
            self.silence = None;
        }
        self.check_invariants();
    }

    /// How many requests wait for the head of their answer.
    pub fn due(&self) -> usize {
        self.due
    }

    /// One request has no answer to wait for any more. When the backend `spoke`, those that
    /// still wait prove nothing: it had them, and it was there.
    fn one_ended(&mut self, spoke: bool) {
        debug_assert!(self.due > 0, "a request ends once, and after it was sent");
        self.due = self.due.saturating_sub(1);
        self.silence = self.silence.filter(|_| !spoke);
        self.waits_for_less();
    }

    fn check_invariants(&self) {
        debug_assert!(
            self.silence.is_none() || self.held + self.due > 0,
            "a backend is silent when a request waits for it, and then only"
        );
        debug_assert!(
            self.silence
                .is_none_or(|silence| silence.since <= silence.last),
            "the first request goes before the last one"
        );
        debug_assert!(
            !self.has_answered || self.average.is_some(),
            "an answer leaves an average"
        );
        debug_assert!(
            self.failures.is_none_or(|failures| failures.count > 0),
            "failures are forgotten when none is left"
        );
    }

    /// The head of an answer came `took` after its request went, with a status under 500.
    pub fn answered(&mut self, took: Duration, now: Instant) {
        let took = nanoseconds(took).max(SHORTEST);
        match &mut self.average {
            Some(average) if self.has_answered => average.observe(took, now),
            // The first answer says more than what was supposed until then.
            average => *average = Some(Known::new(took, now)),
        }
        self.has_answered = true;
        if let Some(failures) = &mut self.failures {
            failures.count = failures.count.saturating_sub(1);
            failures.is_suspended = true;
        }
        self.failures = self.failures.filter(|failures| failures.count > 0);
        self.one_ended(true);
        debug_assert!(
            self.average().is_some_and(|average| average >= SHORTEST),
            "an answer takes some time, and so does the average of them"
        );
    }

    /// The backend failed a request after `waited`: it answered with a status of 500 or more,
    /// it closed the connection or the stream before the head of its answer, or it let the
    /// request time out.
    ///
    /// Several at one instant are one failure: a connection that closes takes all its streams
    /// with it.
    pub fn failed(&mut self, waited: Duration, now: Instant) {
        let before = self.settled(SHORTEST, now);
        let waited = nanoseconds(waited).max(SHORTEST);
        // When what was known has faded, little is known, and it only serves when it is short.
        let supposed = self.average.map_or(SUPPOSED, |average| {
            average.toward(average.time.min(SUPPOSED), now)
        });
        let is_over = |failures: &Failures| {
            failures.is_suspended && now.saturating_duration_since(failures.last) > failures.hold()
        };
        self.failures = self.failures.filter(|failures| !is_over(failures));
        let failures = self.failures.get_or_insert(Failures {
            supposed,
            count: 0,
            since: now,
            last: now,
            is_suspended: false,
        });
        failures.supposed = failures.supposed.max(waited);
        if failures.count == 0 || failures.last != now {
            failures.count = failures.count.saturating_add(1);
        }
        failures.last = now;
        failures.is_suspended = false;
        self.waited(waited, now);
        self.one_ended(true);
        debug_assert!(
            self.settled(SHORTEST, now) >= before.max(waited),
            "a backend that fails never looks faster for it"
        );
    }

    /// The failures of the backend are of the past: a health check found it up again.
    pub fn forgive(&mut self) {
        self.failures = None;
        self.check_invariants();
    }

    /// A request ended without an answer after `waited`, and not by the doing of the backend:
    /// its client left, or Sōzu gave it up. All that it says is that the answer takes longer.
    pub fn given_up(&mut self, waited: Duration, now: Instant) {
        let before = self.settled(SHORTEST, now);
        self.waited(nanoseconds(waited), now);
        self.one_ended(false);
        debug_assert!(
            self.settled(SHORTEST, now) >= before,
            "a wait that ends for nothing never makes a backend look faster"
        );
    }

    /// A request ended without an answer after `waited` nanoseconds. Its answer would have
    /// taken longer, so it counts when that is longer than the average.
    fn waited(&mut self, waited: f64, now: Instant) {
        match &mut self.average {
            Some(average) if waited > average.time => average.observe(waited, now),
            Some(_) => {}
            // That is not an answer, and it may have waited for no time.
            None if waited > SHORTEST => self.average = Some(Known::new(waited, now)),
            None => {}
        }
    }

    /// How long the next answer should take by what ended so far, in nanoseconds: `rest` when
    /// nothing is known. What is known fades toward it, so that a backend that was slow, or
    /// that failed, is tried again.
    pub fn settled(&self, rest: f64, now: Instant) -> f64 {
        debug_assert!(rest >= SHORTEST, "no answer is taken for less");
        let average = self
            .average
            .map_or(rest, |average| average.toward(rest, now));
        let penalty = self
            .failures
            .map_or(rest, |failures| failures.penalty(rest, now));
        average.max(penalty)
    }

    /// The mean of the answers of this backend, in nanoseconds, as it was when the last one
    /// came. `None` while it never answered, and while it fails: what it was says nothing of
    /// how fast a backend can be now.
    pub fn average(&self) -> Option<f64> {
        let is_failing = self.failures.is_some_and(|failures| !failures.is_suspended);
        let average = self.average.filter(|_| self.has_answered && !is_failing);
        average.map(|average| average.time)
    }

    /// How long the next answer should take at `now`, in nanoseconds, when the fastest of the
    /// backends that this one is compared with takes `fastest`, which is the lowest
    /// [`Self::average`] of them. Never less than that.
    pub fn expected(&self, fastest: f64, now: Instant) -> f64 {
        let silence = |silence: Silence| nanoseconds(silence.counted(now));
        let silence = self.silence.map_or(0.0, silence);
        let expected = self.settled(fastest, now).max(silence);
        debug_assert!(
            expected.is_finite() && expected >= fastest,
            "a duration is a number, and no backend is faster than the fastest"
        );
        expected
    }
}

/// `LEAST_LOADED` calls this for each backend of a cluster at each request, and
/// `Duration::as_nanos` would answer a `u128`, whose conversion takes ten times as long.
fn nanoseconds(duration: Duration) -> f64 {
    duration.as_secs() as f64 * 1e9 + f64::from(duration.subsec_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(milliseconds: u64) -> Duration {
        Duration::from_millis(milliseconds)
    }

    /// How long the next answer should take, in milliseconds, to the microsecond, beside a
    /// backend that takes `fastest` milliseconds.
    fn expected(latency: &RequestLatency, fastest: u64, now: Instant) -> f64 {
        let fastest = nanoseconds(ms(fastest));
        (latency.expected(fastest, now) / 1_000.0).round() / 1_000.0
    }

    /// `count` whole requests go to the backend.
    fn send(latency: &mut RequestLatency, count: usize, now: Instant) {
        latency.requests_sent(count);
        latency.asked(now);
    }

    /// A backend whose answer took `took`, at `now`.
    fn that_took(took: Duration, now: Instant) -> RequestLatency {
        let mut latency = RequestLatency::default();
        send(&mut latency, 1, now - took);
        latency.answered(took, now);
        latency
    }

    /// TO SEE THIS RED: in `RequestLatency::settled`, let an unknown average be 0.
    #[test]
    fn a_new_backend_is_supposed_to_be_as_fast_as_the_fastest() {
        let t0 = Instant::now();
        let mut new = RequestLatency::default();
        assert_eq!(new.average(), None);
        assert_eq!(expected(&new, 10, t0), 10.0);
        send(&mut new, 1, t0);
        assert_eq!(expected(&new, 10, t0 + ms(20)), 10.0);
    }

    /// A request counts from when its connection is being opened. A backend that does not open
    /// it takes longer as time goes, like one that does not answer. Once it is open, the time
    /// before says nothing.
    ///
    /// TO SEE THIS RED: in `RequestLatency::hold`, do not call `RequestLatency::asked`. Or, in
    /// `RequestLatency::release`, keep `silence`.
    #[test]
    fn a_backend_that_opens_no_connection_takes_longer_as_time_goes() {
        let t0 = Instant::now();
        for known in [None, Some(that_took(ms(10), t0 - ms(60_000)))] {
            let known = known.unwrap_or_default();
            let mut dialled = known.clone();
            dialled.hold(t0);
            dialled.hold(t0 + ms(1000));
            assert_eq!((dialled.held(), dialled.due()), (2, 0));
            let times = [1000, 3000].map(|after| expected(&dialled, 10, t0 + ms(after)));
            assert_eq!(times, [1000.0, 3000.0]);

            let mut opened = dialled.clone();
            opened.release(2);
            opened.asked(t0 + ms(3000));
            assert_eq!((opened.held(), opened.due()), (0, 2));
            assert_eq!(expected(&opened, 10, t0 + ms(3000)), 10.0);

            // The dial fails, and what it showed fades.
            dialled.withdraw(t0 + ms(3000));
            dialled.withdraw(t0 + ms(3000));
            assert_eq!((dialled.held(), dialled.due()), (0, 0));
            let times = [3000, 4000, 60_000].map(|at| expected(&dialled, 10, t0 + ms(at)));
            assert_eq!(times, [3000.0, 1109.96, 10.0]);
            assert_eq!(dialled.average().is_some(), known.average().is_some());
            // A backend that refuses at once shows nothing.
            let mut refuses = known.clone();
            refuses.hold(t0);
            refuses.withdraw(t0);
            assert_eq!(refuses, known);
        }
    }

    /// The mean of the answers, in which one of a second ago counts for e^-1. It does not keep
    /// the peak: of two backends that are alike, the one that answers more often would show a
    /// higher one.
    ///
    /// TO SEE THIS RED: in `Known::observe`, take the longer time as it is.
    #[test]
    fn a_slower_answer_weighs_as_much_as_a_faster_one() {
        let t0 = Instant::now();
        for (first, second, mean) in [(100, 10, 34.205), (10, 100, 75.795)] {
            let mut latency = that_took(ms(first), t0);
            send(&mut latency, 1, t0);
            latency.answered(ms(second), t0 + ms(1000));
            assert_eq!(expected(&latency, 1, t0 + ms(1000)), mean);
            let average = latency.average().expect("it answered");
            assert_eq!((average / 1_000.0).round() / 1_000.0, mean);
        }
    }

    /// The first answer of a backend counts no more than those that follow at once. It may be
    /// the slowest of all, and the backend would be known for it for a whole second.
    ///
    /// TO SEE THIS RED: in `Known::observe`, let an answer weigh by how long ago the last one
    /// came: `1.0 - self.remainder(now)`.
    #[test]
    fn answers_of_one_moment_count_as_much_as_each_other() {
        let now = Instant::now();
        let mut latency = that_took(ms(60), now);
        for took in [20, 10] {
            send(&mut latency, 1, now);
            latency.answered(ms(took), now);
        }
        assert_eq!(expected(&latency, 1, now), 30.0);
    }

    /// Two answers under one millisecond say the same: what they took depends on the turns of
    /// the event loop.
    ///
    /// TO SEE THIS RED: in `RequestLatency::answered`, drop `SHORTEST`.
    #[test]
    fn an_answer_is_never_taken_for_shorter_than_one_millisecond() {
        let mut now = Instant::now();
        let mut latency = RequestLatency::default();
        for elapsed in 0..1_000 {
            now += Duration::from_micros(elapsed);
            send(&mut latency, 1, now);
            latency.answered(Duration::from_micros(elapsed), now);
            assert_eq!(latency.average(), Some(SHORTEST));
        }
    }

    /// What is known of a slow backend fades until it is supposed to be as fast as the others,
    /// and no faster.
    ///
    /// TO SEE THIS RED: in `Known::toward`, leave out `remainder`. Or let it fade to zero.
    #[test]
    fn a_slow_backend_is_supposed_to_be_as_fast_as_the_others_in_the_end() {
        let t0 = Instant::now();
        let slow = that_took(ms(1000), t0);
        let times = [0, 1000, 5000, 60_000].map(|after| expected(&slow, 10, t0 + ms(after)));
        assert_eq!(times, [1000.0, 374.201, 16.671, 10.0]);
        // One that was faster than the fastest of now is not faster.
        let fast = that_took(ms(5), t0);
        assert_eq!(expected(&fast, 10, t0), 10.0);
    }

    /// Found by `backend_selection_sim` (`crates/testing/sim/tests/backend_selection_sim.rs`):
    /// numbers this large round, and a time came out longer than it was.
    ///
    /// TO SEE THIS RED: in `Known::toward`, answer the sum when nothing has faded yet too.
    #[test]
    fn a_time_never_grows_as_it_fades() {
        let at = Instant::now();
        for step in 1..10_000_u32 {
            let time = f64::from(step) * 1_234_567.891;
            // Where the sum rounds up once in a while: between a quarter and a half of it.
            let rest = (time * 0.4).max(SHORTEST);
            let known = Known::new(time, at);
            assert_eq!(known.toward(rest, at), time.max(rest));
            let soon = known.toward(rest, at + Duration::from_nanos(1));
            assert!(
                (rest..=time.max(rest)).contains(&soon),
                "{time}, {rest}: {soon}"
            );
        }
    }

    /// TO SEE THIS RED: in `RequestLatency::failed`, do as `RequestLatency::answered` does. A
    /// backend that answers 503 in one millisecond then becomes the fastest one.
    #[test]
    fn a_fast_failure_never_makes_a_backend_look_fast() {
        let t0 = Instant::now();
        let mut latency = that_took(ms(10), t0);
        let mut wanted = 10.0;
        for failure in 1..=5 {
            let now = t0 + ms(1000 * failure);
            send(&mut latency, 1, now - ms(1));
            latency.failed(ms(1), now);
            wanted *= 2.0;
            assert_eq!(expected(&latency, 10, now), wanted, "failure {failure}");
            // How fast it was says nothing of how fast a backend can be now.
            assert_eq!(latency.average(), None);
        }
        // One answer, and the backend is as good as before.
        let now = t0 + ms(6000);
        send(&mut latency, 1, now - ms(10));
        latency.answered(ms(10), now);
        assert_eq!(expected(&latency, 10, now), 10.0);
        assert_eq!(latency.average(), Some(nanoseconds(ms(10))));
    }

    /// One answer brings a backend back, and does not hide that it fails every other time: the
    /// next failure counts on from the last ones. As many answers as failures do, and so does
    /// time.
    ///
    /// TO SEE THIS RED: in `RequestLatency::answered`, forget the failures. Or leave their
    /// `count`. Or, in `RequestLatency::failed`, never let them be over.
    #[test]
    fn a_failure_soon_after_an_answer_counts_on_from_the_last_ones() {
        let t0 = Instant::now();
        let mut latency = that_took(ms(10), t0);
        let mut now = t0;
        for _ in 0..4 {
            now += ms(1000);
            send(&mut latency, 1, now);
            latency.failed(ms(1), now);
        }
        assert_eq!(expected(&latency, 10, now), 160.0);
        let answers = |latency: &RequestLatency, count: u64, at: Instant| {
            let mut latency = latency.clone();
            for _ in 0..count {
                send(&mut latency, 1, at);
                latency.answered(ms(10), at);
                assert_eq!(expected(&latency, 10, at), 10.0);
            }
            send(&mut latency, 1, at);
            latency.failed(ms(1), at);
            expected(&latency, 10, at)
        };
        let then = [1, 2, 3, 4, 5].map(|count| answers(&latency, count, now + ms(100)));
        assert_eq!(then, [160.0, 80.0, 40.0, 20.0, 20.0]);
        // It had been failing for three seconds.
        let later = [3000, 3001].map(|after| answers(&latency, 1, now + ms(after)));
        assert_eq!(later, [160.0, 20.0]);
    }

    /// One that never answered is supposed to take 50 ms, and each failure doubles it too. It
    /// is tried less and less often, and never given up.
    ///
    /// TO SEE THIS RED: in `Failures::hold`, leave out `LONGEST_HOLD`, or hold for
    /// `SHORTEST_HOLD` each time.
    #[test]
    fn a_backend_that_only_fails_is_slow_for_longer_and_longer() {
        let t0 = Instant::now();
        let mut broken = RequestLatency::default();
        let mut now = t0;
        let mut waits = Vec::new();
        for _ in 0..20 {
            send(&mut broken, 1, now);
            broken.failed(ms(1), now);
            let failed_at = now;
            // Another request comes once it should take less than twice as long as the others.
            while expected(&broken, 10, now) >= 20.0 {
                now += ms(10);
                assert!(now - failed_at < ms(600_000), "never tried again");
            }
            waits.push((now - failed_at).as_millis());
        }
        assert_eq!(broken.average(), None);
        // For as long as it had been failing, one second the first time. Then ln(90 ms / 10 ms)
        // seconds, and about ln(2) more each time, until one minute is reached.
        assert_eq!(waits[..4], [3200, 6150, 13_020, 26_740]);
        assert_eq!(waits[18..], [308_700, 308_700]);
        // One answer ends it, and so does a health check.
        let mut forgiven = broken.clone();
        forgiven.forgive();
        assert_eq!(expected(&forgiven, 10, now), 10.0);
        send(&mut broken, 1, now);
        broken.answered(ms(10), now);
        assert_eq!(expected(&broken, 10, now), 10.0);
    }

    /// A backend that answered slowly once, long ago, and that fails now: how slow it was says
    /// nothing any more. How fast it was does.
    ///
    /// TO SEE THIS RED: in `RequestLatency::failed`, start from the average as it was. The
    /// first backend should then take 60 seconds.
    #[test]
    fn a_failure_after_a_long_rest_does_not_bring_an_old_time_back() {
        let t0 = Instant::now();
        let now = t0 + ms(60_000);
        for (took, wanted) in [(30_000, 100.0), (10, 20.0)] {
            let mut latency = that_took(ms(took), t0);
            send(&mut latency, 1, now - ms(1));
            latency.failed(ms(1), now);
            assert_eq!(expected(&latency, 1, now), wanted, "{took} ms");
        }
        // One of a moment ago does.
        let mut latency = that_took(ms(20_000), t0);
        send(&mut latency, 1, t0);
        latency.failed(ms(1), t0);
        assert_eq!(expected(&latency, 1, t0), 40_000.0);
    }

    /// A backend that was faster than the others and fails now is twice as slow as they are, and
    /// not as fast.
    ///
    /// TO SEE THIS RED: in `Failures::penalty`, leave `rest` out of what is doubled.
    #[test]
    fn a_failure_doubles_what_the_others_take_at_least() {
        let t0 = Instant::now();
        let mut latency = that_took(ms(1), t0);
        send(&mut latency, 1, t0);
        latency.failed(ms(1), t0);
        assert_eq!(expected(&latency, 10, t0), 20.0);
    }

    /// A client that leaves says nothing of the failures before it.
    ///
    /// TO SEE THIS RED: in `RequestLatency::given_up`, set `failures` to `None`.
    #[test]
    fn a_client_that_leaves_does_not_end_the_failures() {
        let t0 = Instant::now();
        let mut broken = RequestLatency::default();
        for second in [0, 60] {
            send(&mut broken, 1, t0 + ms(1000 * second));
            broken.failed(ms(1), t0 + ms(1000 * second));
        }
        let now = t0 + ms(61_000);
        send(&mut broken, 1, now - ms(10));
        broken.given_up(ms(10), now);
        // The failures lasted for one minute, and they count for one more.
        assert_eq!(expected(&broken, 10, now), 200.0);
        assert_eq!(expected(&broken, 10, now + ms(50_000)), 200.0);
    }

    /// A connection that closes fails all its streams at once.
    ///
    /// TO SEE THIS RED: in `RequestLatency::failed`, count each failure.
    #[test]
    fn the_streams_of_one_connection_are_one_failure() {
        let t0 = Instant::now();
        let mut latency = that_took(ms(10), t0);
        send(&mut latency, 100, t0);
        for _ in 0..100 {
            latency.failed(ms(1), t0 + ms(5));
        }
        assert_eq!(expected(&latency, 10, t0 + ms(5)), 20.0);
    }

    /// A request that times out took as long as it waited, at least, and one quick answer does
    /// not make a backend quick that times out every other time.
    ///
    /// TO SEE THIS RED: in `RequestLatency::failed`, leave out `waited`, from the penalty or
    /// from the average.
    #[test]
    fn a_timeout_counts_for_as_long_as_the_request_waited() {
        let t0 = Instant::now();
        let mut latency = that_took(ms(10), t0);
        send(&mut latency, 1, t0);
        latency.failed(ms(20_000), t0 + ms(20_000));
        assert_eq!(expected(&latency, 1, t0 + ms(20_000)), 40_000.0);
        send(&mut latency, 1, t0 + ms(20_990));
        latency.answered(ms(10), t0 + ms(21_000));
        // 20 seconds count for e^-1 after one second, and 10 ms for one.
        assert_eq!(expected(&latency, 1, t0 + ms(21_000)), 5386.139);
    }

    /// The silence of a backend counts once two requests wait for it, and one more goes there
    /// each time that it is four times as long as when the last one went.
    ///
    /// TO SEE THIS RED: in `RequestLatency::expected`, leave out `silence`. What is known of the
    /// backend fades while its requests wait, and it gets more of them. Or let
    /// `Silence::counted` answer `silence` whatever was asked: no other request goes there, and
    /// nothing tells a backend that hangs from one that has a long poll.
    #[test]
    fn a_backend_that_hangs_takes_longer_as_time_goes() {
        let t0 = Instant::now();
        let mut hung = that_took(ms(10), t0);
        send(&mut hung, 1, t0);
        assert_eq!(expected(&hung, 10, t0 + ms(500)), 10.0, "one alone");
        for (sent, until) in [(500, 2000), (2000, 8000), (8000, 32_000)] {
            send(&mut hung, 1, t0 + ms(sent));
            let times = [sent, until - 1, until].map(|at| expected(&hung, 10, t0 + ms(at)));
            assert_eq!(times, [sent as f64, (until - 1) as f64, 10.0]);
        }
        // A client that came later and left says nothing for those who still wait.
        send(&mut hung, 1, t0 + ms(32_000));
        hung.given_up(ms(100), t0 + ms(32_100));
        assert_eq!(expected(&hung, 10, t0 + ms(32_100)), 32_100.0);
        // Its answer comes at last, and it is as slow as that.
        hung.answered(ms(60_000), t0 + ms(60_000));
        assert_eq!(expected(&hung, 10, t0 + ms(60_000)), 60_000.0);
    }

    /// A long poll waits for a minute beside requests that are answered at once. Each of these
    /// shows that the backend is there, and the poll proves nothing from then on, however long
    /// it lasts and whatever comes behind.
    ///
    /// TO SEE THIS RED: in `RequestLatency::one_ended`, let `silence` be that of the requests
    /// that still wait.
    #[test]
    fn a_request_that_a_later_one_overtook_is_no_silence() {
        let t0 = Instant::now();
        let mut polled = that_took(ms(10), t0);
        for poll in [0, 200] {
            send(&mut polled, 1, t0 + ms(poll));
        }
        assert_eq!(expected(&polled, 10, t0 + ms(700)), 700.0, "nothing tells");
        send(&mut polled, 1, t0 + ms(800));
        polled.answered(ms(10), t0 + ms(810));
        assert_eq!(polled.due(), 2);
        for after in [810, 2000, 20_000, 60_000] {
            assert_eq!(expected(&polled, 10, t0 + ms(after)), 10.0);
        }
        // Two others wait, and the backend is silent for as long as they do.
        send(&mut polled, 1, t0 + ms(60_000));
        send(&mut polled, 1, t0 + ms(61_000));
        assert_eq!(expected(&polled, 10, t0 + ms(62_000)), 2000.0);
    }

    /// The backend cannot answer a request before it has the last of it, and it may be its
    /// client that is slow to send it.
    ///
    /// TO SEE THIS RED: in `RequestLatency::requests_sent`, call `RequestLatency::asked`.
    #[test]
    fn a_request_that_is_not_whole_is_no_silence() {
        let t0 = Instant::now();
        let mut latency = that_took(ms(10), t0);
        for _ in 0..3 {
            latency.requests_sent(1);
        }
        assert_eq!((latency.due(), latency.silence), (3, None));
        assert_eq!(expected(&latency, 10, t0 + ms(60_000)), 10.0);
        latency.asked(t0 + ms(60_000));
        latency.asked(t0 + ms(61_000));
        assert_eq!(expected(&latency, 10, t0 + ms(62_000)), 2000.0);
    }

    /// A long download or a WebSocket is in flight, and waits for nothing: it must not look
    /// like a backend that hangs.
    ///
    /// TO SEE THIS RED: in `RequestLatency::one_ended`, leave `silence` as it is.
    #[test]
    fn a_request_whose_answer_began_waits_no_longer() {
        let t0 = Instant::now();
        let mut latency = that_took(ms(10), t0);
        send(&mut latency, 1, t0);
        send(&mut latency, 1, t0 + ms(5));
        for _ in 0..2 {
            latency.answered(ms(10), t0 + ms(15));
        }
        // Both are in flight for one minute more.
        assert_eq!(expected(&latency, 10, t0 + ms(62_010)), 10.0);
        // So is it when the last one that waited had no answer.
        send(&mut latency, 1, t0 + ms(62_010));
        latency.given_up(ms(1), t0 + ms(62_011));
        assert_eq!(expected(&latency, 10, t0 + ms(122_010)), 10.0);
    }

    /// A client that leaves says that the answer takes longer than it waited, no more.
    ///
    /// TO SEE THIS RED: in `RequestLatency::waited`, drop the condition. A client that leaves
    /// at once makes a slow backend look fast.
    #[test]
    fn a_client_that_leaves_can_only_make_a_backend_look_slower() {
        let t0 = Instant::now();
        let now = t0 + ms(1000);
        let mut latency = that_took(ms(1000), t0);
        send(&mut latency, 2, t0);
        latency.given_up(ms(1), now);
        // What was known fades meanwhile, beside a backend that takes one millisecond.
        let faded = 368.512;
        assert_eq!(expected(&latency, 1, now), faded);
        latency.given_up(Duration::ZERO, now);
        assert_eq!(expected(&latency, 1, now), faded);
        assert_eq!(latency.average(), Some(nanoseconds(ms(1000))));
        // 3000 ms, and the 1000 that were known one second before, which count for e^-1.
        send(&mut latency, 1, now);
        latency.given_up(ms(3000), now);
        assert_eq!(expected(&latency, 1, now), 2462.117);

        // A new backend that hangs, and whose clients do not wait for long.
        let mut hung = RequestLatency::default();
        send(&mut hung, 1, t0);
        hung.given_up(ms(3000), t0 + ms(3000));
        assert_eq!(expected(&hung, 1, t0 + ms(3000)), 3000.0);
        assert_eq!(hung.average(), None, "it never answered");
        // Its first answer is all that is known of it.
        send(&mut hung, 1, t0 + ms(3000));
        hung.answered(ms(5), t0 + ms(3001));
        assert_eq!(expected(&hung, 1, t0 + ms(3001)), 5.0);
    }
}
