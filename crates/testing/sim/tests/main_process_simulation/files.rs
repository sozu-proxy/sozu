//! What a seed puts in the files of the service, and the changes that it draws.

use std::{
    fmt::Write as _,
    fs,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
};

use moonpool_walk::Rng;
use sozu_command_lib::{
    config::Config,
    proto::command::{
        ActivateListener, AddBackend, Cluster, DeactivateListener, HttpListenerConfig,
        ListenerType, PathRule, RemoveBackend, RemoveListener, ReplaceHttpFrontend, Request,
        RequestHttpFrontend, RequestTcpFrontend, RequestUdpFrontend, RulePosition, SocketAddress,
        TcpListenerConfig, UdpListenerConfig, UpdateHttpListenerConfig, UpdateTcpListenerConfig,
        UpdateUdpListenerConfig, WorkerRequest, request::RequestType,
    },
};

use crate::{machine::Machine, objects::object, trail::TRAIL};

/// The configuration that the main process starts with, and that a plain reload reads
/// again.
pub const CONFIGURATION: &str = "config.toml";
/// Another one, that a client names in a reload.
pub const RELOAD: &str = "reload.toml";
/// The state that it starts with, and that a client has it save.
pub const SAVED_STATE: &str = "state.json";
/// Another one, that a client has it load.
pub const OTHER_STATE: &str = "other.json";

const CLUSTERS: [&str; 3] = ["blue", "green", "red"];
const HOSTNAMES: [&str; 2] = ["a.io", "b.io"];
const BACKENDS: [&str; 2] = ["b0", "b1"];
/// The listeners, each on a loopback address of its own, and on a port that the kernel
/// draws: two simulations never want the same one.
const LISTENERS: [(ListenerType, u8); 4] = [
    (ListenerType::Http, 1),
    (ListenerType::Http, 2),
    (ListenerType::Tcp, 3),
    (ListenerType::Udp, 4),
];

/// The network interface of the listeners of a crowd ([`Machine::crowd`]). No name is
/// longer, nor is any address: each of them takes 65 bytes of a message that holds 4,096.
const INTERFACE: &str = "sozu-simulation";

fn address(number: u8) -> SocketAddr {
    SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, number), 0).into()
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
        let Some((kind, number)) = rng.pick(&listeners).copied().filter(|_| rng.chance(1, 2))
        else {
            continue;
        };
        let (protocol, route) = match kind {
            ListenerType::Http => {
                let hostname = rng.pick(&HOSTNAMES).expect("not empty");
                let path = r#"path = "/", path_type = "PREFIX", position = "PRE""#;
                ("http", format!(", hostname = {hostname:?}, {path}"))
            }
            _ => ("tcp", String::new()),
        };
        let backend = rng.pick(&BACKENDS).expect("not empty");
        let address = address(number);
        writeln!(
            text,
            "[clusters.{cluster}]\n\
             protocol = {protocol:?}\n\
             frontends = [{{ address = \"{address}\"{route} }}]\n\
             backends = [{{ address = \"10.0.0.1:80\", backend_id = {backend:?} }}]"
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
    let http_front = RequestHttpFrontend {
        cluster_id: Some(cluster.to_owned()),
        address: address(1).into(),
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
        address: address(4).into(),
        ..Default::default()
    };
    let backend_id = (*rng.pick(&BACKENDS).expect("not empty")).to_owned();
    let backend_address = SocketAddress::new_v4(10, 0, 0, 1, 80);
    // A patch does not say on which interface its listener is.
    let patches = if interface.is_some() { 0 } else { 3 };
    match rng.weighted(&[4, 2, 4, 2, 6, 6, 3, 3, 3, 3, 6, 3, 6, 3, 6, patches]) {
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
        Some(4) => RequestType::AddHttpFrontend(http_front),
        Some(5) => RequestType::RemoveHttpFrontend(http_front),
        Some(6) => RequestType::AddTcpFrontend(tcp_front),
        Some(7) => RequestType::RemoveTcpFrontend(tcp_front),
        Some(8) => RequestType::AddUdpFrontend(udp_front),
        Some(9) => RequestType::RemoveUdpFrontend(udp_front),
        Some(10) => match proxy {
            ListenerType::Tcp => RequestType::AddTcpListener(TcpListenerConfig {
                address: listener,
                ..Default::default()
            }),
            ListenerType::Udp => RequestType::AddUdpListener(UdpListenerConfig {
                address: listener,
                interface,
                ..Default::default()
            }),
            _ => RequestType::AddHttpListener(HttpListenerConfig {
                address: listener,
                sticky_name: "SOZUBALANCEID".to_owned(),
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
        Some(14) => RequestType::ReplaceHttpFrontend(ReplaceHttpFrontend {
            frontend: RequestHttpFrontend {
                required_auth: rng.chance(1, 2).then_some(true),
                priority: rng.chance(1, 4).then_some(1),
                ..http_front
            },
            current_cluster_id: rng.pick(&CLUSTERS).map(|cluster| (*cluster).to_owned()),
        }),
        _ => {
            let front_timeout = rng.pick(&[20, 40, 80]).copied();
            match proxy {
                ListenerType::Tcp => RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
                    address: listener,
                    front_timeout,
                    ..Default::default()
                }),
                ListenerType::Udp => RequestType::UpdateUdpListener(UpdateUdpListenerConfig {
                    address: listener,
                    front_timeout,
                    ..Default::default()
                }),
                _ => RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                    address: listener,
                    front_timeout,
                    ..Default::default()
                }),
            }
        }
    }
}
