//! What the main process and each worker know of `command.proto`, for a client
//! that is about to send an order which an older worker could misread.
//!
//! A worker that predates `QueryCapabilities` does not decode it, and says
//! nothing. Its silence would last until the deadline, so each worker gets a
//! `Status` behind the question, which every version answers. A worker answers
//! in order: once its `Status` is here, it has said all it will say.

use std::collections::BTreeMap;

use mio::Token;
use serde::{Deserialize, Serialize};
use sozu_command_lib::proto::command::{
    AggregatedCapabilities, Capabilities, QueryCapabilities, Request, ResponseStatus, Status,
    WorkerResponse, request::RequestType, response_content::ContentType,
};

use super::{
    requests::RequestTaskSnapshot,
    server::{MessageClient, Server, WorkerId},
    sessions::{ClientSession, OptionalClient},
    tasks::{
        Gatherer, GatheringTask, TaskSnapshot, TaskSnapshotError, TaskSnapshotTiming, Timeout,
        parse_scatter_request_id,
    },
};

/// The entry of the task that asks a worker what it knows.
const QUESTION: usize = 0;
/// The entry of the `Status` behind it.
const LAST_WORD: usize = 1;

/// What the workers said so far.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct CapabilityGatherer {
    asked: usize,
    /// How many of them will say nothing more.
    heard: usize,
    /// The numbers each worker listed. A worker that is not here did not say.
    known: BTreeMap<WorkerId, Vec<i32>>,
}

impl Gatherer for CapabilityGatherer {
    fn inc_expected_responses(&mut self, count: usize) {
        self.asked += count;
    }

    fn on_scatter(&mut self, request_id: usize, worker_count: usize, _request: &Request) {
        if request_id == LAST_WORD {
            self.inc_expected_responses(worker_count);
        }
    }

    fn has_finished(&self) -> bool {
        self.heard >= self.asked
    }

    fn on_message(
        &mut self,
        _server: &mut Server,
        _client: &mut OptionalClient,
        worker_id: WorkerId,
        message: WorkerResponse,
    ) {
        if message.status == ResponseStatus::Processing as i32 {
            return;
        }
        match parse_scatter_request_id(&message.id) {
            Some((_, _, QUESTION)) if message.status == ResponseStatus::Ok as i32 => {
                let content = message.content.and_then(|content| content.content_type);
                if let Some(ContentType::Capabilities(capabilities)) = content {
                    self.known.insert(worker_id, capabilities.known);
                }
            }
            Some((_, _, LAST_WORD)) => self.heard += 1,
            _ => {}
        }
    }
}

#[derive(Debug)]
pub(crate) struct CapabilitiesTask {
    pub(crate) client_token: Token,
    pub(crate) gatherer: CapabilityGatherer,
}

/// Ask every worker that takes orders what it knows.
pub(super) fn query_capabilities(server: &mut Server, client: &mut ClientSession) {
    client.return_processing("Asking the workers what they know...");
    let task = CapabilitiesTask {
        client_token: client.token,
        gatherer: CapabilityGatherer::default(),
    };
    let task_id = server.new_task(Box::new(task), Timeout::Default);
    for (entry, order) in [
        (
            QUESTION,
            RequestType::QueryCapabilities(QueryCapabilities {}),
        ),
        (LAST_WORD, RequestType::Status(Status {})),
    ] {
        server.scatter_on(order.into(), task_id, entry, None);
    }
}

impl GatheringTask for CapabilitiesTask {
    fn client_token(&self) -> Option<Token> {
        Some(self.client_token)
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        &mut self.gatherer
    }

    fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        Ok(TaskSnapshot::Request(Box::new(
            RequestTaskSnapshot::QueryCapabilities {
                client_token: self.client_token.0,
                gatherer: self.gatherer.clone(),
            },
        )))
    }

    /// The answer is about the workers of now: one that left since the question
    /// gets no order any more, and one that came since was not asked.
    fn on_finish(
        mut self: Box<Self>,
        server: &mut Server,
        client: &mut OptionalClient,
        _timed_out: bool,
    ) {
        let mut workers: Vec<_> = server
            .workers
            .values()
            .filter(|worker| worker.takes_orders())
            .map(|worker| {
                let known = self.gatherer.known.remove(&worker.id);
                (worker.id, known.map(|known| Capabilities { known }))
            })
            .collect();
        workers.sort_by_key(|(worker_id, _)| *worker_id);

        let silent: Vec<String> = workers
            .iter()
            .filter(|(_, capabilities)| capabilities.is_none())
            .map(|(worker_id, _)| worker_id.to_string())
            .collect();
        let message = if workers.is_empty() {
            "There is no worker to ask".to_owned()
        } else if silent.is_empty() {
            "Every worker said what it knows".to_owned()
        } else {
            format!(
                "{} of {} workers did not say what they know: {}",
                silent.len(),
                workers.len(),
                silent.join(", ")
            )
        };
        // The main process that answers is the one that will read the order:
        // after an upgrade, not the one that asked.
        let answer = AggregatedCapabilities::new(Capabilities::of_this_build(), workers);
        client.finish_ok_with_content(ContentType::AggregatedCapabilities(answer).into(), message);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::{fd::IntoRawFd, unix::net::UnixStream as StdUnixStream},
        time::{Duration, Instant},
    };

    use mio::net::{UnixListener, UnixStream};
    use sozu_command_lib::{
        channel::Channel,
        config::Config,
        proto::command::{Capability, Response, RunState, WorkerCapabilities, WorkerRequest},
        ready::Ready,
        scm_socket::ScmSocket,
    };

    use super::*;
    use crate::command::{
        requests::is_mutating_verb,
        server::CommandHub,
        tasks::{TaskRestoreTiming, TaskSnapshotTiming},
    };

    /// How a worker takes the question.
    #[derive(Clone)]
    enum Worker {
        Knows(Vec<i32>),
        /// It predates the question, and answers the `Status` alone.
        Older,
        /// It answers nothing.
        Stuck,
        /// It answers the question with something else.
        Refuses,
        OkWithoutAList,
        /// It is not ready, so it gets no order.
        Starts,
        /// It serves its last clients, and still takes orders.
        Drains(Vec<i32>),
        Stopped,
    }

    use Worker::{Drains, Knows, OkWithoutAList, Older, Refuses, Starts, Stopped, Stuck};

    /// A main process with workers, which answer what the test decides.
    struct Fleet {
        hub: CommandHub,
        workers: Vec<(Worker, Channel<WorkerResponse, WorkerRequest>)>,
        client: Token,
        peer: Channel<Request, Response>,
        _dir: tempfile::TempDir,
    }

    impl Fleet {
        fn new(workers: &[Worker]) -> Self {
            let dir = tempfile::tempdir().expect("a temporary directory");
            let listener =
                UnixListener::bind(dir.path().join("sozu.sock")).expect("a command socket");
            let config = Config {
                command_buffer_size: 4096,
                max_command_buffer_size: 65536,
                worker_timeout: 10,
                ..Config::default()
            };
            let mut hub =
                CommandHub::new(listener, None, config, "sozu".to_owned()).expect("a hub");
            let workers = (0..)
                .zip(workers)
                .map(|(id, worker)| {
                    let (main_side, channel) =
                        Channel::generate_nonblocking(4096, 65536).expect("a worker channel");
                    let (scm, _) = StdUnixStream::pair().expect("a pair of sockets");
                    let scm = ScmSocket::new(scm.into_raw_fd()).expect("an SCM socket");
                    hub.server
                        .register_worker(id, 0, main_side, scm)
                        .expect("a worker");
                    (worker.to_owned(), channel)
                })
                .collect::<Vec<_>>();
            for session in hub.server.workers.values_mut() {
                session.run_state = match workers[session.id as usize].0 {
                    Starts => RunState::NotAnswering,
                    Drains(_) => RunState::Stopping,
                    Stopped => RunState::Stopped,
                    _ => RunState::Running,
                };
            }
            let (peer, accepted) = StdUnixStream::pair().expect("a client connection");
            accepted.set_nonblocking(true).expect("a nonblocking end");
            hub.register_client(UnixStream::from_std(accepted));
            let client = hub.only_client_token();
            let mut peer = Channel::new(UnixStream::from_std(peer), 4096, 65536);
            peer.blocking().expect("a blocking channel");
            Self {
                hub,
                workers,
                client,
                peer,
                _dir: dir,
            }
        }

        fn ask(&mut self) {
            let (server, client) = self.hub.get_client_mut(&self.client).expect("the client");
            let question = RequestType::QueryCapabilities(QueryCapabilities {});
            assert!(!is_mutating_verb(&question));
            server.handle_client_request(client, question.into());
        }

        /// The workers read their orders and answer them. Gives the orders of each.
        fn answer(&mut self) -> Vec<Vec<RequestType>> {
            for session in self.hub.server.workers.values_mut() {
                session.update_readiness(Ready::WRITABLE);
                let _ = session.ready();
            }
            let mut orders = Vec::new();
            for (id, (worker, channel)) in (0..).zip(&mut self.workers) {
                channel.handle_events(Ready::READABLE);
                let _ = channel.readable();
                let mut received = Vec::new();
                while let Ok(request) = channel.read_message() {
                    let order = request.content.request_type.expect("an order");
                    let status = matches!(order, RequestType::Status(_));
                    received.push(order);
                    let response = match worker {
                        Stuck => None,
                        _ if status => Some(WorkerResponse::ok(request.id)),
                        Knows(known) | Drains(known) => Some(WorkerResponse::ok_with_content(
                            request.id,
                            ContentType::Capabilities(Capabilities {
                                known: known.to_owned(),
                            })
                            .into(),
                        )),
                        Refuses => Some(WorkerResponse::error(request.id, "no")),
                        OkWithoutAList => Some(WorkerResponse::ok(request.id)),
                        _ => None,
                    };
                    if let Some(response) = response {
                        self.hub.handle_worker_response(id, response);
                    }
                }
                orders.push(received);
            }
            orders
        }

        /// The answer, `None` while the client still waits at `now`.
        fn answered(&mut self, now: Instant) -> Option<(AggregatedCapabilities, String)> {
            self.hub.finish_ready_tasks(now);
            if self.hub.live_task_count() > 0 {
                return None;
            }
            let (_, client) = self.hub.get_client_mut(&self.client).expect("the client");
            client.update_readiness(Ready::WRITABLE);
            let _ = client.ready();
            loop {
                let response = self.peer.read_message().expect("an answer");
                if response.status == ResponseStatus::Processing as i32 {
                    continue;
                }
                assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");
                let content = response.content.and_then(|content| content.content_type);
                let Some(ContentType::AggregatedCapabilities(answer)) = content else {
                    panic!("an answer without the capabilities");
                };
                return Some((answer, response.message));
            }
        }
    }

    fn said(known: &[i32]) -> Option<Capabilities> {
        Some(Capabilities {
            known: known.to_vec(),
        })
    }

    fn line(worker_id: WorkerId, capabilities: Option<Capabilities>) -> WorkerCapabilities {
        WorkerCapabilities {
            worker_id,
            capabilities,
        }
    }

    #[test]
    fn each_worker_says_what_it_knows() {
        let priority = Capability::FrontendPriority.into();
        let answer = Capability::FixedAnswer.into();
        let newer = 4000;
        let mut fleet = Fleet::new(&[
            Knows(vec![answer, priority, newer]),
            Drains(vec![priority]),
            Stopped,
        ]);
        fleet.ask();
        for orders in &fleet.answer()[..2] {
            assert!(
                matches!(
                    orders[..],
                    [RequestType::QueryCapabilities(_), RequestType::Status(_)]
                ),
                "{orders:?}"
            );
        }
        let (capabilities, message) = fleet.answered(Instant::now()).expect("no wait");
        assert_eq!(message, "Every worker said what it knows");
        assert_eq!(capabilities.main, Capabilities::of_this_build());
        assert_eq!(
            capabilities.workers,
            [
                line(0, said(&[answer, priority, newer])),
                line(1, said(&[priority]))
            ]
        );
        assert_eq!(capabilities.common, said(&[priority]));
    }

    /// TO SEE THIS RED: in `query_capabilities`, do not send the `Status`, and
    /// count the answers to the question in `CapabilityGatherer`: the client
    /// waits for the deadline.
    #[test]
    fn an_older_worker_knows_nothing_and_costs_no_wait() {
        let all = Capabilities::of_this_build();
        for other in [Older, Refuses, OkWithoutAList] {
            let mut fleet = Fleet::new(&[Knows(all.known.clone()), other]);
            fleet.ask();
            fleet.answer();
            let (capabilities, message) = fleet.answered(Instant::now()).expect("no wait");
            assert_eq!(
                capabilities.workers,
                [line(0, Some(all.clone())), line(1, None)]
            );
            assert_eq!(capabilities.common, None);
            assert_eq!(message, "1 of 2 workers did not say what they know: 1");
        }
    }

    /// TO SEE THIS RED: in `CapabilitiesTask::on_finish`, leave out the workers
    /// that said nothing.
    #[test]
    fn a_worker_that_does_not_answer_is_named_once_the_time_is_over() {
        let mut fleet = Fleet::new(&[Knows(vec![1]), Stuck, Starts]);
        fleet.ask();
        let orders = fleet.answer();
        assert!(orders[2].is_empty(), "a worker that starts gets no order");
        assert!(fleet.answered(Instant::now()).is_none());
        let late = Instant::now() + Duration::from_secs(60);
        let (capabilities, message) = fleet.answered(late).expect("the time is over");
        assert_eq!(
            capabilities.workers,
            [line(0, said(&[1])), line(1, None), line(2, None)]
        );
        assert_eq!(capabilities.common, None);
        assert_eq!(message, "2 of 3 workers did not say what they know: 1, 2");
    }

    #[test]
    fn without_a_worker_nothing_is_common() {
        let mut fleet = Fleet::new(&[]);
        fleet.ask();
        let (capabilities, message) = fleet.answered(Instant::now()).expect("no wait");
        assert_eq!(capabilities.workers, []);
        assert_eq!(capabilities.common, None);
        assert_eq!(message, "There is no worker to ask");
    }

    /// A worker that leaves before it answers is no worker of the answer: it
    /// gets no order any more.
    #[test]
    fn a_worker_that_leaves_is_not_waited_for() {
        let mut fleet = Fleet::new(&[Knows(vec![1]), Stuck]);
        fleet.ask();
        fleet.answer();
        for session in fleet.hub.server.workers.values_mut() {
            if session.id == 1 {
                session.run_state = RunState::Stopped;
            }
        }
        for entry in [QUESTION, LAST_WORD] {
            let lost = WorkerResponse::error(format!("1-0-{entry}"), "the worker closed");
            fleet.hub.handle_worker_response(1, lost);
        }
        let (capabilities, _) = fleet.answered(Instant::now()).expect("no wait");
        assert_eq!(capabilities.workers, [line(0, said(&[1]))]);
        assert_eq!(capabilities.common, said(&[1]));
    }

    /// A main process that upgrades hands the question over with what was said
    /// so far.
    #[test]
    fn the_question_survives_an_upgrade_of_the_main_process() {
        let now = Instant::now();
        let task = CapabilitiesTask {
            client_token: Token(11),
            gatherer: CapabilityGatherer {
                asked: 2,
                heard: 1,
                known: BTreeMap::from([(7, vec![1, 4000])]),
            },
        };
        let snapshot = task
            .snapshot(TaskSnapshotTiming { now })
            .expect("a snapshot");
        let json = serde_json::to_string(&snapshot).expect("write JSON");
        let restored = serde_json::from_str::<TaskSnapshot>(&json)
            .expect("read JSON")
            .restore(TaskRestoreTiming {
                now,
                handoff_elapsed: Duration::ZERO,
            })
            .expect("a task");
        assert_eq!(restored.client_token(), Some(Token(11)));
        assert_eq!(format!("{restored:?}"), format!("{task:?}"));
    }
}
