//! The clock of a worker.
//!
//! A worker is one thread. Its sessions, their metrics and its timer wheel read
//! the time here, so they agree on it. In production it is the system's clock.
//! Under a [`GivenClock`] it moves when a simulation says so: an hour passes in
//! no time, and a seed replays with the same deadlines, the same durations and the
//! same identifiers.
//!
//! This is for what drives a state machine or measures it. The state machine
//! itself is given a `now: Instant`, like `ConnectionH1` and `ConnectionH2`
//! (`crates/proto/src/protocol/mux/`). `crates/proto/tests/sans_io.rs` lists the
//! files that read this clock, and refuses another reader of the system's.

use std::{
    cell::Cell,
    marker::PhantomData,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use rand::{SeedableRng, rngs::StdRng};
use rustls::{pki_types::UnixTime, time_provider::TimeProvider};
use rusty_ulid::Ulid;

#[derive(Clone, Copy)]
pub(crate) struct Time {
    now: Instant,
    system_time: SystemTime,
    /// How many times [`entropy`] was asked for.
    draws: u64,
}

thread_local! {
    /// The time of this thread, when a [`GivenClock`] holds it.
    pub(crate) static GIVEN: Cell<Option<Time>> = const { Cell::new(None) };
}

/// The monotonic time, which deadlines and durations are measured on.
#[inline]
pub fn now() -> Instant {
    match GIVEN.get() {
        None => Instant::now(),
        Some(time) => time.now,
    }
}

/// The date, which request identifiers and access logs carry.
#[inline]
pub fn system_time() -> SystemTime {
    match GIVEN.get() {
        None => SystemTime::now(),
        Some(time) => time.system_time,
    }
}

/// [`system_time`] in milliseconds since the Unix epoch, or 0 before it.
pub fn unix_millis() -> u64 {
    system_time()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// [`system_time`], for `rustls` to judge the dates of certificates with.
#[derive(Debug)]
struct TlsTime;

impl TimeProvider for TlsTime {
    fn current_time(&self) -> Option<UnixTime> {
        let since_epoch = system_time().duration_since(SystemTime::UNIX_EPOCH);
        since_epoch.ok().map(UnixTime::since_unix_epoch)
    }
}

/// The date of this clock, for a TLS session to check certificates against.
pub fn tls_time() -> Arc<dyn TimeProvider> {
    Arc::new(TlsTime)
}

/// Where the random bits of a worker come from, those of the identifiers of a session
/// and those that choose a backend: the system, or how many times this was called before
/// under a [`GivenClock`]. No two calls answer the same bits.
pub(crate) fn entropy() -> StdRng {
    let Some(time) = GIVEN.get() else {
        return StdRng::from_rng(&mut rand::rng());
    };
    let draws = time.draws + 1;
    GIVEN.set(Some(Time { draws, ..time }));
    StdRng::seed_from_u64(draws)
}

/// A new identifier for a session: [`unix_millis`], then 80 random bits.
/// `Ulid::generate` would read the date from the system.
pub(crate) fn ulid() -> Ulid {
    match GIVEN.get() {
        None => Ulid::from_timestamp_with_rng(unix_millis(), &mut rand::rng()),
        Some(_) => Ulid::from_timestamp_with_rng(unix_millis(), &mut entropy()),
    }
}

/// Holds the clock of the thread that creates it, for a simulation or a test.
/// The time stands still between two calls of [`Self::advance`]. Dropping this
/// gives the thread the system's clock back.
#[must_use = "the thread is back on the system's clock once this is dropped"]
pub struct GivenClock {
    /// It must be dropped on the thread it was created on.
    not_send: PhantomData<*const ()>,
}

impl GivenClock {
    pub fn new(now: Instant, system_time: SystemTime) -> Self {
        let before = GIVEN.replace(Some(Time {
            now,
            system_time,
            draws: 0,
        }));
        debug_assert!(before.is_none(), "a thread has one clock at a time");
        GivenClock {
            not_send: PhantomData,
        }
    }

    pub fn advance(&self, by: Duration) {
        let time = GIVEN.get();
        debug_assert!(time.is_some(), "the clock is held until this is dropped");
        GIVEN.set(time.map(|time| Time {
            now: time.now + by,
            system_time: time.system_time + by,
            ..time
        }));
    }
}

impl Drop for GivenClock {
    fn drop(&mut self) {
        GIVEN.set(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_given_clock_moves_only_when_told_to() {
        let start = Instant::now();
        assert!(now() >= start, "without a simulation, the system's clock");

        // Ahead of the system's clock, which can then not be mistaken for it.
        let start = start + Duration::from_secs(3600);
        let date = SystemTime::UNIX_EPOCH;
        let clock = GivenClock::new(start, date);
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!((now(), system_time()), (start, date));

        let step = Duration::from_secs(7);
        clock.advance(step);
        assert_eq!((now(), system_time()), (start + step, date + step));
        assert_eq!((unix_millis(), ulid().timestamp()), (7_000, 7_000));

        let elsewhere = std::thread::spawn(now).join().expect("a thread");
        assert!(elsewhere < start, "another worker has its own clock");

        drop(clock);
        assert!(now() < start, "back on the system's clock");
        assert!(system_time() > date + step);

        let failed = std::panic::catch_unwind(|| {
            let _clock = GivenClock::new(start, date);
            panic!("a simulation that fails");
        });
        assert!(failed.is_err());
        assert!(now() < start, "a panic gives the clock back too");
    }

    /// TO SEE THIS RED: answer `StdRng::from_rng(&mut rand::rng())` from `entropy`,
    /// whatever the clock.
    #[test]
    fn a_given_clock_names_the_sessions_the_same_way_again() {
        let start = Instant::now();
        let names = || {
            let _clock = GivenClock::new(start, SystemTime::UNIX_EPOCH);
            [ulid(), ulid(), ulid()]
        };
        let first = names();
        assert_eq!(names(), first);
        assert!(first[0] != first[1] && first[1] != first[2], "{first:?}");
        assert_ne!(ulid(), ulid(), "the system names them otherwise");
    }

    /// TO SEE THIS RED: answer `UnixTime::now()` from `TlsTime`.
    #[test]
    fn a_given_clock_dates_the_certificates_too() {
        let date = SystemTime::UNIX_EPOCH + Duration::from_secs(42);
        let clock = GivenClock::new(Instant::now(), date);
        let seconds = || tls_time().current_time().map(|time| time.as_secs());
        assert_eq!(seconds(), Some(42));
        clock.advance(Duration::from_secs(8));
        assert_eq!(seconds(), Some(50));
        drop(clock);
        assert!(seconds() > Some(1_700_000_000), "the system's date");
    }
}
