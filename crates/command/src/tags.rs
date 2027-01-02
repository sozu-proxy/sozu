//! Folding a cluster's access-log tags out of the frontends that route to it.
//!
//! Tags live on frontends, never on clusters: `RequestHttpFrontend.tags`,
//! `RequestTcpFrontend.tags` and `RequestUdpFrontend.tags` are each a
//! `map<string, string>`, and `message Cluster` has no `tags` field at all.
//! "The tags of a cluster" is therefore always a fold over its frontends, and
//! two frontends of one cluster may legitimately disagree on a key — tags are
//! part of a frontend's identity, so two frontends differing only in their tags
//! coexist. Folding each key to the *set* of values it takes keeps that
//! disagreement visible instead of silently picking one.
//!
//! Two callers need the same fold from two different sources, which is why the
//! accumulator is separate from both adapters:
//!
//! - the CLI (`sozu cluster tags`, #1322) folds a `ListedFrontends` **proto
//!   reply**, through [`fold_listed_frontends`];
//! - the main process folds its own [`ConfigState`] when it publishes a backend
//!   event, through `ConfigState::fold_cluster_tags`
//!   (`crate::state`) — which must not clone or proto-convert anything, because
//!   it runs on the control-plane event loop once per cluster per state epoch.
//!
//! [`ConfigState`]: crate::state::ConfigState

use std::collections::{BTreeMap, BTreeSet};

use crate::proto::command::ListedFrontends;

/// The folded view of one cluster's access-log tags.
///
/// This is also the JSON shape of `sozu -j cluster tags -i <id>`, so its field
/// names are part of that command's output contract.
#[derive(serde::Serialize, Clone, PartialEq, Eq, Debug)]
pub struct ClusterTags {
    pub cluster_id: String,
    /// How many frontends were folded. `0` means nothing routes to the
    /// cluster, which is a different statement from "frontends route to it but
    /// none carries a tag" (`frontend_count > 0`, `tags` empty).
    pub frontend_count: usize,
    /// Each key mapped to every distinct value it takes across those
    /// frontends.
    pub tags: BTreeMap<String, BTreeSet<String>>,
}

impl ClusterTags {
    /// The fold of a cluster no frontend routes to.
    ///
    /// Used when a transition carries no cluster at all: passive detection can
    /// raise `BACKEND_DOWN`/`BACKEND_UP` for a backend whose `cluster_id` is
    /// `None` (`crates/proto/src/backends.rs`), and such a transition is still
    /// published — with no tags rather than not at all.
    pub fn empty(cluster_id: String) -> Self {
        Self {
            cluster_id,
            frontend_count: 0,
            tags: BTreeMap::new(),
        }
    }
}

/// Accumulates frontend tags for one cluster, independently of where the
/// frontends came from.
#[derive(Default, Debug)]
pub struct ClusterTagFold {
    tags: BTreeMap<String, BTreeSet<String>>,
    frontend_count: usize,
}

impl ClusterTagFold {
    /// Record one frontend of the cluster.
    ///
    /// `None` is an untagged frontend: it still counts towards
    /// `frontend_count`, it just contributes no key. `HttpFrontend::tags` is an
    /// `Option`, while the proto and the TCP/UDP frontends carry a plain map,
    /// so the argument is the looser of the two shapes.
    pub fn record(&mut self, frontend_tags: Option<&BTreeMap<String, String>>) {
        self.frontend_count += 1;
        for (key, value) in frontend_tags.into_iter().flatten() {
            self.tags
                .entry(key.to_owned())
                .or_default()
                .insert(value.to_owned());
        }
    }

    pub fn finish(self, cluster_id: String) -> ClusterTags {
        ClusterTags {
            cluster_id,
            frontend_count: self.frontend_count,
            tags: self.tags,
        }
    }
}

/// Fold a `ListFrontends` reply — the CLI's source.
///
/// An HTTP/HTTPS frontend with no cluster id is a `Deny` rule: it routes to no
/// cluster at all, so it can never belong to the queried one. One that several
/// clusters share belongs to each of them.
pub fn fold_listed_frontends(frontends: &ListedFrontends, cluster_id: String) -> ClusterTags {
    let mut fold = ClusterTagFold::default();

    for frontend in frontends
        .http_frontends
        .iter()
        .chain(frontends.https_frontends.iter())
        .filter(|frontend| frontend.routes_to(&cluster_id))
    {
        fold.record(Some(&frontend.tags));
    }
    for frontend in frontends
        .tcp_frontends
        .iter()
        .filter(|frontend| frontend.cluster_id == cluster_id)
    {
        fold.record(Some(&frontend.tags));
    }
    for frontend in frontends
        .udp_frontends
        .iter()
        .filter(|frontend| frontend.cluster_id == cluster_id)
    {
        fold.record(Some(&frontend.tags));
    }

    fold.finish(cluster_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::command::{
        FrontendFilters, RequestHttpFrontend, RequestTcpFrontend, RequestUdpFrontend,
        request::RequestType,
    };

    fn tags(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn listed_frontends() -> ListedFrontends {
        ListedFrontends {
            http_frontends: vec![
                RequestHttpFrontend {
                    cluster_id: Some("wanted".to_owned()),
                    hostname: "wanted.example.com".to_owned(),
                    tags: tags(&[("owner_id", "MyOrganisation"), ("env", "prod")]),
                    ..Default::default()
                },
                RequestHttpFrontend {
                    cluster_id: Some("other".to_owned()),
                    hostname: "other.example.com".to_owned(),
                    tags: tags(&[("owner_id", "SomeoneElse")]),
                    ..Default::default()
                },
                // a `Deny` frontend: no cluster id at all
                RequestHttpFrontend {
                    cluster_id: None,
                    hostname: "denied.example.com".to_owned(),
                    tags: tags(&[("owner_id", "NoOne")]),
                    ..Default::default()
                },
            ],
            https_frontends: vec![RequestHttpFrontend {
                cluster_id: Some("wanted".to_owned()),
                hostname: "wanted.example.com".to_owned(),
                // same key, different value than the HTTP frontend above
                tags: tags(&[("owner_id", "MyOrganisation"), ("env", "staging")]),
                ..Default::default()
            }],
            tcp_frontends: vec![RequestTcpFrontend {
                cluster_id: "wanted".to_owned(),
                tags: tags(&[("proto", "tcp")]),
                ..Default::default()
            }],
            udp_frontends: vec![RequestUdpFrontend {
                cluster_id: "other".to_owned(),
                tags: tags(&[("proto", "udp")]),
                ..Default::default()
            }],
        }
    }

    /// The fold must gather every protocol's frontends for the queried cluster,
    /// keep every distinct value a key takes, and leave the other clusters —
    /// and the `Deny` frontend, which routes nowhere — out of the result.
    #[test]
    fn fold_cluster_tags_gathers_every_protocol() {
        let folded = fold_listed_frontends(&listed_frontends(), "wanted".to_owned());

        assert_eq!(folded.cluster_id, "wanted");
        assert_eq!(
            folded.frontend_count, 3,
            "one http, one https and one tcp frontend route to `wanted`"
        );
        assert_eq!(
            folded.tags.get("owner_id"),
            Some(&BTreeSet::from(["MyOrganisation".to_owned()]))
        );
        assert_eq!(
            folded.tags.get("env"),
            Some(&BTreeSet::from(["prod".to_owned(), "staging".to_owned()])),
            "a key whose value differs between frontends must list every value"
        );
        assert_eq!(
            folded.tags.get("proto"),
            Some(&BTreeSet::from(["tcp".to_owned()])),
            "the udp frontend belongs to `other` and must not be folded in"
        );
        assert!(
            !folded
                .tags
                .values()
                .any(|values| values.contains("SomeoneElse") || values.contains("NoOne")),
            "no other cluster's tag, and no `Deny` frontend's tag, may leak in"
        );
    }

    /// A cluster nothing routes to folds to an empty result rather than an
    /// error — the CLI reports "no frontend routes to …".
    #[test]
    fn fold_cluster_tags_of_unknown_cluster_is_empty() {
        let folded = fold_listed_frontends(&listed_frontends(), "nope".to_owned());

        assert_eq!(folded.frontend_count, 0);
        assert!(folded.tags.is_empty());
    }

    /// A frontend with no tag at all still counts as a frontend of the cluster:
    /// "one untagged frontend" and "no frontend" are different answers.
    #[test]
    fn fold_cluster_tags_counts_untagged_frontends() {
        let frontends = ListedFrontends {
            http_frontends: vec![RequestHttpFrontend {
                cluster_id: Some("bare".to_owned()),
                hostname: "bare.example.com".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let folded = fold_listed_frontends(&frontends, "bare".to_owned());
        assert_eq!(folded.frontend_count, 1);
        assert!(folded.tags.is_empty());
    }

    /// The two adapters must agree: the CLI folds a proto reply, the main
    /// process folds `ConfigState` directly, and `sozu cluster tags` and a
    /// published event must never disagree about a cluster's tags.
    #[test]
    fn both_adapters_agree_on_the_same_frontends() {
        use crate::state::ConfigState;

        let mut state = ConfigState::new();
        for frontend in listed_frontends().http_frontends {
            state
                .dispatch(&RequestType::AddHttpFrontend(frontend).into())
                .expect("the http frontend to be accepted");
        }
        for frontend in listed_frontends().tcp_frontends {
            state
                .dispatch(&RequestType::AddTcpFrontend(frontend).into())
                .expect("the tcp frontend to be accepted");
        }

        let from_state = state.fold_cluster_tags("wanted");
        let from_reply = fold_listed_frontends(
            &state.list_frontends(FrontendFilters {
                http: true,
                https: true,
                // UDP frontends ride under the `tcp` filter in
                // `ConfigState::list_frontends`; there is no `udp` field.
                tcp: true,
                domain: None,
                cluster_id: Some("wanted".to_owned()),
            }),
            "wanted".to_owned(),
        );

        assert_eq!(from_state.tags, from_reply.tags);
        assert_eq!(from_state.frontend_count, from_reply.frontend_count);
    }

    /// The tags of a frontend that several clusters share are those of each of
    /// them, a weight of 0 included, and of no other one.
    ///
    /// To SEE THIS RED: have [`fold_listed_frontends`] compare `cluster_id` alone.
    #[test]
    fn a_shared_frontend_gives_its_tags_to_each_of_its_clusters() {
        use crate::{proto::command::WeightedCluster, state::ConfigState};

        let mut state = ConfigState::new();
        let shared = RequestHttpFrontend {
            hostname: "shared.example.com".to_owned(),
            tags: tags(&[("owner", "team-a")]),
            weighted_clusters: vec![
                WeightedCluster::new("blue", 1),
                WeightedCluster::new("green", 0),
            ],
            ..Default::default()
        };
        state
            .dispatch(&RequestType::add_http_frontend(shared).into())
            .expect("the shared frontend to be accepted");

        for (cluster_id, frontend_count) in [("blue", 1), ("green", 1), ("red", 0)] {
            let listed = state.list_frontends(FrontendFilters {
                http: true,
                cluster_id: Some(cluster_id.to_owned()),
                ..Default::default()
            });
            let from_reply = fold_listed_frontends(&listed, cluster_id.to_owned());
            assert_eq!(from_reply, state.fold_cluster_tags(cluster_id));
            assert_eq!(from_reply.frontend_count, frontend_count, "{cluster_id}");
            assert_eq!(from_reply.tags.len(), frontend_count, "{cluster_id}");
        }
    }

    /// A cluster that no `AddCluster` ever created still has frontends, and so
    /// still has tags. `ConfigState::cluster_state` returns `None` for it,
    /// which is exactly why the publishing path does not go through that
    /// function.
    #[test]
    fn a_cluster_absent_from_the_cluster_map_still_folds() {
        use crate::state::ConfigState;

        let mut state = ConfigState::new();
        state
            .dispatch(
                &RequestType::AddHttpFrontend(RequestHttpFrontend {
                    cluster_id: Some("never-added".to_owned()),
                    hostname: "orphan.example.com".to_owned(),
                    tags: tags(&[("owner", "team-a")]),
                    ..Default::default()
                })
                .into(),
            )
            .expect("the frontend to be accepted");

        assert!(
            !state.clusters.contains_key("never-added"),
            "this test is only meaningful while the cluster is absent"
        );
        assert!(state.cluster_state("never-added").is_none());

        let folded = state.fold_cluster_tags("never-added");
        assert_eq!(folded.frontend_count, 1);
        assert_eq!(
            folded
                .tags
                .get("owner")
                .map(|v| v.iter().collect::<Vec<_>>()),
            Some(vec![&"team-a".to_owned()])
        );
    }

    /// `ClusterTags::empty` is what a transition with no cluster publishes.
    #[test]
    fn an_empty_fold_is_distinguishable_from_untagged_frontends() {
        let empty = ClusterTags::empty("nothing".to_owned());
        assert_eq!(empty.frontend_count, 0);
        assert!(empty.tags.is_empty());

        // Same empty `tags`, but a frontend was counted: the two states must
        // not be conflated by a consumer.
        let untagged = fold_listed_frontends(
            &ListedFrontends {
                http_frontends: vec![RequestHttpFrontend {
                    cluster_id: Some("bare".to_owned()),
                    hostname: "bare.example.com".to_owned(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            "bare".to_owned(),
        );
        assert!(untagged.tags.is_empty());
        assert_eq!(untagged.frontend_count, 1);
    }
}
