//! # Scrape module
//!
//! This module makes sure that the `/metrics` route sends Sōzu one metrics
//! query at a time, whatever the number of HTTP requests it receives and
//! whatever becomes of them.
//!
//! Context: a `QueryMetrics` is not free for the proxy. Every worker builds
//! the answer on its only thread, between two turns of its event loop, and
//! the answer grows with the number of clusters and backends: 1.5 MB on the
//! command socket and about 40 ms of that thread for 2 000 clusters, on the
//! machine that measured it. The route used to send one query per HTTP
//! request. Nothing bounded the queries in flight but the connection pool of
//! `sozu_client::Client`, and a request whose client went away gave its
//! connection back while Sōzu was still answering it, so a client that sent
//! `GET /metrics` and hung up, again and again, had the workers queue answers
//! without bound: 50 such requests a second took one worker to 6.9 GB in
//! fifteen seconds, and the kernel killed it soon after.
//!
//! [`ScrapeCache`] is the one way to Sōzu from that route:
//!
//! - **One query in flight.** Callers that arrive while a query runs wait for
//!   it and share its outcome.
//! - **A caller that goes away changes nothing.** The query runs in a task of
//!   its own, so a dropped HTTP request neither cancels it nor makes room for
//!   another one.
//! - **An outcome is kept for a while.** A caller that arrives less than the
//!   time to live after a query completed gets that outcome, a failure
//!   included, so Sōzu sees at most one query per time to live. A time to
//!   live of zero keeps nothing: a caller that finds no query in flight sends
//!   one.

use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{sync::Mutex, task::JoinError, time::Instant};

// -----------------------------------------------------------------------------
// Cached

/// The outcome of a query and when it landed.
#[derive(Debug)]
struct Cached<T> {
    landed_at: Instant,
    outcome: T,
}

// -----------------------------------------------------------------------------
// ScrapeCache

/// The outcome of the last query, and the right to send the next one.
#[derive(Debug)]
pub struct ScrapeCache<T> {
    /// How long an outcome answers later callers.
    time_to_live: Duration,
    /// Number of queries that landed. A caller reads it before it waits for
    /// `slot`: if it has moved once the caller holds `slot`, a query landed
    /// while the caller waited, and that outcome is the caller's whatever the
    /// time to live.
    landed: AtomicU64,
    /// The last outcome. Held for the whole of a query, which is what keeps
    /// the queries one at a time.
    slot: Mutex<Option<Cached<T>>>,
}

impl<T> ScrapeCache<T>
where
    T: Clone + Send + 'static,
{
    pub fn new(time_to_live: Duration) -> Self {
        Self {
            time_to_live,
            landed: AtomicU64::new(0),
            slot: Mutex::new(None),
        }
    }

    /// The outcome to answer with: the one in the cache while it is fresh,
    /// else the outcome of `query`, which runs at most once at a time for all
    /// callers.
    ///
    /// `query` runs in a task of its own. Dropping the returned future leaves
    /// that task running to its end, and its outcome in the cache for the
    /// next caller. The error is the task's: `query` panicked, or the runtime
    /// is shutting down.
    pub async fn get_or_query<F, Fut>(self: &Arc<Self>, query: F) -> Result<T, JoinError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send,
    {
        let cache = Arc::clone(self);
        tokio::spawn(async move { cache.shared(query).await }).await
    }

    /// The body of [`Self::get_or_query`], which must not be dropped halfway:
    /// a drop while `query` runs would cancel it and hand `slot` to the next
    /// caller, which would send another query while Sōzu still answers this
    /// one.
    async fn shared<F, Fut>(&self, query: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        let landed_before = self.landed.load(Ordering::Acquire);
        let mut slot = self.slot.lock().await;

        if let Some(cached) = slot.as_ref() {
            let landed_while_waiting = self.landed.load(Ordering::Acquire) != landed_before;
            if landed_while_waiting || cached.landed_at.elapsed() < self.time_to_live {
                return cached.outcome.clone();
            }
        }

        let outcome = query().await;
        *slot = Some(Cached {
            landed_at: Instant::now(),
            outcome: outcome.clone(),
        });
        self.landed.fetch_add(1, Ordering::Release);

        outcome
    }
}

// -----------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use tokio::{sync::Notify, time};

    use super::*;

    /// A query that counts its runs, waits to be released, and answers with
    /// its own rank.
    #[derive(Default)]
    struct Sozu {
        queries: AtomicUsize,
        release: Notify,
    }

    impl Sozu {
        fn queries(&self) -> usize {
            self.queries.load(Ordering::SeqCst)
        }

        /// A query that lands as soon as it is sent.
        fn immediate(
            self: &Arc<Self>,
        ) -> impl FnOnce() -> std::future::Ready<usize> + Send + use<> {
            let sozu = Arc::clone(self);
            move || std::future::ready(sozu.queries.fetch_add(1, Ordering::SeqCst) + 1)
        }

        /// A query that lands a hundred milliseconds after it is sent.
        fn slow(
            self: &Arc<Self>,
        ) -> impl FnOnce() -> std::pin::Pin<Box<dyn Future<Output = usize> + Send>> + Send + use<>
        {
            let sozu = Arc::clone(self);
            move || {
                Box::pin(async move {
                    let rank = sozu.queries.fetch_add(1, Ordering::SeqCst) + 1;
                    time::sleep(Duration::from_millis(100)).await;
                    rank
                })
            }
        }

        /// A query that lands when [`Self::release`] is notified.
        fn held(
            self: &Arc<Self>,
        ) -> impl FnOnce() -> std::pin::Pin<Box<dyn Future<Output = usize> + Send>> + Send + use<>
        {
            let sozu = Arc::clone(self);
            move || {
                Box::pin(async move {
                    let rank = sozu.queries.fetch_add(1, Ordering::SeqCst) + 1;
                    sozu.release.notified().await;
                    rank
                })
            }
        }
    }

    /// Let every task that can run do so, without moving the clock.
    async fn settle() {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
    }

    /// The outcome of a caller, or a failure if it is never answered. The
    /// clock is paused, so a caller left waiting on a query nobody releases
    /// reaches this deadline at once: a regression fails its test instead of
    /// hanging it.
    async fn answered<F, T>(caller: F) -> T
    where
        F: Future<Output = T>,
    {
        time::timeout(Duration::from_secs(3_600), caller)
            .await
            .expect("every caller is answered")
    }

    /// The headline: a burst of callers is one query, and all of them get its
    /// outcome.
    ///
    /// To SEE THIS RED: in `ScrapeCache::shared`, `drop(slot)` before
    /// `query().await` and take the lock again to store the outcome. Every
    /// caller then sends its own query and the count is 64.
    #[tokio::test(start_paused = true)]
    async fn callers_that_arrive_during_a_query_share_it() {
        let cache = Arc::new(ScrapeCache::new(Duration::from_secs(5)));
        let sozu = Arc::new(Sozu::default());

        let callers: Vec<_> = (0..64)
            .map(|_| {
                let (cache, query) = (Arc::clone(&cache), sozu.held());
                tokio::spawn(async move { cache.get_or_query(query).await })
            })
            .collect();
        settle().await;
        assert_eq!(sozu.queries(), 1, "one query in flight for 64 callers");

        sozu.release.notify_one();
        for caller in callers {
            let outcome = answered(caller)
                .await
                .expect("caller task")
                .expect("query task");
            assert_eq!(outcome, 1, "every caller gets the outcome of that query");
        }
        assert_eq!(sozu.queries(), 1, "and no caller sent another");
    }

    /// The attack: clients that send the request and hang up. The query they
    /// started still runs to its end, exactly once, and its outcome is there
    /// for whoever comes next.
    ///
    /// To SEE THIS RED: in `ScrapeCache::get_or_query`, replace the
    /// `tokio::spawn(..).await` with `Ok(self.shared(query).await)`. Each
    /// dropped caller then cancels its query and frees `slot` for the next,
    /// and the count is 32.
    #[tokio::test(start_paused = true)]
    async fn a_caller_that_goes_away_neither_cancels_the_query_nor_starts_another() {
        let cache = Arc::new(ScrapeCache::new(Duration::from_secs(5)));
        let sozu = Arc::new(Sozu::default());

        for _ in 0..32 {
            let gone =
                time::timeout(Duration::from_millis(10), cache.get_or_query(sozu.held())).await;
            assert!(gone.is_err(), "the caller hung up before the query landed");
        }
        settle().await;
        assert_eq!(sozu.queries(), 1, "32 callers that hung up are one query");

        // The query lands with nobody waiting for it: the first of the 32
        // tasks stores its outcome, the 31 behind it take it from the cache.
        sozu.release.notify_one();
        settle().await;
        assert_eq!(sozu.queries(), 1, "no task behind the first sent another");

        let outcome = answered(cache.get_or_query(sozu.immediate()))
            .await
            .expect("query task");
        assert_eq!(outcome, 1, "the next caller gets the outcome it left");
        assert_eq!(sozu.queries(), 1, "without a query of its own");
    }

    /// The time to live, on both sides of its edge.
    ///
    /// To SEE THIS RED: in `ScrapeCache::shared`, compare with `<=` instead
    /// of `<` (the caller at exactly five seconds then gets the old outcome),
    /// or drop the comparison (every caller queries).
    #[tokio::test(start_paused = true)]
    async fn an_outcome_answers_callers_for_its_time_to_live_and_no_longer() {
        let cache = Arc::new(ScrapeCache::new(Duration::from_secs(5)));
        let sozu = Arc::new(Sozu::default());

        let first = cache.get_or_query(sozu.immediate()).await.expect("query");
        assert_eq!((first, sozu.queries()), (1, 1));

        time::advance(Duration::from_millis(4_999)).await;
        let fresh = cache.get_or_query(sozu.immediate()).await.expect("query");
        assert_eq!((fresh, sozu.queries()), (1, 1), "still fresh: no query");

        time::advance(Duration::from_millis(1)).await;
        let stale = cache.get_or_query(sozu.immediate()).await.expect("query");
        assert_eq!((stale, sozu.queries()), (2, 2), "five seconds old: query");

        // The time to live runs from the moment the second query landed.
        time::advance(Duration::from_millis(4_999)).await;
        let fresh = cache.get_or_query(sozu.immediate()).await.expect("query");
        assert_eq!((fresh, sozu.queries()), (2, 2));
    }

    /// A time to live of zero keeps nothing, and still sends one query at a
    /// time.
    ///
    /// To SEE THIS RED: in `ScrapeCache::shared`, drop
    /// `landed_while_waiting` from the condition. The 15 callers that waited
    /// for the first query then find its outcome stale one after the other,
    /// and each sends its own.
    #[tokio::test(start_paused = true)]
    async fn without_a_time_to_live_callers_still_share_the_query_in_flight() {
        let cache = Arc::new(ScrapeCache::new(Duration::ZERO));
        let sozu = Arc::new(Sozu::default());

        let callers: Vec<_> = (0..16)
            .map(|_| {
                let (cache, query) = (Arc::clone(&cache), sozu.slow());
                tokio::spawn(async move { cache.get_or_query(query).await })
            })
            .collect();
        settle().await;
        assert_eq!(sozu.queries(), 1);

        for caller in callers {
            assert_eq!(caller.await.expect("caller task").expect("query task"), 1);
        }
        assert_eq!(sozu.queries(), 1, "the 15 that waited took its outcome");

        // Nothing is kept: a caller that finds no query in flight sends one.
        let next = cache.get_or_query(sozu.immediate()).await.expect("query");
        assert_eq!((next, sozu.queries()), (2, 2));
    }

    /// A failure is an outcome like another: it is kept as long, so a Sōzu
    /// that fails its queries is not asked more often than one that answers.
    #[tokio::test(start_paused = true)]
    async fn a_failure_is_kept_as_long_as_a_success() {
        let cache: Arc<ScrapeCache<Result<u32, String>>> =
            Arc::new(ScrapeCache::new(Duration::from_secs(5)));
        let queries = Arc::new(AtomicUsize::new(0));
        let failing = |queries: &Arc<AtomicUsize>| {
            let queries = Arc::clone(queries);
            move || {
                queries.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Err::<u32, _>("no answer".to_owned()))
            }
        };

        for _ in 0..8 {
            let outcome = cache.get_or_query(failing(&queries)).await.expect("query");
            assert_eq!(outcome, Err("no answer".to_owned()));
        }
        assert_eq!(queries.load(Ordering::SeqCst), 1);
    }

    /// A query that panics is reported to its caller and leaves the cache
    /// usable: the mutex of `slot` is not poisoned, and nothing was stored.
    #[tokio::test(start_paused = true)]
    async fn a_query_that_panics_fails_its_caller_and_not_the_next() {
        let cache: Arc<ScrapeCache<u32>> = Arc::new(ScrapeCache::new(Duration::from_secs(5)));

        let failed = cache
            .get_or_query(|| async { panic!("the query panicked") })
            .await;
        assert!(failed.is_err_and(|error| error.is_panic()));

        let next = cache.get_or_query(|| std::future::ready(7)).await;
        assert_eq!(next.expect("query task"), 7);
    }
}
