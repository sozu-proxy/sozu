//! The clearing of lanterns: which backend gets the next request.

use std::{
    cell::RefCell,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    rc::Rc,
    time::Instant,
};

use crate::{
    backends::Backend,
    load_balancing::{
        Candidates, LeastLoaded, LoadBalancingAlgorithm, Maglev, PowerOfTwo, Random, Rendezvous,
        RoundRobin, affinity_key_from_ip,
    },
    proto::command::{LoadBalancingParams, LoadMetric},
};

pub struct Clearing {
    policy: Box<dyn LoadBalancingAlgorithm>,
    backends: Vec<Rc<RefCell<Backend>>>,
}

impl Clearing {
    /// `algorithm` is the number that `command.proto` gives it. The backends
    /// are at 192.0.2.11, 192.0.2.12, and so on.
    pub fn new(algorithm: u32, weights: &[i32], seed: u64) -> Self {
        let backends: Vec<_> = (11..)
            .zip(weights)
            .map(|(host, &weight)| {
                Rc::new(RefCell::new(Backend {
                    address: SocketAddr::from(([192, 0, 2, host], 8080)),
                    active_connections: 0,
                    active_requests: 0,
                    active_flows: 0,
                    load_balancing_parameters: Some(LoadBalancingParams { weight }),
                }))
            })
            .collect();
        // As `BackendList::set_load_balancing_policy` does.
        let metric = LoadMetric::Connections;
        let mut policy: Box<dyn LoadBalancingAlgorithm> = match algorithm {
            1 => Box::new(Random::with_seed(seed)),
            2 => Box::new(LeastLoaded::new(metric)),
            3 => Box::new(PowerOfTwo::with_seed(seed, metric)),
            4 => Box::new(Rendezvous::new()),
            5 => Box::new(Maglev::new()),
            _ => Box::new(RoundRobin::new()),
        };
        policy.rebuild(&backends);
        Self { policy, backends }
    }

    /// The next backend among those that `lit` accepts.
    pub fn pick(&mut self, lit: impl Fn(usize) -> bool, key: Option<u64>) -> Option<usize> {
        let lit: Vec<usize> = (0..self.backends.len()).filter(|&i| lit(i)).collect();
        let candidates = Candidates::new(&self.backends, &lit, Instant::now());
        let chosen = self.policy.next_available_backend(key, candidates)?;
        self.backends.iter().position(|b| Rc::ptr_eq(b, &chosen))
    }
}

thread_local! {
    static CLEARING: RefCell<Option<Clearing>> = const { RefCell::new(None) };
}

/// Start again with `count` backends, whose weights are the first bytes given.
#[unsafe(no_mangle)]
pub extern "C" fn clearing_new(algorithm: u32, count: usize, seed: u64) {
    let weights: Vec<i32> = crate::given(count).iter().map(|&w| i32::from(w)).collect();
    CLEARING.set(Some(Clearing::new(algorithm, &weights, seed)));
}

/// `backend` holds `connections` now.
#[unsafe(no_mangle)]
pub extern "C" fn clearing_load(backend: usize, connections: usize) {
    CLEARING.with_borrow(|clearing| {
        if let Some(backend) = clearing.as_ref().and_then(|c| c.backends.get(backend)) {
            backend.borrow_mut().active_connections = connections;
        }
    });
}

/// The backend of a client at `address`, or -1. Bit `i` of `lit` says whether
/// backend `i` can take a connection.
#[unsafe(no_mangle)]
pub extern "C" fn clearing_pick(lit: u32, address: u32) -> i32 {
    let key = affinity_key_from_ip(IpAddr::V4(Ipv4Addr::from(address)));
    CLEARING.with_borrow_mut(|clearing| {
        let chosen = clearing
            .as_mut()
            .and_then(|c| c.pick(|i| lit >> i & 1 == 1, Some(key)));
        chosen.map_or(-1, |i| i as i32)
    })
}
