//! The clusters that share the requests of one frontend
//! (`RequestHttpFrontend.weighted_clusters`, sozu-proxy/sozu#2009).
//!
//! The router keeps them beside the frontend and answers a lookup without
//! choosing: it looks a request up under several readings of its path
//! (`crates/proto/src/router/canonical_path.rs`), and a request is drawn once.
//! `Router::route_from_request` (`crates/proto/src/protocol/mux/router.rs`) draws,
//! before it reads anything of a cluster.

use std::num::NonZeroU64;

use sozu_command::{
    config::validate_weighted_clusters, proto::command::RedirectPolicy, response::HttpFrontend,
    state::ClusterId,
};

use super::RouterError;

/// The clusters of one frontend, each with its share.
///
/// Only those with a positive weight are here: the others get no request.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WeightedClusters {
    /// Each cluster with the sum of the weights up to its own, which grows strictly.
    shares: Box<[(u64, ClusterId)]>,
    /// The sum of all the weights. A weight is a `u32`, so no list that fits in memory
    /// overflows it.
    total: NonZeroU64,
}

impl WeightedClusters {
    /// The clusters that share the requests of `front`, or `None` when it names one or
    /// none.
    ///
    /// `redirect` comes apart from `front` for the reason given on
    /// [`Frontend::new`](super::Frontend::new).
    pub fn of(
        front: &HttpFrontend,
        redirect: RedirectPolicy,
    ) -> Result<Option<WeightedClusters>, RouterError> {
        validate_weighted_clusters(
            front.cluster_id.as_deref(),
            Some(redirect as i32),
            &front.weighted_clusters,
        )
        .map_err(RouterError::InvalidWeightedClusters)?;
        if front.weighted_clusters.is_empty() {
            return Ok(None);
        }

        let mut up_to = 0u64;
        let mut shares = Vec::with_capacity(front.weighted_clusters.len());
        for share in front.weighted_clusters.iter().filter(|c| c.weight > 0) {
            up_to = up_to.saturating_add(u64::from(share.weight));
            shares.push((up_to, ClusterId::from(share.cluster_id.as_str())));
        }
        let total = NonZeroU64::new(up_to).ok_or(RouterError::InvalidWeightedClusters(
            "no cluster has a positive weight",
        ))?;
        debug_assert!(
            shares.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "each share starts where the one before it ends"
        );
        Ok(Some(WeightedClusters {
            shares: shares.into(),
            total,
        }))
    }

    /// The cluster of one request. `below` gives a number under the one it is given,
    /// each as likely as the others.
    pub fn draw(&self, below: impl FnOnce(NonZeroU64) -> u64) -> &ClusterId {
        let drawn = below(self.total);
        debug_assert!(
            drawn < self.total.get(),
            "drawn under the sum of the weights"
        );
        let index = self.shares.partition_point(|(up_to, _)| *up_to <= drawn);
        debug_assert!(
            index == 0 || self.shares[index - 1].0 <= drawn,
            "the cluster drawn is the first whose share reaches past the number"
        );
        // A number past the sum, which `below` never gives, is of the last share.
        &self.shares[index.min(self.shares.len() - 1)].1
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rand::{Rng, RngExt, SeedableRng, rngs::StdRng};
    use sozu_command::proto::command::WeightedCluster;

    use super::*;

    fn shared(list: Vec<WeightedCluster>) -> Result<Option<WeightedClusters>, RouterError> {
        let front = HttpFrontend {
            weighted_clusters: list,
            cluster_id: None,
            ..crate::router::tests::test_http_frontend()
        };
        WeightedClusters::of(&front, RedirectPolicy::Forward)
    }

    /// Every number is drawn once: each cluster gets exactly its weight, and a cluster
    /// of weight 0 nothing, wherever it is in the list.
    #[test]
    fn each_cluster_gets_exactly_its_weight() {
        let shared = shared(vec![
            WeightedCluster::new("first-off", 0),
            WeightedCluster::new("v1", 95),
            WeightedCluster::new("middle-off", 0),
            WeightedCluster::new("v2", 5),
            WeightedCluster::new("last-off", 0),
        ])
        .expect("a valid list")
        .expect("a list that is not empty");
        assert_eq!(shared.total.get(), 100);

        let mut drawn = BTreeMap::new();
        for number in 0..100 {
            *drawn.entry(shared.draw(|_| number).as_ref()).or_insert(0) += 1;
        }
        let expected = BTreeMap::from([("v1", 95), ("v2", 5)]);
        assert_eq!(drawn, expected);
    }

    /// The largest weights add up without overflow, and both ends are drawn.
    #[test]
    fn the_largest_weights_add_up() {
        let shared = shared(vec![
            WeightedCluster::new("v1", u32::MAX),
            WeightedCluster::new("v2", u32::MAX),
        ])
        .expect("a valid list")
        .expect("a list that is not empty");
        assert_eq!(shared.total.get(), 2 * u64::from(u32::MAX));
        assert_eq!(shared.draw(|_| 0).as_ref(), "v1");
        assert_eq!(shared.draw(|_| u64::from(u32::MAX) - 1).as_ref(), "v1");
        assert_eq!(shared.draw(|_| u64::from(u32::MAX)).as_ref(), "v2");
        assert_eq!(shared.draw(|total| total.get() - 1).as_ref(), "v2");
    }

    /// The generator of a worker, seeded: over many requests the shares follow the
    /// weights.
    #[test]
    fn a_seeded_generator_follows_the_weights() {
        let shared = shared(vec![
            WeightedCluster::new("v1", 3),
            WeightedCluster::new("v2", 1),
        ])
        .expect("a valid list")
        .expect("a list that is not empty");
        let mut rng = StdRng::seed_from_u64(2009);
        let _ = rng.next_u64();
        let canary = (0..10_000)
            .filter(|_| {
                let drawn = shared.draw(|total| rng.random_range(0..total.get()));
                drawn.as_ref() == "v2"
            })
            .count();
        // One in four, with a standard deviation of 43.
        assert!((2_250..=2_750).contains(&canary), "{canary} of 10000");
    }

    #[test]
    fn a_list_that_shares_nothing_is_refused() {
        assert_eq!(shared(vec![]).expect("no list"), None);
        for refused in [
            vec![WeightedCluster::new("v1", 0)],
            vec![WeightedCluster::new("", 1)],
            vec![WeightedCluster::new("v1", 1), WeightedCluster::new("v1", 2)],
        ] {
            assert!(
                matches!(
                    shared(refused.clone()),
                    Err(RouterError::InvalidWeightedClusters(_))
                ),
                "{refused:?}"
            );
        }
    }

    /// Only a frontend that forwards has requests to share, and `cluster_id` already
    /// says where all of them go.
    #[test]
    fn a_list_beside_another_decision_is_refused() {
        let list = vec![WeightedCluster::new("v1", 1)];
        let front = HttpFrontend {
            weighted_clusters: list.clone(),
            cluster_id: None,
            ..crate::router::tests::test_http_frontend()
        };
        assert!(WeightedClusters::of(&front, RedirectPolicy::Permanent).is_err());
        assert!(WeightedClusters::of(&front, RedirectPolicy::Forward).is_ok());
        let front = HttpFrontend {
            cluster_id: Some("v1".into()),
            ..front
        };
        assert!(WeightedClusters::of(&front, RedirectPolicy::Forward).is_err());
    }
}
