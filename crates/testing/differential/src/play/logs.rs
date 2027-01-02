//! What the access log and the counters of a worker have to say of a run.

use std::{collections::BTreeMap, net::SocketAddr};

use moonpool_core::LocalProviders;
use rusty_ulid::Ulid;
use sozu_command_lib::proto::command::{ProtobufAccessLog, SocketAddress, protobuf_endpoint};
use sozu_lib::metrics::names;
use sozu_sim::peer::Head;

use super::{Places, World};
use crate::{Conversation, Counters, Record, Scenario, scenario::Traffic};

/// The field where a request and its answer have the id that the worker gave them.
const ID: &str = "sozu-id";

/// The gauges that are 0 once nobody is left.
const LEFT_OF_NOBODY: [&str; 4] = [
    names::http::ACTIVE_REQUESTS,
    names::websocket::ACTIVE_REQUESTS,
    names::server::DRAIN_TCP_SESSIONS,
    names::server::DRAIN_WEBSOCKET_SESSIONS,
];

impl<P: LocalProviders> World<P> {
    /// Hear the id of a request, or of its answer: they have the same, also when the request is
    /// sent again.
    pub(super) fn hear_the_id(&self, who: &str, request: (usize, usize), head: &Head) {
        let Some((_, id)) = head.fields.iter().find(|(name, _)| name == ID) else {
            return self.fail(who, "no id");
        };
        let mut ids = self.ids.borrow_mut();
        let first = ids.entry(request).or_insert_with(|| id.clone()).clone();
        drop(ids);
        if first != *id {
            self.fail(who, format!("{first} has the id {id} now"));
        }
    }

    /// Add what the worker logged of its requests to `record`, and what is wrong with it.
    pub fn judge(
        &self,
        mut record: Record,
        logs: &[ProtobufAccessLog],
        scenario: &Scenario,
    ) -> Record {
        let has_http2 = scenario.traffic.has_http2();
        let lines = logs
            .iter()
            .map(|log| self.plain(&line(log, has_http2, &self.places)));
        record.logs = lines.collect();
        // Sessions end in any order.
        record.logs.sort();
        // Two workers that are wrong in the same way agree with each other.
        let wrong = match &scenario.traffic {
            Traffic::Http(_) | Traffic::Http2(_) => self.miscounted(logs),
            Traffic::Written(conversation) => unexpected(conversation, &record),
            Traffic::Tcp(..) | Traffic::Changed(_) | Traffic::Flows(_) | Traffic::Losses(_) => {
                Vec::new()
            }
        };
        record.failures.extend(wrong);
        let nobody = LEFT_OF_NOBODY.map(|name| (name, 0));
        record.failures.extend(miscounts(&record.counters, &nobody));
        record
    }

    /// The requests that do not have one line, with the id that everybody heard.
    fn miscounted(&self, logs: &[ProtobufAccessLog]) -> Vec<String> {
        let ids = self.ids.borrow();
        let mut lines: BTreeMap<_, _> = ids
            .iter()
            .map(|(its, id)| (path(its), (Some(id), Vec::new())))
            .collect();
        // The tunnel behind an answer has a line of its own.
        for log in logs.iter().filter(|log| is_a_request(log)) {
            let id = Ulid::from(log.request_id).to_string();
            let path = match &log.endpoint.inner {
                Some(protobuf_endpoint::Inner::Http(http)) => http.path.clone(),
                _ => None,
            };
            // A request of which the worker never got the whole head has no path.
            let heard = || ids.iter().find(|(_, its)| **its == id);
            let path = path.or_else(|| heard().map(|(its, _)| self::path(its)));
            if let Some(path) = path {
                lines.entry(path).or_default().1.push(id);
            }
        }
        let is_right = |heard: Option<&String>, logged: &[String]| match logged {
            [id] => heard.is_none_or(|heard| heard == id),
            _ => false,
        };
        let wrong = lines
            .iter()
            .filter(|(_, (heard, logged))| !is_right(*heard, logged));
        wrong
            .map(|(path, (heard, logged))| {
                format!("the access log has {path} as {logged:?}, not as {heard:?}")
            })
            .collect()
    }
}

fn path((client, n): &(usize, usize)) -> String {
    format!("/{client}/{n}")
}

/// What `conversation` expects of the access log and of the counters, and that `record` lacks.
fn unexpected(conversation: &Conversation, record: &Record) -> Vec<String> {
    let mut wrong = Vec::new();
    if let Some(expected) = &conversation.logs {
        let mut left = record.logs.clone();
        for part in expected {
            match left.iter().position(|line| line.contains(part)) {
                Some(at) => drop(left.remove(at)),
                None => wrong.push(format!("no line of the access log has {part:?}")),
            }
        }
        wrong.extend(
            left.iter()
                .map(|line| format!("nobody expects {line:?} in the access log")),
        );
    }
    wrong.extend(miscounts(&record.counters, &conversation.counts));
    wrong
}

/// Which of `counters` are not as `expected`.
fn miscounts(counters: &Counters, expected: &[(&str, i64)]) -> Vec<String> {
    let count = |name: &str| counters.get(name).copied().unwrap_or_default();
    let wrong = expected
        .iter()
        .filter(|(name, expected)| count(name) != *expected);
    wrong
        .map(|(name, expected)| format!("{name} is {}, not {expected}", count(name)))
        .collect()
}

fn is_a_request(log: &ProtobufAccessLog) -> bool {
    log.protocol.starts_with("http")
}

fn line(log: &ProtobufAccessLog, has_http2: bool, places: &Places) -> String {
    let or_dash = |text: &Option<String>| text.clone().unwrap_or_else(|| "-".to_owned());
    let address = |address: &Option<SocketAddress>| match address {
        Some(address) => {
            let its = SocketAddr::from(*address);
            let site = places.sites.backends.iter().position(|site| *site == its);
            match site {
                Some(number) => format!("BACKEND {number}"),
                None if its == places.backend => "BACKEND".to_owned(),
                None if its == places.nobody => "NOBODY".to_owned(),
                None => its.to_string(),
            }
        }
        None => "-".to_owned(),
    };
    let endpoint = match &log.endpoint.inner {
        Some(protobuf_endpoint::Inner::Http(http)) => {
            let status = http.status.map(|status| status.to_string());
            let words = [
                &http.method,
                &http.authority,
                &http.path,
                &status,
                &http.reason,
            ];
            words.map(or_dash).join(" ")
        }
        Some(protobuf_endpoint::Inner::Tcp(_)) => "TCP".to_owned(),
        None => "nothing".to_owned(),
    };
    let tls = [
        &log.tls_version,
        &log.tls_cipher,
        &log.tls_sni,
        &log.tls_alpn,
    ];
    let mut line = format!(
        "{} from {} to {} ({}/{}): {endpoint}",
        log.protocol,
        address(&log.session_address),
        address(&log.backend_address),
        or_dash(&log.cluster_id),
        or_dash(&log.backend_id),
    );
    // What a worker reads counts for the request that it serves then, though the next one may
    // have come with it, and the frames of a connection of HTTP/2 for one of its streams. How
    // much of a cut answer left depends on its client, and a page of 400 says what the parser
    // had read when it gave up. The counters have all of these bytes.
    let ends_well = |message: &String| {
        ["::Complete", "::Upgrade"]
            .iter()
            .any(|its| message.ends_with(its))
    };
    let is_refused = matches!(
        &log.endpoint.inner,
        Some(protobuf_endpoint::Inner::Http(http)) if http.status == Some(400)
    );
    let is_whole = !has_http2 && !is_refused && log.message.as_ref().is_some_and(ends_well);
    if !is_a_request(log) {
        line += &format!("; {} in", log.bytes_in);
    }
    if !is_a_request(log) || is_whole {
        line += &format!("; {} out", log.bytes_out);
    }
    if tls.iter().any(|its| its.is_some()) {
        line += &format!("; {}", tls.map(or_dash).join(" "));
    }
    let more = [
        ("request id", &log.x_request_id),
        ("agent", &log.user_agent),
        ("forwarded for", &log.xff_chain),
        ("because", &log.message),
    ];
    for (name, value) in more {
        if let Some(value) = value {
            line += &format!("; {name} {value}");
        }
    }
    for (name, value) in &log.tags {
        line += &format!("; {name}={value}");
    }
    if log.response_time.is_some() {
        line += "; with a response time";
    }
    line
}
