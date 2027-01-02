//! A main process gives orders to its worker.

use sozu_command_lib::{
    proto::command::{
        QueryClustersHashes, ResponseStatus, WorkerResponse, request::RequestType,
        response_content::ContentType,
    },
    state::ConfigState,
};

use super::Worker;
use crate::changes::Says;

/// Do as the main process of Sōzu: the `state` takes the `order` first, and takes it back
/// when the worker does not. It gives what comes of it, and what the worker says when it
/// refuses.
pub async fn give(
    state: &mut ConfigState,
    worker: &mut impl Worker,
    order: RequestType,
    leaves: impl FnOnce(),
) -> Result<(Says, String), String> {
    let undo = state.undo_for(&order);
    if state.dispatch(&order.clone().into()).is_err() {
        return Ok((Says::MainRefuses, String::new()));
    }
    leaves();
    let answer = worker.ask(order).await;
    let content = answer.content.and_then(|its| its.content_type);
    let says = match (ResponseStatus::try_from(answer.status), content) {
        (Ok(ResponseStatus::Ok), None) => Says::Yes,
        (Ok(ResponseStatus::Ok), Some(ContentType::ClosedSessions(its))) => Says::Closed {
            closed: its.closed,
            draining: its.draining,
        },
        (Ok(ResponseStatus::Ok), Some(ContentType::MaxConnectionsPerIpLimit(its))) => {
            Says::Limit(its.limit)
        }
        (Ok(ResponseStatus::Ok), Some(ContentType::MaxConnectionsPerSubnetLimit(its))) => {
            Says::Limit(its.limit)
        }
        (Ok(ResponseStatus::Failure), None) => {
            if let Some(undo) = undo {
                let undone = state.undo(&undo);
                undone.map_err(|why| format!("cannot take it back: {why}"))?;
            }
            Says::WorkerRefuses
        }
        _ => return Err("an answer that no order has".to_owned()),
    };
    Ok((says, answer.message))
}

/// The worker has to hold what the main process holds.
pub async fn is_as_told(state: &ConfigState, worker: &mut impl Worker) -> Result<(), String> {
    let query = RequestType::QueryClustersHashes(QueryClustersHashes {});
    let answer: WorkerResponse = worker.ask(query).await;
    let mine = state.hash_state().into_iter();
    let mine = mine.map(|(cluster, hash)| (cluster.to_string(), hash));
    match answer.content.and_then(|content| content.content_type) {
        Some(ContentType::ClusterHashes(its)) if its.map == mine.collect() => Ok(()),
        _ => Err("the worker holds another state than its main process".to_owned()),
    }
}
