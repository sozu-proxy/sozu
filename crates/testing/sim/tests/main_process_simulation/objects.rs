//! The objects of a configuration, by name, and what an order does to them.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
};

use sozu_command_lib::{
    listener_key::ListenerKey,
    proto::command::{
        AddBackend, ListenerType, RemoveBackend, ReplaceHttpFrontend, request::RequestType,
    },
    state::ConfigState,
};

/// A listener: its type and its address.
pub type Listener = (i32, ListenerKey);

/// The objects of a configuration, by name, each with the order that rebuilds it.
pub type Objects = BTreeMap<String, RequestType>;

/// Whether two configurations hold the same objects. `==` also compares how many
/// requests each of them received.
pub fn are_alike(one: &ConfigState, other: &ConfigState) -> bool {
    one.clusters == other.clusters
        && one.backends == other.backends
        && one.http_listeners == other.http_listeners
        && one.https_listeners == other.https_listeners
        && one.tcp_listeners == other.tcp_listeners
        && one.udp_listeners == other.udp_listeners
        && one.http_fronts == other.http_fronts
        && one.https_fronts == other.https_fronts
        && one.tcp_fronts == other.tcp_fronts
        && one.udp_fronts == other.udp_fronts
        && one.certificates == other.certificates
}

/// The objects that two configurations do not share, as each of them has them.
pub fn differences(one: &ConfigState, other: &ConfigState) -> (Objects, Objects) {
    if are_alike(one, other) {
        return Default::default();
    }
    let (mut ours, mut theirs) = (objects(one), objects(other));
    ours.retain(|name, object| {
        let is_shared = theirs.get(name) == Some(object);
        if is_shared {
            theirs.remove(name);
        }
        !is_shared
    });
    (ours, theirs)
}

fn objects(state: &ConfigState) -> Objects {
    state
        .produce_initial_state()
        .requests
        .into_iter()
        .map(|order| {
            let mut request = order.content.request_type.expect("an order");
            let name = names(&request).pop().expect("a change");
            // Its activity is an object of its own.
            match &mut request {
                RequestType::AddHttpListener(listener) => listener.active = false,
                RequestType::AddTcpListener(listener) => listener.active = false,
                RequestType::AddUdpListener(listener) => listener.active = false,
                _ => {}
            }
            (name, request)
        })
        .collect()
}

/// The names of the objects that an order changes. The last one is the one that
/// it is about. A question changes none.
fn names(request: &RequestType) -> Vec<String> {
    let kind = |proxy: i32| ListenerType::try_from(proxy).expect("a type of listener");
    let listener = |kind: ListenerType, key: ListenerKey| {
        vec![
            format!("activity of the {kind:?} listener {key}"),
            format!("{kind:?} listener {key}"),
        ]
    };
    let key = |address| ListenerKey::from(SocketAddr::from(address));
    match request {
        RequestType::AddCluster(cluster) => vec![format!("cluster {}", cluster.cluster_id)],
        RequestType::RemoveCluster(cluster) => vec![format!("cluster {cluster}")],
        RequestType::AddBackend(AddBackend {
            cluster_id,
            backend_id,
            address,
            ..
        })
        | RequestType::RemoveBackend(RemoveBackend {
            cluster_id,
            backend_id,
            address,
        }) => vec![format!(
            "backend {cluster_id}/{backend_id} at {}",
            SocketAddr::from(*address)
        )],
        RequestType::AddHttpFrontend(front)
        | RequestType::AddHttpFrontendWithPriority(front)
        | RequestType::RemoveHttpFrontend(front)
        | RequestType::ReplaceHttpFrontend(ReplaceHttpFrontend {
            frontend: front, ..
        }) => vec![format!("Http frontend {front}")],
        RequestType::AddTcpFrontend(front) | RequestType::RemoveTcpFrontend(front) => {
            vec![format!(
                "Tcp frontend {} {:?}",
                SocketAddr::from(front.address),
                front.sni
            )]
        }
        RequestType::AddUdpFrontend(front) | RequestType::RemoveUdpFrontend(front) => {
            vec![format!("Udp frontend {}", SocketAddr::from(front.address))]
        }
        RequestType::AddHttpListener(config) => listener(ListenerType::Http, config.listener_key()),
        RequestType::AddTcpListener(config) => listener(ListenerType::Tcp, config.listener_key()),
        RequestType::AddUdpListener(config) => listener(ListenerType::Udp, config.listener_key()),
        RequestType::RemoveListener(remove) => listener(kind(remove.proxy), remove.listener_key()),
        RequestType::UpdateHttpListener(patch) => {
            listener(ListenerType::Http, key(patch.address)).split_off(1)
        }
        RequestType::UpdateTcpListener(patch) => {
            listener(ListenerType::Tcp, key(patch.address)).split_off(1)
        }
        RequestType::UpdateUdpListener(patch) => {
            listener(ListenerType::Udp, key(patch.address)).split_off(1)
        }
        RequestType::ActivateListener(activate) => {
            let mut names = listener(kind(activate.proxy), activate.listener_key());
            names.truncate(1);
            names
        }
        RequestType::DeactivateListener(deactivate) => {
            let mut names = listener(kind(deactivate.proxy), deactivate.listener_key());
            names.truncate(1);
            names
        }
        _ => Vec::new(),
    }
}

/// Whether `request` has the workers open a listening socket, or close it.
pub fn opens_or_closes(request: &RequestType) -> bool {
    matches!(
        request,
        RequestType::ActivateListener(_) | RequestType::DeactivateListener(_)
    )
}

/// Whether `request` changes a listener.
pub fn is_about_listener(request: &RequestType) -> bool {
    matches!(
        request,
        RequestType::AddHttpListener(_)
            | RequestType::AddTcpListener(_)
            | RequestType::AddUdpListener(_)
            | RequestType::UpdateHttpListener(_)
            | RequestType::UpdateTcpListener(_)
            | RequestType::UpdateUdpListener(_)
            | RequestType::RemoveListener(_)
            | RequestType::ActivateListener(_)
            | RequestType::DeactivateListener(_)
    )
}

/// The object that `request` is about, if it changes one.
pub fn object(request: &RequestType) -> Option<String> {
    names(request).pop()
}

/// The objects that `request` changes in `state`, the cascade of a cluster
/// included.
pub fn touched(state: &ConfigState, request: &RequestType) -> BTreeSet<String> {
    let mut touched: BTreeSet<String> = names(request).into_iter().collect();
    if let RequestType::RemoveCluster(cluster) = request {
        for removal in state.cluster_removal_requests(cluster) {
            touched.extend(names(&removal.request_type.expect("an order")));
        }
    }
    touched
}

/// What a change that no worker acknowledges leaves behind.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Undo {
    /// The object as it was.
    Full,
    /// The change stands, and it holds the undo of the older ones on this object
    /// back, or cancels it.
    None,
}

/// The object whose changes are undone from the newest to the oldest, and whether
/// the one that `request` makes is. `None` when `request` says nothing of the other
/// ones: an object that it replaces cannot come back.
///
/// A listener that a file opens (`is_replayed`) stays open for the workers that start
/// later.
pub fn subject(request: &RequestType, is_replayed: bool) -> Option<(String, Undo)> {
    let undo = match request {
        RequestType::AddHttpFrontend(_)
        | RequestType::AddHttpFrontendWithPriority(_)
        | RequestType::ReplaceHttpFrontend(_)
        | RequestType::AddTcpFrontend(_)
        | RequestType::AddUdpFrontend(_)
        | RequestType::AddHttpListener(_)
        | RequestType::AddTcpListener(_)
        | RequestType::AddUdpListener(_)
        | RequestType::RemoveHttpFrontend(_)
        | RequestType::RemoveTcpFrontend(_)
        | RequestType::RemoveUdpFrontend(_) => Undo::Full,
        RequestType::ActivateListener(_) if !is_replayed => Undo::Full,
        RequestType::ActivateListener(_)
        | RequestType::RemoveListener(_)
        | RequestType::DeactivateListener(_)
        | RequestType::UpdateHttpListener(_)
        | RequestType::UpdateTcpListener(_)
        | RequestType::UpdateUdpListener(_) => Undo::None,
        _ => return None,
    };
    Some((whole(&object(request)?).to_owned(), undo))
}

/// The listener that the activity `name` belongs to, or the object `name` itself.
pub fn whole(name: &str) -> &str {
    name.trim_start_matches("activity of the ")
}

/// The clusters among `objects`, each with what its hash stands for.
pub fn clusters(objects: &Objects) -> BTreeMap<&str, Vec<&RequestType>> {
    let mut clusters: BTreeMap<&str, Vec<&RequestType>> = BTreeMap::new();
    for request in objects.values() {
        let cluster = match request {
            RequestType::AddCluster(cluster) => Some(&cluster.cluster_id),
            RequestType::AddBackend(backend) => Some(&backend.cluster_id),
            RequestType::AddHttpFrontend(front)
            | RequestType::AddHttpFrontendWithPriority(front) => front.cluster_id.as_ref(),
            RequestType::AddTcpFrontend(front) => Some(&front.cluster_id),
            RequestType::AddUdpFrontend(front) => Some(&front.cluster_id),
            _ => None,
        };
        if let Some(cluster) = cluster {
            clusters.entry(cluster).or_default().push(request);
        }
    }
    clusters
}

/// What a process answers when it is asked for the hashes of its clusters.
pub fn hashes(state: &ConfigState) -> BTreeMap<String, u64> {
    let hashes = state.hash_state().into_iter();
    hashes
        .map(|(cluster, hash)| (cluster.to_string(), hash))
        .collect()
}

/// The listeners that accept traffic in `state`.
pub fn active_listeners(state: &ConfigState) -> BTreeSet<Listener> {
    let http = state.http_listeners.iter().filter(|(_, l)| l.active);
    let https = state.https_listeners.iter().filter(|(_, l)| l.active);
    let tcp = state.tcp_listeners.iter().filter(|(_, l)| l.active);
    let udp = state.udp_listeners.iter().filter(|(_, l)| l.active);
    http.map(|(key, _)| (ListenerType::Http as i32, key.to_owned()))
        .chain(https.map(|(key, _)| (ListenerType::Https as i32, key.to_owned())))
        .chain(tcp.map(|(key, _)| (ListenerType::Tcp as i32, key.to_owned())))
        .chain(udp.map(|(key, _)| (ListenerType::Udp as i32, key.to_owned())))
        .collect()
}

/// A few words on `request`, for the log of a seed and for a failed assertion.
pub fn label(request: &RequestType) -> String {
    let debug = format!("{request:?}");
    let verb = debug.split(['(', ' ']).next().unwrap_or_default();
    match (request, object(request)) {
        (RequestType::UpgradeWorker(worker), _) => format!("{verb}: worker {worker}"),
        (RequestType::ListenerHandoff(step), _) => format!("{verb}: {step:?}"),
        (_, Some(object)) => format!("{verb}: {object}"),
        (_, None) => verb.to_owned(),
    }
}

/// Fail unless `actual` holds what `expected` does, but for the objects of `excused`.
/// Returns what [`differences`] does.
pub fn assert_same(
    who: &str,
    expected: &ConfigState,
    actual: &ConfigState,
    excused: &BTreeSet<String>,
) -> (Objects, Objects) {
    // `Debug` hides what an order holds.
    let show = |object: Option<&RequestType>| {
        object.map(|object| serde_json::to_string(object).expect("an order"))
    };
    let (expected, actual) = differences(expected, actual);
    let names: BTreeSet<&String> = expected.keys().chain(actual.keys()).collect();
    let differences: Vec<String> = names
        .into_iter()
        .filter(|name| !excused.contains(*name))
        .map(|name| {
            format!(
                "{name}: expected {:?}, got {:?}",
                show(expected.get(name)),
                show(actual.get(name))
            )
        })
        .collect();
    assert!(
        differences.is_empty(),
        "{who} has another configuration:\n{}",
        differences.join("\n")
    );
    (expected, actual)
}

/// The HTTP frontends of `state`, in the order of its replay. Those of one position
/// (`files.rs`) answer in that order: the first one that matches wins.
pub fn rules(state: &ConfigState) -> Vec<(SocketAddr, String)> {
    let fronts = state.http_fronts_in_replay_order(None);
    fronts
        .map(|front| (front.address, front.hostname.to_owned()))
        .collect()
}
