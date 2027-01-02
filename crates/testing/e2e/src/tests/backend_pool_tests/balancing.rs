//! Which of two backends gets each request of a client, under the policies that
//! read a load (#676).
//!
//! The test plays both backends, so it knows who got a request and decides how long
//! each of them takes to answer.

use sozu_command_lib::proto::command::LoadMetric;

use super::*;

/// A cluster whose two backends the test plays.
struct Pair {
    stage: Stage,
    beside: Backend,
}

impl Pair {
    fn new(name: &str, http: [Http; 2], cluster: Cluster, weights: [i32; 2]) -> Self {
        let mut stage = Stage::new(name, http);
        let first = stage.backend.listener.local_addr().expect("an address");
        let second = create_local_address();
        let beside = Backend::new(second, http[1]);
        stage.order(RequestType::add_cluster(cluster));
        let backends = [(BACKEND, first), ("cluster_0-1", second)];
        for ((id, address), weight) in backends.into_iter().zip(weights) {
            stage.order(RequestType::AddBackend(AddBackend {
                load_balancing_parameters: Some(LoadBalancingParams { weight }),
                ..Worker::default_backend(CLUSTER, id, address, None)
            }));
        }
        Self { stage, beside }
    }

    fn backend(&mut self, rank: usize) -> &mut Backend {
        [&mut self.stage.backend, &mut self.beside][rank]
    }

    /// The next request, and the rank of the backend that gets it.
    #[track_caller]
    fn asked(&mut self) -> (usize, Asked) {
        let deadline = Instant::now() + BUDGET;
        while Instant::now() < deadline {
            for rank in [0, 1] {
                if let Some(asked) = self.backend(rank).asked_within(Duration::ZERO) {
                    return (rank, asked);
                }
            }
            thread::sleep(PAUSE);
        }
        panic!("{}: no backend got a request", self.stage);
    }

    /// Serve `request` to `client`. Returns the rank of the backend that got it.
    #[track_caller]
    fn serve(&mut self, client: &mut Client, request: &str) -> usize {
        self.serve_as(client, request, |_| (Duration::ZERO, "200"))
    }

    /// [`Self::serve`], where `behaviour` gives how long the backend of each rank takes to
    /// answer, and with which status.
    #[track_caller]
    fn serve_as(
        &mut self,
        client: &mut Client,
        request: &str,
        behaviour: impl Fn(usize) -> (Duration, &'static str),
    ) -> usize {
        client.ask(request);
        let (rank, asked) = self.asked();
        assert_eq!(asked.request, request, "{}", self.stage);
        let (takes, status) = behaviour(rank);
        thread::sleep(takes);
        self.backend(rank).answer_with(&asked, status, &[]);
        let wanted = (status.to_owned(), body_for(request));
        assert_eq!(client.answer(), Some(wanted), "{}", self.stage);
        rank
    }
}

/// Who sends the requests of [`share_by_weight`], one after the other.
#[derive(Clone, Copy, Debug)]
enum Clients {
    /// One client, on the connection that it keeps.
    One,
    /// A new one for each request.
    Fresh,
}

/// How many of `requests` reach each of two backends, whose weights are 70 and 30. They
/// come one after the other, so no backend has anything in flight when one is chosen.
fn share_by_weight(
    name: &str,
    http: [Http; 2],
    clients: Clients,
    policy: LoadBalancingAlgorithms,
    requests: usize,
) -> [usize; 2] {
    let cluster = Cluster {
        load_balancing: policy as i32,
        ..cluster(http[1])
    };
    let mut pair = Pair::new(name, http, cluster, [70, 30]);
    let mut client = pair.stage.client();
    let mut reached = [0; 2];
    for number in 0..requests {
        if matches!(clients, Clients::Fresh) && number > 0 {
            client = pair.stage.client();
        }
        reached[pair.serve(&mut client, &format!("GET /{number}"))] += 1;
    }
    println!("{policy:?}, {}, {clients:?}: {reached:?}", pair.stage);
    pair.stage.stop();
    reached
}

/// The rows of the table: the version on both sides, and the clients.
const ROWS: [([Http; 2], Clients); 4] = [
    ([Http::One, Http::One], Clients::One),
    ([Http::One, Http::One], Clients::Fresh),
    ([Http::Two, Http::Two], Clients::One),
    ([Http::Two, Http::Two], Clients::Fresh),
];

/// `ROUND_ROBIN` gives two backends of weight 70 and 30 their exact share, to a client
/// that keeps its connection and to one that opens a new one for each request.
///
/// TO SEE THIS RED: in `RoundRobin::next_available_backend`
/// (`crates/proto/src/load_balancing.rs`), take the cursor whatever the weights. Each
/// backend then gets half.
#[test]
fn round_robin_shares_requests_by_weight() {
    for (http, clients) in ROWS {
        let policy = LoadBalancingAlgorithms::RoundRobin;
        let reached = share_by_weight("SHARE-ROUND-ROBIN", http, clients, policy, 400);
        assert_eq!(reached, [280, 120], "{http:?}, {clients:?}");
    }
}

/// So does `LEAST_LOADED`. Between two requests nothing is in flight, and both backends
/// are as loaded: not at all.
///
/// TO SEE THIS RED: in `LeastLoaded::lightest` (`crates/proto/src/load_balancing.rs`),
/// return the first of the lightest candidates whatever the weights. It gets all 400.
#[test]
fn least_loaded_shares_requests_by_weight() {
    for (http, clients) in ROWS {
        let policy = LoadBalancingAlgorithms::LeastLoaded;
        let reached = share_by_weight("SHARE-LEAST-LOADED", http, clients, policy, 400);
        assert_eq!(reached, [280, 120], "{http:?}, {clients:?}");
    }
}

/// `POWER_OF_TWO` tosses a coin for such a tie, weighted 70 to 30. The second backend
/// then gets 300 requests of 1000 on average. It gets fewer than 200 or more than 400 for
/// fewer than one client in 10^9 (Chernoff's bound), when a fair coin, which gives it 500
/// on average, gives it fewer than 400 for fewer than one client in 10^8.
///
/// TO SEE THIS RED: in `PowerOfTwo::first_wins_the_tie`
/// (`crates/proto/src/load_balancing.rs`), flip a fair coin whatever the weights.
#[test]
fn power_of_two_shares_requests_by_weight() {
    for (http, clients) in ROWS {
        let policy = LoadBalancingAlgorithms::PowerOfTwo;
        let reached = share_by_weight("SHARE-POWER-OF-TWO", http, clients, policy, 1000);
        assert!(
            (200..=400).contains(&reached[1]),
            "{http:?}, {clients:?}: {reached:?}"
        );
    }
}

/// A request that one client sent, after the answer of the one before.
struct Served {
    /// The rank of the backend that got it.
    by: usize,
    at: Instant,
    /// What it took, as the client measures it. The worker, which is in between, measures less.
    took: Duration,
}

/// Have one client send `requests` to a cluster that compares how long its two backends take
/// to answer, where `behaviour` is that of [`Pair::serve_as`].
///
/// The first backend should never get many of them. `at_least` gives the shortest time that is
/// expected of it, by how many requests it got and by how long ago the last one ended. That of
/// the other one is its longest answer at most. Out of two backends of equal weight, one that
/// is `n` times slower gets one request for each `n²` of the other. So the test adds up how
/// many requests the first one gets at most, however slow the machine is.
///
/// Returns that sum, and how many it got.
fn by_request_latency(
    name: &str,
    http: [Http; 2],
    policy: LoadBalancingAlgorithms,
    requests: usize,
    behaviour: impl Fn(usize) -> (Duration, &'static str),
    at_least: impl Fn(i32, Duration) -> Duration,
) -> (f64, usize) {
    let cluster = Cluster {
        load_balancing: policy as i32,
        load_metric: Some(LoadMetric::RequestLatency as i32),
        ..cluster(http[1])
    };
    let mut pair = Pair::new(name, http, cluster, [100, 100]);
    let mut client = pair.stage.client();
    let mut served = Vec::new();
    for number in 0..requests {
        let at = Instant::now();
        let by = pair.serve_as(&mut client, &format!("GET /{number}"), &behaviour);
        let took = at.elapsed();
        served.push(Served { by, at, took });
    }

    let others = served.iter().filter(|served| served.by == 1);
    let longest = others.map(|served| served.took).max();
    let longest = longest.expect("a backend that answers well gets a request");
    let (mut most, mut count, mut ended) = (0.0, 0, None);
    for Served { by, at, took } in &served {
        let slower = ended.map_or(1.0, |ended| {
            let expected = at_least(count, at.saturating_duration_since(ended));
            (expected.as_secs_f64() / longest.as_secs_f64()).max(1.0)
        });
        most += 1.0 / (1.0 + slower * slower);
        if *by == 0 {
            count += 1;
            ended = Some(*at + *took);
        }
    }
    println!(
        "{policy:?}, {}: {count} of {requests}, {most:.2} at most on average, {longest:?}",
        pair.stage
    );
    pair.stage.stop();
    (most, count as usize)
}

/// The most that a backend can get when it gets `average` on average. The round robin is never
/// more than one request ahead. A coin goes beyond five standard deviations and five for fewer
/// than one client in 10^6.
fn at_most(policy: LoadBalancingAlgorithms, average: f64) -> f64 {
    match policy {
        LoadBalancingAlgorithms::LeastLoaded => average + 1.0,
        _ => average + 5.0 * average.sqrt() + 5.0,
    }
}

/// The policies that read a load, over each version of HTTP.
const BY_LATENCY: [(LoadBalancingAlgorithms, [Http; 2]); 4] = [
    (LoadBalancingAlgorithms::LeastLoaded, [Http::One, Http::One]),
    (LoadBalancingAlgorithms::LeastLoaded, [Http::Two, Http::Two]),
    (LoadBalancingAlgorithms::PowerOfTwo, [Http::One, Http::One]),
    (LoadBalancingAlgorithms::PowerOfTwo, [Http::Two, Http::Two]),
];

/// A backend that takes a second to answer is tried, since nothing is known of it, and then
/// left nearly alone for as long as it is known for it: what is known fades by 63 % per
/// second.
///
/// TO SEE THIS RED: answer `LoadMetric::Connections` for `LoadMetric::RequestLatency` in
/// `RequestUnit::metric` (`crates/proto/src/load_balancing.rs`).
#[test]
fn the_backend_that_answers_faster_gets_the_requests() {
    const SLOW: Duration = Duration::from_secs(1);
    for (policy, http) in BY_LATENCY {
        let behaviour = |rank| match rank {
            0 => (SLOW, "200"),
            _ => (Duration::ZERO, "200"),
        };
        let at_least = |_, since: Duration| SLOW.mul_f64((-since.as_secs_f64()).exp());
        let (average, its) =
            by_request_latency("FAST-AND-SLOW", http, policy, 100, behaviour, at_least);
        assert!(
            its >= 1 && its as f64 <= at_most(policy, average),
            "{policy:?} {http:?}: the slow backend got {its}, and {average:.2} is right"
        );
    }
}

/// A backend that answers `503` at once is not the fastest one. It counts for 50 ms when
/// nothing else is known of it, twice as much after each failure in a row, and this stays so
/// for one second at least before it fades.
///
/// TO SEE THIS RED: in `BackendRegistry::apply` (`crates/proto/src/protocol/mux/mod.rs`),
/// take a `503` for an answer as any other.
#[test]
fn a_backend_that_fails_at_once_does_not_get_the_requests() {
    for (policy, http) in BY_LATENCY {
        let behaviour = |rank| match rank {
            0 => (Duration::ZERO, "503"),
            _ => (Duration::from_millis(20), "200"),
        };
        let at_least = |failures: i32, since: Duration| {
            let fading = since.saturating_sub(Duration::from_secs(1));
            Duration::from_millis(50)
                .mul_f64(2_f64.powi(failures.min(10)) * (-fading.as_secs_f64()).exp())
        };
        let (average, its) =
            by_request_latency("FAST-FAILURE", http, policy, 50, behaviour, at_least);
        assert!(
            its >= 1 && its as f64 <= at_most(policy, average),
            "{policy:?} {http:?}: the backend that fails got {its}, and {average:.2} is right"
        );
    }
}
