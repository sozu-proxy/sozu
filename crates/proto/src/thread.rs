//! What a worker finds on its thread.
//!
//! A worker is one thread, and part of what it uses belongs to that thread: its timers, its
//! metrics, its logger, its clock. In production nothing else runs there. A simulation has
//! several workers on one thread, and maybe their main process: a deadline of one would wake
//! another, and nobody could tell whose metrics are whose.
//!
//! [`GivenThread`] is for them. It holds a worker with its own variables, and puts these in the
//! place of those of the thread each time that the worker runs.

use std::{collections::VecDeque, mem};

use sozu_command::{logging::Logger, proto::command::WorkerResponse};

use crate::{
    Token,
    clock::{GIVEN, Time},
    https::LOGGED_KX_SKIPS,
    metrics::{Aggregator, METRICS},
    protocol::mux::stream::ARMED_REPLAY_CAPTURES,
    server::{QUEUE, TIMER},
    timer::Timer,
};

/// The variables of a thread that a worker changes. `tests/sans_io.rs` fails when one is
/// neither here nor among those that workers can share.
struct Variables {
    queue: VecDeque<WorkerResponse>,
    timer: Timer<Token>,
    metrics: Aggregator,
    clock: Option<Time>,
    logged_kx_skips: Vec<String>,
    armed_replay_captures: usize,
    logger: Logger,
}

impl Variables {
    /// Those of a thread that just started.
    fn new() -> Self {
        Variables {
            queue: VecDeque::new(),
            timer: Timer::default(),
            metrics: Aggregator::new(String::from("sozu")),
            clock: None,
            logged_kx_skips: Vec::new(),
            armed_replay_captures: 0,
            logger: Logger::new(),
        }
    }

    /// Give these to the thread, and take those that it has.
    fn swap(&mut self) {
        let Variables {
            queue,
            timer,
            metrics,
            clock,
            logged_kx_skips,
            armed_replay_captures,
            logger,
        } = self;
        QUEUE.with_borrow_mut(|of_thread| mem::swap(of_thread, queue));
        TIMER.with_borrow_mut(|of_thread| mem::swap(of_thread, timer));
        METRICS.with_borrow_mut(|of_thread| mem::swap(of_thread, metrics));
        *clock = GIVEN.replace(*clock);
        LOGGED_KX_SKIPS.with_borrow_mut(|of_thread| mem::swap(of_thread, logged_kx_skips));
        *armed_replay_captures = ARMED_REPLAY_CAPTURES.replace(*armed_replay_captures);
        logger.swap_with_thread();
    }
}

/// The thread has these variables until this is dropped, by a panic as well.
struct Lent<'a>(&'a mut Variables);

impl<'a> Lent<'a> {
    fn new(variables: &'a mut Variables) -> Self {
        variables.swap();
        Lent(variables)
    }
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        self.0.swap();
    }
}

/// A value on a thread of its own, as far as it can tell, for a simulation or a test. It
/// shares the thread that it runs on, and finds there the timers, the metrics, the clock and
/// the logger that it left.
///
/// Whatever uses these variables goes inside: the worker, its sessions, its
/// [`GivenClock`](crate::clock::GivenClock). They are made, used and dropped with them in
/// place.
///
/// ```
/// use sozu_proto::{
///     count,
///     metrics::{METRICS, names::backend::REQUESTS},
///     thread::GivenThread,
/// };
///
/// let requests = || METRICS.with_borrow_mut(|metrics| metrics.dump_local_proxy_metrics().len());
/// let mut workers = [GivenThread::new(|| ()), GivenThread::new(|| ())];
/// workers[0].enter(|()| count!(REQUESTS, 1));
/// assert_eq!(workers[0].enter(|()| requests()), 1);
/// assert_eq!(workers[1].enter(|()| requests()), 0);
/// assert_eq!(requests(), 0, "nor does the thread itself have it");
/// ```
///
/// The statics of a process stay common to all its workers: how many buffers their pools
/// lent, which the gauge `buffer.in_use` says until the end of a turn, the longest
/// credentials that they decode, which the first one chooses, and why a default certificate
/// could not be generated, which the first one logs.
pub struct GivenThread<T> {
    variables: Variables,
    /// It is there until this is dropped.
    value: Option<T>,
}

impl<T> GivenThread<T> {
    /// What `make` gives, on a thread that just started.
    pub fn new(make: impl FnOnce() -> T) -> Self {
        let mut variables = Variables::new();
        let lent = Lent::new(&mut variables);
        let value = Some(make());
        drop(lent);
        GivenThread { variables, value }
    }

    /// Run `step` on the thread of this value. It can enter that of another one.
    ///
    /// # Panics
    ///
    /// When the caller is using one of the variables, such as the metrics.
    pub fn enter<R>(&mut self, step: impl FnOnce(&mut T) -> R) -> R {
        let _lent = Lent::new(&mut self.variables);
        step(self.value.as_mut().expect("it is there until the drop"))
    }
}

impl<T> Drop for GivenThread<T> {
    fn drop(&mut self) {
        let _lent = Lent::new(&mut self.variables);
        self.value = None;
    }
}

#[cfg(test)]
mod tests {
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        thread,
        time::{Duration, Instant, SystemTime},
    };

    use sozu_command::{
        logging::{LOGGER, LogLevel, Metadata, is_logger_colored, parse_logging_spec},
        proto::command::filtered_metrics::Inner,
    };

    use super::*;
    use crate::{
        clock::{self, GivenClock},
        metrics::names::client::CONNECTIONS,
        server::push_queue,
        timer::TimeoutContainer,
    };

    const LEVELS: [(&str, LogLevel); 4] = [
        ("error", LogLevel::Error),
        ("warn", LogLevel::Warn),
        ("info", LogLevel::Info),
        ("debug", LogLevel::Debug),
    ];

    /// What the variables of the thread hold.
    #[derive(Debug, PartialEq)]
    struct Found {
        answers: Vec<String>,
        /// How long until the next timeout. A timer without any says millions of years.
        timeout: Option<Duration>,
        gauge: Option<Inner>,
        /// The date in milliseconds, unless it is the one of the system.
        date: Option<u64>,
        logged_kx_skips: Vec<String>,
        armed_replay_captures: usize,
        /// The levels that the logger writes.
        levels: usize,
        is_colored: bool,
    }

    impl Found {
        fn now() -> Self {
            let next = TIMER.with_borrow(Timer::next_poll_date);
            let metrics = METRICS.with_borrow_mut(|metrics| metrics.dump_local_proxy_metrics());
            let is_logged = |level| {
                let target = module_path!();
                LOGGER.with_borrow(|logger| logger.enabled(Metadata { level, target }))
            };
            Found {
                answers: QUEUE.with_borrow(|queue| queue.iter().map(|it| it.id.clone()).collect()),
                timeout: next
                    .map(|next| next - clock::now())
                    .filter(|wait| *wait < Duration::from_secs(60)),
                gauge: metrics
                    .get(CONNECTIONS)
                    .and_then(|metric| metric.inner.clone()),
                date: GIVEN.get().map(|_| clock::unix_millis()),
                logged_kx_skips: LOGGED_KX_SKIPS.with_borrow(Clone::clone),
                armed_replay_captures: ARMED_REPLAY_CAPTURES.get(),
                levels: LEVELS.iter().filter(|(_, level)| is_logged(*level)).count(),
                is_colored: is_logger_colored(),
            }
        }

        /// What is there behind [`leave`].
        fn of(number: usize) -> Self {
            Found {
                answers: vec![number.to_string()],
                timeout: Some(Duration::from_secs(number as u64)),
                gauge: Some(Inner::Gauge(number as u64)),
                date: Some(number as u64),
                logged_kx_skips: vec![number.to_string()],
                armed_replay_captures: number,
                levels: number + 1,
                is_colored: number == 2,
            }
        }
    }

    /// Leave `number`, from 1 to 3, in every variable of the thread.
    fn leave(number: usize) -> GivenClock {
        let date = SystemTime::UNIX_EPOCH + Duration::from_millis(number as u64);
        let clock = GivenClock::new(Instant::now(), date);
        push_queue(WorkerResponse::ok(number));
        TIMER.set(Timer::default());
        let delay = Duration::from_secs(number as u64);
        TIMER.with_borrow_mut(|timer| timer.set_timeout(delay, Token(0)));
        gauge!(CONNECTIONS, number);
        LOGGED_KX_SKIPS.set(vec![number.to_string()]);
        ARMED_REPLAY_CAPTURES.set(number);
        LOGGER.with_borrow_mut(|logger| {
            logger.set_directives(parse_logging_spec(LEVELS[number].0).0);
            logger.colored = number == 2;
        });
        clock
    }

    /// TO SEE THIS RED: leave any of the variables out of `Variables::swap`.
    #[test]
    fn each_worker_finds_its_own_variables() {
        let _clock = leave(3);
        let mut workers = [1, 2].map(|number| GivenThread::new(|| leave(number)));
        for _ in 0..2 {
            for (worker, number) in workers.iter_mut().zip([1, 2]) {
                worker.enter(|_| assert_eq!(Found::now(), Found::of(number)));
                assert_eq!(Found::now(), Found::of(3), "the thread has its own back");
            }
        }
        // The rest of the world may move in the middle of a turn.
        let [first, second] = &mut workers;
        first.enter(|_| {
            second.enter(|_| assert_eq!(Found::now(), Found::of(2)));
            assert_eq!(Found::now(), Found::of(1));
        });
        assert_eq!(Found::now(), Found::of(3));
    }

    #[test]
    fn a_new_worker_finds_what_a_new_thread_has() {
        let _clock = leave(3);
        let mut worker = GivenThread::new(Found::now);
        let there = thread::spawn(Found::now).join().expect("a thread");
        worker.enter(|found| assert_eq!(*found, there));
    }

    /// TO SEE THIS RED: swap at the end of `GivenThread::new` and of `GivenThread::enter`
    /// rather than in the `Drop` of `Lent`.
    #[test]
    fn a_panic_gives_the_thread_its_variables_back() {
        let _clock = leave(3);
        let failed = catch_unwind(|| GivenThread::new(|| -> u8 { panic!("no worker starts") }));
        assert!(failed.is_err());
        assert_eq!(Found::now(), Found::of(3));

        let mut worker = GivenThread::new(|| leave(1));
        let turn = AssertUnwindSafe(|| worker.enter(|_| panic!("a turn fails")));
        assert!(catch_unwind(turn).is_err());
        assert_eq!(Found::now(), Found::of(3));
        worker.enter(|_| assert_eq!(Found::now(), Found::of(1)));
    }

    /// A session cancels its timeouts as it goes, and so does this one, by their place in the
    /// timer.
    ///
    /// TO SEE THIS RED: do not lend its variables to the thread in the `Drop` of
    /// `GivenThread`.
    #[test]
    fn a_worker_goes_with_its_own_variables() {
        let timeout = || TimeoutContainer::new(Duration::from_secs(1), Token(0));
        let _of_thread = timeout();
        drop(GivenThread::new(timeout));
        let far = clock::now() + Duration::from_secs(60);
        let left = TIMER.with_borrow_mut(|timer| timer.poll_at(far));
        assert_eq!(left, Some(Token(0)), "that one is of the thread");
    }
}
