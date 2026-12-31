//! Backoff after a failed backend connection.
//!
//! Nothing here reads a clock or draws from an ambient RNG: every method that
//! depends on time takes `now`, and [`RetryPolicy::fail`] draws its jitter from
//! the RNG it is lent. The worker passes the pass's clock sample and the
//! backend map's RNG; a simulator passes its own, so the backoff windows a
//! seed produces are a pure function of that seed and of the instants it
//! supplies (#1684).
//!
//! `current_tries` is the backend's count of consecutive failures, the number
//! its cluster's `error_limit` bounds (sozu-proxy/sozu#1985). A failed
//! connection reaches it through [`RetryPolicy::fail`], which opens a backoff
//! window each time. A failure observed on an established connection — a
//! reset, a 5xx under `observe = layer7` — reaches it through
//! [`RetryPolicy::record_error`], which opens a window only once the count
//! reaches the limit: one bad response must not take a backend out of
//! rotation, a run of them does.

use std::{
    cmp,
    fmt::Debug,
    time::{Duration, Instant},
};

use rand::{Rng, RngExt};

/// Largest exponent of a backoff window: the longest window is drawn from
/// `1..2^6` seconds, so it lasts at most 63 s whatever the count. The
/// historical `max_tries` of 6 never let the exponent pass 6; a cluster's
/// `error_limit` may now go up to 1000, and without this cap the window after
/// the 64th failure would be drawn from `1..u64::MAX` seconds, which is
/// "never again" rather than a backoff.
pub const MAX_BACKOFF_EXPONENT: usize = 6;

#[derive(Debug, PartialEq, Eq)]
pub enum RetryAction {
    OKAY,
    WAIT,
}

pub trait RetryPolicy: Debug + PartialEq + Eq {
    fn max_tries(&self) -> usize;
    fn current_tries(&self) -> usize;

    /// Record a failed attempt at `now`, drawing the backoff jitter from `rng`.
    fn fail<R: Rng + ?Sized>(&mut self, now: Instant, rng: &mut R);
    /// Record a failure observed on an established connection at `now`: count
    /// it, without opening a backoff window until the count reaches
    /// `max_tries`. The window opened then draws its jitter from `rng`.
    fn record_error<R: Rng + ?Sized>(&mut self, now: Instant, rng: &mut R);
    /// Record a successful attempt at `now`.
    fn succeed(&mut self, now: Instant);
    /// Change the count at which the policy is down, keeping the failures
    /// already counted (at most the new limit). `max_tries` is at least 1.
    fn set_max_tries(&mut self, max_tries: usize);

    /// Whether an attempt may be made at `now`.
    fn can_try(&self, _now: Instant) -> Option<RetryAction> {
        if self.current_tries() >= self.max_tries() {
            None
        } else {
            Some(RetryAction::OKAY)
        }
    }

    fn is_down(&self) -> bool;
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum RetryPolicyWrapper {
    ExponentialBackoff(ExponentialBackoffPolicy),
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct ExponentialBackoffPolicy {
    max_tries: usize,
    current_tries: usize,
    /// When the last attempt was recorded; `None` until the first one.
    ///
    /// `wait` is zero whenever this is `None`, so no instant is needed at
    /// construction: a policy that has never failed can always be tried.
    last_try: Option<Instant>,
    wait: Duration,
}

impl ExponentialBackoffPolicy {
    pub fn new(max_tries: usize) -> Self {
        ExponentialBackoffPolicy {
            max_tries,
            current_tries: 0,
            last_try: None,
            wait: Duration::ZERO,
        }
    }

    /// Time since the last recorded attempt, as seen at `now`.
    ///
    /// Saturates at zero, so an injected `now` earlier than the last attempt
    /// reads as "no time has passed" rather than panicking. With no attempt
    /// recorded, `wait` is zero and any value compares the same way.
    fn since_last_try(&self, now: Instant) -> Duration {
        self.last_try.map_or(Duration::ZERO, |last_try| {
            now.saturating_duration_since(last_try)
        })
    }

    /// Whether a backoff window is still open at `now`.
    fn in_backoff(&self, now: Instant) -> bool {
        self.since_last_try(now) < self.wait
    }

    /// Open a backoff window at `now` whose length is drawn from
    /// `1..2^exponent` seconds (exactly 1 s for exponent 0), the exponent
    /// capped at [`MAX_BACKOFF_EXPONENT`].
    fn open_window<R: Rng + ?Sized>(&mut self, exponent: usize, now: Instant, rng: &mut R) {
        let exponent = cmp::min(exponent, MAX_BACKOFF_EXPONENT) as u32;
        let max_secs = 1u64 << exponent;
        let wait = if max_secs == 1 {
            1
        } else {
            rng.random_range(1..max_secs)
        };

        self.wait = Duration::from_secs(wait);
        self.last_try = Some(now);
        // Post: the window is open at `now` and never longer than the cap.
        debug_assert!(
            self.in_backoff(now),
            "a freshly opened window must be open at the instant it opened"
        );
        debug_assert!(
            self.wait < Duration::from_secs(1 << MAX_BACKOFF_EXPONENT),
            "a backoff window must stay under 2^MAX_BACKOFF_EXPONENT seconds"
        );
    }

    /// Hold the count at `max_tries`, so the policy reports down whatever the
    /// limit. Used to keep a marked-down backend down when its cluster raises
    /// its `error_limit` (`Backend::set_passive_detection` in
    /// `crates/proto/src/backends.rs`).
    pub(crate) fn hold_at_limit(&mut self) {
        self.current_tries = self.max_tries;
        debug_assert!(self.is_down(), "a policy held at its limit is down");
    }
}

impl RetryPolicy for ExponentialBackoffPolicy {
    fn max_tries(&self) -> usize {
        self.max_tries
    }

    fn current_tries(&self) -> usize {
        self.current_tries
    }

    fn fail<R: Rng + ?Sized>(&mut self, now: Instant, rng: &mut R) {
        if self.in_backoff(now) {
            //we're already in back off
            return;
        }

        let before = self.current_tries;
        self.open_window(before, now, rng);
        self.current_tries = cmp::min(before + 1, self.max_tries);
        // Post: one more failure counted, saturating at the limit.
        debug_assert_eq!(
            self.current_tries,
            cmp::min(before + 1, self.max_tries),
            "a counted connection failure advances the count by one, up to the limit"
        );
        debug_assert!(
            self.current_tries <= self.max_tries,
            "the count never passes the limit"
        );
    }

    fn record_error<R: Rng + ?Sized>(&mut self, now: Instant, rng: &mut R) {
        let before = self.current_tries;
        let window_before = (self.last_try, self.wait);
        self.current_tries = cmp::min(before + 1, self.max_tries);
        // Only the error that reaches the limit opens a window, and not over
        // one already open: the backend then gets its trial traffic when the
        // longer of the two ends, as a failed connection inside a window
        // would leave it.
        if self.is_down() && !self.in_backoff(now) {
            self.open_window(before, now, rng);
        }
        // Post: counted like `fail`, and a policy below its limit opened no
        // window of its own.
        debug_assert_eq!(
            self.current_tries,
            cmp::min(before + 1, self.max_tries),
            "an observed error advances the count by one, up to the limit"
        );
        debug_assert!(
            self.is_down() || (self.last_try, self.wait) == window_before,
            "an observed error below the limit must not touch the backoff window"
        );
    }

    fn succeed(&mut self, now: Instant) {
        self.wait = Duration::default();
        self.last_try = Some(now);
        self.current_tries = 0;
    }

    fn set_max_tries(&mut self, max_tries: usize) {
        debug_assert!(max_tries >= 1, "a retry policy allows at least one try");
        let max_tries = cmp::max(max_tries, 1);
        self.max_tries = max_tries;
        self.current_tries = cmp::min(self.current_tries, max_tries);
        debug_assert_eq!(self.max_tries, max_tries);
        debug_assert!(
            self.current_tries <= self.max_tries,
            "lowering the limit must clamp the count to it"
        );
    }

    fn can_try(&self, now: Instant) -> Option<RetryAction> {
        let action = if self.since_last_try(now).ge(&self.wait) {
            RetryAction::OKAY
        } else {
            RetryAction::WAIT
        };

        Some(action)
    }

    fn is_down(&self) -> bool {
        self.current_tries() >= self.max_tries()
    }
}

#[cfg(test)]
impl ExponentialBackoffPolicy {
    /// Test-only helper that drives the policy directly to the
    /// "exhausted-budget" state. The natural path requires `max_tries`
    /// successive `fail()` calls separated by the exponential-backoff
    /// wait window (up to 32+ s with the default `max_tries = 6`), which
    /// is not practical inside a unit test. This helper forces
    /// `current_tries == max_tries`, so `is_down()` returns true and
    /// `Backend::is_available()` flips off without sleeping.
    pub(crate) fn force_down(&mut self) {
        self.current_tries = self.max_tries;
    }
}

#[cfg(test)]
impl RetryPolicyWrapper {
    /// Test-only forwarder for [`ExponentialBackoffPolicy::force_down`].
    pub(crate) fn force_down(&mut self) {
        match self {
            RetryPolicyWrapper::ExponentialBackoff(p) => p.force_down(),
        }
    }
}

impl RetryPolicyWrapper {
    /// Forwarder for [`ExponentialBackoffPolicy::hold_at_limit`].
    pub(crate) fn hold_at_limit(&mut self) {
        match self {
            RetryPolicyWrapper::ExponentialBackoff(p) => p.hold_at_limit(),
        }
    }
}

impl From<ExponentialBackoffPolicy> for RetryPolicyWrapper {
    fn from(val: ExponentialBackoffPolicy) -> Self {
        RetryPolicyWrapper::ExponentialBackoff(val)
    }
}

impl RetryPolicy for RetryPolicyWrapper {
    fn max_tries(&self) -> usize {
        match *self {
            RetryPolicyWrapper::ExponentialBackoff(ref policy) => policy,
        }
        .max_tries()
    }

    fn current_tries(&self) -> usize {
        match *self {
            RetryPolicyWrapper::ExponentialBackoff(ref policy) => policy,
        }
        .current_tries()
    }

    fn fail<R: Rng + ?Sized>(&mut self, now: Instant, rng: &mut R) {
        match *self {
            RetryPolicyWrapper::ExponentialBackoff(ref mut policy) => policy,
        }
        .fail(now, rng)
    }

    fn record_error<R: Rng + ?Sized>(&mut self, now: Instant, rng: &mut R) {
        match *self {
            RetryPolicyWrapper::ExponentialBackoff(ref mut policy) => policy,
        }
        .record_error(now, rng)
    }

    fn succeed(&mut self, now: Instant) {
        match *self {
            RetryPolicyWrapper::ExponentialBackoff(ref mut policy) => policy,
        }
        .succeed(now)
    }

    fn set_max_tries(&mut self, max_tries: usize) {
        match *self {
            RetryPolicyWrapper::ExponentialBackoff(ref mut policy) => policy,
        }
        .set_max_tries(max_tries)
    }

    fn can_try(&self, now: Instant) -> Option<RetryAction> {
        match *self {
            RetryPolicyWrapper::ExponentialBackoff(ref policy) => policy,
        }
        .can_try(now)
    }

    fn is_down(&self) -> bool {
        match *self {
            RetryPolicyWrapper::ExponentialBackoff(ref policy) => policy,
        }
        .is_down()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use rand::{SeedableRng, rngs::StdRng};

    use super::{ExponentialBackoffPolicy, MAX_BACKOFF_EXPONENT, RetryAction, RetryPolicy};

    const MAX_FAILS: usize = 10;

    fn rng() -> StdRng {
        StdRng::seed_from_u64(0x5eed)
    }

    #[test]
    fn no_fail() {
        let policy = ExponentialBackoffPolicy::new(MAX_FAILS);
        let can_try = policy.can_try(Instant::now());

        assert_eq!(Some(RetryAction::OKAY), can_try)
    }

    #[test]
    fn single_fail() {
        let t0 = Instant::now();
        let mut policy = ExponentialBackoffPolicy::new(MAX_FAILS);
        policy.fail(t0, &mut rng());
        let can_try = policy.can_try(t0);

        // The wait is >= 1s, and no time has passed on the injected clock.
        assert_eq!(Some(RetryAction::WAIT), can_try)
    }

    #[test]
    fn max_fails() {
        let t0 = Instant::now();
        let mut rng = rng();
        let mut policy = ExponentialBackoffPolicy::new(MAX_FAILS);

        for _ in 0..MAX_FAILS {
            policy.fail(t0, &mut rng);
        }

        let can_try = policy.can_try(t0);

        assert_eq!(Some(RetryAction::WAIT), can_try)
    }

    #[test]
    fn recover_from_fail() {
        let t0 = Instant::now();
        let mut rng = rng();
        let mut policy = ExponentialBackoffPolicy::new(MAX_FAILS);

        // Stop just before total failure
        for _ in 0..(MAX_FAILS - 1) {
            policy.fail(t0, &mut rng);
        }

        policy.succeed(t0);
        policy.fail(t0, &mut rng);
        policy.fail(t0, &mut rng);
        policy.fail(t0, &mut rng);

        let can_try = policy.can_try(t0);

        assert_eq!(Some(RetryAction::WAIT), can_try)
    }

    /// #1684: the backoff window is measured on the clock the caller passes,
    /// not on the wall clock.
    ///
    /// The first failure always waits exactly one second (`max_secs == 1`,
    /// no jitter), so the window closes at `t0 + 1s` on the injected clock
    /// while almost no real time has passed.
    ///
    /// TO SEE THIS RED: measure `since_last_try` from `Instant::now()`
    /// instead of `now`; `can_try(t0 + 1s)` then still answers `WAIT`.
    #[test]
    fn the_backoff_window_follows_the_injected_clock() {
        let t0 = Instant::now();
        let mut policy = ExponentialBackoffPolicy::new(MAX_FAILS);
        policy.fail(t0, &mut rng());

        let one_second = Duration::from_secs(1);
        assert_eq!(
            policy.can_try(t0 + one_second - Duration::from_nanos(1)),
            Some(RetryAction::WAIT),
            "one nanosecond before the window closes, the policy must wait"
        );
        assert_eq!(
            policy.can_try(t0 + one_second),
            Some(RetryAction::OKAY),
            "the window closes at t0 + 1s on the injected clock"
        );
    }

    /// Every backoff window a policy chooses, failing again the instant the
    /// previous window closes, until the budget is spent.
    fn windows(seed: u64) -> Vec<Duration> {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut policy = ExponentialBackoffPolicy::new(MAX_FAILS);
        let mut now = Instant::now();
        let mut windows = Vec::with_capacity(MAX_FAILS);
        while !policy.is_down() {
            policy.fail(now, &mut rng);
            windows.push(policy.wait);
            now += policy.wait;
        }
        windows
    }

    /// #1684: the jitter of every backoff window is drawn from the RNG the
    /// caller lends, so one seed always yields one sequence of windows.
    ///
    /// TO SEE THIS RED: draw the jitter in `fail` from `rand::rng()` and
    /// ignore the argument; two runs of one seed then disagree.
    #[test]
    fn one_seed_yields_one_sequence_of_backoff_windows() {
        let first = windows(7);
        assert_eq!(first.len(), MAX_FAILS);
        assert_eq!(first, windows(7), "one seed must yield one sequence");
        assert_ne!(
            first,
            windows(8),
            "the jitter must come from the lent RNG, so another seed differs"
        );
    }

    /// #1985: an error observed on an established connection is counted but
    /// opens no backoff window until the count reaches the limit; the one
    /// that reaches it opens the window a failed connection would have.
    ///
    /// TO SEE THIS RED: make `record_error` call `fail`; the first observed
    /// error then opens a one-second window and `can_try` answers `WAIT`.
    #[test]
    fn an_observed_error_opens_a_window_only_at_the_limit() {
        let t0 = Instant::now();
        let mut rng = rng();
        let mut policy = ExponentialBackoffPolicy::new(3);

        policy.record_error(t0, &mut rng);
        policy.record_error(t0, &mut rng);
        assert_eq!(policy.current_tries(), 2);
        assert!(!policy.is_down(), "two errors under a limit of three");
        assert_eq!(
            policy.can_try(t0),
            Some(RetryAction::OKAY),
            "an observed error below the limit must leave the backend selectable"
        );

        policy.record_error(t0, &mut rng);
        assert!(policy.is_down(), "the third error reaches the limit");
        assert_eq!(
            policy.can_try(t0),
            Some(RetryAction::WAIT),
            "the error that reaches the limit opens a backoff window"
        );
        assert!(
            policy.wait >= Duration::from_secs(1),
            "the window lasts at least a second"
        );
    }

    /// #1985: the count is of CONSECUTIVE failures: a success in between
    /// starts it again.
    #[test]
    fn a_success_restarts_the_observed_error_count() {
        let t0 = Instant::now();
        let mut rng = rng();
        let mut policy = ExponentialBackoffPolicy::new(3);

        policy.record_error(t0, &mut rng);
        policy.record_error(t0, &mut rng);
        policy.succeed(t0);
        assert_eq!(policy.current_tries(), 0, "a success zeroes the count");
        policy.record_error(t0, &mut rng);
        policy.record_error(t0, &mut rng);
        assert!(
            !policy.is_down(),
            "two errors, a success, two errors never make three in a row"
        );
        assert_eq!(policy.can_try(t0), Some(RetryAction::OKAY));
    }

    /// #1985: an error reaching the limit while a connection failure's window
    /// is still open does not replace that window, as a failed connection
    /// inside it would not either.
    #[test]
    fn an_observed_error_keeps_an_open_window() {
        let t0 = Instant::now();
        let mut rng = rng();
        let mut policy = ExponentialBackoffPolicy::new(2);

        policy.fail(t0, &mut rng);
        let (last_try, wait) = (policy.last_try, policy.wait);
        assert_eq!(wait, Duration::from_secs(1), "the first window is 1 s");

        let later = t0 + Duration::from_millis(500);
        policy.record_error(later, &mut rng);
        assert!(policy.is_down(), "the error is counted all the same");
        assert_eq!(
            (policy.last_try, policy.wait),
            (last_try, wait),
            "the open window is kept, not reopened at the error"
        );
        assert_eq!(
            policy.can_try(t0 + Duration::from_secs(1)),
            Some(RetryAction::OKAY),
            "the trial comes when the connection failure's window ends"
        );
    }

    /// #1985: changing the limit keeps the failures already counted, clamped
    /// to the new limit, so a cluster update takes effect on the backends it
    /// already has.
    #[test]
    fn set_max_tries_keeps_and_clamps_the_count() {
        let t0 = Instant::now();
        let mut rng = rng();
        let mut policy = ExponentialBackoffPolicy::new(10);
        for _ in 0..5 {
            policy.record_error(t0, &mut rng);
        }
        assert!(!policy.is_down(), "five errors under a limit of ten");

        policy.set_max_tries(3);
        assert_eq!(policy.max_tries(), 3);
        assert_eq!(policy.current_tries(), 3, "the count is clamped to 3");
        assert!(policy.is_down(), "five errors are over a limit of three");

        policy.set_max_tries(10);
        assert_eq!(
            policy.current_tries(),
            3,
            "raising the limit keeps the count"
        );
        assert!(!policy.is_down(), "three errors are under a limit of ten");
    }

    /// #1985: `error_limit` goes up to 1000, but a backoff window never
    /// passes `2^MAX_BACKOFF_EXPONENT` seconds, the longest the historical
    /// limit of 6 could reach.
    ///
    /// TO SEE THIS RED: drop the `cmp::min` in `open_window`; the window after
    /// the 64th failure is then drawn from `1..u64::MAX` seconds.
    #[test]
    fn a_high_limit_caps_the_backoff_window() {
        let mut rng = rng();
        let mut policy = ExponentialBackoffPolicy::new(1000);
        let mut now = Instant::now();
        let cap = Duration::from_secs(1 << MAX_BACKOFF_EXPONENT);
        for _ in 0..200 {
            policy.fail(now, &mut rng);
            assert!(policy.wait < cap, "window {:?} passes the cap", policy.wait);
            now += policy.wait;
        }
        assert_eq!(policy.current_tries(), 200);
    }
}
