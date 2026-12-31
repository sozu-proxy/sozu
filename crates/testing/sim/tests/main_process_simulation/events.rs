//! What the main process tells a client that listens to its events, as `sozu events` does:
//! the lines of the audit trail that have one, the workers that die or start without an
//! order, and what the workers say of their backends.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Range,
};

use moonpool_walk::sometimes;
use serde_json::Value;
use sozu::command::server::WorkerId;
use sozu_command_lib::proto::command::{Event, EventKind, Response, response_content::ContentType};

use crate::{HEARD_OF_WORKER, worker::Worker};

/// The verb of the line that a client gets when it begins to listen.
pub const SUBSCRIBED: &str = "events_subscribed";

/// The event of this line of the trail, if it has one.
fn event_of(line: &Value) -> Option<Event> {
    let kind = match line["verb"].as_str().expect("a verb") {
        // The workers tell of the backends.
        "backend_added" | "backend_removed" => return None,
        "cluster_added" => EventKind::ClusterAdded,
        "cluster_removed" => EventKind::ClusterRemoved,
        "http_frontend_added" | "tcp_frontend_added" | "udp_frontend_added" => {
            EventKind::FrontendAdded
        }
        "http_frontend_removed" | "tcp_frontend_removed" | "udp_frontend_removed" => {
            EventKind::FrontendRemoved
        }
        "http_frontend_replaced" => EventKind::FrontendReplaced,
        "http_listener_added" | "tcp_listener_added" | "udp_listener_added" => {
            EventKind::ListenerAdded
        }
        "http_listener_updated" | "tcp_listener_updated" | "udp_listener_updated" => {
            EventKind::ListenerUpdated
        }
        "listener_removed" => EventKind::ListenerRemoved,
        "listener_activated" => EventKind::ListenerActivated,
        "listener_deactivated" => EventKind::ListenerDeactivated,
        "metric_detail_changed" => EventKind::MetricDetailChanged,
        "state_saved" => EventKind::StateSaved,
        "state_loaded" => EventKind::StateLoaded,
        // The first line of a reload has told of it.
        "configuration_reloaded" if line["extras"]["elapsed_ms"].is_u64() => return None,
        "configuration_reloaded" => EventKind::ConfigurationReloaded,
        "worker_upgraded" => EventKind::WorkerUpgraded,
        "main_upgraded" => EventKind::MainUpgraded,
        "sozu_stop_requested" => EventKind::SozuStopRequested,
        SUBSCRIBED => EventKind::EventsSubscribed,
        verb => unreachable!("no client has {verb} on the trail"),
    };
    let text = |name: &str| line[name].as_str().map(str::to_owned);
    Some(Event {
        kind: kind.into(),
        cluster_id: text("cluster_id"),
        backend_id: text("backend_id"),
        ..Event::default()
    })
}

/// What a worker says when it no longer reaches a backend.
pub fn backend_down() -> Event {
    Event {
        kind: EventKind::BackendDown.into(),
        backend_id: Some("a backend".to_owned()),
        ..Event::default()
    }
}

/// What one client that listens was told, and has yet to be.
#[derive(Debug, Default)]
pub struct Subscriber {
    /// The main process wrote that it listens. It is told of what comes behind.
    listens: bool,
    /// The events of the trail that it has yet to be told, in order.
    due: VecDeque<Event>,
    /// For each process of a worker, how many of its events this client was told, or the
    /// main process had read before it listened.
    known: BTreeMap<u32, usize>,
    /// How many events of each worker the main process may have read before.
    may_miss: BTreeMap<u32, usize>,
    /// The places of the fates of workers that the main process learnt in the turn in which
    /// this client began to listen, before it did: it may be told of them.
    missed: Range<usize>,
    /// The places of those that it was told.
    fates: BTreeSet<usize>,
}

/// A worker that died, or that the main process launched, without an order.
#[derive(Debug)]
pub struct Fate {
    pub kind: EventKind,
    pub worker: WorkerId,
    /// Whether the main process tells of it. `None` when a client had the worker replaced:
    /// it may have died before the main process told it to leave.
    pub is_told: Option<bool>,
}

impl Subscriber {
    pub fn new<'a>(
        workers: impl Iterator<Item = (&'a u32, &'a Worker)>,
        missed: Range<usize>,
    ) -> Self {
        let mut subscriber = Subscriber {
            missed,
            ..Subscriber::default()
        };
        for (process, worker) in workers {
            subscriber.known.insert(*process, worker.events_read);
            subscriber.may_miss.insert(*process, worker.events.len());
        }
        subscriber
    }

    /// The main process wrote `line` on the trail. `is_own` says that this client asked to
    /// listen there.
    pub fn follows(&mut self, line: &Value, is_own: bool) {
        self.listens |= is_own;
        if self.listens {
            self.due.extend(event_of(line));
        }
    }

    /// The client is told of the event that `response` holds. `told` gives the process of a
    /// worker and the events that it told, and `fates` holds what became of them.
    pub fn hears<'a>(
        &mut self,
        response: Response,
        told: impl Fn(WorkerId) -> (u32, &'a [Event]),
        fates: &[Fate],
    ) {
        let content = response.content.and_then(|content| content.content_type);
        let Some(ContentType::Event(event)) = content else {
            panic!("a client that listens is told of something else than an event");
        };
        if response.message != "main" {
            let worker = response.message.parse().expect("the id of a worker");
            let (process, events) = told(worker);
            self.hears_from(process, events, &event);
            return;
        }
        if let Some(worker) = event.worker_id {
            sometimes!(true, HEARD_OF_WORKER);
            let mut known = fates.iter().enumerate().skip(self.missed.start);
            let told = known.find(|(_, fate)| fate.kind == event.kind() && fate.worker == worker);
            let Some((place, fate)) = told else {
                panic!("a client is told of {event:?}, which is false");
            };
            assert_ne!(fate.is_told, Some(false), "a client is told of {fate:?}");
            assert!(
                self.fates.insert(place),
                "a client is told twice of {event:?}"
            );
            return;
        }
        let told = Event {
            address: None,
            ..event
        };
        assert_eq!(Some(told), self.due.pop_front(), "the event of the trail");
    }

    /// The client is told of this `event`, one of those that the worker `process` told.
    fn hears_from(&mut self, process: u32, events: &[Event], event: &Event) {
        let number = event.cluster_id.as_ref().and_then(|id| id.parse().ok());
        let number: usize = number.expect("the number of the event");
        assert_eq!(Some(event), events.get(number), "process {process} said it");
        let known = self.known.insert(process, number + 1).unwrap_or_default();
        let missed = self.may_miss.remove(&process).unwrap_or_default();
        assert!(
            (known..=missed.max(known)).contains(&number),
            "a client is told of the event {number} of process {process}, and knows {known}"
        );
    }

    /// The main process sleeps, or ends: it told this client all that it had to, about what
    /// it read of the `workers` that run, and the `fates` of all.
    pub fn check<'a>(&self, workers: impl Iterator<Item = (&'a u32, &'a Worker)>, fates: &[Fate]) {
        assert!(self.due.is_empty(), "a client is not told {:?}", self.due);
        for (process, worker) in workers.filter(|(_, worker)| worker.is_running()) {
            let known = self.known.get(process).copied().unwrap_or_default();
            let missed = self.may_miss.get(process).copied().unwrap_or_default();
            assert!(
                known.max(missed) >= worker.events_read,
                "a client is told {known} events of worker {}, out of {}",
                worker.id,
                worker.events_read
            );
        }
        for (place, fate) in fates.iter().enumerate().skip(self.missed.end) {
            let is_told = self.fates.contains(&place);
            assert!(
                is_told || fate.is_told != Some(true),
                "a client is not told of {fate:?}"
            );
        }
    }
}
