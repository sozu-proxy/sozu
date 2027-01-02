//! The objects of a configuration, by name, and what an order does to them.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
};

use sozu_command_lib::{
    certificate::Fingerprint,
    listener_key::ListenerKey,
    proto::command::{
        AddBackend, ListenerType, RemoveBackend, ReplaceHttpFrontend, SocketAddress,
        request::RequestType,
    },
    state::ConfigState,
};
use sozu_sim::certificates::{LEAVES, Offer, leaf_called, leaf_of};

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
        && expirations(one) == expirations(other)
}

/// The dates that orders gave to the certificates of `state`, instead of their own.
fn expirations(state: &ConfigState) -> BTreeMap<(SocketAddr, Fingerprint), i64> {
    let places = state.certificates.keys();
    places
        .flat_map(|address| {
            let entries = state.ordered_certificate_entries(*address).into_iter();
            entries.filter_map(|(leaf, _, given)| Some(((*address, leaf), given.expired_at?)))
        })
        .collect()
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
                RequestType::AddHttpsListener(listener) => listener.active = false,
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
    if let Some((kind, key)) = listener_of(request) {
        let kind = ListenerType::try_from(kind).expect("a type of listener");
        let listener = format!("{kind:?} listener {key}");
        let activity = format!("activity of the {listener}");
        return match request {
            RequestType::ActivateListener(_) | RequestType::DeactivateListener(_) => {
                vec![activity]
            }
            RequestType::UpdateHttpListener(_)
            | RequestType::UpdateHttpsListener(_)
            | RequestType::UpdateTcpListener(_)
            | RequestType::UpdateUdpListener(_) => vec![listener],
            _ => vec![activity, listener],
        };
    }
    match request {
        RequestType::AddCluster(cluster) | RequestType::AddClusterWithRequestLatency(cluster) => {
            vec![format!("cluster {}", cluster.cluster_id)]
        }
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
        RequestType::AddHttpsFrontend(front)
        | RequestType::AddHttpsFrontendWithPriority(front)
        | RequestType::RemoveHttpsFrontend(front)
        | RequestType::ReplaceHttpsFrontend(ReplaceHttpFrontend {
            frontend: front, ..
        }) => vec![format!("Https frontend {front}")],
        RequestType::AddCertificate(add) => {
            let leaf = Offer::of(&add.certificate, None).leaf;
            vec![certificate(add.address, leaf)]
        }
        RequestType::RemoveCertificate(remove) => {
            vec![certificate(
                remove.address,
                leaf_called(&remove.fingerprint),
            )]
        }
        RequestType::ReplaceCertificate(replace) => {
            let old = leaf_called(&replace.old_fingerprint);
            let new = Offer::of(&replace.new_certificate, None).leaf;
            [old, new]
                .map(|leaf| certificate(replace.address, leaf))
                .into()
        }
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
        _ => Vec::new(),
    }
}

/// The name of a certificate, one of [`LEAVES`], at the `address` of a listener.
fn certificate(address: SocketAddress, leaf: usize) -> String {
    let (label, address) = (LEAVES[leaf].label, SocketAddr::from(address));
    format!("certificate {label} at {address}")
}

/// Whether `request` has the workers open a listening socket, or close it.
pub fn opens_or_closes(request: &RequestType) -> bool {
    matches!(
        request,
        RequestType::ActivateListener(_) | RequestType::DeactivateListener(_)
    )
}

/// The listener that `request` changes.
pub fn listener_of(request: &RequestType) -> Option<Listener> {
    let key = |address| ListenerKey::from(SocketAddr::from(address));
    Some(match request {
        RequestType::AddHttpListener(config) => (ListenerType::Http.into(), config.listener_key()),
        RequestType::AddHttpsListener(config) => {
            (ListenerType::Https.into(), config.listener_key())
        }
        RequestType::AddTcpListener(config) => (ListenerType::Tcp.into(), config.listener_key()),
        RequestType::AddUdpListener(config) => (ListenerType::Udp.into(), config.listener_key()),
        RequestType::UpdateHttpListener(patch) => (ListenerType::Http.into(), key(patch.address)),
        RequestType::UpdateHttpsListener(patch) => (ListenerType::Https.into(), key(patch.address)),
        RequestType::UpdateTcpListener(patch) => (ListenerType::Tcp.into(), key(patch.address)),
        RequestType::UpdateUdpListener(patch) => (ListenerType::Udp.into(), key(patch.address)),
        RequestType::RemoveListener(remove) => (remove.proxy, remove.listener_key()),
        RequestType::ActivateListener(activate) => (activate.proxy, activate.listener_key()),
        RequestType::DeactivateListener(deactivate) => {
            (deactivate.proxy, deactivate.listener_key())
        }
        _ => return None,
    })
}

/// The type and the address of the listeners that have the frontend or the certificate that
/// `request` changes.
pub fn listened_at(request: &RequestType) -> Option<(i32, SocketAddr)> {
    let (kind, address) = match request {
        RequestType::AddHttpFrontend(front)
        | RequestType::AddHttpFrontendWithPriority(front)
        | RequestType::RemoveHttpFrontend(front)
        | RequestType::ReplaceHttpFrontend(ReplaceHttpFrontend {
            frontend: front, ..
        }) => (ListenerType::Http, front.address),
        RequestType::AddHttpsFrontend(front)
        | RequestType::AddHttpsFrontendWithPriority(front)
        | RequestType::RemoveHttpsFrontend(front)
        | RequestType::ReplaceHttpsFrontend(ReplaceHttpFrontend {
            frontend: front, ..
        }) => (ListenerType::Https, front.address),
        RequestType::AddCertificate(add) => (ListenerType::Https, add.address),
        RequestType::RemoveCertificate(remove) => (ListenerType::Https, remove.address),
        RequestType::ReplaceCertificate(replace) => (ListenerType::Https, replace.address),
        RequestType::AddTcpFrontend(front) | RequestType::RemoveTcpFrontend(front) => {
            (ListenerType::Tcp, front.address)
        }
        RequestType::AddUdpFrontend(front) | RequestType::RemoveUdpFrontend(front) => {
            (ListenerType::Udp, front.address)
        }
        _ => return None,
    };
    Some((kind.into(), address.into()))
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
        | RequestType::AddHttpsFrontend(_)
        | RequestType::AddHttpsFrontendWithPriority(_)
        | RequestType::ReplaceHttpsFrontend(_)
        | RequestType::AddTcpFrontend(_)
        | RequestType::AddUdpFrontend(_)
        | RequestType::AddHttpListener(_)
        | RequestType::AddHttpsListener(_)
        | RequestType::AddTcpListener(_)
        | RequestType::AddUdpListener(_)
        | RequestType::RemoveHttpFrontend(_)
        | RequestType::RemoveHttpsFrontend(_)
        | RequestType::RemoveTcpFrontend(_)
        | RequestType::RemoveUdpFrontend(_) => Undo::Full,
        RequestType::ActivateListener(_) if !is_replayed => Undo::Full,
        RequestType::ActivateListener(_)
        | RequestType::RemoveListener(_)
        | RequestType::DeactivateListener(_)
        | RequestType::UpdateHttpListener(_)
        | RequestType::UpdateHttpsListener(_)
        | RequestType::UpdateTcpListener(_)
        | RequestType::UpdateUdpListener(_) => Undo::None,
        _ => return None,
    };
    Some((whole(&object(request)?).to_owned(), undo))
}

/// Whether `request` removes a frontend of `cluster`.
pub fn removes_a_frontend_of(request: &RequestType, cluster: &str) -> bool {
    match request {
        RequestType::RemoveHttpFrontend(front) | RequestType::RemoveHttpsFrontend(front) => {
            front.cluster_id.as_deref() == Some(cluster)
        }
        RequestType::RemoveTcpFrontend(front) => front.cluster_id == cluster,
        RequestType::RemoveUdpFrontend(front) => front.cluster_id == cluster,
        _ => false,
    }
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
            RequestType::AddCluster(cluster)
            | RequestType::AddClusterWithRequestLatency(cluster) => Some(&cluster.cluster_id),
            RequestType::AddBackend(backend) => Some(&backend.cluster_id),
            RequestType::AddHttpFrontend(front)
            | RequestType::AddHttpFrontendWithPriority(front)
            | RequestType::AddHttpsFrontend(front)
            | RequestType::AddHttpsFrontendWithPriority(front) => front.cluster_id.as_ref(),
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

/// The listeners of `state`, and whether each accepts traffic.
pub fn listeners(state: &ConfigState) -> BTreeMap<Listener, bool> {
    let http = state.http_listeners.iter();
    let https = state.https_listeners.iter();
    let tcp = state.tcp_listeners.iter();
    let udp = state.udp_listeners.iter();
    http.map(|(key, l)| ((ListenerType::Http.into(), key.to_owned()), l.active))
        .chain(https.map(|(key, l)| ((ListenerType::Https.into(), key.to_owned()), l.active)))
        .chain(tcp.map(|(key, l)| ((ListenerType::Tcp.into(), key.to_owned()), l.active)))
        .chain(udp.map(|(key, l)| ((ListenerType::Udp.into(), key.to_owned()), l.active)))
        .collect()
}

/// The listeners that accept traffic in `state`.
pub fn active_listeners(state: &ConfigState) -> BTreeSet<Listener> {
    let active = listeners(state)
        .into_iter()
        .filter(|(_, is_active)| *is_active);
    active.map(|(listener, _)| listener).collect()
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

/// The HTTP and HTTPS frontends of `state` in the order of its replay, then its certificates in
/// theirs. Of the frontends of one position (`files.rs`), the first one that matches wins, and
/// of the certificates that expire together, the last one.
pub fn rules(state: &ConfigState) -> Vec<(SocketAddr, String)> {
    let fronts = state.http_fronts_in_replay_order(None);
    let fronts = fronts.chain(state.https_fronts_in_replay_order(None));
    let places: BTreeSet<SocketAddr> = state.certificates.keys().copied().collect();
    let certificates = places.into_iter().flat_map(|address| {
        let entries = state.ordered_certificate_entries(address).into_iter();
        entries.map(move |(leaf, ..)| (address, certificate(address.into(), leaf_of(&leaf))))
    });
    fronts
        .map(|front| (front.address, front.hostname.to_owned()))
        .chain(certificates)
        .collect()
}
