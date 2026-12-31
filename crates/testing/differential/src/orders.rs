//! The configuration of the worker, the same on both runtimes.

use std::net::SocketAddr;

use sozu_command_lib::{
    config::{BUFFERS_PER_SESSION, ConfigBuilder, FileConfig, ListenerBuilder},
    proto::command::{
        ActivateListener, AddBackend, AddCertificate, BackendTlsConfig, BackendTlsVerification,
        CloseSessions, Cluster, DeactivateListener, HealthCheckConfig, HealthCheckMethod,
        HealthCheckMode, InitialState, ListenerType, LoadBalancingParams, PathRule,
        ProxyProtocolConfig, QueryMaxConnectionsPerIp, QueryMaxConnectionsPerSubnet, RemoveBackend,
        RemoveListener, ReplaceHttpFrontend, RequestHttpFrontend, RequestTcpFrontend, RulePosition,
        ServerConfig, SetHealthCheck, SocketAddress, UpdateHttpListenerConfig,
        UpdateTcpListenerConfig, request::RequestType,
    },
    state::ConfigState,
};

use crate::{
    certificates::{self, Certificate},
    changes::{Changes, Check, Order, Rule, Secrecy, fails_closed, speaks_http},
    conversation::{Front, Other, Refused},
    play::{Places, SERVED, Sites, refused},
    scenario::{Proxied, Scenario, Timeouts, Traffic},
};

/// The first backend of a cluster.
const ONLY: &str = "only";

/// The one of TCP.
const TCP: &str = "tcp";

/// What a probe asks for, before the number of its check.
pub const PROBED: &str = "/health/";

/// The name of every backend that is probed over TLS.
pub const PROBED_NAME: &str = "app.internal";

/// The configuration of a worker: the one that it has without a file, or almost.
pub fn server_config(scenario: &Scenario) -> ServerConfig {
    let file = FileConfig {
        zombie_check_interval: match &scenario.traffic {
            Traffic::Written(its) => its.looks_for_zombies,
            Traffic::Http(_) | Traffic::Http2(_) | Traffic::Tcp(..) | Traffic::Changed(_) => None,
        },
        subnet_ipv4_prefix: match &scenario.traffic {
            Traffic::Changed(_) => Some(24),
            _ => None,
        },
        ..FileConfig::default()
    };
    let config = ConfigBuilder::new(file, "").into_config();
    let mut config = ServerConfig::from(&config.expect("the defaults are valid"));
    if let Traffic::Written(conversation) = &scenario.traffic {
        (conversation.has)(&mut config);
    }
    if let Traffic::Changed(Changes {
        room: Some(room), ..
    }) = &scenario.traffic
    {
        config.evict_on_queue_full = Some(room.evicts);
        match room.is_of_buffers {
            true => config.max_buffers = BUFFERS_PER_SESSION * room.most as u64,
            false => config.max_connections = room.most as u64,
        }
        config.min_buffers = config.min_buffers.min(config.max_buffers);
    }
    config
}

/// What the worker is told before it starts. `inherits` says that it is given its
/// listening socket.
pub fn initial_state(scenario: &Scenario, places: &Places, inherits: bool) -> InitialState {
    state(scenario, places, inherits).produce_initial_state()
}

/// The same, as the main process holds it.
pub fn state(scenario: &Scenario, places: &Places, inherits: bool) -> ConfigState {
    let mut state = ConfigState::new();
    for order in orders(scenario, places, inherits) {
        state.dispatch(&order.into()).expect("a valid order");
    }
    state
}

fn orders(scenario: &Scenario, places: &Places, inherits: bool) -> Vec<RequestType> {
    let front = places.front;
    let listener = |builder| {
        let mut builder = patient(builder, scenario.timeouts);
        builder.with_expect_proxy(scenario.traffic.is_proxied());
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
            let others = conversation.others.iter().zip(["other-1", "other-2"]);
            orders.extend(others.map(|(other, id)| {
                let address = match other {
                    Other::Serves => places.sites.backends[0],
                    Other::Refuses => places.nobody,
                };
                named_backend(SERVED, id, address)
            }));
            if scenario.traffic.has_http2() {
                speak_http2(&mut orders, conversation.is_served_in_http2);
            }
            orders.iter_mut().for_each(conversation.change);
            orders
        }
        Traffic::Changed(changes) => {
            let (known, ..) = changes.begin(scenario.seed);
            let request = |order| request(order, changes, &places.sites, scenario.timeouts);
            known.into_iter().map(request).collect()
        }
    }
}

fn patient(mut builder: ListenerBuilder, timeouts: Timeouts) -> ListenerBuilder {
    builder
        .with_front_timeout(Some(timeouts.front))
        .with_back_timeout(Some(timeouts.back))
        .with_request_timeout(Some(timeouts.request));
    builder
}

/// How `order` is written for the worker.
pub fn request(order: Order, changes: &Changes, sites: &Sites, timeouts: Timeouts) -> RequestType {
    let front = |number: usize| sites.fronts[number].into();
    let kind = |number: usize| match speaks_http(number) {
        true => ListenerType::Http,
        false => ListenerType::Tcp,
    };
    let cluster = |number: usize| format!("cluster-{number}");
    let rule = |rule: Rule, its: usize| RequestHttpFrontend {
        cluster_id: Some(cluster(its)),
        address: front(rule.front),
        hostname: format!("host-{}", rule.host),
        path: PathRule::prefix(if rule.is_deep { "/deep/" } else { "/" }.to_owned()),
        position: RulePosition::Tree.into(),
        ..Default::default()
    };
    let line = |number: usize, its: usize| RequestTcpFrontend {
        cluster_id: cluster(its),
        address: front(number),
        ..Default::default()
    };
    let name = |backend: usize| format!("backend-{backend}");
    match order {
        Order::AddListener(number) => {
            let address = front(number);
            let builder = match kind(number) {
                ListenerType::Http => ListenerBuilder::new_http(address),
                _ => ListenerBuilder::new_tcp(address),
            };
            let mut builder = patient(builder, timeouts);
            builder.with_expect_proxy(changes.proxied);
            match kind(number) {
                ListenerType::Http => {
                    RequestType::AddHttpListener(builder.to_http(None).expect("a valid listener"))
                }
                _ => RequestType::AddTcpListener(builder.to_tcp(None).expect("a valid listener")),
            }
        }
        Order::RemoveListener(number) => RequestType::RemoveListener(RemoveListener {
            address: front(number),
            proxy: kind(number).into(),
            ..Default::default()
        }),
        Order::Activate(number) => RequestType::ActivateListener(ActivateListener {
            address: front(number),
            proxy: kind(number).into(),
            from_scm: false,
            ..Default::default()
        }),
        Order::Deactivate(number) => RequestType::DeactivateListener(DeactivateListener {
            address: front(number),
            proxy: kind(number).into(),
            to_scm: false,
            ..Default::default()
        }),
        Order::Patch(number, patch) if speaks_http(number) => {
            RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                address: front(number),
                sozu_id_header: Some(format!("x-named-{patch}")),
                ..Default::default()
            })
        }
        Order::Patch(number, patch) => RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
            address: front(number),
            drain_timeout_seconds: Some(if patch % 2 == 1 { timeouts.front } else { 0 }),
            ..Default::default()
        }),
        Order::AddCluster(number) => RequestType::AddCluster(Cluster {
            cluster_id: cluster(number),
            proxy_protocol: changes
                .proxied
                .then_some(ProxyProtocolConfig::ExpectHeader.into()),
            fail_open: (changes.checks && fails_closed(number)).then_some(false),
            ..Default::default()
        }),
        Order::RemoveCluster(number) => RequestType::RemoveCluster(cluster(number)),
        Order::AddRule(its, cluster) => RequestType::AddHttpFrontend(rule(its, cluster)),
        Order::RemoveRule(its, cluster) => RequestType::RemoveHttpFrontend(rule(its, cluster)),
        Order::MoveRule(its, from, to) => RequestType::ReplaceHttpFrontend(ReplaceHttpFrontend {
            frontend: rule(its, to),
            current_cluster_id: Some(cluster(from)),
        }),
        Order::AddLine(number, cluster) => RequestType::AddTcpFrontend(line(number, cluster)),
        Order::RemoveLine(number, cluster) => RequestType::RemoveTcpFrontend(line(number, cluster)),
        Order::AddBackend(number, backend) => RequestType::AddBackend(AddBackend {
            cluster_id: cluster(number),
            backend_id: name(backend),
            address: sites.backends[backend].into(),
            load_balancing_parameters: Some(LoadBalancingParams::default()),
            ..Default::default()
        }),
        Order::RemoveBackend(number, backend) => RequestType::RemoveBackend(RemoveBackend {
            cluster_id: cluster(number),
            backend_id: name(backend),
            address: sites.backends[backend].into(),
        }),
        Order::LimitSources(most) => RequestType::SetMaxConnectionsPerIp(most),
        Order::LimitNetworks(most) => RequestType::SetMaxConnectionsPerSubnet(most),
        Order::AskLimitOfSources => {
            RequestType::QueryMaxConnectionsPerIp(QueryMaxConnectionsPerIp {})
        }
        Order::AskLimitOfNetworks => {
            RequestType::QueryMaxConnectionsPerSubnet(QueryMaxConnectionsPerSubnet {})
        }
        Order::LimitAttempts(most) => RequestType::SetMaxConnectionAttempts(most),
        Order::CloseSessions(number, backend) => RequestType::CloseSessions(CloseSessions {
            cluster_id: cluster(number),
            backend_id: backend.map(name),
            address: None,
        }),
        Order::SetCheck(number, check) => RequestType::SetHealthCheck(SetHealthCheck {
            cluster_id: cluster(number),
            config: health_check(check, sites),
        }),
        Order::RemoveCheck(number) => RequestType::RemoveHealthCheck(cluster(number)),
    }
}

fn health_check(check: Check, sites: &Sites) -> HealthCheckConfig {
    let mode = match (check.secrecy, check.asks) {
        (Secrecy::None, true) => HealthCheckMode::Http,
        (Secrecy::None, false) => HealthCheckMode::Tcp,
        (_, true) => HealthCheckMode::Https,
        (_, false) => HealthCheckMode::Tls,
    };
    let authority = include_str!("../../e2e/assets/health_tls/ca.pem");
    let tls = |verification: BackendTlsVerification, trusts: &[&str]| BackendTlsConfig {
        server_name: Some(PROBED_NAME.to_owned()),
        verification: Some(verification.into()),
        ca_certificates: trusts.iter().map(|its| (*its).to_owned()).collect(),
    };
    HealthCheckConfig {
        uri: format!("{PROBED}{}", check.number),
        interval: check.interval,
        timeout: check.timeout,
        healthy_threshold: check.rises,
        unhealthy_threshold: check.falls,
        expected_status: check.status.into(),
        mode: mode.into(),
        port: check.beside.then_some(sites.beside.into()),
        method: check.is_brief.then_some(HealthCheckMethod::Head.into()),
        tls: match check.secrecy {
            Secrecy::None => None,
            Secrecy::FromAnybody => Some(tls(BackendTlsVerification::None, &[])),
            Secrecy::FromItself => Some(tls(BackendTlsVerification::CaCertificates, &[authority])),
        },
        ..Default::default()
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
    named_backend(cluster, ONLY, address)
}

/// Take away the first backend of `served`, which is at `address`.
pub fn remove_backend(address: SocketAddress) -> RequestType {
    RequestType::RemoveBackend(RemoveBackend {
        cluster_id: SERVED.to_owned(),
        backend_id: ONLY.to_owned(),
        address,
    })
}

fn named_backend(cluster: &str, id: &str, address: SocketAddr) -> RequestType {
    RequestType::AddBackend(AddBackend {
        cluster_id: cluster.to_owned(),
        backend_id: id.to_owned(),
        address: address.into(),
        load_balancing_parameters: Some(LoadBalancingParams::default()),
        ..Default::default()
    })
}
