//! What a seed puts in the files of the service, and the changes that it draws.

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
};

use moonpool_walk::{Rng, sometimes};
use sozu_command_lib::{
    config::{Config, ListenerBuilder},
    proto::command::{
        ActivateListener, AddBackend, Cluster, DeactivateListener, HttpListenerConfig,
        HttpsListenerConfig, ListenerType, PathRule, RemoveBackend, RemoveCertificate,
        RemoveListener, ReplaceHttpFrontend, Request, RequestHttpFrontend, RequestTcpFrontend,
        RequestUdpFrontend, RulePosition, SocketAddress, TcpListenerConfig, UdpListenerConfig,
        UpdateHttpListenerConfig, UpdateHttpsListenerConfig, UpdateTcpListenerConfig,
        UpdateUdpListenerConfig, WorkerRequest, request::RequestType,
    },
    state::ConfigState,
};
use sozu_sim::certificates::{LEAVES, Offer, fingerprint};

use crate::{HELD_FOR_A_SKIP, RELOADED, machine::Machine, objects::object, trail::TRAIL};

/// The configuration that the main process starts with, and that a plain reload reads
/// again.
pub const CONFIGURATION: &str = "config.toml";
/// Another one, that a client names in a reload.
pub const RELOAD: &str = "reload.toml";
/// Where the main process tells what becomes of the servers, if its configuration says so.
const EVENTS: &str = "events.sock";
/// The state that it starts with, and that a client has it save.
pub const SAVED_STATE: &str = "state.json";
/// Another one, that a client has it load.
pub const OTHER_STATE: &str = "other.json";

const CLUSTERS: [&str; 3] = ["blue", "green", "red"];
/// Those that visitors ask for. Several certificates have either.
pub const HOSTNAMES: [&str; 2] = ["www.example.test", "api.example.test"];
const BACKENDS: [&str; 2] = ["b0", "b1"];
/// The listeners, each on a loopback address of its own, and on a port that the kernel
/// draws: two simulations never want the same one.
const LISTENERS: [(ListenerType, u8); 5] = [
    (ListenerType::Http, 1),
    (ListenerType::Http, 2),
    (ListenerType::Tcp, 3),
    (ListenerType::Udp, 4),
    (ListenerType::Https, 5),
];

/// Those where visitors come.
pub const DOORS: [SocketAddr; 4] = [address(1), address(2), TUNNELS, SECURED];
/// The TCP listener. A worker brings what its visitors say to a server, and reads none of it.
pub const TUNNELS: SocketAddr = address(3);
/// How many seconds a listener leaves to those who are there once the worker was told to
/// leave: to the sessions of the TCP one, and to who has nothing under way at another.
const DRAINS: [Option<u32>; 4] = [None, Some(0), Some(2), Some(10)];

/// The UDP listener, where letters come.
pub const LETTERS: SocketAddr = address(4);
/// The HTTPS listener.
pub const SECURED: SocketAddr = address(5);

/// The network interface of the listeners of a crowd ([`Machine::crowd`]). No name is
/// longer, nor is any address: each of them takes 65 bytes of a message that holds 4,096.
const INTERFACE: &str = "sozu-simulation";

const fn address(number: u8) -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, number), 0))
}

/// The server that is the `backend` of `cluster`, and of no other one.
fn server(cluster: &str, backend: &str) -> SocketAddr {
    let place = |name: &str, among: &[&str]| {
        let place = among.iter().position(|other| *other == name);
        u8::try_from(place.expect("one of them")).expect("a few")
    };
    let host = Ipv4Addr::new(10, 0, place(cluster, &CLUSTERS), place(backend, &BACKENDS));
    SocketAddrV4::new(host, 80).into()
}

fn address_in_crowd(number: u64) -> SocketAddr {
    let address = Ipv6Addr::from_bits(u128::MAX - u128::from(number));
    SocketAddr::new(address.into(), u16::MAX)
}

/// Whether `request` changes a listener of a crowd.
pub fn is_about_crowd(request: &RequestType) -> bool {
    object(request).is_some_and(|object| object.ends_with(&format!("%{INTERFACE}")))
}

/// Write the configuration file `name`. Now and then, one that nobody can read, if
/// it `may_be_wrong`.
pub fn write_configuration(machine: &Machine, name: &str, rng: &mut Rng, may_be_wrong: bool) {
    let mut text = format!(
        "command_socket = {:?}\n\
         audit_logs_json_target = {:?}\n\
         command_buffer_size = 4096\n\
         max_command_buffer_size = 1048576\n\
         worker_automatic_restart = true\n\
         worker_count = {}\n\
         worker_timeout = {}\n\
         activate_listeners = {}\n",
        machine.path("sozu.sock"),
        machine.path(TRAIL),
        1 + rng.below(if machine.crowd > 0 { 2 } else { 3 }),
        rng.pick(&[1, 10]).expect("not empty"),
        rng.chance(3, 4),
    );
    if rng.chance(1, 2) {
        let path = machine.path(EVENTS);
        let most = 1 + rng.index(crate::LISTENERS).expect("not empty");
        writeln!(
            text,
            "events_socket = {path:?}\nevents_socket_max_readers = {most}"
        )
        .expect("a string takes all");
    }
    if rng.chance(1, 2) {
        let path = machine.path(SAVED_STATE);
        let follows = rng.chance(1, 2);
        writeln!(
            text,
            "saved_state = {path:?}\nautomatic_state_save = {follows}"
        )
        .expect("a string takes all");
    }
    let listeners: Vec<(ListenerType, u8)> =
        LISTENERS.into_iter().filter(|_| rng.chance(1, 2)).collect();
    for (kind, number) in &listeners {
        let protocol = format!("{kind:?}").to_lowercase();
        let address = address(*number);
        writeln!(
            text,
            "[[listeners]]\nprotocol = {protocol:?}\naddress = \"{address}\""
        )
        .expect("a string takes all");
        let has_visitors = *kind != ListenerType::Udp;
        if let (true, Some(&Some(drain))) = (has_visitors, rng.pick(&DRAINS)) {
            writeln!(text, "drain_timeout_seconds = {drain}").expect("a string takes all");
        }
    }
    let is_crowded = rng.chance(3, 4);
    for number in (0..machine.crowd).filter(|_| is_crowded) {
        let address = address_in_crowd(number);
        writeln!(
            text,
            "[[listeners]]\nprotocol = \"udp\"\naddress = \"{address}\"\ninterface = {INTERFACE:?}"
        )
        .expect("a string takes all");
    }
    for cluster in CLUSTERS {
        let Some((kind, number)) = rng.pick(&listeners).copied().filter(|_| rng.chance(3, 4))
        else {
            continue;
        };
        let (protocol, route) = match kind {
            ListenerType::Http | ListenerType::Https => {
                let hostname = rng.pick(&HOSTNAMES).expect("not empty");
                let path = r#"path = "/", path_type = "PREFIX""#;
                let position = if rng.chance(1, 3) { "POST" } else { "PRE" };
                let mut route =
                    format!(", hostname = {hostname:?}, {path}, position = {position:?}");
                if rng.chance(1, 4) {
                    route.push_str(", required_auth = true");
                }
                if rng.chance(1, 4) {
                    let priority = rng.pick(&[-1, 1, 2]).expect("not empty");
                    write!(route, ", priority = {priority}").expect("a string takes all");
                }
                if kind == ListenerType::Https {
                    let [certificate, key] = rng.pick(&LEAVES).expect("not empty").paths();
                    write!(route, ", certificate = {certificate:?}, key = {key:?}")
                        .expect("a string takes all");
                }
                ("http", route)
            }
            _ => ("tcp", String::new()),
        };
        let backend = rng.pick(&BACKENDS).expect("not empty");
        let server = server(cluster, backend);
        let address = address(number);
        writeln!(
            text,
            "[clusters.{cluster}]\n\
             protocol = {protocol:?}\n\
             frontends = [{{ address = \"{address}\"{route} }}]\n\
             backends = [{{ address = \"{server}\", backend_id = {backend:?} }}]"
        )
        .expect("a string takes all");
    }
    if may_be_wrong && rng.chance(1, 6) {
        text.push_str("[[listeners]\n");
    }
    fs::write(machine.path(name), text).expect("a file of the service");
}

/// The orders of a configuration file.
pub fn orders_of(config: &Config) -> Vec<Request> {
    let orders = config.generate_config_messages().expect("the orders");
    orders.into_iter().map(|order| order.content).collect()
}

/// What the main process, whose configuration is `state`, makes of the `orders` of a
/// configuration file, each with its place in the file. It adds the frontends that it
/// does not have. Of those that it has, the first declaration counts: it replaces the
/// ones that differ, after all the rest, but not the ones that change position. It
/// makes the safe replacements first. The others may let a request in without
/// credentials, and it makes none of them when a frontend changes position.
pub fn reloaded(state: &ConfigState, orders: Vec<Request>) -> Vec<(usize, Request)> {
    let mut kept = Vec::new();
    let (mut safe, mut risky) = (Vec::new(), Vec::new());
    let mut declared = BTreeSet::new();
    let mut is_one_skipped = false;
    for (place, order) in orders.into_iter().enumerate() {
        let (front, is_secured) = match &order.request_type {
            Some(
                RequestType::AddHttpFrontend(front)
                | RequestType::AddHttpFrontendWithPriority(front),
            ) => (front, false),
            Some(
                RequestType::AddHttpsFrontend(front)
                | RequestType::AddHttpsFrontendWithPriority(front),
            ) => (front, true),
            _ => {
                kept.push((place, order));
                continue;
            }
        };
        let key = front.to_string();
        let fronts = if is_secured {
            &state.https_fronts
        } else {
            &state.http_fronts
        };
        let Some(held) = fronts.get(&key) else {
            kept.push((place, order));
            continue;
        };
        if !declared.insert((is_secured, key)) {
            continue;
        }
        if front.position != i32::from(held.position) {
            is_one_skipped = true;
            continue;
        }
        let what = |cluster: Option<&str>, auth: Option<bool>, priority: Option<i32>| {
            (
                cluster.map(str::to_owned),
                auth == Some(true),
                priority.unwrap_or(0),
            )
        };
        let old = what(
            held.cluster_id.as_deref(),
            held.required_auth,
            held.priority,
        );
        let new = what(
            front.cluster_id.as_deref(),
            front.required_auth,
            front.priority,
        );
        if old == new {
            continue;
        }
        let replace = ReplaceHttpFrontend {
            frontend: front.to_owned(),
            current_cluster_id: old.0,
        };
        let replace = if is_secured {
            RequestType::ReplaceHttpsFrontend(replace)
        } else {
            RequestType::ReplaceHttpFrontend(replace)
        };
        let (was_protected, is_protected, climbs) = (old.1, new.1, new.2 - old.2);
        let turn = match (was_protected, is_protected) {
            (true, true) if climbs < 0 => &mut risky,
            (_, true) => &mut safe,
            (false, false) if climbs <= 0 => &mut safe,
            _ => &mut risky,
        };
        turn.push((place, replace.into()));
    }
    sometimes!(is_one_skipped && !risky.is_empty(), HELD_FOR_A_SKIP);
    if is_one_skipped {
        risky.clear();
    }
    sometimes!(!(safe.is_empty() && risky.is_empty()), RELOADED);
    kept.extend(safe);
    kept.extend(risky);
    kept
}

/// Write a file of changes, whole or cut anywhere.
pub fn write_state(machine: &Machine, name: &str, rng: &mut Rng) {
    let mut bytes = Vec::new();
    for index in 0..=rng.below(12) {
        let record = WorkerRequest::new(format!("SAVE-{index}"), draw_change(machine, rng).into());
        serde_json::to_writer(&mut bytes, &record).expect("a record");
        bytes.extend(b"\n\0");
    }
    if rng.chance(1, 4) {
        bytes.truncate(rng.index(bytes.len()).expect("a record"));
    }
    fs::write(machine.path(name), bytes).expect("a file of the service");
}

/// The changes in the file `path`, if there is one, up to the first record that is
/// not whole. Returns also whether there is none.
pub fn read_records(path: &str) -> Option<(Vec<Request>, bool)> {
    let text = fs::read_to_string(path).ok()?;
    let mut rest = text.as_str();
    let mut requests = Vec::new();
    while let Some((record, next)) = rest.split_once('\0') {
        let Ok(record) = serde_json::from_str::<WorkerRequest>(record) else {
            break;
        };
        requests.push(record.content);
        rest = next;
    }
    Some((requests, rest.is_empty()))
}

pub fn draw_change(machine: &Machine, rng: &mut Rng) -> RequestType {
    let cluster = (*rng.pick(&CLUSTERS).expect("not empty")).to_owned();
    let (proxy, number) = *rng.pick(&LISTENERS).expect("not empty");
    let (proxy, listener, interface) = if machine.crowd > 0 && rng.chance(1, 2) {
        let address = address_in_crowd(rng.below(machine.crowd));
        (ListenerType::Udp, address, Some(INTERFACE.to_owned()))
    } else {
        (proxy, address(number), None)
    };
    let listener = SocketAddress::from(listener);
    let is_secured = rng.chance(1, 2);
    let http_front = RequestHttpFrontend {
        cluster_id: Some(cluster.to_owned()),
        address: if is_secured { SECURED } else { address(1) }.into(),
        hostname: (*rng.pick(&HOSTNAMES).expect("not empty")).to_owned(),
        path: PathRule::prefix("/".to_owned()),
        // The order of the frontends matters: the first `PRE` rule that matches answers.
        position: RulePosition::Pre.into(),
        ..Default::default()
    };
    let tcp_front = RequestTcpFrontend {
        cluster_id: cluster.to_owned(),
        address: address(3).into(),
        ..Default::default()
    };
    let udp_front = RequestUdpFrontend {
        cluster_id: cluster.to_owned(),
        address: LETTERS.into(),
        ..Default::default()
    };
    let backend_id = (*rng.pick(&BACKENDS).expect("not empty")).to_owned();
    let backend_address = SocketAddress::from(server(&cluster, &backend_id));
    // A patch does not say on which interface its listener is.
    let patches = if interface.is_some() { 0 } else { 6 };
    let leaf = rng.index(LEAVES.len()).expect("not empty");
    match rng.weighted(&[
        4, 2, 4, 2, 6, 6, 3, 3, 3, 3, 6, 3, 6, 3, 6, patches, 4, 2, 3,
    ]) {
        Some(0) => RequestType::AddCluster(Cluster {
            cluster_id: cluster,
            sticky_session: rng.chance(1, 2),
            ..Default::default()
        }),
        Some(1) => RequestType::RemoveCluster(cluster),
        Some(2) => RequestType::AddBackend(AddBackend {
            cluster_id: cluster,
            backend_id,
            address: backend_address,
            backup: Some(rng.chance(1, 2)),
            ..Default::default()
        }),
        Some(3) => RequestType::RemoveBackend(RemoveBackend {
            cluster_id: cluster,
            backend_id,
            address: backend_address,
        }),
        Some(4) if is_secured => RequestType::AddHttpsFrontend(http_front),
        Some(4) => RequestType::AddHttpFrontend(http_front),
        Some(5) if is_secured => RequestType::RemoveHttpsFrontend(http_front),
        Some(5) => RequestType::RemoveHttpFrontend(http_front),
        Some(6) => RequestType::AddTcpFrontend(tcp_front),
        Some(7) => RequestType::RemoveTcpFrontend(tcp_front),
        Some(8) => RequestType::AddUdpFrontend(udp_front),
        Some(9) => RequestType::RemoveUdpFrontend(udp_front),
        Some(10) => match proxy {
            ListenerType::Tcp => RequestType::AddTcpListener(TcpListenerConfig {
                address: listener,
                drain_timeout_seconds: *rng.pick(&DRAINS).expect("not empty"),
                ..Default::default()
            }),
            ListenerType::Udp => RequestType::AddUdpListener(UdpListenerConfig {
                address: listener,
                interface,
                ..Default::default()
            }),
            ListenerType::Https => {
                let listener = ListenerBuilder::new_https(listener).to_tls(None);
                RequestType::AddHttpsListener(HttpsListenerConfig {
                    drain_timeout_seconds: *rng.pick(&DRAINS).expect("not empty"),
                    ..listener.expect("a listener")
                })
            }
            ListenerType::Http => RequestType::AddHttpListener(HttpListenerConfig {
                address: listener,
                sticky_name: "SOZUBALANCEID".to_owned(),
                drain_timeout_seconds: *rng.pick(&DRAINS).expect("not empty"),
                ..Default::default()
            }),
        },
        Some(11) => RequestType::RemoveListener(RemoveListener {
            address: listener,
            proxy: proxy.into(),
            interface,
        }),
        Some(12) => RequestType::ActivateListener(ActivateListener {
            address: listener,
            proxy: proxy.into(),
            interface,
            ..Default::default()
        }),
        Some(13) => RequestType::DeactivateListener(DeactivateListener {
            address: listener,
            proxy: proxy.into(),
            interface,
            ..Default::default()
        }),
        // The order may name a cluster that the route is not in.
        Some(14) => {
            let replace = ReplaceHttpFrontend {
                frontend: RequestHttpFrontend {
                    required_auth: rng.chance(1, 2).then_some(true),
                    priority: rng.chance(1, 4).then_some(1),
                    ..http_front
                },
                current_cluster_id: rng.pick(&CLUSTERS).map(|cluster| (*cluster).to_owned()),
            };
            if is_secured {
                RequestType::ReplaceHttpsFrontend(replace)
            } else {
                RequestType::ReplaceHttpFrontend(replace)
            }
        }
        Some(16) => RequestType::AddCertificate(Offer::draw(rng).add(SECURED.into())),
        // It may name a certificate that is not there.
        Some(17) => RequestType::RemoveCertificate(RemoveCertificate {
            address: SECURED.into(),
            fingerprint: fingerprint(leaf),
        }),
        Some(18) => RequestType::ReplaceCertificate(Offer::draw(rng).replace(SECURED.into(), leaf)),
        _ => {
            let front_timeout = rng.pick(&[20, 40, 80]).copied();
            // The one of UDP says how long the next flows last.
            let (proxy, listener) = if rng.chance(1, 2) {
                (ListenerType::Udp, LETTERS.into())
            } else {
                (proxy, listener)
            };
            match proxy {
                ListenerType::Tcp => RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
                    address: listener,
                    front_timeout,
                    drain_timeout_seconds: *rng.pick(&DRAINS).expect("not empty"),
                    ..Default::default()
                }),
                ListenerType::Udp => RequestType::UpdateUdpListener(UpdateUdpListenerConfig {
                    address: listener,
                    front_timeout,
                    back_timeout: *rng.pick(&[None, Some(10), Some(60)]).expect("not empty"),
                    ..Default::default()
                }),
                ListenerType::Https => {
                    RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                        address: listener,
                        front_timeout,
                        drain_timeout_seconds: *rng.pick(&DRAINS).expect("not empty"),
                        ..Default::default()
                    })
                }
                ListenerType::Http => RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                    address: listener,
                    front_timeout,
                    drain_timeout_seconds: *rng.pick(&DRAINS).expect("not empty"),
                    ..Default::default()
                }),
            }
        }
    }
}
