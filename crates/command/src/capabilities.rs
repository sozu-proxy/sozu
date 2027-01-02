//! What a process of Sōzu knows of `command.proto`.
//!
//! The main process and its workers are not always the same version: after
//! `UpgradeMain`, the workers of before serve on until each is replaced. An
//! order can hold a field that one of them does not know, and it would skip this
//! field and answer `OK`. [`AggregatedCapabilities`], the answer to a
//! [`RequestType::QueryCapabilities`], tells whether this can happen, and
//! [`AggregatedCapabilities::everyone_reads`] is what to look at before an order
//! is sent.
//!
//! A [`Capability`] names a part of the schema that has verbs of its own. Other
//! fields came without one, such as `Cluster.fail_open`: that a process answers
//! proves that it knows them. Silence is never a yes: a worker that did not
//! answer counts as one that knows nothing.

use crate::proto::command::{
    AggregatedCapabilities, Capabilities, Capability, WorkerCapabilities, request::RequestType,
};

/// What `prost` leaves out of the variants, and JSON out of the names.
const PREFIX: &str = "CAPABILITY_";

impl Capability {
    /// Every capability of this `command.proto`, which is what this build knows.
    pub const ALL: [Capability; 11] = [
        Capability::HttpsClientAuth,
        Capability::SessionClose,
        Capability::HeaderPredicates,
        Capability::SilentClose,
        Capability::UnixBackend,
        Capability::ProtectedHealthCheck,
        Capability::FixedAnswer,
        Capability::ExtendedRedirect,
        Capability::FrontendPriority,
        Capability::FrontendReplace,
        Capability::WeightedClusters,
    ];

    /// `HEADER_PREDICATES`
    fn json_name(self) -> &'static str {
        let name = self.as_str_name();
        name.strip_prefix(PREFIX).unwrap_or(name)
    }

    /// The name to show, such as `header-predicates`.
    pub fn name(self) -> String {
        self.json_name().to_ascii_lowercase().replace('_', "-")
    }
}

impl Capabilities {
    /// What this build knows.
    pub fn of_this_build() -> Self {
        Self {
            known: Capability::ALL.map(i32::from).to_vec(),
        }
    }

    /// Whether the process that gave this list knows `capability`.
    pub fn knows(&self, capability: Capability) -> bool {
        self.known.contains(&i32::from(capability))
    }
}

impl AggregatedCapabilities {
    /// The answer of a main process that knows `main`, with what each worker
    /// said, `None` for one that said nothing.
    pub fn new(
        main: Capabilities,
        workers: impl IntoIterator<Item = (u32, Option<Capabilities>)>,
    ) -> Self {
        let workers: Vec<_> = workers
            .into_iter()
            .map(|(worker_id, capabilities)| WorkerCapabilities {
                worker_id,
                capabilities,
            })
            .collect();
        let answers: Option<Vec<&Capabilities>> = workers
            .iter()
            .map(|worker| worker.capabilities.as_ref())
            .collect();
        let common = answers
            .filter(|answers| !answers.is_empty())
            .map(|answers| Capabilities {
                known: main
                    .known
                    .iter()
                    .filter(|number| answers.iter().all(|answer| answer.known.contains(number)))
                    .copied()
                    .collect(),
            });
        debug_assert!(
            common.is_none() || workers.iter().all(|worker| worker.capabilities.is_some()),
            "nothing is common to workers of which one said nothing"
        );
        debug_assert!(
            common
                .iter()
                .flat_map(|common| &common.known)
                .all(|number| main.known.contains(number)),
            "what is common is known by the main process too"
        );
        Self {
            main,
            workers,
            common,
        }
    }

    /// Whether the main process and every worker are proven to know
    /// `capability`. False when a worker said nothing, and when there is none.
    pub fn everyone_knows(&self, capability: Capability) -> bool {
        self.common
            .as_ref()
            .is_some_and(|common| common.knows(capability))
    }

    /// Whether the main process and every worker are proven to read `request` in
    /// full, without a field that one of them would skip. Ask it before sending.
    ///
    /// An order that needs no capability needs an answer of every worker
    /// nonetheless: one that says nothing may predate any of its fields.
    pub fn everyone_reads(&self, request: &RequestType) -> bool {
        let is_read = |request: &RequestType| match request.capability() {
            Some(capability) => self.everyone_knows(capability),
            None => self.common.is_some(),
        };
        // The main process reads the verb of the client, and the workers the one
        // that the content calls for.
        is_read(request) && is_read(&request.clone().into_canonical())
    }
}

impl RequestType {
    /// The capability that a process needs to read this request in full, `None`
    /// for a request that every process reads which answers
    /// `QueryCapabilities`. One that does not answer may skip a field of a
    /// request that needs none: [`AggregatedCapabilities::everyone_reads`]
    /// looks at both.
    ///
    /// The verb tells it only once it is the one that the content calls for
    /// ([`RequestType::into_canonical`]).
    ///
    /// The match names every request and has no wildcard: a new one does not
    /// compile until it is filed here. It needs a capability, since a process
    /// that answers `QueryCapabilities` may predate it.
    pub fn capability(&self) -> Option<Capability> {
        match self {
            RequestType::AddHttpsListenerWithClientAuth(_)
            | RequestType::UpdateHttpsListenerWithClientAuth(_) => {
                Some(Capability::HttpsClientAuth)
            }
            RequestType::CloseSessions(_) => Some(Capability::SessionClose),
            RequestType::AddHttpFrontendWithHeaderPredicates(_)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(_)
            | RequestType::AddHttpsFrontendWithHeaderPredicates(_)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(_) => {
                Some(Capability::HeaderPredicates)
            }
            RequestType::AddHttpFrontendWithSilentClose(_)
            | RequestType::AddHttpsFrontendWithSilentClose(_) => Some(Capability::SilentClose),
            RequestType::AddUnixBackend(_) => Some(Capability::UnixBackend),
            RequestType::SetProtectedHealthCheck(_)
            | RequestType::QueryProtectedHealthCheckSupport(_)
            | RequestType::ProtectedHealthCheckOrder(_) => Some(Capability::ProtectedHealthCheck),
            RequestType::AddHttpFrontendWithAnswer(_)
            | RequestType::AddHttpsFrontendWithAnswer(_) => Some(Capability::FixedAnswer),
            RequestType::AddHttpFrontendWithExtendedRedirect(_)
            | RequestType::AddHttpsFrontendWithExtendedRedirect(_) => {
                Some(Capability::ExtendedRedirect)
            }
            RequestType::AddHttpFrontendWithPriority(_)
            | RequestType::AddHttpsFrontendWithPriority(_) => Some(Capability::FrontendPriority),
            RequestType::ReplaceHttpFrontend(_) | RequestType::ReplaceHttpsFrontend(_) => {
                Some(Capability::FrontendReplace)
            }
            RequestType::AddHttpFrontendWithWeightedClusters(_)
            | RequestType::AddHttpsFrontendWithWeightedClusters(_)
            | RequestType::ReplaceHttpFrontendWithWeightedClusters(_)
            | RequestType::ReplaceHttpsFrontendWithWeightedClusters(_) => {
                Some(Capability::WeightedClusters)
            }

            // To answer this one is the proof.
            RequestType::QueryCapabilities(_)
            // Between two processes of Sōzu, which tell by the answer whether
            // the other one knows it.
            | RequestType::ListenerHandoff(_)
            // These came before.
            | RequestType::SaveState(_)
            | RequestType::LoadState(_)
            | RequestType::ListWorkers(_)
            | RequestType::ListFrontends(_)
            | RequestType::ListListeners(_)
            | RequestType::LaunchWorker(_)
            | RequestType::UpgradeMain(_)
            | RequestType::UpgradeWorker(_)
            | RequestType::SubscribeEvents(_)
            | RequestType::ReloadConfiguration(_)
            | RequestType::Status(_)
            | RequestType::AddCluster(_)
            | RequestType::RemoveCluster(_)
            | RequestType::AddHttpFrontend(_)
            | RequestType::RemoveHttpFrontend(_)
            | RequestType::AddHttpsFrontend(_)
            | RequestType::RemoveHttpsFrontend(_)
            | RequestType::AddCertificate(_)
            | RequestType::ReplaceCertificate(_)
            | RequestType::RemoveCertificate(_)
            | RequestType::AddTcpFrontend(_)
            | RequestType::RemoveTcpFrontend(_)
            | RequestType::AddBackend(_)
            | RequestType::RemoveBackend(_)
            | RequestType::AddHttpListener(_)
            | RequestType::AddHttpsListener(_)
            | RequestType::AddTcpListener(_)
            | RequestType::RemoveListener(_)
            | RequestType::ActivateListener(_)
            | RequestType::DeactivateListener(_)
            | RequestType::QueryClusterById(_)
            | RequestType::QueryClustersByDomain(_)
            | RequestType::QueryClustersHashes(_)
            | RequestType::QueryMetrics(_)
            | RequestType::SoftStop(_)
            | RequestType::HardStop(_)
            | RequestType::ConfigureMetrics(_)
            | RequestType::Logging(_)
            | RequestType::ReturnListenSockets(_)
            | RequestType::QueryCertificatesFromTheState(_)
            | RequestType::QueryCertificatesFromWorkers(_)
            | RequestType::CountRequests(_)
            | RequestType::UpdateHttpListener(_)
            | RequestType::UpdateHttpsListener(_)
            | RequestType::UpdateTcpListener(_)
            | RequestType::SetMaxConnectionsPerIp(_)
            | RequestType::QueryMaxConnectionsPerIp(_)
            | RequestType::SetHealthCheck(_)
            | RequestType::RemoveHealthCheck(_)
            | RequestType::QueryHealthChecks(_)
            | RequestType::SetMetricDetail(_)
            | RequestType::AddUdpListener(_)
            | RequestType::UpdateUdpListener(_)
            | RequestType::AddUdpFrontend(_)
            | RequestType::RemoveUdpFrontend(_)
            | RequestType::SetMaxConnectionsPerSubnet(_)
            | RequestType::QueryMaxConnectionsPerSubnet(_)
            | RequestType::SetMaxConnectionAttempts(_) => None,
        }
    }
}

/// `Capabilities.known` in JSON: names, and the number of a capability that
/// this build does not know.
pub(crate) mod json {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    use super::{Capability, PREFIX};

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum NameOrNumber {
        Number(i32),
        Name(String),
    }

    pub(crate) fn serialize<S: Serializer>(
        known: &[i32],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            known
                .iter()
                .map(|&number| match Capability::try_from(number) {
                    Ok(capability) => NameOrNumber::Name(capability.json_name().to_owned()),
                    Err(_) => NameOrNumber::Number(number),
                }),
        )
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<i32>, D::Error> {
        Vec::<NameOrNumber>::deserialize(deserializer)?
            .into_iter()
            .map(|entry| match entry {
                NameOrNumber::Number(number) => Ok(number),
                NameOrNumber::Name(name) => Capability::from_str_name(&format!("{PREFIX}{name}"))
                    .map(i32::from)
                    .ok_or_else(|| D::Error::custom(format_args!("unknown capability {name}"))),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::command::{Cluster, RedirectPolicy, RequestHttpFrontend};

    fn knowing(known: &[i32]) -> Option<Capabilities> {
        Some(Capabilities {
            known: known.to_vec(),
        })
    }

    fn common(main: &[i32], workers: Vec<Option<Capabilities>>) -> Option<Vec<i32>> {
        let main = knowing(main).expect("a list");
        AggregatedCapabilities::new(main, (0..).zip(workers))
            .common
            .map(|common| common.known)
    }

    #[test]
    fn what_is_common_is_known_by_the_main_process_and_by_each_worker() {
        assert_eq!(
            common(&[1, 2, 3], vec![knowing(&[3, 2]), knowing(&[2, 3, 4])]),
            Some(vec![2, 3])
        );
        assert_eq!(common(&[1], vec![knowing(&[1, 2])]), Some(vec![1]));
        assert_eq!(common(&[1, 2], vec![knowing(&[])]), Some(vec![]));
    }

    /// TO SEE THIS RED: in `AggregatedCapabilities::new`, make `answers` of a `filter_map`.
    #[test]
    fn silence_is_never_a_yes() {
        assert_eq!(common(&[1], vec![knowing(&[1]), None]), None);
        assert_eq!(common(&[1], vec![None]), None);
        assert_eq!(common(&[1], vec![]), None, "and nobody is not everybody");

        let all = Capabilities::of_this_build;
        let asked = |workers| AggregatedCapabilities::new(all(), (0..).zip(workers));
        for capability in Capability::ALL {
            assert!(asked(vec![Some(all())]).everyone_knows(capability));
            assert!(!asked(vec![Some(all()), None]).everyone_knows(capability));
            assert!(!asked(vec![]).everyone_knows(capability));
        }
    }

    #[test]
    fn json_has_the_names_and_the_numbers_of_what_is_newer() {
        let capabilities = Capabilities {
            known: vec![Capability::HeaderPredicates.into(), 4000],
        };
        let json = serde_json::to_string(&capabilities).expect("write JSON");
        assert_eq!(json, r#"{"known":["HEADER_PREDICATES",4000]}"#);
        assert_eq!(
            serde_json::from_str::<Capabilities>(&json).expect("read JSON"),
            capabilities
        );
        serde_json::from_str::<Capabilities>(r#"{"known":["TELEPATHY"]}"#)
            .expect_err("a name that means nothing here");
    }

    /// `fail_open` has no verb of its own and a worker of 2.3.8 skips it, so an
    /// order that needs no capability is not one that anybody reads.
    ///
    /// TO SEE THIS RED: in `AggregatedCapabilities::everyone_reads`, answer true
    /// for a request without a capability, or leave out the canonical verb.
    #[test]
    fn an_order_is_read_by_all_only_when_every_worker_answered() {
        let all = Capabilities::of_this_build;
        let asked = |workers: Vec<_>| AggregatedCapabilities::new(all(), (0..).zip(workers));
        let cluster = RequestType::AddCluster(Cluster {
            fail_open: Some(true),
            ..Default::default()
        });
        // Its content calls for a verb of its own.
        let silent_close = RequestType::AddHttpFrontend(RequestHttpFrontend {
            redirect: Some(RedirectPolicy::SilentClose.into()),
            ..Default::default()
        });
        // The verb alone is newer than its content.
        let bare_verb = RequestType::AddHttpFrontendWithPriority(Default::default());
        for order in [&cluster, &silent_close, &bare_verb] {
            assert!(asked(vec![Some(all()), Some(all())]).everyone_reads(order));
            assert!(!asked(vec![Some(all()), None]).everyone_reads(order));
            assert!(!asked(vec![]).everyone_reads(order));
        }
        let without = |capability: Capability| {
            let mut list = all();
            list.known.retain(|known| *known != i32::from(capability));
            asked(vec![Some(all()), Some(list)])
        };
        assert!(without(Capability::SilentClose).everyone_reads(&cluster));
        assert!(!without(Capability::SilentClose).everyone_reads(&silent_close));
        assert!(!without(Capability::FrontendPriority).everyone_reads(&bare_verb));
    }

    /// The style of the names in `crates/connectors/contract/openapi/http.yaml`.
    #[test]
    fn a_capability_is_shown_in_kebab_case() {
        assert_eq!(Capability::HttpsClientAuth.name(), "https-client-auth");
        assert_eq!(
            Capability::ProtectedHealthCheck.name(),
            "protected-health-check"
        );
    }
}
