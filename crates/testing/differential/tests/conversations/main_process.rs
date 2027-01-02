//! What the main process hears of its worker, while a client is there: the end of
//! `38-listeners.toml`, and `39-metrics.toml`.

use sozu_command_lib::proto::command::{
    Cluster, MetricDetail, SetMetricDetail, request::RequestType, response_content::ContentType,
};
use sozu_differential::{
    Conversation,
    conversation::{backend, client, http, order, order_that_tells, wait},
};

use crate::{SECOND, exchange};

/// More than what the socket holds.
const LONG: usize = 700_000;

pub fn all() -> Vec<Conversation> {
    fn leases(detail: MetricDetail, client: &str) -> RequestType {
        RequestType::SetMetricDetail(SetMetricDetail {
            client_id: client.to_owned(),
            detail: Some(detail.into()),
            ttl_seconds: Some(1),
            ..Default::default()
        })
    }
    /// The worker counts at this level, and holds so many leases.
    fn is_at(told: &ContentType, detail: MetricDetail, leases: u32) -> bool {
        let ContentType::WorkerMetricDetailStatus(its) = told else {
            return false;
        };
        let before = MetricDetail::DetailCluster;
        let found = (its.effective(), its.previous_effective());
        (found, its.active_lease_count) == ((detail, before), leases)
    }
    vec![
        // Neither the order nor its answer fits in the socket.
        http(
            "answer_that_the_channel_cannot_hold",
            [
                exchange(client(0), backend(0)),
                vec![
                    order(|_| {
                        let page = "HTTP/1.1 503 Service Unavailable\r\n\r\n".to_owned();
                        RequestType::AddCluster(Cluster {
                            cluster_id: "long".to_owned(),
                            answers: [("503".to_owned(), page + &"x".repeat(LONG))].into(),
                            ..Default::default()
                        })
                    }),
                    order_that_tells(
                        |_| RequestType::QueryClusterById("long".to_owned()),
                        |told| match told {
                            ContentType::Clusters(its) => its.vec.iter().any(|its| {
                                let its = its.configuration.as_ref();
                                its.is_some_and(|its| its.answers["503"].len() > LONG)
                            }),
                            _ => false,
                        },
                    ),
                    order_that_tells(
                        |_| RequestType::QueryClusterById("nobody".to_owned()),
                        |told| matches!(told, ContentType::Clusters(its) if its.vec.is_empty()),
                    ),
                ],
                exchange(client(0), backend(0)),
            ]
            .concat(),
        ),
        // Nothing happens meanwhile, so the worker has to wake up by itself.
        http(
            "lease_on_the_metrics_that_ends",
            [
                vec![
                    order_that_tells(
                        |_| leases(MetricDetail::DetailBackend, "one"),
                        |told| is_at(told, MetricDetail::DetailBackend, 1),
                    ),
                    wait(8 * SECOND),
                    order_that_tells(
                        |_| leases(MetricDetail::DetailProcess, "another"),
                        |told| is_at(told, MetricDetail::DetailCluster, 1),
                    ),
                ],
                exchange(client(0), backend(0)),
            ]
            .concat(),
        ),
    ]
}
