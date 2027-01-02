//! The audit trail of the main process: what each client asked for, and how it ended.
//! What the first line on an order says of its object is not checked: the last one has
//! to repeat it.

use std::{collections::BTreeMap, fs::File, io::Read as _};

use serde_json::{Value, json};
use sozu_command_lib::proto::command::{
    MetricDetailTransition, ResponseStatus, request::RequestType,
};

use crate::{
    events::SUBSCRIBED,
    files::read_records,
    history::{Kind, Order},
    machine::Machine,
    world::Waiting,
};

/// The file of the trail. Each main process writes behind the one before.
pub const TRAIL: &str = "audit.jsonl";
/// The verb of the lines that no client is behind: a worker collects other metrics than
/// before.
const OF_WORKER: &str = "metric_detail_changed_worker_local";
/// What two lines on the same order do not share.
const OF_ITS_OWN: [&str; 3] = ["ts", "request_ulid", "boot_generation"];

/// A line that the main process owes.
struct Due {
    /// What it says, among other things. It does not have what is null here.
    line: Value,
    /// The order that begins with it, by its place in `History::orders`.
    order: Option<usize>,
    /// Nothing is owed if the main process turned the order away.
    is_optional: bool,
}

/// What the main process wrote, and the lines that it owes.
pub struct Trail {
    file: File,
    /// The client that the main process numbers 0.
    first_client: usize,
    /// The session of each client, by this number.
    sessions: BTreeMap<u64, Value>,
    /// The orders of clients that are under way, by their place in `History::orders`:
    /// what the trail said of each when it began.
    orders: BTreeMap<usize, Value>,
    due: Vec<Due>,
}

/// The verb of `request`, unless it is a question.
fn verb_of(request: &RequestType) -> Option<&'static str> {
    Some(match request {
        RequestType::Status(_)
        | RequestType::QueryClustersHashes(_)
        | RequestType::QueryMetrics(_) => return None,
        RequestType::AddCluster(_) | RequestType::AddClusterWithRequestLatency(_) => {
            "cluster_added"
        }
        RequestType::RemoveCluster(_) => "cluster_removed",
        RequestType::AddBackend(_) => "backend_added",
        RequestType::RemoveBackend(_) => "backend_removed",
        RequestType::AddHttpFrontend(_) => "http_frontend_added",
        RequestType::RemoveHttpFrontend(_) => "http_frontend_removed",
        RequestType::ReplaceHttpFrontend(_) => "http_frontend_replaced",
        RequestType::AddHttpsFrontend(_) => "https_frontend_added",
        RequestType::RemoveHttpsFrontend(_) => "https_frontend_removed",
        RequestType::ReplaceHttpsFrontend(_) => "https_frontend_replaced",
        RequestType::AddCertificate(_) => "certificate_added",
        RequestType::RemoveCertificate(_) => "certificate_removed",
        RequestType::ReplaceCertificate(_) => "certificate_replaced",
        RequestType::AddTcpFrontend(_) => "tcp_frontend_added",
        RequestType::RemoveTcpFrontend(_) => "tcp_frontend_removed",
        RequestType::AddUdpFrontend(_) => "udp_frontend_added",
        RequestType::RemoveUdpFrontend(_) => "udp_frontend_removed",
        RequestType::AddHttpListener(_) => "http_listener_added",
        RequestType::AddHttpsListener(_) => "https_listener_added",
        RequestType::AddTcpListener(_) => "tcp_listener_added",
        RequestType::AddUdpListener(_) => "udp_listener_added",
        RequestType::RemoveListener(_) => "listener_removed",
        RequestType::ActivateListener(_) => "listener_activated",
        RequestType::DeactivateListener(_) => "listener_deactivated",
        RequestType::UpdateHttpListener(_) => "http_listener_updated",
        RequestType::UpdateHttpsListener(_) => "https_listener_updated",
        RequestType::UpdateTcpListener(_) => "tcp_listener_updated",
        RequestType::UpdateUdpListener(_) => "udp_listener_updated",
        RequestType::SetMetricDetail(_) => "metric_detail_changed",
        RequestType::SaveState(_) => "state_saved",
        RequestType::LoadState(_) => "state_loaded",
        RequestType::ReloadConfiguration(_) => "configuration_reloaded",
        RequestType::UpgradeWorker(_) => "worker_upgraded",
        RequestType::UpgradeMain(_) => "main_upgraded",
        RequestType::SoftStop(_) | RequestType::HardStop(_) => "sozu_stop_requested",
        RequestType::SubscribeEvents(_) => SUBSCRIBED,
        _ => unreachable!("no client sends {request:?}"),
    })
}

/// Whether `line` says all that `expected` does.
fn says(line: &Value, expected: &Value) -> bool {
    match expected {
        Value::Object(fields) => fields.iter().all(|(name, value)| says(&line[name], value)),
        _ => line == expected,
    }
}

/// Whether `line` is about this `change` of the metrics that a worker collects.
pub fn tells(line: &Value, change: &MetricDetailTransition) -> bool {
    let expected = json!({
        "previous_effective": format!("{:?}", change.previous_effective()),
        "effective": format!("{:?}", change.effective()),
        "transition_kind": change.transition_kind,
        "lease_id": change.client_id,
        "result": "ok",
    });
    says(line, &expected)
}

/// Have `line` say that all went well, or the `error`.
fn set_result(line: &mut Value, error: Option<&str>) {
    line["result"] = if error.is_none() { "ok" } else { "err" }.into();
    line["extras"]["error_code"] = error.into();
}

impl Trail {
    pub fn new(machine: &Machine) -> Trail {
        Trail {
            file: File::open(machine.path(TRAIL)).expect("the audit trail"),
            first_client: 0,
            sessions: BTreeMap::new(),
            orders: BTreeMap::new(),
            due: Vec::new(),
        }
    }

    /// The system started another main process, whose first client is `first_client`.
    pub fn restart(&mut self, first_client: usize) {
        assert!(self.orders.is_empty(), "without an end: {:?}", self.orders);
        self.first_client = first_client;
        self.sessions.clear();
    }

    /// The main process read the `request` of `client`, who now waits for `waiting`.
    pub fn begins(&mut self, client: usize, request: &RequestType, waiting: &Waiting) {
        let Some(verb) = verb_of(request) else {
            return;
        };
        let mut line = json!({ "client_id": client - self.first_client, "verb": verb });
        let order = match waiting {
            Waiting::TurnedAway => return,
            Waiting::Order(order) => Some(*order),
            _ => None,
        };
        let error = match (request, waiting) {
            (RequestType::SaveState(path), _) => {
                let (saved, _) = read_records(path).expect("a saved state");
                line["target"] = format!("file:{path} messages:{}", saved.len()).into();
                None
            }
            (RequestType::LoadState(path), _) => {
                line["target"] = format!("file:{path}").into();
                if let Some(order) = order {
                    // It has one line only, once it is over.
                    self.orders.insert(order, line);
                    return;
                }
                Some("io_error")
            }
            (RequestType::ReloadConfiguration(_), Waiting::Known(_)) => Some("invalid_input"),
            (_, Waiting::Known(ResponseStatus::Failure)) => Some("dispatch_error"),
            _ => None,
        };
        set_result(&mut line, error);
        line["extras"]["fanout"] = Value::Null;
        self.due.push(Due {
            line,
            order,
            is_optional: matches!(waiting, Waiting::Upgrade(upgrade) if upgrade.may_be_refused),
        });
    }

    /// The order at the place `index` is over. If a client sent it, the last line is the
    /// first one again, with what became of the order.
    pub fn ends(&mut self, index: usize, order: &Order) {
        let Some(mut line) = self.orders.remove(&index) else {
            return;
        };
        let tally = order.tally.expect("an order that is over");
        let (status, error) = match tally {
            _ if !tally.is_complete => ("timeout", Some("worker_timeout")),
            _ if tally.errors > 0 => ("partial", Some("worker_failure")),
            _ if tally.asked == 0 => ("local_only", None),
            _ => ("ok", None),
        };
        set_result(&mut line, error);
        let counts = match order.kind {
            Kind::SavedState => format!(
                " ok:{} errors:{} reverted:{}",
                tally.ok, tally.errors, tally.undone
            ),
            Kind::Configuration => format!(" reverted:{}", tally.undone),
            _ => String::new(),
        };
        let target = line["target"].as_str().expect("what the order is about");
        line["target"] = format!("{target}{counts}").into();
        if !matches!(order.kind, Kind::SavedState) {
            let elapsed = (tally.at - order.since).as_millis();
            line["extras"]["elapsed_ms"] = u64::try_from(elapsed).expect("a short time").into();
            line["extras"]["fanout"] = json!({
                "status": status,
                "workers_ok": tally.ok,
                "workers_err": tally.errors,
                "workers_expected": tally.asked,
            });
        }
        self.due.push(Due {
            line,
            order: None,
            is_optional: false,
        });
    }

    /// The main process wrote the lines that it owed, in this order, and no other one but on
    /// what the workers told it. Returns them, then these.
    pub fn check(&mut self) -> (Vec<Value>, Vec<Value>) {
        let mut text = String::new();
        self.file.read_to_string(&mut text).expect("the new lines");
        let lines = text.lines().map(serde_json::from_str::<Value>);
        let lines = lines.map(|line| line.expect("an object"));
        let (of_workers, lines): (Vec<_>, Vec<_>) =
            lines.partition(|line| line["verb"] == OF_WORKER);
        let mut lines = lines.into_iter().peekable();
        let mut written = Vec::new();
        for due in self.due.drain(..) {
            let expected = &due.line;
            let is_there = lines.peek().is_some_and(|line| says(line, expected));
            if due.is_optional && !is_there {
                continue;
            }
            let Some(mut line) = lines.next() else {
                panic!("the trail does not say {expected}");
            };
            assert!(is_there, "the trail says {line}, and not {expected}");
            let client = line["client_id"].as_u64().expect("a number");
            let session = &line["session_ulid"];
            let known = self.sessions.entry(client).or_insert(session.to_owned());
            assert_eq!(known, session, "the session of client {client}");
            written.push(line.to_owned());
            if let Some(order) = due.order {
                let fields = line.as_object_mut().expect("an object");
                fields.retain(|name, _| !OF_ITS_OWN.contains(&name.as_str()));
                self.orders.insert(order, line);
            }
        }
        if let Some(line) = lines.next() {
            panic!("the trail says {line} for nothing");
        }
        (written, of_workers)
    }

    /// Whether `line` is about the order of `client`.
    pub fn is_of(&self, line: &Value, client: usize) -> bool {
        line["client_id"] == client - self.first_client
    }
}
