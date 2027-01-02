//! What the seeds draw, watched without a worker.

use std::net::SocketAddr;

use sozu_command_lib::proto::command::request::RequestType;

use super::*;
use crate::{orders::request, play::Sites, scenario::Timeouts};

impl Act {
    /// The client that a backend serves, one of those that may, and what opened the
    /// connection that it comes over, if it is not this request.
    fn is_served(&self) -> Option<(usize, usize, Option<Exchange>)> {
        let (client, gets) = match self {
            Act::Calls(client, .., gets)
            | Act::Asks { client, gets, .. }
            | Act::AsksTheRest { client, gets }
            | Act::Streams { client, gets, .. }
            | Act::ComesIn { client, gets } => (client, gets),
            _ => return None,
        };
        match gets {
            Gets::From(them) => {
                let (backend, opened_by) = them.first_key_value()?;
                Some((*client, *backend, opened_by.first().copied()))
            }
            _ => None,
        }
    }

    /// The name of a kind of act.
    pub fn kind(&self) -> String {
        let words = |text: String| -> String {
            let end = text.find(|c: char| !c.is_ascii_alphabetic());
            text[..end.unwrap_or(text.len())].to_owned()
        };
        match self {
            Act::Orders(order, says) => {
                format!(
                    "{} {}",
                    words(format!("{order:?}")),
                    words(format!("{says:?}"))
                )
            }
            Act::Learns { verdicts, .. } => {
                let that = match verdicts.first() {
                    _ if verdicts.len() > 1 => "several are not as they were",
                    Some(Verdict { is_up: true, .. }) => "one is back",
                    _ => "one is out",
                };
                format!("Learns that {that}")
            }
            Act::Insists(order) => format!("Insists {}", words(format!("{order:?}"))),
            Act::Calls(.., gets)
            | Act::Asks { gets, .. }
            | Act::AsksTheRest { gets, .. }
            | Act::ComesIn { gets, .. } => {
                let gets = match gets {
                    Gets::Page(status) => format!("Page{status}"),
                    Gets::From(them) if them.values().all(|its| !its.is_empty()) => {
                        "Again".to_owned()
                    }
                    Gets::From(_) => "From".to_owned(),
                    Gets::Close => "Close".to_owned(),
                };
                format!("{} {gets}", words(format!("{self:?}")))
            }
            _ => words(format!("{self:?}")),
        }
    }
}

/// What a run does, without a worker: whoever may serve a client does.
fn acts(seed: u64, changes: &Changes) -> Vec<Act> {
    let (_, mut model, mut rng) = changes.begin(seed);
    let mut acts = Vec::new();
    let mut plays = |model: &mut Model, act: Act| {
        if let Some((client, backend, opened_by)) = act.is_served() {
            let its = opened_by.unwrap_or((client, acts.len()));
            model.is_served_by(client, backend, its);
        }
        acts.push(act);
    };
    for _ in 0..changes.acts {
        let act = model.draw(&mut rng);
        plays(&mut model, act);
    }
    let mut last = model.rest();
    last.extend(model.end(changes.finale));
    loop {
        for act in last {
            plays(&mut model, act);
        }
        match model.serves_a_last_one(&mut rng) {
            Some(acts) => last = acts,
            None => break,
        }
    }
    acts
}

type Draw = fn(&mut Rng) -> Changes;

/// The same, of the runs that `draw` draws.
fn drawn(seeds: u64, draw: Draw) -> impl Iterator<Item = Act> {
    (0..seeds).flat_map(move |seed| acts(seed, &draw(&mut Rng::new(seed))))
}

/// What is rare, or takes several acts to come to.
const RARE: [&str; 33] = [
    "Activate MainRefuses",
    "AddLine WorkerRefuses",
    "AddRule WorkerRefuses",
    "Asks Again",
    "Asks Page429",
    "Asks Page503",
    "AsksTheRest Again",
    "AsksTheRest Page429",
    "AsksTheRest Page503",
    "CloseSessions Closed",
    "ComesIn Close",
    "ComesIn From",
    "ComesIn Page404",
    "ComesIn Page503",
    "Deactivate WorkerRefuses",
    "GetsTheRest",
    "Insists Activate",
    "Insists AddBackend",
    "Insists AddLine",
    "Insists AddListener",
    "Insists AddRule",
    "Insists Deactivate",
    "Insists MoveRule",
    "Insists Patch",
    "Insists RemoveBackend",
    "Insists RemoveCluster",
    "Insists RemoveLine",
    "Insists RemoveListener",
    "Insists RemoveRule",
    "IsRefused",
    "IsShutOut",
    "Loses",
    "WaitsOutside",
];

/// The same, once health checks say who is well.
const RARE_WITH_CHECKS: [&str; 9] = [
    "Asks Again",
    "Asks Page503",
    "Calls Close",
    "Learns that one is back",
    "Learns that one is out",
    "Learns that several are not as they were",
    "RemoveCheck Yes",
    "Rests",
    "SetCheck MainRefuses",
];

/// To SEE THIS RED: have `Model::draw_arrival` give `None` when the worker is shut, or
/// `Model::draw_turn` never go back on a turn.
#[test]
fn the_seeds_draw_what_is_rare() {
    let runs = [
        (2_000, Changes::draw as Draw, &RARE[..]),
        (500, Changes::draw_with_checks, &RARE_WITH_CHECKS[..]),
    ];
    for (seeds, draw, rare) in runs {
        let drawn: BTreeSet<String> = drawn(seeds, draw).map(|act| act.kind()).collect();
        let missing: Vec<_> = rare.iter().filter(|kind| !drawn.contains(**kind)).collect();
        assert!(missing.is_empty(), "{missing:?} never come among {drawn:?}");
    }
}

/// A worker that was told to stop serves who was about to ask for the first time.
#[test]
fn some_ask_for_the_first_time_behind_the_stop() {
    let asks_behind_it = |seed: &u64| {
        let acts = acts(*seed, &Changes::draw(&mut Rng::new(*seed)));
        let mut behind = acts
            .iter()
            .skip_while(|act| !matches!(act, Act::Stops { .. }));
        behind.any(|act| matches!(act, Act::Asks { .. } | Act::AsksTheRest { .. }))
    };
    let count = (0..1000).filter(asks_behind_it).count();
    assert!(count > 20, "{count} of 1000 seeds");
}

/// So are those who had an answer before, unless their listener gives them no time. The two
/// have rules of their own, and each has enough seeds.
#[test]
fn some_ask_again_behind_the_stop() {
    let asks_behind_it = |seed: &u64, before: bool| {
        let acts = acts(*seed, &Changes::draw(&mut Rng::new(*seed)));
        let stop = acts.iter().position(|act| matches!(act, Act::Stops { .. }));
        let (before_it, behind_it) = acts.split_at(stop.unwrap_or(acts.len()));
        let who_asks = |act: &Act| match act {
            Act::Asks { client, .. }
            | Act::AsksTheRest { client, .. }
            | Act::Streams { client, .. }
            | Act::ComesIn { client, .. } => Some(*client),
            _ => None,
        };
        let known: BTreeSet<_> = before_it.iter().filter_map(who_asks).collect();
        let mut behind = behind_it.iter().filter_map(who_asks);
        behind.any(|client| known.contains(&client) == before)
    };
    for before in [false, true] {
        let count = (0..1000).filter(|seed| asks_behind_it(seed, before));
        let count = count.count();
        assert!(count > 20, "{count} of 1000 seeds, before: {before}");
    }
}

/// Why these seeds never give `order` to a worker. An order that is new has to be in one
/// of these arms.
fn left_out(order: &RequestType) -> Option<&'static str> {
    use RequestType::*;
    match order {
        AddCluster(_)
        | RemoveCluster(_)
        | AddHttpFrontend(_)
        | RemoveHttpFrontend(_)
        | ReplaceHttpFrontend(_)
        | AddTcpFrontend(_)
        | RemoveTcpFrontend(_)
        | AddBackend(_)
        | RemoveBackend(_)
        | AddHttpListener(_)
        | AddTcpListener(_)
        | UpdateHttpListener(_)
        | UpdateTcpListener(_)
        | RemoveListener(_)
        | ActivateListener(_)
        | DeactivateListener(_)
        | SetMaxConnectionsPerIp(_)
        | QueryMaxConnectionsPerIp(_)
        | SetMaxConnectionsPerSubnet(_)
        | QueryMaxConnectionsPerSubnet(_)
        | SetMaxConnectionAttempts(_)
        | SetHealthCheck(_)
        | RemoveHealthCheck(_)
        | CloseSessions(_) => None,
        SoftStop(_) | HardStop(_) | Status(_) | QueryClustersHashes(_) | QueryMetrics(_) => {
            Some("the player gives it itself (`play/changes.rs`)")
        }
        AddHttpFrontendWithHeaderPredicates(_)
        | RemoveHttpFrontendWithHeaderPredicates(_)
        | AddHttpFrontendWithSilentClose(_)
        | AddHttpFrontendWithAnswer(_)
        | AddHttpFrontendWithExtendedRedirect(_)
        | AddHttpFrontendWithPriority(_) => {
            Some("the same order, with a field that the simulation of the router draws")
        }
        AddHttpFrontendWithWeightedClusters(_) | ReplaceHttpFrontendWithWeightedClusters(_) => {
            Some("the worker draws the cluster of each request, and the two draw apart")
        }
        AddHttpsFrontend(_)
        | RemoveHttpsFrontend(_)
        | ReplaceHttpsFrontend(_)
        | AddHttpsFrontendWithHeaderPredicates(_)
        | RemoveHttpsFrontendWithHeaderPredicates(_)
        | AddHttpsFrontendWithSilentClose(_)
        | AddHttpsFrontendWithAnswer(_)
        | AddHttpsFrontendWithExtendedRedirect(_)
        | AddHttpsFrontendWithPriority(_)
        | AddHttpsFrontendWithWeightedClusters(_)
        | ReplaceHttpsFrontendWithWeightedClusters(_)
        | AddHttpsListener(_)
        | AddHttpsListenerWithClientAuth(_)
        | UpdateHttpsListener(_)
        | UpdateHttpsListenerWithClientAuth(_)
        | AddCertificate(_)
        | ReplaceCertificate(_)
        | RemoveCertificate(_)
        | QueryCertificatesFromTheState(_)
        | QueryCertificatesFromWorkers(_) => Some("no listener of this traffic speaks TLS"),
        QueryHealthChecks(_) => Some("it changes nothing"),
        SetProtectedHealthCheck(_)
        | QueryProtectedHealthCheckSupport(_)
        | ProtectedHealthCheckOrder(_) => Some("no probe of this traffic holds a secret"),
        AddUdpListener(_) | UpdateUdpListener(_) | AddUdpFrontend(_) | RemoveUdpFrontend(_) => {
            Some("`udp_on_both` gives them")
        }
        AddUnixBackend(_) => Some("Moonpool has no Unix socket"),
        AddClusterWithRequestLatency(_) => {
            Some("the same order, with a field that the simulation of the policies draws")
        }
        ReturnListenSockets(_) | ListenerHandoff(_) => {
            Some("a second worker takes the sockets: a hot upgrade")
        }
        ConfigureMetrics(_) | SetMetricDetail(_) | Logging(_) => {
            Some("it changes what the worker says of itself, and the runs are compared by it")
        }
        QueryClusterById(_) | QueryClustersByDomain(_) => {
            Some("it changes nothing, and the hashes say the same")
        }
        SaveState(_)
        | LoadState(_)
        | ListWorkers(_)
        | ListFrontends(_)
        | ListListeners(_)
        | LaunchWorker(_)
        | UpgradeMain(_)
        | UpgradeWorker(_)
        | SubscribeEvents(_)
        | ReloadConfiguration(_)
        | CountRequests(_) => Some("the main process answers it"),
    }
}

#[test]
fn the_seeds_draw_every_order_that_they_can() {
    let at = |port| SocketAddr::from(([127, 0, 0, 1], port));
    let sites = Sites {
        fronts: std::array::from_fn(|front| at(80 + front as u16)),
        backends: std::array::from_fn(|backend| at(90 + backend as u16)),
        beside: 9000,
    };
    let timeouts = Timeouts {
        front: 1,
        back: 1,
        request: 1,
    };
    let mut drawn = BTreeSet::new();
    for seed in 0..200 {
        let rng = || Rng::new(seed);
        for changes in [
            Changes::draw(&mut rng()),
            Changes::draw_with_checks(&mut rng()),
        ] {
            for act in acts(seed, &changes) {
                if let Act::Orders(order, _) = act {
                    let order = request(order, &changes, &sites, timeouts);
                    assert_eq!(left_out(&order), None, "{order:?}");
                    let name = format!("{order:?}");
                    let end = name.find(|c: char| !c.is_ascii_alphanumeric());
                    drawn.insert(name[..end.unwrap_or(name.len())].to_owned());
                }
            }
        }
    }
    // As many as the first arm of `left_out` names.
    assert_eq!(drawn.len(), 24, "{drawn:?}");
}
