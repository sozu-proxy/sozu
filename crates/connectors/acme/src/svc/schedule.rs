//! # Schedule module
//!
//! This module decides when a certificate is ordered. It reads no clock and draws no
//! random number: the caller gives both, so that a test covers months at once.

use std::time::{Duration, SystemTime};

/// The longest time before the second order, when the first one failed. It doubles at
/// each failure.
const FIRST_DELAY: Duration = Duration::from_secs(10 * 60);

/// What the time before the next order never exceeds, whatever the number of failures.
/// It leaves several attempts to a certificate of six days, which is renewed two days
/// before its end.
const LONGEST_DELAY: Duration = Duration::from_secs(6 * 60 * 60);

/// The longest time that the ACME server can ask for. A longer one counts as this one:
/// an order each day is within every limit of Let's Encrypt, and an answer that asks for
/// years may not come from the ACME server.
const LONGEST_RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

// -----------------------------------------------------------------------------
// Validity

/// When a certificate starts and ends.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct Validity {
    pub not_before: SystemTime,
    pub not_after: SystemTime,
}

impl Validity {
    /// When to renew the certificate: once two thirds of its lifetime are over. This is
    /// 30 days before the end of a certificate of 90 days, and 2 days before the end of
    /// a certificate of 6 days.
    pub fn renewal(&self) -> SystemTime {
        let lifetime = self
            .not_after
            .duration_since(self.not_before)
            .unwrap_or_default();
        let renewal = self.not_before + lifetime / 3 * 2;

        debug_assert!(
            renewal <= self.not_after || lifetime.is_zero(),
            "a certificate is renewed before its end"
        );
        renewal
    }

    /// Whether the certificate is over at `now`.
    pub fn is_over(&self, now: SystemTime) -> bool {
        self.not_after <= now
    }
}

// -----------------------------------------------------------------------------
// Failures

/// The orders of a certificate that failed since the last one that did not.
#[derive(PartialEq, Eq, Clone, Copy, Default, Debug)]
pub struct Failures {
    count: u32,
    /// When the last one was, and how long the next order waits after it
    wait: Option<(SystemTime, Duration)>,
}

impl Failures {
    /// Count a failure that happened at `now`, and return how long the next order
    /// waits.
    ///
    /// `jitter`, from 0 to 1, places it in the second half of the longest wait for this
    /// number of failures, so that several connectors that fail together do not come
    /// back together. `retry_after` is the time that the ACME server asked for.
    pub fn record(
        &mut self,
        now: SystemTime,
        jitter: f64,
        retry_after: Option<SystemTime>,
    ) -> Duration {
        let asked = retry_after
            .and_then(|time| time.duration_since(now).ok())
            .unwrap_or_default()
            .min(LONGEST_RETRY_AFTER);
        let delay = backoff(self.count, jitter).max(asked);

        self.count = self.count.saturating_add(1);
        self.wait = Some((now, delay));

        debug_assert!(delay >= asked, "what the ACME server asks for is respected");
        debug_assert!(
            delay <= LONGEST_DELAY.max(LONGEST_RETRY_AFTER),
            "a certificate is always ordered again"
        );
        delay
    }

    /// How many orders failed.
    pub fn count(&self) -> u32 {
        self.count
    }

    /// How long the next order still waits at `now`.
    ///
    /// The clock can be set back after a failure, by a year when a machine starts with a
    /// wrong date. The failure then counts as one of `now`: the wait starts again, and is
    /// never longer than the one that [`Self::record`] returned.
    fn remaining(&mut self, now: SystemTime) -> Duration {
        let Some((failed_at, delay)) = &mut self.wait else {
            return Duration::ZERO;
        };
        *failed_at = now.min(*failed_at);
        let remaining = delay.saturating_sub(now.duration_since(*failed_at).unwrap_or_default());
        debug_assert!(remaining <= *delay, "a wait does not get longer");
        remaining
    }
}

/// How long the next order waits after `failures` earlier ones and one more: from half of
/// a duration to the whole of it, as `jitter` goes from 0 to 1. The duration doubles at
/// each failure up to [`LONGEST_DELAY`].
///
/// It is never close to zero: an order sent right after a failure fails in the same way,
/// and the ACME server counts it.
fn backoff(failures: u32, jitter: f64) -> Duration {
    debug_assert!((0.0..=1.0).contains(&jitter), "jitter is a proportion");

    let longest = 2u32
        .checked_pow(failures)
        .and_then(|factor| FIRST_DELAY.checked_mul(factor))
        .map_or(LONGEST_DELAY, |delay| delay.min(LONGEST_DELAY));
    longest.mul_f64(0.5 + jitter.clamp(0.0, 1.0) / 2.0)
}

// -----------------------------------------------------------------------------
// Step

/// What to do next for a certificate.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum Step {
    /// Order it now
    Order,
    /// Nothing, for this long
    Wait(Duration),
}

/// What to do at `now` for a certificate. `held` is the one that the connector has, if
/// it has one for these domains, and `failures` are the orders that failed since.
pub fn next(now: SystemTime, held: Option<&Validity>, failures: &mut Failures) -> Step {
    let due = held
        .and_then(|held| held.renewal().duration_since(now).ok())
        .unwrap_or_default();
    let delay = due.max(failures.remaining(now));

    if delay.is_zero() {
        Step::Order
    } else {
        Step::Wait(delay)
    }
}

// -----------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    const HOUR: Duration = Duration::from_secs(60 * 60);

    fn start() -> SystemTime {
        SystemTime::UNIX_EPOCH + 20_000 * DAY
    }

    fn of_days(days: u32) -> Validity {
        Validity {
            not_before: start(),
            not_after: start() + days * DAY,
        }
    }

    #[test]
    fn a_certificate_that_is_not_there_is_ordered_at_once() {
        assert_eq!(next(start(), None, &mut Failures::default()), Step::Order);
    }

    /// The lifetime decides, so that no number of days has to suit every certificate:
    /// 30 days before the end is before the start of a certificate of 6 days.
    #[test]
    fn a_certificate_is_renewed_when_two_thirds_of_its_lifetime_are_over() {
        let none = &mut Failures::default();
        for (days, renewed_after) in [(90, 60 * DAY), (45, 30 * DAY), (6, 4 * DAY)] {
            let held = of_days(days);
            let due = start() + renewed_after;

            assert_eq!(
                next(start(), Some(&held), none),
                Step::Wait(renewed_after),
                "{days} days, at its start"
            );
            assert_eq!(
                next(due - Duration::from_secs(1), Some(&held), none),
                Step::Wait(Duration::from_secs(1)),
                "{days} days, one second before"
            );
            assert_eq!(next(due, Some(&held), none), Step::Order, "{days} days");
            assert_eq!(
                next(held.not_after + DAY, Some(&held), none),
                Step::Order,
                "{days} days, once it is over"
            );
        }
    }

    /// A date that a server got wrong stops nothing.
    #[test]
    fn a_certificate_that_ends_before_it_starts_is_renewed() {
        let held = Validity {
            not_before: start(),
            not_after: start() - DAY,
        };
        assert_eq!(held.renewal(), start());
        assert_eq!(
            next(start(), Some(&held), &mut Failures::default()),
            Step::Order
        );
    }

    #[test]
    fn a_failure_delays_the_next_order_and_no_other_date() {
        let held = of_days(90);
        let due = held.renewal();
        let mut failures = Failures::default();

        let delay = failures.record(due, 1.0, None);
        assert_eq!(delay, FIRST_DELAY);
        assert_eq!(next(due, Some(&held), &mut failures), Step::Wait(delay));
        assert_eq!(
            next(due, None, &mut failures),
            Step::Wait(delay),
            "without a certificate too"
        );
        assert_eq!(next(due + delay, Some(&held), &mut failures), Step::Order);

        // A failure does not bring forward the renewal of a certificate either.
        assert_eq!(
            next(due, Some(&of_days(120)), &mut failures),
            Step::Wait(20 * DAY)
        );
    }

    /// The machine starts with a date of next year, the first order fails, then the date
    /// is corrected.
    #[test]
    fn a_clock_that_is_set_back_does_not_make_the_wait_longer() {
        let next_year = start() + 365 * DAY;
        for asked in [None, Some(next_year + 3650 * DAY)] {
            let mut failures = Failures::default();
            let delay = failures.record(next_year, 1.0, asked);
            assert!(delay <= LONGEST_RETRY_AFTER);

            assert_eq!(next(start(), None, &mut failures), Step::Wait(delay));
            let later = start() + delay / 4;
            assert_eq!(next(later, None, &mut failures), Step::Wait(delay / 4 * 3));
            assert_eq!(next(start() + delay, None, &mut failures), Step::Order);
        }
    }

    #[test]
    fn the_delay_doubles_up_to_a_limit() {
        let mut failures = Failures::default();
        let mut now = start();
        let mut delays = Vec::new();
        for _ in 0..40 {
            let delay = failures.record(now, 1.0, None);
            now += delay;
            delays.push(delay.as_secs() / 60);
        }

        assert_eq!(delays[..7], [10, 20, 40, 80, 160, 320, 360]);
        assert!(delays[6..].iter().all(|delay| *delay == 360), "{delays:?}");
        assert_eq!(failures.count(), 40);
    }

    #[test]
    fn the_delay_is_in_the_second_half_of_the_longest_one() {
        for failures in [0, 3, 30] {
            let longest = backoff(failures, 1.0);
            assert_eq!(backoff(failures, 0.0), longest / 2);
            assert_eq!(backoff(failures, 0.5), longest / 4 * 3);
        }
    }

    #[test]
    fn the_time_that_the_server_asks_for_is_respected() {
        let now = start();

        // Longer than the wait that was drawn, then shorter, then over.
        let mut failures = Failures::default();
        let asked = Some(now + 3 * HOUR);
        assert_eq!(failures.record(now, 0.0, asked), 3 * HOUR);
        assert_eq!(next(now, None, &mut failures), Step::Wait(3 * HOUR));

        let mut failures = Failures::default();
        let asked = Some(now + Duration::from_secs(1));
        assert_eq!(failures.record(now, 1.0, asked), FIRST_DELAY);

        let mut failures = Failures::default();
        assert_eq!(failures.record(now, 1.0, Some(now - DAY)), FIRST_DELAY);

        // Ten years.
        let mut failures = Failures::default();
        let asked = Some(now + 3650 * DAY);
        assert_eq!(failures.record(now, 0.0, asked), LONGEST_RETRY_AFTER);
    }

    /// Five failures in one hour for one name is a limit of Let's Encrypt. The shortest
    /// waits are half of the longest ones.
    #[test]
    fn an_order_that_always_fails_is_rare() {
        let mut failures = Failures::default();
        let (mut now, mut orders) = (start(), 0);
        while now < start() + HOUR {
            now += failures.record(now, 0.0, None);
            orders += 1;
            assert!(orders <= 5, "{orders} orders in one hour");
        }

        // A certificate of 6 days has 2 days left when it is due.
        while now < start() + 2 * DAY {
            now += failures.record(now, 1.0, None);
            orders += 1;
        }
        assert!(orders >= 10, "{orders} orders in two days");
    }
}
