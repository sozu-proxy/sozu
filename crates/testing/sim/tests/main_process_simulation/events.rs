//! What the main process tells a client that listens to its events, as `sozu events` does:
//! the lines of the audit trail that have one, the workers that die or start without an
//! order, and what the workers say of their backends. The last ones are also for whoever
//! reads the socket of the events (`events_socket`), who asks for nothing.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Range,
};

use mio::net::UnixStream;
use moonpool_walk::sometimes;
use serde_json::Value;
use sozu::command::server::WorkerId;
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        BackendEvent, Event, EventKind, Request, Response, response_content::ContentType,
    },
};

use crate::{
    HEARD_OF_WORKER,
    worker::{Worker, read_all},
};

/// The verb of the line that a client gets when it begins to listen.
pub const SUBSCRIBED: &str = "events_subscribed";

/// The event of this line of the trail, if it has one.
fn event_of(line: &Value) -> Option<Event> {
    let kind = match line["verb"].as_str().expect("a verb") {
        // The workers tell of the backends.
        "backend_added" | "backend_removed" => return None,
        "cluster_added" => EventKind::ClusterAdded,
        "cluster_removed" => EventKind::ClusterRemoved,
        "http_frontend_added"
        | "https_frontend_added"
        | "tcp_frontend_added"
        | "udp_frontend_added" => EventKind::FrontendAdded,
        "http_frontend_removed"
        | "https_frontend_removed"
        | "tcp_frontend_removed"
        | "udp_frontend_removed" => EventKind::FrontendRemoved,
        "http_frontend_replaced" | "https_frontend_replaced" => EventKind::FrontendReplaced,
        "certificate_added" => EventKind::CertificateAdded,
        "certificate_removed" => EventKind::CertificateRemoved,
        "certificate_replaced" => EventKind::CertificateReplaced,
        "http_listener_added"
        | "https_listener_added"
        | "tcp_listener_added"
        | "udp_listener_added" => EventKind::ListenerAdded,
        "http_listener_updated"
        | "https_listener_updated"
        | "tcp_listener_updated"
        | "udp_listener_updated" => EventKind::ListenerUpdated,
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

/// The numbers of the events that somebody read on their socket. Each comes with the process
/// of the worker that told it, and says which one of its events it is.
#[derive(Debug, Default)]
pub struct Numbers {
    pub told: BTreeMap<u64, (u32, usize)>,
    /// When the count began, as the first event said. Until the main process stops, they all
    /// say the same.
    counted_since: Option<u64>,
}

/// Whether the socket of the events tells of this `event`.
fn is_of_server(event: &Event) -> bool {
    matches!(
        event.kind(),
        EventKind::BackendDown
            | EventKind::BackendUp
            | EventKind::HealthCheckHealthy
            | EventKind::HealthCheckUnhealthy
            | EventKind::NoAvailableBackends
            | EventKind::ClusterRecovered
    )
}

/// What the main process made of somebody who came.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Door {
    /// It has yet to look.
    Unseen,
    TurnedAway,
    /// It accepted it in this turn.
    JustIn,
    In,
}

/// What the main process has yet to see of who reads the socket of the events.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unseen {
    Comes,
    /// It finds this out as well when it writes to that reader, and so it `may_be_known` once a
    /// wait was cut short, which reports nothing.
    Leaves {
        may_be_known: bool,
    },
}

/// Somebody who reads the socket of the events.
pub struct Reader {
    channel: Channel<Request, Response>,
    door: Door,
    /// For each process of a worker, the first one of its events that it was not told.
    next: BTreeMap<u32, usize>,
    /// How many events of each one the main process may have read before it accepted it.
    may_miss: BTreeMap<u32, usize>,
    /// The number of the last event that it was told.
    last: Option<u64>,
}

impl Reader {
    /// Somebody comes to the socket at `path`, between two turns of the main process.
    pub fn new<'a>(path: &str, workers: impl Iterator<Item = (&'a u32, &'a Worker)>) -> Reader {
        let stream = UnixStream::connect(path).expect("the socket of the events");
        let next = workers.map(|(process, worker)| (*process, worker.events_read));
        Reader {
            channel: Channel::new(stream, 4_096, 1 << 20),
            door: Door::Unseen,
            next: next.collect(),
            may_miss: BTreeMap::new(),
            last: None,
        }
    }

    /// Whether the main process has yet to look at it.
    pub fn waits(&self) -> bool {
        self.door == Door::Unseen
    }

    /// The main process looks at who came, and turns it away if it has too many.
    pub fn is_seen(&mut self, has_too_many: bool) {
        assert!(self.waits(), "it is seen once");
        self.door = if has_too_many {
            Door::TurnedAway
        } else {
            Door::JustIn
        };
    }

    /// The main process ended a turn, and it may be its end too (`has_ended`). `told` gives
    /// the process of a worker and the events that it told. Returns whether this reader
    /// stays.
    pub fn hears<'a>(
        &mut self,
        workers: impl Iterator<Item = (&'a u32, &'a Worker)>,
        told: impl Fn(WorkerId) -> (u32, &'a [Event]),
        numbers: &mut Numbers,
        has_ended: bool,
    ) -> bool {
        if self.door == Door::JustIn {
            self.door = Door::In;
            let read = workers.map(|(process, worker)| (*process, worker.events_read));
            self.may_miss = read.collect();
        }
        for response in read_all(&mut self.channel) {
            let content = response.content.and_then(|content| content.content_type);
            let Some(ContentType::BackendEvent(event)) = content else {
                panic!("the socket of the events tells of something else");
            };
            assert_eq!(self.door, Door::In, "it is told of {event:?}");
            let (process, events) = told(event.worker_id);
            let number = self.hears_from(process, events, &event);
            let is_next = self.last.is_none_or(|last| event.sequence == last + 1);
            assert!(is_next, "{event:?} comes after the number {:?}", self.last);
            self.last = Some(event.sequence);
            let its = (process, number);
            let same = numbers.told.insert(event.sequence, its).unwrap_or(its);
            assert_eq!(same, its, "two events have the number {}", event.sequence);
            let since = event.counted_since.expect("when the count began");
            let first = *numbers.counted_since.get_or_insert(since);
            assert_eq!(since, first, "{event:?} is of another count");
        }
        // The next main process knows nothing of the readers of this one.
        let is_over = self.door == Door::TurnedAway || (self.door == Door::In && has_ended);
        let is_out = self.channel.readiness.is_hup();
        assert_eq!(is_out, is_over, "whether the link of a reader is closed");
        !is_over
    }

    /// It is told of this `event`, one of those that the worker `process` told. Returns which
    /// one.
    fn hears_from(&mut self, process: u32, events: &[Event], event: &BackendEvent) -> usize {
        let number = event.cluster_id.as_ref().and_then(|id| id.parse().ok());
        let number: usize = number.expect("the number of the event");
        let said = Event {
            kind: event.kind,
            cluster_id: event.cluster_id.to_owned(),
            backend_id: event.backend_id.to_owned(),
            address: event.address,
            ..Event::default()
        };
        assert_eq!(Some(&said), events.get(number), "process {process} said it");
        assert!(
            is_of_server(&said),
            "the socket of the events tells of {said:?}"
        );
        let next = self.next.insert(process, number + 1).unwrap_or_default();
        let missed = self.may_miss.remove(&process).unwrap_or_default();
        let from = next.max(missed.min(number));
        assert!(
            from <= number && !events[from..number].iter().any(is_of_server),
            "a reader is told of the event {number} of process {process}, and knows {next}"
        );
        number
    }

    /// The main process sleeps: it told this reader all that it read of the `workers`. The
    /// last number is how many events of servers they told since it started, whether somebody
    /// read them or not.
    pub fn check<'a>(&self, workers: impl Iterator<Item = (&'a u32, &'a Worker)>) {
        assert_eq!(self.door, Door::In, "nobody opens to it");
        let mut of_servers = 0;
        for (process, worker) in workers {
            let read = &worker.events[..worker.events_read];
            of_servers += read.iter().filter(|event| is_of_server(event)).count();
            let next = self.next.get(process).copied().unwrap_or_default();
            let missed = self.may_miss.get(process).copied().unwrap_or_default();
            let from = next.max(missed).min(worker.events_read);
            let due = &worker.events[from..worker.events_read];
            assert!(
                !due.iter().any(is_of_server),
                "a reader is not told of worker {}: {due:?}",
                worker.id
            );
        }
        if let Some(last) = self.last {
            assert_eq!(last, of_servers as u64, "the number of the last event");
        }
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
