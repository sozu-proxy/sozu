//! The configuration of the worker, the same on both runtimes.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use sozu_command_lib::{
    config::{BUFFERS_PER_SESSION, ConfigBuilder, FileConfig, ListenerBuilder},
    proto::command::{
        ActivateListener, AddBackend, AddCertificate, BackendTlsConfig, BackendTlsVerification,
        CloseSessions, Cluster, DeactivateListener, HealthCheckConfig, HealthCheckMethod,
        HealthCheckMode, InitialState, ListenerType, LoadBalancingAlgorithms, LoadBalancingParams,
        PathRule, ProxyProtocolConfig, QueryMaxConnectionsPerIp, QueryMaxConnectionsPerSubnet,
        RemoveBackend, RemoveListener, ReplaceHttpFrontend, RequestHttpFrontend,
        RequestTcpFrontend, RequestUdpFrontend, RulePosition, ServerConfig, SetHealthCheck,
        SocketAddress, UdpAffinityKey, UdpClusterConfig, UpdateHttpListenerConfig,
        UpdateTcpListenerConfig, UpdateUdpListenerConfig, request::RequestType,
    },
    state::ConfigState,
};

use crate::{
    certificates::{self, Certificate},
    changes::{Changes, Check, Order, Rule, Secrecy, fails_closed, speaks_http},
    conversation::{Front, Other, Refused},
    flows::{self, Contract, Header, Policy},
    play::{Places, SERVED, Sites, refused},
    scenario::{Proxied, Scenario, Timeouts, Traffic},
};

/// The first backend of a cluster.
const ONLY: &str = "only";

/// The one of TCP.
const TCP: &str = "tcp";

/// The one that a conversation over datagrams has.
const UDP: &str = "datagrams";

/// What a probe asks for, before the number of its check.
pub const PROBED: &str = "/health/";

/// Where a listener of datagrams says that it is, once it was told.
pub const ELSEWHERE: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)), 53);

/// The name of every backend that is probed over TLS.
pub const PROBED_NAME: &str = "app.internal";

/// The configuration of a worker: the one that it has without a file, or almost.
pub fn server_config(scenario: &Scenario) -> ServerConfig {
    let file = FileConfig {
        zombie_check_interval: match &scenario.traffic {
            Traffic::Written(its) => its.looks_for_zombies,
            _ => None,
        },
        subnet_ipv4_prefix: match &scenario.traffic {
            Traffic::Changed(_) => Some(24),
            Traffic::Flows(_) | Traffic::Losses(_) => Some(flows::PREFIX),
            _ => None,
        },
        ..FileConfig::default()
    };
    let config = ConfigBuilder::new(file, "").into_config();
    let mut config = ServerConfig::from(&config.expect("the defaults are valid"));
    if let Traffic::Written(conversation) = &scenario.traffic {
        (conversation.has)(&mut config);
    }
    if let Traffic::Flows(_) = &scenario.traffic {
        config.max_connections = flows::CONNECTIONS;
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
    let udp = || {
        let front = places.sites.fronts[0];
        let its = listener(ListenerBuilder::new_udp(front.into())).to_udp(None);
        vec![
            RequestType::AddUdpListener(its.expect("a valid listener")),
            RequestType::ActivateListener(ActivateListener {
                address: front.into(),
                proxy: ListenerType::Udp.into(),
                ..Default::default()
            }),
            RequestType::AddCluster(Cluster {
                cluster_id: UDP.to_owned(),
                udp: Some(UdpClusterConfig::default()),
                ..Default::default()
            }),
            RequestType::AddUdpFrontend(RequestUdpFrontend {
                cluster_id: UDP.to_owned(),
                address: front.into(),
                ..Default::default()
            }),
            backend(UDP, places.sites.backends[0]),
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
                Front::Udp => udp(),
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
        Traffic::Flows(flows) => {
            let (known, ..) = flows.begin(scenario.seed);
            let request = |order| flow_request(order, &places.sites, scenario.timeouts);
            // Somebody is served over HTTP beside.
            let mut orders = http(0);
            orders.extend(known.into_iter().map(request));
            orders
        }
        Traffic::Losses(losses) => {
            let request = |order| flow_request(order, &places.sites, scenario.timeouts);
            losses.orders().into_iter().map(request).collect()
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
    let drain = |patch: u64| if patch % 2 == 1 { timeouts.front } else { 0 };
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
                drain_timeout_seconds: Some(drain(patch)),
                ..Default::default()
            })
        }
        Order::Patch(number, patch) => RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
            address: front(number),
            drain_timeout_seconds: Some(drain(patch)),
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

/// How `order` is written for a worker that carries datagrams.
pub fn flow_request(order: flows::Order, sites: &Sites, timeouts: Timeouts) -> RequestType {
    use flows::Order;

    let front = |number: usize| sites.fronts[number].into();
    let cluster = |number: usize| format!("cluster-{number}");
    let name = |backend: usize| format!("backend-{backend}");
    let line = |number: usize, its: usize| RequestUdpFrontend {
        cluster_id: cluster(its),
        address: front(number),
        ..Default::default()
    };
    match order {
        Order::AddListener(number, most) => {
            let mut builder = ListenerBuilder::new_udp(front(number));
            builder
                .with_front_timeout(Some(timeouts.front))
                .with_back_timeout(Some(timeouts.back));
            let mut listener = builder.to_udp(None).expect("a valid listener");
            listener.max_flows = most.map_or(flows::PLENTY, |most| most as u32);
            RequestType::AddUdpListener(listener)
        }
        Order::RemoveListener(number) => RequestType::RemoveListener(RemoveListener {
            address: front(number),
            proxy: ListenerType::Udp.into(),
            ..Default::default()
        }),
        Order::Activate(number) => RequestType::ActivateListener(ActivateListener {
            address: front(number),
            proxy: ListenerType::Udp.into(),
            from_scm: false,
            ..Default::default()
        }),
        Order::Deactivate(number) => RequestType::DeactivateListener(DeactivateListener {
            address: front(number),
            proxy: ListenerType::Udp.into(),
            to_scm: false,
            ..Default::default()
        }),
        Order::Patch(number, patch) => RequestType::UpdateUdpListener(UpdateUdpListenerConfig {
            address: front(number),
            public_address: patch.is_elsewhere.then(|| ELSEWHERE.into()),
            max_rx_datagram_size: patch.largest.map(|size| size as u32),
            max_flows: patch.most.map(|most| most as u32),
            ..Default::default()
        }),
        Order::AddCluster(number, contract) => RequestType::AddCluster(Cluster {
            cluster_id: cluster(number),
            load_balancing: match contract.policy {
                Policy::RoundRobin => LoadBalancingAlgorithms::RoundRobin,
                Policy::LeastLoaded => LoadBalancingAlgorithms::LeastLoaded,
                Policy::Hrw => LoadBalancingAlgorithms::Hrw,
                Policy::Maglev => LoadBalancingAlgorithms::Maglev,
            }
            .into(),
            max_connections_per_ip: contract.per_source,
            max_connections_per_subnet: contract.per_network,
            udp: Some(udp_config(contract)),
            ..Default::default()
        }),
        Order::RemoveCluster(number) => RequestType::RemoveCluster(cluster(number)),
        Order::AddLine(number, cluster) => RequestType::AddUdpFrontend(line(number, cluster)),
        Order::RemoveLine(number, cluster) => RequestType::RemoveUdpFrontend(line(number, cluster)),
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
    }
}

fn udp_config(contract: Contract) -> UdpClusterConfig {
    let affinity = match contract.by_port {
        true => UdpAffinityKey::SourceIpPort,
        false => UdpAffinityKey::SourceIp,
    };
    UdpClusterConfig {
        affinity_key: Some(affinity.into()),
        responses: Some(contract.replies),
        requests: Some(contract.requests),
        send_proxy_protocol: Some(contract.header != Header::None),
        proxy_protocol_every_datagram: Some(contract.header == Header::Every),
        health: None,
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
