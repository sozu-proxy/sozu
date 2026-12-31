//! The configuration of the worker, the same on both runtimes.

use std::{env, net::SocketAddr};

use sozu_command_lib::{
    config::{ConfigBuilder, FileConfig, ListenerBuilder},
    logging::{LOGGER, setup_default_logging},
    proto::command::{
        ActivateListener, AddBackend, AddCertificate, Cluster, InitialState, ListenerType,
        LoadBalancingParams, PathRule, ProxyProtocolConfig, RequestHttpFrontend,
        RequestTcpFrontend, RulePosition, ServerConfig, request::RequestType,
    },
    state::ConfigState,
};

use crate::{
    certificates::{self, Certificate},
    conversation::{Front, Refused},
    play::{Places, SERVED, refused},
    scenario::{Proxied, Scenario, Traffic},
};

/// The one of TCP.
const TCP: &str = "tcp";

/// The configuration of a worker: the one that it has without a file, or almost.
pub fn server_config(scenario: &Scenario) -> ServerConfig {
    let file = FileConfig {
        zombie_check_interval: match &scenario.traffic {
            Traffic::Written(its) => its.looks_for_zombies,
            Traffic::Http(_) | Traffic::Http2(_) | Traffic::Tcp(..) => None,
        },
        ..FileConfig::default()
    };
    let config = ConfigBuilder::new(file, "").into_config();
    ServerConfig::from(&config.expect("the defaults are valid"))
}

/// What the worker is told before it starts. `inherits` says that it is given its
/// listening socket.
pub fn initial_state(scenario: &Scenario, places: &Places, inherits: bool) -> InitialState {
    let mut state = ConfigState::new();
    for order in orders(scenario, places, inherits) {
        state.dispatch(&order.into()).expect("a valid order");
    }
    state.produce_initial_state()
}

fn orders(scenario: &Scenario, places: &Places, inherits: bool) -> Vec<RequestType> {
    let front = places.front;
    let timeouts = scenario.timeouts;
    let listener = |mut builder: ListenerBuilder| {
        builder
            .with_front_timeout(Some(timeouts.front))
            .with_back_timeout(Some(timeouts.back))
            .with_request_timeout(Some(timeouts.request))
            .with_expect_proxy(scenario.traffic.is_proxied());
        builder
    };
    let activate = |proxy: ListenerType| {
        RequestType::ActivateListener(ActivateListener {
            address: front.into(),
            proxy: proxy.into(),
            from_scm: inherits,
            ..Default::default()
        })
    };
    let of_the_refused = match &scenario.traffic {
        Traffic::Written(its) if its.refused == Refused::NotAtAll => places.backend,
        _ => places.nobody,
    };
    let kind = scenario.traffic.listener();
    let http = |refused_hosts: usize| {
        let mut orders = match kind {
            ListenerType::Https => {
                let its = listener(ListenerBuilder::new_https(front.into())).to_tls(None);
                let add_certificate = |certificate: Certificate| {
                    RequestType::AddCertificate(AddCertificate {
                        address: front.into(),
                        certificate: certificate.with_its_key(),
                        expired_at: None,
                    })
                };
                vec![
                    RequestType::AddHttpsListener(its.expect("a valid listener")),
                    activate(kind),
                    add_certificate(certificates::SERVED),
                    add_certificate(certificates::OTHER),
                ]
            }
            _ => {
                let its = listener(ListenerBuilder::new_http(front.into())).to_http(None);
                vec![
                    RequestType::AddHttpListener(its.expect("a valid listener")),
                    activate(kind),
                ]
            }
        };
        let frontend = match kind {
            ListenerType::Https => RequestType::AddHttpsFrontend,
            _ => RequestType::AddHttpFrontend,
        };
        // Each cluster has the name of its host.
        let mut clusters = vec![(SERVED.to_owned(), places.backend)];
        clusters.extend((0..refused_hosts).map(|client| (refused(client), of_the_refused)));
        for (cluster, address) in clusters {
            orders.push(RequestType::AddCluster(Cluster {
                cluster_id: cluster.clone(),
                ..Default::default()
            }));
            orders.push(frontend(RequestHttpFrontend {
                cluster_id: Some(cluster.clone()),
                address: front.into(),
                hostname: cluster.clone(),
                path: PathRule::prefix("/".to_owned()),
                position: RulePosition::Tree.into(),
                ..Default::default()
            }));
            orders.push(backend(&cluster, address));
        }
        orders
    };
    let tcp = |proxied: Proxied, name: Option<&str>| {
        let mut its = listener(ListenerBuilder::new_tcp(front.into()));
        let its = its
            .with_expect_proxy(proxied.comes_from_clients())
            .to_tcp(None);
        let proxy_protocol = match proxied {
            Proxied::Nowhere => None,
            Proxied::FromClient => Some(ProxyProtocolConfig::ExpectHeader),
            Proxied::ToBackend | Proxied::Replaced => Some(ProxyProtocolConfig::SendHeader),
            Proxied::Through => Some(ProxyProtocolConfig::RelayHeader),
        };
        vec![
            RequestType::AddTcpListener(its.expect("a valid listener")),
            activate(ListenerType::Tcp),
            RequestType::AddCluster(Cluster {
                cluster_id: TCP.to_owned(),
                proxy_protocol: proxy_protocol.map(Into::into),
                ..Default::default()
            }),
            RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: TCP.to_owned(),
                address: front.into(),
                sni: name.map(ToOwned::to_owned),
                ..Default::default()
            }),
            backend(TCP, places.backend),
        ]
    };
    match &scenario.traffic {
        Traffic::Http(clients) => http(clients.len()),
        Traffic::Http2(calls) => {
            let mut orders = http(calls.callers.len());
            speak_http2(&mut orders, calls.served.is_http2());
            orders
        }
        Traffic::Tcp(proxied, relays) => {
            let is_by_name = relays.iter().any(|relay| relay.asks.is_some());
            tcp(*proxied, is_by_name.then_some(SERVED))
        }
        Traffic::Written(conversation) => {
            let mut orders = match conversation.front {
                Front::Http | Front::Https => http(1),
                Front::Tcp(proxied) => tcp(proxied, None),
            };
            if scenario.traffic.has_http2() {
                speak_http2(&mut orders, conversation.is_served_in_http2);
            }
            orders.iter_mut().for_each(conversation.change);
            orders
        }
    }
}

/// Have the worker take HTTP/2 without TLS, and say whether the backends speak it.
fn speak_http2(orders: &mut [RequestType], backends_do: bool) {
    for order in orders {
        match order {
            RequestType::AddHttpListener(its) => its.h2c_prior_knowledge = Some(true),
            RequestType::AddCluster(its) => its.http2 = Some(backends_do),
            _ => {}
        }
    }
}

fn backend(cluster: &str, address: SocketAddr) -> RequestType {
    RequestType::AddBackend(AddBackend {
        cluster_id: cluster.to_owned(),
        backend_id: "only".to_owned(),
        address: address.into(),
        load_balancing_parameters: Some(LoadBalancingParams::default()),
        ..Default::default()
    })
}

/// What the worker of this thread logs: nothing, or what `RUST_LOG` says. A request that
/// fails is a line, and half of the scenarios have one.
pub fn set_logs(tag: &str) {
    match env::var_os("RUST_LOG") {
        // The second worker of the process finds the logger of the first: each thread
        // still has its own directives.
        Some(_) => drop(setup_default_logging(false, "off", tag)),
        None => LOGGER.with(|logger| logger.borrow_mut().set_directives(Vec::new())),
    }
}
