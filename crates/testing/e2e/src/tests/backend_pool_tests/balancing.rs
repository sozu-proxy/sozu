//! Which of two backends gets each request of a client, under the policies that
//! read a load (#676).
//!
//! The test plays both backends, so it knows who got a request and decides how long
//! each of them takes to answer.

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
        stage.order(RequestType::AddCluster(cluster));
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
        client.ask(request);
        let (rank, asked) = self.asked();
        assert_eq!(asked.request, request, "{}", self.stage);
        self.backend(rank).answer(&asked);
        let wanted = ("200".to_owned(), body_for(request));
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
