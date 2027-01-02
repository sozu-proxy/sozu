use std::{
    borrow::Cow,
    collections::{
        BTreeMap, BTreeSet, HashMap, HashSet, btree_map::Entry as BTreeMapEntry,
        hash_map::DefaultHasher,
    },
    fmt,
    fs::File,
    hash::{Hash, Hasher},
    io::{BufWriter, Write},
    net::SocketAddr,
};

use prost::{Message, UnknownEnumValue};

use crate::{
    ObjectKind,
    certificate::{CertificateError, Fingerprint, IgnoredBlocks, calculate_fingerprint},
    config::{
        h2_stream_read_grace_maximum, validate_answer_policy, validate_sni_pattern,
        validate_weighted_clusters,
    },
    listener_key::{InterfaceError, ListenerKey, validate_listener_interface},
    proto::{
        command::{
            ActivateListener, AddBackend, AddCertificate, CertificateAndKey, Cluster,
            ClusterInformation, CustomHttpAnswers, DeactivateListener, ForwardedHeaders,
            FrontendFilters, HealthCheckConfig, HealthChecksList, HstsConfig, HttpListenerConfig,
            HttpsListenerConfig, InitialState, ListedFrontends, ListenerType, ListenersList,
            LoadMetric, OnError, PathRule, ProxyProtocolTrustedSources, QueryCertificatesFilters,
            RemoveBackend, RemoveCertificate, RemoveListener, ReplaceCertificate,
            ReplaceHttpFrontend, Request, RequestCounts, RequestHttpFrontend, RequestTcpFrontend,
            RequestUdpFrontend, RulePosition, SetProtectedHealthCheck, SocketAddress,
            TcpListenerConfig, UdpListenerConfig, UpdateHttpListenerConfig,
            UpdateHttpsListenerConfig, UpdateTcpListenerConfig, UpdateUdpListenerConfig,
            WorkerRequest, request::RequestType,
        },
        display::format_request_type,
    },
    response::{Backend, HttpFrontend, TcpFrontend, UdpFrontend},
    tags::{ClusterTagFold, ClusterTags},
    trusted_sources::TrustedSources,
};

/// To use throughout Sōzu
///
/// `Arc`, not `Rc`, although each worker is single-threaded: embedders keep
/// [`ConfigState`] and the `response` types behind locks shared across
/// threads (a multi-threaded tokio runtime, axum extensions), so they must
/// stay `Send + Sync`. The assertion below holds that contract.
pub type ClusterId = std::sync::Arc<str>;

// Public contract: every type carrying a `ClusterId` stays `Send + Sync`.
// Switching the alias to `Rc<str>` fails to compile here rather than in an
// embedder's build.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ClusterId>();
    assert_send_sync::<ConfigState>();
    assert_send_sync::<StateError>();
    assert_send_sync::<crate::response::HttpFrontend>();
    assert_send_sync::<crate::response::TcpFrontend>();
    assert_send_sync::<crate::response::UdpFrontend>();
    assert_send_sync::<crate::response::Backend>();
};

/// Build the unambiguous inverse of a mutating request.
///
/// The main process and each worker use the same inverse to restore their
/// respective [`ConfigState`] when no runtime worker accepts a command. Only
/// verbs whose prior value is fully determined by the request are covered.
/// Upserts, listener updates, cluster removals, frontend replacements, and
/// certificate mutations need a snapshot of the displaced value and therefore
/// return `None`.
pub fn rollback_request(request: &RequestType) -> Option<Request> {
    let inverse = match request {
        RequestType::AddHttpListener(config) => RequestType::RemoveListener(RemoveListener {
            interface: config.interface.clone(),
            address: config.address,
            proxy: ListenerType::Http.into(),
        }),
        RequestType::AddHttpsListener(config)
        | RequestType::AddHttpsListenerWithClientAuth(config) => {
            RequestType::RemoveListener(RemoveListener {
                interface: config.interface.clone(),
                address: config.address,
                proxy: ListenerType::Https.into(),
            })
        }
        RequestType::AddTcpListener(config) => RequestType::RemoveListener(RemoveListener {
            interface: config.interface.clone(),
            address: config.address,
            proxy: ListenerType::Tcp.into(),
        }),
        RequestType::AddUdpListener(config) => RequestType::RemoveListener(RemoveListener {
            interface: config.interface.clone(),
            address: config.address,
            proxy: ListenerType::Udp.into(),
        }),
        RequestType::AddHttpFrontend(front)
        | RequestType::AddHttpFrontendWithSilentClose(front)
        | RequestType::AddHttpFrontendWithAnswer(front)
        | RequestType::AddHttpFrontendWithPriority(front)
        | RequestType::AddHttpFrontendWithExtendedRedirect(front)
        | RequestType::AddHttpFrontendWithWeightedClusters(front)
        | RequestType::AddHttpFrontendWithHeaderPredicates(front) => {
            RequestType::remove_http_frontend(front.clone())
        }
        RequestType::AddHttpsFrontend(front)
        | RequestType::AddHttpsFrontendWithSilentClose(front)
        | RequestType::AddHttpsFrontendWithAnswer(front)
        | RequestType::AddHttpsFrontendWithPriority(front)
        | RequestType::AddHttpsFrontendWithExtendedRedirect(front)
        | RequestType::AddHttpsFrontendWithWeightedClusters(front)
        | RequestType::AddHttpsFrontendWithHeaderPredicates(front) => {
            RequestType::remove_https_frontend(front.clone())
        }
        RequestType::AddTcpFrontend(front) => RequestType::RemoveTcpFrontend(front.clone()),
        RequestType::AddUdpFrontend(front) => RequestType::RemoveUdpFrontend(front.clone()),
        _ => return None,
    };
    Some(inverse.into())
}

/// The object an inverse of [`rollback_request`] or [`ConfigState::rollback_for`]
/// acts on, spelled the way [`ConfigState::dispatch`] identifies it.
///
/// Two inverses with the same key can undo each other's work when they run in
/// an order other than newest first, so the main process runs them as a stack
/// per key. Two inverses with different keys never touch the same entry of
/// the state and may run in any order. The key of an order's inverse is the
/// key of the order itself, since an add and the removal of what it added
/// name one object, and so does a replacement:
///
/// - an HTTP or HTTPS frontend is its route key, which names no cluster (a
///   key freed by one cluster's removal can be taken by another);
/// - a TCP frontend is its `(address, sni, alpn)` identity in canonical form,
///   again across clusters, as `tcp_frontend_matches` and the listener-wide
///   scan of `add_tcp_frontend` compare it;
/// - a UDP frontend is its address alone, since a UDP listener address is the
///   whole routing key and one frontend holds it across every cluster;
/// - a listener, and its activation flag, is its type and `address%interface`.
///
/// `None` for a request that is not such an inverse.
pub fn rollback_key(inverse: &Request) -> Option<String> {
    let key = match inverse.request_type.as_ref()? {
        RequestType::AddHttpFrontend(front)
        | RequestType::AddHttpFrontendWithSilentClose(front)
        | RequestType::AddHttpFrontendWithAnswer(front)
        | RequestType::AddHttpFrontendWithPriority(front)
        | RequestType::AddHttpFrontendWithExtendedRedirect(front)
        | RequestType::AddHttpFrontendWithWeightedClusters(front)
        | RequestType::AddHttpFrontendWithHeaderPredicates(front)
        | RequestType::RemoveHttpFrontend(front)
        | RequestType::RemoveHttpFrontendWithHeaderPredicates(front)
        | RequestType::ReplaceHttpFrontend(ReplaceHttpFrontend {
            frontend: front, ..
        })
        | RequestType::ReplaceHttpFrontendWithWeightedClusters(ReplaceHttpFrontend {
            frontend: front,
            ..
        }) => {
            format!("http-frontend:{front}")
        }
        RequestType::AddHttpsFrontend(front)
        | RequestType::AddHttpsFrontendWithSilentClose(front)
        | RequestType::AddHttpsFrontendWithAnswer(front)
        | RequestType::AddHttpsFrontendWithPriority(front)
        | RequestType::AddHttpsFrontendWithExtendedRedirect(front)
        | RequestType::AddHttpsFrontendWithWeightedClusters(front)
        | RequestType::AddHttpsFrontendWithHeaderPredicates(front)
        | RequestType::RemoveHttpsFrontend(front)
        | RequestType::RemoveHttpsFrontendWithHeaderPredicates(front)
        | RequestType::ReplaceHttpsFrontend(ReplaceHttpFrontend {
            frontend: front, ..
        })
        | RequestType::ReplaceHttpsFrontendWithWeightedClusters(ReplaceHttpFrontend {
            frontend: front,
            ..
        }) => {
            format!("https-frontend:{front}")
        }
        RequestType::AddTcpFrontend(front) | RequestType::RemoveTcpFrontend(front) => {
            let address: SocketAddr = front.address.into();
            let sni = front.sni.as_deref().map(str::to_ascii_lowercase);
            let alpn = canonical_tcp_alpn(&front.alpn);
            format!("tcp-frontend:{address}|{sni:?}|{alpn:?}")
        }
        RequestType::AddUdpFrontend(front) | RequestType::RemoveUdpFrontend(front) => {
            let address: SocketAddr = front.address.into();
            format!("udp-frontend:{address}")
        }
        RequestType::RemoveListener(remove) => {
            let proxy = ListenerType::try_from(remove.proxy).ok()?;
            listener_rollback_key(proxy, &remove.listener_key())
        }
        RequestType::DeactivateListener(deactivate) => {
            let proxy = ListenerType::try_from(deactivate.proxy).ok()?;
            listener_rollback_key(proxy, &deactivate.listener_key())
        }
        _ => return None,
    };
    Some(key)
}

fn listener_rollback_key(proxy: ListenerType, key: &ListenerKey) -> String {
    format!("listener:{proxy:?}:{key}")
}

/// What takes an order back: its inverse and, when the order removes or replaces an HTTP
/// or HTTPS frontend, the place that this frontend had among the others.
///
/// [`ConfigState::undo_for`] makes one before the order, and [`ConfigState::undo`]
/// applies it. The inverse alone puts the frontend behind every other one (of its
/// priority, for a replacement that changed it), and the place of a frontend decides
/// whether its rule answers a request ([`ConfigState::http_fronts_order`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Undo {
    /// The inverse, which a worker takes like any other order.
    #[serde(flatten)]
    pub request: Request,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    place: Option<FrontendPlace>,
}

/// An order that has no place to give back.
impl From<Request> for Undo {
    fn from(request: Request) -> Self {
        Self {
            request,
            place: None,
        }
    }
}

impl Undo {
    /// The cluster `cluster_id` was removed, with its frontends. If this takes back the
    /// replacement of one of them, it no longer gives that frontend back: it removes the
    /// one that took its route, which nobody holds but the state that accepted the
    /// replacement. Anything else is left as it is.
    pub fn drop_replaced_frontend_of(&mut self, cluster_id: &str) {
        let (replace, remove): (_, fn(RequestHttpFrontend) -> RequestType) =
            match &self.request.request_type {
                Some(RequestType::ReplaceHttpFrontend(replace)) => {
                    (replace, RequestType::remove_http_frontend)
                }
                Some(RequestType::ReplaceHttpsFrontend(replace)) => {
                    (replace, RequestType::remove_https_frontend)
                }
                // A frontend with weighted clusters comes back whole: only the share of
                // the removed one has nowhere to go, and answers 503.
                _ => return,
            };
        if replace.frontend.cluster_id.as_deref() != Some(cluster_id) {
            return;
        }
        // In the inverse, the current cluster is the one of the frontend that took the
        // route.
        let removal = remove(RequestHttpFrontend {
            cluster_id: replace
                .current_cluster_id
                .to_owned()
                .filter(|current| !current.is_empty()),
            ..replace.frontend.to_owned()
        });
        *self = Self::from(Request::from(removal));
    }
}

/// Whether `stored` routes to `cluster_id`, or to no cluster if that is empty: a client
/// can send an empty one for none.
fn is_routed_to(stored: &HttpFrontend, cluster_id: &str) -> bool {
    if cluster_id.is_empty() {
        stored.clusters().all(str::is_empty)
    } else {
        stored.routes_to(cluster_id)
    }
}

/// Whether `order`, which names a frontend by its route key, is about `stored`: they
/// have a cluster in common, or neither has any. The route key names no cluster, so an
/// order given late can find the frontend of another one there. One cluster of a
/// frontend that has several names it as well as them all (sozu-proxy/sozu#2009).
fn is_about(order: &RequestHttpFrontend, stored: &HttpFrontend) -> bool {
    let mut named = order
        .clusters()
        .filter(|cluster_id| !cluster_id.is_empty())
        .peekable();
    if named.peek().is_none() {
        return is_routed_to(stored, "");
    }
    named.any(|cluster_id| is_routed_to(stored, cluster_id))
}

/// The stored frontend that `replace` may replace: the one under its route key, if it
/// routes to a cluster of the new one already ([`is_about`]), or to the cluster that the
/// order names as the current one ([`is_routed_to`]).
fn replaceable<'a>(
    fronts: &'a BTreeMap<String, HttpFrontend>,
    replace: &ReplaceHttpFrontend,
) -> Option<&'a HttpFrontend> {
    fronts.get(&replace.frontend.to_string()).filter(|stored| {
        let current = replace.current_cluster_id.as_deref();
        is_about(&replace.frontend, stored)
            || current.is_some_and(|current| is_routed_to(stored, current))
    })
}

/// The numbers that placed a frontend in a [`ConfigState`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct FrontendPlace {
    /// `None` in a state that an older release wrote, and that numbered nothing.
    arrival: Option<u64>,
    /// The number of each regex segment that its hostname crosses.
    segments: BTreeMap<String, u64>,
}

/// Why a UDP cluster and a backend with a `unix_path` never meet in the state.
const UDP_UNIX_BACKEND_REFUSED: &str = "a UDP cluster cannot use unix_path backends";

#[derive(thiserror::Error)]
pub enum StateError {
    #[error("Request came in empty")]
    EmptyRequest,
    #[error("dispatching this request did not bring any change to the state")]
    NoChange,
    #[error("State can not handle this request")]
    UndispatchableRequest,
    #[error("Did not find {kind:?} with address or id_bytes={}", .id.len())]
    NotFound { kind: ObjectKind, id: String },
    #[error(
        "{kind:?} with id_bytes={} already exists; remove it first, or apply the corresponding update if the object supports one, instead of re-adding it",
        .id.len()
    )]
    Exists { kind: ObjectKind, id: String },
    /// The object belongs to a cluster the state does not hold, never added
    /// or already removed. A backend belongs to its cluster
    /// (`ConfigState::add_backend`), so it is refused rather than stored
    /// without one. Per `doc/observability.md` a cluster identifier is
    /// protected material in error text: `Display`/`Debug` render only its
    /// length, and the raw field stays lossless for callers.
    #[error(
        "{kind:?} names a cluster that does not exist (cluster_id_bytes={}); add the cluster first",
        .cluster_id.len()
    )]
    ClusterNotFound {
        kind: ObjectKind,
        cluster_id: String,
    },
    /// The cluster to remove shares the requests of HTTP or HTTPS frontends with
    /// others (`weighted_clusters`, sozu-proxy/sozu#2009). Its removal would
    /// either take their routes from the other clusters, or give its share to
    /// them: the frontends change first. `cluster_id` is protected material in
    /// error text, as in [`Self::ClusterNotFound`].
    #[error(
        "the cluster (cluster_id_bytes={}) is one of the weighted clusters of {frontends} \
         frontend(s): replace or remove them first, a weight of 0 is not enough",
        .cluster_id.len()
    )]
    ClusterSharesFrontends {
        cluster_id: String,
        frontends: usize,
    },
    #[error("Wrong field value: {0}")]
    WrongFieldValue(UnknownEnumValue),
    #[error("Could not add certificate: error_kind={}", certificate_error_kind(.0))]
    AddCertificate(CertificateError),
    #[error("Could not remove certificate: fingerprint_bytes={}", .0.len())]
    RemoveCertificate(String),
    #[error("Could not replace certificate: error_bytes={}", .0.len())]
    ReplaceCertificate(String),
    #[error("Could not convert frontend: frontend_bytes={} error_bytes={}", .frontend.len(), .error.len())]
    FrontendConversion { frontend: String, error: String },
    #[error("Could not write state to file: io_kind={:?} os_code={:?}", .0.kind(), .0.raw_os_error())]
    FileError(std::io::Error),
    #[error("Invalid value for field '{field}': {reason}")]
    InvalidValue {
        field: &'static str,
        reason: &'static str,
    },
    /// Mirrors the worker's `ProxyError::InvalidTcpFrontend`
    /// (`crates/proto/src/tcp.rs`): the master rejects an `AddTcpFrontend` for the
    /// same reasons `validate_new_tcp_front` would, so a route never lands
    /// in `ConfigState` only to be NACKed by every worker on the next
    /// fan-out (sozu-proxy/sozu#1290).
    #[error("invalid TCP frontend for address {address}: reason_bytes={}", .reason.len())]
    InvalidTcpFrontend { address: SocketAddr, reason: String },
    /// A UDP listener address is the WHOLE routing key. A datagram carries no
    /// SNI, no `Host` header and no path, so no attribute of an incoming
    /// datagram could pick between two frontends bound to one address --
    /// which is why this is not an unimplemented feature but an unanswerable
    /// question, and why TCP legitimately hosts several frontends per address
    /// while UDP cannot. The worker agrees by construction:
    /// `UdpProxy::add_udp_front` (`crates/proto/src/udp.rs`) overwrites
    /// `listener.cluster_id` and the listener's tags, and
    /// `cluster_for_listener` maps one listener token to exactly one cluster.
    ///
    /// `current_cluster_id` and `current_tags` name the frontend already
    /// holding `address`, so a caller matching this variant can tell the
    /// operator which frontend to remove first. Per `doc/observability.md`'s
    /// sensitive-value logging boundary a cluster identifier and a frontend's
    /// tags are protected material in error text, so the `Display`/`Debug`
    /// projection renders only the address and bounded metadata; the raw
    /// fields stay lossless for callers, exactly as that boundary specifies.
    #[error(
        "UDP frontend address {address} is already claimed by another frontend: \
         cluster_id_bytes={} current_cluster_id_bytes={} current_tag_count={}",
        .cluster_id.len(),
        .current_cluster_id.len(),
        .current_tags.len()
    )]
    UdpFrontendAddressTaken {
        address: SocketAddr,
        cluster_id: ClusterId,
        current_cluster_id: ClusterId,
        current_tags: BTreeMap<String, String>,
    },
    /// The `interface` of an added listener is not a valid interface name, or
    /// the platform cannot bind a socket to an interface.
    #[error("invalid listener interface: {0}")]
    ListenerInterface(InterfaceError),
    /// An `Update*Listener` patch names its listener by address only, and
    /// several listeners share that address on different interfaces.
    #[error(
        "{count} listeners share the address {address} on different interfaces; an update \
         patch cannot tell them apart: remove and re-add the one to change"
    )]
    AmbiguousListenerAddress { address: SocketAddr, count: usize },
}

/// Refuse a listener whose interface is not a valid name on this platform, so
/// its key always round-trips through its text form (`ListenerKey`).
fn validated_listener_key(key: ListenerKey) -> Result<ListenerKey, StateError> {
    if let Some(interface) = &key.interface {
        validate_listener_interface(interface).map_err(StateError::ListenerInterface)?;
    }
    Ok(key)
}

/// Whether none of `listeners` is at `address`, whatever its interface.
fn is_absent<T>(listeners: &BTreeMap<ListenerKey, T>, address: SocketAddress) -> bool {
    let address = SocketAddr::from(address);
    !listeners.keys().any(|key| key.address == address)
}

/// The one listener an update patch names by `address`: the patch carries no
/// interface, so it applies when exactly one listener sits on that address,
/// whatever its interface, and is refused when several do.
fn listener_key_for_update<V>(
    listeners: &BTreeMap<ListenerKey, V>,
    address: SocketAddr,
    kind: ObjectKind,
) -> Result<ListenerKey, StateError> {
    let mut matching = listeners.keys().filter(|key| key.address == address);
    let Some(first) = matching.next() else {
        return Err(StateError::NotFound {
            kind,
            id: address.to_string(),
        });
    };
    let others = matching.count();
    if others > 0 {
        return Err(StateError::AmbiguousListenerAddress {
            address,
            count: others + 1,
        });
    }
    Ok(first.clone())
}

impl fmt::Debug for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StateError({self})")
    }
}

fn certificate_error_kind(error: &CertificateError) -> &'static str {
    match error {
        CertificateError::ParsePEMCertificate(_) => "parse_pem_certificate",
        CertificateError::ParseX509Certificate(_) => "parse_x509_certificate",
        CertificateError::InvalidTlsVersion(_) => "invalid_tls_version",
        CertificateError::InvalidFingerprint(_) => "invalid_fingerprint",
        CertificateError::LoadFile { .. } => "load_file",
        CertificateError::DecodeError(_) => "decode_error",
    }
}

/// Why a cluster may not both name an affinity header or cookie and serve a
/// TCP frontend.
const TCP_CLUSTER_AFFINITY_KEY: &str = "a TCP frontend always keys on the client source IP: \
    affinity_header and affinity_cookie apply to HTTP/HTTPS clusters only";

/// Runtime selection metadata attached to one stored TLS certificate.
///
/// The certificate material remains in [`ConfigState::certificates`] so its
/// public map type and every command protobuf stay unchanged. This sidecar is
/// serialized with `ConfigState`: SaveState request generation, main-process
/// upgrades and worker bootstrap can therefore retain an operator-provided
/// expiration and the insertion order used to break equal-expiration ties.
///
/// Adding this public type and [`ConfigState::certificate_metadata`] is a Rust
/// source compatibility change for downstream exhaustive `ConfigState`
/// literals. Serialized states written before the field existed remain
/// readable because the sidecar defaults to empty.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CertificateMetadata {
    pub expired_at: Option<i64>,
    pub insertion_order: u64,
}

/// Metadata for every certificate on one listener address.
///
/// The serialized representation is transparently the fingerprint map. The
/// private `next_order` cache is never trusted across deserialization; the
/// first state-changing certificate mutation normalizes a legacy/partial
/// index, then ordinary replay appends subsequent certificates in O(1).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CertificateMetadataIndex {
    entries: HashMap<Fingerprint, CertificateMetadata>,
    #[serde(skip)]
    next_order: Option<u64>,
}

impl PartialEq for CertificateMetadataIndex {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl Eq for CertificateMetadataIndex {}

/// The `ConfigState` represents the state of Sōzu's business, which is to forward traffic
/// from frontends to backends. Hence, it contains all details about:
///
/// - listeners (socket addresses, for TCP and HTTP connections)
/// - frontends (bind to a listener)
/// - backends (to forward connections to)
/// - clusters (routing rules from frontends to backends)
/// - TLS certificates
///
/// Two states are equal when they hold the same objects and replay their HTTP
/// and HTTPS frontends in the same order; see the `PartialEq` impl.
#[derive(Default, Clone, Serialize, Deserialize)]
pub struct ConfigState {
    pub clusters: BTreeMap<ClusterId, Cluster>,
    pub backends: BTreeMap<ClusterId, Vec<Backend>>,
    /// listener key (address, plus interface when bound) -> HTTP listener
    pub http_listeners: BTreeMap<ListenerKey, HttpListenerConfig>,
    /// listener key -> HTTPS listener
    pub https_listeners: BTreeMap<ListenerKey, HttpsListenerConfig>,
    /// listener key -> TCP listener
    pub tcp_listeners: BTreeMap<ListenerKey, TcpListenerConfig>,
    /// listener key -> UDP listener
    pub udp_listeners: BTreeMap<ListenerKey, UdpListenerConfig>,
    /// HTTP frontends, indexed by a summary of each front's address;hostname;path, for uniqueness.
    /// For example: `"0.0.0.0:8080;lolcatho.st;P/api"`
    pub http_fronts: BTreeMap<String, HttpFrontend>,
    /// indexed by (address, hostname, path)
    pub https_fronts: BTreeMap<String, HttpFrontend>,
    /// The arrival number of each frontend of `http_fronts`, under its route
    /// key: a frontend added later has a higher number. A worker appends the
    /// rules it receives, and the `PRE` rules of an address, its `POST` rules
    /// and the path rules of one of its hostnames each answer in that order,
    /// so a worker built from this state must receive them in the order the
    /// running ones did. [`Self::http_fronts_in_replay_order`] sorts by these
    /// numbers, and [`Self::produce_initial_state`] and
    /// [`Self::write_requests_to_file`] follow it.
    ///
    /// Mutations must go through [`Self::dispatch`], or through [`Self::undo`],
    /// which gives a removed frontend its number back. A state written by an
    /// older release numbers nothing: its frontends are replayed in key
    /// order, ahead of the frontends added since. The numbers are not
    /// configuration: [`Self::hash_state`] and `==` leave them out, and a state
    /// rebuilt from the replay numbers the same frontends differently.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub http_fronts_order: BTreeMap<String, u64>,
    /// The arrival numbers of `https_fronts`, as `http_fronts_order` holds
    /// those of `http_fronts`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub https_fronts_order: BTreeMap<String, u64>,
    /// The arrival number of each regex hostname segment the routing trie of
    /// an address holds for the trie rules of `http_fronts`, under
    /// `address;segment`, where the segment is a hostname read from one of its
    /// regex labels to its end (`regex_segments`): `/app[0-9]+/.example.com`
    /// for that hostname, and for `admin./app[0-9]+/.example.com` too, since
    /// the trie keeps one entry for both. A trie node tries its regex segments
    /// in the order they entered it, so a worker built from this state must
    /// create them in that order ([`Self::http_fronts_in_replay_order`]).
    ///
    /// A segment gets the number of the frontend whose add created it, when no
    /// trie rule of the address crossed it yet, and loses it with the last trie
    /// rule crossing it, as the trie prunes the entry: one created again takes
    /// the end of its list. A state written by an older release numbers no
    /// segment, and its segments are replayed where that release replayed
    /// them. The first add or removal of a trie rule with a regex label numbers
    /// them all in that order, once, ahead of every segment created since
    /// (`number_inherited_segments`), so that a hostname joining or leaving one
    /// later moves it no more than it moves the trie entry. Like
    /// `http_fronts_order`, the numbers are not configuration:
    /// [`Self::hash_state`] leaves them out, and `==` compares the replay order
    /// they give.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub http_regex_segments_order: BTreeMap<String, u64>,
    /// The numbers of the regex hostname segments of `https_fronts`, as
    /// `http_regex_segments_order` holds those of `http_fronts`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub https_regex_segments_order: BTreeMap<String, u64>,
    /// The number of trie rules of `http_fronts` crossing each regex segment,
    /// under the keys of `http_regex_segments_order`, so that a removal
    /// forgets a segment's number when its count reaches zero, with one lookup
    /// per segment of the removed rule, rather than scanning the frontends of
    /// its address. `None` until the first removal of a trie rule with a regex
    /// label counts the rules of `http_fronts`, once; every add and removal
    /// through [`Self::dispatch`] keeps it after that. It is derived from
    /// `http_fronts`: not serialized, so a loaded state counts again, and left
    /// out of `==` and [`Self::hash_state`]. Its keys repeat those of
    /// `http_regex_segments_order`, and take as many bytes.
    #[serde(skip)]
    pub http_regex_segment_rules: Option<HashMap<String, usize>>,
    /// The counts of the regex segments of `https_fronts`, as
    /// `http_regex_segment_rules` holds those of `http_fronts`.
    #[serde(skip)]
    pub https_regex_segment_rules: Option<HashMap<String, usize>>,
    /// The number the next frontend added to `http_fronts` or `https_fronts`
    /// gets, above every number `http_fronts_order`, `https_fronts_order` and
    /// the two regex segment maps hold. Zero in a state that has numbered
    /// nothing yet; a state that holds numbers without it resumes after the
    /// highest one.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub next_front_order: u64,
    pub tcp_fronts: HashMap<ClusterId, Vec<TcpFrontend>>,
    pub udp_fronts: HashMap<ClusterId, Vec<UdpFrontend>>,
    /// TLS certificate material by listener address and leaf fingerprint.
    ///
    /// Mutations must go through [`Self::dispatch`] so
    /// [`Self::certificate_metadata`] remains coherent. The map stays public
    /// for compatibility, but replacing entries directly in memory can
    /// invalidate the sidecar without changing either map's cardinality; that
    /// shape cannot be detected by the O(1) mutation fast path. Deserialized
    /// state is treated as untrusted and normalized on its first successful
    /// certificate mutation.
    pub certificates: HashMap<SocketAddr, HashMap<Fingerprint, CertificateAndKey>>,
    /// Selection metadata for entries in `certificates`, keyed identically.
    ///
    /// A missing or partial sidecar is a valid legacy state. Read paths derive
    /// a deterministic total order and certificate mutations normalize the
    /// affected address only after all fallible validation has succeeded.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub certificate_metadata: HashMap<SocketAddr, CertificateMetadataIndex>,
    /// A census of requests that were received. Name of the request -> number of occurences
    pub request_counts: BTreeMap<String, i32>,
}

/// Every field compares as a derived `PartialEq` would, except the arrival
/// numbers of the frontends and of the regex hostname segments: two states
/// holding the same HTTP (or HTTPS) frontends are equal when they replay them
/// in the same order ([`ConfigState::http_fronts_in_replay_order`]), whatever
/// numbers their histories gave them, and neither `next_front_order` nor the
/// regex segment rule counts, derived from the frontends, are compared.
/// Two states that hold the same frontends but whose regex segments entered
/// the trie in another order replay them differently, and are not equal, even
/// where those segments sit in different trie nodes and their routers answer
/// alike. A state and the state its replay builds, a worker's or a loaded one,
/// number the same frontends differently and are the same state; two states
/// that replay the same frontends in another order are not, since a worker
/// built from each can answer differently. [`ConfigState::hash_state`] leaves
/// the numbers out as well.
///
/// The replay compared is the one of every address together, and it lists the
/// `PRE` rules, and the `POST` rules, of all addresses by arrival. Two states
/// that added the `PRE` (or `POST`) rules of two different addresses in another
/// relative order therefore compare unequal, although each listener holds its
/// own list and their routers answer every request the same way. No production
/// code compares states with `==`: the main process and its workers compare
/// [`ConfigState::hash_state`].
impl PartialEq for ConfigState {
    fn eq(&self, other: &Self) -> bool {
        // Exhaustive, so a field added to the state cannot be left out of `==`.
        let Self {
            clusters,
            backends,
            http_listeners,
            https_listeners,
            tcp_listeners,
            udp_listeners,
            http_fronts,
            https_fronts,
            http_fronts_order,
            https_fronts_order,
            http_regex_segments_order,
            https_regex_segments_order,
            http_regex_segment_rules: _,
            https_regex_segment_rules: _,
            next_front_order: _,
            tcp_fronts,
            udp_fronts,
            certificates,
            certificate_metadata,
            request_counts,
        } = self;
        let equal = *clusters == other.clusters
            && *backends == other.backends
            && *http_listeners == other.http_listeners
            && *https_listeners == other.https_listeners
            && *tcp_listeners == other.tcp_listeners
            && *udp_listeners == other.udp_listeners
            && *tcp_fronts == other.tcp_fronts
            && *udp_fronts == other.udp_fronts
            && *certificates == other.certificates
            && *certificate_metadata == other.certificate_metadata
            && *request_counts == other.request_counts
            // Each replay lists every frontend of its map once, with its
            // route key: equal replays are equal maps replayed in one order.
            && fronts_in_replay_order(http_fronts, http_fronts_order, http_regex_segments_order, None)
                == fronts_in_replay_order(
                    &other.http_fronts,
                    &other.http_fronts_order,
                    &other.http_regex_segments_order,
                    None,
                )
            && fronts_in_replay_order(
                https_fronts,
                https_fronts_order,
                https_regex_segments_order,
                None,
            ) == fronts_in_replay_order(
                &other.https_fronts,
                &other.https_fronts_order,
                &other.https_regex_segments_order,
                None,
            );
        debug_assert!(
            !equal || (*http_fronts == other.http_fronts && *https_fronts == other.https_fronts),
            "equal states hold the same HTTP and HTTPS frontends"
        );
        debug_assert!(
            equal || !std::ptr::eq(self, other),
            "a state is equal to itself"
        );
        equal
    }
}

impl Eq for ConfigState {}

impl std::fmt::Debug for ConfigState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let backends_count = self
            .backends
            .values()
            .map(Vec::len)
            .fold(0usize, usize::saturating_add);
        let tcp_frontends_count = self
            .tcp_fronts
            .values()
            .map(Vec::len)
            .fold(0usize, usize::saturating_add);
        let udp_frontends_count = self
            .udp_fronts
            .values()
            .map(Vec::len)
            .fold(0usize, usize::saturating_add);
        let certificates_count = self
            .certificates
            .values()
            .map(HashMap::len)
            .fold(0usize, usize::saturating_add);

        f.debug_struct("ConfigState")
            .field("clusters_count", &self.clusters.len())
            .field("backend_clusters_count", &self.backends.len())
            .field("backends_count", &backends_count)
            .field("http_listeners_count", &self.http_listeners.len())
            .field("https_listeners_count", &self.https_listeners.len())
            .field("tcp_listeners_count", &self.tcp_listeners.len())
            .field("udp_listeners_count", &self.udp_listeners.len())
            .field("http_frontends_count", &self.http_fronts.len())
            .field("https_frontends_count", &self.https_fronts.len())
            .field("tcp_frontend_clusters_count", &self.tcp_fronts.len())
            .field("tcp_frontends_count", &tcp_frontends_count)
            .field("udp_frontend_clusters_count", &self.udp_fronts.len())
            .field("udp_frontends_count", &udp_frontends_count)
            .field("certificate_addresses_count", &self.certificates.len())
            .field("certificates_count", &certificates_count)
            .field(
                "certificate_metadata_addresses_count",
                &self.certificate_metadata.len(),
            )
            .field("request_counts_count", &self.request_counts.len())
            .finish_non_exhaustive()
    }
}

impl ConfigState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Certificates at `address` in their effective runtime insertion order.
    ///
    /// Legacy or externally deserialized states may have missing, duplicate or
    /// gapped ordinals. They remain readable: entries without metadata sort
    /// first by fingerprint; metadata-bearing entries follow by ordinal and
    /// then fingerprint. The returned ordinals are always normalized to the
    /// contiguous range `0..len`, without mutating `self`.
    pub fn ordered_certificate_entries(
        &self,
        address: SocketAddr,
    ) -> Vec<(Fingerprint, &CertificateAndKey, CertificateMetadata)> {
        let Some(certificates) = self.certificates.get(&address) else {
            return Vec::new();
        };
        let metadata = self.certificate_metadata.get(&address);
        let mut fingerprints: Vec<Fingerprint> =
            certificates.keys().map(ToOwned::to_owned).collect();
        fingerprints.sort_by(|left, right| {
            match (
                metadata.and_then(|index| index.entries.get(left)),
                metadata.and_then(|index| index.entries.get(right)),
            ) {
                (None, None) => left.cmp(right),
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (Some(left_metadata), Some(right_metadata)) => left_metadata
                    .insertion_order
                    .cmp(&right_metadata.insertion_order)
                    .then_with(|| left.cmp(right)),
            }
        });

        fingerprints
            .into_iter()
            .enumerate()
            .filter_map(|(insertion_order, fingerprint)| {
                let certificate = certificates.get(&fingerprint)?;
                let expired_at = metadata
                    .and_then(|index| index.entries.get(&fingerprint))
                    .and_then(|entry| entry.expired_at);
                Some((
                    fingerprint,
                    certificate,
                    CertificateMetadata {
                        expired_at,
                        insertion_order: insertion_order as u64,
                    },
                ))
            })
            .collect()
    }

    /// Replay requests for one listener, ordered exactly as its resolver was
    /// populated and carrying every retained expiration override.
    pub fn certificate_add_requests_for_address(&self, address: SocketAddr) -> Vec<AddCertificate> {
        self.ordered_certificate_entries(address)
            .into_iter()
            .map(|(_, certificate, metadata)| AddCertificate {
                address: SocketAddress::from(address),
                certificate: certificate.to_owned(),
                expired_at: metadata.expired_at,
            })
            .collect()
    }

    /// The HTTP frontends of `address`, or of every address when `None`, in
    /// the order a worker must receive them: the `PRE` rules in the order they
    /// were added, then the trie rules hostname by hostname, each hostname's in
    /// the order they were added and the hostnames with a regex label in the
    /// order their regex segments entered the trie, then the `POST` rules in
    /// the order they were added (`fronts_in_replay_order`,
    /// `crates/command/src/state.rs`).
    ///
    /// A router appends the rules it receives to those of their priority. Within
    /// one priority, its `PRE` list and its `POST` list each answer with their
    /// first match, whatever the hostname, and in the trie a hostname's later
    /// rule can win over an earlier one. A trie node tries its regex segments in
    /// the order they were created (`Router::add_pre_rule`, `Router::add_tree_rule`,
    /// `crates/proto/src/router/mod.rs`; `TrieNode::lookup_recursive`,
    /// `crates/proto/src/router/pattern_trie.rs`). Every replay of the frontends into a
    /// router goes through this or [`Self::https_fronts_in_replay_order`],
    /// never through `http_fronts`, whose iteration order is the route key's.
    pub fn http_fronts_in_replay_order(
        &self,
        address: Option<SocketAddr>,
    ) -> impl Iterator<Item = &HttpFrontend> {
        fronts_in_replay_order(
            &self.http_fronts,
            &self.http_fronts_order,
            &self.http_regex_segments_order,
            address,
        )
        .into_iter()
        .map(|(_, front)| front)
    }

    /// [`Self::http_fronts_in_replay_order`] for the HTTPS frontends.
    pub fn https_fronts_in_replay_order(
        &self,
        address: Option<SocketAddr>,
    ) -> impl Iterator<Item = &HttpFrontend> {
        fronts_in_replay_order(
            &self.https_fronts,
            &self.https_fronts_order,
            &self.https_regex_segments_order,
            address,
        )
        .into_iter()
        .map(|(_, front)| front)
    }

    fn normalized_certificate_metadata_for_address(
        &self,
        address: SocketAddr,
    ) -> CertificateMetadataIndex {
        let entries: HashMap<Fingerprint, CertificateMetadata> = self
            .ordered_certificate_entries(address)
            .into_iter()
            .map(|(fingerprint, _, metadata)| (fingerprint, metadata))
            .collect();
        CertificateMetadataIndex {
            next_order: Some(entries.len() as u64),
            entries,
        }
    }

    fn certificate_metadata_is_trusted(&self, address: SocketAddr) -> bool {
        let certificate_count = self.certificates.get(&address).map_or(0, HashMap::len);
        self.certificate_metadata
            .get(&address)
            .is_some_and(|metadata| {
                metadata.next_order == Some(certificate_count as u64)
                    && metadata.entries.len() == certificate_count
            })
    }

    /// Take the canonical metadata index for an already-validated mutation.
    ///
    /// State built by this process carries a trusted `next_order` cache and
    /// can be reused directly. Deserialized or partial state has no trusted
    /// cache and pays the sorting cost once before the mutation commits.
    fn take_certificate_metadata_for_state_change(
        &mut self,
        address: SocketAddr,
    ) -> CertificateMetadataIndex {
        if self.certificate_metadata_is_trusted(address) {
            self.certificate_metadata
                .remove(&address)
                .expect("trusted metadata index must remain present")
        } else {
            self.normalized_certificate_metadata_for_address(address)
        }
    }

    #[cfg(any(debug_assertions, test))]
    fn normalized_certificate_metadata(&self) -> HashMap<SocketAddr, CertificateMetadataIndex> {
        self.certificates
            .keys()
            .filter_map(|address| {
                let metadata = self.normalized_certificate_metadata_for_address(*address);
                (!metadata.entries.is_empty()).then_some((*address, metadata))
            })
            .collect()
    }

    fn remove_certificate_metadata(
        metadata: &mut CertificateMetadataIndex,
        fingerprint: &Fingerprint,
    ) -> Option<CertificateMetadata> {
        let removed = metadata.entries.remove(fingerprint)?;
        for entry in metadata.entries.values_mut() {
            if entry.insertion_order > removed.insertion_order {
                entry.insertion_order -= 1;
            }
        }
        metadata.next_order = Some(metadata.entries.len() as u64);
        Some(removed)
    }

    fn certificate_add_requests(&self) -> Vec<AddCertificate> {
        let mut addresses: Vec<SocketAddr> = self.certificates.keys().copied().collect();
        addresses.sort_unstable();
        addresses
            .into_iter()
            .flat_map(|address| self.certificate_add_requests_for_address(address))
            .collect()
    }

    /// The listener that `request` changes, under the name that [`rollback_key`]
    /// gives to the inverse of its addition, once this state has accepted it. `None`
    /// for an order on another kind of object.
    ///
    /// Such an order can have no inverse: the activation of a listener that listens
    /// already, a patch, a removal. Once a worker has applied it, the listener is
    /// there, or is gone, whatever became of the older orders.
    pub fn changed_listener(&self, request: &RequestType) -> Option<String> {
        let (proxy, key) = match request {
            RequestType::ActivateListener(activate) => (
                ListenerType::try_from(activate.proxy).ok()?,
                activate.listener_key(),
            ),
            RequestType::DeactivateListener(deactivate) => (
                ListenerType::try_from(deactivate.proxy).ok()?,
                deactivate.listener_key(),
            ),
            RequestType::RemoveListener(remove) => (
                ListenerType::try_from(remove.proxy).ok()?,
                remove.listener_key(),
            ),
            RequestType::UpdateHttpListener(patch) => (
                ListenerType::Http,
                listener_key_for_update(
                    &self.http_listeners,
                    patch.address.into(),
                    ObjectKind::HttpListener,
                )
                .ok()?,
            ),
            RequestType::UpdateHttpsListener(patch)
            | RequestType::UpdateHttpsListenerWithClientAuth(patch) => (
                ListenerType::Https,
                listener_key_for_update(
                    &self.https_listeners,
                    patch.address.into(),
                    ObjectKind::HttpsListener,
                )
                .ok()?,
            ),
            RequestType::UpdateTcpListener(patch) => (
                ListenerType::Tcp,
                listener_key_for_update(
                    &self.tcp_listeners,
                    patch.address.into(),
                    ObjectKind::TcpListener,
                )
                .ok()?,
            ),
            RequestType::UpdateUdpListener(patch) => (
                ListenerType::Udp,
                listener_key_for_update(
                    &self.udp_listeners,
                    patch.address.into(),
                    ObjectKind::UdpListener,
                )
                .ok()?,
            ),
            _ => return None,
        };
        Some(listener_rollback_key(proxy, &key))
    }

    /// Capture the compensating request that restores this exact state if
    /// `request` is accepted here but refused by the runtime afterwards.
    ///
    /// Additions whose inverse is independent of prior state use
    /// [`rollback_request`]. Frontend removals instead snapshot the stored
    /// frontend before dispatch: their wire request is only a selector and
    /// can omit metadata that an `Add` must restore. A frontend replacement is
    /// undone by the replacement that gives the stored frontend back. Listener
    /// activation also snapshots the stored active flag so a refused activation
    /// only undoes the transition from inactive to active.
    pub fn rollback_for(&self, request: &RequestType) -> Option<Request> {
        if let Some(rollback) = rollback_request(request) {
            return Some(rollback);
        }

        // An empty current cluster stands for a new frontend without a cluster, and any
        // cluster of the new frontend names it.
        let give_back =
            |stored: &HttpFrontend, replace: &ReplaceHttpFrontend| ReplaceHttpFrontend {
                frontend: stored.to_owned().into(),
                current_cluster_id: Some(
                    replace
                        .frontend
                        .clusters()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                ),
            };
        let inverse = match request {
            RequestType::RemoveHttpFrontend(selector)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(selector) => self
                .http_fronts
                .get(&selector.to_string())
                .filter(|stored| is_about(selector, stored))
                .cloned()
                .map(RequestHttpFrontend::from)
                .map(RequestType::add_http_frontend),
            RequestType::RemoveHttpsFrontend(selector)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(selector) => self
                .https_fronts
                .get(&selector.to_string())
                .filter(|stored| is_about(selector, stored))
                .cloned()
                .map(RequestHttpFrontend::from)
                .map(RequestType::add_https_frontend),
            RequestType::ReplaceHttpFrontend(replace)
            | RequestType::ReplaceHttpFrontendWithWeightedClusters(replace) => {
                replaceable(&self.http_fronts, replace)
                    .map(|stored| RequestType::replace_http_frontend(give_back(stored, replace)))
            }
            RequestType::ReplaceHttpsFrontend(replace)
            | RequestType::ReplaceHttpsFrontendWithWeightedClusters(replace) => {
                replaceable(&self.https_fronts, replace)
                    .map(|stored| RequestType::replace_https_frontend(give_back(stored, replace)))
            }
            RequestType::RemoveTcpFrontend(selector) => {
                let address: SocketAddr = selector.address.into();
                let sni = selector.sni.as_deref().map(str::to_ascii_lowercase);
                let alpn = canonical_tcp_alpn(&selector.alpn);
                self.tcp_fronts
                    .get(selector.cluster_id.as_str())
                    .and_then(|frontends| {
                        frontends
                            .iter()
                            .find(|stored| tcp_frontend_matches(stored, address, &sni, &alpn))
                    })
                    .cloned()
                    .map(RequestTcpFrontend::from)
                    .map(RequestType::AddTcpFrontend)
            }
            RequestType::RemoveUdpFrontend(selector) => {
                let address: SocketAddr = selector.address.into();
                self.udp_fronts
                    .get(selector.cluster_id.as_str())
                    .and_then(|frontends| {
                        frontends.iter().find(|stored| {
                            stored.address == address && stored.tags == selector.tags
                        })
                    })
                    .cloned()
                    .map(RequestUdpFrontend::from)
                    .map(RequestType::AddUdpFrontend)
            }
            RequestType::ActivateListener(activate) => {
                let key = activate.listener_key();
                let was_inactive = match ListenerType::try_from(activate.proxy).ok()? {
                    ListenerType::Http => self
                        .http_listeners
                        .get(&key)
                        .map(|listener| !listener.active),
                    ListenerType::Https => self
                        .https_listeners
                        .get(&key)
                        .map(|listener| !listener.active),
                    ListenerType::Tcp => self
                        .tcp_listeners
                        .get(&key)
                        .map(|listener| !listener.active),
                    ListenerType::Udp => self
                        .udp_listeners
                        .get(&key)
                        .map(|listener| !listener.active),
                }?;

                was_inactive.then(|| {
                    RequestType::DeactivateListener(DeactivateListener {
                        address: activate.address,
                        proxy: activate.proxy,
                        to_scm: false,
                        interface: activate.interface.to_owned(),
                    })
                })
            }
            _ => None,
        };

        inverse.map(Into::into)
    }

    /// What takes `request` back, once this state has accepted it: the inverse of
    /// [`Self::rollback_for`], and the place of the frontend that it removes or
    /// replaces. Call it before [`Self::dispatch`].
    pub fn undo_for(&self, request: &RequestType) -> Option<Undo> {
        let inverse = self.rollback_for(request)?;
        let place = match request {
            RequestType::RemoveHttpFrontend(front)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(front)
            | RequestType::ReplaceHttpFrontend(ReplaceHttpFrontend {
                frontend: front, ..
            })
            | RequestType::ReplaceHttpFrontendWithWeightedClusters(ReplaceHttpFrontend {
                frontend: front,
                ..
            }) => self.place_of(front, ObjectKind::HttpFrontend),
            RequestType::RemoveHttpsFrontend(front)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(front)
            | RequestType::ReplaceHttpsFrontend(ReplaceHttpFrontend {
                frontend: front, ..
            })
            | RequestType::ReplaceHttpsFrontendWithWeightedClusters(ReplaceHttpFrontend {
                frontend: front,
                ..
            }) => self.place_of(front, ObjectKind::HttpsFrontend),
            _ => None,
        };
        Some(Undo {
            request: inverse,
            place,
        })
    }

    /// The place of the frontend that this state holds under the route key of `front`.
    fn place_of(&self, front: &RequestHttpFrontend, kind: ObjectKind) -> Option<FrontendPlace> {
        let (fronts, order, segments, others) = if matches!(kind, ObjectKind::HttpsFrontend) {
            (
                &self.https_fronts,
                &self.https_fronts_order,
                &self.https_regex_segments_order,
                [&self.http_fronts_order, &self.http_regex_segments_order],
            )
        } else {
            (
                &self.http_fronts,
                &self.http_fronts_order,
                &self.http_regex_segments_order,
                [&self.https_fronts_order, &self.https_regex_segments_order],
            )
        };
        let key = front.to_string();
        let crossed = regex_segments(fronts.get(&key)?);
        let mut segments = Cow::Borrowed(segments);
        if segments.is_empty() && !crossed.is_empty() {
            // The removal and the replacement give them these numbers first
            // (`Self::remove_frontend_from`, `Self::replace_frontend_in`).
            let mut next_order = self.next_front_order;
            number_inherited_segments(fronts, order, segments.to_mut(), others, &mut next_order);
        }
        Some(FrontendPlace {
            arrival: order.get(&key).copied(),
            segments: crossed
                .into_iter()
                .filter_map(|segment| {
                    let number = *segments.get(&segment)?;
                    Some((segment, number))
                })
                .collect(),
        })
    }

    /// Take back an order that this state accepted, with what [`Self::undo_for`] gave
    /// before it. A frontend comes back to the place that it had: ahead of those that
    /// were added behind it, the ones added since included.
    ///
    /// The regex segments of its hostname are back to their places too. One that a
    /// frontend added since crosses as well is a single entry of the trie, and takes the
    /// older of its two places. An addition taken back likewise leaves the segment that
    /// it created where it is, once another frontend crosses it: so does the trie.
    ///
    /// The answer is the request that did it, for whoever else holds the order. It is
    /// the inverse, but in two cases that the removal of a cluster makes:
    ///
    /// - the frontend that a replacement put in place went with its cluster: the
    ///   replaced one is added back;
    /// - what an addition or a replacement put in place went with its cluster, and the
    ///   inverse removes it: nothing is left to undo, and the answer is `None`. The cluster
    ///   can be back since, without this frontend.
    pub fn undo(&mut self, undo: &Undo) -> Result<Option<Request>, StateError> {
        let applied = match &undo.request.request_type {
            Some(
                RequestType::ReplaceHttpFrontend(replace)
                | RequestType::ReplaceHttpFrontendWithWeightedClusters(replace),
            ) if !self.http_fronts.contains_key(&replace.frontend.to_string()) => {
                RequestType::add_http_frontend(replace.frontend.to_owned()).into()
            }
            Some(
                RequestType::ReplaceHttpsFrontend(replace)
                | RequestType::ReplaceHttpsFrontendWithWeightedClusters(replace),
            ) if !self
                .https_fronts
                .contains_key(&replace.frontend.to_string()) =>
            {
                RequestType::add_https_frontend(replace.frontend.to_owned()).into()
            }
            _ => undo.request.to_owned(),
        };
        if let Err(error) = self.dispatch(&applied) {
            return match (&applied.request_type, &error) {
                (
                    Some(
                        RequestType::RemoveHttpFrontend(_)
                        | RequestType::RemoveHttpFrontendWithHeaderPredicates(_)
                        | RequestType::RemoveHttpsFrontend(_)
                        | RequestType::RemoveHttpsFrontendWithHeaderPredicates(_)
                        | RequestType::RemoveTcpFrontend(_)
                        | RequestType::RemoveUdpFrontend(_),
                    ),
                    StateError::NotFound { .. } | StateError::NoChange,
                ) => Ok(None),
                _ => Err(error),
            };
        }
        let Some(place) = &undo.place else {
            return Ok(Some(applied));
        };
        let (front, order, segments) = match &applied.request_type {
            Some(
                RequestType::AddHttpFrontend(front)
                | RequestType::AddHttpFrontendWithSilentClose(front)
                | RequestType::AddHttpFrontendWithAnswer(front)
                | RequestType::AddHttpFrontendWithPriority(front)
                | RequestType::AddHttpFrontendWithExtendedRedirect(front)
                | RequestType::AddHttpFrontendWithWeightedClusters(front)
                | RequestType::AddHttpFrontendWithHeaderPredicates(front)
                | RequestType::ReplaceHttpFrontend(ReplaceHttpFrontend {
                    frontend: front, ..
                })
                | RequestType::ReplaceHttpFrontendWithWeightedClusters(ReplaceHttpFrontend {
                    frontend: front,
                    ..
                }),
            ) => (
                front,
                &mut self.http_fronts_order,
                &mut self.http_regex_segments_order,
            ),
            Some(
                RequestType::AddHttpsFrontend(front)
                | RequestType::AddHttpsFrontendWithSilentClose(front)
                | RequestType::AddHttpsFrontendWithAnswer(front)
                | RequestType::AddHttpsFrontendWithPriority(front)
                | RequestType::AddHttpsFrontendWithExtendedRedirect(front)
                | RequestType::AddHttpsFrontendWithWeightedClusters(front)
                | RequestType::AddHttpsFrontendWithHeaderPredicates(front)
                | RequestType::ReplaceHttpsFrontend(ReplaceHttpFrontend {
                    frontend: front, ..
                })
                | RequestType::ReplaceHttpsFrontendWithWeightedClusters(ReplaceHttpFrontend {
                    frontend: front,
                    ..
                }),
            ) => (
                front,
                &mut self.https_fronts_order,
                &mut self.https_regex_segments_order,
            ),
            _ => {
                debug_assert!(false, "only an HTTP or HTTPS frontend has a place");
                return Ok(Some(applied));
            }
        };
        let key = front.to_string();
        match place.arrival {
            Some(arrival) => order.insert(key, arrival),
            None => order.remove(&key),
        };
        for (segment, number) in &place.segments {
            if let Some(current) = segments.get_mut(segment) {
                *current = (*current).min(*number);
            }
        }
        #[cfg(debug_assertions)]
        self.check_invariants();
        Ok(Some(applied))
    }

    /// Give an HTTP or HTTPS frontend removal the `position` of the frontend
    /// this state holds under its route key, so that the workers remove the
    /// rule the state held.
    ///
    /// The route key holds no position, so [`Self::dispatch`] removes a `PRE`
    /// or `POST` frontend for a removal that says `TREE`: the proto default,
    /// and what `sozu frontend http|https remove` always sends, the CLI having
    /// no position flag. A worker looks the rule up by its position, and a
    /// `TREE` lookup that finds nothing is acknowledged: forwarded unchanged,
    /// the removal left the `PRE` or `POST` rule serving on every worker.
    ///
    /// Call it before [`Self::dispatch`], which evicts the stored frontend. It
    /// matches it as `ConfigState::remove_frontend_from` does (same route key,
    /// same cluster), and leaves every other request, and a removal this
    /// state does not hold, unchanged.
    pub fn align_frontend_removal(&self, request: &mut RequestType) {
        let (fronts, selector) = match request {
            RequestType::RemoveHttpFrontend(selector)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(selector) => {
                (&self.http_fronts, selector)
            }
            RequestType::RemoveHttpsFrontend(selector)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(selector) => {
                (&self.https_fronts, selector)
            }
            _ => return,
        };
        let key = selector.to_string();
        if let Some(stored) = fronts.get(&key).filter(|stored| is_about(selector, stored)) {
            selector.position = stored.position.into();
        }
        debug_assert_eq!(
            selector.to_string(),
            key,
            "the position is not part of the route key: aligning it must not change which frontend the removal names"
        );
    }

    pub fn dispatch(&mut self, request: &Request) -> Result<(), StateError> {
        let request_type = match &request.request_type {
            Some(t) => t,
            None => return Err(StateError::EmptyRequest),
        };

        self.increment_request_count(request);

        if let Some(reason) = self.health_check_port_unix_conflict(request_type) {
            let field = if reason == crate::config::HEALTH_CHECK_PORT_UNIX_REFUSED {
                "health_check.port"
            } else {
                "health_check.tls"
            };
            return Err(StateError::InvalidValue { field, reason });
        }

        let result = match request_type {
            // This is to avoid the error message. These request types are
            // worker-only / runtime-only and do not affect the persisted
            // ConfigState (e.g., a worker-side global limit set via
            // SetMaxConnectionsPerIp does NOT survive a worker restart;
            // operators must mirror the change in the TOML to make it
            // sticky). `RequestType::is_runtime_only`
            // (`crates/command/src/request.rs`) names them, and it is also what a
            // state replay refuses: accepted here, recorded nowhere, never
            // saved and never replayed. The arm comes first, so the two can
            // not disagree: a request filed as a runtime order by mistake
            // would no longer be recorded at all.
            runtime_only if runtime_only.is_runtime_only() => Ok(()),

            RequestType::AddCluster(cluster)
            | RequestType::AddClusterWithRequestLatency(cluster) => self.add_cluster(cluster),
            RequestType::RemoveCluster(cluster_id) => self.remove_cluster(cluster_id),
            RequestType::AddHttpListener(listener) => self.add_http_listener(listener),
            RequestType::AddHttpsListener(listener)
            | RequestType::AddHttpsListenerWithClientAuth(listener) => {
                self.add_https_listener(listener)
            }
            RequestType::AddTcpListener(listener) => self.add_tcp_listener(listener),
            RequestType::AddUdpListener(listener) => self.add_udp_listener(listener),
            RequestType::RemoveListener(remove) => self.remove_listener(remove),
            RequestType::ActivateListener(activate) => self.activate_listener(activate),
            RequestType::DeactivateListener(deactivate) => self.deactivate_listener(deactivate),
            RequestType::AddHttpFrontend(front)
            | RequestType::AddHttpFrontendWithSilentClose(front)
            | RequestType::AddHttpFrontendWithAnswer(front)
            | RequestType::AddHttpFrontendWithPriority(front)
            | RequestType::AddHttpFrontendWithExtendedRedirect(front)
            | RequestType::AddHttpFrontendWithWeightedClusters(front)
            | RequestType::AddHttpFrontendWithHeaderPredicates(front) => {
                self.add_http_frontend(front)
            }
            RequestType::RemoveHttpFrontend(front)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(front) => {
                self.remove_http_frontend(front)
            }
            RequestType::AddCertificate(add) => self.add_certificate(add),
            RequestType::RemoveCertificate(remove) => self.remove_certificate(remove),
            RequestType::ReplaceCertificate(replace) => self.replace_certificate(replace),
            RequestType::AddHttpsFrontend(front)
            | RequestType::AddHttpsFrontendWithSilentClose(front)
            | RequestType::AddHttpsFrontendWithAnswer(front)
            | RequestType::AddHttpsFrontendWithPriority(front)
            | RequestType::AddHttpsFrontendWithExtendedRedirect(front)
            | RequestType::AddHttpsFrontendWithWeightedClusters(front)
            | RequestType::AddHttpsFrontendWithHeaderPredicates(front) => {
                self.add_https_frontend(front)
            }
            RequestType::RemoveHttpsFrontend(front)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(front) => {
                self.remove_https_frontend(front)
            }
            RequestType::ReplaceHttpFrontend(replace)
            | RequestType::ReplaceHttpFrontendWithWeightedClusters(replace) => {
                self.replace_frontend_in(replace, ObjectKind::HttpFrontend)
            }
            RequestType::ReplaceHttpsFrontend(replace)
            | RequestType::ReplaceHttpsFrontendWithWeightedClusters(replace) => {
                self.replace_frontend_in(replace, ObjectKind::HttpsFrontend)
            }
            RequestType::AddTcpFrontend(front) => self.add_tcp_frontend(front),
            RequestType::RemoveTcpFrontend(front) => self.remove_tcp_frontend(front),
            RequestType::AddUdpFrontend(front) => self.add_udp_frontend(front),
            RequestType::RemoveUdpFrontend(front) => self.remove_udp_frontend(front),
            RequestType::AddBackend(add_backend) | RequestType::AddUnixBackend(add_backend) => {
                self.add_backend(add_backend)
            }
            RequestType::RemoveBackend(backend) => self.remove_backend(backend),
            RequestType::UpdateHttpListener(patch) => self.update_http_listener(patch),
            RequestType::UpdateHttpsListener(patch)
            | RequestType::UpdateHttpsListenerWithClientAuth(patch) => {
                self.update_https_listener(patch)
            }
            RequestType::UpdateTcpListener(patch) => self.update_tcp_listener(patch),
            RequestType::UpdateUdpListener(patch) => self.update_udp_listener(patch),
            RequestType::SetHealthCheck(set) => self.set_health_check(&set.cluster_id, &set.config),
            RequestType::SetProtectedHealthCheck(set) => self.set_protected_health_check(set),
            RequestType::RemoveHealthCheck(cluster_id) => self.remove_health_check(cluster_id),

            _other_request => Err(StateError::UndispatchableRequest),
        };

        // Run-to-completion postcondition: whatever path `dispatch` took, the
        // cross-map invariants of the model must hold once it returns. We run
        // the full sweep on both success and error: a failed mutating handler
        // (e.g. a duplicate `add_*` or an absent `remove_*`) is required to be
        // a no-op, so the invariants must be intact regardless of the result.
        #[cfg(debug_assertions)]
        self.check_invariants();

        result
    }

    /// Full cross-map invariant sweep for the control-plane state model.
    ///
    /// This is the run-to-completion postcondition called via a
    /// `#[cfg(debug_assertions)]` guard at the end of [`Self::dispatch`]. It
    /// encodes the coherence invariants the diff/replay machinery relies on:
    /// every map entry is self-consistent (a value's stored key/cluster_id
    /// matches the key it is filed under), and the public accounting helpers
    /// (`count_frontends`/`count_backends`) agree with the raw map contents.
    ///
    /// Compiled out entirely in release builds (no body, no callers).
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        // Listener maps: the value's `address` and `interface` fields must
        // match the `ListenerKey` it is filed under, or a hot-upgrade replay (which re-derives the
        // key from the value) would land the entry under a different key.
        for (addr, listener) in &self.http_listeners {
            debug_assert_eq!(
                listener.listener_key(),
                *addr,
                "http_listener value address must match its map key"
            );
        }
        for (addr, listener) in &self.https_listeners {
            debug_assert_eq!(
                listener.listener_key(),
                *addr,
                "https_listener value address must match its map key"
            );
        }
        for (addr, listener) in &self.tcp_listeners {
            debug_assert_eq!(
                listener.listener_key(),
                *addr,
                "tcp_listener value address must match its map key"
            );
        }

        // Clusters: the value's `cluster_id` must match the key it is filed
        // under (replay re-keys on `cluster.cluster_id`).
        for (cluster_id, cluster) in &self.clusters {
            debug_assert_eq!(
                cluster.cluster_id.as_str(),
                &**cluster_id,
                "cluster value cluster_id must match its map key"
            );
        }

        // Backends: grouped by cluster_id. Every backend in a bucket must carry
        // that bucket's cluster_id (replay groups on `backend.cluster_id`), and
        // the per-cluster Vec must stay deduplicated on (backend_id, address) —
        // `add_backend` upserts, so duplicates would mean lost state.
        for (cluster_id, backends) in &self.backends {
            // A backend belongs to its cluster: `add_backend` refuses one of
            // an unknown cluster and `remove_cluster` removes the bucket.
            debug_assert!(
                backends.is_empty() || self.clusters.contains_key(cluster_id),
                "a backend bucket must belong to an existing cluster"
            );
            for backend in backends {
                debug_assert_eq!(
                    &backend.cluster_id, cluster_id,
                    "backend cluster_id must match its bucket key"
                );
            }
            let unique: HashSet<(&String, &SocketAddr)> = backends
                .iter()
                .map(|b| (&b.backend_id, &b.address))
                .collect();
            debug_assert_eq!(
                unique.len(),
                backends.len(),
                "backends within a cluster must be unique on (backend_id, address)"
            );
        }

        // TCP frontends: grouped by cluster_id. Every frontend in a bucket must
        // carry that bucket's cluster_id, and `add_tcp_frontend` rejects exact
        // duplicates so each bucket stays a set.
        for (cluster_id, fronts) in &self.tcp_fronts {
            for front in fronts {
                debug_assert_eq!(
                    &front.cluster_id, cluster_id,
                    "tcp_frontend cluster_id must match its bucket key"
                );
            }
            let unique: HashSet<&TcpFrontend> = fronts.iter().collect();
            debug_assert_eq!(
                unique.len(),
                fronts.len(),
                "tcp frontends within a cluster must be unique"
            );
        }

        // Certificates: nested map keyed by (address, fingerprint). We do not
        // recompute each inner fingerprint here (expensive -- it requires
        // re-parsing the stored PEM), but the outer bucket itself must never
        // be empty. `add_certificate` and `replace_certificate` only ever
        // materialise a bucket together with a certificate, and
        // `remove_certificate` evicts the address key once its last
        // certificate is gone -- so an address key mapped to zero
        // certificates is unreachable through the public API. It is exactly
        // the corrupt state sozu-proxy/sozu#1404 produced, and the same
        // shape two OTHER paths were independently found to reach while
        // adding this coverage: `remove_certificate` leaving a dangling
        // empty bucket after evicting an address's last certificate
        // (`remove_certificate_evicts_the_address_when_its_last_certificate_is_removed`),
        // and a rejected `add_certificate` leaving one behind for a
        // previously-absent address
        // (`add_certificate_with_valid_pem_armor_but_invalid_x509_leaves_no_bucket`).
        // Both are fixed alongside this check. Left uncaught, this state is
        // invisible to `hash_state` (which does not fold `self.certificates`
        // at all) and silently dropped by `generate_requests` (which emits no
        // `AddCertificate` for an empty bucket) -- `check_invariants` is the
        // one place in this postcondition sweep that can catch it.
        for (address, certs) in &self.certificates {
            debug_assert!(
                !certs.is_empty(),
                "certificate bucket for address {address} must never be empty (sozu-proxy/sozu#1404)"
            );
        }
        // A trusted sidecar is produced only by successful certificate
        // mutations in this module. Deserialization clears `next_order`, so
        // legacy, partial and externally authored sidecars stay readable and
        // are deliberately excluded until the next successful mutation
        // normalizes that address.
        for (address, metadata) in &self.certificate_metadata {
            let Some(next_order) = metadata.next_order else {
                continue;
            };
            let certificates = self
                .certificates
                .get(address)
                .expect("trusted certificate metadata must have a certificate bucket");
            debug_assert_eq!(
                metadata.entries.len(),
                certificates.len(),
                "trusted certificate metadata must cover every stored fingerprint"
            );
            debug_assert_eq!(
                next_order,
                metadata.entries.len() as u64,
                "trusted certificate metadata next ordinal must equal its length"
            );
            let ordinals: BTreeSet<u64> = metadata
                .entries
                .iter()
                .map(|(fingerprint, entry)| {
                    debug_assert!(
                        certificates.contains_key(fingerprint),
                        "trusted certificate metadata cannot retain an orphan fingerprint"
                    );
                    entry.insertion_order
                })
                .collect();
            debug_assert_eq!(
                ordinals,
                (0..next_order).collect(),
                "trusted certificate ordinals must be unique and contiguous"
            );
        }

        // Arrival numbers: every number belongs to a frontend its map stores.
        // A frontend removal and a cluster removal forget the numbers of what
        // they remove; a number left behind would never be read, but would
        // grow the state, the upgrade payload and every worker's copy.
        for (order, fronts, protocol) in [
            (&self.http_fronts_order, &self.http_fronts, "HTTP"),
            (&self.https_fronts_order, &self.https_fronts, "HTTPS"),
        ] {
            debug_assert!(
                order.keys().all(|key| fronts.contains_key(key)),
                "every {protocol} arrival number must belong to a stored frontend"
            );
            debug_assert!(
                order.len() <= fronts.len(),
                "{protocol} frontends are numbered once at most"
            );
        }

        // Weighted clusters: every way into the maps checks them
        // (`validate_weighted_clusters`), and they stand in for `cluster_id`.
        for front in self.http_fronts.values().chain(self.https_fronts.values()) {
            debug_assert!(
                front.weighted_clusters.is_empty() || front.cluster_id.is_none(),
                "a frontend routes to one cluster or shares its requests, never both"
            );
        }

        // Regex segment numbers: every number belongs to a segment a stored
        // trie rule crosses, as the trie holds an entry only while a rule is
        // below it, and every segment a stored trie rule crosses is numbered
        // once one is (`number_inherited_segments`). Skipped when nothing is
        // numbered, so a state without a regex hostname, or one written by an
        // older release, pays no scan.
        for (segments, fronts, protocol) in [
            (&self.http_regex_segments_order, &self.http_fronts, "HTTP"),
            (
                &self.https_regex_segments_order,
                &self.https_fronts,
                "HTTPS",
            ),
        ] {
            if segments.is_empty() {
                continue;
            }
            let crossed = crossed_segments(fronts.values());
            debug_assert!(
                segments.keys().all(|key| crossed.contains(key)),
                "every {protocol} regex segment number must belong to a segment a stored trie rule crosses"
            );
            debug_assert!(
                crossed.iter().all(|key| segments.contains_key(key)),
                "every {protocol} regex segment a stored trie rule crosses must be numbered"
            );
            debug_assert_eq!(
                segments.len(),
                crossed.len(),
                "{protocol} regex segments are numbered once each"
            );
        }

        // Regex segment rule counts, once built: each is the number of stored
        // trie rules crossing its segment, the recount a removal would
        // otherwise make.
        for (rules, fronts, protocol) in [
            (&self.http_regex_segment_rules, &self.http_fronts, "HTTP"),
            (&self.https_regex_segment_rules, &self.https_fronts, "HTTPS"),
        ] {
            if let Some(rules) = rules {
                debug_assert_eq!(
                    *rules,
                    count_segment_rules(fronts.values()),
                    "the {protocol} regex segment rule counts must match a recount"
                );
            }
        }

        // Public accounting helpers must agree with the raw maps. These are the
        // numbers the CLI and metrics surface; a drift here is a real bug.
        let raw_frontends = self.http_fronts.len()
            + self.https_fronts.len()
            + self.count_tcp_frontends_raw()
            + self.count_udp_frontends_raw();
        debug_assert_eq!(
            self.count_frontends(),
            raw_frontends,
            "count_frontends must equal the sum of all frontend map entries"
        );
        let raw_backends: usize = self.backends.values().map(|v| v.len()).sum();
        debug_assert_eq!(
            self.count_backends(),
            raw_backends,
            "count_backends must equal the sum of all backend Vec lengths"
        );
    }

    /// Raw count of TCP frontends across all clusters. Used by the debug-only
    /// [`Self::check_invariants`] to cross-check `count_frontends`, and by
    /// `add_tcp_frontend`'s no-mutation-before-admission accounting.
    /// Compiled unconditionally (unlike `check_invariants`): it is a trivial
    /// sum of bucket lengths, and `debug_assert!` arguments still typecheck
    /// in release builds even though they compile out — a debug-gated helper
    /// referenced there breaks the release/bench build.
    fn count_tcp_frontends_raw(&self) -> usize {
        self.tcp_fronts.values().map(|v| v.len()).sum()
    }

    fn count_udp_frontends_raw(&self) -> usize {
        self.udp_fronts.values().map(|v| v.len()).sum()
    }

    /// Frontends (every protocol) and backends whose owning cluster satisfies
    /// `owned`, one of its clusters for a frontend that has several. A frontend
    /// without a cluster is never counted. Used by
    /// `remove_cluster`'s assertions, and compiled unconditionally for the
    /// same reason as [`Self::count_tcp_frontends_raw`].
    fn count_objects_where(&self, owned: impl Fn(&str) -> bool) -> usize {
        let keyed = |cluster_id: &ClusterId, len: usize| if owned(cluster_id) { len } else { 0 };
        let routed = |front: &HttpFrontend| front.clusters().any(&owned);
        self.backends
            .iter()
            .map(|(k, v)| keyed(k, v.len()))
            .sum::<usize>()
            + self
                .tcp_fronts
                .iter()
                .map(|(k, v)| keyed(k, v.len()))
                .sum::<usize>()
            + self
                .udp_fronts
                .iter()
                .map(|(k, v)| keyed(k, v.len()))
                .sum::<usize>()
            + self.http_fronts.values().filter(|f| routed(f)).count()
            + self.https_fronts.values().filter(|f| routed(f)).count()
    }

    fn count_objects_owned_by(&self, cluster_id: &str) -> usize {
        self.count_objects_where(|owner| owner == cluster_id)
    }

    /// Debug builds only: it walks every frontend and backend, which a
    /// release `remove_cluster` must not pay for.
    #[cfg(debug_assertions)]
    fn count_objects_not_owned_by(&self, cluster_id: &str) -> usize {
        self.count_objects_where(|owner| owner != cluster_id)
    }

    /// Increments the count for this request type. A verb seen for the first
    /// time starts from 0, so that its first dispatch is recorded as 1 and n
    /// dispatches as n.
    fn increment_request_count(&mut self, request: &Request) {
        if let Some(request_type) = &request.request_type {
            let count = self
                .request_counts
                .entry(format_request_type(request_type).to_owned())
                .or_insert(0);
            *count += 1;
        }
    }

    pub fn get_request_counts(&self) -> RequestCounts {
        RequestCounts {
            map: self.request_counts.clone(),
        }
    }

    fn add_cluster(&mut self, cluster: &Cluster) -> Result<(), StateError> {
        // Validate any inline `cluster.health_check` before mutating state so
        // an invalid config (zero thresholds, missing leading `/`, CR/LF/NUL/C0
        // in URI) cannot ride in via the AddCluster path. Without this, TOML
        // reload, SaveState/LoadState, and direct API AddCluster requests
        // bypass the SetHealthCheck-side check and let an attacker-controlled
        // health-check URI smuggle CRLF into outbound HTTP/1.1 probes.
        if let Some(hc) = cluster.health_check.as_ref()
            && let Err(reason) = crate::config::validate_health_check_config(hc)
        {
            return Err(StateError::InvalidValue {
                field: "health_check",
                reason,
            });
        }
        // A cluster that turns UDP cannot keep a backend dialed over a UNIX
        // stream socket (see `add_backend`).
        if cluster.udp.is_some()
            && self
                .backends
                .get(cluster.cluster_id.as_str())
                .is_some_and(|backends| backends.iter().any(|b| b.unix_path.is_some()))
        {
            return Err(StateError::InvalidValue {
                field: "unix_path",
                reason: UDP_UNIX_BACKEND_REFUSED,
            });
        }
        // Same gate for the client affinity key: a name no request can carry,
        // or both a header and a cookie, would key selection on something
        // other than what the cluster declares.
        if let Err(reason) = crate::config::validate_affinity_key(
            cluster.affinity_header.as_deref(),
            cluster.affinity_cookie.as_deref(),
        ) {
            return Err(StateError::InvalidValue {
                field: "affinity_key",
                reason,
            });
        }
        if let Err(reason) = crate::config::validate_shuffle_sharding(
            cluster.shard_percent,
            cluster.shard_min_backends,
            cluster.shard_mode,
        ) {
            return Err(StateError::InvalidValue {
                field: "shuffle_sharding",
                reason,
            });
        }
        if let Some(Err(reason)) = cluster
            .max_connection_attempts
            .map(crate::config::validate_max_connection_attempts)
        {
            return Err(StateError::InvalidValue {
                field: "max_connection_attempts",
                reason,
            });
        }
        // Passive failure detection (sozu-proxy/sozu#1985). `mark_down` is
        // checked against the health check this very order carries: an
        // `AddCluster` is an upsert, and one without a health check removes
        // the cluster's, so a mark could then never be cleared.
        if let Err(reason) = crate::config::validate_passive_detection(
            cluster.error_limit,
            cluster.on_error,
            cluster.observe,
            cluster.health_check.is_some(),
        ) {
            return Err(StateError::InvalidValue {
                field: "passive_detection",
                reason,
            });
        }
        // A TCP session has no request to read a header or a cookie from and
        // always keys on the source IP, so a cluster serving TCP frontends
        // may not name one: the configuration would claim a key the proxy
        // does not use. `add_tcp_frontend` holds the other order.
        if (cluster.affinity_header.is_some() || cluster.affinity_cookie.is_some())
            && self
                .tcp_fronts
                .get(cluster.cluster_id.as_str())
                .is_some_and(|fronts| !fronts.is_empty())
        {
            return Err(StateError::InvalidValue {
                field: "affinity_key",
                reason: TCP_CLUSTER_AFFINITY_KEY,
            });
        }
        let cluster = cluster.clone();
        // AddCluster is an upsert (replacing an existing cluster_id keeps the
        // entry count flat), so we assert on presence/key-coherence rather than
        // a strict +1 on len.
        let cluster_id = ClusterId::from(cluster.cluster_id.as_str());
        self.clusters.insert(cluster_id.clone(), cluster);
        debug_assert!(
            self.clusters.contains_key(&cluster_id),
            "add_cluster must leave the cluster present in the map"
        );
        debug_assert_eq!(
            self.clusters
                .get(&cluster_id)
                .map(|c| c.cluster_id.as_str()),
            Some(&*cluster_id),
            "stored cluster must be keyed by its own cluster_id"
        );
        Ok(())
    }

    /// Remove a cluster together with every frontend and backend that names
    /// it, for every protocol. A frontend without a `cluster_id` (a deny or
    /// answer route) names no cluster and stays. A cluster the state does not
    /// hold is `NotFound`, and then nothing is removed, not even a frontend
    /// that names it. A cluster that shares the requests of a frontend with
    /// others stays, and so does everything of it
    /// ([`StateError::ClusterSharesFrontends`]).
    fn remove_cluster(&mut self, cluster_id: &str) -> Result<(), StateError> {
        let before = self.clusters.len();
        let frontends = self.count_frontends_shared_by(cluster_id);
        if frontends > 0 && self.clusters.contains_key(cluster_id) {
            return Err(StateError::ClusterSharesFrontends {
                cluster_id: cluster_id.to_owned(),
                frontends,
            });
        }
        match self.clusters.remove(cluster_id) {
            Some(_) => {
                #[cfg(debug_assertions)]
                let owned_by_others = self.count_objects_not_owned_by(cluster_id);

                self.backends.remove(cluster_id);
                self.tcp_fronts.remove(cluster_id);
                self.udp_fronts.remove(cluster_id);
                remove_cluster_fronts(
                    &mut self.http_fronts,
                    &mut self.http_fronts_order,
                    &mut self.http_regex_segments_order,
                    &mut self.http_regex_segment_rules,
                    [&self.https_fronts_order, &self.https_regex_segments_order],
                    &mut self.next_front_order,
                    cluster_id,
                );
                remove_cluster_fronts(
                    &mut self.https_fronts,
                    &mut self.https_fronts_order,
                    &mut self.https_regex_segments_order,
                    &mut self.https_regex_segment_rules,
                    [&self.http_fronts_order, &self.http_regex_segments_order],
                    &mut self.next_front_order,
                    cluster_id,
                );

                debug_assert!(
                    !self.clusters.contains_key(cluster_id),
                    "remove_cluster must evict the cluster"
                );
                debug_assert_eq!(
                    self.clusters.len(),
                    before - 1,
                    "remove_cluster must drop exactly one entry"
                );
                debug_assert_eq!(
                    self.count_objects_owned_by(cluster_id),
                    0,
                    "remove_cluster must leave no frontend or backend naming the cluster"
                );
                #[cfg(debug_assertions)]
                debug_assert_eq!(
                    self.count_objects_not_owned_by(cluster_id),
                    owned_by_others,
                    "remove_cluster must not touch a frontend or backend of another cluster"
                );
                Ok(())
            }
            None => {
                debug_assert_eq!(
                    self.clusters.len(),
                    before,
                    "a failed remove_cluster must not mutate the map"
                );
                Err(StateError::NotFound {
                    kind: ObjectKind::Cluster,
                    id: cluster_id.to_owned(),
                })
            }
        }
    }

    /// How many HTTP and HTTPS frontends share their requests between
    /// `cluster_id` and others (`HttpFrontend::weighted_clusters`,
    /// `crates/command/src/response.rs`), whatever its weight.
    fn count_frontends_shared_by(&self, cluster_id: &str) -> usize {
        self.http_fronts
            .values()
            .chain(self.https_fronts.values())
            .filter(|front| !front.weighted_clusters.is_empty() && front.routes_to(cluster_id))
            .count()
    }

    /// The removal orders for every frontend and backend
    /// `ConfigState::remove_cluster` would remove with `cluster_id`, or none when
    /// the state does not hold that cluster or keeps it. A worker reads them from
    /// its own state before applying a `RemoveCluster` to it, then applies them to
    /// its proxies so they drop what the state drops.
    pub fn cluster_removal_requests(&self, cluster_id: &str) -> Vec<Request> {
        if !self.clusters.contains_key(cluster_id) || self.count_frontends_shared_by(cluster_id) > 0
        {
            return Vec::new();
        }
        let owned = |front: &&HttpFrontend| front.cluster_id.as_deref() == Some(cluster_id);
        let mut requests: Vec<Request> = Vec::new();
        requests.extend(
            self.http_fronts
                .values()
                .filter(owned)
                .map(|front| RequestType::remove_http_frontend(front.clone().into()).into()),
        );
        requests.extend(
            self.https_fronts
                .values()
                .filter(owned)
                .map(|front| RequestType::remove_https_frontend(front.clone().into()).into()),
        );
        requests.extend(
            self.tcp_fronts
                .get(cluster_id)
                .into_iter()
                .flatten()
                .map(|front| RequestType::RemoveTcpFrontend(front.clone().into()).into()),
        );
        requests.extend(
            self.udp_fronts
                .get(cluster_id)
                .into_iter()
                .flatten()
                .map(|front| RequestType::RemoveUdpFrontend(front.clone().into()).into()),
        );
        requests.extend(
            self.backends
                .get(cluster_id)
                .into_iter()
                .flatten()
                .map(|backend| {
                    RequestType::RemoveBackend(RemoveBackend {
                        cluster_id: backend.cluster_id.to_string(),
                        backend_id: backend.backend_id.clone(),
                        address: SocketAddress::from(backend.address),
                    })
                    .into()
                }),
        );
        debug_assert_eq!(
            requests.len(),
            self.count_objects_owned_by(cluster_id),
            "one removal order per frontend or backend the cluster owns"
        );
        requests
    }

    /// Whether `error`, the answer [`Self::dispatch`] gave to `request`,
    /// means the frontend or backend `request` removes already went away
    /// with its cluster: the removal found nothing to remove (`NotFound`),
    /// and the state does not hold the cluster it names either, so
    /// `RemoveCluster` removed it. Such a removal has nothing left to do and
    /// is answered ok, which keeps `sozu cluster remove` followed by the
    /// removal of each of its frontends working. A frontend without a
    /// `cluster_id` names no cluster and never matches.
    ///
    /// It never covers an object another cluster owns: a frontend removal
    /// matches only a frontend of the cluster it names (see
    /// `remove_frontend_from`), so its `NotFound` leaves such an object alone.
    pub fn removed_with_its_cluster(&self, request: &Request, error: &StateError) -> bool {
        if !matches!(error, StateError::NotFound { .. }) {
            return false;
        }
        let cluster_id = match &request.request_type {
            Some(
                RequestType::RemoveHttpFrontend(front)
                | RequestType::RemoveHttpFrontendWithHeaderPredicates(front)
                | RequestType::RemoveHttpsFrontend(front)
                | RequestType::RemoveHttpsFrontendWithHeaderPredicates(front),
            ) => front.cluster_id.as_deref(),
            Some(RequestType::RemoveTcpFrontend(front)) => Some(front.cluster_id.as_str()),
            Some(RequestType::RemoveUdpFrontend(front)) => Some(front.cluster_id.as_str()),
            Some(RequestType::RemoveBackend(backend)) => Some(backend.cluster_id.as_str()),
            _ => None,
        };
        cluster_id.is_some_and(|cluster_id| !self.clusters.contains_key(cluster_id))
    }

    /// The answer to a removal [`Self::removed_with_its_cluster`] accepts.
    /// The same answer covers a cluster that never existed, a typo for
    /// instance, so it says the cluster does not exist and, when another
    /// cluster (or a route with no cluster) now holds the same key or
    /// address, which one: that object is not removed.
    pub fn removed_with_its_cluster_message(&self, request: &Request) -> String {
        let owner_of = |stored: &HttpFrontend| {
            let clusters: Vec<_> = stored.clusters().collect();
            (!clusters.is_empty()).then(|| clusters.join(", "))
        };
        let (cluster_id, owner) = match &request.request_type {
            Some(
                RequestType::RemoveHttpFrontend(front)
                | RequestType::RemoveHttpFrontendWithHeaderPredicates(front),
            ) => (
                front.cluster_id.clone(),
                self.http_fronts.get(&front.to_string()).map(owner_of),
            ),
            Some(
                RequestType::RemoveHttpsFrontend(front)
                | RequestType::RemoveHttpsFrontendWithHeaderPredicates(front),
            ) => (
                front.cluster_id.clone(),
                self.https_fronts.get(&front.to_string()).map(owner_of),
            ),
            Some(RequestType::RemoveTcpFrontend(front)) => {
                let address: SocketAddr = front.address.into();
                let sni = front.sni.as_deref().map(str::to_ascii_lowercase);
                let alpn = canonical_tcp_alpn(&front.alpn);
                (
                    Some(front.cluster_id.clone()),
                    self.tcp_fronts
                        .values()
                        .flatten()
                        .find(|stored| tcp_frontend_matches(stored, address, &sni, &alpn))
                        .map(|stored| Some(stored.cluster_id.to_string())),
                )
            }
            Some(RequestType::RemoveUdpFrontend(front)) => {
                let address: SocketAddr = front.address.into();
                (
                    Some(front.cluster_id.clone()),
                    self.udp_fronts
                        .values()
                        .flatten()
                        .find(|stored| stored.address == address)
                        .map(|stored| Some(stored.cluster_id.to_string())),
                )
            }
            Some(RequestType::RemoveBackend(backend)) => (Some(backend.cluster_id.clone()), None),
            _ => (None, None),
        };
        let mut message = format!(
            "nothing to remove: cluster {} does not exist (removed, or never added), \
             and none of its frontends or backends either",
            cluster_id.as_deref().unwrap_or("<none>")
        );
        match owner {
            Some(Some(owner)) => message.push_str(&format!(
                "; this key belongs to cluster {owner}, left in place"
            )),
            Some(None) => {
                message.push_str("; this key belongs to a route with no cluster, left in place")
            }
            None => {}
        }
        message
    }

    /// The metadata half of a protected order, whose values the state never
    /// holds. The order must be the main process's own: every header carries a
    /// fingerprint, and the carriers match the headers one for one. The state
    /// keeps names and fingerprints only.
    fn set_protected_health_check(
        &mut self,
        set: &SetProtectedHealthCheck,
    ) -> Result<(), StateError> {
        let invalid = |reason| StateError::InvalidValue {
            field: "health_check",
            reason,
        };
        if set.config.headers.iter().any(|h| h.fingerprint.is_empty()) {
            return Err(invalid("health check header fingerprint is missing"));
        }
        crate::config::validate_health_check_header_values(&set.config, &set.values)
            .map_err(invalid)?;
        self.set_health_check(&set.cluster_id, &set.config)
    }

    fn set_health_check(
        &mut self,
        cluster_id: &str,
        config: &HealthCheckConfig,
    ) -> Result<(), StateError> {
        // Validate before mutating state so an invalid config (zero
        // thresholds, missing leading `/`, CR/LF/NUL/C0 in URI) cannot
        // round-trip through SaveState/LoadState. The worker also
        // validates at the SetHealthCheck handler — this is the
        // master-side mirror so off-channel TOML reload paths don't
        // bypass the policy.
        if let Err(reason) = crate::config::validate_health_check_config(config) {
            return Err(StateError::InvalidValue {
                field: "health_check",
                reason,
            });
        }
        match self.clusters.get_mut(cluster_id) {
            Some(cluster) => {
                cluster.health_check = Some(config.to_owned());
                Ok(())
            }
            None => Err(StateError::NotFound {
                kind: ObjectKind::Cluster,
                id: cluster_id.to_owned(),
            }),
        }
    }

    fn remove_health_check(&mut self, cluster_id: &str) -> Result<(), StateError> {
        match self.clusters.get_mut(cluster_id) {
            // A `mark_down` cluster keeps its health check: only a passing
            // probe brings a marked-down backend back, so removing it would
            // leave such a backend out of rotation for good. The operator
            // switches `on_error` back to `backoff` first.
            Some(cluster) if cluster.on_error == Some(OnError::MarkDown as i32) => {
                Err(StateError::InvalidValue {
                    field: "health_check",
                    reason: crate::config::MARK_DOWN_REQUIRES_HEALTH_CHECK,
                })
            }
            Some(cluster) => {
                cluster.health_check = None;
                Ok(())
            }
            None => Err(StateError::NotFound {
                kind: ObjectKind::Cluster,
                id: cluster_id.to_owned(),
            }),
        }
    }

    /// The health checks, without the certificates they trust
    /// (`sozu_command::config::redact_ca_certificates`).
    pub fn list_health_checks(&self, cluster_id: Option<&str>) -> HealthChecksList {
        let map = self
            .clusters
            .iter()
            .filter(|(id, _)| cluster_id.is_none_or(|filter| filter == &id[..]))
            .filter_map(|(id, cluster)| {
                cluster.health_check.as_ref().map(|hc| {
                    let mut shown = hc.to_owned();
                    crate::config::redact_ca_certificates(&mut shown);
                    (id.to_string(), shown)
                })
            })
            .collect();
        HealthChecksList { map }
    }

    fn add_http_listener(&mut self, listener: &HttpListenerConfig) -> Result<(), StateError> {
        // Refuse an unknown mode before storing anything: the worker would
        // otherwise read it as the default while the state records it.
        if let Some(v) = listener.forwarded_headers {
            validate_forwarded_headers(v)?;
        }
        validate_proxy_protocol_trusted_sources(
            &listener.proxy_protocol_trusted_sources,
            listener.expect_proxy,
        )?;
        let address = validated_listener_key(listener.listener_key())?;
        let before = self.http_listeners.len();
        match self.http_listeners.entry(address.clone()) {
            BTreeMapEntry::Vacant(vacant_entry) => vacant_entry.insert(listener.clone()),
            BTreeMapEntry::Occupied(_) => {
                debug_assert_eq!(
                    self.http_listeners.len(),
                    before,
                    "a rejected duplicate add_http_listener must not mutate the map"
                );
                return Err(StateError::Exists {
                    kind: ObjectKind::HttpListener,
                    id: address.to_string(),
                });
            }
        };
        debug_assert!(
            self.http_listeners.contains_key(&address),
            "add_http_listener must insert the listener under its address"
        );
        debug_assert_eq!(
            self.http_listeners.len(),
            before + 1,
            "add_http_listener inserts exactly one entry on the vacant path"
        );
        Ok(())
    }

    fn add_https_listener(&mut self, listener: &HttpsListenerConfig) -> Result<(), StateError> {
        // Refuse an unknown mode before storing anything: the worker would
        // otherwise read it as the default while the state records it.
        if let Some(v) = listener.forwarded_headers {
            validate_forwarded_headers(v)?;
        }
        validate_proxy_protocol_trusted_sources(
            &listener.proxy_protocol_trusted_sources,
            listener.expect_proxy,
        )?;
        let address = validated_listener_key(listener.listener_key())?;
        let before = self.https_listeners.len();
        match self.https_listeners.entry(address.clone()) {
            BTreeMapEntry::Vacant(vacant_entry) => {
                vacant_entry.insert(listener.clone()).keep_certificates();
            }
            BTreeMapEntry::Occupied(_) => {
                debug_assert_eq!(
                    self.https_listeners.len(),
                    before,
                    "a rejected duplicate add_https_listener must not mutate the map"
                );
                return Err(StateError::Exists {
                    kind: ObjectKind::HttpsListener,
                    id: address.to_string(),
                });
            }
        };
        debug_assert!(
            self.https_listeners.contains_key(&address),
            "add_https_listener must insert the listener under its address"
        );
        debug_assert_eq!(
            self.https_listeners.len(),
            before + 1,
            "add_https_listener inserts exactly one entry on the vacant path"
        );
        Ok(())
    }

    fn add_tcp_listener(&mut self, listener: &TcpListenerConfig) -> Result<(), StateError> {
        validate_proxy_protocol_trusted_sources(
            &listener.proxy_protocol_trusted_sources,
            listener.expect_proxy,
        )?;
        let address = validated_listener_key(listener.listener_key())?;
        let before = self.tcp_listeners.len();
        match self.tcp_listeners.entry(address.clone()) {
            BTreeMapEntry::Vacant(vacant_entry) => vacant_entry.insert(listener.clone()),
            BTreeMapEntry::Occupied(_) => {
                debug_assert_eq!(
                    self.tcp_listeners.len(),
                    before,
                    "a rejected duplicate add_tcp_listener must not mutate the map"
                );
                return Err(StateError::Exists {
                    kind: ObjectKind::TcpListener,
                    id: address.to_string(),
                });
            }
        };
        debug_assert!(
            self.tcp_listeners.contains_key(&address),
            "add_tcp_listener must insert the listener under its address"
        );
        debug_assert_eq!(
            self.tcp_listeners.len(),
            before + 1,
            "add_tcp_listener inserts exactly one entry on the vacant path"
        );
        Ok(())
    }

    fn add_udp_listener(&mut self, listener: &UdpListenerConfig) -> Result<(), StateError> {
        let address = validated_listener_key(listener.listener_key())?;
        match self.udp_listeners.entry(address.clone()) {
            BTreeMapEntry::Vacant(vacant_entry) => vacant_entry.insert(listener.clone()),
            BTreeMapEntry::Occupied(_) => {
                return Err(StateError::Exists {
                    kind: ObjectKind::UdpListener,
                    id: address.to_string(),
                });
            }
        };
        Ok(())
    }

    fn remove_listener(&mut self, remove: &RemoveListener) -> Result<(), StateError> {
        match ListenerType::try_from(remove.proxy).map_err(StateError::WrongFieldValue)? {
            ListenerType::Http => self.remove_http_listener(&remove.listener_key()),
            ListenerType::Https => self.remove_https_listener(&remove.listener_key()),
            ListenerType::Tcp => self.remove_tcp_listener(&remove.listener_key()),
            ListenerType::Udp => self.remove_udp_listener(&remove.listener_key()),
        }
    }

    fn remove_http_listener(&mut self, address: &ListenerKey) -> Result<(), StateError> {
        let before = self.http_listeners.len();
        if self.http_listeners.remove(address).is_none() {
            debug_assert_eq!(
                self.http_listeners.len(),
                before,
                "a failed remove_http_listener must not mutate the map"
            );
            return Err(StateError::NoChange);
        }
        debug_assert!(
            !self.http_listeners.contains_key(address),
            "remove_http_listener must evict the address"
        );
        debug_assert_eq!(
            self.http_listeners.len(),
            before - 1,
            "remove_http_listener drops exactly one entry"
        );
        Ok(())
    }

    fn remove_https_listener(&mut self, address: &ListenerKey) -> Result<(), StateError> {
        let before = self.https_listeners.len();
        if self.https_listeners.remove(address).is_none() {
            debug_assert_eq!(
                self.https_listeners.len(),
                before,
                "a failed remove_https_listener must not mutate the map"
            );
            return Err(StateError::NoChange);
        }
        debug_assert!(
            !self.https_listeners.contains_key(address),
            "remove_https_listener must evict the address"
        );
        debug_assert_eq!(
            self.https_listeners.len(),
            before - 1,
            "remove_https_listener drops exactly one entry"
        );
        Ok(())
    }

    fn remove_tcp_listener(&mut self, address: &ListenerKey) -> Result<(), StateError> {
        let before = self.tcp_listeners.len();
        if self.tcp_listeners.remove(address).is_none() {
            debug_assert_eq!(
                self.tcp_listeners.len(),
                before,
                "a failed remove_tcp_listener must not mutate the map"
            );
            return Err(StateError::NoChange);
        }
        debug_assert!(
            !self.tcp_listeners.contains_key(address),
            "remove_tcp_listener must evict the address"
        );
        debug_assert_eq!(
            self.tcp_listeners.len(),
            before - 1,
            "remove_tcp_listener drops exactly one entry"
        );
        Ok(())
    }

    fn remove_udp_listener(&mut self, address: &ListenerKey) -> Result<(), StateError> {
        if self.udp_listeners.remove(address).is_none() {
            return Err(StateError::NoChange);
        }
        Ok(())
    }

    /// Validate and apply a partial patch to an existing HTTP listener.
    ///
    /// Only `Some` fields in the patch are written; `None` fields preserve the
    /// current value. Returns `StateError::NotFound` if the address is unknown,
    /// `StateError::InvalidValue` if a flood-knob value is below the required
    /// minimum or another field is invalid.
    ///
    /// All-or-nothing (sozu-proxy/sozu#1703): every fallible check runs before
    /// the first write, so a refused patch leaves the stored listener exactly
    /// as it was. Every write below is infallible; keep it that way, or move
    /// a new check up with the others.
    fn update_http_listener(&mut self, patch: &UpdateHttpListenerConfig) -> Result<(), StateError> {
        validate_h2_flood_knobs_http(patch)?;

        let key = listener_key_for_update(
            &self.http_listeners,
            patch.address.into(),
            ObjectKind::HttpListener,
        )?;
        if let Some(ref v) = patch.sozu_id_header {
            validate_sozu_id_header(v)?;
        }
        if let Some(v) = patch.forwarded_headers {
            validate_forwarded_headers(v)?;
        }
        let current = &self.http_listeners[&key];
        validate_h2_stream_read_grace_patch(
            (
                patch.h2_stream_read_grace_seconds,
                patch.h2_stream_idle_timeout_seconds,
            ),
            (
                current.h2_stream_read_grace_seconds,
                current.h2_stream_idle_timeout_seconds,
            ),
        )?;
        validate_proxy_protocol_trusted_sources_patch(
            patch.proxy_protocol_trusted_sources.as_ref(),
            patch.expect_proxy,
            &current.proxy_protocol_trusted_sources,
            current.expect_proxy,
        )?;

        let listener = self
            .http_listeners
            .get_mut(&key)
            .expect("listener_key_for_update returns a key present in the map");

        // Shared session-at-accept / per-connection knobs
        if let Some(v) = patch.public_address {
            listener.public_address = Some(v);
        }
        if let Some(v) = patch.expect_proxy {
            listener.expect_proxy = v;
        }
        if let Some(ref v) = patch.proxy_protocol_trusted_sources {
            listener.proxy_protocol_trusted_sources = v.sources.to_owned();
        }
        if let Some(ref v) = patch.sticky_name {
            listener.sticky_name = v.to_owned();
        }
        if let Some(v) = patch.front_timeout {
            listener.front_timeout = v;
        }
        if let Some(v) = patch.back_timeout {
            listener.back_timeout = v;
        }
        if let Some(v) = patch.connect_timeout {
            listener.connect_timeout = v;
        }
        if let Some(v) = patch.request_timeout {
            listener.request_timeout = v;
        }
        if let Some(v) = patch.elide_x_real_ip {
            listener.elide_x_real_ip = Some(v);
        }
        if let Some(v) = patch.send_x_real_ip {
            listener.send_x_real_ip = Some(v);
        }
        if let Some(v) = patch.elide_client_forwarding_headers {
            listener.elide_client_forwarding_headers = Some(v);
        }
        if let Some(v) = patch.h2c_prior_knowledge {
            listener.h2c_prior_knowledge = Some(v);
        }
        merge_listener_answers(
            &mut listener.http_answers,
            &mut listener.answers,
            patch.http_answers.as_ref(),
            &patch.answers,
        );
        // H2 flood knobs
        if let Some(v) = patch.h2_max_rst_stream_per_window {
            listener.h2_max_rst_stream_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_ping_per_window {
            listener.h2_max_ping_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_settings_per_window {
            listener.h2_max_settings_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_empty_data_per_window {
            listener.h2_max_empty_data_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_continuation_frames {
            listener.h2_max_continuation_frames = Some(v);
        }
        if let Some(v) = patch.h2_max_glitch_count {
            listener.h2_max_glitch_count = Some(v);
        }
        if let Some(v) = patch.h2_initial_connection_window {
            listener.h2_initial_connection_window = Some(v);
        }
        if let Some(v) = patch.h2_max_concurrent_streams {
            listener.h2_max_concurrent_streams = Some(v);
        }
        if let Some(v) = patch.h2_stream_shrink_ratio {
            listener.h2_stream_shrink_ratio = Some(v);
        }
        if let Some(v) = patch.h2_max_rst_stream_lifetime {
            listener.h2_max_rst_stream_lifetime = Some(v);
        }
        if let Some(v) = patch.h2_max_rst_stream_abusive_lifetime {
            listener.h2_max_rst_stream_abusive_lifetime = Some(v);
        }
        if let Some(v) = patch.h2_max_rst_stream_emitted_lifetime {
            listener.h2_max_rst_stream_emitted_lifetime = Some(v);
        }
        if let Some(v) = patch.h2_max_header_list_size {
            listener.h2_max_header_list_size = Some(v);
        }
        if let Some(v) = patch.h2_max_header_table_size {
            listener.h2_max_header_table_size = Some(v);
        }
        if let Some(v) = patch.h2_max_header_fields {
            listener.h2_max_header_fields = Some(v);
        }
        if let Some(v) = patch.h2_stream_refusal_percent {
            listener.h2_stream_refusal_percent = Some(v);
        }
        if let Some(v) = patch.h2_stream_idle_timeout_seconds {
            listener.h2_stream_idle_timeout_seconds = Some(v);
        }
        if let Some(v) = patch.h2_stream_read_grace_seconds {
            listener.h2_stream_read_grace_seconds = Some(v);
        }
        // 0 is valid for graceful_shutdown_deadline (means "wait forever")
        if let Some(v) = patch.h2_graceful_shutdown_deadline_seconds {
            listener.h2_graceful_shutdown_deadline_seconds = Some(v);
        }
        // 0 is valid for the drain too: it turns the soft-stop drain off.
        if let Some(v) = patch.drain_timeout_seconds {
            listener.drain_timeout_seconds = Some(v);
        }
        if let Some(v) = patch.h2_max_window_update_stream0_per_window {
            listener.h2_max_window_update_stream0_per_window = Some(v);
        }
        if let Some(ref v) = patch.sozu_id_header {
            listener.sozu_id_header = Some(v.to_owned());
        }
        if let Some(v) = patch.forwarded_headers {
            listener.forwarded_headers = Some(v);
        }
        Ok(())
    }

    /// The patch a configuration reload sends for an HTTPS listener that is
    /// already running with another client authentication policy.
    ///
    /// A reload replays `AddHttpsListener` for every listener of the file,
    /// and the state refuses it for an address it already holds, so a CA or
    /// CRL refreshed on disk would never reach the workers. With revocation
    /// expiry enforced, a CRL that could not be refreshed would end up
    /// rejecting every client. `None` when no listener is at that key, or
    /// when its policy already matches.
    pub fn client_auth_refresh(
        &self,
        listener: &HttpsListenerConfig,
    ) -> Option<UpdateHttpsListenerConfig> {
        let running = self.https_listeners.get(&listener.listener_key())?;
        let policy = listener.client_auth_policy();
        (running.client_auth_policy() != policy).then(|| UpdateHttpsListenerConfig {
            address: listener.address,
            client_auth_policy: Some(policy),
            ..Default::default()
        })
    }

    /// Validate and apply a partial patch to an existing HTTPS listener.
    ///
    /// Only `Some` fields in the patch are written; `None` fields preserve the
    /// current value. Returns `StateError::NotFound` if the address is unknown,
    /// `StateError::InvalidValue` if a flood-knob value is below the required
    /// minimum, an ALPN value is unknown, an `hsts` block lacks `enabled`, or
    /// another field is invalid.
    ///
    /// All-or-nothing (sozu-proxy/sozu#1703), as
    /// [`Self::update_http_listener`]: every fallible check runs before the
    /// first write.
    ///
    /// `hsts` is recorded as a full-object replacement, as the workers apply
    /// it, so `SaveState`, `ListListeners` and the replay to a new worker
    /// carry the patched listener default (sozu-proxy/sozu#1715). The
    /// `enabled` check makes the main process refuse the same patch every
    /// worker refuses (`ListenerError::HstsEnabledRequired` in
    /// `HttpsListener::update_config`, `crates/proto/src/https.rs`) instead of
    /// recording its fields while no worker applies them.
    fn update_https_listener(
        &mut self,
        patch: &UpdateHttpsListenerConfig,
    ) -> Result<(), StateError> {
        validate_h2_flood_knobs_https(patch)?;

        let key = listener_key_for_update(
            &self.https_listeners,
            patch.address.into(),
            ObjectKind::HttpsListener,
        )?;
        if let Some(ref alpn_wrapper) = patch.alpn_protocols {
            validate_alpn_protocols(&alpn_wrapper.values)?;
        }
        if let Some(ref v) = patch.sozu_id_header {
            validate_sozu_id_header(v)?;
        }
        if let Some(v) = patch.forwarded_headers {
            validate_forwarded_headers(v)?;
        }
        if let Some(ref hsts) = patch.hsts {
            validate_hsts_patch(hsts)?;
        }
        let current = &self.https_listeners[&key];
        validate_h2_stream_read_grace_patch(
            (
                patch.h2_stream_read_grace_seconds,
                patch.h2_stream_idle_timeout_seconds,
            ),
            (
                current.h2_stream_read_grace_seconds,
                current.h2_stream_idle_timeout_seconds,
            ),
        )?;
        validate_proxy_protocol_trusted_sources_patch(
            patch.proxy_protocol_trusted_sources.as_ref(),
            patch.expect_proxy,
            &current.proxy_protocol_trusted_sources,
            current.expect_proxy,
        )?;

        let listener = self
            .https_listeners
            .get_mut(&key)
            .expect("listener_key_for_update returns a key present in the map");

        // Shared session-at-accept / per-connection knobs
        if let Some(v) = patch.public_address {
            listener.public_address = Some(v);
        }
        if let Some(v) = patch.expect_proxy {
            listener.expect_proxy = v;
        }
        if let Some(ref v) = patch.proxy_protocol_trusted_sources {
            listener.proxy_protocol_trusted_sources = v.sources.to_owned();
        }
        if let Some(ref v) = patch.sticky_name {
            listener.sticky_name = v.to_owned();
        }
        if let Some(v) = patch.front_timeout {
            listener.front_timeout = v;
        }
        if let Some(v) = patch.back_timeout {
            listener.back_timeout = v;
        }
        if let Some(v) = patch.connect_timeout {
            listener.connect_timeout = v;
        }
        if let Some(v) = patch.request_timeout {
            listener.request_timeout = v;
        }
        if let Some(v) = patch.elide_x_real_ip {
            listener.elide_x_real_ip = Some(v);
        }
        if let Some(v) = patch.send_x_real_ip {
            listener.send_x_real_ip = Some(v);
        }
        if let Some(v) = patch.elide_client_forwarding_headers {
            listener.elide_client_forwarding_headers = Some(v);
        }
        merge_listener_answers(
            &mut listener.http_answers,
            &mut listener.answers,
            patch.http_answers.as_ref(),
            &patch.answers,
        );
        // HTTPS-only knobs
        // Full-object replacement, as the worker applies it.
        if let Some(hsts) = patch.hsts {
            listener.hsts = Some(hsts);
        }
        if let Some(ref alpn_wrapper) = patch.alpn_protocols {
            // Empty values vec = reset to default (runtime treats empty as default)
            listener.alpn_protocols = alpn_wrapper.values.clone();
        }
        if let Some(v) = patch.strict_sni_binding {
            listener.strict_sni_binding = Some(v);
        }
        if let Some(v) = patch.disable_http11 {
            listener.disable_http11 = Some(v);
        }
        if let Some(ref policy) = patch.client_auth_policy {
            listener.apply_client_auth_policy(policy);
        }
        // H2 flood knobs
        if let Some(v) = patch.h2_max_rst_stream_per_window {
            listener.h2_max_rst_stream_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_ping_per_window {
            listener.h2_max_ping_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_settings_per_window {
            listener.h2_max_settings_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_empty_data_per_window {
            listener.h2_max_empty_data_per_window = Some(v);
        }
        if let Some(v) = patch.h2_max_continuation_frames {
            listener.h2_max_continuation_frames = Some(v);
        }
        if let Some(v) = patch.h2_max_glitch_count {
            listener.h2_max_glitch_count = Some(v);
        }
        if let Some(v) = patch.h2_initial_connection_window {
            listener.h2_initial_connection_window = Some(v);
        }
        if let Some(v) = patch.h2_max_concurrent_streams {
            listener.h2_max_concurrent_streams = Some(v);
        }
        if let Some(v) = patch.h2_stream_shrink_ratio {
            listener.h2_stream_shrink_ratio = Some(v);
        }
        if let Some(v) = patch.h2_max_rst_stream_lifetime {
            listener.h2_max_rst_stream_lifetime = Some(v);
        }
        if let Some(v) = patch.h2_max_rst_stream_abusive_lifetime {
            listener.h2_max_rst_stream_abusive_lifetime = Some(v);
        }
        if let Some(v) = patch.h2_max_rst_stream_emitted_lifetime {
            listener.h2_max_rst_stream_emitted_lifetime = Some(v);
        }
        if let Some(v) = patch.h2_max_header_list_size {
            listener.h2_max_header_list_size = Some(v);
        }
        if let Some(v) = patch.h2_max_header_table_size {
            listener.h2_max_header_table_size = Some(v);
        }
        if let Some(v) = patch.h2_max_header_fields {
            listener.h2_max_header_fields = Some(v);
        }
        if let Some(v) = patch.h2_stream_refusal_percent {
            listener.h2_stream_refusal_percent = Some(v);
        }
        if let Some(v) = patch.h2_stream_idle_timeout_seconds {
            listener.h2_stream_idle_timeout_seconds = Some(v);
        }
        if let Some(v) = patch.h2_stream_read_grace_seconds {
            listener.h2_stream_read_grace_seconds = Some(v);
        }
        // 0 is valid for graceful_shutdown_deadline (means "wait forever")
        if let Some(v) = patch.h2_graceful_shutdown_deadline_seconds {
            listener.h2_graceful_shutdown_deadline_seconds = Some(v);
        }
        // 0 is valid for the drain too: it turns the soft-stop drain off.
        if let Some(v) = patch.drain_timeout_seconds {
            listener.drain_timeout_seconds = Some(v);
        }
        if let Some(v) = patch.h2_max_window_update_stream0_per_window {
            listener.h2_max_window_update_stream0_per_window = Some(v);
        }
        if let Some(ref v) = patch.sozu_id_header {
            listener.sozu_id_header = Some(v.to_owned());
        }
        if let Some(v) = patch.forwarded_headers {
            listener.forwarded_headers = Some(v);
        }
        Ok(())
    }

    /// Validate and apply a partial patch to an existing TCP listener.
    ///
    /// Only `Some` fields in the patch are written; `None` fields preserve the
    /// current value. Returns `StateError::NotFound` if the address is unknown.
    fn update_tcp_listener(&mut self, patch: &UpdateTcpListenerConfig) -> Result<(), StateError> {
        let key = listener_key_for_update(
            &self.tcp_listeners,
            patch.address.into(),
            ObjectKind::TcpListener,
        )?;
        let current = &self.tcp_listeners[&key];
        validate_proxy_protocol_trusted_sources_patch(
            patch.proxy_protocol_trusted_sources.as_ref(),
            patch.expect_proxy,
            &current.proxy_protocol_trusted_sources,
            current.expect_proxy,
        )?;
        let listener = self
            .tcp_listeners
            .get_mut(&key)
            .expect("listener_key_for_update returns a key present in the map");

        if let Some(v) = patch.public_address {
            listener.public_address = Some(v);
        }
        if let Some(v) = patch.expect_proxy {
            listener.expect_proxy = v;
        }
        if let Some(ref v) = patch.proxy_protocol_trusted_sources {
            listener.proxy_protocol_trusted_sources = v.sources.to_owned();
        }
        if let Some(v) = patch.front_timeout {
            listener.front_timeout = v;
        }
        if let Some(v) = patch.back_timeout {
            listener.back_timeout = v;
        }
        if let Some(v) = patch.connect_timeout {
            listener.connect_timeout = v;
        }
        // 0 is valid: it turns the soft-stop drain off.
        if let Some(v) = patch.drain_timeout_seconds {
            listener.drain_timeout_seconds = Some(v);
        }
        Ok(())
    }

    /// Validate and apply a partial patch to an existing UDP listener.
    ///
    /// Only `Some` fields in the patch are written; `None` fields preserve the
    /// current value. Returns `StateError::NotFound` if the address is unknown.
    fn update_udp_listener(&mut self, patch: &UpdateUdpListenerConfig) -> Result<(), StateError> {
        let key = listener_key_for_update(
            &self.udp_listeners,
            patch.address.into(),
            ObjectKind::UdpListener,
        )?;
        let listener = self
            .udp_listeners
            .get_mut(&key)
            .expect("listener_key_for_update returns a key present in the map");

        if let Some(v) = patch.public_address {
            listener.public_address = Some(v);
        }
        if let Some(v) = patch.front_timeout {
            listener.front_timeout = v;
        }
        if let Some(v) = patch.back_timeout {
            listener.back_timeout = v;
        }
        if let Some(v) = patch.max_rx_datagram_size {
            listener.max_rx_datagram_size = v;
        }
        if let Some(v) = patch.max_flows {
            listener.max_flows = v;
        }
        Ok(())
    }

    fn activate_listener(&mut self, activate: &ActivateListener) -> Result<(), StateError> {
        match ListenerType::try_from(activate.proxy).map_err(StateError::WrongFieldValue)? {
            ListenerType::Http => self
                .http_listeners
                .get_mut(&activate.listener_key())
                .map(|listener| listener.active = true)
                .ok_or(StateError::NotFound {
                    kind: ObjectKind::HttpListener,
                    id: activate.listener_key().to_string(),
                }),
            ListenerType::Https => self
                .https_listeners
                .get_mut(&activate.listener_key())
                .map(|listener| listener.active = true)
                .ok_or(StateError::NotFound {
                    kind: ObjectKind::HttpsListener,
                    id: activate.listener_key().to_string(),
                }),
            ListenerType::Tcp => self
                .tcp_listeners
                .get_mut(&activate.listener_key())
                .map(|listener| listener.active = true)
                .ok_or(StateError::NotFound {
                    kind: ObjectKind::TcpListener,
                    id: activate.listener_key().to_string(),
                }),
            ListenerType::Udp => self
                .udp_listeners
                .get_mut(&activate.listener_key())
                .map(|listener| listener.active = true)
                .ok_or(StateError::NotFound {
                    kind: ObjectKind::UdpListener,
                    id: activate.listener_key().to_string(),
                }),
        }
    }

    fn deactivate_listener(&mut self, deactivate: &DeactivateListener) -> Result<(), StateError> {
        match ListenerType::try_from(deactivate.proxy).map_err(StateError::WrongFieldValue)? {
            ListenerType::Http => self
                .http_listeners
                .get_mut(&deactivate.listener_key())
                .map(|listener| listener.active = false)
                .ok_or(StateError::NotFound {
                    kind: ObjectKind::HttpListener,
                    id: deactivate.listener_key().to_string(),
                }),
            ListenerType::Https => self
                .https_listeners
                .get_mut(&deactivate.listener_key())
                .map(|listener| listener.active = false)
                .ok_or(StateError::NotFound {
                    kind: ObjectKind::HttpsListener,
                    id: deactivate.listener_key().to_string(),
                }),
            ListenerType::Tcp => self
                .tcp_listeners
                .get_mut(&deactivate.listener_key())
                .map(|listener| listener.active = false)
                .ok_or(StateError::NotFound {
                    kind: ObjectKind::TcpListener,
                    id: deactivate.listener_key().to_string(),
                }),
            ListenerType::Udp => self
                .udp_listeners
                .get_mut(&deactivate.listener_key())
                .map(|listener| listener.active = false)
                .ok_or(StateError::NotFound {
                    kind: ObjectKind::UdpListener,
                    id: deactivate.listener_key().to_string(),
                }),
        }
    }

    /// Insert `front` under its route key in `fronts`, or refuse a duplicate.
    ///
    /// The HTTP and HTTPS frontend adds differ only by the map they index and
    /// the [`ObjectKind`] they report, so they share this body: a second copy
    /// of the admission logic is a second place for the route-key identity to
    /// drift. The added frontend gets the next arrival number in `order`, once
    /// it is stored, and so does every regex segment it creates in the trie of
    /// its address ([`record_segments_order`]): a refused add numbers nothing.
    /// An accepted add with a regex segment first numbers the segments a state
    /// written by an older release left unnumbered
    /// ([`number_inherited_segments`]), and counts itself on each of its
    /// segments once the counts are built ([`Self::http_regex_segment_rules`]).
    /// `kind`, [`ObjectKind::HttpsFrontend`] or [`ObjectKind::HttpFrontend`],
    /// chooses the protocol's maps; the other protocol's numbers, its
    /// frontends' and its segments', share the counter.
    fn add_frontend_to(
        &mut self,
        front: &RequestHttpFrontend,
        kind: ObjectKind,
    ) -> Result<(), StateError> {
        debug_assert!(
            matches!(kind, ObjectKind::HttpFrontend | ObjectKind::HttpsFrontend),
            "only an HTTP or HTTPS frontend is added to a frontend map"
        );
        let (fronts, order, segments, rules, others) = if matches!(kind, ObjectKind::HttpsFrontend)
        {
            (
                &mut self.https_fronts,
                &mut self.https_fronts_order,
                &mut self.https_regex_segments_order,
                &mut self.https_regex_segment_rules,
                [&self.http_fronts_order, &self.http_regex_segments_order],
            )
        } else {
            (
                &mut self.http_fronts,
                &mut self.http_fronts_order,
                &mut self.http_regex_segments_order,
                &mut self.http_regex_segment_rules,
                [&self.https_fronts_order, &self.https_regex_segments_order],
            )
        };
        let next_order = &mut self.next_front_order;
        let front_as_key = front.to_string();
        let before = fronts.len();

        if fronts.contains_key(&front_as_key) {
            debug_assert_eq!(
                fronts.len(),
                before,
                "a rejected duplicate {kind:?} add must not mutate the map"
            );
            return Err(StateError::Exists {
                kind,
                id: front_as_key,
            });
        }
        // The same rule the workers' router applies (sozu-proxy/sozu#1962),
        // held here too so a state built by any path, a TOML load included,
        // never stores an answer frontend a worker would refuse.
        if let Err(reason) = validate_answer_policy(front.redirect, front.answer_status) {
            debug_assert_eq!(
                fronts.len(),
                before,
                "a rejected answer policy must not mutate the map"
            );
            return Err(StateError::InvalidValue {
                field: "answer_status",
                reason,
            });
        }
        if let Err(reason) = validate_weighted_clusters(
            front.cluster_id.as_deref(),
            front.redirect,
            &front.weighted_clusters,
        ) {
            debug_assert_eq!(
                fronts.len(),
                before,
                "rejected weighted clusters must not mutate the map"
            );
            return Err(StateError::InvalidValue {
                field: "weighted_clusters",
                reason,
            });
        }
        let added =
            front
                .clone()
                .to_frontend()
                .map_err(|into_error| StateError::FrontendConversion {
                    frontend: front_as_key.to_owned(),
                    error: into_error.to_string(),
                })?;
        let opened = regex_segments(&added);
        if segments.is_empty() && !opened.is_empty() {
            number_inherited_segments(fronts, order, segments, others, next_order);
        }
        fronts.insert(front_as_key.to_owned(), added);
        record_front_order(
            order,
            [others[0], others[1], &*segments],
            next_order,
            &front_as_key,
        );
        record_segments_order(fronts, order, segments, &front_as_key, &opened);
        if let Some(rules) = rules {
            for segment in opened {
                *rules.entry(segment).or_insert(0) += 1;
            }
        }
        // On the duplicate and conversion-error paths the function already
        // returned, so reaching here means exactly one entry was inserted under
        // the route key.
        debug_assert!(
            fronts.contains_key(&front.to_string()),
            "adding a {kind:?} must insert the route key on success"
        );
        debug_assert_eq!(
            fronts.len(),
            before + 1,
            "adding a {kind:?} inserts exactly one entry on success"
        );
        Ok(())
    }

    /// Evict `front`'s route key from `fronts`, and its number from `order`, so
    /// that `order` numbers only stored frontends ([`Self::check_invariants`]).
    /// Adding the frontend again numbers it last, as a worker appends it last,
    /// because [`record_front_order`] overwrites the entry with a new number,
    /// not because of this eviction. A regex segment of its hostname that no
    /// trie rule crosses any longer loses its number, as the trie prunes it
    /// ([`forget_segments_of`]), once the segments a state written by an older
    /// release left unnumbered are numbered ([`number_inherited_segments`]).
    /// Shared by the HTTP and HTTPS frontend removals, chosen by `kind`, for the
    /// same reason [`Self::add_frontend_to`] is.
    fn remove_frontend_from(
        &mut self,
        front: &RequestHttpFrontend,
        kind: ObjectKind,
    ) -> Result<(), StateError> {
        debug_assert!(
            matches!(kind, ObjectKind::HttpFrontend | ObjectKind::HttpsFrontend),
            "only an HTTP or HTTPS frontend is removed from a frontend map"
        );
        let (fronts, order, segments, rules, others) = if matches!(kind, ObjectKind::HttpsFrontend)
        {
            (
                &mut self.https_fronts,
                &mut self.https_fronts_order,
                &mut self.https_regex_segments_order,
                &mut self.https_regex_segment_rules,
                [&self.http_fronts_order, &self.http_regex_segments_order],
            )
        } else {
            (
                &mut self.http_fronts,
                &mut self.http_fronts_order,
                &mut self.http_regex_segments_order,
                &mut self.http_regex_segment_rules,
                [&self.https_fronts_order, &self.https_regex_segments_order],
            )
        };
        let next_order = &mut self.next_front_order;
        let key = front.to_string();
        let before = fronts.len();
        // The route key names no cluster: a key freed by one cluster's
        // removal can be taken by another. Match the stored frontend only if
        // it belongs to a cluster the removal names, or a late removal for
        // the first cluster would evict the second one's route.
        match fronts.get(&key) {
            Some(stored) if is_about(front, stored) => {
                if segments.is_empty() && !regex_segments(stored).is_empty() {
                    number_inherited_segments(fronts, order, segments, others, next_order);
                }
                if let Some(removed) = fronts.remove(&key) {
                    forget_front_order(order, &key);
                    forget_segments_of(fronts, segments, rules, [&removed]);
                }
            }
            _ => {
                debug_assert_eq!(fronts.len(), before, "a refused removal must not mutate");
                return Err(StateError::NotFound {
                    kind,
                    id: front.to_string(),
                });
            }
        }
        debug_assert!(
            !fronts.contains_key(&key),
            "removing a frontend must evict the route key"
        );
        debug_assert_eq!(
            fronts.len(),
            before - 1,
            "removing a frontend drops exactly one entry"
        );
        Ok(())
    }

    /// Put the frontend of `replace` in the place of the one stored under its
    /// route key, or refuse and change nothing: no such frontend, another
    /// cluster than the ones the order allows ([`replaceable`]), another
    /// position, or a frontend that [`Self::add_frontend_to`] would refuse.
    ///
    /// The arrival number stays with the same priority. With another one, the
    /// frontend gets the next number: a worker moves the rule behind those of
    /// its new priority, the only place that a replay finds again. It is never
    /// a removal and an add: the hostname crosses the same regex segments
    /// before and after, so their numbers and their counts do not move, as the
    /// trie keeps the entries. The segments that a state written by an older
    /// release left unnumbered are numbered first, as a removal does, so that
    /// [`Self::place_of`] knows their numbers beforehand.
    fn replace_frontend_in(
        &mut self,
        replace: &ReplaceHttpFrontend,
        kind: ObjectKind,
    ) -> Result<(), StateError> {
        debug_assert!(
            matches!(kind, ObjectKind::HttpFrontend | ObjectKind::HttpsFrontend),
            "only an HTTP or HTTPS frontend is replaced in a frontend map"
        );
        let (fronts, order, segments, others) = if matches!(kind, ObjectKind::HttpsFrontend) {
            (
                &mut self.https_fronts,
                &mut self.https_fronts_order,
                &mut self.https_regex_segments_order,
                [&self.http_fronts_order, &self.http_regex_segments_order],
            )
        } else {
            (
                &mut self.http_fronts,
                &mut self.http_fronts_order,
                &mut self.http_regex_segments_order,
                [&self.https_fronts_order, &self.https_regex_segments_order],
            )
        };
        let next_order = &mut self.next_front_order;
        let front = &replace.frontend;
        let key = front.to_string();
        let Some(stored) = replaceable(fronts, replace) else {
            return Err(StateError::NotFound { kind, id: key });
        };
        let new = front.to_owned().to_frontend().map_err(|into_error| {
            StateError::FrontendConversion {
                frontend: key.to_owned(),
                error: into_error.to_string(),
            }
        })?;
        validate_replaced_position(stored.position, new.position)?;
        if let Err(reason) = validate_answer_policy(front.redirect, front.answer_status) {
            return Err(StateError::InvalidValue {
                field: "answer_status",
                reason,
            });
        }
        if let Err(reason) = validate_weighted_clusters(
            front.cluster_id.as_deref(),
            front.redirect,
            &front.weighted_clusters,
        ) {
            return Err(StateError::InvalidValue {
                field: "weighted_clusters",
                reason,
            });
        }

        let crossed = regex_segments(stored);
        debug_assert_eq!(
            crossed,
            regex_segments(&new),
            "a replacement crosses the regex segments of the frontend it replaces"
        );
        let changes_priority =
            stored.priority.unwrap_or_default() != new.priority.unwrap_or_default();
        let before = fronts.len();
        if segments.is_empty() && !crossed.is_empty() {
            number_inherited_segments(fronts, order, segments, others, next_order);
        }
        if changes_priority {
            record_front_order(order, [others[0], others[1], &*segments], next_order, &key);
        }
        let replaced = fronts.insert(key, new);

        debug_assert!(replaced.is_some(), "a replacement never adds a route key");
        debug_assert_eq!(
            fronts.len(),
            before,
            "a replacement keeps the number of frontends"
        );
        Ok(())
    }

    fn add_http_frontend(&mut self, front: &RequestHttpFrontend) -> Result<(), StateError> {
        self.add_frontend_to(front, ObjectKind::HttpFrontend)
    }

    fn add_https_frontend(&mut self, front: &RequestHttpFrontend) -> Result<(), StateError> {
        self.add_frontend_to(front, ObjectKind::HttpsFrontend)
    }

    fn remove_http_frontend(&mut self, front: &RequestHttpFrontend) -> Result<(), StateError> {
        self.remove_frontend_from(front, ObjectKind::HttpFrontend)
    }

    fn remove_https_frontend(&mut self, front: &RequestHttpFrontend) -> Result<(), StateError> {
        self.remove_frontend_from(front, ObjectKind::HttpsFrontend)
    }

    /// Leave only certificates in the certificates and the chains of a state that was not
    /// built by [`ConfigState::dispatch`]: the one of a main process that a hot upgrade
    /// replaces, which may have accepted a chain with a private key in it.
    ///
    /// Each object that needed it is named, with what it lost.
    pub fn keep_certificates(&mut self) -> Vec<(String, IgnoredBlocks)> {
        let certificates = self
            .certificates
            .values_mut()
            .flat_map(|certificates| certificates.iter_mut())
            .map(|(fingerprint, certificate)| {
                let ignored = certificate.keep_certificates();
                (format!("certificate {fingerprint}"), ignored)
            });
        let listeners = self.https_listeners.values_mut().map(|listener| {
            let ignored = listener.keep_certificates();
            (format!("HTTPS listener {}", listener.address), ignored)
        });
        certificates
            .chain(listeners)
            .filter(|(_, ignored)| !ignored.is_empty())
            .collect()
    }

    fn add_certificate(&mut self, add: &AddCertificate) -> Result<(), StateError> {
        let mut add = add.clone();
        // What the state holds is shown, saved and handed over. The main process has
        // warned already (`keep_certificates`, `crates/bin/src/command/requests.rs`).
        add.certificate.keep_certificates();
        let fingerprint = add
            .certificate
            .fingerprint()
            .map_err(StateError::AddCertificate)?;
        let address: SocketAddr = add.address.into();

        // Duplicate AddCertificate is historically a complete no-op keyed by
        // leaf fingerprint. In particular it must not rewrite material,
        // expiration metadata or selection order from a differing retry.
        if self
            .certificates
            .get(&address)
            .is_some_and(|entries| entries.contains_key(&fingerprint))
        {
            let names_bytes = add
                .certificate
                .names
                .iter()
                .fold(0usize, |total, name| total.saturating_add(name.len()));
            info!(
                "Skip loading certificate with fingerprint_bytes={} names_count={} names_bytes={} on listener '{}', the certificate is already present.",
                fingerprint.0.len(),
                add.certificate.names.len(),
                names_bytes,
                add.address
            );
            return Ok(());
        }

        // Both fallible steps (`fingerprint()` above, `apply_overriding_names`
        // below -- the latter re-parses as X.509 when `names` is empty, so
        // well-formed PEM armor around invalid DER content still fails here)
        // run BEFORE `self.certificates` is touched. `entry(..).or_default()`
        // unconditionally materialises a bucket for the address, including a
        // brand-new one; ordering it after either fallible step used to leave
        // a dangling empty bucket for a previously-absent address on a
        // rejected add -- the same "mutate before the fallible step" defect
        // class as sozu-proxy/sozu#1404's `replace_certificate`, found while
        // adding certificate coverage to `check_invariants` for that issue.
        add.certificate
            .apply_overriding_names()
            .map_err(StateError::AddCertificate)?;
        let trusted_next_order = self.certificate_metadata_is_trusted(address).then(|| {
            self.certificate_metadata
                .get(&address)
                .and_then(|index| index.next_order)
                .expect("trusted metadata index must carry its next ordinal")
        });
        let normalized_metadata = trusted_next_order
            .is_none()
            .then(|| self.normalized_certificate_metadata_for_address(address));
        let entry = self.certificates.entry(address).or_default();
        let before = entry.len();
        entry.insert(fingerprint.clone(), add.certificate);
        if let Some(insertion_order) = trusted_next_order {
            let metadata = self
                .certificate_metadata
                .get_mut(&address)
                .expect("trusted metadata index must remain present");
            metadata.entries.insert(
                fingerprint.clone(),
                CertificateMetadata {
                    expired_at: add.expired_at,
                    insertion_order,
                },
            );
            metadata.next_order = Some(insertion_order + 1);
        } else {
            // The existing index came from a legacy or externally
            // deserialized state. Validation above has completed, so it is
            // now safe to normalize once and commit the new entry.
            let mut metadata =
                normalized_metadata.expect("untrusted metadata must have a normalized candidate");
            let insertion_order = metadata.entries.len() as u64;
            metadata.entries.insert(
                fingerprint.clone(),
                CertificateMetadata {
                    expired_at: add.expired_at,
                    insertion_order,
                },
            );
            metadata.next_order = Some(insertion_order + 1);
            self.certificate_metadata.insert(address, metadata);
        }
        debug_assert!(
            entry.contains_key(&fingerprint),
            "add_certificate must insert the fingerprint under its address"
        );
        debug_assert_eq!(
            entry.len(),
            before + 1,
            "add_certificate inserts exactly one fingerprint on the new path"
        );
        Ok(())
    }

    fn remove_certificate(&mut self, remove: &RemoveCertificate) -> Result<(), StateError> {
        let fingerprint = Fingerprint(
            hex::decode(&remove.fingerprint)
                .map_err(|decode_error| StateError::RemoveCertificate(decode_error.to_string()))?,
        );
        let address = remove.address.into();

        if self
            .certificates
            .get(&address)
            .is_none_or(|entries| !entries.contains_key(&fingerprint))
        {
            return Ok(());
        }

        let mut metadata = self.take_certificate_metadata_for_state_change(address);
        Self::remove_certificate_metadata(&mut metadata, &fingerprint);

        let became_empty = if let Some(index) = self.certificates.get_mut(&address) {
            index.remove(&fingerprint);
            debug_assert!(
                !index.contains_key(&fingerprint),
                "remove_certificate must evict the fingerprint when the address is known"
            );
            index.is_empty()
        } else {
            false
        };

        // Mirror `CertificateResolver::remove_certificate`'s
        // `name_fingerprint_idx` cleanup (`crates/proto/src/tls.rs`, #1202): an
        // address bucket emptied by removing its last certificate must not
        // linger as a dangling `self.certificates[address] == {}` entry.
        // That leftover was reachable through ordinary
        // `AddCertificate`+`RemoveCertificate` and broke
        // `generate_requests`'s own round-trip postcondition (an empty
        // bucket contributes zero `AddCertificate` requests, so replaying
        // them into a fresh `ConfigState` never recreates the entry).
        // Found while adding certificate coverage to `check_invariants` for
        // sozu-proxy/sozu#1404.
        if became_empty {
            self.certificates.remove(&address);
            self.certificate_metadata.remove(&address);
        } else {
            self.certificate_metadata.insert(address, metadata);
        }

        Ok(())
    }

    /// - check that the address is known
    /// - calculate the new fingerprint (fallible: parses the PEM)
    /// - insert the new certificate with the new fingerprint as key
    /// - check that the new entry is present in the certificates hashmap
    /// - only then remove the old certificate, using the old fingerprint
    ///
    /// Add-before-remove ordering, mirroring the fix applied to
    /// `CertificateResolver::replace_certificate` in `crates/proto/src/tls.rs` for
    /// the same defect (sozu-proxy/sozu#1202, closing #774): computing the
    /// new fingerprint is fallible, so nothing is removed until the
    /// replacement is safely stored. A malformed PEM therefore leaves the
    /// address's certificate map untouched instead of emptied
    /// (sozu-proxy/sozu#1404). This also makes the idempotent case (old
    /// fingerprint == new fingerprint, e.g. an operator or ACME retry loop
    /// resubmitting the same PEM) naturally safe: the entry is
    /// (re-)inserted and then deliberately NOT removed, instead of being
    /// removed right after being re-inserted under the same key.
    fn replace_certificate(&mut self, replace: &ReplaceCertificate) -> Result<(), StateError> {
        let replace_address = replace.address.into();
        let old_fingerprint = Fingerprint(
            hex::decode(&replace.old_fingerprint)
                .map_err(|decode_error| StateError::RemoveCertificate(decode_error.to_string()))?,
        );

        if !self.certificates.contains_key(&replace_address) {
            return Err(StateError::NotFound {
                kind: ObjectKind::Certificate,
                id: replace.address.to_string(),
            });
        }

        let mut new_certificate = replace.new_certificate.to_owned();
        new_certificate.keep_certificates();
        new_certificate
            .apply_overriding_names()
            .map_err(|error| StateError::ReplaceCertificate(error.to_string()))?;
        let new_fingerprint = Fingerprint(
            calculate_fingerprint(new_certificate.certificate.as_bytes()).map_err(
                |fingerprint_err| StateError::ReplaceCertificate(fingerprint_err.to_string()),
            )?,
        );
        let stored_material_matches = self
            .certificates
            .get(&replace_address)
            .and_then(|entries| entries.get(&new_fingerprint))
            .is_some_and(|stored| stored == &new_certificate);
        let stored_expiration_matches = self
            .certificate_metadata
            .get(&replace_address)
            .and_then(|metadata| metadata.entries.get(&new_fingerprint))
            .and_then(|metadata| metadata.expired_at)
            == replace.new_expired_at;

        // A byte-for-byte effective self-replace is a complete no-op. Return
        // before normalizing legacy metadata so successful no-op commands keep
        // their historical behavior and cost.
        if old_fingerprint == new_fingerprint
            && stored_material_matches
            && stored_expiration_matches
        {
            return Ok(());
        }

        let mut metadata = self.take_certificate_metadata_for_state_change(replace_address);
        // Nothing new: the certificate keeps its place, as it does in the
        // resolver of a worker, which compares the effective expirations
        // (`CertificateResolver::replace_certificate`, `crates/proto/src/tls.rs`).
        // An override that says what the certificate says is recorded all the
        // same, so that `diff` reaches the state it was asked for.
        let new_material_already_stored = stored_material_matches
            && metadata
                .entries
                .get_mut(&new_fingerprint)
                .is_some_and(|stored| {
                    let expires_the_same =
                        new_certificate.expires_the_same(stored.expired_at, replace.new_expired_at);
                    if expires_the_same {
                        stored.expired_at = replace.new_expired_at;
                    }
                    expires_the_same
                });

        let certificates =
            self.certificates
                .get_mut(&replace_address)
                .ok_or(StateError::ReplaceCertificate(
                    "Unlikely error. This entry in the certificate hashmap should be present"
                        .to_owned(),
                ))?;

        if !new_material_already_stored {
            certificates.remove(&new_fingerprint);
            Self::remove_certificate_metadata(&mut metadata, &new_fingerprint);
        }
        if old_fingerprint != new_fingerprint {
            certificates.remove(&old_fingerprint);
            Self::remove_certificate_metadata(&mut metadata, &old_fingerprint);
        }
        if !new_material_already_stored {
            let insertion_order = metadata.entries.len() as u64;
            certificates.insert(new_fingerprint.clone(), new_certificate);
            metadata.entries.insert(
                new_fingerprint.clone(),
                CertificateMetadata {
                    expired_at: replace.new_expired_at,
                    insertion_order,
                },
            );
            metadata.next_order = Some(insertion_order + 1);
        }
        self.certificate_metadata.insert(replace_address, metadata);

        // Postcondition: the new fingerprint is keyed under the address, and
        // (unless old and new collide, e.g. a self-replace) the old one is gone.
        debug_assert!(
            self.certificates
                .get(&replace_address)
                .is_some_and(|certs| certs.contains_key(&new_fingerprint)),
            "replace_certificate must leave the new fingerprint present"
        );
        debug_assert!(
            new_fingerprint == old_fingerprint
                || self
                    .certificates
                    .get(&replace_address)
                    .is_none_or(|certs| !certs.contains_key(&old_fingerprint)),
            "replace_certificate must evict the old fingerprint unless it equals the new one"
        );
        Ok(())
    }

    /// Admission control mirrors the worker's `validate_new_tcp_front`
    /// (`crates/proto/src/tcp.rs`) so the master never persists a route its own
    /// workers reject on the next fan-out (sozu-proxy/sozu#1290): the
    /// command server mutates master state before dispatching to workers,
    /// and a worker NACK never rolls the master back. Every check below
    /// runs, and every canonicalization is computed, BEFORE `self.tcp_fronts`
    /// is touched -- an early `Err` return is a true no-op on `self`.
    fn add_tcp_frontend(&mut self, front: &RequestTcpFrontend) -> Result<(), StateError> {
        let address: SocketAddr = front.address.into();

        // The other order of `add_cluster`'s check: a TCP frontend may not
        // join a cluster that keys on a request header or cookie.
        if self
            .clusters
            .get(front.cluster_id.as_str())
            .is_some_and(|cluster| {
                cluster.affinity_header.is_some() || cluster.affinity_cookie.is_some()
            })
        {
            return Err(StateError::InvalidTcpFrontend {
                address,
                reason: TCP_CLUSTER_AFFINITY_KEY.to_owned(),
            });
        }

        // Canonicalize first: shape-validate and lowercase `sni` through the
        // SAME `validate_sni_pattern` config-load and the worker use, and
        // reduce `alpn` to its canonical sorted+deduped set. Both canonical
        // forms are what gets stored (so the state's own hashing/diffing/
        // `generate_requests` replay sees one identity per route,
        // independent of how the caller cased/ordered its request) AND what
        // every admission check below compares against.
        let normalized_sni = match &front.sni {
            Some(sni) => Some(validate_sni_pattern(sni).map_err(|config_error| {
                StateError::InvalidTcpFrontend {
                    address,
                    reason: format!("sni {sni:?} failed SNI shape validation: {config_error}"),
                }
            })?),
            None => None,
        };
        let alpn = canonical_tcp_alpn(&front.alpn);

        // Worker parity (`validate_new_tcp_front`'s first no-SNI check):
        // alpn only matches within an SNI-scoped preread, so a frontend
        // without sni would silently ignore its alpn list. Config-load's
        // `to_tcp_front` already rejects this shape; a raw `AddTcpFrontend`
        // over the command socket must not slip past the master either.
        if normalized_sni.is_none() && !alpn.is_empty() {
            return Err(StateError::InvalidTcpFrontend {
                address,
                reason: format!(
                    "alpn = {alpn:?} set without sni: alpn only matches within an SNI-scoped \
                     preread, so a frontend without sni would silently ignore its alpn list"
                ),
            });
        }

        let total_before = self.count_tcp_frontends_raw();

        // Listener-wide scan across ALL clusters' buckets at this address --
        // the previous check only walked `front.cluster_id`'s own bucket, so
        // a duplicate identity, a no-SNI/SNI mix, a second catch-all, or an
        // overlapping ALPN set under a DIFFERENT cluster_id all used to pass
        // here and then fail on every worker.
        let mut listener_has_no_sni_front = false;
        let mut listener_has_sni_front = false;
        for existing in self
            .tcp_fronts
            .values()
            .flatten()
            .filter(|existing| existing.address == address)
        {
            if tcp_frontend_matches(existing, address, &normalized_sni, &alpn) {
                return Err(StateError::Exists {
                    kind: ObjectKind::TcpFrontend,
                    id: format!(
                        "TcpFrontend {{ address: {address}, sni: {normalized_sni:?}, \
                         alpn: {alpn:?} }}"
                    ),
                });
            }
            match &existing.sni {
                None => listener_has_no_sni_front = true,
                Some(existing_sni) => {
                    listener_has_sni_front = true;
                    // Catch-all / ALPN-overlap only matter between two
                    // SNI-scoped fronts sharing the exact same normalized
                    // sni -- exact and wildcard patterns are DISTINCT keys
                    // here, never matched against each other (no trie
                    // matching in `ConfigState`), mirroring the worker's own
                    // `accept_wildcard: false` self-lookup.
                    if normalized_sni.as_deref() != Some(existing_sni.as_str()) {
                        continue;
                    }
                    let existing_is_catch_all = existing.alpn.is_empty();
                    let new_is_catch_all = alpn.is_empty();
                    if existing_is_catch_all && new_is_catch_all {
                        return Err(StateError::InvalidTcpFrontend {
                            address,
                            reason: format!(
                                "sni {existing_sni:?} already has a catch-all (empty alpn) \
                                 frontend: at most one frontend per (address, sni) may omit \
                                 alpn"
                            ),
                        });
                    }
                    // A catch-all coexisting with an ALPN-scoped sibling on
                    // the same sni is legal (worker parity: `AlpnMatcher::Any`
                    // only conflicts with another `Any`, never with a
                    // `OneOf`) -- only two ALPN-scoped fronts can overlap.
                    if !existing_is_catch_all
                        && !new_is_catch_all
                        && let Some(overlap) = alpn
                            .iter()
                            .find(|protocol| existing.alpn.contains(protocol))
                    {
                        return Err(StateError::InvalidTcpFrontend {
                            address,
                            reason: format!(
                                "sni {existing_sni:?} already has a frontend matching ALPN \
                                 protocol {overlap:?}: ALPN matchers for the same (address, \
                                 sni) must not overlap"
                            ),
                        });
                    }
                }
            }
        }
        match &normalized_sni {
            None if listener_has_sni_front => {
                return Err(StateError::InvalidTcpFrontend {
                    address,
                    reason: "a no-SNI frontend cannot be added to a listener that already has \
                             SNI-scoped routes"
                        .to_string(),
                });
            }
            Some(_) if listener_has_no_sni_front => {
                return Err(StateError::InvalidTcpFrontend {
                    address,
                    reason: "an SNI-scoped frontend cannot be added to a listener that already \
                             has a no-SNI catch-all cluster"
                        .to_string(),
                });
            }
            _ => {}
        }
        // POST: every admission check above either returned `Err` or fell
        // through -- none of them may mutate `self`, so the total frontend
        // count observed before the scan must still hold at this point.
        debug_assert_eq!(
            self.count_tcp_frontends_raw(),
            total_before,
            "add_tcp_frontend must not mutate tcp_fronts before every admission check has \
             passed"
        );

        let tcp_frontend = TcpFrontend {
            cluster_id: front.cluster_id.as_str().into(),
            address,
            tags: front.tags.clone(),
            sni: normalized_sni,
            alpn,
        };
        let tcp_frontends = self
            .tcp_fronts
            .entry(tcp_frontend.cluster_id.clone())
            .or_default();
        let before = tcp_frontends.len();
        debug_assert_eq!(
            *tcp_frontend.cluster_id, *front.cluster_id,
            "the built frontend must carry its bucket's cluster_id"
        );
        tcp_frontends.push(tcp_frontend);
        debug_assert_eq!(
            tcp_frontends.len(),
            before + 1,
            "add_tcp_frontend appends exactly one entry"
        );
        Ok(())
    }

    fn remove_tcp_frontend(
        &mut self,
        front_to_remove: &RequestTcpFrontend,
    ) -> Result<(), StateError> {
        let tcp_frontends =
            self.tcp_fronts
                .get_mut(front_to_remove.cluster_id.as_str())
                .ok_or(StateError::NotFound {
                    kind: ObjectKind::TcpFrontend,
                    id: format!(
                        "RequestTcpFrontend {{ cluster_id: {:?}, address: {:?}, tags: {:?}, sni: {:?}, alpn: {:?} }}",
                        front_to_remove.cluster_id,
                        front_to_remove.address,
                        front_to_remove.tags,
                        front_to_remove.sni,
                        front_to_remove.alpn,
                    ),
                })?;

        let len = tcp_frontends.len();
        let remove_address: SocketAddr = front_to_remove.address.into();
        // Canonicalize for matching, mirroring add_tcp_frontend and the
        // worker: lowercase `sni` (the SNI-preread core normalizes to
        // lowercase before ever looking a route up, and `TcpFrontend.sni` is
        // stored in that same normalized form) and reduce `alpn` to its
        // canonical sorted+deduped set, so a request differing only in sni
        // case or alpn order still matches the stored frontend instead of
        // falling through to `NoChange`. Shape is intentionally NOT
        // re-validated here: a malformed pattern could never have been
        // stored post-fix, so it simply matches nothing below.
        let remove_sni = front_to_remove.sni.as_deref().map(str::to_ascii_lowercase);
        let remove_alpn = canonical_tcp_alpn(&front_to_remove.alpn);
        // INV: removal identity mirrors add_tcp_frontend's (address, sni,
        // alpn) key — removing one SNI-scoped frontend on a listener must
        // not also evict a sibling frontend at the same address with a
        // different sni/alpn.
        tcp_frontends.retain(|front| {
            !tcp_frontend_matches(front, remove_address, &remove_sni, &remove_alpn)
        });
        let after = tcp_frontends.len();
        if after == len {
            return Err(StateError::NoChange);
        }
        // `retain` may drop more than one entry only if duplicates on the same
        // (address, sni, alpn) ever existed; `add_tcp_frontend` forbids that,
        // so a successful removal must drop exactly one and leave none
        // matching.
        debug_assert_eq!(
            after,
            len - 1,
            "remove_tcp_frontend drops exactly one entry"
        );
        debug_assert!(
            !tcp_frontends.iter().any(|f| tcp_frontend_matches(
                f,
                remove_address,
                &remove_sni,
                &remove_alpn
            )),
            "remove_tcp_frontend must leave no frontend matching the removed (address, sni, alpn)"
        );
        // A cluster that lost its last frontend is one that never had any.
        if after == 0 {
            self.tcp_fronts.remove(front_to_remove.cluster_id.as_str());
        }
        Ok(())
    }

    /// Admits at most ONE UDP frontend per address, across every cluster.
    ///
    /// UDP has no routing discriminator: a datagram carries no SNI, no `Host`
    /// header and no path, so the listener address IS the entire routing key
    /// and no attribute of an incoming datagram could pick between two
    /// frontends bound to it. TCP legitimately hosts several frontends per
    /// address because `(address, sni, alpn)` discriminates; UDP has no
    /// equivalent.
    ///
    /// The worker cannot represent a second claim either:
    /// `UdpProxy::add_udp_front` (`crates/proto/src/udp.rs`) overwrites
    /// `listener.cluster_id` and `listener.set_tags(address, ...)`, and
    /// `cluster_for_listener: HashMap<Token, ClusterId>` holds strictly one
    /// cluster per listener token, one listener per address. So the state used
    /// to admit two shapes the datapath silently collapsed to whichever
    /// frontend was applied LAST: two frontends at one (cluster, address)
    /// differing only in their tags, and -- with no check at all, because the
    /// scan never left `front.cluster_id`'s own bucket -- two DIFFERENT
    /// clusters claiming one address.
    ///
    /// Both are refused here instead, which is the same listener-wide
    /// admission [`Self::add_tcp_frontend`] performs for its own key. Every
    /// check runs BEFORE `self.udp_fronts` is touched, so an early `Err`
    /// return is a true no-op on `self` -- the `entry(...).or_default()` that
    /// used to open the bucket first now runs only once admission has passed.
    fn add_udp_frontend(&mut self, front: &RequestUdpFrontend) -> Result<(), StateError> {
        let address: SocketAddr = front.address.into();
        let udp_frontend = UdpFrontend {
            cluster_id: front.cluster_id.as_str().into(),
            address,
            tags: front.tags.clone(),
        };

        if self
            .backends
            .get(front.cluster_id.as_str())
            .is_some_and(|backends| backends.iter().any(|b| b.unix_path.is_some()))
        {
            return Err(StateError::InvalidValue {
                field: "unix_path",
                reason: UDP_UNIX_BACKEND_REFUSED,
            });
        }

        let total_before = self.count_udp_frontends_raw();

        // Listener-wide scan across ALL clusters' buckets at this address, as
        // `add_tcp_frontend` does: the previous check only walked
        // `front.cluster_id`'s own bucket, so a second cluster claiming the
        // same address never met a check at all.
        if let Some(current) = self
            .udp_fronts
            .values()
            .flatten()
            .find(|existing| existing.address == address)
        {
            // An exact re-add of the identity `add_udp_frontend` already
            // admitted stays `Exists`, the answer every other add gives for
            // its own key and the one whose message tells the operator to
            // remove it first or send the corresponding update.
            if *current == udp_frontend {
                return Err(StateError::Exists {
                    kind: ObjectKind::UdpFrontend,
                    id: format!("{udp_frontend:?}"),
                });
            }
            return Err(StateError::UdpFrontendAddressTaken {
                address,
                cluster_id: udp_frontend.cluster_id.clone(),
                current_cluster_id: current.cluster_id.clone(),
                current_tags: current.tags.clone(),
            });
        }

        // POST: every admission check above either returned `Err` or fell
        // through -- none of them may mutate `self`, so the total frontend
        // count observed before the scan must still hold at this point.
        debug_assert_eq!(
            self.count_udp_frontends_raw(),
            total_before,
            "add_udp_frontend must not mutate udp_fronts before every admission check has passed"
        );

        let udp_frontends = self
            .udp_fronts
            .entry(udp_frontend.cluster_id.clone())
            .or_default();
        let before = udp_frontends.len();
        udp_frontends.push(udp_frontend);
        debug_assert_eq!(
            udp_frontends.len(),
            before + 1,
            "add_udp_frontend appends exactly one entry"
        );
        // INV: a UDP listener address is the ENTIRE routing key, so exactly
        // one frontend may hold it across every cluster -- the model the
        // worker's one-cluster-per-listener-token datapath can represent.
        debug_assert_eq!(
            self.udp_fronts
                .values()
                .flatten()
                .filter(|existing| existing.address == address)
                .count(),
            1,
            "add_udp_frontend must leave exactly one frontend on an address, across all clusters"
        );
        Ok(())
    }

    fn remove_udp_frontend(
        &mut self,
        front_to_remove: &RequestUdpFrontend,
    ) -> Result<(), StateError> {
        let udp_frontends = self
            .udp_fronts
            .get_mut(front_to_remove.cluster_id.as_str())
            .ok_or(StateError::NotFound {
                kind: ObjectKind::UdpFrontend,
                id: format!("{front_to_remove:?}"),
            })?;

        let len = udp_frontends.len();
        let remove_address: SocketAddr = front_to_remove.address.into();
        // INV: removal identity mirrors add_udp_frontend's
        // (cluster_id, address, tags) key -- the bucket this `get_mut`
        // returned already scopes `cluster_id`, exactly as
        // `tcp_frontend_matches` leaves it to `remove_tcp_frontend`'s own
        // bucket lookup. The tags stay load-bearing now that
        // `add_udp_frontend` admits one frontend per address across every
        // cluster: a remove that omits them matches only a frontend stored
        // with no tags, so against a TAGGED frontend on that address it must
        // answer `NoChange` rather than clear it.
        let matches_removal = |front: &UdpFrontend| {
            front.address == remove_address && front.tags == front_to_remove.tags
        };
        udp_frontends.retain(|front| !matches_removal(front));
        let after = udp_frontends.len();
        if after == len {
            return Err(StateError::NoChange);
        }
        // `retain` may drop more than one entry only if duplicates on the same
        // (cluster_id, address, tags) ever existed; `add_udp_frontend` forbids
        // that, so a successful removal must drop exactly one and leave none
        // matching.
        debug_assert_eq!(
            after,
            len - 1,
            "remove_udp_frontend drops exactly one entry"
        );
        debug_assert!(
            !udp_frontends.iter().any(matches_removal),
            "remove_udp_frontend must leave no frontend matching the removed (address, tags)"
        );
        // A cluster that lost its last frontend is one that never had any.
        if after == 0 {
            self.udp_fronts.remove(front_to_remove.cluster_id.as_str());
        }
        Ok(())
    }

    /// Why `request` would put a backend with a `unix_path` in one cluster with
    /// a health check that needs the IP address of every backend, because it
    /// sets a `port` or verifies that address in a certificate
    /// (`sozu_command::config::health_check_unix_refusal`), in either order of
    /// arrival: the check set on a cluster that holds a unix backend
    /// (`AddCluster`, `SetHealthCheck`), or a unix backend added to a cluster
    /// that has such a check.
    ///
    /// `None` for every other request, and for one a more specific refusal
    /// already covers (an unknown cluster, an invalid health check, a UDP
    /// cluster, a `unix_path` that does not parse), so those diagnostics keep
    /// their precedence. The worker asks this before dispatching, because it
    /// must not touch its proxies for a request the state refuses.
    pub fn health_check_port_unix_conflict(&self, request: &RequestType) -> Option<&'static str> {
        let holds_unix_backend = |cluster_id: &str| {
            self.backends
                .get(cluster_id)
                .is_some_and(|backends| backends.iter().any(|b| b.unix_path.is_some()))
        };
        let refusal = |config: &crate::proto::command::HealthCheckConfig, cluster_id: &str| {
            crate::config::health_check_unix_refusal(config).filter(|_| {
                holds_unix_backend(cluster_id)
                    && crate::config::validate_health_check_config(config).is_ok()
            })
        };
        match request {
            RequestType::AddCluster(cluster)
            | RequestType::AddClusterWithRequestLatency(cluster)
                if cluster.udp.is_none() =>
            {
                cluster
                    .health_check
                    .as_ref()
                    .and_then(|config| refusal(config, &cluster.cluster_id))
            }
            RequestType::SetHealthCheck(set)
                if self.clusters.contains_key(set.cluster_id.as_str()) =>
            {
                refusal(&set.config, &set.cluster_id)
            }
            RequestType::SetProtectedHealthCheck(set)
                if self.clusters.contains_key(set.cluster_id.as_str()) =>
            {
                refusal(&set.config, &set.cluster_id)
            }
            RequestType::AddBackend(add) | RequestType::AddUnixBackend(add) => {
                let is_admissible = add.unix_path.as_deref().is_some_and(|unix_path| {
                    crate::config::parse_backend_unix_path(unix_path).is_ok()
                        && !self.is_udp_cluster(&add.cluster_id)
                });
                self.clusters
                    .get(add.cluster_id.as_str())
                    .and_then(|cluster| cluster.health_check.as_ref())
                    .and_then(crate::config::health_check_unix_refusal)
                    .filter(|_| is_admissible)
            }
            _ => None,
        }
    }

    /// Whether `request` adds a frontend or a certificate to an address where this state
    /// holds no listener that takes it. The state keeps both when their listener is
    /// removed, and a worker gives them to the listener that comes back
    /// (`Worker::notify_add_https_listener`, `crates/proto/src/server.rs`).
    pub fn waits_for_its_listener(&self, request: &RequestType) -> bool {
        match request {
            RequestType::AddHttpFrontend(front)
            | RequestType::AddHttpFrontendWithSilentClose(front)
            | RequestType::AddHttpFrontendWithAnswer(front)
            | RequestType::AddHttpFrontendWithPriority(front)
            | RequestType::AddHttpFrontendWithExtendedRedirect(front)
            | RequestType::AddHttpFrontendWithWeightedClusters(front)
            | RequestType::AddHttpFrontendWithHeaderPredicates(front) => {
                is_absent(&self.http_listeners, front.address)
            }
            RequestType::AddHttpsFrontend(front)
            | RequestType::AddHttpsFrontendWithSilentClose(front)
            | RequestType::AddHttpsFrontendWithAnswer(front)
            | RequestType::AddHttpsFrontendWithPriority(front)
            | RequestType::AddHttpsFrontendWithExtendedRedirect(front)
            | RequestType::AddHttpsFrontendWithWeightedClusters(front)
            | RequestType::AddHttpsFrontendWithHeaderPredicates(front) => {
                is_absent(&self.https_listeners, front.address)
            }
            RequestType::AddCertificate(add) => is_absent(&self.https_listeners, add.address),
            RequestType::AddTcpFrontend(front) => is_absent(&self.tcp_listeners, front.address),
            RequestType::AddUdpFrontend(front) => is_absent(&self.udp_listeners, front.address),
            _ => false,
        }
    }

    /// Whether `request` removes or replaces a frontend or a certificate at an address
    /// where this state holds no listener that takes it. No proxy has it then
    /// ([`Self::waits_for_its_listener`]): this state is all there is to change.
    pub fn changes_what_waits_for_its_listener(&self, request: &RequestType) -> bool {
        match request {
            RequestType::RemoveHttpFrontend(front)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(front) => {
                is_absent(&self.http_listeners, front.address)
            }
            RequestType::ReplaceHttpFrontend(replace) => {
                is_absent(&self.http_listeners, replace.frontend.address)
            }
            RequestType::RemoveHttpsFrontend(front)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(front) => {
                is_absent(&self.https_listeners, front.address)
            }
            RequestType::ReplaceHttpsFrontend(replace) => {
                is_absent(&self.https_listeners, replace.frontend.address)
            }
            RequestType::RemoveCertificate(remove) => {
                is_absent(&self.https_listeners, remove.address)
            }
            RequestType::ReplaceCertificate(replace) => {
                is_absent(&self.https_listeners, replace.address)
            }
            RequestType::RemoveTcpFrontend(front) => is_absent(&self.tcp_listeners, front.address),
            RequestType::RemoveUdpFrontend(front) => is_absent(&self.udp_listeners, front.address),
            _ => false,
        }
    }

    /// Why `request` would have a cluster that serves a TCP frontend read
    /// `load_metric = "REQUESTS"` or `"REQUEST_LATENCY"`, which no TCP session
    /// counts (`sozu_command::config::tcp_load_metric_refusal`, #1983, #676), in
    /// either order of arrival: an `AddCluster` reading it for a cluster that holds
    /// a TCP frontend, or an `AddTcpFrontend` joining a cluster that reads
    /// it. `None` for every other request.
    ///
    /// The same pair as the affinity-key rule `add_cluster` and
    /// `add_tcp_frontend` enforce, but asked by the main process for an
    /// order an operator authors, never enforced by [`Self::dispatch`].
    /// Releases before #1983 accepted the pair, so a state a running proxy
    /// holds may carry it; a worker replays its initial state through
    /// `dispatch` and stops at the first refusal (`InitialStateReplay`,
    /// `crates/proto/src/server.rs`), so a refusal there would stop every worker a
    /// hot upgrade starts. Replayed, the pair is harmless: the TCP proxy
    /// reads both as `CONNECTIONS` (`BackendMap::backend_from_cluster_id`,
    /// `crates/proto/src/backends.rs`).
    pub fn tcp_requests_metric_conflict(&self, request: &RequestType) -> Option<&'static str> {
        let refusal = |cluster: &Cluster| {
            let metric = cluster.load_metric.map(LoadMetric::try_from);
            metric
                .and_then(Result::ok)
                .and_then(crate::config::tcp_load_metric_refusal)
        };
        let conflict = match request {
            RequestType::AddCluster(cluster)
            | RequestType::AddClusterWithRequestLatency(cluster) => refusal(cluster).filter(|_| {
                self.tcp_fronts
                    .get(cluster.cluster_id.as_str())
                    .is_some_and(|fronts| !fronts.is_empty())
            }),
            RequestType::AddTcpFrontend(front) => self
                .clusters
                .get(front.cluster_id.as_str())
                .and_then(refusal),
            _ => None,
        };
        // A conflict only ever concerns the two orders that bring the pair
        // together; every other order is left to its own checks.
        debug_assert!(
            conflict.is_none()
                || matches!(
                    request,
                    RequestType::AddCluster(_)
                        | RequestType::AddClusterWithRequestLatency(_)
                        | RequestType::AddTcpFrontend(_)
                ),
            "only AddCluster and AddTcpFrontend can pair a TCP frontend with requests"
        );
        conflict
    }

    /// Whether datagrams, not streams, reach this cluster: it has a UDP
    /// frontend or carries UDP-specific settings.
    fn is_udp_cluster(&self, cluster_id: &str) -> bool {
        self.udp_fronts
            .get(cluster_id)
            .is_some_and(|fronts| !fronts.is_empty())
            || self
                .clusters
                .get(cluster_id)
                .is_some_and(|cluster| cluster.udp.is_some())
    }

    /// Add or update a backend of an existing cluster. A backend belongs to
    /// its cluster: one naming a cluster the state does not hold, never added
    /// or already removed (`Self::remove_cluster` removes its backends), is
    /// refused with `ClusterNotFound` and the state is left untouched, before
    /// any `unix_path` or UDP validation.
    /// Frontends stay independent of their cluster's presence.
    fn add_backend(&mut self, add_backend: &AddBackend) -> Result<(), StateError> {
        if !self.clusters.contains_key(add_backend.cluster_id.as_str()) {
            debug_assert!(
                self.backends
                    .get(add_backend.cluster_id.as_str())
                    .is_none_or(Vec::is_empty),
                "no backend may outlive its cluster"
            );
            return Err(StateError::ClusterNotFound {
                kind: ObjectKind::Backend,
                cluster_id: add_backend.cluster_id.to_owned(),
            });
        }
        if let Some(unix_path) = add_backend.unix_path.as_deref() {
            crate::config::parse_backend_unix_path(unix_path).map_err(|reason| {
                StateError::InvalidValue {
                    field: "unix_path",
                    reason,
                }
            })?;
            // A UDP cluster relays datagrams over UDP sockets: a UNIX stream
            // endpoint cannot carry them, and the datapath would relay to the
            // identity `address` instead. The frontend that makes the cluster
            // UDP may land after the backend; `add_udp_frontend` refuses that
            // order.
            if self.is_udp_cluster(&add_backend.cluster_id) {
                return Err(StateError::InvalidValue {
                    field: "unix_path",
                    reason: UDP_UNIX_BACKEND_REFUSED,
                });
            }
        }
        let backend = Backend {
            address: add_backend.address.into(),
            cluster_id: add_backend.cluster_id.as_str().into(),
            backend_id: add_backend.backend_id.clone(),
            sticky_id: add_backend.sticky_id.clone(),
            load_balancing_parameters: add_backend.load_balancing_parameters,
            backup: add_backend.backup,
            unix_path: add_backend.unix_path.clone(),
            max_connections: add_backend.max_connections,
        };
        let backends = self.backends.entry(backend.cluster_id.clone()).or_default();
        let backend_id = backend.backend_id.clone();
        let backend_address = backend.address;
        let before = backends.len();

        // we might be modifying the sticky id or load balancing parameters:
        // the retain drops at most one prior copy (the map stays deduplicated
        // on (backend_id, address)), then we re-push the new version. So the
        // net length grows by exactly one iff this was a brand-new backend.
        let was_present = backends
            .iter()
            .any(|b| b.backend_id == backend_id && b.address == backend_address);
        backends.retain(|b| b.backend_id != backend.backend_id || b.address != backend.address);
        debug_assert_eq!(
            backends.len(),
            before - was_present as usize,
            "the upsert retain must drop exactly the prior copy iff it existed"
        );
        backends.push(backend);
        backends.sort();

        debug_assert_eq!(
            backends.len(),
            before + (!was_present) as usize,
            "add_backend grows the bucket by one iff the backend was new"
        );
        debug_assert_eq!(
            backends
                .iter()
                .filter(|b| b.backend_id == backend_id && b.address == backend_address)
                .count(),
            1,
            "exactly one copy of the upserted backend must remain"
        );
        Ok(())
    }

    fn remove_backend(&mut self, backend: &RemoveBackend) -> Result<(), StateError> {
        let backend_list =
            self.backends
                .get_mut(backend.cluster_id.as_str())
                .ok_or(StateError::NotFound {
                    kind: ObjectKind::Backend,
                    id: backend.backend_id.to_owned(),
                })?;

        let len = backend_list.len();
        let remove_address: SocketAddr = backend.address.into();
        backend_list.retain(|b| b.backend_id != backend.backend_id || b.address != remove_address);
        backend_list.sort();
        let after = backend_list.len();
        if after == len {
            return Err(StateError::NoChange);
        }
        // The list is deduplicated on (backend_id, address), so a matching
        // removal drops exactly one entry and leaves nothing matching.
        debug_assert_eq!(after, len - 1, "remove_backend drops exactly one entry");
        debug_assert!(
            !backend_list
                .iter()
                .any(|b| b.backend_id == backend.backend_id && b.address == remove_address),
            "remove_backend must leave no backend matching (backend_id, address)"
        );
        // A cluster that lost its last backend is one that never had any.
        if after == 0 {
            self.backends.remove(backend.cluster_id.as_str());
        }
        Ok(())
    }

    /// creates all requests needed to bootstrap the state
    fn generate_requests(&self) -> Vec<Request> {
        let mut v: Vec<Request> = Vec::new();

        for listener in self.http_listeners.values() {
            v.push(RequestType::AddHttpListener(listener.clone()).into());
            if listener.active {
                v.push(
                    RequestType::ActivateListener(ActivateListener {
                        interface: listener.interface.clone(),
                        address: listener.address,
                        proxy: ListenerType::Http.into(),
                        from_scm: false,
                    })
                    .into(),
                );
            }
        }

        for listener in self.https_listeners.values() {
            v.push(RequestType::add_https_listener(listener.clone()).into());
            if listener.active {
                v.push(
                    RequestType::ActivateListener(ActivateListener {
                        interface: listener.interface.clone(),
                        address: listener.address,
                        proxy: ListenerType::Https.into(),
                        from_scm: false,
                    })
                    .into(),
                );
            }
        }

        for listener in self.tcp_listeners.values() {
            v.push(RequestType::AddTcpListener(listener.clone()).into());
            if listener.active {
                v.push(
                    RequestType::ActivateListener(ActivateListener {
                        interface: listener.interface.clone(),
                        address: listener.address,
                        proxy: ListenerType::Tcp.into(),
                        from_scm: false,
                    })
                    .into(),
                );
            }
        }

        for listener in self.udp_listeners.values() {
            v.push(RequestType::AddUdpListener(listener.clone()).into());
            if listener.active {
                v.push(
                    RequestType::ActivateListener(ActivateListener {
                        interface: listener.interface.clone(),
                        address: listener.address,
                        proxy: ListenerType::Udp.into(),
                        from_scm: false,
                    })
                    .into(),
                );
            }
        }

        for cluster in self.clusters.values() {
            v.push(RequestType::add_cluster(cluster.clone()).into());
        }

        // The path rules of one address and hostname in the order they were
        // added: a worker appends them as they come, and which one answers a
        // request depends on that order (`Router::add_tree_rule`,
        // `Router::add_pre_rule`, `crates/proto/src/router/mod.rs`).
        for front in self.http_fronts_in_replay_order(None) {
            v.push(RequestType::add_http_frontend(front.clone().into()).into());
        }

        for add in self.certificate_add_requests() {
            v.push(RequestType::AddCertificate(add).into());
        }

        for front in self.https_fronts_in_replay_order(None) {
            v.push(RequestType::add_https_frontend(front.clone().into()).into());
        }

        for front_list in self.tcp_fronts.values() {
            for front in front_list {
                v.push(RequestType::AddTcpFrontend(front.clone().into()).into());
            }
        }

        for front_list in self.udp_fronts.values() {
            for front in front_list {
                v.push(RequestType::AddUdpFrontend(front.clone().into()).into());
            }
        }

        for backend_list in self.backends.values() {
            for backend in backend_list {
                v.push(RequestType::add_backend(backend.clone().to_add_backend()).into());
            }
        }

        // Bootstrap round-trip: replaying `generate_requests` into a fresh,
        // empty `ConfigState` must reconstruct `self`'s maps exactly. This is
        // the property SaveState/LoadState and worker bootstrap depend on. We
        // compare the business maps only (not `request_counts`, which is
        // bookkeeping mutated by `dispatch`), without their empty lists
        // (`non_empty`).
        #[cfg(debug_assertions)]
        {
            let mut replayed = ConfigState::new();
            for request in &v {
                debug_assert!(
                    replayed.dispatch(request).is_ok(),
                    "every request from generate_requests must replay cleanly"
                );
            }
            debug_assert!(
                replayed.clusters == self.clusters
                    && non_empty(&replayed.backends) == non_empty(&self.backends)
                    && replayed.http_listeners == self.http_listeners
                    && replayed.https_listeners == self.https_listeners
                    && replayed.tcp_listeners == self.tcp_listeners
                    && replayed.udp_listeners == self.udp_listeners
                    && replayed.http_fronts == self.http_fronts
                    && replayed.https_fronts == self.https_fronts
                    && non_empty(&replayed.tcp_fronts) == non_empty(&self.tcp_fronts)
                    && non_empty(&replayed.udp_fronts) == non_empty(&self.udp_fronts)
                    && replayed.certificates == self.certificates
                    && replayed.certificate_metadata == self.normalized_certificate_metadata(),
                "replaying generate_requests into a fresh state must reproduce self"
            );
            // Compare the emitted order, not the stored numbers: a state
            // written by an older release numbers nothing, and the replay
            // numbers every frontend and every regex segment, from zero.
            let replay_keys = |fronts: &BTreeMap<String, HttpFrontend>,
                               order: &BTreeMap<String, u64>,
                               segments: &BTreeMap<String, u64>|
             -> Vec<String> {
                fronts_in_replay_order(fronts, order, segments, None)
                    .into_iter()
                    .map(|(key, _)| key.to_owned())
                    .collect()
            };
            debug_assert!(
                replay_keys(
                    &replayed.http_fronts,
                    &replayed.http_fronts_order,
                    &replayed.http_regex_segments_order
                ) == replay_keys(
                    &self.http_fronts,
                    &self.http_fronts_order,
                    &self.http_regex_segments_order
                ) && replay_keys(
                    &replayed.https_fronts,
                    &replayed.https_fronts_order,
                    &replayed.https_regex_segments_order
                ) == replay_keys(
                    &self.https_fronts,
                    &self.https_fronts_order,
                    &self.https_regex_segments_order
                ),
                "a state built from generate_requests must replay its frontends in the same order"
            );
            debug_assert!(
                self.next_front_order == 0
                    || self
                        .http_fronts_order
                        .values()
                        .chain(self.https_fronts_order.values())
                        .chain(self.http_regex_segments_order.values())
                        .chain(self.https_regex_segments_order.values())
                        .all(|number| *number < self.next_front_order),
                "the counter is above every number given, or not yet set"
            );
        }

        v
    }

    pub fn generate_activate_requests(&self) -> Vec<Request> {
        let mut v: Vec<Request> = Vec::new();
        for front in self
            .http_listeners
            .iter()
            .filter(|(_, listener)| listener.active)
            .map(|(k, _)| k)
        {
            v.push(
                RequestType::ActivateListener(ActivateListener {
                    interface: front.interface.clone(),
                    address: SocketAddress::from(front.address),
                    proxy: ListenerType::Http.into(),
                    from_scm: false,
                })
                .into(),
            );
        }

        for front in self
            .https_listeners
            .iter()
            .filter(|(_, listener)| listener.active)
            .map(|(k, _)| k)
        {
            v.push(
                RequestType::ActivateListener(ActivateListener {
                    interface: front.interface.clone(),
                    address: SocketAddress::from(front.address),
                    proxy: ListenerType::Https.into(),
                    from_scm: false,
                })
                .into(),
            );
        }
        for front in self
            .tcp_listeners
            .iter()
            .filter(|(_, listener)| listener.active)
            .map(|(k, _)| k)
        {
            v.push(
                RequestType::ActivateListener(ActivateListener {
                    interface: front.interface.clone(),
                    address: SocketAddress::from(front.address),
                    proxy: ListenerType::Tcp.into(),
                    from_scm: false,
                })
                .into(),
            );
        }
        for front in self
            .udp_listeners
            .iter()
            .filter(|(_, listener)| listener.active)
            .map(|(k, _)| k)
        {
            v.push(
                RequestType::ActivateListener(ActivateListener {
                    interface: front.interface.clone(),
                    address: SocketAddress::from(front.address),
                    proxy: ListenerType::Udp.into(),
                    from_scm: false,
                })
                .into(),
            );
        }

        // Symmetry with the active-listener census: exactly one ActivateListener
        // is emitted per active listener across the four maps, no more, no less.
        #[cfg(debug_assertions)]
        {
            let active_listeners = self.http_listeners.values().filter(|l| l.active).count()
                + self.https_listeners.values().filter(|l| l.active).count()
                + self.tcp_listeners.values().filter(|l| l.active).count()
                + self.udp_listeners.values().filter(|l| l.active).count();
            debug_assert_eq!(
                v.len(),
                active_listeners,
                "generate_activate_requests emits one request per active listener"
            );
            debug_assert!(
                v.iter()
                    .all(|r| matches!(r.request_type, Some(RequestType::ActivateListener(_)))),
                "generate_activate_requests must emit only ActivateListener requests"
            );
        }

        v
    }

    /// Add to `requests`, those of a [`Self::diff`] towards this state, the removal of
    /// `cluster_id`, which this state does not hold and which shares the requests of a
    /// frontend in the state that the diff starts from. The frontends are those of this
    /// state by then. It can still have some that name the cluster, as a frontend can
    /// name one that does not exist: they are added back once the removal is over.
    fn push_shared_cluster_removal(&self, cluster_id: &ClusterId, requests: &mut Vec<Request>) {
        debug_assert!(
            !self.clusters.contains_key(cluster_id),
            "the target of the diff does not hold the cluster to remove"
        );
        let mut back: Vec<Request> = Vec::new();
        for (fronts, order, segments, add, remove) in [
            (
                &self.http_fronts,
                &self.http_fronts_order,
                &self.http_regex_segments_order,
                RequestType::add_http_frontend as fn(RequestHttpFrontend) -> RequestType,
                RequestType::remove_http_frontend as fn(RequestHttpFrontend) -> RequestType,
            ),
            (
                &self.https_fronts,
                &self.https_fronts_order,
                &self.https_regex_segments_order,
                RequestType::add_https_frontend,
                RequestType::remove_https_frontend,
            ),
        ] {
            for (_, front) in fronts_in_replay_order(fronts, order, segments, None) {
                if !front.routes_to(cluster_id) {
                    continue;
                }
                if !front.weighted_clusters.is_empty() {
                    requests.push(remove(front.to_owned().into()).into());
                }
                back.push(add(front.to_owned().into()).into());
            }
        }
        let tcp_fronts = self.tcp_fronts.get(cluster_id).into_iter().flatten();
        back.extend(
            tcp_fronts.map(|front| RequestType::AddTcpFrontend(front.clone().into()).into()),
        );
        let udp_fronts = self.udp_fronts.get(cluster_id).into_iter().flatten();
        back.extend(
            udp_fronts.map(|front| RequestType::AddUdpFrontend(front.clone().into()).into()),
        );
        requests.push(RequestType::RemoveCluster(cluster_id.to_string()).into());
        requests.append(&mut back);
    }

    pub fn diff(&self, other: &ConfigState) -> Vec<Request> {
        let my_tcp_listeners: HashSet<&ListenerKey> = self.tcp_listeners.keys().collect();
        let their_tcp_listeners: HashSet<&ListenerKey> = other.tcp_listeners.keys().collect();
        let removed_tcp_listeners = my_tcp_listeners.difference(&their_tcp_listeners);
        let added_tcp_listeners = their_tcp_listeners.difference(&my_tcp_listeners);

        let my_udp_listeners: HashSet<&ListenerKey> = self.udp_listeners.keys().collect();
        let their_udp_listeners: HashSet<&ListenerKey> = other.udp_listeners.keys().collect();
        let removed_udp_listeners = my_udp_listeners.difference(&their_udp_listeners);
        let added_udp_listeners = their_udp_listeners.difference(&my_udp_listeners);

        let my_http_listeners: HashSet<&ListenerKey> = self.http_listeners.keys().collect();
        let their_http_listeners: HashSet<&ListenerKey> = other.http_listeners.keys().collect();
        let removed_http_listeners = my_http_listeners.difference(&their_http_listeners);
        let added_http_listeners = their_http_listeners.difference(&my_http_listeners);

        let my_https_listeners: HashSet<&ListenerKey> = self.https_listeners.keys().collect();
        let their_https_listeners: HashSet<&ListenerKey> = other.https_listeners.keys().collect();
        let removed_https_listeners = my_https_listeners.difference(&their_https_listeners);
        let added_https_listeners = their_https_listeners.difference(&my_https_listeners);

        let mut v: Vec<Request> = vec![];

        for address in removed_tcp_listeners {
            if self.tcp_listeners[*address].active {
                v.push(
                    RequestType::DeactivateListener(DeactivateListener {
                        interface: address.interface.clone(),
                        address: SocketAddress::from(address.address),
                        proxy: ListenerType::Tcp.into(),
                        to_scm: false,
                    })
                    .into(),
                );
            }

            v.push(
                RequestType::RemoveListener(RemoveListener {
                    interface: address.interface.clone(),
                    address: SocketAddress::from(address.address),
                    proxy: ListenerType::Tcp.into(),
                })
                .into(),
            );
        }

        for address in added_tcp_listeners.clone() {
            v.push(RequestType::AddTcpListener(other.tcp_listeners[*address].clone()).into());

            if other.tcp_listeners[*address].active {
                v.push(
                    RequestType::ActivateListener(ActivateListener {
                        interface: address.interface.clone(),
                        address: SocketAddress::from(address.address),
                        proxy: ListenerType::Tcp.into(),
                        from_scm: false,
                    })
                    .into(),
                );
            }
        }

        for address in removed_udp_listeners {
            if self.udp_listeners[*address].active {
                v.push(
                    RequestType::DeactivateListener(DeactivateListener {
                        interface: address.interface.clone(),
                        address: SocketAddress::from(address.address),
                        proxy: ListenerType::Udp.into(),
                        to_scm: false,
                    })
                    .into(),
                );
            }

            v.push(
                RequestType::RemoveListener(RemoveListener {
                    interface: address.interface.clone(),
                    address: SocketAddress::from(address.address),
                    proxy: ListenerType::Udp.into(),
                })
                .into(),
            );
        }

        for address in added_udp_listeners.clone() {
            v.push(RequestType::AddUdpListener(other.udp_listeners[*address].clone()).into());

            if other.udp_listeners[*address].active {
                v.push(
                    RequestType::ActivateListener(ActivateListener {
                        interface: address.interface.clone(),
                        address: SocketAddress::from(address.address),
                        proxy: ListenerType::Udp.into(),
                        from_scm: false,
                    })
                    .into(),
                );
            }
        }

        for address in removed_http_listeners {
            if self.http_listeners[*address].active {
                v.push(
                    RequestType::DeactivateListener(DeactivateListener {
                        interface: address.interface.clone(),
                        address: SocketAddress::from(address.address),
                        proxy: ListenerType::Http.into(),
                        to_scm: false,
                    })
                    .into(),
                );
            }

            v.push(
                RequestType::RemoveListener(RemoveListener {
                    interface: address.interface.clone(),
                    address: SocketAddress::from(address.address),
                    proxy: ListenerType::Http.into(),
                })
                .into(),
            );
        }

        for address in added_http_listeners.clone() {
            v.push(RequestType::AddHttpListener(other.http_listeners[*address].clone()).into());

            if other.http_listeners[*address].active {
                v.push(
                    RequestType::ActivateListener(ActivateListener {
                        interface: address.interface.clone(),
                        address: SocketAddress::from(address.address),
                        proxy: ListenerType::Http.into(),
                        from_scm: false,
                    })
                    .into(),
                );
            }
        }

        for address in removed_https_listeners {
            if self.https_listeners[*address].active {
                v.push(
                    RequestType::DeactivateListener(DeactivateListener {
                        interface: address.interface.clone(),
                        address: SocketAddress::from(address.address),
                        proxy: ListenerType::Https.into(),
                        to_scm: false,
                    })
                    .into(),
                );
            }

            v.push(
                RequestType::RemoveListener(RemoveListener {
                    interface: address.interface.clone(),
                    address: SocketAddress::from(address.address),
                    proxy: ListenerType::Https.into(),
                })
                .into(),
            );
        }

        for address in added_https_listeners.clone() {
            v.push(RequestType::add_https_listener(other.https_listeners[*address].clone()).into());

            if other.https_listeners[*address].active {
                v.push(
                    RequestType::ActivateListener(ActivateListener {
                        interface: address.interface.clone(),
                        address: SocketAddress::from(address.address),
                        proxy: ListenerType::Https.into(),
                        from_scm: false,
                    })
                    .into(),
                );
            }
        }

        for addr in my_tcp_listeners.intersection(&their_tcp_listeners) {
            let my_listener = &self.tcp_listeners[*addr];
            let their_listener = &other.tcp_listeners[*addr];

            if my_listener != their_listener {
                v.push(
                    RequestType::RemoveListener(RemoveListener {
                        interface: addr.interface.clone(),
                        address: SocketAddress::from(addr.address),
                        proxy: ListenerType::Tcp.into(),
                    })
                    .into(),
                );
                // any added listener should be unactive
                let mut listener_to_add = their_listener.clone();
                listener_to_add.active = false;
                v.push(RequestType::AddTcpListener(listener_to_add).into());

                // The Remove + Add(active=false) above wipes the listener's
                // active state. Re-emit an ActivateListener whenever the target
                // state keeps it active, otherwise a config change on a still
                // active listener would silently deactivate it on replay. This
                // subsumes the newly-active (`!my.active && their.active`) case:
                // a differing `active` flag always makes the listeners unequal.
                if their_listener.active {
                    v.push(
                        RequestType::ActivateListener(ActivateListener {
                            interface: addr.interface.clone(),
                            address: SocketAddress::from(addr.address),
                            proxy: ListenerType::Tcp.into(),
                            from_scm: false,
                        })
                        .into(),
                    );
                }
            }

            if my_listener.active && !their_listener.active {
                v.push(
                    RequestType::DeactivateListener(DeactivateListener {
                        interface: addr.interface.clone(),
                        address: SocketAddress::from(addr.address),
                        proxy: ListenerType::Tcp.into(),
                        to_scm: false,
                    })
                    .into(),
                );
            }
        }

        for addr in my_udp_listeners.intersection(&their_udp_listeners) {
            let my_listener = &self.udp_listeners[*addr];
            let their_listener = &other.udp_listeners[*addr];

            if my_listener != their_listener {
                v.push(
                    RequestType::RemoveListener(RemoveListener {
                        interface: addr.interface.clone(),
                        address: SocketAddress::from(addr.address),
                        proxy: ListenerType::Udp.into(),
                    })
                    .into(),
                );
                // any added listener should be unactive
                let mut listener_to_add = their_listener.clone();
                listener_to_add.active = false;
                v.push(RequestType::AddUdpListener(listener_to_add).into());

                // The Remove + Add(active=false) above wipes the listener's
                // active state. Re-emit an ActivateListener whenever the target
                // state keeps it active, otherwise a config change on a still
                // active listener would silently deactivate it on replay. This
                // subsumes the newly-active (`!my.active && their.active`) case:
                // a differing `active` flag always makes the listeners unequal.
                if their_listener.active {
                    v.push(
                        RequestType::ActivateListener(ActivateListener {
                            interface: addr.interface.clone(),
                            address: SocketAddress::from(addr.address),
                            proxy: ListenerType::Udp.into(),
                            from_scm: false,
                        })
                        .into(),
                    );
                }
            }

            if my_listener.active && !their_listener.active {
                v.push(
                    RequestType::DeactivateListener(DeactivateListener {
                        interface: addr.interface.clone(),
                        address: SocketAddress::from(addr.address),
                        proxy: ListenerType::Udp.into(),
                        to_scm: false,
                    })
                    .into(),
                );
            }
        }

        for addr in my_http_listeners.intersection(&their_http_listeners) {
            let my_listener = &self.http_listeners[*addr];
            let their_listener = &other.http_listeners[*addr];

            if my_listener != their_listener {
                v.push(
                    RequestType::RemoveListener(RemoveListener {
                        interface: addr.interface.clone(),
                        address: SocketAddress::from(addr.address),
                        proxy: ListenerType::Http.into(),
                    })
                    .into(),
                );
                // any added listener should be unactive
                let mut listener_to_add = their_listener.clone();
                listener_to_add.active = false;
                v.push(RequestType::AddHttpListener(listener_to_add).into());

                // The Remove + Add(active=false) above wipes the listener's
                // active state. Re-emit an ActivateListener whenever the target
                // state keeps it active, otherwise a config change on a still
                // active listener would silently deactivate it on replay. This
                // subsumes the newly-active (`!my.active && their.active`) case:
                // a differing `active` flag always makes the listeners unequal.
                if their_listener.active {
                    v.push(
                        RequestType::ActivateListener(ActivateListener {
                            interface: addr.interface.clone(),
                            address: SocketAddress::from(addr.address),
                            proxy: ListenerType::Http.into(),
                            from_scm: false,
                        })
                        .into(),
                    );
                }
            }

            if my_listener.active && !their_listener.active {
                v.push(
                    RequestType::DeactivateListener(DeactivateListener {
                        interface: addr.interface.clone(),
                        address: SocketAddress::from(addr.address),
                        proxy: ListenerType::Http.into(),
                        to_scm: false,
                    })
                    .into(),
                );
            }
        }

        for addr in my_https_listeners.intersection(&their_https_listeners) {
            let my_listener = &self.https_listeners[*addr];
            let their_listener = &other.https_listeners[*addr];

            if my_listener != their_listener {
                v.push(
                    RequestType::RemoveListener(RemoveListener {
                        interface: addr.interface.clone(),
                        address: SocketAddress::from(addr.address),
                        proxy: ListenerType::Https.into(),
                    })
                    .into(),
                );
                // any added listener should be unactive
                let mut listener_to_add = their_listener.clone();
                listener_to_add.active = false;
                v.push(RequestType::add_https_listener(listener_to_add).into());

                // The Remove + Add(active=false) above wipes the listener's
                // active state. Re-emit an ActivateListener whenever the target
                // state keeps it active, otherwise a config change on a still
                // active listener would silently deactivate it on replay. This
                // subsumes the newly-active (`!my.active && their.active`) case:
                // a differing `active` flag always makes the listeners unequal.
                if their_listener.active {
                    v.push(
                        RequestType::ActivateListener(ActivateListener {
                            interface: addr.interface.clone(),
                            address: SocketAddress::from(addr.address),
                            proxy: ListenerType::Https.into(),
                            from_scm: false,
                        })
                        .into(),
                    );
                }
            }

            if my_listener.active && !their_listener.active {
                v.push(
                    RequestType::DeactivateListener(DeactivateListener {
                        interface: addr.interface.clone(),
                        address: SocketAddress::from(addr.address),
                        proxy: ListenerType::Https.into(),
                        to_scm: false,
                    })
                    .into(),
                );
            }
        }

        let mut removed_clusters: Vec<&ClusterId> = Vec::new();
        // A cluster that shares the requests of a frontend is only removed once
        // that frontend no longer names it (`Self::remove_cluster`): its removal
        // follows the frontend orders below.
        let mut shared_clusters: Vec<&ClusterId> = Vec::new();
        // A cluster that gains a health check port while `self` still holds a
        // unix backend for it is refused until that backend is replaced
        // (`Self::health_check_port_unix_conflict`): its `AddCluster` follows
        // the backend orders below.
        let mut deferred_clusters: Vec<Request> = Vec::new();
        for (cluster_id, res) in diff_map(self.clusters.iter(), other.clusters.iter()) {
            match res {
                DiffResult::Added | DiffResult::Changed => {
                    let add: Request =
                        RequestType::add_cluster(other.clusters.get(cluster_id).unwrap().clone())
                            .into();
                    if add.request_type.as_ref().is_some_and(|request| {
                        self.health_check_port_unix_conflict(request).is_some()
                    }) {
                        deferred_clusters.push(add);
                    } else {
                        v.push(add);
                    }
                }
                DiffResult::Removed if self.count_frontends_shared_by(cluster_id) > 0 => {
                    shared_clusters.push(cluster_id);
                }
                DiffResult::Removed => {
                    removed_clusters.push(cluster_id);
                    v.push(RequestType::RemoveCluster(cluster_id.to_string()).into())
                }
            }
        }

        // `base` is `self` once every `RemoveCluster` above has cascaded
        // (`Self::remove_cluster`). The frontend and backend diffs start from
        // it, not from `self`: they emit no removal the cascade already
        // performs, which would otherwise find nothing left to remove, and
        // they add back an object `other` still holds for a removed cluster.
        // Without a removed cluster, `base` is `self` itself, not a copy.
        let base: Cow<'_, ConfigState> = if removed_clusters.is_empty() {
            Cow::Borrowed(self)
        } else {
            let mut cascaded = self.clone();
            for cluster_id in &removed_clusters {
                let removed = cascaded.remove_cluster(cluster_id);
                debug_assert!(
                    removed.is_ok(),
                    "a cluster diff_map reports removed must exist in self"
                );
            }
            Cow::Owned(cascaded)
        };

        for ((cluster_id, backend_id), res) in diff_map(
            base.backends.iter().flat_map(|(cluster_id, v)| {
                v.iter()
                    .map(move |backend| ((cluster_id, &backend.backend_id), backend))
            }),
            other.backends.iter().flat_map(|(cluster_id, v)| {
                v.iter()
                    .map(move |backend| ((cluster_id, &backend.backend_id), backend))
            }),
        ) {
            match res {
                DiffResult::Added => {
                    let backend = other
                        .backends
                        .get(cluster_id)
                        .and_then(|v| v.iter().find(|b| &b.backend_id == backend_id))
                        .unwrap();
                    v.push(RequestType::add_backend(backend.clone().to_add_backend()).into());
                }
                DiffResult::Removed => {
                    let backend = base
                        .backends
                        .get(cluster_id)
                        .and_then(|v| v.iter().find(|b| &b.backend_id == backend_id))
                        .unwrap();

                    v.push(
                        RequestType::RemoveBackend(RemoveBackend {
                            cluster_id: backend.cluster_id.to_string(),
                            backend_id: backend.backend_id.clone(),
                            address: SocketAddress::from(backend.address),
                        })
                        .into(),
                    );
                }
                DiffResult::Changed => {
                    let backend = base
                        .backends
                        .get(cluster_id)
                        .and_then(|v| v.iter().find(|b| &b.backend_id == backend_id))
                        .unwrap();

                    v.push(
                        RequestType::RemoveBackend(RemoveBackend {
                            cluster_id: backend.cluster_id.to_string(),
                            backend_id: backend.backend_id.clone(),
                            address: SocketAddress::from(backend.address),
                        })
                        .into(),
                    );

                    let backend = other
                        .backends
                        .get(cluster_id)
                        .and_then(|v| v.iter().find(|b| &b.backend_id == backend_id))
                        .unwrap();
                    v.push(RequestType::add_backend(backend.clone().to_add_backend()).into());
                }
            }
        }

        v.append(&mut deferred_clusters);

        let mut my_http_fronts: HashSet<(&str, &HttpFrontend)> = HashSet::new();
        for (route, front) in base.http_fronts.iter() {
            my_http_fronts.insert((route, front));
        }
        let mut their_http_fronts: HashSet<(&str, &HttpFrontend)> = HashSet::new();
        for (route, front) in other.http_fronts.iter() {
            their_http_fronts.insert((route, front));
        }

        let removed_http_fronts = my_http_fronts.difference(&their_http_fronts);

        for &(_, front) in removed_http_fronts {
            v.push(RequestType::remove_http_frontend(front.clone().into()).into());
        }

        // Added in `other`'s replay order, so that the frontends of one address
        // and hostname reach a worker in the order `other` holds them. A
        // frontend `self` already holds keeps its place: an order that differs
        // only among retained frontends is not converged.
        for (route, front) in fronts_in_replay_order(
            &other.http_fronts,
            &other.http_fronts_order,
            &other.http_regex_segments_order,
            None,
        ) {
            if !my_http_fronts.contains(&(route.as_str(), front)) {
                v.push(RequestType::add_http_frontend(front.clone().into()).into());
            }
        }

        let mut my_https_fronts: HashSet<(&String, &HttpFrontend)> = HashSet::new();
        for (route, front) in base.https_fronts.iter() {
            my_https_fronts.insert((route, front));
        }
        let mut their_https_fronts: HashSet<(&String, &HttpFrontend)> = HashSet::new();
        for (route, front) in other.https_fronts.iter() {
            their_https_fronts.insert((route, front));
        }
        let removed_https_fronts = my_https_fronts.difference(&their_https_fronts);

        for &(_, front) in removed_https_fronts {
            v.push(RequestType::remove_https_frontend(front.clone().into()).into());
        }

        // In `other`'s replay order, as for `http_fronts` above.
        for (route, front) in fronts_in_replay_order(
            &other.https_fronts,
            &other.https_fronts_order,
            &other.https_regex_segments_order,
            None,
        ) {
            if !my_https_fronts.contains(&(route, front)) {
                v.push(RequestType::add_https_frontend(front.clone().into()).into());
            }
        }

        let mut my_tcp_fronts: HashSet<(&ClusterId, &TcpFrontend)> = HashSet::new();
        for (cluster_id, front_list) in base.tcp_fronts.iter() {
            for front in front_list.iter() {
                my_tcp_fronts.insert((cluster_id, front));
            }
        }
        let mut their_tcp_fronts: HashSet<(&ClusterId, &TcpFrontend)> = HashSet::new();
        for (cluster_id, front_list) in other.tcp_fronts.iter() {
            for front in front_list.iter() {
                their_tcp_fronts.insert((cluster_id, front));
            }
        }

        let removed_tcp_fronts = my_tcp_fronts.difference(&their_tcp_fronts);
        let added_tcp_fronts = their_tcp_fronts.difference(&my_tcp_fronts);

        for &(_, front) in removed_tcp_fronts {
            v.push(RequestType::RemoveTcpFrontend(front.clone().into()).into());
        }

        for &(_, front) in added_tcp_fronts {
            v.push(RequestType::AddTcpFrontend(front.clone().into()).into());
        }

        let mut my_udp_fronts: HashSet<(&ClusterId, &UdpFrontend)> = HashSet::new();
        for (cluster_id, front_list) in base.udp_fronts.iter() {
            for front in front_list.iter() {
                my_udp_fronts.insert((cluster_id, front));
            }
        }
        let mut their_udp_fronts: HashSet<(&ClusterId, &UdpFrontend)> = HashSet::new();
        for (cluster_id, front_list) in other.udp_fronts.iter() {
            for front in front_list.iter() {
                their_udp_fronts.insert((cluster_id, front));
            }
        }

        let removed_udp_fronts = my_udp_fronts.difference(&their_udp_fronts);
        let added_udp_fronts = their_udp_fronts.difference(&my_udp_fronts);

        for &(_, front) in removed_udp_fronts {
            v.push(RequestType::RemoveUdpFrontend(front.clone().into()).into());
        }

        for &(_, front) in added_udp_fronts {
            v.push(RequestType::AddUdpFrontend(front.clone().into()).into());
        }

        for cluster_id in shared_clusters {
            other.push_shared_cluster_removal(cluster_id, &mut v);
        }

        // Certificates have two observable dimensions beyond their map key:
        // the payload/expiration stored under a common fingerprint, and the
        // insertion order used to break equal-expiration name collisions.
        // Build this part of the diff against a certificate-only shadow and
        // apply every emitted request to it. That makes combined payload,
        // expiry and order changes converge by construction.
        let mut certificate_shadow = ConfigState {
            certificates: self.certificates.to_owned(),
            certificate_metadata: self.certificate_metadata.to_owned(),
            ..Default::default()
        };
        let certificate_addresses: BTreeSet<SocketAddr> = self
            .certificates
            .keys()
            .chain(other.certificates.keys())
            .copied()
            .collect();

        for address in certificate_addresses {
            // `certificate_shadow` may originate from a legacy or externally
            // deserialized state. Normalize this address once before the
            // loop: every dispatch below then maintains the canonical index
            // in O(1) for Add rather than sorting the full address once per
            // target certificate.
            let normalized_metadata =
                certificate_shadow.normalized_certificate_metadata_for_address(address);
            if normalized_metadata.entries.is_empty() {
                certificate_shadow.certificate_metadata.remove(&address);
            } else {
                certificate_shadow
                    .certificate_metadata
                    .insert(address, normalized_metadata);
            }
            let target: Vec<(Fingerprint, AddCertificate)> = other
                .ordered_certificate_entries(address)
                .into_iter()
                .map(|(fingerprint, certificate, metadata)| {
                    (
                        fingerprint,
                        AddCertificate {
                            address: SocketAddress::from(address),
                            certificate: certificate.to_owned(),
                            expired_at: metadata.expired_at,
                        },
                    )
                })
                .collect();
            let target_fingerprints: BTreeSet<Fingerprint> = target
                .iter()
                .map(|(fingerprint, _)| fingerprint.to_owned())
                .collect();
            let current_fingerprints: BTreeSet<Fingerprint> = certificate_shadow
                .certificates
                .get(&address)
                .into_iter()
                .flat_map(HashMap::keys)
                .map(ToOwned::to_owned)
                .collect();

            for fingerprint in current_fingerprints.difference(&target_fingerprints) {
                let request: Request = RequestType::RemoveCertificate(RemoveCertificate {
                    address: SocketAddress::from(address),
                    fingerprint: fingerprint.to_string(),
                })
                .into();
                let result = certificate_shadow.dispatch(&request);
                debug_assert!(
                    result.is_ok(),
                    "certificate removal diff must replay: {result:?}"
                );
                v.push(request);
            }

            for (fingerprint, add) in &target {
                let current_certificate = certificate_shadow
                    .certificates
                    .get(&address)
                    .and_then(|entries| entries.get(fingerprint));
                let current_expired_at = certificate_shadow
                    .certificate_metadata
                    .get(&address)
                    .and_then(|index| index.entries.get(fingerprint))
                    .and_then(|metadata| metadata.expired_at);

                let request_type = match current_certificate {
                    // Missing target certificates are inserted by the order
                    // convergence pass below. Adding them here can put them
                    // ahead of retained entries and then needlessly remove
                    // and re-add the same fresh certificate.
                    None => None,
                    Some(current)
                        if current != &add.certificate || current_expired_at != add.expired_at =>
                    {
                        Some(RequestType::ReplaceCertificate(ReplaceCertificate {
                            address: SocketAddress::from(address),
                            new_certificate: add.certificate.to_owned(),
                            old_fingerprint: fingerprint.to_string(),
                            new_expired_at: add.expired_at,
                        }))
                    }
                    Some(_) => None,
                };

                if let Some(request_type) = request_type {
                    let request: Request = request_type.into();
                    let result = certificate_shadow.dispatch(&request);
                    debug_assert!(
                        result.is_ok(),
                        "certificate update diff must replay: {result:?}"
                    );
                    v.push(request);
                }
            }

            let target_order: Vec<Fingerprint> = target
                .iter()
                .map(|(fingerprint, _)| fingerprint.to_owned())
                .collect();
            let shadow_order: Vec<Fingerprint> = certificate_shadow
                .ordered_certificate_entries(address)
                .into_iter()
                .map(|(fingerprint, _, _)| fingerprint)
                .collect();
            if shadow_order != target_order {
                // Keep the longest prefix of the target that already appears
                // as a subsequence of the current order. Moving only the
                // remaining suffix to the end, in target order, converges
                // this order-only pass without moving the retained prefix.
                // For A,B,C -> B,C,A this retains B,C and moves only A. When
                // source and target have the same set and at least two
                // certificates, one remains globally throughout this pass;
                // set changes handled above can still pass through zero. A
                // domain carried only by a certificate being moved can also
                // briefly fall back or become unavailable. This sequence is
                // convergent, not atomic or interruption-free.
                let mut shadow_cursor = 0usize;
                let mut retained_prefix_len = 0usize;
                for fingerprint in &target_order {
                    let Some(offset) = shadow_order[shadow_cursor..]
                        .iter()
                        .position(|candidate| candidate == fingerprint)
                    else {
                        break;
                    };
                    shadow_cursor += offset + 1;
                    retained_prefix_len += 1;
                }

                for (fingerprint, add) in target.iter().skip(retained_prefix_len) {
                    let already_present = certificate_shadow
                        .certificates
                        .get(&address)
                        .is_some_and(|certificates| certificates.contains_key(fingerprint));
                    let mut request_types = Vec::with_capacity(usize::from(already_present) + 1);
                    if already_present {
                        request_types.push(RequestType::RemoveCertificate(RemoveCertificate {
                            address: SocketAddress::from(address),
                            fingerprint: fingerprint.to_string(),
                        }));
                    }
                    request_types.push(RequestType::AddCertificate(add.to_owned()));
                    for request_type in request_types {
                        let request: Request = request_type.into();
                        let result = certificate_shadow.dispatch(&request);
                        debug_assert!(
                            result.is_ok(),
                            "certificate order diff must replay: {result:?}"
                        );
                        v.push(request);
                    }
                }
            }

            debug_assert_eq!(
                certificate_shadow.certificate_add_requests_for_address(address),
                other.certificate_add_requests_for_address(address),
                "certificate diff must converge payload, expiration and insertion order"
            );
        }

        for address in added_tcp_listeners {
            let listener = &other.tcp_listeners[*address];
            if listener.active {
                v.push(
                    RequestType::ActivateListener(ActivateListener {
                        interface: listener.interface.clone(),
                        address: listener.address,
                        proxy: ListenerType::Tcp.into(),
                        from_scm: false,
                    })
                    .into(),
                );
            }
        }

        for address in added_udp_listeners {
            let listener = &other.udp_listeners[*address];
            if listener.active {
                v.push(
                    RequestType::ActivateListener(ActivateListener {
                        interface: listener.interface.clone(),
                        address: listener.address,
                        proxy: ListenerType::Udp.into(),
                        from_scm: false,
                    })
                    .into(),
                );
            }
        }

        // Replay symmetry: the request set `diff` emits, when replayed onto a
        // clone of `self`, must reproduce `other`'s routing-relevant maps —
        // listeners included, with their `active` flag. This is the property the
        // hot-reconfig fan-out relies on — a worker applies these requests and
        // must converge on `other`. We verify it in debug by actually replaying;
        // `dispatch`'s own invariant sweep runs on every step.
        //
        // Deliberate normalizations. Empty buckets: `backends`/`tcp_fronts` are
        // compared after dropping them (`non_empty`). An empty bucket emits no
        // requests and is semantically equivalent to an absent one, so we
        // normalize it away before comparing.
        #[cfg(debug_assertions)]
        {
            let mut replayed = self.clone();
            for request in &v {
                // A diff request must always be dispatchable onto `self`.
                debug_assert!(
                    replayed.dispatch(request).is_ok(),
                    "every request emitted by diff must replay cleanly onto self"
                );
            }
            // TCP diff equality is set equality of complete `TcpFrontend` records, so a
            // pure permutation of one bucket emits no orders. Project each non-empty
            // bucket to a set of full records for this postcondition only; storage and
            // request emission are not reordered.
            let nonempty_tcp = |m: &HashMap<ClusterId, Vec<TcpFrontend>>| {
                m.iter()
                    .filter(|(_, v)| !v.is_empty())
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            v.iter().cloned().collect::<BTreeSet<TcpFrontend>>(),
                        )
                    })
                    .collect::<HashMap<_, _>>()
            };
            debug_assert!(
                replayed.clusters == other.clusters
                    && non_empty(&replayed.backends) == non_empty(&other.backends)
                    && replayed.http_fronts == other.http_fronts
                    && replayed.https_fronts == other.https_fronts
                    && nonempty_tcp(&replayed.tcp_fronts) == nonempty_tcp(&other.tcp_fronts)
                    && replayed.certificates == other.certificates
                    // A legacy `self` has no sidecar and replaying leaves the
                    // retained certificates' metadata empty: compare both sides
                    // after the same legacy normalization.
                    && replayed.normalized_certificate_metadata()
                        == other.normalized_certificate_metadata()
                    && replayed.http_listeners == other.http_listeners
                    && replayed.https_listeners == other.https_listeners
                    && replayed.tcp_listeners == other.tcp_listeners
                    && replayed.udp_listeners == other.udp_listeners,
                "replaying diff(self, other) onto self must reproduce other's clusters/backends/frontends/certificates/listeners"
            );
        }

        v
    }

    // FIXME: what about deny rules?
    pub fn hash_state(&self) -> BTreeMap<ClusterId, u64> {
        let mut hm: HashMap<ClusterId, DefaultHasher> = self
            .clusters
            .keys()
            .map(|cluster_id| {
                let mut hasher = DefaultHasher::new();
                self.clusters.get(cluster_id).hash(&mut hasher);
                // The state of an older main process can hold an empty list
                // (`non_empty`), which the workers it starts do not have.
                let backends = self.backends.get(cluster_id);
                if let Some(backends) = backends.filter(|list| !list.is_empty()) {
                    backends.iter().collect::<BTreeSet<_>>().hash(&mut hasher)
                }
                let tcp_fronts = self.tcp_fronts.get(cluster_id);
                if let Some(tcp_fronts) = tcp_fronts.filter(|list| !list.is_empty()) {
                    tcp_fronts.iter().collect::<BTreeSet<_>>().hash(&mut hasher)
                }
                let udp_fronts = self.udp_fronts.get(cluster_id);
                if let Some(udp_fronts) = udp_fronts.filter(|list| !list.is_empty()) {
                    udp_fronts.iter().collect::<BTreeSet<_>>().hash(&mut hasher)
                }
                (cluster_id.to_owned(), hasher)
            })
            .collect();

        // A frontend with several clusters counts in the hash of each one.
        for front in self.http_fronts.values().chain(self.https_fronts.values()) {
            for cluster_id in front.clusters() {
                if let Some(hasher) = hm.get_mut(cluster_id) {
                    front.hash(hasher);
                }
            }
        }

        hm.drain()
            .map(|(cluster_id, hasher)| (cluster_id, hasher.finish()))
            .collect()
    }

    /// Gives details about a given cluster.
    /// Types like `HttpFrontend` are converted into protobuf ones, like `RequestHttpFrontend`
    /// Fold the access-log tags of every frontend routing to `cluster_id`.
    ///
    /// The same view `sozu cluster tags` prints, computed straight off this
    /// state. Deliberately **not** built on [`Self::cluster_state`], which is
    /// unusable on the publishing path for three separate reasons: it clones
    /// and proto-converts every frontend *and every backend* of the cluster, it
    /// logs the configuration on every call, and it returns `None` unless the
    /// cluster is in `self.clusters` — frontends may reference a cluster that
    /// was never `AddCluster`'d, and such a cluster still has tags.
    ///
    /// Cost is one pass over `http_fronts` and `https_fronts`, which are keyed
    /// by `"addr;hostname;P/path"` and so cannot be looked up by cluster, plus
    /// two map lookups for `tcp_fronts`/`udp_fronts`, which are keyed by
    /// cluster id. Callers on the control-plane loop memoise this per state
    /// epoch rather than calling it per event.
    pub fn fold_cluster_tags(&self, cluster_id: &str) -> ClusterTags {
        let mut fold = ClusterTagFold::default();

        // An HTTP/HTTPS frontend without a cluster id is a `Deny` rule: it
        // routes nowhere, so it belongs to no cluster.
        for frontend in self
            .http_fronts
            .values()
            .chain(self.https_fronts.values())
            .filter(|front| front.routes_to(cluster_id))
        {
            fold.record(frontend.tags.as_ref());
        }
        for frontend in self.tcp_fronts.get(cluster_id).into_iter().flatten() {
            fold.record(Some(&frontend.tags));
        }
        for frontend in self.udp_fronts.get(cluster_id).into_iter().flatten() {
            fold.record(Some(&frontend.tags));
        }

        fold.finish(cluster_id.to_owned())
    }

    /// The cluster and everything attached to it, without the certificates its
    /// health check trusts (`sozu_command::config::redact_ca_certificates`):
    /// an answer may hold this for many clusters, from every worker.
    pub fn cluster_state(&self, cluster_id: &str) -> Option<ClusterInformation> {
        let mut information = self.cluster_state_with_certificates(cluster_id)?;
        if let Some(health_check) = information
            .configuration
            .as_mut()
            .and_then(|cluster| cluster.health_check.as_mut())
        {
            crate::config::redact_ca_certificates(health_check);
        }
        Some(information)
    }

    /// [`Self::cluster_state`], with the certificates: for the one answer of
    /// the main process about one cluster, which a client may change and send
    /// back (`sozu cluster h2`).
    pub fn cluster_state_with_certificates(&self, cluster_id: &str) -> Option<ClusterInformation> {
        let configuration = self.clusters.get(cluster_id).cloned()?;
        info!("{:?}", configuration);

        let http_frontends: Vec<RequestHttpFrontend> = self
            .http_fronts
            .values()
            .filter(|front| front.routes_to(cluster_id))
            .map(|front| front.clone().into())
            .collect();

        let https_frontends: Vec<RequestHttpFrontend> = self
            .https_fronts
            .values()
            .filter(|front| front.routes_to(cluster_id))
            .map(|front| front.clone().into())
            .collect();

        let tcp_frontends: Vec<RequestTcpFrontend> = self
            .tcp_fronts
            .get(cluster_id)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|front| front.clone().into())
            .collect();

        let udp_frontends: Vec<RequestUdpFrontend> = self
            .udp_fronts
            .get(cluster_id)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|front| front.clone().into())
            .collect();

        let backends: Vec<AddBackend> = self
            .backends
            .get(cluster_id)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|backend| backend.clone().into())
            .collect();

        Some(ClusterInformation {
            configuration: Some(configuration),
            http_frontends,
            https_frontends,
            tcp_frontends,
            backends,
            udp_frontends,
        })
    }

    pub fn count_backends(&self) -> usize {
        self.backends.values().fold(0, |acc, v| acc + v.len())
    }

    pub fn count_frontends(&self) -> usize {
        self.http_fronts.values().count()
            + self.https_fronts.values().count()
            + self.tcp_fronts.values().fold(0, |acc, v| acc + v.len())
            + self.udp_fronts.values().fold(0, |acc, v| acc + v.len())
    }

    pub fn get_cluster_ids_by_domain(
        &self,
        hostname: String,
        path: Option<String>,
    ) -> HashSet<ClusterId> {
        let mut cluster_ids: HashSet<ClusterId> = HashSet::new();

        for front in self.http_fronts.values().chain(self.https_fronts.values()) {
            if domain_check(&front.hostname, &front.path, &hostname, &path) {
                cluster_ids.extend(front.clusters().map(ClusterId::from));
            }
        }

        cluster_ids
    }

    /// Filter the control plane's certificate record.
    ///
    /// `filters.domain` is matched by **exact SAN equality** and is tested
    /// before `filters.fingerprint`, so a request carrying both answers the
    /// domain only. That is deliberately NOT the question
    /// `sozu certificate list --domain <host>` asks: the certificate that
    /// serves a handshake is chosen by `CertificateResolver::domain_lookup`,
    /// a `TrieNode` lookup resolving `*.` wildcard and regex labels, so a
    /// `*.example.com` certificate is invisible to an exact-equality query
    /// for `foo.example.com` (sozu#1383).
    ///
    /// The trie lives in `sozu-lib`, which depends on this crate — the
    /// reverse edge is a cargo cycle — so the operator-facing `--domain`
    /// query is resolved one layer up, in `bin`'s
    /// `certificates_serving_domain` (`crates/bin/src/command/requests.rs`). Do not
    /// reimplement hostname matching here: a second implementation is what
    /// drifts from the resolver and reopens sozu#1383.
    pub fn get_certificates(
        &self,
        filters: QueryCertificatesFilters,
    ) -> BTreeMap<String, CertificateAndKey> {
        self.certificates
            .values()
            .flat_map(|hash_map| hash_map.iter())
            .filter(|(fingerprint, cert)| {
                if let Some(domain) = &filters.domain {
                    cert.names.contains(domain)
                } else if let Some(f) = &filters.fingerprint {
                    fingerprint.to_string() == *f
                } else {
                    true
                }
            })
            .map(|(fingerprint, cert)| (fingerprint.to_string(), cert.to_owned()))
            .collect()
    }

    pub fn list_frontends(&self, filters: FrontendFilters) -> ListedFrontends {
        // if no http / https / tcp filter is provided, list all of them
        let list_all = !filters.http && !filters.https && !filters.tcp;

        // an HTTP/HTTPS frontend with no cluster is a `Deny` rule: it routes
        // to no cluster at all, so a cluster filter never matches it.
        let matches_cluster = |front: &HttpFrontend| {
            filters
                .cluster_id
                .as_deref()
                .is_none_or(|wanted| front.routes_to(wanted))
        };
        let matches_domain = |hostname: &str| match &filters.domain {
            Some(domain) => hostname.contains(domain),
            None => true,
        };

        let mut listed_frontends = ListedFrontends::default();

        if filters.http || list_all {
            for http_frontend in self
                .http_fronts
                .iter()
                .filter(|f| matches_domain(&f.1.hostname) && matches_cluster(f.1))
            {
                listed_frontends
                    .http_frontends
                    .push(http_frontend.1.to_owned().into());
            }
        }

        if filters.https || list_all {
            for https_frontend in self
                .https_fronts
                .iter()
                .filter(|f| matches_domain(&f.1.hostname) && matches_cluster(f.1))
            {
                listed_frontends
                    .https_frontends
                    .push(https_frontend.1.to_owned().into());
            }
        }

        if (filters.tcp || list_all) && filters.domain.is_none() {
            for tcp_frontend in fronts_of_cluster(&self.tcp_fronts, filters.cluster_id.as_deref()) {
                listed_frontends
                    .tcp_frontends
                    .push(tcp_frontend.to_owned().into())
            }
        }

        // `FrontendFilters` has no dedicated `udp` flag, so UDP frontends ride
        // the same default/all-pass path as TCP: surfaced when no protocol
        // filter is set (`list_all`) or when the `tcp` filter is requested.
        // Datagram frontends carry no hostname, so a `domain` filter excludes
        // them (matching the TCP branch).
        if (filters.tcp || list_all) && filters.domain.is_none() {
            for udp_frontend in fronts_of_cluster(&self.udp_fronts, filters.cluster_id.as_deref()) {
                listed_frontends
                    .udp_frontends
                    .push(udp_frontend.to_owned().into())
            }
        }

        listed_frontends
    }

    pub fn list_listeners(&self) -> ListenersList {
        ListenersList {
            http_listeners: self
                .http_listeners
                .iter()
                .map(|(addr, listener)| (addr.to_string(), listener.clone()))
                .collect(),
            https_listeners: self
                .https_listeners
                .iter()
                .map(|(addr, listener)| (addr.to_string(), listener.clone()))
                .collect(),
            tcp_listeners: self
                .tcp_listeners
                .iter()
                .map(|(addr, listener)| (addr.to_string(), listener.clone()))
                .collect(),
            udp_listeners: self
                .udp_listeners
                .iter()
                .map(|(addr, listener)| (addr.to_string(), listener.clone()))
                .collect(),
        }
    }

    // create requests needed for a worker to recreate the state
    pub fn produce_initial_state(&self) -> InitialState {
        let mut worker_requests = Vec::new();
        for (counter, request) in self.generate_requests().into_iter().enumerate() {
            worker_requests.push(WorkerRequest::new(format!("SAVE-{counter}"), request));
        }
        InitialState {
            requests: worker_requests,
        }
    }

    /// generate requests necessary to recreate the state,
    /// in protobuf, to a temp file
    pub fn write_initial_state_to_file(&self, file: &mut File) -> Result<usize, StateError> {
        let initial_state = self.produce_initial_state();
        let count = initial_state.requests.len();

        let bytes_to_write = initial_state.encode_to_vec();
        debug!(
            "writing {} bytes of initial state to the temporary file",
            bytes_to_write.len()
        );
        file.write_all(&bytes_to_write)
            .map_err(StateError::FileError)?;

        file.sync_all().map_err(StateError::FileError)?;

        Ok(count)
    }

    /// generate requests necessary to recreate the state,
    /// write them in a JSON form in a file, separated by \n\0,
    /// returns the number of written requests
    pub fn write_requests_to_file(&self, file: &mut File) -> Result<usize, StateError> {
        let mut counter = 0usize;
        let requests = self.generate_requests();
        let mut writer = BufWriter::new(file);

        for request in requests {
            let message = WorkerRequest::new(format!("SAVE-{counter}"), request);

            writer
                .write_all(
                    &serde_json::to_string(&message)
                        .map(|s| s.into_bytes())
                        .unwrap_or_default(),
                )
                .map_err(StateError::FileError)?;

            writer
                .write_all(&b"\n\0"[..])
                .map_err(StateError::FileError)?;
            counter += 1;
        }
        writer.flush().map_err(StateError::FileError)?;
        // Once, at the end: nobody reads the file before, and with
        // `automatic_state_save` the main process serves no one while it waits for
        // the disk.
        writer.get_ref().sync_all().map_err(StateError::FileError)?;

        Ok(counter)
    }
}

/// One knob's floor, in the shape [`crate::for_each_h2_knob_floor`] expands
/// (sozu-proxy/sozu#1418). The list itself lives there, shared with
/// `ListenerBuilder::validate_h2_thresholds` in `crate::config`, so this file
/// carries the `StateError` wording and not a second copy of the knobs.
///
/// `u64::from` covers both the `u32` and the `u64` knobs; every field is
/// unsigned, so `< 1` is exactly `== 0`.
macro_rules! require_h2_knob_floor {
    ($config:ident, $field:ident, $minimum:literal) => {
        if let Some(value) = $config.$field
            && u64::from(value) < $minimum
        {
            return Err(StateError::InvalidValue {
                field: stringify!($field),
                reason: concat!("must be >= ", stringify!($minimum)),
            });
        }
    };
}

/// Refuse an `h2_stream_read_grace_seconds` longer than the deadline it comes after
/// (`h2_stream_read_grace_maximum`, `crates/command/src/config.rs`).
fn validate_h2_stream_read_grace(
    h2_stream_read_grace_seconds: Option<u32>,
    h2_stream_idle_timeout_seconds: Option<u32>,
) -> Result<(), StateError> {
    let maximum = h2_stream_read_grace_maximum(h2_stream_idle_timeout_seconds);
    if h2_stream_read_grace_seconds.is_some_and(|seconds| seconds > maximum) {
        return Err(StateError::InvalidValue {
            field: "h2_stream_read_grace_seconds",
            reason: "must be <= h2_stream_idle_timeout_seconds, or 30 when that is unset",
        });
    }
    Ok(())
}

/// `validate_h2_stream_read_grace` for what a listener would have once patched. Both take
/// its `h2_stream_read_grace_seconds` first and its `h2_stream_idle_timeout_seconds` then.
/// A patch that brings neither is not refused for what the listener has.
pub fn validate_h2_stream_read_grace_patch(
    patch: (Option<u32>, Option<u32>),
    current: (Option<u32>, Option<u32>),
) -> Result<(), StateError> {
    if patch == (None, None) {
        return Ok(());
    }
    validate_h2_stream_read_grace(patch.0.or(current.0), patch.1.or(current.1))
}

/// Validate all H2 flood knobs in an HTTP listener patch.
///
/// Every flood-detector knob (including stream-0 WINDOW_UPDATE) requires a
/// value `>= 1`. `0` does not disable the detector — `check_flood` compares
/// `count > threshold`, so it makes the first event that counter sees a
/// violation, which is every request for `h2_max_header_list_size` and
/// `h2_max_header_fields` (also the HPACK decode budget) and the first
/// matching frame for the per-window and lifetime counters. The runtime
/// constructor `H2FloodConfig::new()` clamps with `.max(1)` instead, but a
/// clamp rewrites the operator's stated value, so the control plane refuses
/// it here.
///
/// `h2_max_concurrent_streams` is a connection-config knob that also requires
/// `>= 1`; `h2_stream_shrink_ratio` requires `>= 2`.
///
/// `h2_graceful_shutdown_deadline_seconds = 0` is intentionally **allowed** —
/// it means "wait forever (no forced close after GOAWAY)".
pub fn validate_h2_flood_knobs_http(patch: &UpdateHttpListenerConfig) -> Result<(), StateError> {
    crate::for_each_h2_knob_floor!(require_h2_knob_floor, patch);
    Ok(())
}

/// Validate all H2 flood knobs in an HTTPS listener patch (same rules as HTTP).
pub fn validate_h2_flood_knobs_https(patch: &UpdateHttpsListenerConfig) -> Result<(), StateError> {
    crate::for_each_h2_knob_floor!(require_h2_knob_floor, patch);
    Ok(())
}

/// Validate the H2 knobs of a complete HTTP listener configuration, on the
/// `AddHttpListener` path (sozu-proxy/sozu#1418).
///
/// `UpdateHttpListener` has refused these values since the knobs existed
/// ([`validate_h2_flood_knobs_http`]) and `ListenerBuilder::to_http`
/// (`crates/command/src/config.rs`) now refuses them at config load — but a raw
/// protobuf `AddHttpListener` straight to the command socket went through
/// neither. `ConfigState::add_http_listener` clones the config in with no
/// validation, `SaveState` re-serialises it, every replay re-injects it, and
/// each worker then rewrites the operator's `0` to `1` with the runtime clamp.
/// The main process's pre-dispatch validation
/// (`crates/bin/src/command/requests.rs::validate_h2_knob_floors`) closes that door.
///
/// It closes it for what an operator is STATING, not for replay.
/// `crates/bin/src/command/requests.rs` runs this only for
/// `RequestOrigin::Authored`; on `LoadState` it calls it to `warn!` and count,
/// then keeps the listener. An entry the replay gate rejects is skipped, and a
/// skipped listener never binds — dropping every frontend behind it to prevent
/// one clamped threshold is the worse outcome. The clamp does not tighten the
/// knob, it loosens it by one event (`count > threshold` trips on the first
/// counted event at `0`, on the second at `1`), but `0` is not "no limit" and
/// not a protection level anyone tuned. The worker-side clamp is what serves
/// that case.
pub fn validate_h2_flood_knobs_http_listener(
    config: &HttpListenerConfig,
) -> Result<(), StateError> {
    crate::for_each_h2_knob_floor!(require_h2_knob_floor, config);
    validate_h2_stream_read_grace(
        config.h2_stream_read_grace_seconds,
        config.h2_stream_idle_timeout_seconds,
    )
}

/// Validate the H2 knobs of a complete HTTPS listener configuration, on the
/// `AddHttpsListener` path (same rules as
/// [`validate_h2_flood_knobs_http_listener`]).
pub fn validate_h2_flood_knobs_https_listener(
    config: &HttpsListenerConfig,
) -> Result<(), StateError> {
    crate::for_each_h2_knob_floor!(require_h2_knob_floor, config);
    validate_h2_stream_read_grace(
        config.h2_stream_read_grace_seconds,
        config.h2_stream_idle_timeout_seconds,
    )
}

/// Give a listener the pages of a patch. The main process records them with this, and the
/// workers serve them with this (`HttpListener::update_config` in `crates/proto/src/http.rs`,
/// `HttpsListener::update_config` in `crates/proto/src/https.rs`).
///
/// A listener holds its pages twice, and those of its configuration file are in both:
/// `http_answers` has one field per status, `answers` is a map, and the page of the map is
/// served when both have one. So a page that the patch gives in `http_answers` also
/// replaces the one that the map holds for its status. When the patch gives both, its map
/// wins too. An empty body in the map of the patch preserves what the listener holds.
pub fn merge_listener_answers(
    http_answers: &mut Option<CustomHttpAnswers>,
    answers: &mut BTreeMap<String, String>,
    patch_http_answers: Option<&CustomHttpAnswers>,
    patch_answers: &BTreeMap<String, String>,
) {
    if let Some(patch) = patch_http_answers {
        merge_custom_http_answers(http_answers, patch);
        for (status, page) in pages_by_status(patch) {
            if let (Some(served), Some(page)) = (answers.get_mut(status), page) {
                page.clone_into(served);
            }
        }
    }
    for (status, page) in patch_answers {
        if !page.is_empty() {
            answers.insert(status.to_owned(), page.to_owned());
        }
    }
}

/// Every page of `answers`, with its status.
fn pages_by_status(answers: &CustomHttpAnswers) -> [(&'static str, &Option<String>); 12] {
    // Every field, so that one added to the schema does not compile until it is here.
    let CustomHttpAnswers {
        answer_301,
        answer_400,
        answer_401,
        answer_404,
        answer_408,
        answer_413,
        answer_421,
        answer_429,
        answer_502,
        answer_503,
        answer_504,
        answer_507,
    } = answers;
    [
        ("301", answer_301),
        ("400", answer_400),
        ("401", answer_401),
        ("404", answer_404),
        ("408", answer_408),
        ("413", answer_413),
        ("421", answer_421),
        ("429", answer_429),
        ("502", answer_502),
        ("503", answer_503),
        ("504", answer_504),
        ("507", answer_507),
    ]
}

/// Merge a `CustomHttpAnswers` patch into the listener's stored answers,
/// preserving any field not present in the patch.
///
/// Field-mask semantic: `None` in `patch` means "preserve", `Some` means
/// "replace". A no-op patch (all-None) leaves `target` untouched. If `target`
/// is currently `None`, initialize it from the patch (any `None` field stays
/// `None` so hot-upgrade replay sees the same partial state).
pub fn merge_custom_http_answers(
    target: &mut Option<CustomHttpAnswers>,
    patch: &CustomHttpAnswers,
) {
    let current = target.get_or_insert_with(CustomHttpAnswers::default);
    macro_rules! merge_field {
        ($field:ident) => {
            if let Some(ref v) = patch.$field {
                current.$field = Some(v.clone());
            }
        };
    }
    merge_field!(answer_301);
    merge_field!(answer_400);
    merge_field!(answer_401);
    merge_field!(answer_404);
    merge_field!(answer_408);
    merge_field!(answer_413);
    merge_field!(answer_421);
    merge_field!(answer_429);
    merge_field!(answer_502);
    merge_field!(answer_503);
    merge_field!(answer_504);
    merge_field!(answer_507);
}

/// Validate an `AlpnProtocols` patch: each value must be "h2" or "http/1.1".
/// Empty values vec is allowed (reset-to-default).
pub fn validate_alpn_protocols(values: &[String]) -> Result<(), StateError> {
    for value in values {
        if value != "h2" && value != "http/1.1" {
            return Err(StateError::InvalidValue {
                field: "alpn_protocols",
                reason: "each value must be \"h2\" or \"http/1.1\"",
            });
        }
    }
    Ok(())
}

/// Validate a `sozu_id_header` value against the RFC 9110 §5.1 `token` grammar:
///
/// ```text
/// token  = 1*tchar
/// tchar  = "!" / "#" / "$" / "%" / "&" / "'" / "*" / "+" / "-" / "." /
///          "^" / "_" / "`" / "|" / "~" / DIGIT / ALPHA
/// ```
///
/// Rejects empty strings, non-ASCII bytes, controls (including CR/LF/tab),
/// separators (including colon and space), and any other non-`tchar` byte.
pub fn validate_sozu_id_header(value: &str) -> Result<(), StateError> {
    if value.is_empty() {
        return Err(StateError::InvalidValue {
            field: "sozu_id_header",
            reason: "must not be empty",
        });
    }
    for b in value.bytes() {
        let is_tchar = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            );
        if !is_tchar {
            return Err(StateError::InvalidValue {
                field: "sozu_id_header",
                reason: "must be a valid HTTP header name (RFC 9110 §5.1 token: alphanumeric or one of !#$%&'*+-.^_`|~)",
            });
        }
    }
    Ok(())
}

/// Validate the `hsts` block of an `UpdateHttpsListenerConfig` patch: it
/// replaces the listener default whole, and `enabled` is what tells "disable"
/// from "enable", so a block without it is refused — on the main process
/// here, on the worker with `ListenerError::HstsEnabledRequired`.
pub fn validate_hsts_patch(hsts: &HstsConfig) -> Result<(), StateError> {
    if hsts.enabled.is_none() {
        return Err(StateError::InvalidValue {
            field: "hsts",
            reason: "`enabled` is required whenever the hsts block is present",
        });
    }
    Ok(())
}

/// Validate a `forwarded_headers` wire value: it must name a
/// [`ForwardedHeaders`] variant. prost decodes an unknown enum number into the
/// raw `i32`, and the listener getter would silently read it as the default;
/// a patch carrying one is refused instead.
pub fn validate_forwarded_headers(value: i32) -> Result<(), StateError> {
    ForwardedHeaders::try_from(value)
        .map(|_| ())
        .map_err(|_| StateError::InvalidValue {
            field: "forwarded_headers",
            reason: "must be one of both, x_forwarded, rfc7239, none",
        })
}

/// Validate the `proxy_protocol_trusted_sources` a TCP, HTTP or HTTPS
/// listener would hold next to `expect_proxy`, and return the list parsed:
///
/// - every entry parses as an IP address or a CIDR network, and the list is
///   bounded ([`TrustedSources::parse`]);
/// - a list that names someone goes with `expect_proxy`. A worker enforces a
///   non-empty list on every connection it accepts, whatever `expect_proxy`
///   says, so that a list can never be held and ignored; without this check a
///   listener that reads no PROXY protocol header would turn into a plain
///   source filter by accident.
///
/// The main process and the workers both call this, the workers when they
/// build a listener (`HttpListener::new` in `crates/proto/src/http.rs`, and its HTTPS
/// and TCP counterparts), so both refuse the same lists.
///
/// The reason is a fixed text, as for every [`StateError::InvalidValue`]:
/// `sozu` checks the entries itself before it sends them, and reports which
/// one is wrong.
pub fn validate_proxy_protocol_trusted_sources(
    sources: &[String],
    expect_proxy: bool,
) -> Result<TrustedSources, StateError> {
    let parsed = TrustedSources::parse(sources).map_err(|_| StateError::InvalidValue {
        field: "proxy_protocol_trusted_sources",
        reason: "each entry must be an IP address or a network in CIDR notation with no bit set past its prefix (192.0.2.7, 10.0.0.0/8, fd00::/8), 1024 entries at most",
    })?;
    if !parsed.is_empty() && !expect_proxy {
        return Err(StateError::InvalidValue {
            field: "proxy_protocol_trusted_sources",
            reason: "a list that names a source requires expect_proxy on the listener; to turn expect_proxy off, send an empty list in the same patch",
        });
    }
    Ok(parsed)
}

/// [`validate_proxy_protocol_trusted_sources`] for a listener patch: checks
/// the list and the `expect_proxy` the listener would hold once the patch is
/// applied, each taken from the patch when it carries one and from the
/// listener as it is otherwise, and returns that list parsed.
///
/// `None` for a patch that touches neither field: what the listener holds
/// was checked when it was stored, and stays as it is.
pub fn validate_proxy_protocol_trusted_sources_patch(
    sources: Option<&ProxyProtocolTrustedSources>,
    expect_proxy: Option<bool>,
    current_sources: &[String],
    current_expect_proxy: bool,
) -> Result<Option<TrustedSources>, StateError> {
    if sources.is_none() && expect_proxy.is_none() {
        return Ok(None);
    }
    validate_proxy_protocol_trusted_sources(
        sources.map_or(current_sources, |patch| &patch.sources),
        expect_proxy.unwrap_or(current_expect_proxy),
    )
    .map(Some)
}

/// Refuse a replacement that names another position than `held`, the one of the
/// frontend it replaces, and say which one that is. The position is not in the route
/// key: accepted silently, the default `TREE` of an order would take a `PRE` rule off
/// the requests it protects.
pub fn validate_replaced_position(
    held: RulePosition,
    named: RulePosition,
) -> Result<(), StateError> {
    if held == named {
        return Ok(());
    }
    Err(StateError::InvalidValue {
        field: "position",
        reason: match held {
            RulePosition::Pre => {
                "the frontend to replace is at position PRE: name that position, or remove \
                 the frontend and add it at the other one"
            }
            RulePosition::Tree => {
                "the frontend to replace is at position TREE: name that position, or remove \
                 the frontend and add it at the other one"
            }
            RulePosition::Post => {
                "the frontend to replace is at position POST: name that position, or remove \
                 the frontend and add it at the other one"
            }
        },
    })
}

/// TCP and UDP frontends are keyed by cluster id: with a cluster filter, look
/// the single entry up instead of scanning every cluster; without one, yield
/// every frontend.
fn fronts_of_cluster<'a, F>(
    fronts: &'a HashMap<ClusterId, Vec<F>>,
    cluster_id: Option<&str>,
) -> impl Iterator<Item = &'a F> {
    let (one, all) = match cluster_id {
        Some(cluster_id) => (fronts.get(cluster_id), None),
        None => (None, Some(fronts.values())),
    };
    one.into_iter().chain(all.into_iter().flatten()).flatten()
}

/// The group of the trie rules `front` shares a trie leaf with, as far as the
/// state can tell: its listener address and its hostname as the trie keys it
/// ([`trie_hostname`]). The path rules of one group compete in one leaf, so
/// their relative order decides which one answers a request.
fn front_order_group(front: &HttpFrontend) -> String {
    format!("{};{}", front.address, trie_hostname(&front.hostname))
}

/// `hostname` spelled the way the worker's routing trie keys it: its literal
/// labels in ASCII ([`ascii_labels`]), because the router takes all the
/// spellings of a name for one, and its regex labels (`/…/`) verbatim, because
/// the trie tells two regex segments apart by their source
/// (`tree_hostname_to_ascii`, `crates/proto/src/router/mod.rs`;
/// `TrieNode::insert_recursive`, `crates/proto/src/router/pattern_trie.rs`). A
/// hostname without a regex label, or outside that grammar, which the trie
/// refuses, is converted whole.
///
/// A trailing dot is kept, although the trie keys `x.example.net.` under
/// `x.example.net` (`tree_rule_key`, `crates/proto/src/router/mod.rs`): the two
/// spellings are two groups of [`front_order_group`], replayed in key order,
/// the dotted one first, and the trie selects the rules declared without the
/// dot before the others (`select_tree_rule`), so that order decides no
/// answer between them.
fn trie_hostname(hostname: &str) -> String {
    if !hostname.contains('/') {
        return ascii_labels(hostname);
    }
    match trie_labels(hostname) {
        Some(labels) => labels
            .into_iter()
            .map(|(label, regex)| match regex {
                true => label.to_owned(),
                false => ascii_labels(label),
            })
            .collect::<Vec<_>>()
            .join("."),
        None => ascii_labels(hostname),
    }
}

/// Literal `labels` as IDNA spells them in ASCII, which is how the router keys
/// them: `xn--bcher-kva.test` for `bücher.test` and for `BÜCHER。test`. An ASCII
/// name only loses its case. The router refuses a name that IDNA refuses, so
/// what this one becomes orders nothing.
fn ascii_labels(labels: &str) -> String {
    if labels.is_ascii() {
        return labels.to_ascii_lowercase();
    }
    idna::domain_to_ascii(labels).unwrap_or_else(|_| labels.to_ascii_lowercase())
}

/// The labels of `hostname`, left to right, each with whether it is a regex
/// label, split as `tree_hostname_to_ascii` (`crates/proto/src/router/mod.rs`) splits
/// them: a regex label runs from a `/` that starts a label to the next `/`, and
/// may hold a `.`. `None` when `hostname` is not of that grammar: an empty
/// hostname, a trailing `.`, an unclosed `/`, or a regex label followed by
/// anything but a `.`.
fn trie_labels(hostname: &str) -> Option<Vec<(&str, bool)>> {
    let bytes = hostname.as_bytes();
    let mut labels: Vec<(&str, bool)> = Vec::new();
    let mut index = 0;
    loop {
        if index >= bytes.len() {
            return None;
        }
        let regex = bytes[index] == b'/';
        let end = if regex {
            (index + 1..bytes.len()).find(|&at| bytes[at] == b'/')? + 1
        } else {
            (index..bytes.len())
                .find(|&at| bytes[at] == b'.')
                .unwrap_or(bytes.len())
        };
        // `index` and `end` sit on an ASCII `/` or `.`, or at an end of the
        // string, so both are character boundaries.
        labels.push((&hostname[index..end], regex));
        index = end;
        if index == bytes.len() {
            break;
        }
        if bytes[index] != b'.' {
            return None;
        }
        index += 1;
    }
    debug_assert!(!labels.is_empty(), "a split hostname has a label");
    debug_assert!(
        labels
            .iter()
            .all(|(label, regex)| !*regex || (label.len() >= 2 && label.ends_with('/'))),
        "a regex label keeps both of its delimiters"
    );
    Some(labels)
}

/// The regex segments `front` crosses in the routing trie of its address,
/// under the keys of [`ConfigState::http_regex_segments_order`], rightmost
/// first: for each regex label of its hostname, `address;` followed by the
/// hostname from that label to its end, spelled as [`trie_hostname`] spells
/// it. The trie keeps one entry per segment, whichever hostname created it,
/// and tries the regex entries of one node in the order they were created
/// (`TrieNode::lookup_recursive`, `crates/proto/src/router/pattern_trie.rs`).
///
/// Empty for a `PRE` or `POST` rule, which never enters the trie, and for a
/// hostname without a regex label: a node tries its literal child before its
/// regex segments and its `*` wildcard after them, and a host has as many
/// labels as every hostname that matches it, whatever order they were added
/// in.
fn regex_segments(front: &HttpFrontend) -> Vec<String> {
    if front.position != RulePosition::Tree || !front.hostname.contains('/') {
        return Vec::new();
    }
    let hostname = trie_hostname(&front.hostname);
    // IDNA turns the last full stop of a name into the dot of its absolute
    // form, which the trie does not hold.
    let Some(labels) = trie_labels(hostname.strip_suffix('.').unwrap_or(&hostname)) else {
        return Vec::new();
    };
    let segments: Vec<String> = (0..labels.len())
        .rev()
        .filter(|start| labels[*start].1)
        .map(|start| {
            let suffix: Vec<&str> = labels[start..].iter().map(|(label, _)| *label).collect();
            format!("{};{}", front.address, suffix.join("."))
        })
        .collect();
    debug_assert!(
        segments.len() <= labels.len(),
        "a hostname crosses one segment per regex label at most"
    );
    debug_assert!(
        segments
            .windows(2)
            .all(|pair| pair[0].len() < pair[1].len()),
        "the segments of a hostname are listed rightmost first"
    );
    segments
}

/// The regex segments ([`regex_segments`]) the trie rules among `fronts`
/// cross. Only the debug-only [`ConfigState::check_invariants`] and the tests
/// read it, so it is compiled for them alone.
#[cfg(any(debug_assertions, test))]
fn crossed_segments<'a>(fronts: impl Iterator<Item = &'a HttpFrontend>) -> HashSet<String> {
    fronts.flat_map(regex_segments).collect()
}

/// How many trie rules among `fronts` cross each regex segment
/// ([`regex_segments`]): the recount [`ConfigState::http_regex_segment_rules`]
/// starts from and is held against.
fn count_segment_rules<'a>(
    fronts: impl Iterator<Item = &'a HttpFrontend>,
) -> HashMap<String, usize> {
    let mut rules: HashMap<String, usize> = HashMap::new();
    for segment in fronts.flat_map(regex_segments) {
        *rules.entry(segment).or_insert(0) += 1;
    }
    rules
}

/// Whether `value` is zero, for `skip_serializing_if`.
fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// The rank [`fronts_in_replay_order`] sorts frontends by: the list (`PRE` 0,
/// trie 1, `POST` 2), the rank of the trie group ([`trie_group_ranks`]), and
/// the arrival number.
type ReplayRank = (u8, usize, Option<u64>);

/// The lists of `buckets` that hold something. Up to 2.3, the removal of the last
/// backend or frontend of a cluster left an empty one, and a hot upgrade hands it
/// over. It stands for nothing: no request rebuilds it.
#[cfg(debug_assertions)]
fn non_empty<'a, T: 'a>(
    buckets: impl IntoIterator<Item = (&'a ClusterId, &'a Vec<T>)>,
) -> BTreeMap<&'a ClusterId, &'a Vec<T>> {
    buckets
        .into_iter()
        .filter(|(_, bucket)| !bucket.is_empty())
        .collect()
}

/// `fronts` at `address`, or at every address when `None`, in the order a
/// worker must receive them, ranked by `(list, group, arrival)`:
///
/// - the `PRE` rules first, in arrival order whatever their hostname: they
///   compete in one list where the first match answers;
/// - then the trie rules, grouped by [`front_order_group`], and each group in
///   arrival order: a later rule of a trie leaf can win over an earlier one.
///   The groups keep the map-key order of their first frontend, except that
///   the groups whose hostname has a regex label are reordered among their own
///   places so that the regex segments of each trie node are created in the
///   order a running worker holds them, which `segments` records
///   ([`trie_group_ranks`]). Groups crossing one segment keep their key order,
///   which keeps `/a+/.example.com` ahead of `foo./a+/.example.com`;
/// - then the `POST` rules, in arrival order whatever their hostname, as the
///   `PRE` rules.
///
/// The three lists are separate in a router, so placing them one after the
/// other changes no answer. The arrival is the number `order` holds for the
/// frontend's route key. A frontend `order` does not number, inherited from a
/// state written by an older release, comes first in its list or group, in key
/// order: the sort is stable. An entry of `order` or `segments` naming no
/// frontend or segment, which only a state built outside
/// [`ConfigState::dispatch`] can hold, is never read.
fn fronts_in_replay_order<'a>(
    fronts: &'a BTreeMap<String, HttpFrontend>,
    order: &BTreeMap<String, u64>,
    segments: &BTreeMap<String, u64>,
    address: Option<SocketAddr>,
) -> Vec<(&'a String, &'a HttpFrontend)> {
    let mut groups: HashMap<String, usize> = HashMap::new();
    // The first frontend of each trie group, by group index.
    let mut firsts: Vec<&'a HttpFrontend> = Vec::new();
    let mut ranked: Vec<(ReplayRank, &'a String, &'a HttpFrontend)> = fronts
        .iter()
        .filter(|(_, front)| address.is_none_or(|address| front.address == address))
        .map(|(key, front)| {
            let arrival = order.get(key).copied();
            let rank = match front.position {
                RulePosition::Pre => (0, 0, arrival),
                RulePosition::Tree => {
                    let next_group = groups.len();
                    let group = *groups.entry(front_order_group(front)).or_insert_with(|| {
                        firsts.push(front);
                        next_group
                    });
                    (1, group, arrival)
                }
                RulePosition::Post => (2, 0, arrival),
            };
            (rank, key, front)
        })
        .collect();
    let group_ranks = trie_group_ranks(&firsts, segments);
    for (rank, _, _) in ranked.iter_mut() {
        if rank.0 == 1 {
            rank.1 = group_ranks[rank.1];
        }
    }
    let selected = ranked.len();
    ranked.sort_by_key(|(rank, _, _)| *rank);

    debug_assert_eq!(
        ranked.len(),
        selected,
        "the replay order must hold every selected frontend exactly once"
    );
    debug_assert!(
        ranked
            .iter()
            .all(|(_, _, front)| address.is_none_or(|address| front.address == address)),
        "the replay order must hold no frontend of another address"
    );
    debug_assert!(
        ranked
            .windows(2)
            .all(|pair| pair[0].0 <= pair[1].0 && (pair[0].0 != pair[1].0 || pair[0].1 < pair[1].1)),
        "the replay order is sorted by rank, and by key among equal ranks"
    );
    ranked
        .into_iter()
        .map(|(_, key, front)| (key, front))
        .collect()
}

/// The rank of each trie group of [`fronts_in_replay_order`], given the first
/// frontend of each group, in key order. A group whose hostname has no regex
/// label keeps its index. The groups with one, at each address, are put back
/// on their own indices sorted by the regex segments they cross, rightmost
/// first ([`regex_segments`]): a segment `segments` numbers by its number; an
/// unnumbered one, inherited from a state written by an older release, ahead
/// of every numbered one and by the first group crossing it in key order,
/// which is where that release's replay created it. Groups crossing the same
/// segments keep their key order.
///
/// Two regex segments of one trie node are then created in the order the
/// running worker holds them: the groups crossing either share every segment
/// to the right of that node, so the first groups to differ do so on these
/// two, and every group crossing the older one comes first.
fn trie_group_ranks(firsts: &[&HttpFrontend], segments: &BTreeMap<String, u64>) -> Vec<usize> {
    let mut ranks: Vec<usize> = (0..firsts.len()).collect();
    let crossed: Vec<Vec<String>> = firsts.iter().map(|front| regex_segments(front)).collect();
    let mut first_crossing: HashMap<&str, usize> = HashMap::new();
    let mut by_address: BTreeMap<SocketAddr, Vec<usize>> = BTreeMap::new();
    for (group, keys) in crossed.iter().enumerate() {
        if keys.is_empty() {
            continue;
        }
        by_address
            .entry(firsts[group].address)
            .or_default()
            .push(group);
        for key in keys {
            first_crossing.entry(key.as_str()).or_insert(group);
        }
    }
    for slots in by_address.values() {
        let mut placed = slots.to_owned();
        placed.sort_by_cached_key(|group| {
            let place: Vec<(Option<u64>, usize)> = crossed[*group]
                .iter()
                .map(|key| {
                    (
                        segments.get(key).copied(),
                        first_crossing.get(key.as_str()).copied().unwrap_or(*group),
                    )
                })
                .collect();
            (place, *group)
        });
        for (slot, group) in slots.iter().zip(placed) {
            ranks[group] = *slot;
        }
    }

    debug_assert!(
        {
            let mut sorted = ranks.to_owned();
            sorted.sort_unstable();
            sorted.into_iter().eq(0..firsts.len())
        },
        "the trie groups are ranked by a permutation of their indices"
    );
    debug_assert!(
        crossed
            .iter()
            .enumerate()
            .all(|(group, keys)| !keys.is_empty() || ranks[group] == group),
        "a trie group without a regex segment keeps its key-order place"
    );
    ranks
}

/// Give `key`, just added to the map `order` numbers, the arrival number
/// `next_order` holds, and move `next_order` past it. `others` holds the other
/// numbers that share the counter: the other protocol's frontends', and the
/// regex segments' of both protocols.
///
/// A state that holds numbers but no counter, which only a payload written
/// outside [`ConfigState::dispatch`] can be, resumes after its highest number,
/// once: a counter that numbered something is never zero again.
fn record_front_order(
    order: &mut BTreeMap<String, u64>,
    others: [&BTreeMap<String, u64>; 3],
    next_order: &mut u64,
    key: &str,
) {
    if *next_order == 0 {
        *next_order = order
            .values()
            .chain(others.into_iter().flat_map(BTreeMap::values))
            .max()
            .map_or(0, |highest| highest.saturating_add(1));
    }
    let number = *next_order;
    *next_order = number.saturating_add(1);
    let stale = order.insert(key.to_owned(), number);

    debug_assert!(
        stale.is_none_or(|stale| stale < number),
        "an added frontend is numbered after every number already given"
    );
    debug_assert!(
        *next_order > number || number == u64::MAX,
        "the counter moves past the number it gave"
    );
}

/// Forget the number of `key`, just removed from the map `order` numbers.
fn forget_front_order(order: &mut BTreeMap<String, u64>, key: &str) {
    let before = order.len();
    let forgotten = order.remove(key);
    debug_assert!(
        !order.contains_key(key),
        "a removed frontend is no longer numbered"
    );
    debug_assert_eq!(
        order.len(),
        before - usize::from(forgotten.is_some()),
        "a removal forgets one number at most"
    );
}

/// Number the regex segments the frontend stored under `key`, just added,
/// creates in the trie of its address: those `segments` does not number yet,
/// which the worker's add pushes to the end of their trie node's list
/// (`TrieNode::insert_recursive`, `crates/proto/src/router/pattern_trie.rs`). Each
/// takes the arrival number `order` gave the frontend. A segment another rule
/// crosses already has its place and keeps its number: once one segment is
/// numbered, every segment a stored trie rule crosses is
/// ([`number_inherited_segments`], [`ConfigState::check_invariants`]), so an
/// unnumbered one is crossed by this frontend alone, and no scan is needed.
/// `opened` is [`regex_segments`] of that frontend.
fn record_segments_order(
    fronts: &BTreeMap<String, HttpFrontend>,
    order: &BTreeMap<String, u64>,
    segments: &mut BTreeMap<String, u64>,
    key: &str,
    opened: &[String],
) {
    debug_assert!(
        fronts.contains_key(key) && order.contains_key(key),
        "a frontend is stored and numbered before its segments are"
    );
    let (Some(front), Some(&number)) = (fronts.get(key), order.get(key)) else {
        return;
    };
    debug_assert_eq!(
        opened,
        regex_segments(front),
        "the segments recorded are those of the frontend added"
    );
    #[cfg(debug_assertions)]
    {
        let created: HashSet<&String> = opened
            .iter()
            .filter(|segment| !segments.contains_key(*segment))
            .collect();
        if !created.is_empty() {
            debug_assert!(
                fronts
                    .iter()
                    .filter(|(other, other_front)| {
                        other.as_str() != key && other_front.address == front.address
                    })
                    .flat_map(|(_, other_front)| regex_segments(other_front))
                    .all(|segment| !created.contains(&segment)),
                "a segment no number holds is crossed by no other trie rule"
            );
        }
    }
    for segment in opened {
        segments.entry(segment.to_owned()).or_insert(number);
    }

    debug_assert!(
        opened.iter().all(|segment| segments.contains_key(segment)),
        "every segment of an added trie rule is numbered"
    );
    debug_assert!(
        opened
            .iter()
            .all(|segment| segments.get(segment).is_some_and(|own| *own <= number)),
        "a segment is numbered by the add that created it, never by a later one"
    );
}

/// Number every regex segment the trie rules of `fronts` cross, at every
/// address, in the order the replay of a state written by an older release,
/// which numbers none, creates them ([`trie_group_ranks`]): a segment comes
/// after every segment the frontends ahead of it in key order cross, and the
/// segments of one hostname rightmost first. Each takes the next arrival
/// number, ahead of every segment created after it. Called once, before the
/// first add or removal of a trie rule with a regex label touches the map
/// `segments`, still empty: an unnumbered segment is placed by the first trie
/// group crossing it, which a hostname joining or leaving it would move while
/// the worker's trie keeps the entry where it is.
fn number_inherited_segments(
    fronts: &BTreeMap<String, HttpFrontend>,
    order: &BTreeMap<String, u64>,
    segments: &mut BTreeMap<String, u64>,
    others: [&BTreeMap<String, u64>; 2],
    next_order: &mut u64,
) {
    debug_assert!(
        segments.is_empty(),
        "only a state numbering no segment holds inherited ones"
    );
    #[cfg(debug_assertions)]
    let replayed_before: Vec<String> = fronts_in_replay_order(fronts, order, segments, None)
        .into_iter()
        .map(|(key, _)| key.to_owned())
        .collect();
    for front in fronts.values() {
        for segment in regex_segments(front) {
            if !segments.contains_key(&segment) {
                record_front_order(
                    segments,
                    [order, others[0], others[1]],
                    next_order,
                    &segment,
                );
            }
        }
    }

    #[cfg(debug_assertions)]
    debug_assert_eq!(
        fronts_in_replay_order(fronts, order, segments, None)
            .into_iter()
            .map(|(key, _)| key.to_owned())
            .collect::<Vec<_>>(),
        replayed_before,
        "numbering the inherited segments moves no frontend in the replay"
    );
    debug_assert!(
        fronts
            .values()
            .flat_map(regex_segments)
            .all(|segment| segments.contains_key(&segment)),
        "every segment a stored trie rule crosses is numbered"
    );
}

/// Take the trie rules `removed`, just removed from `fronts`, off the counts
/// `rules` holds ([`ConfigState::http_regex_segment_rules`]), and forget the
/// number in `segments` of each of their regex segments no rule left crosses:
/// the worker's trie prunes a segment with the last rule below it
/// (`TrieNode::remove_recursive`, `crates/proto/src/router/pattern_trie.rs`), and one
/// created again takes the end of its node's list, where
/// [`record_segments_order`] numbers it again. Only the segments `removed`
/// crossed can have lost their last rule. A count that reaches zero is dropped,
/// so a removal costs a lookup per segment of the removed rules. Counts not
/// built yet are counted from `fronts`, once, by the first removal of a rule
/// with a regex label.
fn forget_segments_of<'a>(
    fronts: &BTreeMap<String, HttpFrontend>,
    segments: &mut BTreeMap<String, u64>,
    rules: &mut Option<HashMap<String, usize>>,
    removed: impl IntoIterator<Item = &'a HttpFrontend>,
) {
    let left: Vec<String> = removed.into_iter().flat_map(regex_segments).collect();
    if left.is_empty() {
        return;
    }
    let before = segments.len();
    let rules = match rules {
        Some(rules) => {
            for segment in &left {
                match rules.get_mut(segment) {
                    Some(count) if *count > 1 => *count -= 1,
                    Some(_) => {
                        rules.remove(segment);
                    }
                    None => debug_assert!(false, "a removed trie rule was counted on its segments"),
                }
            }
            rules
        }
        None => rules.insert(count_segment_rules(fronts.values())),
    };
    for segment in &left {
        if !rules.contains_key(segment) {
            segments.remove(segment);
        }
    }

    debug_assert!(
        segments.len() <= before && segments.len() + left.len() >= before,
        "a removal forgets the numbers of its own segments at most"
    );
    debug_assert!(
        left.iter()
            .all(|segment| segments.contains_key(segment) == rules.contains_key(segment)),
        "a segment of a removed rule keeps its number exactly while a rule crosses it"
    );
}

/// Remove every frontend of `fronts` that names `cluster_id`, and forget the
/// number of each one it removes: one `order` lookup per removed frontend, not
/// one per frontend the map keeps. Take the removed trie rules off the counts
/// `rules` holds, and forget the regex segments no remaining trie rule crosses
/// ([`forget_segments_of`]). When one of them crossed a regex segment and
/// `segments` numbers none, the removed frontends are put back, the segments a
/// state written by an older release left unnumbered are numbered
/// ([`number_inherited_segments`]), and they are removed again: a second pass,
/// paid once, where checking for them first would add a pass to every removal
/// of a cluster from a state without a regex hostname. `others` and
/// `next_order` are those [`ConfigState::add_frontend_to`] uses.
fn remove_cluster_fronts(
    fronts: &mut BTreeMap<String, HttpFrontend>,
    order: &mut BTreeMap<String, u64>,
    segments: &mut BTreeMap<String, u64>,
    rules: &mut Option<HashMap<String, usize>>,
    others: [&BTreeMap<String, u64>; 2],
    next_order: &mut u64,
    cluster_id: &str,
) {
    let (fronts_before, order_before) = (fronts.len(), order.len());
    let of_the_cluster =
        |_: &String, front: &mut HttpFrontend| front.cluster_id.as_deref() == Some(cluster_id);
    let mut extracted: Vec<(String, HttpFrontend)> =
        fronts.extract_if(.., of_the_cluster).collect();
    if segments.is_empty()
        && extracted
            .iter()
            .any(|(_, front)| !regex_segments(front).is_empty())
    {
        fronts.extend(extracted);
        number_inherited_segments(fronts, order, segments, others, next_order);
        extracted = fronts.extract_if(.., of_the_cluster).collect();
    }
    let removed = extracted.len();
    for (key, _) in &extracted {
        forget_front_order(order, key);
    }
    forget_segments_of(
        fronts,
        segments,
        rules,
        extracted.iter().map(|(_, front)| front),
    );
    debug_assert_eq!(
        fronts.len(),
        fronts_before - removed,
        "the map keeps every frontend it did not remove"
    );
    debug_assert!(
        extracted
            .iter()
            .all(|(key, front)| !fronts.contains_key(key)
                && front.cluster_id.as_deref() == Some(cluster_id)),
        "the removed frontends name the cluster and are no longer stored"
    );
    debug_assert!(
        order.len() <= order_before && order.len() + removed >= order_before,
        "the order forgets one number at most per removed frontend, and no other"
    );
}

fn domain_check(
    front_hostname: &str,
    front_path_rule: &PathRule,
    hostname: &str,
    path_prefix: &Option<String>,
) -> bool {
    if hostname != front_hostname {
        return false;
    }

    if let Some(path) = &path_prefix {
        return path == &front_path_rule.value;
    }

    true
}

/// Canonicalize a TCP frontend's ALPN list into its sorted, deduplicated set
/// representation. ALPN matching (the worker's `AlpnMatcher::OneOf` in
/// `crates/proto/src/tcp.rs`) is semantically a *set* of protocol names, not an
/// ordered list: comparing `Vec`s directly treats `["h2", "http/1.1"]` and
/// `["http/1.1", "h2"]` as distinct identities, silently admitting a
/// duplicate/overlapping frontend the worker rejects on the next fan-out
/// (sozu-proxy/sozu#1290). Used both to canonicalize a frontend for storage
/// and to canonicalize a candidate for comparison, so `TcpFrontend.alpn` is
/// always already in this form.
fn canonical_tcp_alpn(alpn: &[String]) -> Vec<String> {
    let mut alpn = alpn.to_vec();
    alpn.sort();
    alpn.dedup();
    // POST: strictly increasing (sorted, no adjacent duplicates) — the
    // single property every caller relies on to treat two canonical lists
    // as set-equal via plain `==`.
    debug_assert!(
        alpn.windows(2).all(|pair| pair[0] < pair[1]),
        "canonical_tcp_alpn must return a strictly sorted, duplicate-free list"
    );
    alpn
}

/// Identity predicate for a TCP frontend: `(address, sni, alpn)`, not the
/// whole struct -- two frontends differing only in `tags` still collide
/// here even though they compare unequal as full structs, since they'd
/// still match the exact same wire traffic. `sni` and `alpn` are expected
/// to already be in canonical form (normalized-lowercase sni, sorted+deduped
/// alpn via [`canonical_tcp_alpn`]) on both sides -- this is a plain
/// equality check, not itself a canonicalizer. Shared by
/// `add_tcp_frontend`'s duplicate check and `remove_tcp_frontend`'s
/// retain/postcondition so the three call sites can never drift apart
/// (sozu-proxy/sozu#1290).
fn tcp_frontend_matches(
    front: &TcpFrontend,
    address: SocketAddr,
    sni: &Option<String>,
    alpn: &[String],
) -> bool {
    front.address == address && front.sni == *sni && front.alpn.as_slice() == alpn
}

struct DiffMap<'a, K: Ord, V, I1, I2> {
    my_it: I1,
    other_it: I2,
    my: Option<(K, &'a V)>,
    other: Option<(K, &'a V)>,
}

//fn diff_map<'a, K:Ord, V: PartialEq>(my: &'a BTreeMap<K,V>, other: &'a BTreeMap<K,V>) -> DiffMap<'a,K,V> {
fn diff_map<
    'a,
    K: Ord,
    V: PartialEq,
    I1: Iterator<Item = (K, &'a V)>,
    I2: Iterator<Item = (K, &'a V)>,
>(
    my: I1,
    other: I2,
) -> DiffMap<'a, K, V, I1, I2> {
    DiffMap {
        my_it: my,
        other_it: other,
        my: None,
        other: None,
    }
}

enum DiffResult {
    Added,
    Removed,
    Changed,
}

// this will iterate over the keys of both iterators
// since keys are sorted, it should be easy to see which ones are in common or not
impl<'a, K: Ord, V: PartialEq, I1: Iterator<Item = (K, &'a V)>, I2: Iterator<Item = (K, &'a V)>>
    std::iter::Iterator for DiffMap<'a, K, V, I1, I2>
{
    type Item = (K, DiffResult);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.my.is_none() {
                self.my = self.my_it.next();
            }
            if self.other.is_none() {
                self.other = self.other_it.next();
            }

            match (self.my.take(), self.other.take()) {
                // there are no more elements in my_it, all the next elements in other
                // should be added
                // if other was none, we will stop the iterator there
                (None, other) => return other.map(|(k, _)| (k, DiffResult::Added)),
                // there are no more elements in other_it, all the next elements in my
                // should be removed
                (Some((k, _)), None) => return Some((k, DiffResult::Removed)),
                // element is present in my but not other
                (Some((k1, _v1)), Some((k2, v2))) if k1 < k2 => {
                    self.other = Some((k2, v2));
                    return Some((k1, DiffResult::Removed));
                }
                // element is present in other byt not in my
                (Some((k1, v1)), Some((k2, _v2))) if k1 > k2 => {
                    self.my = Some((k1, v1));
                    return Some((k2, DiffResult::Added));
                }
                (Some((k1, v1)), Some((_k2, v2))) if v1 != v2 => {
                    // key is present in both, if elements have changed
                    // return a value, otherwise go to the next key for both maps
                    return Some((k1, DiffResult::Changed));
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use rand::{RngExt, rng, seq::SliceRandom};

    use super::*;
    use crate::proto::command::{
        ClientAuthMode, CloseSessions, CountRequests, CustomHttpAnswers, HardStop, Header,
        HeaderMatchKind, HeaderPosition, HeaderPredicate, HstsConfig, ListWorkers,
        LoadBalancingParams, MetricsConfiguration, PathRuleKind, QueryCertificatesFilters,
        QueryClusterByDomain, QueryClustersHashes, QueryMaxConnectionsPerIp,
        QueryMaxConnectionsPerSubnet, QueryMetricsOptions, RedirectPolicy, RedirectScheme,
        RequestHttpFrontend, RequestTcpFrontend, RequestUdpFrontend, ReturnListenSockets,
        RulePosition, SetMetricDetail, SoftStop, Status, UdpListenerConfig,
        UpdateUdpListenerConfig, UpgradeMain,
    };

    pub(crate) fn capture_test_logs(run: impl FnOnce() + Send + 'static) -> String {
        let receiver = std::net::UdpSocket::bind("127.0.0.1:0")
            .expect("test log receiver must bind to a loopback port");
        let target = format!(
            "udp://{}",
            receiver
                .local_addr()
                .expect("test log receiver must have a local address")
        );

        std::thread::spawn(move || {
            crate::logging::Logger::init(
                "state-log-redaction-test".to_owned(),
                "info",
                &target,
                false,
                None,
                None,
                None,
            )
            .expect("test logger must initialize");
            run();
        })
        .join()
        .expect("log-producing test thread must not panic");

        receiver
            .set_nonblocking(true)
            .expect("test log receiver must become nonblocking");
        let mut output = String::new();
        let mut datagram = vec![0; 65_507];
        loop {
            match receiver.recv(&mut datagram) {
                Ok(length) => output.push_str(&String::from_utf8_lossy(&datagram[..length])),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("test log receiver failed: {error}"),
            }
        }
        assert!(!output.is_empty(), "test log capture received no datagrams");
        output
    }

    #[test]
    fn duplicate_certificate_log_redacts_names() {
        const NAME_SECRET: &str = "DUPLICATE_CERTIFICATE_NAME_SECRET_SENTINEL";

        let name = format!("{NAME_SECRET}{}", "x".repeat(4096));
        let name_len = name.len();
        let certificate = CertificateAndKey {
            certificate: include_str!("../assets/certificate.pem").to_owned(),
            key: include_str!("../assets/key.pem").to_owned(),
            certificate_chain: Vec::new(),
            versions: Vec::new(),
            names: vec![name],
        };
        let fingerprint = certificate
            .fingerprint()
            .expect("test certificate fingerprint must be computable")
            .to_string();
        let output = capture_test_logs(move || {
            let mut state = ConfigState::default();
            let add = AddCertificate {
                address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
                certificate,
                expired_at: None,
            };

            state
                .add_certificate(&add)
                .expect("first certificate insertion must succeed");
            state
                .add_certificate(&add)
                .expect("duplicate certificate insertion must be skipped");
        });

        assert!(
            !output.contains(NAME_SECRET),
            "duplicate certificate log leaked certificate name {NAME_SECRET}"
        );
        assert!(
            !output.contains(&fingerprint),
            "duplicate certificate log leaked certificate fingerprint {fingerprint}"
        );
        for metadata in [
            "fingerprint_bytes=32".to_owned(),
            "names_count=1".to_owned(),
            format!("names_bytes={name_len}"),
        ] {
            assert!(
                output.contains(&metadata),
                "duplicate certificate log omitted bounded metadata {metadata}: {output}"
            );
        }
        assert!(
            output.len() <= 512,
            "duplicate certificate log is not bounded: {} bytes",
            output.len()
        );
    }

    /// Regression for sozu-proxy/sozu#1404 (#774 surviving in a second
    /// implementation of the same verb): `replace_certificate` used to
    /// remove the old fingerprint from the address's certificate map
    /// BEFORE computing the new fingerprint, and computing it is fallible
    /// (`calculate_fingerprint` parses the PEM). A malformed
    /// `new_certificate.certificate` therefore made the `?` propagate
    /// after the old certificate was already gone, leaving the address
    /// with zero certificates. The fix must compute/insert the new
    /// certificate before removing the old one, so a failed replace is a
    /// true no-op on `self`.
    #[test]
    fn replace_certificate_with_malformed_pem_keeps_old_certificate() {
        let certificate = CertificateAndKey {
            certificate: include_str!("../assets/certificate.pem").to_owned(),
            key: include_str!("../assets/key.pem").to_owned(),
            certificate_chain: Vec::new(),
            versions: Vec::new(),
            names: Vec::new(),
        };
        let old_fingerprint = certificate
            .fingerprint()
            .expect("test certificate fingerprint must be computable");
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);

        let mut state = ConfigState::default();
        state
            .add_certificate(&AddCertificate {
                address,
                certificate,
                expired_at: None,
            })
            .expect("initial certificate insertion must succeed");

        let malformed = CertificateAndKey {
            certificate: "not a valid pem certificate".to_owned(),
            key: include_str!("../assets/key.pem").to_owned(),
            certificate_chain: Vec::new(),
            versions: Vec::new(),
            names: Vec::new(),
        };
        let error = state
            .replace_certificate(&ReplaceCertificate {
                address,
                new_certificate: malformed,
                old_fingerprint: old_fingerprint.to_string(),
                new_expired_at: None,
            })
            .expect_err("replacing with a malformed PEM must fail");
        assert!(
            matches!(error, StateError::ReplaceCertificate(_)),
            "expected StateError::ReplaceCertificate, got {error:?}"
        );

        let certificates_for_address = state
            .certificates
            .get(&SocketAddr::from(address))
            .expect("the address must still be present in the certificate map");
        assert!(
            certificates_for_address.contains_key(&old_fingerprint),
            "a failed replace must leave the original certificate in place, found {:?}",
            certificates_for_address.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            certificates_for_address.len(),
            1,
            "a failed replace must not leave the address with zero (or extra) certificates"
        );
    }

    /// When `ReplaceCertificate` resubmits the SAME PEM (an operator or
    /// ACME retry loop), the old and new fingerprints are equal.
    /// Mirrors `crates/proto/src/tls.rs`'s
    /// `replace_certificate_with_same_fingerprint_is_noop`: an
    /// unconditional "insert new, then remove old" must not delete the
    /// entry the caller meant to retain merely because old == new.
    #[test]
    fn replace_certificate_with_same_fingerprint_keeps_certificate() {
        let certificate = CertificateAndKey {
            certificate: include_str!("../assets/certificate.pem").to_owned(),
            key: include_str!("../assets/key.pem").to_owned(),
            certificate_chain: Vec::new(),
            versions: Vec::new(),
            names: Vec::new(),
        };
        let fingerprint = certificate
            .fingerprint()
            .expect("test certificate fingerprint must be computable");
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);

        let mut state = ConfigState::default();
        state
            .add_certificate(&AddCertificate {
                address,
                certificate: certificate.clone(),
                expired_at: None,
            })
            .expect("initial certificate insertion must succeed");

        state
            .replace_certificate(&ReplaceCertificate {
                address,
                new_certificate: certificate,
                old_fingerprint: fingerprint.to_string(),
                new_expired_at: None,
            })
            .expect("idempotent replace with the identical certificate must succeed");

        let certificates_for_address = state
            .certificates
            .get(&SocketAddr::from(address))
            .expect("the address must still be present in the certificate map");
        assert!(
            certificates_for_address.contains_key(&fingerprint),
            "an idempotent replace (old fingerprint == new fingerprint) must not delete \
             the entry the caller meant to retain, found {:?}",
            certificates_for_address.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            certificates_for_address.len(),
            1,
            "an idempotent replace must not change the number of stored certificates"
        );
    }

    /// `AddCertificate` resolves empty name overrides from the certificate's
    /// SAN/CN before storing the payload. `ReplaceCertificate` must preserve
    /// the same canonical form so SaveState and worker-upgrade replay rebuild
    /// exactly the state main accepted.
    #[test]
    fn replace_certificate_with_empty_names_round_trips_through_saved_state() {
        let certificate = CertificateAndKey {
            certificate: include_str!("../assets/certificate.pem").to_owned(),
            key: include_str!("../assets/key.pem").to_owned(),
            certificate_chain: Vec::new(),
            versions: Vec::new(),
            names: Vec::new(),
        };
        let fingerprint = certificate
            .fingerprint()
            .expect("test certificate fingerprint must be computable");
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let mut state = ConfigState::default();
        state
            .add_certificate(&AddCertificate {
                address,
                certificate: certificate.to_owned(),
                expired_at: None,
            })
            .expect("initial certificate insertion must succeed");
        assert!(
            !state.certificates[&SocketAddr::from(address)][&fingerprint]
                .names
                .is_empty(),
            "the fixture must expose at least one SAN or CN"
        );

        state
            .replace_certificate(&ReplaceCertificate {
                address,
                new_certificate: certificate,
                old_fingerprint: fingerprint.to_string(),
                new_expired_at: None,
            })
            .expect("same-fingerprint replacement must succeed");

        let requests = state.generate_requests();
        let mut replayed = ConfigState::default();
        for request in &requests {
            replayed
                .dispatch(request)
                .unwrap_or_else(|error| panic!("could not replay {request:?}: {error}"));
        }
        assert_eq!(
            replayed.certificates, state.certificates,
            "saved-state replay must preserve canonical certificate names"
        );
    }

    fn ordered_saved_certificates(state: &ConfigState) -> Vec<(Fingerprint, Option<i64>)> {
        state
            .generate_requests()
            .into_iter()
            .filter_map(|request| match request.request_type {
                Some(RequestType::AddCertificate(add)) => Some((
                    add.certificate
                        .fingerprint()
                        .expect("saved certificate fingerprint"),
                    add.expired_at,
                )),
                _ => None,
            })
            .collect()
    }

    fn distinct_test_certificates() -> (CertificateAndKey, CertificateAndKey) {
        (
            CertificateAndKey {
                certificate: include_str!("../../lib/assets/tests/certificate-1y.pem").to_owned(),
                key: include_str!("../../lib/assets/tests/key-1y.pem").to_owned(),
                names: vec!["shared.example.test".to_owned()],
                ..Default::default()
            },
            CertificateAndKey {
                certificate: include_str!("../../lib/assets/tests/certificate-2y.pem").to_owned(),
                key: include_str!("../../lib/assets/tests/key-2y.pem").to_owned(),
                names: vec!["shared.example.test".to_owned()],
                ..Default::default()
            },
        )
    }

    fn third_test_certificate() -> CertificateAndKey {
        CertificateAndKey {
            certificate: include_str!("../../lib/assets/tests/certificate-3.pem").to_owned(),
            key: include_str!("../../lib/assets/tests/key.pem").to_owned(),
            names: vec!["shared.example.test".to_owned()],
            ..Default::default()
        }
    }

    fn ordered_fingerprints(state: &ConfigState, address: SocketAddress) -> Vec<Fingerprint> {
        state
            .ordered_certificate_entries(address.into())
            .into_iter()
            .map(|(fingerprint, _, _)| fingerprint)
            .collect()
    }

    /// SaveState, worker bootstrap and worker upgrade all consume
    /// `generate_requests`. The request stream must retain both the explicit
    /// expiration override and the insertion order that breaks ties between
    /// certificates serving the same name.
    #[test]
    fn saved_certificate_requests_preserve_expiration_and_insertion_order() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (certificate_a, certificate_b) = distinct_test_certificates();
        let fingerprint_a = certificate_a.fingerprint().expect("fingerprint A");
        let fingerprint_b = certificate_b.fingerprint().expect("fingerprint B");
        let mut state = ConfigState::new();
        for (certificate, expired_at) in [
            (certificate_a, Some(2_100_000_000)),
            (certificate_b, Some(2_200_000_000)),
        ] {
            state
                .dispatch(
                    &RequestType::AddCertificate(AddCertificate {
                        address,
                        certificate,
                        expired_at,
                    })
                    .into(),
                )
                .expect("add certificate with expiration override");
        }

        assert_eq!(
            ordered_saved_certificates(&state),
            vec![
                (fingerprint_a, Some(2_100_000_000)),
                (fingerprint_b, Some(2_200_000_000)),
            ],
            "saved-state requests must preserve certificate order and expiration overrides"
        );

        use std::io::{Read, Seek, SeekFrom};

        let mut file = tempfile::tempfile().expect("create SaveState file");
        state
            .write_requests_to_file(&mut file)
            .expect("serialize SaveState request stream");
        file.seek(SeekFrom::Start(0))
            .expect("rewind SaveState file");
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).expect("read SaveState file");
        let (remaining, requests) = crate::parser::parse_several_requests::<WorkerRequest>(&bytes)
            .expect("parse LoadState request stream");
        assert!(remaining.is_empty(), "LoadState parser left trailing bytes");
        let mut replayed = ConfigState::new();
        for request in requests {
            replayed
                .dispatch(&request.content)
                .expect("LoadState request dispatch");
        }
        assert_eq!(
            replayed, state,
            "SaveState file parsing and LoadState dispatch must preserve all certificate metadata"
        );
    }

    /// A same-fingerprint replacement can change names, key material or the
    /// explicit expiration without changing the leaf certificate fingerprint.
    /// `diff` must emit the replacement instead of treating the common map key
    /// as unchanged.
    #[test]
    fn certificate_diff_replays_same_fingerprint_payload_and_expiration_changes() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (mut certificate, _) = distinct_test_certificates();
        certificate.names = vec!["before.example.test".to_owned()];
        let fingerprint = certificate.fingerprint().expect("fingerprint certificate");
        let mut before = ConfigState::new();
        before
            .dispatch(
                &RequestType::AddCertificate(AddCertificate {
                    address,
                    certificate: certificate.to_owned(),
                    expired_at: Some(2_100_000_000),
                })
                .into(),
            )
            .expect("add original certificate");
        let mut after = before.to_owned();
        certificate.names = vec!["after.example.test".to_owned()];
        after
            .dispatch(
                &RequestType::ReplaceCertificate(ReplaceCertificate {
                    address,
                    new_certificate: certificate,
                    old_fingerprint: fingerprint.to_string(),
                    new_expired_at: Some(2_200_000_000),
                })
                .into(),
            )
            .expect("replace same-fingerprint certificate payload");

        let diff = before.diff(&after);
        assert!(
            diff.iter().any(|request| matches!(
                request.request_type,
                Some(RequestType::ReplaceCertificate(_))
            )),
            "same-fingerprint payload/expiration changes must emit ReplaceCertificate: {diff:?}"
        );
    }

    /// Equal-expiration certificate selection uses insertion order. Two states
    /// with identical payload maps but opposite insertion order therefore need
    /// a non-empty diff that replays the target order.
    #[test]
    fn certificate_diff_replays_order_only_changes() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (certificate_a, certificate_b) = distinct_test_certificates();
        let fingerprint_a = certificate_a.fingerprint().expect("fingerprint A");
        let mut before = ConfigState::new();
        let mut after = ConfigState::new();
        for certificate in [certificate_a.to_owned(), certificate_b.to_owned()] {
            before
                .dispatch(
                    &RequestType::AddCertificate(AddCertificate {
                        address,
                        certificate,
                        expired_at: Some(2_100_000_000),
                    })
                    .into(),
                )
                .expect("add before certificate");
        }
        for certificate in [certificate_b, certificate_a] {
            after
                .dispatch(
                    &RequestType::AddCertificate(AddCertificate {
                        address,
                        certificate,
                        expired_at: Some(2_100_000_000),
                    })
                    .into(),
                )
                .expect("add after certificate");
        }

        let diff = before.diff(&after);
        assert_eq!(
            diff.len(),
            2,
            "A,B -> B,A needs only Remove(A), Add(A), not churn for B: {diff:?}"
        );
        assert!(
            matches!(
                &diff[0].request_type,
                Some(RequestType::RemoveCertificate(remove))
                    if remove.fingerprint == fingerprint_a.to_string()
            ) && matches!(
                &diff[1].request_type,
                Some(RequestType::AddCertificate(add))
                    if add.certificate.fingerprint().ok().as_ref() == Some(&fingerprint_a)
            ),
            "the minimal order-only sequence must move only certificate A to the end: {diff:?}"
        );
    }

    #[test]
    fn certificate_diff_rotates_three_entries_by_moving_only_the_suffix() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (certificate_a, certificate_b) = distinct_test_certificates();
        let certificate_c = third_test_certificate();
        let fingerprint_a = certificate_a.fingerprint().expect("fingerprint A");
        let fingerprint_b = certificate_b.fingerprint().expect("fingerprint B");
        let fingerprint_c = certificate_c.fingerprint().expect("fingerprint C");
        let build = |certificates: Vec<CertificateAndKey>| {
            let mut state = ConfigState::new();
            for certificate in certificates {
                state
                    .dispatch(
                        &RequestType::AddCertificate(AddCertificate {
                            address,
                            certificate,
                            expired_at: Some(2_100_000_000),
                        })
                        .into(),
                    )
                    .expect("add certificate");
            }
            state
        };
        let before = build(vec![
            certificate_a.to_owned(),
            certificate_b.to_owned(),
            certificate_c.to_owned(),
        ]);
        let after = build(vec![certificate_b, certificate_c, certificate_a]);

        let diff = before.diff(&after);
        assert_eq!(
            diff.len(),
            2,
            "A,B,C -> B,C,A needs only Remove(A), Add(A): {diff:?}"
        );
        assert!(
            matches!(
                &diff[0].request_type,
                Some(RequestType::RemoveCertificate(remove))
                    if remove.fingerprint == fingerprint_a.to_string()
            ) && matches!(
                &diff[1].request_type,
                Some(RequestType::AddCertificate(add))
                    if add.certificate.fingerprint().ok().as_ref() == Some(&fingerprint_a)
            ),
            "the rotation must leave B and C in place: {diff:?}"
        );
        assert!(
            diff.iter().all(|request| !matches!(
                &request.request_type,
                Some(RequestType::RemoveCertificate(remove))
                    if remove.fingerprint == fingerprint_b.to_string()
                        || remove.fingerprint == fingerprint_c.to_string()
            )),
            "B and C are the retained target prefix and must not be removed: {diff:?}"
        );

        let mut interrupted = before.to_owned();
        interrupted
            .dispatch(&diff[0])
            .expect("apply the minimal sequence's remove boundary");
        assert_ne!(
            ordered_fingerprints(&interrupted, address),
            ordered_fingerprints(&after, address),
            "the interruption point must expose a real partial state"
        );
        for request in interrupted.diff(&after) {
            interrupted
                .dispatch(&request)
                .expect("fresh diff recovers the interrupted rotation");
        }
        assert_eq!(
            ordered_fingerprints(&interrupted, address),
            vec![fingerprint_b, fingerprint_c, fingerprint_a],
            "recovery must converge on the target order and its final winner"
        );
    }

    #[test]
    fn certificate_diff_inserts_around_a_retained_entry_without_readding_new_suffix() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (certificate_a, certificate_b) = distinct_test_certificates();
        let certificate_c = third_test_certificate();
        let fingerprint_a = certificate_a.fingerprint().expect("fingerprint A");
        let fingerprint_b = certificate_b.fingerprint().expect("fingerprint B");
        let fingerprint_c = certificate_c.fingerprint().expect("fingerprint C");
        let build = |certificates: Vec<CertificateAndKey>| {
            let mut state = ConfigState::new();
            for certificate in certificates {
                state
                    .dispatch(
                        &RequestType::AddCertificate(AddCertificate {
                            address,
                            certificate,
                            expired_at: Some(2_100_000_000),
                        })
                        .into(),
                    )
                    .expect("add certificate");
            }
            state
        };
        let before = build(vec![certificate_b.to_owned()]);
        let after = build(vec![certificate_a, certificate_b, certificate_c]);

        let diff = before.diff(&after);
        assert_eq!(
            diff.len(),
            4,
            "B -> A,B,C needs Add(A), Remove(B), Add(B), Add(C): {diff:?}"
        );
        assert!(
            matches!(
                &diff[0].request_type,
                Some(RequestType::AddCertificate(add))
                    if add.certificate.fingerprint().ok().as_ref() == Some(&fingerprint_a)
            ) && matches!(
                &diff[1].request_type,
                Some(RequestType::RemoveCertificate(remove))
                    if remove.fingerprint == fingerprint_b.to_string()
            ) && matches!(
                &diff[2].request_type,
                Some(RequestType::AddCertificate(add))
                    if add.certificate.fingerprint().ok().as_ref() == Some(&fingerprint_b)
            ) && matches!(
                &diff[3].request_type,
                Some(RequestType::AddCertificate(add))
                    if add.certificate.fingerprint().ok().as_ref() == Some(&fingerprint_c)
            ),
            "new certificate C must never be removed after insertion: {diff:?}"
        );
        assert!(
            diff.iter().all(|request| !matches!(
                &request.request_type,
                Some(RequestType::RemoveCertificate(remove))
                    if remove.fingerprint == fingerprint_c.to_string()
            )),
            "the missing target suffix C is added once and never churned: {diff:?}"
        );

        let mut interrupted = before.to_owned();
        interrupted
            .dispatch(&diff[0])
            .expect("apply the inserted target prefix before interruption");
        assert_ne!(
            ordered_fingerprints(&interrupted, address),
            ordered_fingerprints(&after, address),
            "the prefix interruption must expose a real partial state"
        );
        for request in interrupted.diff(&after) {
            interrupted
                .dispatch(&request)
                .expect("fresh diff recovers the interrupted insertion sequence");
        }
        assert_eq!(
            ordered_fingerprints(&interrupted, address),
            vec![fingerprint_a, fingerprint_b, fingerprint_c],
            "recovery must converge on the target order and final winner"
        );
    }

    #[test]
    fn duplicate_certificate_add_keeps_payload_expiration_and_order() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (certificate, _) = distinct_test_certificates();
        let mut state = ConfigState::new();
        state
            .add_certificate(&AddCertificate {
                address,
                certificate: certificate.to_owned(),
                expired_at: Some(2_100_000_000),
            })
            .expect("initial certificate");
        let before = state.to_owned();
        let mut differing_retry = certificate;
        differing_retry.names = vec!["different.example.test".to_owned()];

        state
            .add_certificate(&AddCertificate {
                address,
                certificate: differing_retry,
                expired_at: Some(2_200_000_000),
            })
            .expect("duplicate fingerprint stays an accepted no-op");

        assert_eq!(
            state, before,
            "duplicate AddCertificate must be a total no-op"
        );
    }

    #[test]
    fn replacing_with_an_existing_identical_target_preserves_its_ordinal() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (certificate_a, certificate_b) = distinct_test_certificates();
        let certificate_c = third_test_certificate();
        let fingerprint_a = certificate_a.fingerprint().expect("fingerprint A");
        let fingerprint_b = certificate_b.fingerprint().expect("fingerprint B");
        let fingerprint_c = certificate_c.fingerprint().expect("fingerprint C");
        let mut state = ConfigState::new();
        for certificate in [certificate_a, certificate_b.to_owned(), certificate_c] {
            state
                .add_certificate(&AddCertificate {
                    address,
                    certificate,
                    expired_at: Some(2_100_000_000),
                })
                .expect("initial certificate");
        }

        state
            .replace_certificate(&ReplaceCertificate {
                address,
                new_certificate: certificate_b,
                old_fingerprint: fingerprint_a.to_string(),
                new_expired_at: Some(2_100_000_000),
            })
            .expect("replace A with already-stored B");

        assert_eq!(
            ordered_fingerprints(&state, address),
            vec![fingerprint_b, fingerprint_c],
            "an already-stored replacement keeps B in place while removing A"
        );
    }

    /// A private key in a certificate or in its chain is neither shown, nor saved, nor
    /// given to a worker, whichever way it came: an order, or the state of a main process
    /// that a hot upgrade replaces, which is deserialized as it is.
    ///
    /// TO SEE THIS RED: remove `keep_certificates` from `add_certificate`,
    /// `replace_certificate`, `add_https_listener` or `ConfigState::keep_certificates`.
    #[test]
    fn a_private_key_in_a_chain_does_not_enter_the_state() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (good, other) = distinct_test_certificates();
        let key = other.key.to_owned();
        let link = include_str!("../assets/certificate.pem");
        let bad = CertificateAndKey {
            certificate: format!("{key}{}", good.certificate),
            certificate_chain: vec![format!("{key}{link}")],
            ..good.to_owned()
        };
        let listener = HttpsListenerConfig {
            address,
            certificate: Some(bad.certificate.to_owned()),
            certificate_chain: bad.certificate_chain.to_owned(),
            ..Default::default()
        };
        // The hot upgrade hands over the state itself, the rest is made from it.
        let shows_the_key = |state: &ConfigState| {
            let shown = serde_json::to_string(state).expect("JSON");
            let body = key.lines().nth(1).expect("the first line of the key");
            shown.contains(body)
        };

        let mut added = ConfigState::new();
        added
            .dispatch(&RequestType::add_https_listener(listener.to_owned()).into())
            .expect("the listener");
        added
            .add_certificate(&AddCertificate {
                address,
                certificate: bad.to_owned(),
                expired_at: None,
            })
            .expect("the certificate");
        assert!(!shows_the_key(&added));

        let mut replaced = ConfigState::new();
        replaced
            .add_certificate(&AddCertificate {
                address,
                certificate: other.to_owned(),
                expired_at: None,
            })
            .expect("the certificate");
        replaced
            .replace_certificate(&ReplaceCertificate {
                address,
                new_certificate: bad.to_owned(),
                old_fingerprint: other.fingerprint().expect("a certificate").to_string(),
                new_expired_at: None,
            })
            .expect("the replacement");
        assert!(!shows_the_key(&replaced));

        let mut restored = added.to_owned();
        for certificate in restored
            .certificates
            .values_mut()
            .flat_map(HashMap::values_mut)
        {
            certificate.certificate_chain = bad.certificate_chain.to_owned();
        }
        for held in restored.https_listeners.values_mut() {
            held.certificate_chain = bad.certificate_chain.to_owned();
        }
        assert!(shows_the_key(&restored), "premise: the state shows it");
        let ignored = restored.keep_certificates();
        assert_eq!(ignored.len(), 2, "the certificate and the listener");
        assert!(ignored.iter().all(|(_, ignored)| ignored.private_keys == 1));
        let fingerprint = good.fingerprint().expect("a certificate").to_string();
        assert!(ignored[0].0.contains(&fingerprint));
        assert!(!shows_the_key(&restored));
        assert_eq!(
            restored, added,
            "a saved chain and an order give the same state"
        );
    }

    /// Three certificates that expire on the date written in the first one,
    /// which needs no override to say so.
    fn certificates_expiring_together(
        address: SocketAddress,
        first_has_an_override: bool,
    ) -> (ConfigState, i64) {
        let (certificate_a, certificate_b) = distinct_test_certificates();
        let pem = crate::certificate::parse_pem(certificate_a.certificate.as_bytes()).expect("PEM");
        let written = crate::certificate::parse_x509(&pem.contents)
            .expect("X.509")
            .validity()
            .not_after
            .timestamp();
        let mut state = ConfigState::new();
        for (certificate, expired_at) in [
            (certificate_a, first_has_an_override.then_some(written)),
            (certificate_b, Some(written)),
            (third_test_certificate(), Some(written)),
        ] {
            state
                .add_certificate(&AddCertificate {
                    address,
                    certificate,
                    expired_at,
                })
                .expect("initial certificate");
        }
        (state, written)
    }

    /// Among certificates that expire at the same time, the last one added is
    /// served, so the main process and its workers must agree on when a
    /// replacement moves one. A worker compares the expirations in effect:
    /// writing down the date the certificate carries, or erasing it, moves
    /// nothing.
    #[test]
    fn replacing_with_the_same_effective_expiration_keeps_the_certificate_in_place() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (certificate_a, _) = distinct_test_certificates();
        let (mut state, written) = certificates_expiring_together(address, false);
        let [a, b, c] = ordered_fingerprints(&state, address)
            .try_into()
            .expect("three certificates");
        let replace_by_a = |state: &mut ConfigState, old: &Fingerprint, new_expired_at| {
            state
                .replace_certificate(&ReplaceCertificate {
                    address,
                    new_certificate: certificate_a.to_owned(),
                    old_fingerprint: old.to_string(),
                    new_expired_at,
                })
                .expect("replace by A");
            assert!(
                ordered_saved_certificates(state).contains(&(a.to_owned(), new_expired_at)),
                "the override is recorded, whether it moves A or not"
            );
            ordered_fingerprints(state, address)
        };

        for new_expired_at in [Some(written), None] {
            assert_eq!(
                replace_by_a(&mut state, &a, new_expired_at),
                [a.to_owned(), b.to_owned(), c.to_owned()],
                "A replaced by itself keeps its place with {new_expired_at:?}"
            );
        }
        assert_eq!(
            replace_by_a(&mut state, &b, Some(written)),
            [a.to_owned(), c.to_owned()],
            "A keeps its place when it replaces another certificate"
        );
        assert_eq!(
            replace_by_a(&mut state, &a, Some(written + 1)),
            [c.to_owned(), a.to_owned()],
            "A with another expiration is the last one added"
        );
    }

    /// The override of a certificate is part of the state `diff` must reach,
    /// even when it repeats the date the certificate carries.
    #[test]
    fn diff_reaches_an_override_that_changes_no_expiration() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (without, _) = certificates_expiring_together(address, false);
        let (with, _) = certificates_expiring_together(address, true);

        for (from, to) in [(&without, &with), (&with, &without)] {
            let requests = from.diff(to);
            assert_eq!(requests.len(), 1, "one replacement: {requests:?}");
            assert_eq!(
                replay_diff(from, &requests).certificate_metadata,
                to.certificate_metadata
            );
        }
    }

    #[test]
    fn legacy_metadata_normalizes_once_and_the_second_replay_is_stable() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (certificate_a, certificate_b) = distinct_test_certificates();
        let mut current = ConfigState::new();
        for (certificate, expired_at) in [
            (certificate_a, Some(2_100_000_000)),
            (certificate_b, Some(2_200_000_000)),
        ] {
            current
                .add_certificate(&AddCertificate {
                    address,
                    certificate,
                    expired_at,
                })
                .expect("current certificate");
        }
        let mut legacy_json = serde_json::to_value(&current).expect("serialize current state");
        legacy_json
            .as_object_mut()
            .expect("ConfigState JSON object")
            .remove("certificate_metadata")
            .expect("current state writes certificate metadata");
        let legacy: ConfigState =
            serde_json::from_value(legacy_json).expect("legacy state without sidecar");
        assert!(legacy.certificate_metadata.is_empty());

        let mut first_replay = ConfigState::new();
        for request in legacy.generate_requests() {
            first_replay
                .dispatch(&request)
                .expect("legacy request stream replays");
        }
        assert_eq!(
            first_replay.certificate_metadata,
            legacy.normalized_certificate_metadata(),
            "the first replay records deterministic fallback ordinals"
        );
        assert_ne!(
            first_replay, legacy,
            "normalization is semantic state and must not be hidden from PartialEq"
        );

        let mut second_replay = ConfigState::new();
        for request in first_replay.generate_requests() {
            second_replay
                .dispatch(&request)
                .expect("normalized request stream replays");
        }
        assert_eq!(
            second_replay, first_replay,
            "a second replay of normalized metadata must be byte/PartialEq stable"
        );
        assert_eq!(
            serde_json::to_value(&second_replay).expect("serialize second replay"),
            serde_json::to_value(&first_replay).expect("serialize first replay"),
            "the derived next-order cache must not affect serialized state"
        );
    }

    /// A 2.3.1 state: HTTPS listener, two clusters with frontends and backends,
    /// two certificates with explicit expirations, and no serialized
    /// `certificate_metadata` sidecar.
    fn legacy_state_with_certificates() -> (ConfigState, SocketAddress) {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (certificate_a, certificate_b) = distinct_test_certificates();
        let mut current = ConfigState::new();
        current
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(address)).into())
            .expect("https listener");
        for cluster_id in ["cluster_1", "cluster_2"] {
            current
                .dispatch(
                    &RequestType::AddCluster(Cluster {
                        cluster_id: cluster_id.to_owned(),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("cluster");
            current
                .dispatch(
                    &RequestType::AddBackend(AddBackend {
                        cluster_id: cluster_id.to_owned(),
                        backend_id: format!("{cluster_id}-0"),
                        address: SocketAddress::new_v4(127, 0, 0, 1, 9000),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("backend");
            current
                .dispatch(
                    &RequestType::AddHttpsFrontend(RequestHttpFrontend {
                        cluster_id: Some(cluster_id.to_owned()),
                        hostname: format!("{cluster_id}.example.test"),
                        path: PathRule::prefix(String::from("/")),
                        address,
                        position: RulePosition::Tree.into(),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("frontend");
        }
        for (certificate, expired_at) in [
            (certificate_a, Some(2_100_000_000)),
            (certificate_b, Some(2_200_000_000)),
        ] {
            current
                .add_certificate(&AddCertificate {
                    address,
                    certificate,
                    expired_at,
                })
                .expect("certificate");
        }
        let mut json = serde_json::to_value(&current).expect("serialize current state");
        json.as_object_mut()
            .expect("ConfigState JSON object")
            .remove("certificate_metadata")
            .expect("current state writes certificate metadata");
        let legacy: ConfigState = serde_json::from_value(json).expect("legacy state");
        assert!(legacy.certificate_metadata.is_empty());
        (legacy, address)
    }

    fn replay_diff(from: &ConfigState, requests: &[Request]) -> ConfigState {
        let mut replayed = from.clone();
        for request in requests {
            replayed.dispatch(request).expect("diff request replays");
        }
        replayed
    }

    #[test]
    fn diff_of_legacy_state_without_metadata_tolerates_a_listener_change() {
        let (legacy, address) = legacy_state_with_certificates();
        let mut desired = legacy.clone();
        desired
            .https_listeners
            .get_mut(&ListenerKey::from(address))
            .expect("listener")
            .front_timeout = 61;

        let requests = legacy.diff(&desired);

        assert!(!requests.is_empty(), "a listener change emits requests");
        assert!(
            requests.iter().all(|request| !matches!(
                request.request_type,
                Some(
                    RequestType::AddCertificate(_)
                        | RequestType::RemoveCertificate(_)
                        | RequestType::ReplaceCertificate(_)
                )
            )),
            "retained certificates are not re-sent"
        );
        let replayed = replay_diff(&legacy, &requests);
        assert_eq!(replayed.https_listeners, desired.https_listeners);
        assert_eq!(replayed.certificates, desired.certificates);
        assert_eq!(replayed.https_fronts, legacy.https_fronts);
        assert_eq!(replayed.backends, legacy.backends);
        assert_eq!(
            replayed.normalized_certificate_metadata(),
            desired.normalized_certificate_metadata()
        );
    }

    #[test]
    fn diff_of_legacy_state_without_metadata_tolerates_unrelated_removals() {
        let (legacy, address) = legacy_state_with_certificates();
        let mut desired = legacy.clone();
        desired
            .dispatch(
                &RequestType::RemoveBackend(RemoveBackend {
                    cluster_id: "cluster_2".to_owned(),
                    backend_id: "cluster_2-0".to_owned(),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 9000),
                })
                .into(),
            )
            .expect("remove backend");
        desired
            .dispatch(
                &RequestType::RemoveHttpsFrontend(RequestHttpFrontend {
                    cluster_id: Some("cluster_2".to_owned()),
                    hostname: "cluster_2.example.test".to_owned(),
                    path: PathRule::prefix(String::from("/")),
                    address,
                    position: RulePosition::Tree.into(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("remove frontend");

        let requests = legacy.diff(&desired);

        assert_eq!(requests.len(), 2, "exactly the two removals: {requests:?}");
        let replayed = replay_diff(&legacy, &requests);
        assert_eq!(replayed.certificates, legacy.certificates);
        assert_eq!(replayed.https_fronts, desired.https_fronts);
        assert_eq!(
            replayed.backends.get("cluster_1"),
            legacy.backends.get("cluster_1"),
            "the unaffected cluster keeps its backend"
        );
        assert!(
            replayed
                .backends
                .get("cluster_2")
                .is_none_or(|backends| backends.is_empty())
        );
        assert_eq!(
            replayed.normalized_certificate_metadata(),
            desired.normalized_certificate_metadata()
        );
    }

    /// Normalizing a legacy sidecar must not hide explicit differences: a
    /// different `expired_at` or insertion order is still a certificate
    /// operation.
    #[test]
    fn diff_still_reports_explicit_metadata_differences() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let (certificate_a, certificate_b) = distinct_test_certificates();
        let build = |first: (&CertificateAndKey, u64), second: (&CertificateAndKey, u64)| {
            let mut state = ConfigState::new();
            for (certificate, expired_at) in [first, second] {
                state
                    .add_certificate(&AddCertificate {
                        address,
                        certificate: certificate.clone(),
                        expired_at: Some(expired_at as i64),
                    })
                    .expect("certificate");
            }
            state
        };
        let base = build(
            (&certificate_a, 2_100_000_000),
            (&certificate_b, 2_200_000_000),
        );
        let other_expiry = build(
            (&certificate_a, 2_100_000_000),
            (&certificate_b, 2_300_000_000),
        );
        let other_order = build(
            (&certificate_b, 2_200_000_000),
            (&certificate_a, 2_100_000_000),
        );

        assert_ne!(
            base.normalized_certificate_metadata(),
            other_expiry.normalized_certificate_metadata(),
            "expired_at survives normalization"
        );
        assert_ne!(
            base.normalized_certificate_metadata(),
            other_order.normalized_certificate_metadata(),
            "insertion order survives normalization"
        );
        for other in [&other_expiry, &other_order] {
            let requests = base.diff(other);
            assert!(
                requests.iter().any(|request| matches!(
                    request.request_type,
                    Some(
                        RequestType::AddCertificate(_)
                            | RequestType::RemoveCertificate(_)
                            | RequestType::ReplaceCertificate(_)
                    )
                )),
                "an explicit metadata difference yields certificate operations"
            );
            let replayed = replay_diff(&base, &requests);
            assert_eq!(
                replayed.normalized_certificate_metadata(),
                other.normalized_certificate_metadata()
            );
        }
    }

    #[test]
    fn legacy_reader_ignores_current_certificate_metadata_but_keeps_material() {
        #[derive(serde::Deserialize)]
        struct LegacyConfigStateMirror {
            certificates: HashMap<SocketAddr, HashMap<Fingerprint, CertificateAndKey>>,
        }

        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let socket_address: SocketAddr = address.into();
        let (certificate, _) = distinct_test_certificates();
        let fingerprint = certificate.fingerprint().expect("fingerprint");
        let mut current = ConfigState::new();
        current
            .add_certificate(&AddCertificate {
                address,
                certificate: certificate.to_owned(),
                expired_at: Some(2_100_000_000),
            })
            .expect("current certificate");

        let legacy: LegacyConfigStateMirror = serde_json::from_value(
            serde_json::to_value(&current).expect("serialize current ConfigState"),
        )
        .expect("an old serde reader must ignore the unknown metadata field");

        assert_eq!(
            legacy.certificates[&socket_address][&fingerprint], certificate,
            "new-to-old JSON remains syntactically readable, with metadata intentionally lost"
        );
    }

    #[test]
    fn malformed_legacy_metadata_is_unchanged_on_refusal_then_normalized_on_success() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let socket_address: SocketAddr = address.into();
        let (certificate_a, certificate_b) = distinct_test_certificates();
        let fingerprint_a = certificate_a.fingerprint().expect("fingerprint A");
        let fingerprint_b = certificate_b.fingerprint().expect("fingerprint B");
        let mut state = ConfigState::new();
        state.certificates.insert(
            socket_address,
            HashMap::from([(fingerprint_a.to_owned(), certificate_a)]),
        );
        state.certificate_metadata.insert(
            socket_address,
            CertificateMetadataIndex {
                entries: HashMap::from([
                    (
                        fingerprint_a,
                        CertificateMetadata {
                            expired_at: Some(2_100_000_000),
                            insertion_order: 7,
                        },
                    ),
                    (
                        Fingerprint(vec![0xff]),
                        CertificateMetadata {
                            expired_at: Some(9),
                            insertion_order: 7,
                        },
                    ),
                ]),
                next_order: None,
            },
        );
        let before = state.to_owned();

        let error = state.add_certificate(&AddCertificate {
            address,
            certificate: CertificateAndKey {
                certificate: "not PEM".to_owned(),
                ..Default::default()
            },
            expired_at: None,
        });
        assert!(error.is_err(), "malformed certificate must be refused");
        assert_eq!(
            state, before,
            "a refusal must not normalize or mutate legacy state"
        );

        state
            .add_certificate(&AddCertificate {
                address,
                certificate: certificate_b,
                expired_at: Some(2_200_000_000),
            })
            .expect("valid mutation normalizes legacy metadata");
        let metadata = &state.certificate_metadata[&socket_address].entries;
        assert_eq!(metadata.len(), 2, "orphan metadata must be pruned");
        assert_eq!(metadata[&fingerprint_b].insertion_order, 1);
        assert_eq!(
            metadata
                .values()
                .map(|entry| entry.insertion_order)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([0, 1]),
            "normalized ordinals must be unique and contiguous"
        );
    }

    /// Found while adding certificate coverage to `check_invariants` for
    /// sozu-proxy/sozu#1404: `remove_certificate` removed the fingerprint
    /// from the address's inner map but never evicted the address key
    /// itself, so removing an address's LAST certificate through the
    /// ordinary, successful `AddCertificate` + `RemoveCertificate` sequence
    /// left a dangling `self.certificates[address] == {}` entry. That
    /// leftover is not merely untidy: `generate_requests` (`produce_initial_state`
    /// / `SaveState` / worker bootstrap / hot upgrade) skips an empty bucket
    /// when emitting `AddCertificate` requests, so replaying those requests
    /// into a fresh `ConfigState` never recreates the entry -- it already
    /// broke `generate_requests`'s own round-trip debug_assert before this
    /// fix. Mirrors the `name_fingerprint_idx` empty-entry leak
    /// `CertificateResolver::remove_certificate` (`crates/proto/src/tls.rs`) was
    /// fixed for in #1202.
    #[test]
    fn remove_certificate_evicts_the_address_when_its_last_certificate_is_removed() {
        let certificate = CertificateAndKey {
            certificate: include_str!("../assets/certificate.pem").to_owned(),
            key: include_str!("../assets/key.pem").to_owned(),
            certificate_chain: Vec::new(),
            versions: Vec::new(),
            names: Vec::new(),
        };
        let fingerprint = certificate
            .fingerprint()
            .expect("test certificate fingerprint must be computable");
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);

        let mut state = ConfigState::default();
        state
            .add_certificate(&AddCertificate {
                address,
                certificate,
                expired_at: None,
            })
            .expect("initial certificate insertion must succeed");

        state
            .remove_certificate(&RemoveCertificate {
                address,
                fingerprint: fingerprint.to_string(),
            })
            .expect("removing the only certificate must succeed");

        assert!(
            !state.certificates.contains_key(&SocketAddr::from(address)),
            "removing an address's last certificate must evict the address key too, \
             found {:?}",
            state.certificates.get(&SocketAddr::from(address))
        );

        // Regression proof for the round-trip this leak broke: this is the
        // live path SaveState / worker bootstrap / hot upgrade use, and it
        // carries its own debug_assert that a fresh replay reproduces `self`.
        let _ = state.produce_initial_state();
    }

    /// Found alongside the `remove_certificate` leak above, same
    /// investigation (sozu-proxy/sozu#1404): `add_certificate` computed
    /// `add.certificate.fingerprint()` (parses PEM only) and THEN called
    /// `self.certificates.entry(address).or_default()` -- unconditionally
    /// materialising a bucket for the address, including a brand-new one --
    /// BEFORE the second fallible step, `apply_overriding_names`, which
    /// additionally parses full X.509 when `names` is empty. Valid PEM
    /// armor wrapping invalid X.509 DER content therefore left a dangling
    /// empty bucket for a previously-absent address on a REJECTED add,
    /// violating the same "a rejected dispatch must be a true no-op"
    /// contract `replace_certificate`'s ordering bug violated.
    #[test]
    fn add_certificate_with_valid_pem_armor_but_invalid_x509_leaves_no_bucket() {
        // Valid PEM framing (base64 of arbitrary bytes), but the decoded
        // bytes are not a valid X.509 DER structure.
        let junk_pem = "-----BEGIN CERTIFICATE-----\n\
             dGhpcyBpcyBub3QgYSB2YWxpZCB4NTA5IGRlciBzdHJ1Y3R1cmUgYXQgYWxsLCBq\n\
             dXN0IGZpbGxlciBieXRlcyBwYWRkZWQgb3V0\n\
             -----END CERTIFICATE-----\n";
        let certificate = CertificateAndKey {
            certificate: junk_pem.to_owned(),
            key: include_str!("../assets/key.pem").to_owned(),
            certificate_chain: Vec::new(),
            versions: Vec::new(),
            names: Vec::new(),
        };
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);

        let mut state = ConfigState::default();
        assert!(
            !state.certificates.contains_key(&SocketAddr::from(address)),
            "the address must be absent before the add attempt"
        );

        let error = state
            .add_certificate(&AddCertificate {
                address,
                certificate,
                expired_at: None,
            })
            .expect_err("valid PEM armor around invalid X.509 content must be rejected");
        assert!(
            matches!(error, StateError::AddCertificate(_)),
            "expected StateError::AddCertificate, got {error:?}"
        );

        assert!(
            !state.certificates.contains_key(&SocketAddr::from(address)),
            "a rejected add_certificate must leave no bucket for a previously-absent address, \
             found {:?}",
            state.certificates.get(&SocketAddr::from(address))
        );
    }

    #[test]
    fn frontend_state_error_redacts_display_key() {
        const HOSTNAME_SECRET: &str = "STATE_ERROR_HOSTNAME_SECRET_SENTINEL";
        const PATH_SECRET: &str = "STATE_ERROR_PATH_SECRET_SENTINEL";
        const METHOD_SECRET: &str = "STATE_ERROR_METHOD_SECRET_SENTINEL";

        let long_value = |marker: &str| format!("{marker}{}", "x".repeat(4096));
        let front = RequestHttpFrontend {
            cluster_id: Some("cluster".to_owned()),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
            hostname: long_value(HOSTNAME_SECRET),
            path: PathRule {
                kind: PathRuleKind::Prefix as i32,
                value: long_value(PATH_SECRET),
            },
            method: Some(long_value(METHOD_SECRET)),
            position: RulePosition::Tree as i32,
            tags: BTreeMap::new(),
            redirect: None,
            redirect_scheme: None,
            redirect_template: None,
            rewrite_host: None,
            rewrite_path: None,
            rewrite_port: None,
            required_auth: None,
            headers: Vec::new(),
            hsts: None,
            header_predicates: Vec::new(),
            answer_status: None,
            priority: None,
            weighted_clusters: Vec::new(),
        };
        let mut state = ConfigState::default();
        state
            .add_http_frontend(&front)
            .expect("first frontend insertion must succeed");
        assert!(
            state
                .http_fronts
                .keys()
                .next()
                .expect("raw state key must be retained")
                .contains(HOSTNAME_SECRET),
            "state storage must retain the raw operator-facing frontend key"
        );

        let error = state
            .add_http_frontend(&front)
            .expect_err("duplicate frontend insertion must return StateError::Exists");
        let raw_frontend_key = front.to_string();
        match &error {
            StateError::Exists { id, .. } => assert_eq!(
                id, &raw_frontend_key,
                "StateError must preserve the public raw frontend identifier"
            ),
            other => panic!("expected StateError::Exists, got {other:?}"),
        }
        for (label, output) in [
            ("Display", error.to_string()),
            ("Debug", format!("{error:?}")),
        ] {
            for secret in [HOSTNAME_SECRET, PATH_SECRET, METHOD_SECRET] {
                assert!(
                    !output.contains(secret),
                    "StateError {label} leaked frontend marker {secret}"
                );
            }
            let metadata = format!("id_bytes={}", raw_frontend_key.len());
            assert!(
                output.contains(&metadata),
                "StateError {label} omitted bounded metadata {metadata}: {output}"
            );
            assert!(
                output.len() <= 512,
                "StateError {label} output is not bounded: {} bytes",
                output.len()
            );
        }
    }

    #[test]
    fn state_error_formatting_bounds_every_string_bearing_variant() {
        const SECRET: &str = "STATE_ERROR_VARIANT_SECRET_SENTINEL";

        let long_value = || format!("{SECRET}{}", "x".repeat(4096));
        let errors = [
            StateError::NotFound {
                kind: ObjectKind::Backend,
                id: long_value(),
            },
            StateError::Exists {
                kind: ObjectKind::Cluster,
                id: long_value(),
            },
            StateError::ClusterNotFound {
                kind: ObjectKind::Backend,
                cluster_id: long_value(),
            },
            StateError::AddCertificate(CertificateError::ParsePEMCertificate(long_value())),
            StateError::RemoveCertificate(long_value()),
            StateError::ReplaceCertificate(long_value()),
            StateError::FrontendConversion {
                frontend: long_value(),
                error: long_value(),
            },
            StateError::FileError(std::io::Error::other(long_value())),
            StateError::InvalidTcpFrontend {
                address: "127.0.0.1:443"
                    .parse()
                    .expect("test TCP frontend address must parse"),
                reason: long_value(),
            },
            StateError::UdpFrontendAddressTaken {
                address: "127.0.0.1:5353"
                    .parse()
                    .expect("test UDP frontend address must parse"),
                cluster_id: long_value().into(),
                current_cluster_id: long_value().into(),
                current_tags: BTreeMap::from([(long_value(), long_value())]),
            },
        ];

        for error in errors {
            for (label, output) in [
                ("Display", error.to_string()),
                ("Debug", format!("{error:?}")),
            ] {
                assert!(
                    !output.contains(SECRET),
                    "StateError {label} leaked a string-bearing variant: {output}"
                );
                assert!(
                    output.len() <= 512,
                    "StateError {label} is not bounded: {} bytes",
                    output.len()
                );
            }
        }
    }

    #[test]
    fn tcp_frontend_not_found_error_retains_the_raw_identity() {
        const TCP_SECRET: &str = "STATE_ERROR_TCP_IDENTITY_SECRET_SENTINEL";

        let long_value = |suffix: &str| format!("{TCP_SECRET}_{suffix}{}", "x".repeat(1024));
        let frontend = RequestTcpFrontend {
            cluster_id: long_value("cluster"),
            address: SocketAddress::new_v4(127, 0, 0, 1, 443),
            tags: BTreeMap::from([(long_value("tag-key"), long_value("tag-value"))]),
            sni: Some(long_value("sni")),
            alpn: vec![long_value("alpn")],
        };
        let error = ConfigState::default()
            .remove_tcp_frontend(&frontend)
            .expect_err("removing from a missing cluster must return StateError::NotFound");

        match &error {
            StateError::NotFound { id, .. } => assert!(
                id.contains(TCP_SECRET),
                "StateError must retain the raw TCP frontend identity: {id}"
            ),
            other => panic!("expected StateError::NotFound, got {other:?}"),
        }
        for output in [error.to_string(), format!("{error:?}")] {
            assert!(
                !output.contains(TCP_SECRET),
                "StateError formatting leaked the retained TCP identity: {output}"
            );
            assert!(
                output.len() <= 512,
                "StateError formatting is not bounded: {} bytes",
                output.len()
            );
        }
    }

    #[test]
    fn retained_state_debug_redacts_http_frontend_and_collection_data() {
        const CLUSTER_SECRET: &str = "RETAINED_CLUSTER_SECRET_SENTINEL";
        const HOSTNAME_SECRET: &str = "RETAINED_HOSTNAME_SECRET_SENTINEL";
        const PATH_SECRET: &str = "RETAINED_PATH_SECRET_SENTINEL";
        const METHOD_SECRET: &str = "RETAINED_METHOD_SECRET_SENTINEL";
        const TAG_KEY_SECRET: &str = "RETAINED_TAG_KEY_SECRET_SENTINEL";
        const TAG_VALUE_SECRET: &str = "RETAINED_TAG_VALUE_SECRET_SENTINEL";
        const REDIRECT_TEMPLATE_SECRET: &str = "RETAINED_REDIRECT_TEMPLATE_SECRET_SENTINEL";
        const REWRITE_HOST_SECRET: &str = "RETAINED_REWRITE_HOST_SECRET_SENTINEL";
        const REWRITE_PATH_SECRET: &str = "RETAINED_REWRITE_PATH_SECRET_SENTINEL";
        const HEADER_KEY_SECRET: &str = "RETAINED_HEADER_KEY_SECRET_SENTINEL";
        const HEADER_VALUE_SECRET: &str = "RETAINED_HEADER_VALUE_SECRET_SENTINEL";
        const REQUEST_COUNT_SECRET: &str = "RETAINED_REQUEST_COUNT_SECRET_SENTINEL";

        let long_value = |marker: &str| format!("{marker}{}", "x".repeat(4096));
        let request = RequestHttpFrontend {
            cluster_id: Some(long_value(CLUSTER_SECRET)),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
            hostname: long_value(HOSTNAME_SECRET),
            path: PathRule {
                kind: PathRuleKind::Regex as i32,
                value: long_value(PATH_SECRET),
            },
            method: Some(long_value(METHOD_SECRET)),
            position: RulePosition::Tree as i32,
            tags: BTreeMap::from([(long_value(TAG_KEY_SECRET), long_value(TAG_VALUE_SECRET))]),
            redirect: Some(RedirectPolicy::PermanentRedirect as i32),
            redirect_scheme: Some(RedirectScheme::UseHttps as i32),
            redirect_template: Some(long_value(REDIRECT_TEMPLATE_SECRET)),
            rewrite_host: Some(long_value(REWRITE_HOST_SECRET)),
            rewrite_path: Some(long_value(REWRITE_PATH_SECRET)),
            rewrite_port: Some(9443),
            required_auth: Some(true),
            headers: vec![Header {
                position: HeaderPosition::Both as i32,
                key: long_value(HEADER_KEY_SECRET),
                val: long_value(HEADER_VALUE_SECRET),
            }],
            hsts: Some(HstsConfig {
                enabled: Some(true),
                max_age: Some(31_536_000),
                include_subdomains: Some(true),
                preload: Some(false),
                force_replace_backend: Some(true),
            }),
            header_predicates: Vec::new(),
            answer_status: None,
            priority: None,
            weighted_clusters: Vec::new(),
        };
        let retained = request
            .clone()
            .to_frontend()
            .expect("adversarial frontend must convert");
        let retained_debug = format!("{retained:?}");

        let mut state = ConfigState::default();
        state
            .dispatch(&RequestType::AddHttpFrontend(request).into())
            .expect("adversarial frontend must be retained");
        state
            .request_counts
            .insert(long_value(REQUEST_COUNT_SECRET), 7);
        let retained_key = state
            .http_fronts
            .keys()
            .next()
            .expect("dispatch must retain the frontend's Display key");
        assert!(retained_key.contains(HOSTNAME_SECRET));
        assert!(retained_key.contains(PATH_SECRET));
        assert!(retained_key.contains(METHOD_SECRET));
        let state_debug = format!("{state:?}");

        let secrets = [
            CLUSTER_SECRET,
            HOSTNAME_SECRET,
            PATH_SECRET,
            METHOD_SECRET,
            TAG_KEY_SECRET,
            TAG_VALUE_SECRET,
            REDIRECT_TEMPLATE_SECRET,
            REWRITE_HOST_SECRET,
            REWRITE_PATH_SECRET,
            HEADER_KEY_SECRET,
            HEADER_VALUE_SECRET,
            REQUEST_COUNT_SECRET,
        ];
        for (label, output) in [
            ("HttpFrontend", &retained_debug),
            ("ConfigState", &state_debug),
        ] {
            for secret in secrets {
                assert!(
                    !output.contains(secret),
                    "{label} Debug leaked retained marker {secret}"
                );
            }
            assert!(
                output.len() <= 2048,
                "{label} Debug output is not bounded: {} bytes",
                output.len()
            );
        }

        for metadata in [
            format!("cluster_id_len: Some({})", long_value(CLUSTER_SECRET).len()),
            "address: 127.0.0.1:8443".to_owned(),
            format!("hostname_len: {}", long_value(HOSTNAME_SECRET).len()),
            "path_kind: 1".to_owned(),
            format!("path_len: {}", long_value(PATH_SECRET).len()),
            format!("method_len: Some({})", long_value(METHOD_SECRET).len()),
            "position: Tree".to_owned(),
            "tags_count: Some(1)".to_owned(),
            format!(
                "tags_len: Some({})",
                long_value(TAG_KEY_SECRET).len() + long_value(TAG_VALUE_SECRET).len()
            ),
            "redirect: Some(4)".to_owned(),
            "redirect_scheme: Some(2)".to_owned(),
            format!(
                "redirect_template_len: Some({})",
                long_value(REDIRECT_TEMPLATE_SECRET).len()
            ),
            format!(
                "rewrite_host_len: Some({})",
                long_value(REWRITE_HOST_SECRET).len()
            ),
            format!(
                "rewrite_path_len: Some({})",
                long_value(REWRITE_PATH_SECRET).len()
            ),
            "rewrite_port: Some(9443)".to_owned(),
            "required_auth: Some(true)".to_owned(),
            "headers_count: 1".to_owned(),
            format!(
                "headers_len: {}",
                long_value(HEADER_KEY_SECRET).len() + long_value(HEADER_VALUE_SECRET).len()
            ),
            "hsts: Some(HstsConfig".to_owned(),
        ] {
            assert!(
                retained_debug.contains(&metadata),
                "HttpFrontend Debug omitted safe metadata {metadata}: {retained_debug}"
            );
        }
        for metadata in [
            "http_frontends_count: 1",
            "backends_count: 0",
            "tcp_frontends_count: 0",
            "udp_frontends_count: 0",
            "certificates_count: 0",
            "request_counts_count: 2",
        ] {
            assert!(
                state_debug.contains(metadata),
                "ConfigState Debug omitted count metadata {metadata}: {state_debug}"
            );
        }
    }

    /// A backend belongs to its cluster (`ConfigState::add_backend`): add
    /// the clusters a test's backends name before them.
    fn add_clusters(state: &mut ConfigState, cluster_ids: &[&str]) {
        for cluster_id in cluster_ids {
            state
                .dispatch(
                    &RequestType::AddCluster(Cluster {
                        cluster_id: cluster_id.to_string(),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("Could not add the test cluster");
        }
    }

    #[test]
    fn serialize() {
        let mut state: ConfigState = Default::default();
        add_clusters(&mut state, &["cluster_1", "cluster_2"]);
        state
            .dispatch(
                &RequestType::AddHttpFrontend(RequestHttpFrontend {
                    cluster_id: Some(String::from("cluster_1")),
                    hostname: String::from("lolcatho.st:8080"),
                    path: PathRule::prefix(String::from("/")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    position: RulePosition::Tree.into(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddHttpFrontend(RequestHttpFrontend {
                    cluster_id: Some(String::from("cluster_2")),
                    hostname: String::from("test.local"),
                    path: PathRule::prefix(String::from("/abc")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    position: RulePosition::Pre.into(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-0"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-1"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 1027),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_2"),
                    backend_id: String::from("cluster_2-0"),
                    address: SocketAddress::new_v4(192, 167, 1, 2, 1026),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-3"),
                    address: SocketAddress::new_v4(192, 168, 1, 3, 1027),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::RemoveBackend(RemoveBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-3"),
                    address: SocketAddress::new_v4(192, 168, 1, 3, 1027),
                })
                .into(),
            )
            .expect("Could not execute request");

        /*
        let encoded = state.encode();
        println!("serialized:\n{}", encoded);

        let new_state: Option<HttpProxy> = decode_str(&encoded);
        println!("deserialized:\n{:?}", new_state);
        assert_eq!(new_state, Some(state));
        */
        //assert!(false);
    }

    #[test]
    fn diff() {
        let mut state: ConfigState = Default::default();
        add_clusters(&mut state, &["cluster_1", "cluster_2"]);
        state
            .dispatch(
                &RequestType::AddHttpFrontend(RequestHttpFrontend {
                    cluster_id: Some(String::from("cluster_1")),
                    hostname: String::from("lolcatho.st:8080"),
                    path: PathRule::prefix(String::from("/")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    position: RulePosition::Post.into(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddHttpFrontend(RequestHttpFrontend {
                    cluster_id: Some(String::from("cluster_2")),
                    hostname: String::from("test.local"),
                    path: PathRule::prefix(String::from("/abc")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-0"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-1"),
                    address: SocketAddress::new_v4(127, 0, 0, 2, 1027),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_2"),
                    backend_id: String::from("cluster_2-0"),
                    address: SocketAddress::new_v4(192, 167, 1, 2, 1026),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("cluster_2"),
                    sticky_session: true,
                    https_redirect: true,
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");

        let mut state2: ConfigState = Default::default();
        add_clusters(&mut state2, &["cluster_1"]);
        state2
            .dispatch(
                &RequestType::AddHttpFrontend(RequestHttpFrontend {
                    cluster_id: Some(String::from("cluster_1")),
                    hostname: String::from("lolcatho.st:8080"),
                    path: PathRule::prefix(String::from("/")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    position: RulePosition::Post.into(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state2
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-0"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state2
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-1"),
                    address: SocketAddress::new_v4(127, 0, 0, 2, 1027),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state2
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-2"),
                    address: SocketAddress::new_v4(127, 0, 0, 2, 1028),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state2
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("cluster_3"),
                    sticky_session: false,
                    https_redirect: false,
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");

        // `cluster_2` is gone from `state2`: its `RemoveCluster` also removes
        // its frontend and its backend, so the diff emits no separate
        // `RemoveHttpFrontend`/`RemoveBackend` for them.
        let e: Vec<Request> = vec![
            RequestType::AddBackend(AddBackend {
                cluster_id: String::from("cluster_1"),
                backend_id: String::from("cluster_1-2"),
                address: SocketAddress::new_v4(127, 0, 0, 2, 1028),
                load_balancing_parameters: Some(LoadBalancingParams::default()),
                ..Default::default()
            })
            .into(),
            RequestType::RemoveCluster(String::from("cluster_2")).into(),
            RequestType::AddCluster(Cluster {
                cluster_id: String::from("cluster_3"),
                sticky_session: false,
                https_redirect: false,
                ..Default::default()
            })
            .into(),
        ];
        let expected_diff: HashSet<&Request> = HashSet::from_iter(e.iter());

        let d = state.diff(&state2);
        let diff = HashSet::from_iter(d.iter());
        println!("diff requests:\n{diff:#?}\n");
        println!("expected diff requests:\n{expected_diff:#?}\n");

        let hash1 = state.hash_state();
        let hash2 = state2.hash_state();
        let mut state3 = state.clone();
        state3
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-2"),
                    address: SocketAddress::new_v4(127, 0, 0, 2, 1028),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        let hash3 = state3.hash_state();
        println!("state 1 hashes: {hash1:#?}");
        println!("state 2 hashes: {hash2:#?}");
        println!("state 3 hashes: {hash3:#?}");

        assert_eq!(diff, expected_diff);
    }

    /// One cluster per id in `cluster_ids`, each owning one object of every
    /// kind a cluster can own: an HTTP, an HTTPS, a TCP and a UDP frontend,
    /// and a backend. Every state also carries a deny route
    /// (`cluster_id: None`) on `cascade_a`'s hostname, which belongs to no
    /// cluster and must outlive the removal of `cascade_a`.
    fn state_with_clusters_owning_every_object_kind(cluster_ids: &[&str]) -> ConfigState {
        let mut state = ConfigState::new();
        for cluster_id in cluster_ids {
            let port = match *cluster_id {
                "cascade_a" => 9200,
                "cascade_b" => 9300,
                other => panic!("no test ports reserved for {other}"),
            };
            let requests: Vec<Request> = vec![
                RequestType::AddCluster(Cluster {
                    cluster_id: cluster_id.to_string(),
                    ..Default::default()
                })
                .into(),
                RequestType::AddHttpFrontend(RequestHttpFrontend {
                    cluster_id: Some(cluster_id.to_string()),
                    hostname: format!("{cluster_id}.test"),
                    path: PathRule::prefix(String::from("/")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    ..Default::default()
                })
                .into(),
                RequestType::AddHttpsFrontend(RequestHttpFrontend {
                    cluster_id: Some(cluster_id.to_string()),
                    hostname: format!("{cluster_id}.test"),
                    path: PathRule::prefix(String::from("/")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
                    ..Default::default()
                })
                .into(),
                RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: cluster_id.to_string(),
                    address: SocketAddress::new_v4(127, 0, 0, 1, port),
                    ..Default::default()
                })
                .into(),
                RequestType::AddUdpFrontend(RequestUdpFrontend {
                    cluster_id: cluster_id.to_string(),
                    address: SocketAddress::new_v4(127, 0, 0, 1, port + 1),
                    ..Default::default()
                })
                .into(),
                RequestType::AddBackend(AddBackend {
                    cluster_id: cluster_id.to_string(),
                    backend_id: format!("{cluster_id}-0"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, port + 2),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    ..Default::default()
                })
                .into(),
            ];
            for request in &requests {
                state
                    .dispatch(request)
                    .unwrap_or_else(|e| panic!("could not apply {request:?}: {e}"));
            }
        }
        state
            .dispatch(&RequestType::AddHttpFrontend(cascade_deny_route()).into())
            .expect("could not add the deny route");
        state
    }

    /// One request of each kind `RequestType::is_runtime_only` names.
    fn runtime_orders() -> Vec<RequestType> {
        vec![
            RequestType::Logging(String::from("off")),
            RequestType::CountRequests(CountRequests {}),
            RequestType::Status(Status {}),
            RequestType::SoftStop(SoftStop {}),
            RequestType::HardStop(HardStop {}),
            RequestType::ReturnListenSockets(ReturnListenSockets {}),
            RequestType::CloseSessions(CloseSessions {
                cluster_id: String::from("cascade_a"),
                ..Default::default()
            }),
            RequestType::ConfigureMetrics(MetricsConfiguration::Disabled as i32),
            RequestType::SetMetricDetail(SetMetricDetail::default()),
            RequestType::SetMaxConnectionsPerIp(1),
            RequestType::SetMaxConnectionsPerSubnet(1),
            RequestType::SetMaxConnectionAttempts(1),
            RequestType::QueryMaxConnectionsPerIp(QueryMaxConnectionsPerIp {}),
            RequestType::QueryMaxConnectionsPerSubnet(QueryMaxConnectionsPerSubnet {}),
            RequestType::QueryCertificatesFromWorkers(QueryCertificatesFilters::default()),
            RequestType::QueryClusterById(String::from("cascade_a")),
            RequestType::QueryClustersByDomain(QueryClusterByDomain::default()),
            RequestType::QueryClustersHashes(QueryClustersHashes {}),
            RequestType::QueryMetrics(QueryMetricsOptions::default()),
        ]
    }

    /// An order on running workers is accepted by the state, so that the main
    /// process fans it out, and recorded nowhere but in the census of
    /// requests received: the state holds what it held, and saves what it
    /// saved. That is what lets a replay refuse these
    /// requests (`validate_request`, `crates/bin/src/command/requests.rs`) without
    /// losing anything a state can hold.
    ///
    /// To SEE THIS RED, take a request out of the runtime orders (move
    /// `RequestType::HardStop(_)` to the third group of
    /// `RequestType::is_runtime_only`): the `is_runtime_only` assertion fails
    /// on `HardStop`. Or drop the runtime arm of `ConfigState::dispatch`:
    /// `Logging must be accepted: State can not handle this request`.
    #[test]
    fn a_runtime_order_is_accepted_and_recorded_nowhere() {
        let orders = runtime_orders();
        let names: BTreeSet<&str> = orders.iter().map(format_request_type).collect();
        assert_eq!(names.len(), orders.len(), "one request of each kind");
        assert_eq!(names.len(), 19, "{names:?}");

        let mut state = state_with_clusters_owning_every_object_kind(&["cascade_a", "cascade_b"]);
        let mut before = state.clone();
        let saved_before = state.generate_requests();
        assert!(!saved_before.is_empty());
        for order in orders {
            assert!(order.is_runtime_only(), "{order:?}");
            state
                .dispatch(&order.clone().into())
                .unwrap_or_else(|error| panic!("{order:?} must be accepted: {error}"));
            // The census of requests received is the one thing that moves,
            // by one, under the name of the request.
            let name = format_request_type(&order);
            assert_eq!(state.request_counts.get(name), Some(&1), "{name}");
            before.request_counts.insert(name.to_owned(), 1);
            assert!(state == before, "{order:?} changed the state");
            assert_eq!(
                state.generate_requests(),
                saved_before,
                "{order:?} changed what the state saves"
            );
        }
    }

    /// Nothing a state saves is a runtime order, so a replay that refuses
    /// runtime orders replays a saved state whole. Requests the main process
    /// serves alone are not runtime orders either: the state refuses those
    /// itself.
    ///
    /// To SEE THIS RED, file a request the state records as a runtime order
    /// (move `RequestType::AddBackend(_)` to the first group of
    /// `RequestType::is_runtime_only`): the state records no backend any
    /// more, this test stops on its fixture (`saved {"AddCluster",
    /// "AddHttpFrontend", "AddHttpsFrontend", "AddTcpFrontend",
    /// "AddUdpFrontend"}`), and fourteen other tests of the state fail with
    /// it.
    #[test]
    fn a_saved_state_holds_no_runtime_order() {
        let state = state_with_clusters_owning_every_object_kind(&["cascade_a", "cascade_b"]);
        let saved = state.generate_requests();
        let kinds: BTreeSet<&str> = saved
            .iter()
            .filter_map(|request| request.request_type.as_ref())
            .map(format_request_type)
            .collect();
        assert!(
            kinds.len() >= 6,
            "the fixture must save several kinds of requests, saved {kinds:?}"
        );
        for request in &saved {
            let request_type = request.request_type.as_ref().expect("a saved request");
            assert!(!request_type.is_runtime_only(), "{request_type:?}");
        }

        for main_only in [
            RequestType::SaveState(String::from("/tmp/state.json")),
            RequestType::LoadState(String::from("/tmp/state.json")),
            RequestType::ReloadConfiguration(String::new()),
            RequestType::ListWorkers(ListWorkers {}),
            RequestType::UpgradeMain(UpgradeMain {}),
        ] {
            assert!(!main_only.is_runtime_only(), "{main_only:?}");
            assert!(
                matches!(
                    ConfigState::new().dispatch(&main_only.clone().into()),
                    Err(StateError::UndispatchableRequest)
                ),
                "{main_only:?}"
            );
        }
    }

    /// A route that belongs to no cluster, on the hostname `cascade_a` serves.
    fn cascade_deny_route() -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: None,
            hostname: String::from("cascade_a.test"),
            path: PathRule::prefix(String::from("/deny")),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
            ..Default::default()
        }
    }

    /// The cluster a routing request names, if any.
    fn cluster_named_by(request: &Request) -> Option<&str> {
        match request.request_type.as_ref()? {
            RequestType::AddCluster(cluster)
            | RequestType::AddClusterWithRequestLatency(cluster) => Some(&cluster.cluster_id),
            RequestType::RemoveCluster(cluster_id) => Some(cluster_id),
            RequestType::AddHttpFrontend(front)
            | RequestType::RemoveHttpFrontend(front)
            | RequestType::AddHttpsFrontend(front)
            | RequestType::RemoveHttpsFrontend(front) => front.cluster_id.as_deref(),
            RequestType::AddTcpFrontend(front) | RequestType::RemoveTcpFrontend(front) => {
                Some(&front.cluster_id)
            }
            RequestType::AddUdpFrontend(front) | RequestType::RemoveUdpFrontend(front) => {
                Some(&front.cluster_id)
            }
            RequestType::AddBackend(backend) | RequestType::AddUnixBackend(backend) => {
                Some(&backend.cluster_id)
            }
            RequestType::RemoveBackend(backend) => Some(&backend.cluster_id),
            _ => None,
        }
    }

    /// Every routing map two states must agree on.
    fn assert_same_routing(actual: &ConfigState, expected: &ConfigState, context: &str) {
        assert_eq!(actual.clusters, expected.clusters, "{context}: clusters");
        assert_eq!(actual.backends, expected.backends, "{context}: backends");
        assert_eq!(
            actual.http_fronts, expected.http_fronts,
            "{context}: http_fronts"
        );
        assert_eq!(
            actual.https_fronts, expected.https_fronts,
            "{context}: https_fronts"
        );
        assert_eq!(
            actual.tcp_fronts, expected.tcp_fronts,
            "{context}: tcp_fronts"
        );
        assert_eq!(
            actual.udp_fronts, expected.udp_fronts,
            "{context}: udp_fronts"
        );
    }

    /// Removing a cluster removes, for every protocol, the frontends and the
    /// backends that name it, and nothing else: another cluster's objects and
    /// a deny route on the removed cluster's own hostname stay.
    #[test]
    fn remove_cluster_removes_its_frontends_and_backends_for_every_protocol() {
        let mut state = state_with_clusters_owning_every_object_kind(&["cascade_a", "cascade_b"]);
        let expected = state_with_clusters_owning_every_object_kind(&["cascade_b"]);

        state
            .dispatch(&RequestType::RemoveCluster(String::from("cascade_a")).into())
            .expect("removing an existing cluster must succeed");

        assert_same_routing(&state, &expected, "after RemoveCluster(cascade_a)");
        assert!(
            state
                .http_fronts
                .values()
                .any(|front| front.cluster_id.is_none() && front.hostname == "cascade_a.test"),
            "a route that names no cluster must survive the removal of a cluster on its hostname"
        );

        // The cascade already removed the frontend: an explicit removal sent
        // afterwards has nothing left to remove, and is recognised as such
        // (the main process and the workers answer it ok).
        let late: Request = RequestType::RemoveHttpFrontend(RequestHttpFrontend {
            cluster_id: Some(String::from("cascade_a")),
            hostname: String::from("cascade_a.test"),
            path: PathRule::prefix(String::from("/")),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
            ..Default::default()
        })
        .into();
        let err = state
            .dispatch(&late)
            .expect_err("the cascade must already have removed the frontend");
        assert!(
            matches!(err, StateError::NotFound { .. }),
            "expected NotFound, got: {err}"
        );
        assert!(
            state.removed_with_its_cluster(&late, &err),
            "a removal of an object that went with its cluster must be recognised"
        );

        // A removal naming a cluster that never existed (a typo) is answered
        // the same way, and the answer says which route holds the key: here
        // the deny route, which the removal leaves in place.
        let mut typo = cascade_deny_route();
        typo.cluster_id = Some(String::from("cascade_typo"));
        let typo: Request = RequestType::RemoveHttpFrontend(typo).into();
        let err = state
            .dispatch(&typo)
            .expect_err("a removal naming another cluster must not match the deny route");
        assert!(state.removed_with_its_cluster(&typo, &err));
        let answer = state.removed_with_its_cluster_message(&typo);
        assert!(
            answer.contains("this key belongs to a route with no cluster, left in place"),
            "the ok answer must say the deny route holds the key: {answer}"
        );
        assert!(
            state
                .http_fronts
                .values()
                .any(|front| front.cluster_id.is_none() && front.hostname == "cascade_a.test"),
            "the deny route must survive a removal naming a cluster that never existed"
        );
    }

    /// The HTTP/HTTPS route key (`address;hostname;path;method`) names no
    /// cluster, so a route key freed by a cluster removal can be taken by
    /// another cluster. A removal still in flight for the first cluster must
    /// then leave the second cluster's route alone, whether the first
    /// cluster is gone or still there.
    #[test]
    fn a_stale_frontend_removal_never_removes_another_clusters_route() {
        let route = |cluster_id: &str| RequestHttpFrontend {
            cluster_id: Some(cluster_id.to_owned()),
            hostname: String::from("reused.test"),
            path: PathRule::prefix(String::from("/")),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
            ..Default::default()
        };
        let cluster = |cluster_id: &str| {
            RequestType::AddCluster(Cluster {
                cluster_id: cluster_id.to_owned(),
                ..Default::default()
            })
        };
        let owner =
            |state: &ConfigState, fronts: fn(&ConfigState) -> &BTreeMap<String, HttpFrontend>| {
                fronts(state)
                    .get(&route("stale_b").to_string())
                    .and_then(|front| front.cluster_id.as_deref().map(str::to_owned))
            };

        for (add, remove, fronts) in [
            (
                RequestType::AddHttpFrontend as fn(RequestHttpFrontend) -> RequestType,
                RequestType::RemoveHttpFrontend as fn(RequestHttpFrontend) -> RequestType,
                (|state: &ConfigState| &state.http_fronts)
                    as fn(&ConfigState) -> &BTreeMap<String, HttpFrontend>,
            ),
            (
                RequestType::AddHttpsFrontend,
                RequestType::RemoveHttpsFrontend,
                |state: &ConfigState| &state.https_fronts,
            ),
        ] {
            // RemoveCluster(A), then B takes the route key A used, then a
            // stale removal of A's frontend arrives.
            let mut state = ConfigState::new();
            for request in [
                cluster("stale_a"),
                add(route("stale_a")),
                RequestType::RemoveCluster(String::from("stale_a")),
                cluster("stale_b"),
                add(route("stale_b")),
            ] {
                state
                    .dispatch(&request.clone().into())
                    .unwrap_or_else(|e| panic!("could not apply {request:?}: {e}"));
            }
            let stale: Request = remove(route("stale_a")).into();
            let err = state
                .dispatch(&stale)
                .expect_err("a removal naming cluster A must not match cluster B's route");
            assert!(
                state.removed_with_its_cluster(&stale, &err),
                "A is gone, so its frontend went with it: {err}"
            );
            let answer = state.removed_with_its_cluster_message(&stale);
            assert!(
                answer.contains("cluster stale_a does not exist")
                    && answer.contains("this key belongs to cluster stale_b, left in place"),
                "the ok answer must name the key's current owner: {answer}"
            );
            assert_eq!(
                owner(&state, fronts).as_deref(),
                Some("stale_b"),
                "cluster B's route must survive a stale removal naming cluster A"
            );

            // Same stale removal while A still exists: refused, and not
            // mistaken for an object removed with its cluster.
            let mut state = ConfigState::new();
            for request in [
                cluster("stale_a"),
                cluster("stale_b"),
                add(route("stale_b")),
            ] {
                state
                    .dispatch(&request.clone().into())
                    .unwrap_or_else(|e| panic!("could not apply {request:?}: {e}"));
            }
            let err = state
                .dispatch(&stale)
                .expect_err("a removal naming cluster A must not match cluster B's route");
            assert!(
                !state.removed_with_its_cluster(&stale, &err),
                "A still exists: the removal is refused, not already done"
            );
            assert_eq!(
                owner(&state, fronts).as_deref(),
                Some("stale_b"),
                "cluster B's route must survive a removal naming cluster A"
            );
        }
    }

    /// `diff` towards a state without a cluster emits the `RemoveCluster`
    /// alone: the cascade covers the cluster's frontends and backends, and a
    /// separate removal of one of them would find nothing left to remove.
    #[test]
    fn diff_removing_a_cluster_relies_on_the_cascade() {
        let before = state_with_clusters_owning_every_object_kind(&["cascade_a", "cascade_b"]);
        let after = state_with_clusters_owning_every_object_kind(&["cascade_b"]);

        let diff = before.diff(&after);
        assert_eq!(
            diff,
            vec![Request::from(RequestType::RemoveCluster(String::from(
                "cascade_a"
            )))],
            "the cascade must be the only removal the diff emits"
        );

        let mut replayed = before.clone();
        for request in &diff {
            replayed
                .dispatch(request)
                .unwrap_or_else(|e| panic!("could not replay {request:?}: {e}"));
        }
        assert_same_routing(&replayed, &after, "replaying diff(before, after)");
    }

    /// A target state may keep a frontend whose cluster it no longer holds.
    /// The cascade removes that frontend with its cluster, so `diff` must add
    /// it back after the `RemoveCluster`.
    #[test]
    fn diff_re_adds_a_frontend_the_target_keeps_for_a_removed_cluster() {
        let before = state_with_clusters_owning_every_object_kind(&["cascade_a", "cascade_b"]);
        let kept = RequestHttpFrontend {
            cluster_id: Some(String::from("cascade_a")),
            hostname: String::from("cascade_a.test"),
            path: PathRule::prefix(String::from("/")),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
            ..Default::default()
        };
        let mut after = state_with_clusters_owning_every_object_kind(&["cascade_b"]);
        after
            .dispatch(&RequestType::AddHttpFrontend(kept.clone()).into())
            .expect("a frontend may name a cluster the state does not hold");

        let diff = before.diff(&after);
        let removal = diff
            .iter()
            .position(|r| r.request_type == Some(RequestType::RemoveCluster("cascade_a".into())))
            .expect("the diff must remove cascade_a");
        let re_add = diff
            .iter()
            .position(|r| r.request_type == Some(RequestType::AddHttpFrontend(kept.clone())))
            .expect("the diff must add back the frontend the cascade removes");
        assert!(
            removal < re_add,
            "the frontend must be added back after its cluster is removed: {diff:?}"
        );

        let mut replayed = before.clone();
        for request in &diff {
            replayed
                .dispatch(request)
                .unwrap_or_else(|e| panic!("could not replay {request:?}: {e}"));
        }
        assert_same_routing(&replayed, &after, "replaying diff(before, after)");
    }

    /// SaveState/LoadState and a worker upgrade replay `generate_requests`:
    /// once a cluster is removed, none of its frontends or backends may come
    /// back through that replay.
    #[test]
    fn a_removed_cluster_leaves_nothing_for_load_state_to_replay() {
        let mut state = state_with_clusters_owning_every_object_kind(&["cascade_a", "cascade_b"]);
        state
            .dispatch(&RequestType::RemoveCluster(String::from("cascade_a")).into())
            .expect("removing an existing cluster must succeed");

        let requests = state.generate_requests();
        let leaked: Vec<&Request> = requests
            .iter()
            .filter(|request| cluster_named_by(request) == Some("cascade_a"))
            .collect();
        assert!(
            leaked.is_empty(),
            "LoadState would replay objects of the removed cluster: {leaked:?}"
        );

        let mut replayed = ConfigState::new();
        for request in &requests {
            replayed
                .dispatch(request)
                .unwrap_or_else(|e| panic!("could not replay {request:?}: {e}"));
        }
        assert_same_routing(&replayed, &state, "replaying generate_requests");
    }

    fn add_backend_to(cluster_id: &str, port: u16) -> Request {
        RequestType::AddBackend(AddBackend {
            cluster_id: cluster_id.to_owned(),
            backend_id: format!("{cluster_id}-{port}"),
            address: SocketAddress::new_v4(127, 0, 0, 1, port),
            ..Default::default()
        })
        .into()
    }

    /// A backend belongs to its cluster: an `AddBackend` naming a cluster the
    /// state does not hold, never added or already removed, is refused and
    /// leaves the state untouched, not even an empty bucket for that cluster.
    #[test]
    fn add_backend_for_an_unknown_cluster_is_refused() {
        let mut state = ConfigState::new();

        let refused = state.dispatch(&add_backend_to("orphan", 1026));
        assert!(
            matches!(refused, Err(StateError::ClusterNotFound { .. })),
            "a backend of a cluster never added must be refused, got {refused:?}"
        );
        assert!(
            state.backends.is_empty(),
            "a refused AddBackend must not leave a bucket behind: {:?}",
            state.backends
        );

        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("orphan"),
                    ..Default::default()
                })
                .into(),
            )
            .expect("adding the cluster must succeed");
        state
            .dispatch(&add_backend_to("orphan", 1026))
            .expect("a backend of an existing cluster must be added");
        assert_eq!(state.count_backends(), 1);

        state
            .dispatch(&RequestType::RemoveCluster(String::from("orphan")).into())
            .expect("removing an existing cluster must succeed");
        assert!(
            state.backends.is_empty(),
            "RemoveCluster must remove the cluster's backends"
        );
        let refused = state.dispatch(&add_backend_to("orphan", 1027));
        assert!(
            matches!(refused, Err(StateError::ClusterNotFound { .. })),
            "a backend of a removed cluster must be refused, got {refused:?}"
        );
        assert!(
            state.backends.is_empty(),
            "a backend must never outlive its cluster: {:?}",
            state.backends
        );
    }

    /// `AddUnixBackend` obeys the same ownership contract as `AddBackend`, and
    /// the guard runs before `unix_path` validation: an unknown cluster is
    /// `ClusterNotFound` even for an invalid path, and nothing is stored.
    #[test]
    fn add_unix_backend_for_an_unknown_cluster_is_refused() {
        let mut state = ConfigState::new();
        for unix_path in ["/run/app.sock", "relative.sock"] {
            let refused = state.dispatch(
                &RequestType::AddUnixBackend(AddBackend {
                    cluster_id: String::from("orphan"),
                    backend_id: String::from("orphan-unix"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 1),
                    unix_path: Some(unix_path.to_owned()),
                    ..Default::default()
                })
                .into(),
            );
            assert!(
                matches!(refused, Err(StateError::ClusterNotFound { .. })),
                "{unix_path:?}: an unknown cluster must be refused first, got {refused:?}"
            );
            assert!(
                state.backends.is_empty(),
                "a refused AddUnixBackend must not leave a bucket behind: {:?}",
                state.backends
            );
        }
        assert!(state.clusters.is_empty());
    }

    /// The refusal leaves the error text bounded: a cluster id is protected
    /// material (`doc/observability.md`), so `Display` names only its length.
    #[test]
    fn unknown_cluster_error_names_the_object_without_the_cluster_id() {
        let mut state = ConfigState::new();
        let error = state
            .dispatch(&add_backend_to("secret-cluster-id", 1026))
            .expect_err("a backend of an unknown cluster must be refused");
        let message = error.to_string();
        assert!(
            !message.contains("secret-cluster-id"),
            "the error must not echo the cluster id: {message}"
        );
        assert!(
            message.contains("Backend") && message.contains("add the cluster first"),
            "the error must say what to do: {message}"
        );
    }

    /// The configuration file emits each cluster's `AddCluster` before its
    /// backends, so a TOML load still adds every backend.
    #[test]
    fn a_configuration_file_adds_each_cluster_before_its_backends() {
        let config = crate::config::Config::load_from_path("assets/config.toml")
            .expect("the test configuration must load");
        let mut state = ConfigState::new();
        for message in config
            .generate_config_messages()
            .expect("the test configuration must generate its orders")
        {
            let result = state.dispatch(&message.content);
            if let Some(RequestType::AddBackend(_) | RequestType::AddCluster(_)) =
                &message.content.request_type
            {
                result.unwrap_or_else(|e| panic!("could not apply {message:?}: {e}"));
            }
        }
        assert_eq!(state.clusters.len(), 3);
        assert_eq!(state.count_backends(), 5);
    }

    /// `diff` towards a state with a new cluster emits its `AddCluster`
    /// before its `AddBackend`s, so the orders replay onto `self`.
    #[test]
    fn diff_adds_a_cluster_before_its_backends() {
        let target = state_with_clusters_owning_every_object_kind(&["cascade_a", "cascade_b"]);
        let mut state = ConfigState::new();
        for request in state.diff(&target) {
            state
                .dispatch(&request)
                .unwrap_or_else(|e| panic!("could not replay {request:?}: {e}"));
        }
        assert_same_routing(&state, &target, "replaying diff(empty, target)");
    }

    /// A cluster `app` with one backend of fixed identity, either a UNIX
    /// backend probed through its socket, or an IP backend probed on `port`.
    fn app_cluster_probing(port: Option<u32>, unix_path: Option<&str>) -> ConfigState {
        let mut state = ConfigState::new();
        let health_check = crate::proto::command::HealthCheckConfig {
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            mode: crate::proto::command::HealthCheckMode::Tcp as i32,
            port,
            ..Default::default()
        };
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("app"),
                    health_check: Some(health_check),
                    ..Default::default()
                })
                .into(),
            )
            .expect("the cluster must be accepted");
        state
            .dispatch(
                &RequestType::add_backend(AddBackend {
                    cluster_id: String::from("app"),
                    backend_id: String::from("app-0"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 9000),
                    unix_path: unix_path.map(ToOwned::to_owned),
                    ..Default::default()
                })
                .into(),
            )
            .expect("the backend must be accepted");
        state
    }

    /// `diff` between a cluster without a probe port owning a UNIX backend and
    /// the same cluster with a probe port owning the same backend identity as
    /// an IP backend (and the reverse) must converge: the port is only
    /// accepted once the UNIX backend is gone, and a UNIX backend only once
    /// the port is gone.
    #[test]
    fn diff_converges_when_a_probe_port_and_a_unix_backend_swap() {
        let unix = app_cluster_probing(None, Some("/run/app.sock"));
        let ip = app_cluster_probing(Some(8081), None);
        for (from, to, direction) in [
            (&unix, &ip, "unix -> ip+port"),
            (&ip, &unix, "ip+port -> unix"),
        ] {
            let mut state = from.clone();
            for request in from.diff(to) {
                state
                    .dispatch(&request)
                    .unwrap_or_else(|e| panic!("{direction}: could not apply {request:?}: {e}"));
            }
            assert_same_routing(&state, to, direction);
        }
    }

    #[test]
    fn cluster_ids_by_domain() {
        let mut config = ConfigState::new();
        let http_front_cluster1 = RequestHttpFrontend {
            cluster_id: Some(String::from("MyCluster_1")),
            hostname: String::from("lolcatho.st"),
            path: PathRule::prefix(String::from("")),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
            ..Default::default()
        };

        let https_front_cluster1 = RequestHttpFrontend {
            cluster_id: Some(String::from("MyCluster_1")),
            hostname: String::from("lolcatho.st"),
            path: PathRule::prefix(String::from("")),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
            ..Default::default()
        };

        let http_front_cluster2 = RequestHttpFrontend {
            cluster_id: Some(String::from("MyCluster_2")),
            hostname: String::from("lolcatho.st"),
            path: PathRule::prefix(String::from("/api")),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
            ..Default::default()
        };

        let https_front_cluster2 = RequestHttpFrontend {
            cluster_id: Some(String::from("MyCluster_2")),
            hostname: String::from("lolcatho.st"),
            path: PathRule::prefix(String::from("/api")),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
            ..Default::default()
        };

        config
            .dispatch(&RequestType::AddHttpFrontend(http_front_cluster1).into())
            .expect("Could not execute request");
        config
            .dispatch(&RequestType::AddHttpFrontend(http_front_cluster2).into())
            .expect("Could not execute request");
        config
            .dispatch(&RequestType::AddHttpsFrontend(https_front_cluster1).into())
            .expect("Could not execute request");
        config
            .dispatch(&RequestType::AddHttpsFrontend(https_front_cluster2).into())
            .expect("Could not execute request");

        let mut cluster1_cluster2: HashSet<ClusterId> = HashSet::new();
        cluster1_cluster2.insert(ClusterId::from("MyCluster_1"));
        cluster1_cluster2.insert(ClusterId::from("MyCluster_2"));

        let mut cluster2: HashSet<ClusterId> = HashSet::new();
        cluster2.insert(ClusterId::from("MyCluster_2"));

        let empty: HashSet<ClusterId> = HashSet::new();
        assert_eq!(
            config.get_cluster_ids_by_domain(String::from("lolcatho.st"), None),
            cluster1_cluster2
        );
        assert_eq!(
            config
                .get_cluster_ids_by_domain(String::from("lolcatho.st"), Some(String::from("/api"))),
            cluster2
        );
        assert_eq!(
            config.get_cluster_ids_by_domain(String::from("lolcathost"), None),
            empty
        );
        assert_eq!(
            config
                .get_cluster_ids_by_domain(String::from("lolcathost"), Some(String::from("/sozu"))),
            empty
        );
    }

    #[test]
    fn duplicate_backends() {
        let mut state: ConfigState = Default::default();
        add_clusters(&mut state, &["cluster_1"]);
        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-0"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");

        let b = Backend {
            cluster_id: ClusterId::from("cluster_1"),
            backend_id: String::from("cluster_1-0"),
            address: "127.0.0.1:1026".parse().unwrap(),
            load_balancing_parameters: Some(LoadBalancingParams::default()),
            sticky_id: Some("sticky".to_string()),
            backup: None,
            unix_path: None,
            max_connections: None,
        };

        state
            .dispatch(&RequestType::AddBackend(b.clone().to_add_backend()).into())
            .expect("Could not execute order");

        assert_eq!(state.backends.get("cluster_1").unwrap(), &vec![b]);
    }

    /// #152: a backend's `unix_path` survives into the state and back out of
    /// the orders it replays to a new worker, so a restart or an upgrade does
    /// not turn a unix backend into a TCP one.
    #[test]
    fn a_unix_path_backend_round_trips_through_the_state() {
        let mut state: ConfigState = Default::default();
        add_clusters(&mut state, &["cluster_1"]);
        let add = AddBackend {
            cluster_id: String::from("cluster_1"),
            backend_id: String::from("cluster_1-unix"),
            address: SocketAddress::new_v4(127, 0, 0, 1, 1),
            unix_path: Some(String::from("/run/app.sock")),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::AddBackend(add.clone()).into())
            .expect("a valid unix_path is accepted");
        assert_eq!(
            state.backends["cluster_1"][0].unix_path.as_deref(),
            Some("/run/app.sock")
        );
        let replayed: Vec<AddBackend> = state
            .generate_requests()
            .into_iter()
            .filter_map(|request| match request.request_type {
                Some(RequestType::AddUnixBackend(backend)) => Some(backend),
                _ => None,
            })
            .collect();
        assert_eq!(replayed, vec![add]);
    }

    /// #152: the main process refuses a `unix_path` no worker could dial,
    /// before it reaches the state.
    #[test]
    fn an_invalid_unix_path_is_refused() {
        let mut state: ConfigState = Default::default();
        add_clusters(&mut state, &["cluster_1"]);
        for refused in ["", "relative.sock", "@"] {
            let result = state.dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-unix"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 1),
                    unix_path: Some(refused.to_owned()),
                    ..Default::default()
                })
                .into(),
            );
            assert!(
                matches!(
                    result,
                    Err(StateError::InvalidValue {
                        field: "unix_path",
                        ..
                    })
                ),
                "{refused:?} must be refused"
            );
        }
        assert!(state.backends.is_empty());
    }

    #[test]
    fn remove_backend() {
        let mut state: ConfigState = Default::default();
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("cluster_1"),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");

        for i in 0..10 {
            state
                .dispatch(
                    &RequestType::AddBackend(AddBackend {
                        cluster_id: String::from("cluster_1"),
                        backend_id: format!("cluster_1-{i}"),
                        address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("Could not execute request");
        }

        assert_eq!(state.backends.get("cluster_1").unwrap().len(), 10);

        let remove_backend_2 = RequestType::RemoveBackend(RemoveBackend {
            cluster_id: String::from("cluster_1"),
            backend_id: String::from("cluster_1-0"),
            address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
        })
        .into();

        let remove_backend_result = state.dispatch(&remove_backend_2);

        assert!(remove_backend_result.is_ok());
        assert_eq!(state.backends.get("cluster_1").unwrap().len(), 9);

        let redundant_remove = state.dispatch(&remove_backend_2);
        assert!(matches!(redundant_remove, Err(StateError::NoChange)));
        assert_eq!(state.backends.get("cluster_1").unwrap().len(), 9);
    }

    /// `sozu cluster list` compares the hashes of the workers, and a worker started
    /// after the removals never saw the objects.
    ///
    /// TO SEE THIS RED: delete one of the three `if after == 0` that end
    /// [`ConfigState::remove_backend`], [`ConfigState::remove_tcp_frontend`] and
    /// [`ConfigState::remove_udp_frontend`]. The second removal then finds the list
    /// that the first one left.
    #[test]
    fn a_cluster_that_lost_its_objects_is_one_that_never_had_any() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 1026);
        let cluster_id = "cluster_1".to_owned();
        let backend_id = "cluster_1-0".to_owned();
        let tcp_front = RequestTcpFrontend {
            cluster_id: cluster_id.to_owned(),
            address,
            ..Default::default()
        };
        let udp_front = RequestUdpFrontend {
            cluster_id: cluster_id.to_owned(),
            address,
            ..Default::default()
        };
        let mut untouched = ConfigState::new();
        add_tcp_test_cluster(&mut untouched, &cluster_id);
        let mut state = untouched.clone();
        for order in [
            RequestType::AddBackend(AddBackend {
                cluster_id: cluster_id.to_owned(),
                backend_id: backend_id.to_owned(),
                address,
                ..Default::default()
            }),
            RequestType::AddTcpFrontend(tcp_front.to_owned()),
            RequestType::AddUdpFrontend(udp_front.to_owned()),
        ] {
            state.dispatch(&order.into()).expect("a valid order");
        }
        assert_ne!(state.hash_state(), untouched.hash_state());

        for order in [
            RequestType::RemoveBackend(RemoveBackend {
                cluster_id: cluster_id.to_owned(),
                backend_id,
                address,
            }),
            RequestType::RemoveTcpFrontend(tcp_front),
            RequestType::RemoveUdpFrontend(udp_front),
        ] {
            let order = order.into();
            state.dispatch(&order).expect("a valid order");
            let again = state.dispatch(&order);
            assert!(
                matches!(again, Err(StateError::NotFound { .. })),
                "{order:?} found something: {again:?}"
            );
        }

        assert_eq!(state.hash_state(), untouched.hash_state());
        let requests = |state: &ConfigState| state.produce_initial_state().requests;
        assert_eq!(requests(&state), requests(&untouched));
        assert!(state.backends.is_empty() && state.tcp_fronts.is_empty());
        assert!(state.udp_fronts.is_empty());
    }

    /// `sozu cluster list` compares the workers with the main process by these
    /// hashes, and the order in which a cluster got its frontends is no difference.
    ///
    /// TO SEE THIS RED: leave the UDP frontends out of
    /// [`ConfigState::hash_state`], or hash their list as it is.
    #[test]
    fn the_hash_of_a_cluster_covers_its_udp_frontends() {
        let front = |port, owner: Option<&str>| RequestUdpFrontend {
            cluster_id: "cluster_1".to_owned(),
            address: SocketAddress::new_v4(127, 0, 0, 1, port),
            tags: owner
                .map(|owner| ("owner".to_owned(), owner.to_owned()))
                .into_iter()
                .collect(),
        };
        let hashes = |fronts: &[RequestUdpFrontend]| {
            let mut state = ConfigState::new();
            add_tcp_test_cluster(&mut state, "cluster_1");
            for front in fronts {
                let order = RequestType::AddUdpFrontend(front.to_owned());
                state.dispatch(&order.into()).expect("a valid order");
            }
            state.hash_state()
        };
        let (dns, ntp) = (front(53, None), front(123, None));

        assert_ne!(hashes(&[]), hashes(std::slice::from_ref(&dns)));
        assert_ne!(
            hashes(std::slice::from_ref(&dns)),
            hashes(&[front(53, Some("infra"))])
        );
        assert_eq!(
            hashes(&[dns.to_owned(), ntp.to_owned()]),
            hashes(&[ntp, dns])
        );
    }

    /// Up to 2.3 the removals left an empty list, which a hot upgrade hands over.
    ///
    /// TO SEE THIS RED: delete one of the `filter` calls of
    /// [`ConfigState::hash_state`], or compare the lists of
    /// [`ConfigState::generate_requests`] without `non_empty`.
    #[test]
    fn the_empty_lists_of_an_older_state_stand_for_nothing() {
        let mut state = ConfigState::new();
        add_tcp_test_cluster(&mut state, "cluster_1");
        let untouched = state.clone();
        let cluster_id: ClusterId = "cluster_1".into();
        state.backends.insert(cluster_id.to_owned(), Vec::new());
        state.tcp_fronts.insert(cluster_id.to_owned(), Vec::new());
        state.udp_fronts.insert(cluster_id, Vec::new());

        assert_eq!(state.hash_state(), untouched.hash_state());
        assert_eq!(state.produce_initial_state().requests.len(), 1);
    }

    #[test]
    fn remove_backends_randomly() {
        let mut state: ConfigState = Default::default();
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("cluster_1"),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");

        for _ in 0..1000 {
            for i in 0..10 {
                state
                    .dispatch(
                        &RequestType::AddBackend(AddBackend {
                            cluster_id: String::from("cluster_1"),
                            backend_id: format!("cluster_1-{i}"),
                            address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
                            ..Default::default()
                        })
                        .into(),
                    )
                    .expect("Could not execute request");
            }

            let mut rng = rng();
            let mut indexes = vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
            indexes.shuffle(&mut rng);
            let random_count = rng.random_range(1..indexes.len());
            let random_indexes: Vec<i32> = indexes.into_iter().take(random_count).collect();

            for j in random_indexes {
                let remove_backend_result = state.dispatch(
                    &RequestType::RemoveBackend(RemoveBackend {
                        cluster_id: String::from("cluster_1"),
                        backend_id: format!("cluster_1-{j}"),
                        address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
                    })
                    .into(),
                );
                assert!(remove_backend_result.is_ok());
            }
        }
    }

    #[test]
    fn listener_diff() {
        let mut state: ConfigState = Default::default();
        let custom_http_answers = Some(CustomHttpAnswers {
            answer_404: Some("test".to_string()),
            ..Default::default()
        });
        state
            .dispatch(
                &RequestType::AddTcpListener(TcpListenerConfig {
                    address: SocketAddress::new_v4(0, 0, 0, 0, 1234),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::ActivateListener(ActivateListener {
                    interface: None,
                    address: SocketAddress::new_v4(0, 0, 0, 0, 1234),
                    proxy: ListenerType::Tcp.into(),
                    from_scm: false,
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddHttpListener(HttpListenerConfig {
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddHttpsListener(HttpsListenerConfig {
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::ActivateListener(ActivateListener {
                    interface: None,
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
                    proxy: ListenerType::Https.into(),
                    from_scm: false,
                })
                .into(),
            )
            .expect("Could not execute request");

        let mut state2: ConfigState = Default::default();
        state2
            .dispatch(
                &RequestType::AddTcpListener(TcpListenerConfig {
                    address: SocketAddress::new_v4(0, 0, 0, 0, 1234),
                    expect_proxy: true,
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state2
            .dispatch(
                &RequestType::AddHttpListener(HttpListenerConfig {
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    http_answers: custom_http_answers.clone(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state2
            .dispatch(
                &RequestType::ActivateListener(ActivateListener {
                    interface: None,
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    proxy: ListenerType::Http.into(),
                    from_scm: false,
                })
                .into(),
            )
            .expect("Could not execute request");
        state2
            .dispatch(
                &RequestType::AddHttpsListener(HttpsListenerConfig {
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
                    http_answers: custom_http_answers.clone(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state2
            .dispatch(
                &RequestType::ActivateListener(ActivateListener {
                    interface: None,
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
                    proxy: ListenerType::Https.into(),
                    from_scm: false,
                })
                .into(),
            )
            .expect("Could not execute request");

        let e: Vec<Request> = vec![
            RequestType::RemoveListener(RemoveListener {
                interface: None,
                address: SocketAddress::new_v4(0, 0, 0, 0, 1234),
                proxy: ListenerType::Tcp.into(),
            })
            .into(),
            RequestType::AddTcpListener(TcpListenerConfig {
                address: SocketAddress::new_v4(0, 0, 0, 0, 1234),
                expect_proxy: true,
                ..Default::default()
            })
            .into(),
            RequestType::DeactivateListener(DeactivateListener {
                interface: None,
                address: SocketAddress::new_v4(0, 0, 0, 0, 1234),
                proxy: ListenerType::Tcp.into(),
                to_scm: false,
            })
            .into(),
            RequestType::RemoveListener(RemoveListener {
                interface: None,
                address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                proxy: ListenerType::Http.into(),
            })
            .into(),
            RequestType::AddHttpListener(HttpListenerConfig {
                address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                http_answers: custom_http_answers.clone(),
                ..Default::default()
            })
            .into(),
            RequestType::ActivateListener(ActivateListener {
                interface: None,
                address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                proxy: ListenerType::Http.into(),
                from_scm: false,
            })
            .into(),
            RequestType::RemoveListener(RemoveListener {
                interface: None,
                address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
                proxy: ListenerType::Https.into(),
            })
            .into(),
            RequestType::AddHttpsListener(HttpsListenerConfig {
                address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
                http_answers: custom_http_answers.clone(),
                ..Default::default()
            })
            .into(),
            // The 8443 HTTPS listener is active in both states but its content
            // changed (custom answers). The Remove + Add(active=false) above
            // wipes the active flag, so diff must re-emit an ActivateListener to
            // keep the listener live across the hot reconfig. Without it the
            // worker would silently deactivate the listener on replay.
            RequestType::ActivateListener(ActivateListener {
                interface: None,
                address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
                proxy: ListenerType::Https.into(),
                from_scm: false,
            })
            .into(),
        ];

        let diff = state.diff(&state2);
        //let diff: HashSet<&RequestContent> = HashSet::from_iter(d.iter());
        println!("expected diff requests:\n{e:#?}\n");
        println!("diff requests:\n{diff:#?}\n");

        let _hash1 = state.hash_state();
        let _hash2 = state2.hash_state();

        assert_eq!(diff, e);

        // Round-trip: replaying diff(state -> state2) onto a clone of `state`
        // must reproduce `state2`'s listener maps EXACTLY, active flag included.
        // This is the hot-reconfig correctness property — a worker applies these
        // requests and must converge on the target state. In particular the 8443
        // HTTPS listener (active in both states, content changed) must come back
        // ACTIVE, which is the bug the ActivateListener re-emission above fixes.
        let mut replayed = state.clone();
        for request in &diff {
            replayed
                .dispatch(request)
                .expect("every diff request must replay cleanly onto the source state");
        }
        assert_eq!(
            replayed.tcp_listeners, state2.tcp_listeners,
            "replayed tcp_listeners must match the target state"
        );
        assert_eq!(
            replayed.http_listeners, state2.http_listeners,
            "replayed http_listeners must match the target state"
        );
        assert_eq!(
            replayed.https_listeners, state2.https_listeners,
            "replayed https_listeners must match the target state"
        );
        // Explicitly assert the still-active listener stays active across the
        // config change (the core of the fixed bug).
        let replayed_8443 = replayed
            .https_listeners
            .get(&ListenerKey::from(SocketAddress::new_v4(0, 0, 0, 0, 8443)))
            .expect("8443 HTTPS listener must exist after replay");
        assert!(
            replayed_8443.active,
            "the 8443 HTTPS listener must stay ACTIVE across a config change"
        );
    }

    #[test]
    fn certificate_retrieval() {
        let mut state: ConfigState = Default::default();
        let certificate_and_key = CertificateAndKey {
            certificate: String::from(include_str!("../assets/certificate.pem")),
            key: String::from(include_str!("../assets/key.pem")),
            certificate_chain: vec![],
            versions: vec![],
            names: vec!["lolcatho.st".to_string()],
        };
        let add_certificate = AddCertificate {
            address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
            certificate: certificate_and_key,
            expired_at: None,
        };
        state
            .dispatch(&RequestType::AddCertificate(add_certificate).into())
            .expect("Could not add certificate");

        println!("state: {state:#?}");

        // let fingerprint: Fingerprint = serde_json::from_str(
        //     "\"ab2618b674e15243fd02a5618c66509e4840ba60e7d64cebec84cdbfeceee0c5\"",
        // )
        // .expect("Could not deserialize the fingerprint");

        let certificates_found_by_fingerprint = state.get_certificates(QueryCertificatesFilters {
            domain: None,
            fingerprint: Some(
                "ab2618b674e15243fd02a5618c66509e4840ba60e7d64cebec84cdbfeceee0c5".to_string(),
            ),
        });

        println!("found certificate: {certificates_found_by_fingerprint:#?}");

        assert!(!certificates_found_by_fingerprint.is_empty());

        let certificate_found_by_domain_name = state.get_certificates(QueryCertificatesFilters {
            domain: Some("lolcatho.st".to_string()),
            fingerprint: None,
        });

        assert!(!certificate_found_by_domain_name.is_empty());
    }

    #[test]
    fn count_backends_across_clusters() {
        let mut state: ConfigState = Default::default();
        add_clusters(&mut state, &["cluster_1", "cluster_2"]);

        assert_eq!(state.count_backends(), 0);

        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-0"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        assert_eq!(state.count_backends(), 1);

        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-1"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 1027),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        assert_eq!(state.count_backends(), 2);

        // add backend to a second cluster
        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_2"),
                    backend_id: String::from("cluster_2-0"),
                    address: SocketAddress::new_v4(192, 168, 1, 1, 8080),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        assert_eq!(state.count_backends(), 3);

        // remove a backend and verify count decreases
        state
            .dispatch(
                &RequestType::RemoveBackend(RemoveBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-0"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
                })
                .into(),
            )
            .expect("Could not execute request");
        assert_eq!(state.count_backends(), 2);
    }

    /// A worker gets the trie rules of different hostnames in the
    /// `http_fronts` `BTreeMap` key order, but for the hostnames with a regex
    /// label: `ConfigState::http_fronts_in_replay_order` keeps the order of
    /// addition among the trie rules only inside one address and hostname,
    /// lists those groups where their first key sorts, and reorders the groups
    /// with a regex label among their own places only, so that their regex
    /// segments enter the trie in the order a running worker holds them
    /// (`trie_group_ranks`). A hostname without a regex label keeps its place,
    /// and so does the only regex hostname of an address. That key begins with
    /// the address and the hostname (`RequestHttpFrontend`'s `Display`,
    /// `crates/command/src/request.rs`), so `/test[0-9]/.example.com` sorts BEFORE
    /// `test4.example.com` — `/` is 0x2F, `t` is 0x74 — whatever order the
    /// operator added the two frontends in. `produce_initial_state` and the
    /// protobuf `InitialState.requests` it fills both preserve that order, and the
    /// worker side walks it in sequence, so the regex segment reaches
    /// `add_tree_rule` first on every launch of every worker.
    ///
    /// With several regex hostnames at the address, this no longer holds for
    /// each of them: one sorting ahead of an exact name it matches is replayed
    /// after it when it takes the place of a regex hostname sorting after that
    /// name, because the other's segment entered the trie first. The fixed
    /// router answers alike in either order (second consequence below).
    ///
    /// This is what sozu#1351's no-migration claim rests on. Two
    /// consequences, and the test pins the fact both follow from:
    ///
    /// - On a build before the fix the divergence was PERMANENT, not
    ///   transient: the leaking order is the only order a forked worker
    ///   ever sees, so a restart reproduced it instead of healing it. A
    ///   correct table built live by an exact-first sequence of API calls
    ///   is therefore re-corrupted at the next worker fork or upgrade — the
    ///   live order is never the durable one.
    /// - On the fixed build the same replay yields the corrected routing
    ///   with no state rewrite, because both orders now build the same
    ///   table (`crates/proto/src/router/mod.rs`'s
    ///   `hostname_routing_does_not_depend_on_declaration_order`).
    ///
    /// To SEE THIS RED: in `fronts_in_replay_order`, rank the trie groups in
    /// reverse (`rank.1 = group_ranks.len() - 1 - group_ranks[rank.1]` where it
    /// applies `group_ranks`) — or declare `http_fronts` as a `HashMap`. The
    /// asserted order stops holding. Adding the two frontends in the other
    /// order below does NOT redden it, which is the point.
    #[test]
    fn the_only_regex_hostname_of_an_address_is_replayed_before_the_exact_name_it_matches() {
        let mut state: ConfigState = Default::default();

        // Added exact-first: the order that routed correctly in-process on
        // an affected build, and the one the replay does not preserve.
        for hostname in ["test4.example.com", "/test[0-9]/.example.com"] {
            state
                .dispatch(
                    &RequestType::AddHttpFrontend(RequestHttpFrontend {
                        cluster_id: Some(String::from("cluster_1")),
                        hostname: String::from(hostname),
                        path: PathRule::prefix(String::from("/")),
                        address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                        position: RulePosition::Tree.into(),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("Could not execute request");
        }

        // Asserted through `produce_initial_state`, not `generate_requests`
        // alone, so the envelope the worker actually reads is covered too.
        let replayed: Vec<String> = state
            .produce_initial_state()
            .requests
            .into_iter()
            .filter_map(|worker_request| match worker_request.content.request_type {
                Some(RequestType::AddHttpFrontend(front)) => Some(front.hostname),
                _ => None,
            })
            .collect();

        assert_eq!(
            replayed,
            vec![
                String::from("/test[0-9]/.example.com"),
                String::from("test4.example.com"),
            ],
            "a worker replays the regex segment before the exact name it \
             matches, whatever order the operator added them in",
        );
    }

    /// A frontend of `cluster_1` on `0.0.0.0:8080`, for the replay-order tests.
    fn ordered_front(
        hostname: &str,
        path: PathRule,
        position: RulePosition,
    ) -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: Some(String::from("cluster_1")),
            hostname: String::from(hostname),
            path,
            address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
            position: position.into(),
            ..Default::default()
        }
    }

    /// The route keys of the frontends a worker built from `state` receives,
    /// in the order it receives them, read from the envelope the worker reads.
    fn replayed_routes(state: &ConfigState) -> Vec<String> {
        state
            .produce_initial_state()
            .requests
            .into_iter()
            .filter_map(|worker_request| match worker_request.content.request_type {
                Some(RequestType::AddHttpFrontend(front)) => Some(front.to_string()),
                Some(RequestType::AddHttpsFrontend(front)) => Some(format!("https {front}")),
                _ => None,
            })
            .collect()
    }

    /// [`replayed_routes`], restricted to the frontends at `position`.
    fn replayed_routes_at(state: &ConfigState, position: RulePosition) -> Vec<String> {
        state
            .produce_initial_state()
            .requests
            .into_iter()
            .filter_map(|worker_request| match worker_request.content.request_type {
                Some(RequestType::AddHttpFrontend(front)) if front.position == position as i32 => {
                    Some(front.to_string())
                }
                Some(RequestType::AddHttpsFrontend(front)) if front.position == position as i32 => {
                    Some(format!("https {front}"))
                }
                _ => None,
            })
            .collect()
    }

    /// The `PRE` rules of every hostname of a listener address compete in
    /// one list, and so do its `POST` rules: `Router::lookup`
    /// (`crates/proto/src/router/mod.rs`) answers with the first one that matches,
    /// whatever its hostname. A protected rule on `app.test` declared before
    /// an open rule on `*.test`, a regex hostname or `*` therefore protects
    /// `app.test` on a running worker, and only as long as a worker built
    /// from the state receives the two in that order. Each pair below is
    /// declared against its key order: `*` (0x2A) and `/` (0x2F) sort
    /// before letters.
    ///
    /// To SEE THIS RED: in `fronts_in_replay_order`, rank the `PRE` and
    /// `POST` frontends by hostname group, as the `RulePosition::Tree` arm
    /// ranks the trie rules. Each list is then replayed hostname by hostname
    /// in key order, and the open rules come first.
    #[test]
    fn the_pre_and_post_rules_of_an_address_are_replayed_in_the_order_they_were_added() {
        let https = |front: RequestHttpFrontend| RequestHttpFrontend {
            address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
            ..front
        };
        let pre = [
            ordered_front("app.test", PathRule::prefix("/admin"), RulePosition::Pre),
            ordered_front("*.test", PathRule::prefix("/"), RulePosition::Pre),
            ordered_front("app.example", PathRule::prefix("/admin"), RulePosition::Pre),
            ordered_front("/[a-z]+/.example", PathRule::prefix("/"), RulePosition::Pre),
        ];
        let post = [
            ordered_front("app.post", PathRule::prefix("/admin"), RulePosition::Post),
            ordered_front("*", PathRule::prefix("/"), RulePosition::Post),
        ];
        let mut state = ConfigState::new();
        for front in pre.iter().chain(post.iter()) {
            dispatch_ok(&mut state, RequestType::AddHttpFrontend(front.to_owned()));
            dispatch_ok(
                &mut state,
                RequestType::AddHttpsFrontend(https(front.to_owned())),
            );
        }

        let added = |fronts: &[RequestHttpFrontend]| -> Vec<String> {
            let http = fronts.iter().map(ToString::to_string);
            let https = fronts
                .iter()
                .map(|front| format!("https {}", https(front.to_owned())));
            http.chain(https).collect()
        };
        let mut replayed = Vec::new();
        let mut expected = Vec::new();
        for (position, fronts) in [
            (RulePosition::Pre, &pre[..]),
            (RulePosition::Post, &post[..]),
        ] {
            let added = added(fronts);
            let mut key_order = added.to_owned();
            let half = added.len() / 2;
            key_order[..half].sort();
            key_order[half..].sort();
            assert_ne!(
                added, key_order,
                "every {position:?} pair must be declared against its key order"
            );
            replayed.push((position, replayed_routes_at(&state, position)));
            expected.push((position, added));
        }
        assert_eq!(
            replayed, expected,
            "a worker built from the state receives the PRE rules, and the POST rules, of \
             an address in the order they were added, across hostnames"
        );
    }

    fn dispatch_ok(state: &mut ConfigState, request_type: RequestType) {
        state
            .dispatch(&request_type.into())
            .expect("the state accepts the request");
    }

    /// `state` without its census of dispatched requests, which counts
    /// refused requests too and is not configuration.
    fn configuration(state: &ConfigState) -> ConfigState {
        ConfigState {
            request_counts: BTreeMap::new(),
            ..state.to_owned()
        }
    }

    /// The arrival numbers and the counter of `state`, which `==` leaves out.
    fn numbering(state: &ConfigState) -> (&BTreeMap<String, u64>, &BTreeMap<String, u64>, u64) {
        (
            &state.http_fronts_order,
            &state.https_fronts_order,
            state.next_front_order,
        )
    }

    /// A worker appends the path rules of one hostname in the order it
    /// receives them, and which rule answers depends on that order: a
    /// method-less `EQUALS`, `REGEX` or `REGEX_PATH` loses to any later match in
    /// the trie, a `PRE` list answers with its first match. A worker built from
    /// the state must therefore receive them in the order the running workers
    /// did, which is the order they were added in. Each shape below is
    /// declared the documented way (the open rule first, the protected rule
    /// last; for `PRE` the protected rule first), and each one's key order is
    /// the opposite: `=` (EQUALS) sorts before `P` (PREFIX), `Q` (REGEX_PATH)
    /// before `R` (REGEX), and `/` before `/admin`. The replay used to follow
    /// the key order, so a worker started, restarted or upgraded from the
    /// state, or a state saved then loaded, chose the open rule. The replay
    /// lists the `PRE` rules first, then the trie rules, then the `POST`
    /// rules, the order `Router::lookup` (`crates/proto/src/router/mod.rs`) consults
    /// them in.
    ///
    /// To SEE THIS RED: in `fronts_in_replay_order`, rank every frontend
    /// without its arrival number (`let arrival: Option<u64> = None;`), so
    /// each list and each hostname is replayed in key order again. The first
    /// `assert_eq!` on `replayed_routes` fails. (Dropping the
    /// `ranked.sort_by_key` call instead trips that function's own sortedness
    /// assertion first.) Replacing the `serde` attribute of `next_front_order`
    /// with `#[serde(skip)]` fails the `numbering` assertion after the JSON
    /// round trip, which `==` alone does not see.
    #[test]
    fn the_rules_of_one_hostname_are_replayed_in_the_order_they_were_added() {
        let mut state = ConfigState::new();
        let first = [
            ordered_front("a.test", PathRule::prefix("/admin"), RulePosition::Tree),
            ordered_front("b.test", PathRule::regex("/.*"), RulePosition::Tree),
            ordered_front("c.test", PathRule::regex("/.*"), RulePosition::Tree),
            ordered_front("d.test", PathRule::prefix("/admin"), RulePosition::Pre),
            ordered_front("e.test", PathRule::prefix("/one"), RulePosition::Tree),
        ];
        let second = [
            ordered_front("a.test", PathRule::equals("/admin"), RulePosition::Tree),
            ordered_front("b.test", PathRule::equals("/admin"), RulePosition::Tree),
            ordered_front(
                "c.test",
                PathRule::regex_path("/admin.*"),
                RulePosition::Tree,
            ),
            ordered_front("d.test", PathRule::prefix("/"), RulePosition::Pre),
            ordered_front("e.test", PathRule::prefix("/two"), RulePosition::Tree),
        ];
        // Interleaved across hostnames: only the order inside one hostname
        // is kept, not a global one.
        for front in first.iter().chain(second.iter()) {
            dispatch_ok(&mut state, RequestType::AddHttpFrontend(front.to_owned()));
        }
        // Removed then added again: it is now the last of its hostname, on a
        // running worker and therefore in the replay.
        let readded = first[4].to_owned();
        dispatch_ok(
            &mut state,
            RequestType::RemoveHttpFrontend(readded.to_owned()),
        );
        dispatch_ok(&mut state, RequestType::AddHttpFrontend(readded.to_owned()));
        // The HTTPS map is kept the same way, on its own.
        let https_open = ordered_front("f.test", PathRule::regex("/.*"), RulePosition::Tree);
        let https_protected = RequestHttpFrontend {
            address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
            ..ordered_front("f.test", PathRule::equals("/admin"), RulePosition::Tree)
        };
        let https_open = RequestHttpFrontend {
            address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
            ..https_open
        };
        dispatch_ok(
            &mut state,
            RequestType::AddHttpsFrontend(https_open.to_owned()),
        );
        dispatch_ok(
            &mut state,
            RequestType::AddHttpsFrontend(https_protected.to_owned()),
        );

        // The `PRE` rules of `d.test` first, then the trie rules hostname by
        // hostname, then the HTTPS frontends.
        let mut expected = vec![first[3].to_string(), second[3].to_string()];
        expected.extend(
            first[..3]
                .iter()
                .zip(second[..3].iter())
                .flat_map(|(open, then)| [open.to_string(), then.to_string()]),
        );
        expected.push(second[4].to_string());
        expected.push(readded.to_string());
        expected.push(format!("https {https_open}"));
        expected.push(format!("https {https_protected}"));
        // What a release that kept no order replays: each list, each trie
        // group and the trie groups themselves in key order.
        let mut key_order = expected.to_owned();
        key_order[..2].sort();
        key_order[2..10].sort();
        key_order[10..].sort();
        assert_ne!(
            expected, key_order,
            "every shape must be declared against its key order for this test to mean anything"
        );
        assert_eq!(
            replayed_routes(&state),
            expected,
            "a worker built from the state receives the rules of each hostname in added order"
        );

        // The main process hands its state to the next one as JSON on
        // `sozu upgrade`; the order must cross it.
        let json = serde_json::to_string(&state).expect("serialize the state");
        let upgraded: ConfigState = serde_json::from_str(&json).expect("deserialize the state");
        assert_eq!(
            upgraded, state,
            "the state crosses a main upgrade unchanged"
        );
        assert_eq!(
            numbering(&upgraded),
            numbering(&state),
            "the numbers and the counter cross it too, which `==` does not compare"
        );
        assert_eq!(replayed_routes(&upgraded), expected);

        // `sozu state save` writes the replay, `sozu state load` dispatches it
        // into the loading state in that order: the loaded state replays the
        // same order again.
        let mut loaded = ConfigState::new();
        for worker_request in state.produce_initial_state().requests {
            loaded
                .dispatch(&worker_request.content)
                .expect("the replay applies to a fresh state");
        }
        assert_ne!(
            numbering(&loaded),
            numbering(&state),
            "the loaded state numbers the frontends by its own history"
        );
        assert_eq!(
            configuration(&loaded),
            configuration(&state),
            "a saved then loaded state is the same state"
        );
        assert_eq!(replayed_routes(&loaded), expected);

        // A diff from an empty state rebuilds the order too.
        let mut diffed = ConfigState::new();
        for request in ConfigState::new().diff(&state) {
            diffed
                .dispatch(&request)
                .expect("the diff applies to a fresh state");
        }
        assert_eq!(configuration(&diffed), configuration(&state));
        assert_eq!(replayed_routes(&diffed), expected);

        // A state written by a release that kept no order: its frontends are
        // replayed in key order, as that release did, and a frontend added
        // since comes after them, as on its running workers.
        let mut legacy_json = serde_json::to_value(&state).expect("serialize the state");
        let legacy_object = legacy_json
            .as_object_mut()
            .expect("the state serializes as a JSON object");
        legacy_object.remove("http_fronts_order");
        legacy_object.remove("https_fronts_order");
        legacy_object.remove("next_front_order");
        let mut legacy: ConfigState =
            serde_json::from_value(legacy_json).expect("a state without the order deserializes");
        assert_eq!(replayed_routes(&legacy), key_order);
        let late = ordered_front("a.test", PathRule::prefix("/late"), RulePosition::Tree);
        let late_pre = ordered_front("d.test", PathRule::prefix("/late"), RulePosition::Pre);
        dispatch_ok(&mut legacy, RequestType::AddHttpFrontend(late.to_owned()));
        dispatch_ok(
            &mut legacy,
            RequestType::AddHttpFrontend(late_pre.to_owned()),
        );
        let routes = replayed_routes(&legacy);
        let of = |hostname: &str| -> Vec<String> {
            routes
                .iter()
                .filter(|route| route.contains(hostname))
                .cloned()
                .collect()
        };
        assert_eq!(
            (of(";a.test;"), of(";d.test;")),
            (
                vec![
                    second[0].to_string(),
                    first[0].to_string(),
                    late.to_string()
                ],
                vec![
                    second[3].to_string(),
                    first[3].to_string(),
                    late_pre.to_string()
                ]
            ),
            "inherited frontends keep their key order, a later one comes after them"
        );
    }

    /// Only the trie rules of one address and hostname are replayed in their
    /// order of arrival. Between two hostnames the trie rules keep the key
    /// order, which keeps the only regex hostname of an address ahead of the
    /// exact names it matches
    /// (`the_only_regex_hostname_of_an_address_is_replayed_before_the_exact_name_it_matches`),
    /// but between two hostnames with a regex label, which are reordered among
    /// their own places in the order their regex segments entered the trie
    /// (`overlapping_regex_hostnames_are_replayed_in_the_order_they_entered_the_trie`):
    /// `app-staging` comes before `app` because `-` sorts before `;`, whatever
    /// order they were added in. Hostnames are grouped ASCII-lowercased, since
    /// the worker's router matches them case-insensitively: `Example.test` and
    /// `example.test` share one trie leaf, so their rules keep their order of
    /// arrival although `E` sorts before `e`, and the group takes the place of
    /// its first key, `Example.test`'s, ahead of `app`. The `PRE` and `POST`
    /// rules are not grouped by hostname
    /// (`the_pre_and_post_rules_of_an_address_are_replayed_in_the_order_they_were_added`).
    #[test]
    fn between_hostnames_the_trie_rules_keep_the_key_order() {
        let mut state = ConfigState::new();
        let app = ordered_front("app", PathRule::prefix("/"), RulePosition::Tree);
        let staging = ordered_front("app-staging", PathRule::prefix("/"), RulePosition::Tree);
        let open = ordered_front("example.test", PathRule::regex("/.*"), RulePosition::Tree);
        let protected = ordered_front(
            "Example.test",
            PathRule::equals("/admin"),
            RulePosition::Tree,
        );
        for front in [&app, &staging, &open, &protected] {
            dispatch_ok(&mut state, RequestType::AddHttpFrontend(front.to_owned()));
        }

        assert_eq!(
            replayed_routes(&state),
            vec![
                open.to_string(),
                protected.to_string(),
                staging.to_string(),
                app.to_string(),
            ],
        );
    }

    /// Removing a cluster forgets the position of each frontend it owned, so
    /// the state is the one the remaining frontends alone would build, and a
    /// refused add or removal changes nothing.
    ///
    /// To SEE THIS RED: in `ConfigState::add_frontend_to`, add
    /// `*next_order += 1;` to the `Occupied` arm. The refused duplicate add
    /// then moves the counter, which `==` does not compare and the `numbering`
    /// assertion does.
    #[test]
    fn removing_a_cluster_forgets_the_order_of_its_frontends() {
        let other = |front: RequestHttpFrontend| RequestHttpFrontend {
            cluster_id: Some(String::from("cluster_2")),
            ..front
        };
        let kept_first = ordered_front("a.test", PathRule::regex("/.*"), RulePosition::Tree);
        let removed = other(ordered_front(
            "a.test",
            PathRule::prefix("/x"),
            RulePosition::Tree,
        ));
        let kept_last = ordered_front("a.test", PathRule::equals("/admin"), RulePosition::Tree);
        let removed_alone = other(ordered_front(
            "b.test",
            PathRule::prefix("/"),
            RulePosition::Tree,
        ));

        let mut expected = ConfigState::new();
        let mut state = ConfigState::new();
        for cluster_id in ["cluster_1", "cluster_2"] {
            for target in [&mut state, &mut expected] {
                dispatch_ok(
                    target,
                    RequestType::AddCluster(Cluster {
                        cluster_id: String::from(cluster_id),
                        ..Default::default()
                    }),
                );
            }
        }
        dispatch_ok(
            &mut expected,
            RequestType::RemoveCluster(String::from("cluster_2")),
        );
        for front in [&kept_first, &kept_last] {
            dispatch_ok(
                &mut expected,
                RequestType::AddHttpFrontend(front.to_owned()),
            );
        }
        for front in [&kept_first, &removed, &kept_last, &removed_alone] {
            dispatch_ok(&mut state, RequestType::AddHttpFrontend(front.to_owned()));
        }

        let before = state.to_owned();
        assert!(
            state
                .dispatch(&RequestType::AddHttpFrontend(kept_first.to_owned()).into())
                .is_err(),
            "a duplicate add is refused"
        );
        assert!(
            state
                .dispatch(&RequestType::RemoveHttpFrontend(other(kept_last.to_owned())).into())
                .is_err(),
            "a removal naming another cluster is refused"
        );
        assert!(
            state
                .dispatch(&RequestType::RemoveCluster(String::from("cluster_3")).into())
                .is_err(),
            "the removal of an unknown cluster is refused"
        );
        assert_eq!(
            configuration(&state),
            configuration(&before),
            "a refused request changes nothing"
        );
        assert_eq!(
            numbering(&state),
            numbering(&before),
            "nor the numbers or the counter, which `==` does not compare"
        );

        dispatch_ok(
            &mut state,
            RequestType::RemoveCluster(String::from("cluster_2")),
        );
        assert_eq!(
            configuration(&state),
            configuration(&expected),
            "the state is the one the remaining frontends alone build"
        );
        assert_eq!(
            replayed_routes(&state),
            vec![kept_first.to_string(), kept_last.to_string()]
        );
    }

    /// The counter is carried with the numbers, across a `sozu upgrade` as
    /// JSON. A payload that holds numbers but no counter, which only one
    /// written outside `ConfigState::dispatch` can be, resumes after its highest
    /// number, so a frontend added to it is still replayed last.
    ///
    /// To SEE THIS RED: in `record_front_order`, drop the `if *next_order == 0`
    /// block. The frontends added to the payload are then numbered 0 and 1,
    /// as the inherited ones, and the key order puts them first.
    #[test]
    fn a_state_without_its_counter_numbers_after_its_highest_number() {
        let open = ordered_front("a.test", PathRule::regex("/.*"), RulePosition::Tree);
        let pre_protected = ordered_front("b.test", PathRule::prefix("/admin"), RulePosition::Pre);
        let protected = ordered_front("a.test", PathRule::equals("/admin"), RulePosition::Tree);
        let pre_open = ordered_front("*.test", PathRule::prefix("/"), RulePosition::Pre);
        let mut state = ConfigState::new();
        for front in [&open, &pre_protected] {
            dispatch_ok(&mut state, RequestType::AddHttpFrontend(front.to_owned()));
        }
        let mut json = serde_json::to_value(&state).expect("serialize the state");
        assert!(
            json.as_object_mut()
                .expect("the state serializes as a JSON object")
                .remove("next_front_order")
                .is_some(),
            "a state that numbered something serializes its counter"
        );
        let mut payload: ConfigState =
            serde_json::from_value(json).expect("a state without its counter deserializes");
        assert_eq!(payload.next_front_order, 0);

        for front in [&protected, &pre_open] {
            dispatch_ok(&mut payload, RequestType::AddHttpFrontend(front.to_owned()));
        }
        assert_eq!(
            (
                replayed_routes_at(&payload, RulePosition::Tree),
                replayed_routes_at(&payload, RulePosition::Pre)
            ),
            (
                vec![open.to_string(), protected.to_string()],
                vec![pre_protected.to_string(), pre_open.to_string()]
            ),
            "a frontend added to the payload is replayed after the inherited ones"
        );
        assert!(
            payload.next_front_order > *payload.http_fronts_order.values().max().unwrap_or(&0),
            "the counter is above every number again"
        );
    }

    /// The arrival numbers are bookkeeping, not configuration: the main
    /// process and its workers compare their states by `ConfigState::hash_state`
    /// (`QueryClustersHashes`), and a worker built from the main process's
    /// replay numbers the same frontends from zero, in replay order, while the
    /// main process keeps the numbers of its own history. Two states fed the
    /// same requests in the same order hash equal, and so do a state and the
    /// state its replay builds, whose numbers differ. `==` leaves the numbers
    /// out too and compares the replay order instead: the rebuilt state is
    /// equal, the same frontends added in an order that replays differently
    /// are not.
    ///
    /// To SEE THIS RED: derive `PartialEq` on `ConfigState` again in place of
    /// its impl. The worker, numbered by its own history, is then unequal.
    #[test]
    fn the_arrival_numbers_stay_out_of_the_state_hash() {
        let requests: Vec<RequestType> = std::iter::once(RequestType::AddCluster(Cluster {
            cluster_id: String::from("cluster_1"),
            ..Default::default()
        }))
        .chain(
            [
                ordered_front("b.test", PathRule::prefix("/x"), RulePosition::Tree),
                ordered_front("a.test", PathRule::prefix("/admin"), RulePosition::Pre),
                ordered_front("a.test", PathRule::regex("/.*"), RulePosition::Tree),
                ordered_front("*.test", PathRule::prefix("/"), RulePosition::Pre),
            ]
            .into_iter()
            .map(RequestType::AddHttpFrontend),
        )
        .chain(std::iter::once(RequestType::RemoveHttpFrontend(
            ordered_front("b.test", PathRule::prefix("/x"), RulePosition::Tree),
        )))
        .collect();
        let mut main = ConfigState::new();
        let mut twin = ConfigState::new();
        for request in &requests {
            dispatch_ok(&mut main, request.to_owned());
            dispatch_ok(&mut twin, request.to_owned());
        }
        assert_eq!(
            main, twin,
            "the same requests in the same order build one state"
        );
        assert_eq!(numbering(&main), numbering(&twin), "with the same numbers");
        assert_eq!(main.hash_state(), twin.hash_state());

        let mut worker = ConfigState::new();
        for worker_request in main.produce_initial_state().requests {
            worker
                .dispatch(&worker_request.content)
                .expect("the replay applies to a fresh state");
        }
        assert_ne!(
            worker.http_fronts_order, main.http_fronts_order,
            "the worker numbers the frontends by its own history"
        );
        assert_eq!(replayed_routes(&worker), replayed_routes(&main));
        assert_eq!(
            worker.hash_state(),
            main.hash_state(),
            "a worker built from the replay hashes as the main process does"
        );
        assert_eq!(
            configuration(&worker),
            configuration(&main),
            "and is the same state: `==` compares the replay order, not the numbers"
        );

        // The same frontends with the two `PRE` rules added the other way
        // round: a worker built from it answers `a.test/admin` with the open
        // rule, so it is not the same state.
        let mut swapped = requests.to_owned();
        swapped.swap(2, 4);
        let mut reordered = ConfigState::new();
        for request in &swapped {
            dispatch_ok(&mut reordered, request.to_owned());
        }
        assert_eq!(reordered.http_fronts, main.http_fronts);
        assert_ne!(
            replayed_routes_at(&reordered, RulePosition::Pre),
            replayed_routes_at(&main, RulePosition::Pre)
        );
        assert_ne!(
            configuration(&reordered),
            configuration(&main),
            "the same frontends in another replay order are another state"
        );
    }

    /// A frontend removal and a cluster removal forget the arrival number of
    /// every frontend they remove, in both maps, so the numbers name exactly
    /// the stored frontends.
    ///
    /// To SEE THIS RED: delete the `forget_front_order` call in
    /// `ConfigState::remove_frontend_from`, or the one in
    /// `remove_cluster_fronts`. `ConfigState::check_invariants` then fails at
    /// the end of that removal's dispatch in a debug build, and the assertion
    /// after it here in a release build.
    #[test]
    fn a_removal_leaves_no_arrival_number_behind() {
        let numbers_exactly_the_stored_frontends = |state: &ConfigState| {
            state.http_fronts_order.keys().eq(state.http_fronts.keys())
                && state
                    .https_fronts_order
                    .keys()
                    .eq(state.https_fronts.keys())
        };
        let https = |front: RequestHttpFrontend| RequestHttpFrontend {
            address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
            ..front
        };
        let kept = ordered_front("a.test", PathRule::prefix("/"), RulePosition::Tree);
        let removed = ordered_front("a.test", PathRule::prefix("/admin"), RulePosition::Pre);
        let owned = RequestHttpFrontend {
            cluster_id: Some(String::from("cluster_2")),
            ..ordered_front("b.test", PathRule::prefix("/"), RulePosition::Tree)
        };
        let mut state = ConfigState::new();
        for cluster_id in ["cluster_1", "cluster_2"] {
            dispatch_ok(
                &mut state,
                RequestType::AddCluster(Cluster {
                    cluster_id: String::from(cluster_id),
                    ..Default::default()
                }),
            );
        }
        for front in [&kept, &removed, &owned] {
            dispatch_ok(&mut state, RequestType::AddHttpFrontend(front.to_owned()));
            dispatch_ok(
                &mut state,
                RequestType::AddHttpsFrontend(https(front.to_owned())),
            );
        }
        assert!(numbers_exactly_the_stored_frontends(&state));
        assert_eq!(
            (
                state.http_fronts_order.len(),
                state.https_fronts_order.len()
            ),
            (3, 3)
        );

        dispatch_ok(
            &mut state,
            RequestType::RemoveHttpFrontend(removed.to_owned()),
        );
        dispatch_ok(
            &mut state,
            RequestType::RemoveHttpsFrontend(https(removed.to_owned())),
        );
        assert!(
            numbers_exactly_the_stored_frontends(&state),
            "a frontend removal forgets the number of the frontend it removes"
        );

        dispatch_ok(
            &mut state,
            RequestType::RemoveCluster(String::from("cluster_2")),
        );
        assert!(
            numbers_exactly_the_stored_frontends(&state),
            "a cluster removal forgets the numbers of the frontends it removes"
        );
        assert_eq!(
            (
                state.http_fronts_order.len(),
                state.https_fronts_order.len()
            ),
            (1, 1)
        );
    }

    /// A regex hostname whose segment `/app[0-9]+/` overlaps the one of
    /// [`OPEN_REGEX_HOSTNAME`]: both match `app1.example.com`. Its key sorts
    /// after the other's, since `[` (0x5B) sorts before `a` (0x61).
    const PROTECTED_REGEX_HOSTNAME: &str = "/app[0-9]+/.example.com";
    /// The regex hostname [`PROTECTED_REGEX_HOSTNAME`] overlaps.
    const OPEN_REGEX_HOSTNAME: &str = "/[a-z0-9]+/.example.com";

    /// A trie rule of `cluster_1` for the regex hostname tests, on the HTTP
    /// listener `0.0.0.0:8080`, or on the HTTPS one `0.0.0.0:8443`.
    fn regex_test_front(https: bool, hostname: &str, path: PathRule) -> RequestHttpFrontend {
        let front = ordered_front(hostname, path, RulePosition::Tree);
        if https {
            RequestHttpFrontend {
                address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
                ..front
            }
        } else {
            front
        }
    }

    /// The request adding `front`, to the HTTPS frontends when `https`.
    fn add_front(https: bool, front: &RequestHttpFrontend) -> RequestType {
        if https {
            RequestType::AddHttpsFrontend(front.to_owned())
        } else {
            RequestType::AddHttpFrontend(front.to_owned())
        }
    }

    /// The request removing `front`, from the HTTPS frontends when `https`.
    fn remove_front(https: bool, front: &RequestHttpFrontend) -> RequestType {
        if https {
            RequestType::RemoveHttpsFrontend(front.to_owned())
        } else {
            RequestType::RemoveHttpFrontend(front.to_owned())
        }
    }

    /// `front` as [`replayed_routes`] lists it.
    fn replayed_route(https: bool, front: &RequestHttpFrontend) -> String {
        if https {
            format!("https {front}")
        } else {
            front.to_string()
        }
    }

    /// A state holding `cluster_1`, which the regex hostname tests route to.
    fn state_with_cluster() -> ConfigState {
        let mut state = ConfigState::new();
        dispatch_ok(
            &mut state,
            RequestType::AddCluster(Cluster {
                cluster_id: String::from("cluster_1"),
                ..Default::default()
            }),
        );
        state
    }

    /// The routing trie tries the regex segments of one node in the order they
    /// entered it (`TrieNode::lookup_recursive`,
    /// `crates/proto/src/router/pattern_trie.rs`), so a protected `PREFIX /admin` on
    /// `/app[0-9]+/.example.com` added before an open `REGEX /.*` on
    /// `/[a-z0-9]+/.example.com` sends `app1.example.com/admin` to the
    /// protected rule on a running worker. The replay used to list the trie
    /// hostnames by key, the open one first, so a worker built from the state,
    /// a state saved then loaded, and a listener added back sent it to the open
    /// rule. The replay now creates the segments in the order the running
    /// worker holds them: the main process's, after a `sozu upgrade` (JSON),
    /// and a worker's own for one address, which a listener added back
    /// replays, on both protocols.
    ///
    /// To SEE THIS RED: in `trie_group_ranks`, rank every segment as if it had
    /// no number (`None` in place of `segments.get(key).copied()`). The groups
    /// then follow the key order again, and the first `assert_eq!` fails.
    #[test]
    fn overlapping_regex_hostnames_are_replayed_in_the_order_they_entered_the_trie() {
        let mut state = state_with_cluster();
        let mut expected = Vec::new();
        for https in [false, true] {
            let protected =
                regex_test_front(https, PROTECTED_REGEX_HOSTNAME, PathRule::prefix("/admin"));
            let open = regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::regex("/.*"));
            for front in [&protected, &open] {
                dispatch_ok(&mut state, add_front(https, front));
            }
            expected.push(replayed_route(https, &protected));
            expected.push(replayed_route(https, &open));
        }
        let mut key_order = expected.to_owned();
        key_order[..2].sort();
        key_order[2..].sort();
        assert_ne!(
            expected, key_order,
            "each pair must be declared against its key order for this test to mean anything"
        );
        assert_eq!(
            replayed_routes(&state),
            expected,
            "a worker built from the state creates the protected hostname's segment first"
        );

        // A listener added back is replayed from the worker's own state, for
        // its address alone (`Worker::notify_add_http_listener`,
        // `crates/proto/src/server.rs`).
        let hostnames = |fronts: Vec<&HttpFrontend>| -> Vec<String> {
            fronts
                .into_iter()
                .map(|front| front.hostname.to_owned())
                .collect()
        };
        let in_trie_order = vec![
            PROTECTED_REGEX_HOSTNAME.to_owned(),
            OPEN_REGEX_HOSTNAME.to_owned(),
        ];
        assert_eq!(
            hostnames(
                state
                    .http_fronts_in_replay_order(Some(SocketAddr::from(([0, 0, 0, 0], 8080))))
                    .collect()
            ),
            in_trie_order
        );
        assert_eq!(
            hostnames(
                state
                    .https_fronts_in_replay_order(Some(SocketAddr::from(([0, 0, 0, 0], 8443))))
                    .collect()
            ),
            in_trie_order
        );

        // `sozu upgrade` hands the state over as JSON; a worker built from the
        // replay and a state loaded from `sozu state save` number the segments
        // by their own history, and replay the same order.
        let json = serde_json::to_string(&state).expect("serialize the state");
        let upgraded: ConfigState = serde_json::from_str(&json).expect("deserialize the state");
        assert_eq!(replayed_routes(&upgraded), expected);
        assert_eq!(upgraded, state);
        let mut rebuilt = ConfigState::new();
        for worker_request in state.produce_initial_state().requests {
            rebuilt
                .dispatch(&worker_request.content)
                .expect("the replay applies to a fresh state");
        }
        assert_eq!(replayed_routes(&rebuilt), expected);
        assert_eq!(configuration(&rebuilt), configuration(&state));
    }

    /// The trie prunes a regex segment with the last rule below it
    /// (`TrieNode::remove_recursive`, `crates/proto/src/router/pattern_trie.rs`), and a
    /// rule added to that hostname again creates the segment at the end of its
    /// node's list. The open hostname, added first, removed, then added again,
    /// comes after the protected one on a running worker, and the replay
    /// follows.
    ///
    /// To SEE THIS RED: in `forget_segments_of`, return before the loop that
    /// forgets the numbers of the segments no rule crosses. The pruned segment
    /// keeps its number: `check_invariants` then fails at the end of the removal's
    /// dispatch in a debug build, and the re-added open hostname is replayed
    /// first in a release build.
    #[test]
    fn a_regex_hostname_removed_then_added_again_is_replayed_last() {
        for https in [false, true] {
            let protected =
                regex_test_front(https, PROTECTED_REGEX_HOSTNAME, PathRule::prefix("/admin"));
            let open = regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::regex("/.*"));
            let mut state = state_with_cluster();
            for request in [
                add_front(https, &open),
                add_front(https, &protected),
                remove_front(https, &open),
                add_front(https, &open),
            ] {
                dispatch_ok(&mut state, request);
            }
            assert_eq!(
                replayed_routes(&state),
                vec![
                    replayed_route(https, &protected),
                    replayed_route(https, &open)
                ],
                "the open hostname's segment was created again after the protected one's"
            );
        }
    }

    /// A hostname keeps its regex segment, and the segment its place in the
    /// trie node, while one of its trie rules remains: removing the rule that
    /// created it moves nothing on a running worker. The protected hostname's
    /// first rule is removed after the open hostname was added, and the
    /// protected hostname still comes first. Ranking a hostname by its oldest
    /// remaining rule would put it after the open one.
    ///
    /// The same frontends added the other way round hash the same, since the
    /// numbers are not configuration, but are not the same state: a worker
    /// built from each answers `app1.example.com/admin` differently.
    ///
    /// To SEE THIS RED: in `record_segments_order`, give every segment of
    /// `opened` the added rule's number, numbered or not (`insert` in place of
    /// `entry(…).or_insert`). The protected hostname's `/admin` rule then
    /// renumbers its segment after the open one's.
    #[test]
    fn a_regex_hostname_whose_first_rule_was_removed_keeps_its_place() {
        for https in [false, true] {
            let first = regex_test_front(https, PROTECTED_REGEX_HOSTNAME, PathRule::prefix("/x"));
            let protected =
                regex_test_front(https, PROTECTED_REGEX_HOSTNAME, PathRule::prefix("/admin"));
            let open = regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::regex("/.*"));
            let mut state = state_with_cluster();
            for request in [
                add_front(https, &first),
                add_front(https, &open),
                add_front(https, &protected),
                remove_front(https, &first),
            ] {
                dispatch_ok(&mut state, request);
            }
            assert_eq!(
                replayed_routes(&state),
                vec![
                    replayed_route(https, &protected),
                    replayed_route(https, &open)
                ],
                "the protected hostname's segment keeps the place its first rule gave it"
            );

            let mut reordered = state_with_cluster();
            for front in [&open, &protected] {
                dispatch_ok(&mut reordered, add_front(https, front));
            }
            assert_eq!(reordered.hash_state(), state.hash_state());
            assert_ne!(
                configuration(&reordered),
                configuration(&state),
                "the same frontends whose segments entered the trie in another order are another state"
            );
        }
    }

    /// One regex segment of the trie serves every hostname that crosses it:
    /// `x./app[0-9]+/.EXAMPLE.com` creates `/app[0-9]+/` under `.example.com`
    /// (the router folds the case of a literal label), and
    /// `/app[0-9]+/.example.com`, added after the open hostname, reuses it
    /// ahead of the open hostname's segment (`TrieNode::insert_recursive`,
    /// `crates/proto/src/router/pattern_trie.rs`). The segment keeps that place while
    /// either hostname crosses it, whichever is removed and added again, and
    /// loses it once neither does: added again, it comes last. A number per
    /// hostname would put the protected hostname after the open one as soon as
    /// it is added.
    ///
    /// To SEE THIS RED: in `regex_segments`, key every segment by the whole
    /// hostname (`labels[..]` in place of `labels[start..]`), which numbers
    /// hostnames rather than segments. The protected hostname is then numbered
    /// when it is added, after the open one, and comes after it.
    #[test]
    fn a_regex_segment_shared_with_a_deeper_hostname_keeps_its_place() {
        for https in [false, true] {
            let deeper =
                regex_test_front(https, "x./app[0-9]+/.EXAMPLE.com", PathRule::prefix("/"));
            let protected =
                regex_test_front(https, PROTECTED_REGEX_HOSTNAME, PathRule::prefix("/admin"));
            let open = regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::regex("/.*"));
            let route = |front: &RequestHttpFrontend| replayed_route(https, front);
            let mut state = state_with_cluster();
            for front in [&deeper, &open, &protected] {
                dispatch_ok(&mut state, add_front(https, front));
            }
            assert_eq!(
                replayed_routes(&state),
                vec![route(&protected), route(&deeper), route(&open)],
                "the hostnames crossing the older segment come first, in key order"
            );

            dispatch_ok(&mut state, remove_front(https, &protected));
            dispatch_ok(&mut state, add_front(https, &protected));
            assert_eq!(
                replayed_routes(&state),
                vec![route(&protected), route(&deeper), route(&open)],
                "the deeper hostname keeps the segment and its place, whatever the case of \
                 its literal labels"
            );

            dispatch_ok(&mut state, remove_front(https, &deeper));
            assert_eq!(
                replayed_routes(&state),
                vec![route(&protected), route(&open)],
                "the protected hostname keeps the segment and its place"
            );

            dispatch_ok(&mut state, remove_front(https, &protected));
            dispatch_ok(&mut state, add_front(https, &protected));
            assert_eq!(
                replayed_routes(&state),
                vec![route(&open), route(&protected)],
                "a segment no rule crossed any longer is created again last"
            );
        }
    }

    /// Removing a cluster removes its trie rules, and the trie prunes each regex
    /// segment no remaining rule crosses. The protected hostname of a cluster
    /// removed then added back comes after the open hostname of another cluster
    /// on a running worker, and the replay follows, on both protocols.
    ///
    /// To SEE THIS RED: in `remove_cluster_fronts`, drop the call to
    /// `forget_segments_of`. The protected hostname's segment keeps its
    /// number: `check_invariants` then fails at the end of the removal's
    /// dispatch in a debug build, and the protected hostname is replayed first
    /// again in a release build.
    #[test]
    fn a_regex_hostname_of_a_cluster_removed_then_added_back_is_replayed_last() {
        let second_cluster = || {
            RequestType::AddCluster(Cluster {
                cluster_id: String::from("cluster_2"),
                ..Default::default()
            })
        };
        let protected = |https| RequestHttpFrontend {
            cluster_id: Some(String::from("cluster_2")),
            ..regex_test_front(https, PROTECTED_REGEX_HOSTNAME, PathRule::prefix("/admin"))
        };
        let open = |https| regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::regex("/.*"));
        let mut state = state_with_cluster();
        dispatch_ok(&mut state, second_cluster());
        for https in [false, true] {
            dispatch_ok(&mut state, add_front(https, &protected(https)));
            dispatch_ok(&mut state, add_front(https, &open(https)));
        }
        let in_order = |first: &dyn Fn(bool) -> RequestHttpFrontend,
                        second: &dyn Fn(bool) -> RequestHttpFrontend| {
            [false, true]
                .into_iter()
                .flat_map(|https| {
                    [
                        replayed_route(https, &first(https)),
                        replayed_route(https, &second(https)),
                    ]
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(replayed_routes(&state), in_order(&protected, &open));

        dispatch_ok(
            &mut state,
            RequestType::RemoveCluster(String::from("cluster_2")),
        );
        dispatch_ok(&mut state, second_cluster());
        for https in [false, true] {
            dispatch_ok(&mut state, add_front(https, &protected(https)));
        }
        assert_eq!(
            replayed_routes(&state),
            in_order(&open, &protected),
            "the protected hostname's segment was created again after the open one's"
        );
    }

    /// `state` as an older release, which numbers no regex segment, hands it
    /// over: the same JSON without the two segment maps.
    fn without_segment_numbers(state: &ConfigState) -> ConfigState {
        let mut json = serde_json::to_value(state).expect("serialize the state");
        let object = json
            .as_object_mut()
            .expect("the state serializes as a JSON object");
        object.remove("http_regex_segments_order");
        object.remove("https_regex_segments_order");
        serde_json::from_value(json).expect("a state without segment numbers deserializes")
    }

    /// A state written by an older release, or by one that numbered the
    /// frontends but not the regex segments, holds no segment number. It loads,
    /// and its segments are replayed where that release replayed them, in key
    /// order, ahead of every segment created since: the workers it builds get
    /// that order. A rule added to an inherited hostname leaves its segment
    /// where it is, and two overlapping regex hostnames added after the load
    /// are replayed in the order they entered the trie.
    ///
    /// To SEE THIS RED: in `ConfigState::add_frontend_to`, skip the call to
    /// `number_inherited_segments`. The rule added to the inherited open
    /// hostname then numbers its segment alone: the debug assertion of
    /// `record_segments_order` fails in a debug build, and that hostname moves
    /// after the protected one in a release build.
    #[test]
    fn a_state_without_regex_segment_numbers_replays_them_in_key_order_ahead_of_new_ones() {
        let mut state = state_with_cluster();
        let mut inherited = Vec::new();
        for https in [false, true] {
            let protected =
                regex_test_front(https, PROTECTED_REGEX_HOSTNAME, PathRule::prefix("/admin"));
            let open = regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::regex("/.*"));
            for front in [&protected, &open] {
                dispatch_ok(&mut state, add_front(https, front));
            }
            inherited.push((https, protected, open));
        }
        let mut legacy = without_segment_numbers(&state);
        assert_eq!(
            replayed_routes(&legacy),
            inherited
                .iter()
                .flat_map(|(https, protected, open)| [
                    replayed_route(*https, open),
                    replayed_route(*https, protected)
                ])
                .collect::<Vec<_>>(),
            "the inherited segments are replayed in key order, as the older release did"
        );

        let mut expected = Vec::new();
        for (https, protected, open) in &inherited {
            let https = *https;
            let open_late = regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::prefix("/late"));
            let new_protected =
                regex_test_front(https, "/b[0-9]+/.example.com", PathRule::prefix("/admin"));
            let new_open =
                regex_test_front(https, "/[b-z0-9]+/.example.com", PathRule::regex("/.*"));
            for front in [&open_late, &new_protected, &new_open] {
                dispatch_ok(&mut legacy, add_front(https, front));
            }
            expected.extend(
                [open, &open_late, protected, &new_protected, &new_open]
                    .map(|front| replayed_route(https, front)),
            );
        }
        let mut key_order = expected.to_owned();
        key_order[..5].sort();
        key_order[5..].sort();
        assert_ne!(
            expected, key_order,
            "the new pair must be declared against its key order for this test to mean anything"
        );
        assert_eq!(
            replayed_routes(&legacy),
            expected,
            "inherited segments keep their key order and their place ahead of the new ones"
        );
    }

    /// An inherited regex segment keeps the place the older release's replay
    /// gave it, after the first group crossing it in key order, when another
    /// hostname joins it: the workers built from that replay reuse the segment
    /// where it is. `/app[0-9]+/.example.com` and `x./[a-z0-9]+/.example.com`
    /// are inherited in that order, so the trie tries `/app[0-9]+/` first;
    /// `/[a-z0-9]+/.example.com`, added after the load, crosses the other
    /// segment, and its key sorts ahead of both.
    ///
    /// To SEE THIS RED: in `ConfigState::add_frontend_to`, call
    /// `number_inherited_segments` after the insert rather than before it. The
    /// inherited segments are then numbered with the open hostname among them,
    /// which comes first in key order and takes its segment ahead of the
    /// protected one, as the unnumbered segments placed by the first group
    /// crossing them used to.
    #[test]
    fn an_inherited_regex_segment_keeps_its_place_when_a_hostname_joins_it() {
        for https in [false, true] {
            let protected =
                regex_test_front(https, PROTECTED_REGEX_HOSTNAME, PathRule::prefix("/admin"));
            let deeper_open =
                regex_test_front(https, "x./[a-z0-9]+/.example.com", PathRule::regex("/.*"));
            let open = regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::regex("/.*"));
            let route = |front: &RequestHttpFrontend| replayed_route(https, front);
            let mut state = state_with_cluster();
            for front in [&protected, &deeper_open] {
                dispatch_ok(&mut state, add_front(https, front));
            }
            let mut legacy = without_segment_numbers(&state);
            assert_eq!(
                replayed_routes(&legacy),
                vec![route(&protected), route(&deeper_open)],
                "the protected hostname's segment is replayed first, where the older release created it"
            );

            dispatch_ok(&mut legacy, add_front(https, &open));
            assert_eq!(
                replayed_routes(&legacy),
                vec![route(&protected), route(&open), route(&deeper_open)],
                "the open hostname joins the inherited segment where it is"
            );
        }
    }

    /// An inherited regex segment keeps its place when the hostname that gave
    /// it that place in the older release's replay leaves it while another one
    /// still crosses it: the trie keeps the entry where it is.
    /// `/[a-z0-9]+/.example.com` sorts ahead of `/app[0-9]+/.example.com`, so
    /// the trie tries `/[a-z0-9]+/` first, and `x./[a-z0-9]+/.example.com`
    /// keeps that segment once the first hostname is removed, alone or with
    /// its cluster, although its key sorts after the protected one.
    ///
    /// To SEE THIS RED: in `ConfigState::remove_frontend_from`, or in
    /// `remove_cluster_fronts` for the removal of the cluster, call
    /// `number_inherited_segments` after the removal rather than before it, or
    /// not at all. The inherited segments are then numbered, or placed, without
    /// the removed hostname, and the protected one, first in key order among
    /// those left, takes its segment ahead of the other. Not calling it at all
    /// trips the debug assertion of `forget_segments_of` first in a debug build.
    #[test]
    fn an_inherited_regex_segment_keeps_its_place_when_its_first_hostname_leaves() {
        for https in [false, true] {
            for with_its_cluster in [false, true] {
                let open = RequestHttpFrontend {
                    cluster_id: Some(String::from("cluster_2")),
                    ..regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::regex("/.*"))
                };
                let deeper_open =
                    regex_test_front(https, "x./[a-z0-9]+/.example.com", PathRule::regex("/.*"));
                let protected =
                    regex_test_front(https, PROTECTED_REGEX_HOSTNAME, PathRule::prefix("/admin"));
                let route = |front: &RequestHttpFrontend| replayed_route(https, front);
                let mut state = state_with_cluster();
                dispatch_ok(
                    &mut state,
                    RequestType::AddCluster(Cluster {
                        cluster_id: String::from("cluster_2"),
                        ..Default::default()
                    }),
                );
                for front in [&open, &deeper_open, &protected] {
                    dispatch_ok(&mut state, add_front(https, front));
                }
                let mut legacy = without_segment_numbers(&state);
                assert_eq!(
                    replayed_routes(&legacy),
                    vec![route(&open), route(&deeper_open), route(&protected)],
                    "the open hostnames' segment is replayed first, where the older release created it"
                );

                dispatch_ok(
                    &mut legacy,
                    if with_its_cluster {
                        RequestType::RemoveCluster(String::from("cluster_2"))
                    } else {
                        remove_front(https, &open)
                    },
                );
                assert_eq!(
                    replayed_routes(&legacy),
                    vec![route(&deeper_open), route(&protected)],
                    "the inherited segment stays ahead while a hostname crosses it"
                );
            }
        }
    }

    /// The regex segment rule counts a removal reads to forget a segment's
    /// number are the recount the scan they replace made, and the numbered
    /// segments are the segments the trie rules cross, after every step of
    /// random sequences of frontend adds and removals, cluster removals, JSON
    /// round trips (which drop the counts, as a `sozu upgrade` does), states
    /// handed over without their segment numbers (as an older release hands
    /// them over), and clones, on both protocols. The hostnames share regex
    /// segments with one another, and two differ from others only in the ASCII
    /// case of a regex label.
    ///
    /// To SEE THIS RED: in `forget_segments_of`, drop a count at one rule left
    /// (`*count > 2` in place of `*count > 1`), or in
    /// `ConfigState::add_frontend_to` skip the increment of the counts. The
    /// counts then drift from the recount, and the numbers from the crossed
    /// segments: `check_invariants` fails at the end of a dispatch in a debug
    /// build, and the assertions here in a release build.
    #[test]
    fn the_regex_segment_rule_counts_match_a_recount_over_random_changes() {
        const HOSTNAMES: [&str; 9] = [
            "/a+/.example.com",
            "x./a+/.example.com",
            "/b+/.x./a+/.example.com",
            "/A+/.example.com",
            "x./A+/.example.com",
            "/b+/.example.com",
            "y./b+/.example.com",
            "www.example.com",
            "/[0-9]+/.cdn.example.com",
        ];
        const PATHS: [&str; 2] = ["/", "/api"];
        const CLUSTERS: [&str; 2] = ["cluster_1", "cluster_2"];

        let check = |state: &ConfigState, step: &str| {
            for (rules, segments, fronts, protocol) in [
                (
                    &state.http_regex_segment_rules,
                    &state.http_regex_segments_order,
                    &state.http_fronts,
                    "HTTP",
                ),
                (
                    &state.https_regex_segment_rules,
                    &state.https_regex_segments_order,
                    &state.https_fronts,
                    "HTTPS",
                ),
            ] {
                if let Some(rules) = rules {
                    assert_eq!(
                        *rules,
                        count_segment_rules(fronts.values()),
                        "{protocol} counts after {step}"
                    );
                }
                if !segments.is_empty() {
                    assert_eq!(
                        segments.keys().cloned().collect::<HashSet<_>>(),
                        crossed_segments(fronts.values()),
                        "{protocol} numbered segments after {step}"
                    );
                }
            }
        };

        let (mut counted, mut regex_removals) = (0_usize, 0_usize);
        for run in 0..16_u64 {
            let mut seed = 0x9E37_79B9_7F4A_7C15_u64 ^ run.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            let mut draw = move |bound: usize| -> usize {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % bound as u64) as usize
            };
            let mut state = state_with_cluster();
            dispatch_ok(
                &mut state,
                RequestType::AddCluster(Cluster {
                    cluster_id: String::from("cluster_2"),
                    ..Default::default()
                }),
            );
            for _ in 0..200 {
                let https = draw(2) == 1;
                let front = RequestHttpFrontend {
                    cluster_id: Some(CLUSTERS[draw(CLUSTERS.len())].to_owned()),
                    ..regex_test_front(
                        https,
                        HOSTNAMES[draw(HOSTNAMES.len())],
                        PathRule::prefix(PATHS[draw(PATHS.len())]),
                    )
                };
                let step = match draw(20) {
                    0..=9 => {
                        let _ = state.dispatch(&add_front(https, &front).into());
                        "an add"
                    }
                    10..=15 => {
                        let removed = state.dispatch(&remove_front(https, &front).into());
                        if removed.is_ok() && front.hostname.contains('/') {
                            regex_removals += 1;
                        }
                        "a removal"
                    }
                    16 => {
                        let cluster_id = CLUSTERS[draw(CLUSTERS.len())].to_owned();
                        dispatch_ok(
                            &mut state,
                            RequestType::RemoveCluster(cluster_id.to_owned()),
                        );
                        dispatch_ok(
                            &mut state,
                            RequestType::AddCluster(Cluster {
                                cluster_id,
                                ..Default::default()
                            }),
                        );
                        "a cluster removal"
                    }
                    17 => {
                        let json = serde_json::to_string(&state).expect("serialize the state");
                        state = serde_json::from_str(&json).expect("deserialize the state");
                        "a JSON round trip"
                    }
                    18 => {
                        state = without_segment_numbers(&state);
                        "a hand-over without segment numbers"
                    }
                    _ => {
                        state = state.to_owned();
                        "a clone"
                    }
                };
                counted += usize::from(state.http_regex_segment_rules.is_some())
                    + usize::from(state.https_regex_segment_rules.is_some());
                check(&state, step);
            }
        }
        assert!(
            counted > 0 && regex_removals > 0,
            "the sequences must remove regex rules and build the counts for this test to mean anything"
        );
    }

    /// `undo` as the next main process reads it after an upgrade.
    fn handed_over(undo: &Undo) -> Undo {
        let json = serde_json::to_string(undo).expect("serialize the undo");
        serde_json::from_str(&json).expect("deserialize the undo")
    }

    /// The removal of a rule that every worker refuses is taken back. Its place decides
    /// what answers: the rule that is ahead of the open one stays there, in a `PRE` list,
    /// in a `POST` list, among the path rules of a hostname and between two regex
    /// hostnames, on both protocols, whatever was added since.
    ///
    /// To SEE THIS RED: in `ConfigState::undo`, return after the dispatch. The protected
    /// rule comes back last.
    #[test]
    fn a_frontend_whose_removal_is_taken_back_keeps_its_place() {
        let admin = PathRule::prefix("/admin");
        let any = PathRule::regex("/.*");
        for https in [false, true] {
            for (position, ahead, behind) in [
                (RulePosition::Pre, ("p.test", &admin), ("*.test", &any)),
                (RulePosition::Post, ("p.test", &admin), ("*.test", &any)),
                (RulePosition::Tree, ("p.test", &any), ("p.test", &admin)),
                (
                    RulePosition::Tree,
                    (PROTECTED_REGEX_HOSTNAME, &admin),
                    (OPEN_REGEX_HOSTNAME, &any),
                ),
            ] {
                let front = |hostname: &str, path: &PathRule| RequestHttpFrontend {
                    position: position.into(),
                    ..regex_test_front(https, hostname, path.to_owned())
                };
                let ahead = front(ahead.0, ahead.1);
                let behind = front(behind.0, behind.1);
                let since = front(&behind.hostname, &PathRule::prefix("/since"));
                let mut state = state_with_cluster();
                dispatch_ok(&mut state, add_front(https, &ahead));
                dispatch_ok(&mut state, add_front(https, &behind));
                let removal = remove_front(https, &ahead);
                let undo = state.undo_for(&removal).expect("a removal has an inverse");
                dispatch_ok(&mut state, removal);
                dispatch_ok(&mut state, add_front(https, &since));
                state
                    .undo(&handed_over(&undo))
                    .expect("the frontend comes back");
                let expected = [&ahead, &behind, &since].map(|front| replayed_route(https, front));
                assert_eq!(replayed_routes(&state), expected, "{position:?} rules");
            }
        }
    }

    /// A regex segment leaves with its only frontend, and a second one creates it again
    /// before it is removed too. Both removals are taken back, in either order: the
    /// segment is where the first frontend had put it, ahead of the one created since.
    ///
    /// To SEE THIS RED: in `ConfigState::undo`, give a segment the number of the undo
    /// whatever it has now. The undo of the second removal moves it to the end.
    #[test]
    fn a_regex_segment_takes_the_oldest_place_that_its_frontends_gave_it() {
        let front = |hostname: &str| regex_test_front(false, hostname, PathRule::prefix("/"));
        let [first, second, other] = ["/a+/.a.test", "x./a+/.a.test", "/b+/.a.test"].map(front);
        for undone_in_order in [true, false] {
            let mut state = state_with_cluster();
            dispatch_ok(&mut state, add_front(false, &first));
            dispatch_ok(&mut state, add_front(false, &other));
            let mut undos = Vec::new();
            for order in [
                remove_front(false, &first),
                add_front(false, &second),
                remove_front(false, &second),
            ] {
                undos.extend(state.undo_for(&order));
                dispatch_ok(&mut state, order);
            }
            // The addition stands.
            undos.remove(1);
            if !undone_in_order {
                undos.reverse();
            }
            for undo in &undos {
                state.undo(undo).expect("a removal is taken back");
            }
            let segments: Vec<&str> = state
                .http_fronts_in_replay_order(None)
                .map(|front| front.hostname.trim_start_matches("x."))
                .collect();
            assert_eq!(
                segments,
                ["/a+/.a.test", "/a+/.a.test", "/b+/.a.test"],
                "undone in order: {undone_in_order}"
            );
        }
    }

    /// Without the place, which a main process that predates it leaves out, the undo is
    /// its inverse alone.
    #[test]
    fn an_undo_without_a_place_is_its_inverse() {
        let front = ordered_front("a.test", PathRule::prefix("/"), RulePosition::Pre);
        let mut state = state_with_cluster();
        dispatch_ok(&mut state, add_front(false, &front));
        let undo = state
            .undo_for(&remove_front(false, &front))
            .expect("a removal has an inverse");
        assert!(undo.place.is_some(), "a frontend has a place");
        let inverse = serde_json::to_string(&undo.request).expect("serialize the inverse");
        let read: Undo = serde_json::from_str(&inverse).expect("an undo without a place");
        assert_eq!(read, Undo::from(undo.request));
    }

    /// Some orders are taken back once other ones were given, in any order: nothing is left
    /// of them, and the state replays what the other ones alone make of it. Random rules,
    /// most of them in the trie, on hostnames that share regex segments, on both protocols.
    /// Now and then, the state is one that an older release wrote, and numbers nothing.
    ///
    /// Two orders on one object are taken back from the newest, which is up to the caller,
    /// and [`ConfigState::undo`] says what an addition can leave of a regex segment: the
    /// walk does neither.
    ///
    /// To SEE THIS RED: in `ConfigState::undo`, leave its new number to a frontend that had
    /// none. In `ConfigState::place_of`, do not call `number_inherited_segments`.
    #[test]
    fn the_orders_taken_back_leave_no_trace_over_random_changes() {
        const HOSTNAMES: [&str; 5] = [
            "/a+/.example.com",
            "x./a+/.example.com",
            "/b+/.example.com",
            "x./b+/.example.com",
            "www.example.com",
        ];
        let numberless = |state: &ConfigState| ConfigState {
            clusters: state.clusters.to_owned(),
            http_fronts: state.http_fronts.to_owned(),
            https_fronts: state.https_fronts.to_owned(),
            ..ConfigState::new()
        };

        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut draw = |bound: usize| -> usize {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        let (mut taken_back, mut moved) = (0_usize, 0_usize);
        // The state without the orders that are taken back.
        let mut state = state_with_cluster();
        for step in 0..800 {
            if draw(4) == 0 {
                state = numberless(&state);
            }
            let mut changed = state.to_owned();
            let mut undos: Vec<(String, Undo)> = Vec::new();
            for _ in 0..=draw(8) {
                let https = draw(4) == 0;
                let hostname = HOSTNAMES[draw(HOSTNAMES.len())];
                let position = [RulePosition::Pre, RulePosition::Tree][draw(5).min(1)];
                let front = RequestHttpFrontend {
                    position: position.into(),
                    ..regex_test_front(https, hostname, PathRule::prefix("/"))
                };
                let route = replayed_route(https, &front);
                if undos.iter().any(|(other, _)| *other == route) {
                    continue;
                }
                let is_addition = draw(2) == 0;
                let order = if is_addition {
                    add_front(https, &front)
                } else {
                    remove_front(https, &front)
                };
                let undo = changed.undo_for(&order);
                let order = order.into();
                let is_accepted = changed.dispatch(&order).is_ok();
                let may_leave_a_segment = is_addition && hostname.contains('/');
                if is_accepted && !may_leave_a_segment && draw(3) != 0 {
                    undos.push((route, undo.expect("an inverse")));
                } else {
                    assert_eq!(
                        state.dispatch(&order).is_ok(),
                        is_accepted,
                        "an order on another object does not depend on them"
                    );
                }
            }
            let mut without_places = changed.to_owned();
            while !undos.is_empty() {
                let (_, undo) = undos.swap_remove(draw(undos.len()));
                changed.undo(&handed_over(&undo)).expect("it is taken back");
                without_places
                    .undo(&undo.request.into())
                    .expect("it is taken back");
                taken_back += 1;
            }
            assert_eq!(
                replayed_routes(&changed),
                replayed_routes(&state),
                "at step {step}"
            );
            assert_eq!(configuration(&changed), configuration(&state));
            moved += usize::from(replayed_routes(&without_places) != replayed_routes(&state));
            state = changed;
        }
        assert!(
            taken_back > 500 && moved > 50,
            "{taken_back} orders were taken back, and the inverses alone moved a rule {moved} times"
        );
    }

    /// The trie tells two regex segments apart by their source, ASCII case
    /// included (`anchored_segment`, `crates/proto/src/router/pattern_trie.rs`), so
    /// `/App[0-9]+/` and `/app[0-9]+/` are two segments of one trie node, and
    /// their hostnames two trie groups. Added around an open hostname, on a
    /// running worker the node tries `/App[0-9]+/`, then `/[a-z0-9]+/`, then
    /// `/app[0-9]+/`, and the replay follows, on both protocols.
    ///
    /// To SEE THIS RED: in `trie_labels`, ASCII-lowercase the regex labels as
    /// the literal ones (`label.to_ascii_lowercase()` in place of
    /// `label.to_owned()`). The two spellings then share one segment and one
    /// group, numbered by the first, and `/app[0-9]+/.example.com` is replayed
    /// ahead of the open hostname.
    #[test]
    fn two_regex_labels_differing_only_in_ascii_case_are_two_segments() {
        for https in [false, true] {
            let upper =
                regex_test_front(https, "/App[0-9]+/.example.com", PathRule::prefix("/admin"));
            let open = regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::regex("/.*"));
            let lower =
                regex_test_front(https, PROTECTED_REGEX_HOSTNAME, PathRule::prefix("/admin"));
            let mut state = state_with_cluster();
            for front in [&upper, &open, &lower] {
                dispatch_ok(&mut state, add_front(https, front));
            }
            let (fronts, segments) = if https {
                (&state.https_fronts, &state.https_regex_segments_order)
            } else {
                (&state.http_fronts, &state.http_regex_segments_order)
            };
            assert_eq!(segments.len(), 3, "each spelling is a segment of its own");
            assert_eq!(
                fronts
                    .values()
                    .map(front_order_group)
                    .collect::<HashSet<_>>()
                    .len(),
                3,
                "each spelling is a trie group of its own"
            );
            assert_eq!(
                replayed_routes(&state),
                [&upper, &open, &lower].map(|front| replayed_route(https, front)),
                "the segments are created in the order they entered the trie"
            );
        }
    }

    /// The router takes `bücher.test` and `xn--bcher-kva.test` for one hostname
    /// (`tree_hostname_to_ascii`, `crates/proto/src/router/mod.rs`), whose path
    /// rules answer by the order they were added in. The replay kept each
    /// spelling apart, sorted by key: an open `REGEX /.*` on the second, added
    /// before a protected `EQUALS /admin` on the first, came after it, and
    /// answered `/admin` on every worker built from the state.
    ///
    /// To SEE THIS RED: in `ascii_labels`, ASCII-lowercase every hostname.
    #[test]
    fn the_spellings_of_one_hostname_are_replayed_in_the_order_they_were_added() {
        for (open, protected) in [
            ("xn--bcher-kva.test", "bücher.test"),
            ("xn--bcher-kva.test.", "BÜCHER.test."),
            // IDNA maps this full stop to a dot.
            ("example。test", "example.test"),
            ("/app[0-9]+/.xn--bcher-kva.test", "/app[0-9]+/.bücher.test"),
        ] {
            let open = ordered_front(open, PathRule::regex("/.*"), RulePosition::Tree);
            let protected =
                ordered_front(protected, PathRule::equals("/admin"), RulePosition::Tree);
            let added = [open.to_string(), protected.to_string()];
            assert!(added[0] > added[1], "the pair is in the order of its keys");
            let mut state = state_with_cluster();
            for front in [open, protected] {
                dispatch_ok(&mut state, RequestType::AddHttpFrontend(front));
            }
            assert_eq!(replayed_routes(&state), added);
        }
    }

    /// Hostnames cross one regex segment of the trie whatever the spelling of
    /// their other labels. The segment therefore keeps its place when its
    /// oldest hostname leaves and another spelling stays.
    ///
    /// To SEE THIS RED: in `regex_segments`, split `front.hostname` as it is
    /// written. The segment that stays is then the youngest of its node.
    #[test]
    fn the_spellings_of_one_hostname_share_their_regex_segments() {
        for (oldest, younger, respelled) in [
            (
                "/[a-z0-9]+/.bücher.test",
                "/app[0-9]+/.xn--bcher-kva.test",
                "/[a-z0-9]+/.xn--bcher-kva.test",
            ),
            // IDNA maps this full stop to a dot, which ends the hostname, or
            // starts a regex label.
            (
                "/[a-z0-9]+/.example.test。",
                "/app[0-9]+/.example.test",
                "/[a-z0-9]+/.example.test",
            ),
            (
                "foo。/[a-z0-9]+/.example.test",
                "/app[0-9]+/.example.test",
                "/[a-z0-9]+/.example.test",
            ),
        ] {
            for https in [false, true] {
                let front =
                    |hostname| regex_test_front(https, hostname, PathRule::prefix("/admin"));
                let mut state = state_with_cluster();
                for request in [
                    add_front(https, &front(oldest)),
                    add_front(https, &front(younger)),
                    add_front(https, &front(respelled)),
                    remove_front(https, &front(oldest)),
                ] {
                    dispatch_ok(&mut state, request);
                }
                assert_eq!(
                    replayed_routes(&state),
                    [respelled, younger].map(|hostname| replayed_route(https, &front(hostname))),
                    "the segment of {oldest} outlives it"
                );
            }
        }
    }

    /// A regex segment's key holds its hostname from the segment's regex label
    /// to the end, so the keys of one hostname hold a number of bytes
    /// quadratic in its number of regex labels, held by the main process and
    /// by every worker, twice once a removal has counted them
    /// (`ConfigState::http_regex_segment_rules`), and serialized once. The
    /// main process refuses a hostname longer than `MAX_HOSTNAME_LENGTH`,
    /// 4,096 bytes (`validate_frontend_request`, `crates/bin/src/command/requests.rs`),
    /// and the shortest regex label the state splits is `//`, an empty regex
    /// ([`trie_labels`]), so a hostname at that bound holds 1,365 of them before
    /// a last label `a`.
    /// These are the figures `doc/configure.md` and the `CHANGELOG.md` quote:
    /// the key bytes, without the maps' own per-entry overhead, and the bytes of
    /// the JSON a `sozu upgrade` hands over for the map.
    #[test]
    fn the_regex_segments_of_the_longest_hostname_hold_a_quadratic_number_of_bytes() {
        let hostname = format!("{}a", "//.".repeat(1365));
        assert_eq!(
            hostname.len(),
            4096,
            "the longest hostname the main process accepts"
        );
        let front = regex_test_front(false, &hostname, PathRule::prefix("/"));
        let second = regex_test_front(false, &hostname, PathRule::prefix("/api"));
        let mut state = state_with_cluster();
        for added in [&front, &second] {
            dispatch_ok(&mut state, add_front(false, added));
        }
        dispatch_ok(&mut state, remove_front(false, &second));

        let segments = &state.http_regex_segments_order;
        let held: usize = segments.keys().map(String::len).sum();
        let serialized = serde_json::to_string(segments)
            .expect("serialize the segment numbers")
            .len();
        let counted: usize = state
            .http_regex_segment_rules
            .as_ref()
            .expect("the removal of a rule with a regex label counts the rules")
            .keys()
            .map(String::len)
            .sum();
        assert_eq!(segments.len(), 1365, "one segment per regex label");
        assert_eq!(held, 2_815_995, "bytes held by the segment keys");
        assert_eq!(counted, held, "the counts repeat the keys");
        assert_eq!(
            serialized, 2_822_821,
            "bytes of the serialized segment numbers"
        );
    }

    #[test]
    fn count_frontends_across_types() {
        let mut state: ConfigState = Default::default();

        assert_eq!(state.count_frontends(), 0);

        // add an HTTP frontend
        state
            .dispatch(
                &RequestType::AddHttpFrontend(RequestHttpFrontend {
                    cluster_id: Some(String::from("cluster_1")),
                    hostname: String::from("example.com"),
                    path: PathRule::prefix(String::from("/")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    position: RulePosition::Tree.into(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        assert_eq!(state.count_frontends(), 1);

        // add an HTTPS frontend
        state
            .dispatch(
                &RequestType::AddHttpsFrontend(RequestHttpFrontend {
                    cluster_id: Some(String::from("cluster_1")),
                    hostname: String::from("secure.example.com"),
                    path: PathRule::prefix(String::from("/")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8443),
                    position: RulePosition::Tree.into(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        assert_eq!(state.count_frontends(), 2);

        // add a TCP frontend
        state
            .dispatch(
                &RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: String::from("cluster_2"),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 5432),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        assert_eq!(state.count_frontends(), 3);

        // add a second TCP frontend on the same cluster
        state
            .dispatch(
                &RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: String::from("cluster_2"),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 5433),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        assert_eq!(state.count_frontends(), 4);

        // remove the HTTP frontend
        state
            .dispatch(
                &RequestType::RemoveHttpFrontend(RequestHttpFrontend {
                    cluster_id: Some(String::from("cluster_1")),
                    hostname: String::from("example.com"),
                    path: PathRule::prefix(String::from("/")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    position: RulePosition::Tree.into(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        assert_eq!(state.count_frontends(), 3);
    }

    /// A state that holds an HTTPS listener requiring a client certificate
    /// must rebuild it on `AddHttpsListenerWithClientAuth`: those requests
    /// are the initial state of every new worker, the saved state file and
    /// the reload diff, and a peer that predates mutual TLS would build the
    /// listener without client auth from `AddHttpsListener`.
    #[test]
    fn https_listener_requests_carry_client_auth_on_their_own_verb() {
        let mtls_address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let plain_address = SocketAddress::new_v4(127, 0, 0, 1, 8444);
        let mtls = HttpsListenerConfig {
            client_auth: Some(ClientAuthMode::ClientAuthRequired as i32),
            client_ca_certificates: vec!["CLIENT CA PEM".to_owned()],
            ..make_https_listener(mtls_address)
        };

        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpsListenerWithClientAuth(mtls.clone()).into())
            .expect("the mTLS verb must add the listener to the state");
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(plain_address)).into())
            .expect("the historical verb must keep adding listeners without client auth");
        assert_eq!(
            state.https_listeners.len(),
            2,
            "both verbs add a listener to the same state"
        );

        let https_adds = |requests: Vec<Request>| -> Vec<(SocketAddress, bool)> {
            requests
                .into_iter()
                .filter_map(|request| match request.request_type {
                    Some(RequestType::AddHttpsListener(listener)) => {
                        Some((listener.address, false))
                    }
                    Some(RequestType::AddHttpsListenerWithClientAuth(listener)) => {
                        Some((listener.address, true))
                    }
                    _ => None,
                })
                .collect()
        };
        let mut generated = https_adds(state.generate_requests());
        generated.sort_by_key(|(address, _)| address.port);
        assert_eq!(
            generated,
            vec![(mtls_address, true), (plain_address, false)],
            "generate_requests must put only the listener asking for a client certificate on the mTLS verb"
        );

        let diff = https_adds(ConfigState::new().diff(&state));
        assert!(
            diff.contains(&(mtls_address, true)) && !diff.contains(&(mtls_address, false)),
            "the reload diff must add the mTLS listener on the mTLS verb: {diff:?}"
        );
    }

    /// A configuration reload must be able to refresh the CA bundle or the
    /// CRLs of a running listener: replaying `AddHttpsListener` is refused
    /// for an address the state holds, so the reload sends the patch
    /// `client_auth_refresh` builds, and the state applies it.
    #[test]
    fn a_reload_refreshes_the_client_auth_policy_of_a_running_listener() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        let with_crl = |crl: &str| HttpsListenerConfig {
            client_auth: Some(ClientAuthMode::ClientAuthRequired as i32),
            client_ca_certificates: vec!["CLIENT CA PEM".to_owned()],
            client_ca_crls: vec![crl.to_owned()],
            ..make_https_listener(address)
        };

        let mut state = ConfigState::new();
        assert_eq!(
            state.client_auth_refresh(&with_crl("CRL 1")),
            None,
            "a listener the state does not hold is added, not patched"
        );
        state
            .dispatch(&RequestType::add_https_listener(with_crl("CRL 1")).into())
            .expect("add the listener");
        assert_eq!(
            state.client_auth_refresh(&with_crl("CRL 1")),
            None,
            "an unchanged policy needs no patch"
        );
        assert!(
            matches!(
                state.dispatch(&RequestType::add_https_listener(with_crl("CRL 2")).into()),
                Err(StateError::Exists { .. })
            ),
            "precondition: replaying the add for a held address is refused"
        );

        let patch = state
            .client_auth_refresh(&with_crl("CRL 2"))
            .expect("a refreshed CRL must produce a patch");
        assert_eq!(patch.address, address);
        assert_eq!(
            patch.client_auth_policy,
            Some(with_crl("CRL 2").client_auth_policy())
        );
        assert_eq!(
            UpdateHttpsListenerConfig {
                client_auth_policy: None,
                ..patch.clone()
            },
            UpdateHttpsListenerConfig {
                address,
                ..Default::default()
            },
            "the patch carries the policy and nothing else"
        );

        state
            .dispatch(&RequestType::update_https_listener(patch).into())
            .expect("the state must apply the policy patch");
        let running = state
            .https_listeners
            .values()
            .next()
            .expect("the listener is still there");
        assert_eq!(running.client_ca_crls, vec!["CRL 2".to_owned()]);
        assert_eq!(
            state.client_auth_refresh(&with_crl("CRL 2")),
            None,
            "once applied, the same reload has nothing left to refresh"
        );
    }

    // ── helpers ────────────────────────────────────────────────────────────────

    fn make_https_listener(address: SocketAddress) -> HttpsListenerConfig {
        HttpsListenerConfig {
            address,
            sticky_name: "SOZUBALANCEID".to_owned(),
            front_timeout: 60,
            back_timeout: 30,
            connect_timeout: 3,
            request_timeout: 10,
            ..Default::default()
        }
    }

    fn make_http_listener(address: SocketAddress) -> HttpListenerConfig {
        HttpListenerConfig {
            address,
            sticky_name: "SOZUBALANCEID".to_owned(),
            front_timeout: 60,
            back_timeout: 30,
            connect_timeout: 3,
            request_timeout: 10,
            ..Default::default()
        }
    }

    fn make_tcp_listener(address: SocketAddress) -> TcpListenerConfig {
        TcpListenerConfig {
            address,
            front_timeout: 60,
            back_timeout: 30,
            connect_timeout: 3,
            ..Default::default()
        }
    }

    fn make_udp_listener(address: SocketAddress, active: bool) -> UdpListenerConfig {
        UdpListenerConfig {
            interface: None,
            address,
            public_address: None,
            front_timeout: 30,
            back_timeout: 30,
            max_rx_datagram_size: 1500,
            max_flows: 0,
            active,
        }
    }

    /// Runtime refusal must restore an activation only when the request would
    /// have changed the stored flag. This keeps the inverse scoped to the
    /// exact `(protocol, address, interface)` listener and prevents a repeated
    /// activation failure from deactivating an already-live listener.
    #[test]
    fn activation_rollback_restores_the_prior_flag_for_every_listener_type() {
        let mut state = ConfigState::new();
        let cases = [
            (ListenerType::Http, 8200),
            (ListenerType::Https, 8201),
            (ListenerType::Tcp, 8202),
            (ListenerType::Udp, 8203),
        ];

        for (listener_type, port) in cases {
            let address = SocketAddress::new_v4(127, 0, 0, 1, port);
            let interface = Some(format!("test-{port}"));
            let proxy: i32 = listener_type.into();
            let add = match listener_type {
                ListenerType::Http => RequestType::AddHttpListener(with_interface(
                    make_http_listener(address),
                    |listener| listener.interface = interface.to_owned(),
                )),
                ListenerType::Https => RequestType::AddHttpsListener(with_interface(
                    make_https_listener(address),
                    |listener| listener.interface = interface.to_owned(),
                )),
                ListenerType::Tcp => RequestType::AddTcpListener(with_interface(
                    make_tcp_listener(address),
                    |listener| listener.interface = interface.to_owned(),
                )),
                ListenerType::Udp => RequestType::AddUdpListener(with_interface(
                    make_udp_listener(address, false),
                    |listener| listener.interface = interface.to_owned(),
                )),
            };
            state
                .dispatch(&add.into())
                .expect("the inactive listener must be recorded");

            let activate = ActivateListener {
                address,
                proxy,
                from_scm: false,
                interface: interface.to_owned(),
            };
            let rollback = state
                .rollback_for(&RequestType::ActivateListener(activate.to_owned()))
                .expect("an inactive listener must receive an activation rollback");
            assert!(matches!(
                rollback.request_type,
                Some(RequestType::DeactivateListener(DeactivateListener {
                    address: rollback_address,
                    proxy,
                    to_scm: false,
                    interface: rollback_interface,
                })) if rollback_address == address
                    && proxy == activate.proxy
                    && rollback_interface == interface
            ));

            state
                .dispatch(&RequestType::ActivateListener(activate.to_owned()).into())
                .expect("the listener must become active in the stored state");
            assert!(
                state
                    .rollback_for(&RequestType::ActivateListener(activate))
                    .is_none(),
                "repeating activation for an already-active {listener_type:?} listener must not create a deactivation rollback"
            );
        }
    }

    /// Mandatory roundtrip guard for the UDP control-plane data model.
    ///
    /// 1. Build a state holding an active UDP listener + UDP frontend, run
    ///    `generate_requests()`, replay every emitted request into a fresh
    ///    `ConfigState`, and assert the two states are byte-for-byte equal.
    /// 2. Prove a `diff()` between an empty state and the UDP-bearing state
    ///    produces requests that, replayed, reconstruct the UDP listener and
    ///    frontend (a hot-add path), and that the reverse diff tears them
    ///    down again.
    #[test]
    fn test_udp_state_roundtrip() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 5353);

        let mut state = ConfigState::default();
        state
            .dispatch(&RequestType::AddUdpListener(make_udp_listener(address, true)).into())
            .expect("could not add udp listener");
        state
            .dispatch(
                &RequestType::ActivateListener(ActivateListener {
                    interface: None,
                    address,
                    proxy: ListenerType::Udp.into(),
                    from_scm: false,
                })
                .into(),
            )
            .expect("could not activate udp listener");
        state
            .dispatch(
                &RequestType::AddUdpFrontend(RequestUdpFrontend {
                    cluster_id: "udp_cluster".to_string(),
                    address,
                    tags: BTreeMap::from([("owner".to_string(), "team".to_string())]),
                })
                .into(),
            )
            .expect("could not add udp frontend");

        assert_eq!(state.udp_listeners.len(), 1);
        assert!(state.udp_listeners[&address.into()].active);
        assert_eq!(
            state.udp_fronts.get("udp_cluster").map(Vec::len),
            Some(1usize)
        );

        // `request_counts` is a runtime census side-effect of `dispatch`; it
        // diverges by construction whenever the number/shape of replayed
        // requests differs from the originals, so compare the logical config
        // with the census cleared on both sides.
        let logical = |s: &ConfigState| {
            let mut c = s.clone();
            c.request_counts.clear();
            c
        };

        // 1. generate_requests → replay → equal
        let mut replayed = ConfigState::default();
        for request in state.generate_requests() {
            replayed
                .dispatch(&request)
                .expect("could not replay generated request");
        }
        assert_eq!(
            logical(&state),
            logical(&replayed),
            "UDP listener + frontend must survive generate_requests → replay"
        );

        // 2. diff from empty reconstructs the UDP objects
        let empty = ConfigState::default();
        let mut from_diff = ConfigState::default();
        for request in empty.diff(&state) {
            from_diff
                .dispatch(&request)
                .expect("could not replay diff request");
        }
        assert_eq!(
            logical(&state),
            logical(&from_diff),
            "diff(empty -> state) must reconstruct the UDP listener + frontend"
        );

        // reverse diff tears them back down to empty
        let mut torn_down = state.clone();
        for request in state.diff(&empty) {
            torn_down
                .dispatch(&request)
                .expect("could not replay teardown diff request");
        }
        assert!(
            torn_down.udp_listeners.is_empty(),
            "diff(state -> empty) must remove the UDP listener"
        );
        assert!(
            torn_down
                .udp_fronts
                .get("udp_cluster")
                .map(Vec::is_empty)
                .unwrap_or(true),
            "diff(state -> empty) must remove the UDP frontend"
        );

        // update path: a partial patch mutates the stored listener in place
        state
            .dispatch(
                &RequestType::UpdateUdpListener(UpdateUdpListenerConfig {
                    address,
                    max_flows: Some(4096),
                    front_timeout: Some(15),
                    ..Default::default()
                })
                .into(),
            )
            .expect("could not update udp listener");
        let updated = &state.udp_listeners[&address.into()];
        assert_eq!(updated.max_flows, 4096);
        assert_eq!(updated.front_timeout, 15);
        assert_eq!(
            updated.back_timeout, 30,
            "unpatched field must be preserved"
        );
    }

    /// Mandatory roundtrip + identity guard for SNI/ALPN-scoped TCP
    /// frontends (sozu-proxy/sozu#1279).
    ///
    /// 1. Build a state holding a TCP listener with non-default SNI-preread
    ///    knobs plus two SNI-scoped frontends on the same address, run
    ///    `generate_requests()`, replay every emitted request into a fresh
    ///    `ConfigState`, and assert the two states are byte-for-byte equal.
    /// 2. Prove `diff()` between an empty state and this state reconstructs
    ///    the listener + both frontends (hot-add), and the reverse diff
    ///    tears them back down.
    /// 3. Prove add/remove identity is `(address, sni, alpn)`: removing one
    ///    SNI-scoped sibling leaves the other untouched, and a
    ///    address-only removal (mismatched sni/alpn) is rejected rather
    ///    than silently nuking every frontend at that address.
    #[test]
    fn test_tcp_sni_alpn_state_roundtrip() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 6443);

        let mut state = ConfigState::default();
        state
            .dispatch(
                &RequestType::AddTcpListener(TcpListenerConfig {
                    address,
                    front_timeout: 60,
                    back_timeout: 30,
                    connect_timeout: 3,
                    active: true,
                    sni_preread_timeout: Some(2),
                    sni_preread_max_bytes: Some(8192),
                    ..Default::default()
                })
                .into(),
            )
            .expect("could not add tcp listener");
        state
            .dispatch(
                &RequestType::ActivateListener(ActivateListener {
                    interface: None,
                    address,
                    proxy: ListenerType::Tcp.into(),
                    from_scm: false,
                })
                .into(),
            )
            .expect("could not activate tcp listener");

        let frontend_a = RequestTcpFrontend {
            cluster_id: "cluster_sni_a".to_string(),
            address,
            tags: BTreeMap::new(),
            sni: Some("example.com".to_string()),
            alpn: vec!["h2".to_string()],
        };
        let frontend_b = RequestTcpFrontend {
            cluster_id: "cluster_sni_b".to_string(),
            address,
            tags: BTreeMap::new(),
            sni: Some("other.example.com".to_string()),
            alpn: vec![],
        };
        state
            .dispatch(&RequestType::AddTcpFrontend(frontend_a.clone()).into())
            .expect("could not add sni-a tcp frontend");
        state
            .dispatch(&RequestType::AddTcpFrontend(frontend_b.clone()).into())
            .expect("could not add sni-b tcp frontend");

        assert_eq!(state.tcp_listeners.len(), 1);
        assert!(state.tcp_listeners[&address.into()].active);
        assert_eq!(
            state.tcp_listeners[&address.into()].sni_preread_timeout,
            Some(2)
        );
        assert_eq!(
            state.tcp_listeners[&address.into()].sni_preread_max_bytes,
            Some(8192)
        );
        assert_eq!(state.count_tcp_frontends_raw(), 2);

        // `request_counts` is a runtime census side-effect of `dispatch`; it
        // diverges by construction whenever the number/shape of replayed
        // requests differs from the originals, so compare the logical config
        // with the census cleared on both sides.
        let logical = |s: &ConfigState| {
            let mut c = s.clone();
            c.request_counts.clear();
            c
        };

        // 1. generate_requests → replay → equal
        let mut replayed = ConfigState::default();
        for request in state.generate_requests() {
            replayed
                .dispatch(&request)
                .expect("could not replay generated request");
        }
        assert_eq!(
            logical(&state),
            logical(&replayed),
            "SNI/ALPN TCP listener + frontends must survive generate_requests → replay"
        );

        // 2. diff from empty reconstructs the TCP objects
        let empty = ConfigState::default();
        let mut from_diff = ConfigState::default();
        for request in empty.diff(&state) {
            from_diff
                .dispatch(&request)
                .expect("could not replay diff request");
        }
        assert_eq!(
            logical(&state),
            logical(&from_diff),
            "diff(empty -> state) must reconstruct the tcp listener + both sni frontends"
        );

        // reverse diff tears them back down to empty
        let mut torn_down = state.clone();
        for request in state.diff(&empty) {
            torn_down
                .dispatch(&request)
                .expect("could not replay teardown diff request");
        }
        assert!(
            torn_down.tcp_listeners.is_empty(),
            "diff(state -> empty) must remove the tcp listener"
        );
        assert_eq!(
            torn_down.count_tcp_frontends_raw(),
            0,
            "diff(state -> empty) must remove both sni frontends"
        );

        // 3a. an address-only removal (mismatched sni/alpn) must not match
        // either sibling — identity is (address, sni, alpn), not address
        // alone.
        let mismatched_removal = state.dispatch(
            &RequestType::RemoveTcpFrontend(RequestTcpFrontend {
                cluster_id: "cluster_sni_a".to_string(),
                address,
                tags: BTreeMap::new(),
                sni: None,
                alpn: vec![],
            })
            .into(),
        );
        assert!(
            mismatched_removal.is_err(),
            "removing by address alone (no matching sni/alpn) must be rejected"
        );
        assert_eq!(
            state.count_tcp_frontends_raw(),
            2,
            "a rejected mismatched removal must not change either sibling"
        );

        // 3b. removing the exact (address, sni, alpn) identity of frontend_a
        // must drop only that entry and leave frontend_b untouched.
        state
            .dispatch(&RequestType::RemoveTcpFrontend(frontend_a).into())
            .expect("could not remove sni-a tcp frontend");
        assert_eq!(state.count_tcp_frontends_raw(), 1);
        let remaining = state
            .tcp_fronts
            .get("cluster_sni_b")
            .expect("cluster_sni_b bucket must survive");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].sni, Some("other.example.com".to_string()));
    }

    const TCP_PERM_CLUSTER: &str = "tcp_perm";

    /// A TCP frontend request whose `route` tag identifies it in order checks.
    fn tcp_frontend_request(
        cluster_id: &str,
        address: SocketAddress,
        sni: Option<&str>,
        alpn: &[&str],
        route: &str,
    ) -> RequestTcpFrontend {
        RequestTcpFrontend {
            cluster_id: cluster_id.to_string(),
            address,
            tags: BTreeMap::from([("route".to_string(), route.to_string())]),
            sni: sni.map(str::to_string),
            alpn: alpn.iter().map(|protocol| protocol.to_string()).collect(),
        }
    }

    /// Four admissible frontends of ONE cluster, already in canonical form
    /// (lowercase sni, sorted alpn), tagged `A`..`D`.
    fn tcp_permutation_fixture() -> [RequestTcpFrontend; 4] {
        [
            tcp_frontend_request(
                TCP_PERM_CLUSTER,
                SocketAddress::new_v4(127, 0, 0, 1, 7001),
                None,
                &[],
                "A",
            ),
            tcp_frontend_request(
                TCP_PERM_CLUSTER,
                SocketAddress::new_v4(127, 0, 0, 1, 7002),
                Some("b.example.com"),
                &["h2"],
                "B",
            ),
            tcp_frontend_request(
                TCP_PERM_CLUSTER,
                SocketAddress::new_v4(127, 0, 0, 1, 7002),
                Some("b.example.com"),
                &["http/1.1"],
                "C",
            ),
            tcp_frontend_request(
                TCP_PERM_CLUSTER,
                SocketAddress::new_v4(127, 0, 0, 1, 7003),
                Some("d.example.com"),
                &[],
                "D",
            ),
        ]
    }

    /// A state built by dispatching `AddTcpFrontend` in the given order, so the
    /// stored per-cluster `Vec` order is exactly the dispatch order.
    fn tcp_state(requests: &[RequestTcpFrontend]) -> ConfigState {
        let mut state = ConfigState::default();
        for request in requests {
            state
                .dispatch(&RequestType::AddTcpFrontend(request.clone()).into())
                .expect("could not add the test tcp frontend");
        }
        state
    }

    /// The `route` tags of one cluster's stored TCP bucket, in stored order.
    fn tcp_route_order(state: &ConfigState, cluster_id: &str) -> Vec<String> {
        state
            .tcp_fronts
            .get(cluster_id)
            .map(|bucket| {
                bucket
                    .iter()
                    .map(|front| front.tags["route"].clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Per-cluster sets of complete TCP frontend records, empty buckets dropped.
    fn tcp_semantic(state: &ConfigState) -> BTreeMap<String, BTreeSet<TcpFrontend>> {
        state
            .tcp_fronts
            .iter()
            .filter(|(_, bucket)| !bucket.is_empty())
            .map(|(cluster_id, bucket)| (cluster_id.to_string(), bucket.iter().cloned().collect()))
            .collect()
    }

    /// `from.diff(to)`, asserting neither input state was modified.
    fn diff_leaving_inputs_unchanged(from: &ConfigState, to: &ConfigState) -> Vec<Request> {
        let from_before = from.clone();
        let to_before = to.clone();
        let requests = from.diff(to);
        assert!(
            *from == from_before,
            "diff must leave the source state unchanged"
        );
        assert!(
            *to == to_before,
            "diff must leave the target state unchanged"
        );
        assert_eq!(
            from.tcp_fronts, from_before.tcp_fronts,
            "diff must preserve the source stored tcp order"
        );
        assert_eq!(
            to.tcp_fronts, to_before.tcp_fronts,
            "diff must preserve the target stored tcp order"
        );
        requests
    }

    /// A pure permutation of complete TCP frontends within one cluster is not
    /// a semantic change: no orders, and the debug replay postcondition holds.
    #[test]
    fn diff_tcp_pure_permutation_of_complete_frontends_emits_no_orders() {
        let [a, b, c, d] = tcp_permutation_fixture();
        let original = tcp_state(&[a.clone(), b.clone(), c.clone(), d.clone()]);
        let permuted = tcp_state(&[d, c, a, b]);

        assert_eq!(
            tcp_route_order(&original, TCP_PERM_CLUSTER),
            ["A", "B", "C", "D"]
        );
        assert_eq!(
            tcp_route_order(&permuted, TCP_PERM_CLUSTER),
            ["D", "C", "A", "B"]
        );
        assert_ne!(
            original.tcp_fronts, permuted.tcp_fronts,
            "the stored vectors must differ in order for this test to be meaningful"
        );
        assert_eq!(tcp_semantic(&original), tcp_semantic(&permuted));

        assert!(
            diff_leaving_inputs_unchanged(&original, &permuted).is_empty(),
            "a pure permutation must emit no orders"
        );
        assert!(
            diff_leaving_inputs_unchanged(&permuted, &original).is_empty(),
            "the reverse permutation must emit no orders"
        );
    }

    /// `[A] -> [C, A]` is exactly the semantic addition of `C`.
    #[test]
    fn diff_tcp_prepended_frontend_emits_only_the_semantic_addition() {
        let [a, _, c, _] = tcp_permutation_fixture();
        let from = tcp_state(std::slice::from_ref(&a));
        let to = tcp_state(&[c.clone(), a.clone()]);
        assert_eq!(tcp_route_order(&to, TCP_PERM_CLUSTER), ["C", "A"]);

        let requests = diff_leaving_inputs_unchanged(&from, &to);
        let expected: Request = RequestType::AddTcpFrontend(c.clone()).into();
        assert_eq!(requests, vec![expected]);

        let replayed = replay_diff(&from, &requests);
        assert_eq!(
            tcp_route_order(&replayed, TCP_PERM_CLUSTER),
            ["A", "C"],
            "replay appends the added frontend to the stored bucket"
        );
        assert_eq!(tcp_semantic(&replayed), tcp_semantic(&to));

        let reverse = diff_leaving_inputs_unchanged(&to, &from);
        let expected_removal: Request = RequestType::RemoveTcpFrontend(c).into();
        assert_eq!(reverse, vec![expected_removal]);
        let reverted = replay_diff(&to, &reverse);
        assert_eq!(tcp_route_order(&reverted, TCP_PERM_CLUSTER), ["A"]);
        assert_eq!(tcp_semantic(&reverted), tcp_semantic(&from));
    }

    /// Rebuilding several clusters' TCP frontends from an empty state replays
    /// to the same per-cluster sets of complete records, with no empty bucket
    /// introduced; tearing them down normalizes away the emptied buckets.
    #[test]
    fn diff_tcp_reconstruction_from_empty_replays_to_same_semantic_sets() {
        let [a, b, c, _] = tcp_permutation_fixture();
        let cluster_x = "tcp_x";
        let cluster_y = "tcp_y";
        let mut x_a = a;
        let mut x_b = b;
        let mut x_c = c;
        x_a.cluster_id = cluster_x.to_string();
        x_b.cluster_id = cluster_x.to_string();
        x_c.cluster_id = cluster_x.to_string();
        let y_d = tcp_frontend_request(
            cluster_y,
            SocketAddress::new_v4(127, 0, 0, 1, 7003),
            Some("d.example.com"),
            &[],
            "D",
        );
        let y_e = tcp_frontend_request(
            cluster_y,
            SocketAddress::new_v4(127, 0, 0, 1, 7004),
            None,
            &[],
            "E",
        );

        let empty = ConfigState::default();
        let target = tcp_state(&[x_c, y_e, x_a, y_d, x_b]);
        assert_eq!(tcp_route_order(&target, cluster_x), ["C", "A", "B"]);
        assert_eq!(tcp_route_order(&target, cluster_y), ["E", "D"]);

        let requests = diff_leaving_inputs_unchanged(&empty, &target);
        assert_eq!(requests.len(), 5);
        assert!(
            requests.iter().all(|request| matches!(
                request.request_type,
                Some(RequestType::AddTcpFrontend(_))
            )),
            "reconstruction from empty must only add tcp frontends"
        );

        let replayed = replay_diff(&empty, &requests);
        assert_eq!(tcp_semantic(&replayed), tcp_semantic(&target));
        assert_eq!(replayed.tcp_fronts.len(), 2);
        assert!(
            replayed
                .tcp_fronts
                .values()
                .all(|bucket| !bucket.is_empty()),
            "replay must not introduce empty buckets"
        );

        let teardown = diff_leaving_inputs_unchanged(&target, &empty);
        assert_eq!(teardown.len(), 5);
        let torn_down = replay_diff(&target, &teardown);
        assert!(tcp_semantic(&torn_down).is_empty());
        assert_eq!(tcp_semantic(&torn_down), tcp_semantic(&empty));
    }

    /// `state.diff(&state)` is empty and, like every diff call, leaves the
    /// exact stored per-cluster order untouched.
    #[test]
    fn diff_tcp_self_is_empty_and_preserves_stored_order() {
        let [a, b, c, d] = tcp_permutation_fixture();
        let state = tcp_state(&[d, a, c, b]);

        let bucket = state
            .tcp_fronts
            .get(TCP_PERM_CLUSTER)
            .expect("the test cluster bucket must exist");
        assert!(
            !bucket.windows(2).all(|pair| pair[0] <= pair[1]),
            "the fixture bucket must be deliberately non-sorted"
        );
        assert_eq!(
            tcp_route_order(&state, TCP_PERM_CLUSTER),
            ["D", "A", "C", "B"]
        );

        let before = state.clone();
        let stored_before = state.tcp_fronts.clone();
        assert!(
            diff_leaving_inputs_unchanged(&state, &state).is_empty(),
            "a state diffed against itself must emit no orders"
        );
        assert!(state == before, "self-diff must not modify the state");
        assert_eq!(state.tcp_fronts, stored_before);
        assert_eq!(
            tcp_route_order(&state, TCP_PERM_CLUSTER),
            ["D", "A", "C", "B"]
        );
    }

    /// Saved/self-generated request order stays faithful: replaying
    /// `generate_requests` into an empty state reproduces a deliberately
    /// non-sorted single-cluster TCP bucket exactly (full `Vec` equality).
    #[test]
    fn generate_requests_replay_preserves_non_sorted_tcp_bucket_order() {
        let [a, b, c, d] = tcp_permutation_fixture();
        let state = tcp_state(&[d, a, c, b]);

        let bucket = state
            .tcp_fronts
            .get(TCP_PERM_CLUSTER)
            .expect("the test cluster bucket must exist");
        assert!(
            !bucket.windows(2).all(|pair| pair[0] <= pair[1]),
            "the fixture bucket must be deliberately non-sorted"
        );

        let mut replayed = ConfigState::default();
        for request in state.generate_requests() {
            replayed
                .dispatch(&request)
                .expect("could not replay generated request");
        }

        // `request_counts` is a runtime census side-effect of `dispatch`;
        // clear only it, as the other strict roundtrip helpers do.
        let logical = |s: &ConfigState| {
            let mut c = s.clone();
            c.request_counts.clear();
            c
        };
        assert!(
            logical(&state) == logical(&replayed),
            "generate_requests -> replay must reproduce the state"
        );
        assert_eq!(
            replayed.tcp_fronts.get(TCP_PERM_CLUSTER),
            state.tcp_fronts.get(TCP_PERM_CLUSTER),
            "the replayed bucket must equal the original Vec, order included"
        );
        assert_eq!(
            tcp_route_order(&replayed, TCP_PERM_CLUSTER),
            ["D", "A", "C", "B"]
        );
    }

    // ── master-side TCP frontend admission parity (sozu-proxy/sozu#1290) ──────
    //
    // The command server mutates master `ConfigState` before fanning a
    // request out to workers, and a worker NACK never rolls the master back.
    // These tests prove the master rejects everything the worker's
    // `validate_new_tcp_front` (`crates/proto/src/tcp.rs`) would reject, BEFORE any
    // mutation -- every rejection case asserts `hash_state()` and
    // `count_tcp_frontends_raw()` (plus the relevant bucket lengths) are
    // byte-for-byte unchanged, not just that the call returned `Err`.

    fn add_tcp_test_cluster(state: &mut ConfigState, cluster_id: &str) {
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: cluster_id.to_string(),
                    sticky_session: false,
                    https_redirect: false,
                    ..Default::default()
                })
                .into(),
            )
            .expect("could not add cluster");
    }

    /// The (address, sni, alpn) identity check must span ALL clusters at a
    /// listener address, not just the candidate's own `cluster_id` bucket --
    /// otherwise the same identity under a different cluster_id is silently
    /// accepted by the master and then rejected by every worker.
    #[test]
    fn add_tcp_frontend_rejects_cross_cluster_duplicate_identity() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 9001);
        let mut state = ConfigState::new();
        add_tcp_test_cluster(&mut state, "cluster_x");
        add_tcp_test_cluster(&mut state, "cluster_y");

        state
            .dispatch(
                &RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: "cluster_x".to_string(),
                    address,
                    tags: BTreeMap::new(),
                    sni: Some("example.com".to_string()),
                    alpn: vec!["h2".to_string()],
                })
                .into(),
            )
            .expect("could not add cluster_x tcp frontend");

        let hash_before = state.hash_state();
        let count_before = state.count_tcp_frontends_raw();

        let result = state.dispatch(
            &RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: "cluster_y".to_string(),
                address,
                tags: BTreeMap::new(),
                sni: Some("example.com".to_string()),
                alpn: vec!["h2".to_string()],
            })
            .into(),
        );
        assert!(
            result.is_err(),
            "the same (address, sni, alpn) under a different cluster_id must be rejected, \
             got: {result:?}"
        );
        assert_eq!(
            state.hash_state(),
            hash_before,
            "a rejected cross-cluster duplicate must not change the state hash"
        );
        assert_eq!(
            state.count_tcp_frontends_raw(),
            count_before,
            "a rejected cross-cluster duplicate must not change the frontend count"
        );
        assert_eq!(state.tcp_fronts.get("cluster_x").map(Vec::len), Some(1));
        assert_eq!(
            state.tcp_fronts.get("cluster_y").map(Vec::len).unwrap_or(0),
            0
        );
    }

    /// ALPN identity is a *set*: the same protocols in a different order
    /// must still collide as a duplicate, even within one cluster's bucket.
    #[test]
    fn add_tcp_frontend_rejects_reordered_alpn_duplicate() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 9002);
        let mut state = ConfigState::new();
        add_tcp_test_cluster(&mut state, "cluster_reorder");

        state
            .dispatch(
                &RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: "cluster_reorder".to_string(),
                    address,
                    tags: BTreeMap::new(),
                    sni: Some("example.com".to_string()),
                    alpn: vec!["h2".to_string(), "http/1.1".to_string()],
                })
                .into(),
            )
            .expect("could not add first tcp frontend");

        let hash_before = state.hash_state();
        let count_before = state.count_tcp_frontends_raw();

        let result = state.dispatch(
            &RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: "cluster_reorder".to_string(),
                address,
                tags: BTreeMap::new(),
                sni: Some("example.com".to_string()),
                alpn: vec!["http/1.1".to_string(), "h2".to_string()],
            })
            .into(),
        );
        assert!(
            result.is_err(),
            "the same ALPN set in a different order must be rejected as a duplicate \
             identity, got: {result:?}"
        );
        assert_eq!(state.hash_state(), hash_before);
        assert_eq!(state.count_tcp_frontends_raw(), count_before);
        assert_eq!(
            state.tcp_fronts.get("cluster_reorder").map(Vec::len),
            Some(1)
        );
    }

    /// Symmetric counterpart: removal must also treat ALPN as a set, so a
    /// request differing only in protocol order still matches the stored
    /// (canonical) frontend instead of falling through to `NoChange`.
    #[test]
    fn remove_tcp_frontend_matches_reordered_alpn() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 9003);
        let mut state = ConfigState::new();
        add_tcp_test_cluster(&mut state, "cluster_remove_reorder");

        state
            .dispatch(
                &RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: "cluster_remove_reorder".to_string(),
                    address,
                    tags: BTreeMap::new(),
                    sni: Some("example.com".to_string()),
                    alpn: vec!["h2".to_string(), "http/1.1".to_string()],
                })
                .into(),
            )
            .expect("could not add tcp frontend");

        let result = state.dispatch(
            &RequestType::RemoveTcpFrontend(RequestTcpFrontend {
                cluster_id: "cluster_remove_reorder".to_string(),
                address,
                tags: BTreeMap::new(),
                sni: Some("example.com".to_string()),
                alpn: vec!["http/1.1".to_string(), "h2".to_string()],
            })
            .into(),
        );
        assert!(
            result.is_ok(),
            "removing with the same ALPN set in a different order must succeed, got: {result:?}"
        );
        assert_eq!(state.count_tcp_frontends_raw(), 0);
    }

    /// ALPN-set overlap on the same (address, normalized sni) must be
    /// rejected even across different clusters -- the previous check never
    /// looked outside the candidate's own cluster bucket at all.
    #[test]
    fn add_tcp_frontend_rejects_alpn_overlap_across_clusters_same_sni() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 9004);
        let mut state = ConfigState::new();
        add_tcp_test_cluster(&mut state, "cluster_overlap_a");
        add_tcp_test_cluster(&mut state, "cluster_overlap_b");

        state
            .dispatch(
                &RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: "cluster_overlap_a".to_string(),
                    address,
                    tags: BTreeMap::new(),
                    sni: Some("example.com".to_string()),
                    alpn: vec!["h2".to_string()],
                })
                .into(),
            )
            .expect("could not add cluster_overlap_a tcp frontend");

        let hash_before = state.hash_state();
        let count_before = state.count_tcp_frontends_raw();

        let result = state.dispatch(
            &RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: "cluster_overlap_b".to_string(),
                address,
                tags: BTreeMap::new(),
                sni: Some("example.com".to_string()),
                alpn: vec!["h2".to_string(), "http/1.1".to_string()],
            })
            .into(),
        );
        assert!(
            result.is_err(),
            "an overlapping ALPN set on the same (address, sni) under a different cluster_id \
             must be rejected, got: {result:?}"
        );
        assert_eq!(state.hash_state(), hash_before);
        assert_eq!(state.count_tcp_frontends_raw(), count_before);
        assert_eq!(
            state
                .tcp_fronts
                .get("cluster_overlap_b")
                .map(Vec::len)
                .unwrap_or(0),
            0
        );
    }

    /// Listener-wide no-SNI/SNI mixing must be enforced in both directions,
    /// across cluster buckets.
    #[test]
    fn add_tcp_frontend_rejects_no_sni_sni_mixing_both_directions() {
        let address_a = SocketAddress::new_v4(127, 0, 0, 1, 9005);
        let address_b = SocketAddress::new_v4(127, 0, 0, 1, 9006);
        let mut state = ConfigState::new();
        add_tcp_test_cluster(&mut state, "cluster_mix_1");
        add_tcp_test_cluster(&mut state, "cluster_mix_2");
        add_tcp_test_cluster(&mut state, "cluster_mix_3");
        add_tcp_test_cluster(&mut state, "cluster_mix_4");

        // Direction 1: a no-SNI frontend exists; adding an SNI-scoped
        // frontend at the SAME address must be rejected.
        state
            .dispatch(
                &RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: "cluster_mix_1".to_string(),
                    address: address_a,
                    tags: BTreeMap::new(),
                    sni: None,
                    alpn: vec![],
                })
                .into(),
            )
            .expect("could not add no-sni tcp frontend");
        let hash_before_a = state.hash_state();
        let count_before_a = state.count_tcp_frontends_raw();
        let result_a = state.dispatch(
            &RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: "cluster_mix_2".to_string(),
                address: address_a,
                tags: BTreeMap::new(),
                sni: Some("example.com".to_string()),
                alpn: vec![],
            })
            .into(),
        );
        assert!(
            result_a.is_err(),
            "an SNI-scoped frontend must not be added to a listener with an existing no-SNI \
             front, got: {result_a:?}"
        );
        assert_eq!(state.hash_state(), hash_before_a);
        assert_eq!(state.count_tcp_frontends_raw(), count_before_a);

        // Direction 2: an SNI-scoped frontend exists; adding a no-SNI
        // frontend at the SAME address must be rejected.
        state
            .dispatch(
                &RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: "cluster_mix_3".to_string(),
                    address: address_b,
                    tags: BTreeMap::new(),
                    sni: Some("example.com".to_string()),
                    alpn: vec![],
                })
                .into(),
            )
            .expect("could not add sni-scoped tcp frontend");
        let hash_before_b = state.hash_state();
        let count_before_b = state.count_tcp_frontends_raw();
        let result_b = state.dispatch(
            &RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: "cluster_mix_4".to_string(),
                address: address_b,
                tags: BTreeMap::new(),
                sni: None,
                alpn: vec![],
            })
            .into(),
        );
        assert!(
            result_b.is_err(),
            "a no-SNI frontend must not be added to a listener with existing SNI-scoped \
             fronts, got: {result_b:?}"
        );
        assert_eq!(state.hash_state(), hash_before_b);
        assert_eq!(state.count_tcp_frontends_raw(), count_before_b);
    }

    /// A malformed SNI pattern must be rejected by the master itself, not
    /// merely by config-load's `to_tcp_front` -- a raw `AddTcpFrontend` over
    /// the command socket, or a `LoadState` replay, bypasses `config.rs`
    /// entirely.
    #[test]
    fn add_tcp_frontend_rejects_malformed_sni_shape() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 9007);
        let mut state = ConfigState::new();
        add_tcp_test_cluster(&mut state, "cluster_malformed");

        let hash_before = state.hash_state();
        let count_before = state.count_tcp_frontends_raw();

        let result = state.dispatch(
            &RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: "cluster_malformed".to_string(),
                address,
                tags: BTreeMap::new(),
                // Leading empty label -- rejected by `validate_sni_pattern`.
                sni: Some(".example.com".to_string()),
                alpn: vec![],
            })
            .into(),
        );
        assert!(
            result.is_err(),
            "a malformed SNI pattern must be rejected by the master, not merely by \
             config-load, got: {result:?}"
        );
        assert_eq!(state.hash_state(), hash_before);
        assert_eq!(state.count_tcp_frontends_raw(), count_before);
        assert_eq!(
            state
                .tcp_fronts
                .get("cluster_malformed")
                .map(Vec::len)
                .unwrap_or(0),
            0
        );
    }

    /// A non-empty `alpn` without `sni` must be rejected by the master:
    /// alpn only matches within an SNI-scoped preread, so a no-SNI frontend
    /// would silently ignore its alpn list. Config-load (`to_tcp_front`) and
    /// the worker both reject this shape; a raw `AddTcpFrontend` over the
    /// command socket must not slip past the master.
    #[test]
    fn add_tcp_frontend_rejects_alpn_without_sni() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 9009);
        let mut state = ConfigState::new();
        add_tcp_test_cluster(&mut state, "cluster_alpn_no_sni");

        let hash_before = state.hash_state();
        let count_before = state.count_tcp_frontends_raw();

        let result = state.dispatch(
            &RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: "cluster_alpn_no_sni".to_string(),
                address,
                tags: BTreeMap::new(),
                sni: None,
                alpn: vec!["h2".to_string()],
            })
            .into(),
        );
        assert!(
            result.is_err(),
            "a non-empty alpn without sni must be rejected by the master, got: {result:?}"
        );
        assert_eq!(
            state.hash_state(),
            hash_before,
            "a rejected alpn-without-sni add must not change the state hash"
        );
        assert_eq!(
            state.count_tcp_frontends_raw(),
            count_before,
            "a rejected alpn-without-sni add must not change the frontend count"
        );
        assert_eq!(
            state
                .tcp_fronts
                .get("cluster_alpn_no_sni")
                .map(Vec::len)
                .unwrap_or(0),
            0
        );
    }

    /// Worker-parity guard: an exact catch-all and a wildcard catch-all on
    /// the SAME address are DISTINCT (address, sni) keys and must both be
    /// accepted -- the listener-wide admission checks above must not
    /// over-forbid this legal combination by conflating exact and wildcard
    /// SNI as the same key.
    #[test]
    fn add_tcp_frontend_accepts_exact_and_wildcard_catch_all_siblings() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 9008);
        let mut state = ConfigState::new();
        add_tcp_test_cluster(&mut state, "cluster_exact_catchall");
        add_tcp_test_cluster(&mut state, "cluster_wildcard_catchall");

        state
            .dispatch(
                &RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: "cluster_exact_catchall".to_string(),
                    address,
                    tags: BTreeMap::new(),
                    sni: Some("example.com".to_string()),
                    alpn: vec![],
                })
                .into(),
            )
            .expect("could not add exact catch-all tcp frontend");

        let result = state.dispatch(
            &RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: "cluster_wildcard_catchall".to_string(),
                address,
                tags: BTreeMap::new(),
                sni: Some("*.example.com".to_string()),
                alpn: vec![],
            })
            .into(),
        );
        assert!(
            result.is_ok(),
            "an exact catch-all and a wildcard catch-all on the same address must both be \
             accepted, got: {result:?}"
        );
        assert_eq!(state.count_tcp_frontends_raw(), 2);
    }

    /// `list_frontends` must surface UDP frontends alongside TCP ones. The
    /// proto `FrontendFilters` has no `udp` flag, so UDP rides the default
    /// (all-pass) and `tcp` filters; a `domain` filter excludes both.
    #[test]
    fn list_frontends_includes_udp() {
        let tcp_addr = SocketAddress::new_v4(0, 0, 0, 0, 6379);
        let udp_addr = SocketAddress::new_v4(0, 0, 0, 0, 5353);

        let mut state = ConfigState::default();
        state
            .dispatch(
                &RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: "tcp_cluster".to_string(),
                    address: tcp_addr,
                    ..Default::default()
                })
                .into(),
            )
            .expect("could not add tcp frontend");
        state
            .dispatch(
                &RequestType::AddUdpFrontend(RequestUdpFrontend {
                    cluster_id: "udp_cluster".to_string(),
                    address: udp_addr,
                    ..Default::default()
                })
                .into(),
            )
            .expect("could not add udp frontend");

        // default filters (all false, no domain) → list everything, incl. UDP
        let all = state.list_frontends(FrontendFilters::default());
        assert_eq!(all.tcp_frontends.len(), 1, "tcp frontend must be listed");
        assert_eq!(
            all.udp_frontends.len(),
            1,
            "udp frontend must be listed under the default all-pass path"
        );
        assert_eq!(all.udp_frontends[0].cluster_id, "udp_cluster");
        assert_eq!(all.udp_frontends[0].address, udp_addr);

        // explicit `tcp` filter surfaces both TCP and UDP (no `udp` flag exists)
        let tcp_only = state.list_frontends(FrontendFilters {
            tcp: true,
            ..Default::default()
        });
        assert_eq!(tcp_only.tcp_frontends.len(), 1);
        assert_eq!(
            tcp_only.udp_frontends.len(),
            1,
            "udp frontends ride the tcp filter"
        );

        // an `http` filter excludes both TCP and UDP
        let http_only = state.list_frontends(FrontendFilters {
            http: true,
            ..Default::default()
        });
        assert!(http_only.tcp_frontends.is_empty());
        assert!(http_only.udp_frontends.is_empty());

        // a `domain` filter excludes UDP (no hostname), matching TCP behaviour
        let domain_filtered = state.list_frontends(FrontendFilters {
            domain: Some("example.com".to_string()),
            ..Default::default()
        });
        assert!(domain_filtered.tcp_frontends.is_empty());
        assert!(domain_filtered.udp_frontends.is_empty());
    }

    /// `list_frontends` must honour the `cluster_id` filter on every protocol,
    /// combine it with the `domain` filter, and never match a `Deny` frontend
    /// (one with no cluster id at all).
    #[test]
    fn list_frontends_filters_by_cluster_id() {
        let http_addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let https_addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::default();
        for (cluster_id, hostname) in [
            (Some(String::from("wanted")), "wanted.example.com"),
            (Some(String::from("other")), "other.example.com"),
            // a `Deny` frontend: routes to no cluster
            (None, "denied.example.com"),
        ] {
            state
                .dispatch(
                    &RequestType::AddHttpFrontend(RequestHttpFrontend {
                        cluster_id: cluster_id.clone(),
                        hostname: hostname.to_string(),
                        path: PathRule::prefix(String::from("/")),
                        address: http_addr,
                        position: RulePosition::Tree.into(),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("could not add http frontend");
            state
                .dispatch(
                    &RequestType::AddHttpsFrontend(RequestHttpFrontend {
                        cluster_id,
                        hostname: hostname.to_string(),
                        path: PathRule::prefix(String::from("/")),
                        address: https_addr,
                        position: RulePosition::Tree.into(),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("could not add https frontend");
        }
        // TCP/UDP frontends are keyed by address, so each cluster gets its own
        for (cluster_id, port) in [("wanted", 6379u16), ("other", 6380)] {
            state
                .dispatch(
                    &RequestType::AddTcpFrontend(RequestTcpFrontend {
                        cluster_id: cluster_id.to_string(),
                        address: SocketAddress::new_v4(0, 0, 0, 0, port),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("could not add tcp frontend");
            state
                .dispatch(
                    &RequestType::AddUdpFrontend(RequestUdpFrontend {
                        cluster_id: cluster_id.to_string(),
                        address: SocketAddress::new_v4(0, 0, 0, 0, port + 1000),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("could not add udp frontend");
        }

        // no filter → everything, including the `Deny` frontends
        let all = state.list_frontends(FrontendFilters::default());
        assert_eq!(all.http_frontends.len(), 3);
        assert_eq!(all.https_frontends.len(), 3);
        assert_eq!(all.tcp_frontends.len(), 2);
        assert_eq!(all.udp_frontends.len(), 2);

        // cluster filter alone → one frontend of each protocol, and only the
        // wanted one (positive AND negative space)
        let wanted = state.list_frontends(FrontendFilters {
            cluster_id: Some("wanted".to_string()),
            ..Default::default()
        });
        assert_eq!(wanted.http_frontends.len(), 1);
        assert_eq!(wanted.https_frontends.len(), 1);
        assert_eq!(wanted.tcp_frontends.len(), 1);
        assert_eq!(wanted.udp_frontends.len(), 1);
        assert_eq!(
            wanted.http_frontends[0].cluster_id.as_deref(),
            Some("wanted")
        );
        assert_eq!(wanted.tcp_frontends[0].cluster_id, "wanted");
        assert_eq!(wanted.udp_frontends[0].cluster_id, "wanted");
        assert!(
            wanted
                .http_frontends
                .iter()
                .chain(wanted.https_frontends.iter())
                .all(|f| f.hostname == "wanted.example.com"),
            "no frontend of another cluster may leak through the filter"
        );

        // an unknown cluster id matches nothing at all
        let unknown = state.list_frontends(FrontendFilters {
            cluster_id: Some("nope".to_string()),
            ..Default::default()
        });
        assert!(unknown.http_frontends.is_empty());
        assert!(unknown.https_frontends.is_empty());
        assert!(unknown.tcp_frontends.is_empty());
        assert!(unknown.udp_frontends.is_empty());

        // `cluster_id` and `domain` are ANDed, not ORed
        let conflicting = state.list_frontends(FrontendFilters {
            cluster_id: Some("wanted".to_string()),
            domain: Some("other.example.com".to_string()),
            ..Default::default()
        });
        assert!(conflicting.http_frontends.is_empty());
        assert!(conflicting.https_frontends.is_empty());

        // the cluster filter composes with a protocol filter
        let https_only = state.list_frontends(FrontendFilters {
            https: true,
            cluster_id: Some("wanted".to_string()),
            ..Default::default()
        });
        assert!(https_only.http_frontends.is_empty());
        assert_eq!(https_only.https_frontends.len(), 1);
        assert!(https_only.tcp_frontends.is_empty());
        assert!(https_only.udp_frontends.is_empty());
    }

    // ── update_https_listener ──────────────────────────────────────────────────

    /// Happy path: patching two H2 flood knobs updates the map entry; all other
    /// fields are left untouched.
    #[test]
    fn update_https_listener_happy_path_h2_knobs() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            h2_max_rst_stream_per_window: Some(50),
            h2_max_ping_per_window: Some(20),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .expect("update must succeed");

        let listener = state
            .https_listeners
            .get(&ListenerKey::from(addr))
            .expect("listener must be present");
        assert_eq!(listener.h2_max_rst_stream_per_window, Some(50));
        assert_eq!(listener.h2_max_ping_per_window, Some(20));
        // Untouched fields must be unchanged
        assert_eq!(listener.front_timeout, 60);
        assert_eq!(listener.h2_max_settings_per_window, None);
    }

    /// NotFound: patching a listener address that was never registered returns
    /// `StateError::NotFound`.
    #[test]
    fn update_https_listener_not_found() {
        let mut state = ConfigState::new();
        let patch = UpdateHttpsListenerConfig {
            address: SocketAddress::new_v4(1, 2, 3, 4, 9999),
            h2_max_rst_stream_per_window: Some(50),
            ..Default::default()
        };
        let err = state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .unwrap_err();
        assert!(
            matches!(
                err,
                StateError::NotFound {
                    kind: ObjectKind::HttpsListener,
                    ..
                }
            ),
            "expected NotFound, got: {err}"
        );
    }

    /// No-op: a patch with only `address` set (all options None) is Ok and does
    /// not change any field.
    #[test]
    fn update_https_listener_noop_patch() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        let original = make_https_listener(addr);
        state
            .dispatch(&RequestType::AddHttpsListener(original.clone()).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .expect("no-op patch must succeed");

        let listener = state.https_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.front_timeout, original.front_timeout);
        assert_eq!(
            listener.h2_max_rst_stream_per_window,
            original.h2_max_rst_stream_per_window
        );
    }

    /// InvalidValue: setting a flood knob to 0 must be rejected.
    #[test]
    fn update_https_listener_invalid_value_flood_knob_zero() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            h2_max_rst_stream_per_window: Some(0),
            ..Default::default()
        };
        let err = state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .unwrap_err();
        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "h2_max_rst_stream_per_window",
                    ..
                }
            ),
            "expected InvalidValue for flood knob 0, got: {err}"
        );
    }

    /// AddCluster: an inline `cluster.health_check` with a CRLF-bearing URI
    /// must be rejected before the cluster lands in `ConfigState`. Without
    /// this guard, TOML reload / SaveState / direct API AddCluster requests
    /// bypass the SetHealthCheck-side check and let an attacker-controlled
    /// health-check URI smuggle CR/LF into outbound HTTP/1.1 probes.
    #[test]
    fn a_tcp_frontend_and_an_affinity_key_never_share_a_cluster() {
        use crate::proto::command::RequestTcpFrontend;

        let keyed = |cluster_id: &str| -> Request {
            RequestType::AddCluster(Cluster {
                cluster_id: cluster_id.to_owned(),
                affinity_header: Some(String::from("X-Tenant")),
                ..Default::default()
            })
            .into()
        };
        let tcp_front = |cluster_id: &str, port: u16| -> Request {
            RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: cluster_id.to_owned(),
                address: SocketAddress::new_v4(127, 0, 0, 1, port),
                ..Default::default()
            })
            .into()
        };

        // A keyed cluster refuses a TCP frontend.
        let mut state = ConfigState::new();
        state
            .dispatch(&keyed("keyed"))
            .expect("a keyed cluster is valid");
        let err = state
            .dispatch(&tcp_front("keyed", 4000))
            .expect_err("a TCP frontend may not join a keyed cluster");
        assert!(
            matches!(err, StateError::InvalidTcpFrontend { .. }),
            "unexpected error: {err:?}"
        );
        assert!(state.tcp_fronts.get("keyed").is_none_or(Vec::is_empty));

        // A cluster serving a TCP frontend refuses a key.
        let mut state = ConfigState::new();
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("tcp"),
                    ..Default::default()
                })
                .into(),
            )
            .expect("a plain cluster is valid");
        state
            .dispatch(&tcp_front("tcp", 4001))
            .expect("a TCP frontend may join a plain cluster");
        let err = state
            .dispatch(&keyed("tcp"))
            .expect_err("a cluster serving TCP may not name a key");
        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "affinity_key",
                    ..
                }
            ),
            "unexpected error: {err:?}"
        );
        assert_eq!(state.clusters["tcp"].affinity_header, None);
    }

    /// #1983: the main process is told, in both orders of arrival, that a
    /// TCP frontend and `load_metric = "REQUESTS"` would share a cluster,
    /// while `dispatch` itself still accepts the pair, so a state an older
    /// release saved with it replays on every worker.
    ///
    /// TO SEE THIS RED: drop the `AddTcpFrontend` arm of
    /// `ConfigState::tcp_requests_metric_conflict`; the frontend joining a
    /// cluster that reads requests is then not reported.
    #[test]
    fn a_tcp_frontend_and_the_requests_metric_are_reported_in_both_orders() {
        use crate::proto::command::RequestTcpFrontend;

        let cluster = |cluster_id: &str, metric: Option<LoadMetric>| -> RequestType {
            RequestType::AddCluster(Cluster {
                cluster_id: cluster_id.to_owned(),
                load_metric: metric.map(|metric| metric as i32),
                ..Default::default()
            })
        };
        let tcp_front = |cluster_id: &str, port: u16| -> RequestType {
            RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: cluster_id.to_owned(),
                address: SocketAddress::new_v4(127, 0, 0, 1, port),
                ..Default::default()
            })
        };
        let reason = Some(crate::config::TCP_CLUSTER_REQUESTS_METRIC);

        // A cluster reading requests: a TCP frontend joining it is reported.
        let mut state = ConfigState::new();
        state
            .dispatch(&cluster("metered", Some(LoadMetric::Requests)).into())
            .expect("a cluster reading requests is valid on its own");
        assert_eq!(
            state.tcp_requests_metric_conflict(&tcp_front("metered", 4100)),
            reason
        );
        // Replayed, the state takes the frontend: only an authored order is
        // refused, by the main process.
        state
            .dispatch(&tcp_front("metered", 4100).into())
            .expect("dispatch must replay the pair an older release saved");
        // An HTTP-only cluster keeps `requests`.
        assert_eq!(
            state.tcp_requests_metric_conflict(&cluster("http", Some(LoadMetric::Requests))),
            None
        );

        // A cluster serving a TCP frontend: switching it to requests is
        // reported, any other metric is not.
        let mut state = ConfigState::new();
        state
            .dispatch(&cluster("tcp", None).into())
            .expect("a plain cluster is valid");
        assert_eq!(
            state.tcp_requests_metric_conflict(&tcp_front("tcp", 4101)),
            None
        );
        state
            .dispatch(&tcp_front("tcp", 4101).into())
            .expect("a TCP frontend may join a plain cluster");
        assert_eq!(
            state.tcp_requests_metric_conflict(&cluster("tcp", Some(LoadMetric::Requests))),
            reason
        );
        for metric in [
            None,
            Some(LoadMetric::Connections),
            Some(LoadMetric::ConnectionTime),
        ] {
            assert_eq!(
                state.tcp_requests_metric_conflict(&cluster("tcp", metric)),
                None,
                "{metric:?}"
            );
        }
        // Another order is never reported.
        assert_eq!(
            state.tcp_requests_metric_conflict(&RequestType::RemoveCluster("tcp".to_owned())),
            None
        );
    }

    /// #676: the same for `load_metric = "REQUEST_LATENCY"`, with its own reason and on
    /// whichever verb the cluster arrives.
    ///
    /// TO SEE THIS RED: drop the guarded verb from
    /// `ConfigState::tcp_requests_metric_conflict`.
    #[test]
    fn a_tcp_frontend_and_the_request_latency_metric_are_reported_in_both_orders() {
        use crate::proto::command::RequestTcpFrontend;

        let timed = Cluster {
            cluster_id: "timed".to_owned(),
            load_metric: Some(LoadMetric::RequestLatency as i32),
            ..Default::default()
        };
        let orders = [
            RequestType::AddCluster(timed.to_owned()),
            RequestType::AddClusterWithRequestLatency(timed.to_owned()),
        ];
        let front = RequestType::AddTcpFrontend(RequestTcpFrontend {
            cluster_id: "timed".to_owned(),
            address: SocketAddress::new_v4(127, 0, 0, 1, 4102),
            ..Default::default()
        });
        let reason = Some(crate::config::TCP_CLUSTER_REQUEST_LATENCY_METRIC);

        for order in orders {
            // The cluster first, then the frontend: both are replayed.
            let mut state = ConfigState::new();
            assert_eq!(state.tcp_requests_metric_conflict(&order), None);
            state
                .dispatch(&order.clone().into())
                .expect("a cluster that compares latencies is valid on its own");
            assert_eq!(state.tcp_requests_metric_conflict(&front), reason);
            state
                .dispatch(&front.clone().into())
                .expect("dispatch replays the pair");

            // The frontend first, then the change of metric.
            assert_eq!(state.tcp_requests_metric_conflict(&order), reason);
        }
    }

    /// A cluster budget allowing no attempt, or more than the attempt
    /// counters hold, is refused; an accepted one is stored with the cluster,
    /// so it is saved and replayed with it (sozu-proxy/sozu#1800).
    #[test]
    fn add_cluster_with_out_of_range_max_connection_attempts_rejected() {
        for attempts in [0, 256] {
            let mut state = ConfigState::new();
            let err = state
                .dispatch(
                    &RequestType::AddCluster(Cluster {
                        cluster_id: String::from("budget"),
                        max_connection_attempts: Some(attempts),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect_err("an out-of-range budget must be refused");
            assert!(
                matches!(
                    err,
                    StateError::InvalidValue {
                        field: "max_connection_attempts",
                        ..
                    }
                ),
                "{attempts}: unexpected error {err:?}"
            );
            assert!(state.clusters.is_empty());
        }
        let mut state = ConfigState::new();
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("budget"),
                    max_connection_attempts: Some(7),
                    ..Default::default()
                })
                .into(),
            )
            .expect("a budget in range is accepted");
        assert_eq!(state.clusters["budget"].max_connection_attempts, Some(7));
    }

    /// `fail_open` survives the saved-state file, a generated replay and the
    /// `InitialState` a new worker receives, and the diff tells unset,
    /// `true` and `false` apart: an operator who sets `true` explicitly, or
    /// clears it, changes the cluster (sozu-proxy/sozu#1986).
    #[test]
    fn fail_open_survives_save_load_replay_and_diff() {
        use std::io::Read;

        use crate::{parser::parse_several_requests, proto::command::InitialState};

        let with = |fail_open: Option<bool>| {
            let mut state = ConfigState::new();
            state
                .dispatch(
                    &RequestType::AddCluster(Cluster {
                        cluster_id: String::from("vault"),
                        fail_open,
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("any fail_open is valid");
            state
        };
        let state = with(Some(false));
        assert_eq!(state.clusters["vault"].fail_open, Some(false));

        // Saved-state file: write, parse back, replay.
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("fail_open.state");
        let mut file = File::create(&path).expect("creatable");
        let written = state.write_requests_to_file(&mut file).expect("saves");
        drop(file);
        let mut saved = Vec::new();
        File::open(&path)
            .expect("readable")
            .read_to_end(&mut saved)
            .expect("readable");
        let (remainder, requests) =
            parse_several_requests::<WorkerRequest>(&saved).expect("the file parses");
        assert!(remainder.is_empty());
        assert_eq!(requests.len(), written);
        let mut loaded = ConfigState::new();
        for request in &requests {
            loaded.dispatch(&request.content).expect("replays");
        }

        // Generated replay, and the protobuf `InitialState` of a new worker.
        let mut replayed = ConfigState::new();
        for request in state.generate_requests() {
            replayed.dispatch(&request).expect("replays");
        }
        let initial =
            InitialState::decode(state.produce_initial_state().encode_to_vec().as_slice())
                .expect("the initial state decodes");
        let mut worker = ConfigState::new();
        for request in &initial.requests {
            worker.dispatch(&request.content).expect("replays");
        }

        for (name, other) in [
            ("loaded", &loaded),
            ("replayed", &replayed),
            ("worker", &worker),
        ] {
            assert_eq!(
                other.clusters["vault"].fail_open,
                Some(false),
                "{name} state must keep fail_open = false"
            );
            assert!(state.diff(other).is_empty(), "{name}: nothing to send");
        }

        // Diff: each distinct value is a cluster change carrying the new one.
        for (from, to) in [
            (None, Some(false)),
            (Some(false), None),
            (None, Some(true)),
            (Some(true), Some(false)),
        ] {
            let diff = with(from).diff(&with(to));
            assert!(
                diff.iter().any(|request| matches!(
                    &request.request_type,
                    Some(RequestType::AddCluster(cluster)) if cluster.fail_open == to
                )),
                "{from:?} -> {to:?} must re-send the cluster: {diff:?}"
            );
        }
    }

    /// A TCP-mode health check that passes validation, for the passive
    /// detection tests: `on_error = mark_down` requires one.
    fn passive_health_check() -> crate::proto::command::HealthCheckConfig {
        crate::proto::command::HealthCheckConfig {
            interval: 10,
            timeout: 5,
            healthy_threshold: 2,
            unhealthy_threshold: 3,
            mode: crate::proto::command::HealthCheckMode::Tcp as i32,
            ..Default::default()
        }
    }

    /// The `passive` cluster with this passive detection and health check.
    fn passive_cluster(
        error_limit: Option<u32>,
        on_error: Option<i32>,
        observe: Option<i32>,
        health_check: Option<crate::proto::command::HealthCheckConfig>,
    ) -> Request {
        RequestType::AddCluster(Cluster {
            cluster_id: String::from("passive"),
            error_limit,
            on_error,
            observe,
            health_check,
            ..Default::default()
        })
        .into()
    }

    /// #1985: the main state refuses what the workers could not apply — an
    /// `error_limit` outside `1..=1000`, an unknown `on_error` or `observe`,
    /// `mark_down` without a health check — and keeps an accepted detection
    /// with its cluster.
    #[test]
    fn add_cluster_with_invalid_passive_detection_rejected() {
        let mark_down = Some(crate::proto::command::OnError::MarkDown as i32);
        for request in [
            passive_cluster(Some(0), None, None, None),
            passive_cluster(Some(1001), None, None, None),
            passive_cluster(None, Some(9), None, None),
            passive_cluster(None, None, Some(9), None),
            passive_cluster(None, mark_down, None, None),
        ] {
            let mut state = ConfigState::new();
            let err = state
                .dispatch(&request)
                .expect_err("invalid passive detection must be refused");
            assert!(
                matches!(
                    err,
                    StateError::InvalidValue {
                        field: "passive_detection",
                        ..
                    }
                ),
                "{request:?}: unexpected error {err:?}"
            );
            assert!(state.clusters.is_empty());
        }
        let mut state = ConfigState::new();
        let layer7 = Some(crate::proto::command::ObserveMode::Layer7 as i32);
        state
            .dispatch(&passive_cluster(
                Some(3),
                mark_down,
                layer7,
                Some(passive_health_check()),
            ))
            .expect("a valid detection is accepted");
        let cluster = &state.clusters["passive"];
        assert_eq!(
            (cluster.error_limit, cluster.on_error, cluster.observe),
            (Some(3), mark_down, layer7)
        );
    }

    /// #1985: a `mark_down` cluster keeps its health check, the only thing
    /// that brings a marked backend back; once it is `backoff` again the
    /// check may go.
    #[test]
    fn a_mark_down_cluster_keeps_its_health_check() {
        let mut state = ConfigState::new();
        state
            .dispatch(&passive_cluster(
                None,
                Some(crate::proto::command::OnError::MarkDown as i32),
                None,
                Some(passive_health_check()),
            ))
            .expect("a mark_down cluster with a health check is accepted");
        let err = state
            .dispatch(&RequestType::RemoveHealthCheck(String::from("passive")).into())
            .expect_err("removing the health check of a mark_down cluster is refused");
        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "health_check",
                    ..
                }
            ),
            "unexpected error {err:?}"
        );
        assert!(state.clusters["passive"].health_check.is_some());

        state
            .dispatch(&passive_cluster(
                None,
                Some(crate::proto::command::OnError::Backoff as i32),
                None,
                Some(passive_health_check()),
            ))
            .expect("switching back to backoff is accepted");
        state
            .dispatch(&RequestType::RemoveHealthCheck(String::from("passive")).into())
            .expect("a backoff cluster may drop its health check");
        assert!(state.clusters["passive"].health_check.is_none());
    }

    /// #1985: the detection is saved and replayed with its cluster, and a
    /// change of it alone is a difference `diff` replays.
    #[test]
    fn passive_detection_round_trips_through_saved_state_and_diff() {
        let mut saved = ConfigState::new();
        saved
            .dispatch(&passive_cluster(
                Some(4),
                Some(crate::proto::command::OnError::MarkDown as i32),
                Some(crate::proto::command::ObserveMode::Layer4 as i32),
                Some(passive_health_check()),
            ))
            .expect("the cluster must be accepted");

        let mut loaded = ConfigState::new();
        for request in saved.generate_requests() {
            loaded
                .dispatch(&request)
                .unwrap_or_else(|e| panic!("could not replay {request:?}: {e}"));
        }
        assert_eq!(
            loaded.clusters, saved.clusters,
            "load(save(state)) == state"
        );
        assert!(
            loaded.diff(&saved).is_empty(),
            "no difference left to replay"
        );

        let mut plain = ConfigState::new();
        plain
            .dispatch(&passive_cluster(
                None,
                None,
                None,
                Some(passive_health_check()),
            ))
            .expect("the cluster must be accepted");
        let orders = plain.diff(&saved);
        assert!(
            orders.iter().any(|order| matches!(
                &order.request_type,
                Some(RequestType::AddCluster(cluster))
                    if cluster.error_limit == Some(4)
                        && cluster.observe
                            == Some(crate::proto::command::ObserveMode::Layer4 as i32)
            )),
            "a detection change must be replayed as an AddCluster: {orders:?}"
        );
        for order in orders {
            plain
                .dispatch(&order)
                .unwrap_or_else(|e| panic!("could not replay {order:?}: {e}"));
        }
        assert_eq!(plain.clusters, saved.clusters);
    }

    #[test]
    fn add_cluster_with_invalid_shuffle_sharding_rejected() {
        for (percent, minimum, mode) in [
            (Some(0), None, None),
            (Some(101), None, None),
            (Some(50), Some(1), None),
            (None, Some(8), None),
            (None, None, Some(1)),
            (Some(50), None, Some(7)),
        ] {
            let mut state = ConfigState::new();
            let err = state
                .dispatch(
                    &RequestType::AddCluster(Cluster {
                        cluster_id: String::from("sharded"),
                        shard_percent: percent,
                        shard_min_backends: minimum,
                        shard_mode: mode,
                        ..Default::default()
                    })
                    .into(),
                )
                .expect_err("invalid shuffle sharding must be refused");
            assert!(
                matches!(
                    err,
                    StateError::InvalidValue {
                        field: "shuffle_sharding",
                        ..
                    }
                ),
                "({percent:?}, {minimum:?}, {mode:?}): unexpected error {err:?}"
            );
            assert!(state.clusters.is_empty());
        }
        let mut state = ConfigState::new();
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("sharded"),
                    shard_percent: Some(25),
                    shard_min_backends: Some(4),
                    shard_mode: Some(1),
                    ..Default::default()
                })
                .into(),
            )
            .expect("a valid sharded cluster is accepted");
    }

    #[test]
    fn add_cluster_with_two_affinity_key_sources_rejected() {
        let mut state = ConfigState::new();
        let err = state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("keyed"),
                    affinity_header: Some(String::from("X-Tenant")),
                    affinity_cookie: Some(String::from("tenant")),
                    ..Default::default()
                })
                .into(),
            )
            .expect_err("a cluster keyed on both a header and a cookie must be refused");
        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "affinity_key",
                    ..
                }
            ),
            "unexpected error: {err:?}"
        );
        assert!(
            state.clusters.is_empty(),
            "a refused cluster must not be stored"
        );
    }

    #[test]
    fn add_cluster_invalid_health_check_uri_rejected() {
        use crate::proto::command::HealthCheckConfig;

        let mut state = ConfigState::new();
        let err = state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("evil_cluster"),
                    health_check: Some(HealthCheckConfig {
                        uri: String::from("/foo\r\nGET /admin"),
                        interval: 5_000,
                        timeout: 1_000,
                        healthy_threshold: 2,
                        unhealthy_threshold: 2,
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .into(),
            )
            .unwrap_err();

        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "health_check",
                    ..
                }
            ),
            "expected InvalidValue for CRLF-bearing health-check URI, got: {err}"
        );
        assert!(
            !state.clusters.contains_key("evil_cluster"),
            "cluster must not be inserted when health_check fails validation",
        );
    }

    /// #1801: `SetHealthCheck` refuses a TCP-mode probe carrying a status
    /// field, and keeps the previous config; the same probe without one is
    /// stored.
    #[test]
    fn set_health_check_tcp_mode_with_status_field_rejected() {
        use crate::proto::command::{HealthCheckConfig, HealthCheckMode, SetHealthCheck};

        let mut state = ConfigState::new();
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("app"),
                    ..Default::default()
                })
                .into(),
            )
            .expect("the cluster is added");
        let tcp = HealthCheckConfig {
            uri: String::new(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            mode: HealthCheckMode::Tcp as i32,
            ..Default::default()
        };
        let set = |config: HealthCheckConfig| {
            RequestType::SetHealthCheck(SetHealthCheck {
                cluster_id: String::from("app"),
                config,
            })
            .into()
        };

        let err = state
            .dispatch(&set(HealthCheckConfig {
                expected_status: 200,
                ..tcp.clone()
            }))
            .unwrap_err();
        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "health_check",
                    ..
                }
            ),
            "expected InvalidValue for a TCP probe with expected_status, got: {err}"
        );
        assert_eq!(state.clusters["app"].health_check, None);

        state
            .dispatch(&set(tcp.clone()))
            .expect("a bare TCP probe is accepted");
        assert_eq!(state.clusters["app"].health_check, Some(tcp));
    }

    /// `SetHealthCheck` refuses a probe port outside `1..=65535` and keeps
    /// the previous config; a valid port is stored as sent.
    #[test]
    fn set_health_check_out_of_range_port_rejected() {
        use crate::proto::command::{HealthCheckConfig, HealthCheckMode, SetHealthCheck};

        let mut state = ConfigState::new();
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("app"),
                    ..Default::default()
                })
                .into(),
            )
            .expect("the cluster is added");
        let probe = HealthCheckConfig {
            uri: String::new(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            mode: HealthCheckMode::Tcp as i32,
            port: Some(8081),
            ..Default::default()
        };
        let set = |config: HealthCheckConfig| {
            RequestType::SetHealthCheck(SetHealthCheck {
                cluster_id: String::from("app"),
                config,
            })
            .into()
        };

        for port in [0, 65536] {
            let err = state
                .dispatch(&set(HealthCheckConfig {
                    port: Some(port),
                    ..probe.clone()
                }))
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    StateError::InvalidValue {
                        field: "health_check",
                        ..
                    }
                ),
                "expected InvalidValue for probe port {port}, got: {err}"
            );
            assert_eq!(state.clusters["app"].health_check, None);
        }

        state
            .dispatch(&set(probe.clone()))
            .expect("a probe port within 1..=65535 is accepted");
        assert_eq!(state.clusters["app"].health_check, Some(probe));
    }

    /// The probe method is part of the state: a change of it is a change of
    /// the cluster, and it survives the saved-state file.
    #[test]
    fn health_check_method_survives_diff_and_the_saved_state() {
        use crate::{
            parser::parse_several_requests,
            proto::command::{HealthCheckConfig, HealthCheckMethod},
        };

        let with_method = |method: Option<HealthCheckMethod>| {
            let mut state = ConfigState::new();
            state
                .dispatch(
                    &RequestType::AddCluster(Cluster {
                        cluster_id: String::from("app"),
                        health_check: Some(HealthCheckConfig {
                            uri: "/health".to_owned(),
                            interval: 10,
                            timeout: 5,
                            healthy_threshold: 3,
                            unhealthy_threshold: 3,
                            method: method.map(Into::into),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("the cluster is added");
            state
        };
        let method = |state: &ConfigState| {
            let check = state.clusters["app"].health_check.as_ref();
            check.expect("a health check").method
        };

        let head = with_method(Some(HealthCheckMethod::Head));
        let mut moved = with_method(None);
        for request in moved.diff(&head) {
            moved.dispatch(&request).expect("the difference applies");
        }
        assert_eq!(method(&moved), Some(HealthCheckMethod::Head as i32));

        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("method.state");
        let mut file = File::create(&path).expect("creatable");
        head.write_requests_to_file(&mut file).expect("saves");
        drop(file);
        let saved = std::fs::read(&path).expect("readable");
        let (_, requests) =
            parse_several_requests::<WorkerRequest>(&saved).expect("the file parses");
        let mut loaded = ConfigState::new();
        for request in &requests {
            loaded.dispatch(&request.content).expect("replays");
        }
        assert_eq!(method(&loaded), Some(HealthCheckMethod::Head as i32));
    }

    /// Custom health-check headers: validation runs before any mutation, and
    /// the exact ordered values survive query, diff, the saved-state file and
    /// a generated replay.
    #[test]
    fn health_check_headers_validate_before_mutation_and_survive_replay() {
        use std::io::Read;

        use crate::{
            parser::parse_several_requests,
            proto::command::{
                HealthCheckConfig, HealthCheckHeader, HealthCheckMode, SetHealthCheck,
            },
        };

        // Metadata only: the fingerprint stands for a value the state never holds.
        let header = |name: &str, tag: &str| HealthCheckHeader {
            name: name.to_owned(),
            fingerprint: format!("sozu-hc-hmac-sha256:v1:{:032x}:{:064x}", 7, tag.len()),
        };
        let probe = |headers: Vec<HealthCheckHeader>| HealthCheckConfig {
            uri: "/health".to_owned(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            mode: HealthCheckMode::Http as i32,
            headers,
            ..Default::default()
        };
        let ordered = vec![
            header("Z-Last", "1"),
            header("Authorization", "Bearer"),
            header("A-First", ""),
        ];
        let set = |config: HealthCheckConfig| -> Request {
            RequestType::SetHealthCheck(SetHealthCheck {
                cluster_id: String::from("app"),
                config,
            })
            .into()
        };
        // A reserved name: refused by validation, not by the type.
        let invalid = probe(vec![header("Host", "1")]);

        // AddCluster with an invalid inline health check leaves no cluster.
        let mut state = ConfigState::new();
        let err = state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("app"),
                    health_check: Some(invalid.clone()),
                    ..Default::default()
                })
                .into(),
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "health_check",
                    ..
                }
            ),
            "got {err}"
        );
        assert!(state.clusters.is_empty(), "no cluster may be inserted");

        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("app"),
                    ..Default::default()
                })
                .into(),
            )
            .expect("the cluster is added");
        state
            .dispatch(&set(probe(ordered.clone())))
            .expect("a valid header list is accepted");

        // A refused SetHealthCheck keeps the previous list, byte for byte.
        let before = state.clone();
        let err = state.dispatch(&set(invalid)).unwrap_err();
        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "health_check",
                    ..
                }
            ),
            "got {err}"
        );
        // `request_counts` is a census of dispatched orders, not configuration.
        let logical = |s: &ConfigState| {
            let mut c = s.clone();
            c.request_counts.clear();
            c
        };
        assert_eq!(
            logical(&state),
            logical(&before),
            "a refused order must not mutate the state"
        );
        assert_eq!(
            state.clusters["app"].health_check.as_ref().unwrap().headers,
            ordered
        );

        // Query: cluster state and the health-check listing.
        let queried = state.cluster_state("app").expect("cluster exists");
        assert_eq!(
            queried.configuration.unwrap().health_check.unwrap().headers,
            ordered
        );
        assert_eq!(
            state.list_health_checks(Some("app")).map["app"].headers,
            ordered
        );

        // Diff from an empty state, and from a state with other headers.
        let adds = ConfigState::new().diff(&state);
        let carried = adds.iter().any(|request| {
            matches!(
                &request.request_type,
                Some(RequestType::AddCluster(cluster))
                    if cluster.health_check.as_ref().is_some_and(|hc| hc.headers == ordered)
            )
        });
        assert!(carried, "the diff must carry the ordered headers: {adds:?}");
        let mut reordered = state.clone();
        reordered
            .dispatch(&set(probe(ordered.iter().rev().cloned().collect())))
            .expect("a reordered list is valid");
        assert!(
            !state.diff(&reordered).is_empty(),
            "a header reorder is a cluster change"
        );
        assert!(state.diff(&state.clone()).is_empty());

        // Saved-state file: write, parse back, replay.
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("headers.state");
        let mut file = File::create(&path).expect("creatable");
        let written = state.write_requests_to_file(&mut file).expect("saves");
        drop(file);
        let mut saved = Vec::new();
        File::open(&path)
            .expect("readable")
            .read_to_end(&mut saved)
            .expect("readable");
        let (remainder, requests) =
            parse_several_requests::<WorkerRequest>(&saved).expect("the file parses");
        assert!(remainder.is_empty());
        assert_eq!(requests.len(), written);
        let mut loaded = ConfigState::new();
        for request in &requests {
            loaded.dispatch(&request.content).expect("replays");
        }

        // Generated replay.
        let mut replayed = ConfigState::new();
        for request in state.generate_requests() {
            replayed.dispatch(&request).expect("replays");
        }

        for (name, other) in [("loaded", &loaded), ("replayed", &replayed)] {
            assert_eq!(
                other.clusters["app"].health_check.as_ref().unwrap().headers,
                ordered,
                "{name} state must keep the exact ordered headers"
            );
        }
    }

    /// A protected order reaches the state as metadata: names and the main
    /// process's fingerprints only, validated before any mutation. An order
    /// with a header lacking its fingerprint, or whose carriers do not follow
    /// its headers, is refused and the previous configuration stays.
    #[test]
    fn protected_health_check_order_stores_metadata_only_and_refuses_before_mutation() {
        use crate::proto::command::{
            HealthCheckConfig, HealthCheckHeader, HealthCheckHeaderValue, HealthCheckMode,
            SetProtectedHealthCheck,
        };

        const SECRET: &str = "SYNTHETIC-STATE-SECRET-77c1";
        let fingerprint = format!("sozu-hc-hmac-sha256:v1:{:032x}:{:064x}", 1, 2);
        let order = |fingerprint: &str, carrier_name: &str| {
            RequestType::SetProtectedHealthCheck(SetProtectedHealthCheck {
                cluster_id: String::from("app"),
                config: HealthCheckConfig {
                    uri: "/health".to_owned(),
                    interval: 10,
                    timeout: 5,
                    healthy_threshold: 3,
                    unhealthy_threshold: 3,
                    mode: HealthCheckMode::Http as i32,
                    headers: vec![HealthCheckHeader {
                        name: "Authorization".to_owned(),
                        fingerprint: fingerprint.to_owned(),
                    }],
                    ..Default::default()
                },
                values: vec![HealthCheckHeaderValue {
                    name: carrier_name.to_owned(),
                    value: SECRET.as_bytes().to_vec(),
                }],
            })
            .into()
        };
        let mut state = ConfigState::new();
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("app"),
                    ..Default::default()
                })
                .into(),
            )
            .expect("the cluster is added");
        let logical = |s: &ConfigState| {
            let mut c = s.clone();
            c.request_counts.clear();
            c
        };

        let before = logical(&state);
        for (what, refused) in [
            ("no fingerprint", order("", "Authorization")),
            ("another carrier", order(&fingerprint, "X-Other")),
        ] {
            assert!(state.dispatch(&refused).is_err(), "{what}");
            assert_eq!(logical(&state), before, "{what}: no mutation");
        }

        state
            .dispatch(&order(&fingerprint, "Authorization"))
            .expect("a fingerprinted order with its carrier is accepted");
        let stored = state.clusters["app"].health_check.as_ref().expect("set");
        assert_eq!(stored.headers[0].fingerprint, fingerprint);
        let rendered = format!("{state:?}{:?}", state.generate_requests());
        assert!(!rendered.contains(SECRET), "the state holds no value");
        let json = serde_json::to_string(&state.generate_requests()).expect("serializes");
        assert!(!json.contains(SECRET), "a replay holds no value");
    }

    /// A probe `port` targets a backend IP, a `unix_path` backend has none:
    /// whichever arrives second is refused, and the cluster, its health check
    /// and its backends stay as they were.
    /// A health check that verifies the IP address of its backends, in either TLS
    /// mode, next to a unix backend. With a name, or without verification, the
    /// address is not needed.
    #[test]
    fn a_verified_backend_ip_and_a_unix_backend_never_share_a_cluster() {
        use crate::proto::command::{
            BackendTlsConfig, BackendTlsVerification, HealthCheckConfig, HealthCheckMode,
            SetHealthCheck, SetProtectedHealthCheck,
        };

        let probe = |mode: HealthCheckMode, name: Option<&str>, verified: bool| {
            let path = format!(
                "{}/../lib/assets/mtls/ca-cert.pem",
                env!("CARGO_MANIFEST_DIR")
            );
            let ca = std::fs::read_to_string(path).expect("a test asset");
            let verification = if verified {
                BackendTlsVerification::CaCertificates
            } else {
                BackendTlsVerification::None
            };
            HealthCheckConfig {
                uri: String::from("/"),
                interval: 10,
                timeout: 5,
                healthy_threshold: 3,
                unhealthy_threshold: 3,
                mode: mode as i32,
                tls: Some(BackendTlsConfig {
                    server_name: name.map(ToOwned::to_owned),
                    verification: Some(verification as i32),
                    ca_certificates: verified.then_some(ca).into_iter().collect(),
                }),
                ..Default::default()
            }
        };
        let app = || String::from("app");
        let cluster = |health_check| -> Request {
            RequestType::AddCluster(Cluster {
                cluster_id: app(),
                health_check,
                ..Default::default()
            })
            .into()
        };
        let set = |config| -> Request {
            RequestType::SetHealthCheck(SetHealthCheck {
                cluster_id: app(),
                config,
            })
            .into()
        };
        let backend = || AddBackend {
            cluster_id: app(),
            backend_id: String::from("app-0"),
            address: SocketAddress::new_v4(127, 0, 0, 1, 1),
            unix_path: Some(String::from("/run/app.sock")),
            ..Default::default()
        };
        let refused = |state: &mut ConfigState, request: &Request| {
            let before = (state.clusters.clone(), state.backends.clone());
            let error = state.dispatch(request).unwrap_err();
            assert!(
                matches!(
                    error,
                    StateError::InvalidValue {
                        field: "health_check.tls",
                        reason: crate::config::HEALTH_CHECK_TLS_IP_UNIX_REFUSED,
                    }
                ),
                "unexpected refusal: {error}"
            );
            assert_eq!(before, (state.clusters.clone(), state.backends.clone()));
        };

        for mode in [HealthCheckMode::Https, HealthCheckMode::Tls] {
            // The check is there first, whichever verb adds the backend.
            let mut state = ConfigState::new();
            state
                .dispatch(&cluster(Some(probe(mode, None, true))))
                .unwrap();
            refused(&mut state, &RequestType::AddUnixBackend(backend()).into());
            refused(&mut state, &RequestType::AddBackend(backend()).into());

            // The backend is there first.
            let mut state = ConfigState::new();
            state.dispatch(&cluster(None)).unwrap();
            state
                .dispatch(&RequestType::AddUnixBackend(backend()).into())
                .unwrap();
            refused(&mut state, &set(probe(mode, None, true)));
            refused(&mut state, &cluster(Some(probe(mode, None, true))));
            let protected = RequestType::SetProtectedHealthCheck(SetProtectedHealthCheck {
                cluster_id: app(),
                config: probe(mode, None, true),
                values: Vec::new(),
            });
            assert_eq!(
                state.health_check_port_unix_conflict(&protected),
                Some(crate::config::HEALTH_CHECK_TLS_IP_UNIX_REFUSED)
            );

            state
                .dispatch(&set(probe(mode, Some("app.internal"), true)))
                .expect("a name needs no address");
            state
                .dispatch(&set(probe(mode, None, false)))
                .expect("nothing is verified");
        }
    }

    /// The certificates of a TLS health check are saved with the state, and come
    /// back from it. No listing holds them, and a client that sends back what a
    /// listing showed is refused: the check is neither changed nor dropped.
    #[test]
    fn a_tls_health_check_survives_a_saved_state_and_no_listing_holds_its_certificates() {
        use crate::proto::command::{
            BackendTlsConfig, BackendTlsVerification, HealthCheckConfig, HealthCheckMode,
        };

        let path = format!(
            "{}/../lib/assets/mtls/ca-cert.pem",
            env!("CARGO_MANIFEST_DIR")
        );
        let ca = std::fs::read_to_string(path).expect("a test asset");
        let config = HealthCheckConfig {
            uri: String::from("/"),
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            mode: HealthCheckMode::Https as i32,
            tls: Some(BackendTlsConfig {
                server_name: Some(String::from("app.internal")),
                verification: Some(BackendTlsVerification::CaCertificates as i32),
                // Three certificates in two items.
                ca_certificates: vec![ca.repeat(2), ca],
            }),
            alpn: Some(1),
            ..Default::default()
        };
        let mut state = ConfigState::new();
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("app"),
                    health_check: Some(config.to_owned()),
                    ..Default::default()
                })
                .into(),
            )
            .unwrap();

        let directory = tempfile::tempdir().expect("a temporary directory");
        let saved = directory.path().join("tls.state");
        let mut file = File::create(&saved).expect("creatable");
        state.write_requests_to_file(&mut file).expect("saves");
        let saved = std::fs::read(&saved).expect("readable");
        let (_, requests) =
            crate::parser::parse_several_requests::<WorkerRequest>(&saved).expect("parses");
        let mut loaded = ConfigState::new();
        for request in requests {
            loaded.dispatch(&request.content).expect("replays");
        }
        assert_eq!(loaded.clusters["app"].health_check, Some(config.to_owned()));
        let json = serde_json::to_string(&BackendTlsConfig::default()).unwrap();
        let without = json.replace(",\"ca_certificates\":[]", "");
        assert_ne!(json, without);
        assert_eq!(
            serde_json::from_str::<BackendTlsConfig>(&without).unwrap(),
            BackendTlsConfig::default()
        );

        let shown = |information: Option<crate::proto::command::ClusterInformation>| {
            let cluster = information.unwrap().configuration.unwrap();
            (cluster.health_check.to_owned().unwrap(), cluster)
        };
        let listed = state.list_health_checks(None).map["app"].to_owned();
        let (queried, resent) = shown(state.cluster_state("app"));
        for redacted in [listed, queried] {
            let tls = redacted.tls.as_ref().unwrap();
            assert_eq!(tls.server_name.as_deref(), Some("app.internal"));
            assert_eq!(tls.ca_certificates.len(), 3, "the certificates are counted");
            assert!(!serde_json::to_string(&redacted).unwrap().contains("BEGIN"));
        }
        assert!(
            state
                .dispatch(&RequestType::AddCluster(resent).into())
                .is_err()
        );
        assert_eq!(state.clusters["app"].health_check, Some(config.to_owned()));

        // What `sozu cluster h2` reads and sends back.
        let (complete, resent) = shown(state.cluster_state_with_certificates("app"));
        assert_eq!(complete, config);
        state
            .dispatch(&RequestType::AddCluster(resent).into())
            .expect("the same cluster");
    }

    #[test]
    fn a_health_check_port_and_a_unix_backend_never_share_a_cluster() {
        use crate::proto::command::{HealthCheckConfig, HealthCheckMode, SetHealthCheck};

        let probe = |port| HealthCheckConfig {
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            mode: HealthCheckMode::Tcp as i32,
            port,
            ..Default::default()
        };
        let cluster = |health_check| -> Request {
            RequestType::AddCluster(Cluster {
                cluster_id: String::from("app"),
                health_check,
                ..Default::default()
            })
            .into()
        };
        let backend = |unix_path: Option<&str>| AddBackend {
            cluster_id: String::from("app"),
            backend_id: String::from("app-0"),
            address: SocketAddress::new_v4(127, 0, 0, 1, 1),
            unix_path: unix_path.map(ToOwned::to_owned),
            ..Default::default()
        };
        let add_unix: Request = RequestType::AddUnixBackend(backend(Some("/run/app.sock"))).into();
        let set = |port| -> Request {
            RequestType::SetHealthCheck(SetHealthCheck {
                cluster_id: String::from("app"),
                config: probe(port),
            })
            .into()
        };
        let refused = |state: &mut ConfigState, request: &Request| {
            let before = (state.clusters.clone(), state.backends.clone());
            let error = state.dispatch(request).unwrap_err();
            assert!(
                matches!(
                    error,
                    StateError::InvalidValue {
                        field: "health_check.port",
                        reason: crate::config::HEALTH_CHECK_PORT_UNIX_REFUSED,
                    }
                ),
                "expected the probe port / unix_path refusal, got: {error}"
            );
            assert_eq!(before, (state.clusters.clone(), state.backends.clone()));
        };

        // The probe port is there first.
        let mut state = ConfigState::new();
        state.dispatch(&cluster(Some(probe(Some(8081))))).unwrap();
        refused(&mut state, &add_unix);
        assert!(state.backends.get("app").is_none_or(Vec::is_empty));
        state
            .dispatch(&RequestType::AddBackend(backend(None)).into())
            .expect("an IP backend takes the probe port");

        // The unix backend is there first, through `SetHealthCheck`, then an
        // `AddCluster` upsert.
        let mut state = ConfigState::new();
        state.dispatch(&cluster(Some(probe(None)))).unwrap();
        state.dispatch(&add_unix).unwrap();
        refused(&mut state, &set(Some(8081)));
        refused(&mut state, &cluster(Some(probe(Some(8081)))));
        assert_eq!(state.clusters["app"].health_check, Some(probe(None)));
        state
            .dispatch(&set(None))
            .expect("a unix backend is probed through its socket");
        state
            .dispatch(&cluster(None))
            .expect("an upsert without a health check keeps the unix backend");

        // An unknown cluster keeps its own diagnostic.
        let mut state = ConfigState::new();
        assert!(matches!(
            state.dispatch(&set(Some(8081))).unwrap_err(),
            StateError::NotFound { .. }
        ));
        assert!(matches!(
            state.dispatch(&add_unix).unwrap_err(),
            StateError::ClusterNotFound { .. }
        ));
    }

    /// ALPN validation: reject unknown ALPN values.
    #[test]
    fn update_https_listener_alpn_unknown_value_rejected() {
        use crate::proto::command::AlpnProtocols;

        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            alpn_protocols: Some(AlpnProtocols {
                values: vec!["h3".to_owned()],
            }),
            ..Default::default()
        };
        let err = state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .unwrap_err();
        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "alpn_protocols",
                    ..
                }
            ),
            "expected InvalidValue for unknown ALPN, got: {err}"
        );
    }

    /// ALPN validation: empty values vec = reset to default, must be accepted.
    #[test]
    fn update_https_listener_alpn_empty_reset_accepted() {
        use crate::proto::command::AlpnProtocols;

        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        let mut listener = make_https_listener(addr);
        listener.alpn_protocols = vec!["h2".to_owned()];
        state
            .dispatch(&RequestType::AddHttpsListener(listener).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            alpn_protocols: Some(AlpnProtocols { values: vec![] }),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .expect("empty ALPN reset must succeed");

        let listener = state.https_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert!(
            listener.alpn_protocols.is_empty(),
            "ALPN must have been reset to empty"
        );
    }

    /// ALPN validation: valid values ["h2", "http/1.1"] must be accepted.
    #[test]
    fn update_https_listener_alpn_valid_values_accepted() {
        use crate::proto::command::AlpnProtocols;

        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            alpn_protocols: Some(AlpnProtocols {
                values: vec!["h2".to_owned(), "http/1.1".to_owned()],
            }),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .expect("valid ALPN must be accepted");

        let listener = state.https_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.alpn_protocols, vec!["h2", "http/1.1"]);
    }

    /// ALPN absent wrapper: when `alpn_protocols` is None in the patch, the
    /// listener's ALPN field must not be touched.
    #[test]
    fn update_https_listener_alpn_absent_preserves_existing() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        let mut listener = make_https_listener(addr);
        listener.alpn_protocols = vec!["h2".to_owned()];
        state
            .dispatch(&RequestType::AddHttpsListener(listener).into())
            .unwrap();

        // patch with no alpn_protocols field
        let patch = UpdateHttpsListenerConfig {
            address: addr,
            front_timeout: Some(10),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .unwrap();

        let listener = state.https_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(
            listener.alpn_protocols,
            vec!["h2"],
            "ALPN must be preserved when not patched"
        );
    }

    /// sozu_id_header validation: empty string must be rejected.
    #[test]
    fn update_https_listener_sozu_id_header_empty_rejected() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            sozu_id_header: Some(String::new()),
            ..Default::default()
        };
        let err = state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .unwrap_err();
        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "sozu_id_header",
                    ..
                }
            ),
            "expected InvalidValue for empty header name, got: {err}"
        );
    }

    /// sozu_id_header validation: value containing colon must be rejected.
    #[test]
    fn update_https_listener_sozu_id_header_colon_rejected() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            sozu_id_header: Some("bad: value".to_owned()),
            ..Default::default()
        };
        let err = state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .unwrap_err();
        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "sozu_id_header",
                    ..
                }
            ),
            "expected InvalidValue for header name with colon, got: {err}"
        );
    }

    /// sozu_id_header validation: well-formed token must be accepted.
    #[test]
    fn update_https_listener_sozu_id_header_valid_accepted() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            sozu_id_header: Some("X-Edge-Id".to_owned()),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .expect("valid header name must be accepted");

        let listener = state.https_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.sozu_id_header.as_deref(), Some("X-Edge-Id"));
    }

    /// sozu#322: an `AddHttpListener` / `AddHttpsListener` carrying a
    /// `forwarded_headers` wire value that names no `ForwardedHeaders`
    /// variant is refused and stores nothing, as an update carrying one is.
    /// Without this the state would record the raw number while the worker
    /// reads it as the default. A known value is accepted.
    #[test]
    fn add_listener_rejects_an_unknown_forwarded_headers_value() {
        let http = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let https = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();

        let http_error = state
            .dispatch(
                &RequestType::AddHttpListener(HttpListenerConfig {
                    forwarded_headers: Some(42),
                    ..make_http_listener(http)
                })
                .into(),
            )
            .unwrap_err();
        let https_error = state
            .dispatch(
                &RequestType::AddHttpsListener(HttpsListenerConfig {
                    forwarded_headers: Some(-1),
                    ..make_https_listener(https)
                })
                .into(),
            )
            .unwrap_err();
        for error in [http_error, https_error] {
            assert!(
                matches!(
                    error,
                    StateError::InvalidValue {
                        field: "forwarded_headers",
                        ..
                    }
                ),
                "expected InvalidValue for an unknown mode, got: {error}"
            );
        }
        assert!(state.http_listeners.is_empty() && state.https_listeners.is_empty());

        state
            .dispatch(
                &RequestType::AddHttpListener(HttpListenerConfig {
                    forwarded_headers: Some(ForwardedHeaders::Rfc7239 as i32),
                    ..make_http_listener(http)
                })
                .into(),
            )
            .expect("a known mode must be accepted on an HTTP listener");
        state
            .dispatch(
                &RequestType::AddHttpsListener(HttpsListenerConfig {
                    forwarded_headers: Some(ForwardedHeaders::None as i32),
                    ..make_https_listener(https)
                })
                .into(),
            )
            .expect("a known mode must be accepted on an HTTPS listener");
    }

    /// sozu#322: `forwarded_headers` is hot-updatable on HTTP and HTTPS
    /// listeners — the main-process state records the patched mode, so a
    /// `ListListeners`, a `SaveState` and an upgrade replay all carry it —
    /// and a wire value naming no `ForwardedHeaders` variant is refused.
    #[test]
    fn update_listener_forwarded_headers_applies_and_rejects_unknown_values() {
        let http = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let https = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpListener(make_http_listener(http)).into())
            .unwrap();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(https)).into())
            .unwrap();

        state
            .dispatch(
                &RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                    address: http,
                    forwarded_headers: Some(ForwardedHeaders::Rfc7239 as i32),
                    ..Default::default()
                })
                .into(),
            )
            .expect("a known mode must be accepted on an HTTP listener");
        state
            .dispatch(
                &RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                    address: https,
                    forwarded_headers: Some(ForwardedHeaders::None as i32),
                    ..Default::default()
                })
                .into(),
            )
            .expect("a known mode must be accepted on an HTTPS listener");
        assert_eq!(
            state.http_listeners[&http.into()].forwarded_headers(),
            ForwardedHeaders::Rfc7239
        );
        assert_eq!(
            state.https_listeners[&https.into()].forwarded_headers(),
            ForwardedHeaders::None
        );

        let http_error = state
            .dispatch(
                &RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                    address: http,
                    forwarded_headers: Some(42),
                    ..Default::default()
                })
                .into(),
            )
            .unwrap_err();
        let https_error = state
            .dispatch(
                &RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                    address: https,
                    forwarded_headers: Some(-1),
                    ..Default::default()
                })
                .into(),
            )
            .unwrap_err();
        for error in [http_error, https_error] {
            assert!(
                matches!(
                    error,
                    StateError::InvalidValue {
                        field: "forwarded_headers",
                        ..
                    }
                ),
                "expected InvalidValue for an unknown mode, got: {error}"
            );
        }
        // A refused patch leaves the recorded mode as it was.
        assert_eq!(
            state.http_listeners[&http.into()].forwarded_headers(),
            ForwardedHeaders::Rfc7239
        );
        assert_eq!(
            state.https_listeners[&https.into()].forwarded_headers(),
            ForwardedHeaders::None
        );
    }

    /// h2_graceful_shutdown_deadline_seconds = 0 must be allowed (means "wait forever").
    #[test]
    fn update_https_listener_graceful_shutdown_zero_allowed() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            h2_graceful_shutdown_deadline_seconds: Some(0),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .expect("graceful_shutdown_deadline=0 must be allowed");

        let listener = state.https_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.h2_graceful_shutdown_deadline_seconds, Some(0));
    }

    // ── update_http_listener ───────────────────────────────────────────────────

    /// Happy path for HTTP listener patch.
    #[test]
    fn update_http_listener_happy_path() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpListener(make_http_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpListenerConfig {
            address: addr,
            front_timeout: Some(15),
            h2_max_rst_stream_per_window: Some(25),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpListener(patch).into())
            .expect("HTTP update must succeed");

        let listener = state.http_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.front_timeout, 15);
        assert_eq!(listener.h2_max_rst_stream_per_window, Some(25));
        // untouched
        assert_eq!(listener.back_timeout, 30);
    }

    /// sozu-proxy/sozu#1715: the `answers` map of an HTTP listener patch is
    /// recorded in the main state as the workers apply it
    /// (`HttpListener::update_config`, `crates/proto/src/http.rs`): a non-empty body
    /// replaces the stored template for its status, an empty body preserves
    /// it, and the other statuses are untouched. Without it `SaveState`,
    /// `ListListeners` and the replay to an upgraded worker lose the patch.
    #[test]
    fn update_http_listener_records_the_answers_map() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let mut state = ConfigState::new();
        let mut listener = make_http_listener(addr);
        listener.answers = [
            ("404".to_owned(), "stored 404".to_owned()),
            ("503".to_owned(), "stored 503".to_owned()),
        ]
        .into();
        state
            .dispatch(&RequestType::AddHttpListener(listener).into())
            .unwrap();

        let patch = UpdateHttpListenerConfig {
            address: addr,
            answers: [
                ("404".to_owned(), String::new()),
                ("503".to_owned(), "patched 503".to_owned()),
                ("429".to_owned(), "patched 429".to_owned()),
            ]
            .into(),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpListener(patch).into())
            .expect("HTTP update must succeed");

        let listener = state.http_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(
            listener.answers.get("404").map(String::as_str),
            Some("stored 404"),
            "an empty body preserves the stored template"
        );
        assert_eq!(
            listener.answers.get("503").map(String::as_str),
            Some("patched 503")
        );
        assert_eq!(
            listener.answers.get("429").map(String::as_str),
            Some("patched 429")
        );
        assert_eq!(listener.answers.len(), 3);
    }

    /// A listener that was created with a page holds it in `http_answers` and in `answers`,
    /// and serves the second. `sozu listener http update --answer-404` sends the new page
    /// in the first: the main process and the workers took it, and went on with the old
    /// one. They also dropped the page of status 429.
    ///
    /// TO SEE THIS RED: in `merge_listener_answers`, leave the map as it is when the patch
    /// has a page in `http_answers`. Or drop status 429 from `merge_custom_http_answers`.
    #[test]
    fn an_updated_page_replaces_the_one_that_the_listener_serves() {
        let pages = |of: &str| CustomHttpAnswers {
            answer_301: Some(format!("{of} 301")),
            answer_400: Some(format!("{of} 400")),
            answer_401: Some(format!("{of} 401")),
            answer_404: Some(format!("{of} 404")),
            answer_408: Some(format!("{of} 408")),
            answer_413: Some(format!("{of} 413")),
            answer_421: Some(format!("{of} 421")),
            answer_429: Some(format!("{of} 429")),
            answer_502: Some(format!("{of} 502")),
            answer_503: Some(format!("{of} 503")),
            answer_504: Some(format!("{of} 504")),
            answer_507: Some(format!("{of} 507")),
        };
        // The map of the listener: every page but one, and one that has no field.
        let map = |of: &str| -> BTreeMap<String, String> {
            let statuses = [
                "301", "400", "401", "404", "408", "413", "421", "429", "502", "504", "507",
            ];
            let pages = statuses.map(|status| (status.to_owned(), format!("{of} {status}")));
            BTreeMap::from_iter(
                pages
                    .into_iter()
                    .chain([("418".to_owned(), "file 418".to_owned())]),
            )
        };
        let address = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let http = HttpListenerConfig {
            http_answers: Some(pages("file")),
            answers: map("file"),
            ..make_http_listener(address)
        };
        let https = HttpsListenerConfig {
            http_answers: Some(pages("file")),
            answers: map("file"),
            ..make_https_listener(address)
        };
        let mut state = ConfigState::new();
        for order in [
            RequestType::AddHttpListener(http),
            RequestType::AddHttpsListener(https),
            RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                address,
                http_answers: Some(pages("new")),
                ..Default::default()
            }),
            RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                address,
                http_answers: Some(pages("new")),
                ..Default::default()
            }),
        ] {
            state.dispatch(&order.into()).expect("a valid order");
        }
        let key = ListenerKey::from(address);
        let (http, https) = (&state.http_listeners[&key], &state.https_listeners[&key]);
        assert_eq!(http.http_answers.as_ref(), Some(&pages("new")));
        assert_eq!(http.answers, map("new"));
        assert_eq!(https.http_answers.as_ref(), Some(&pages("new")));
        assert_eq!(https.answers, map("new"));
    }

    /// An update can have a page for a status in both of its fields. The page of `answers`
    /// is served, as at the creation of the listener.
    #[test]
    fn the_answers_map_of_an_update_wins_over_its_older_fields() {
        let address = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let mut state = ConfigState::new();
        let page = |of: &str| ("404".to_owned(), of.to_owned());
        for order in [
            RequestType::AddHttpListener(HttpListenerConfig {
                answers: [page("file")].into(),
                ..make_http_listener(address)
            }),
            RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                address,
                http_answers: Some(CustomHttpAnswers {
                    answer_404: Some("older field".to_owned()),
                    ..Default::default()
                }),
                answers: [page("map")].into(),
                ..Default::default()
            }),
        ] {
            state.dispatch(&order.into()).expect("a valid order");
        }
        let listener = &state.http_listeners[&ListenerKey::from(address)];
        assert_eq!(listener.answers, [page("map")].into());
    }

    /// sozu-proxy/sozu#1715: an HTTPS listener patch records its `answers`
    /// map and its `hsts` block in the main state as the workers apply them
    /// (`HttpsListener::update_config`, `crates/proto/src/https.rs`). `hsts` is a
    /// full-object replacement, and a patch without it keeps the recorded
    /// policy.
    #[test]
    fn update_https_listener_records_the_answers_map_and_hsts() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        let mut listener = make_https_listener(addr);
        listener.answers = [("404".to_owned(), "stored 404".to_owned())].into();
        listener.hsts = Some(HstsConfig {
            enabled: Some(true),
            max_age: Some(300),
            include_subdomains: Some(true),
            ..Default::default()
        });
        state
            .dispatch(&RequestType::AddHttpsListener(listener).into())
            .unwrap();

        let disabled = HstsConfig {
            enabled: Some(false),
            ..Default::default()
        };
        let patch = UpdateHttpsListenerConfig {
            address: addr,
            answers: [
                ("404".to_owned(), String::new()),
                ("503".to_owned(), "patched 503".to_owned()),
            ]
            .into(),
            hsts: Some(disabled),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .expect("HTTPS update must succeed");

        let listener = state.https_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(
            listener.answers.get("404").map(String::as_str),
            Some("stored 404"),
            "an empty body preserves the stored template"
        );
        assert_eq!(
            listener.answers.get("503").map(String::as_str),
            Some("patched 503")
        );
        assert_eq!(listener.answers.len(), 2);
        assert_eq!(
            listener.hsts,
            Some(disabled),
            "the patched hsts block replaces the stored one whole"
        );

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            front_timeout: Some(15),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .expect("HTTPS update must succeed");
        let listener = state.https_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(
            listener.hsts,
            Some(disabled),
            "a patch without hsts keeps the recorded policy"
        );
    }

    /// A patch is judged by what the listener would have, whichever of the two it brings, and
    /// refused whole. A listener whose saved state broke the rule still takes the other
    /// patches.
    ///
    /// To SEE THIS RED: judge the patch alone in `validate_h2_stream_read_grace_patch`, or
    /// drop its first test, or the call of it from `update_http_listener` or
    /// `update_https_listener`.
    #[test]
    fn a_listener_patch_keeps_the_h2_stream_read_grace_within_the_idle_timeout() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8443);
        // What the listener has, then the patch, as (read grace, idle timeout).
        for (has, patch, is_accepted) in [
            ((None, None), (Some(30), None), true),
            ((None, None), (Some(31), None), false),
            ((None, None), (Some(31), Some(40)), true),
            ((None, Some(5)), (Some(6), None), false),
            ((Some(6), Some(10)), (None, Some(5)), false),
            ((Some(6), Some(10)), (Some(5), Some(5)), true),
            ((Some(6), Some(5)), (None, None), true),
        ] {
            let mut state = ConfigState::new();
            let http = HttpListenerConfig {
                address,
                h2_stream_read_grace_seconds: has.0,
                h2_stream_idle_timeout_seconds: has.1,
                ..Default::default()
            };
            let https = HttpsListenerConfig {
                address,
                h2_stream_read_grace_seconds: has.0,
                h2_stream_idle_timeout_seconds: has.1,
                ..Default::default()
            };
            let http_patch = UpdateHttpListenerConfig {
                address,
                sticky_name: Some("PATCHED".to_owned()),
                h2_stream_read_grace_seconds: patch.0,
                h2_stream_idle_timeout_seconds: patch.1,
                ..Default::default()
            };
            let https_patch = UpdateHttpsListenerConfig {
                address,
                sticky_name: Some("PATCHED".to_owned()),
                h2_stream_read_grace_seconds: patch.0,
                h2_stream_idle_timeout_seconds: patch.1,
                ..Default::default()
            };
            for (add, update) in [
                (
                    RequestType::AddHttpListener(http),
                    RequestType::UpdateHttpListener(http_patch),
                ),
                (
                    RequestType::AddHttpsListener(https),
                    RequestType::UpdateHttpsListener(https_patch),
                ),
            ] {
                state.dispatch(&add.into()).expect("the listener is added");
                let patched = state.dispatch(&update.into());
                assert_eq!(
                    patched.is_ok(),
                    is_accepted,
                    "{has:?} {patch:?}: {patched:?}"
                );
            }
            let http = state.http_listeners.values().next().expect("the HTTP one");
            let https = state
                .https_listeners
                .values()
                .next()
                .expect("the HTTPS one");
            let merged = match is_accepted {
                true => (patch.0.or(has.0), patch.1.or(has.1)),
                false => has,
            };
            assert_eq!(
                (
                    http.h2_stream_read_grace_seconds,
                    http.h2_stream_idle_timeout_seconds
                ),
                merged
            );
            assert_eq!(
                (
                    https.h2_stream_read_grace_seconds,
                    https.h2_stream_idle_timeout_seconds
                ),
                merged
            );
            assert_eq!(http.sticky_name == "PATCHED", is_accepted);
        }
    }

    /// HTTP listener: flood knob 0 is rejected.
    #[test]
    fn update_http_listener_flood_knob_zero_rejected() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpListener(make_http_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpListenerConfig {
            address: addr,
            h2_max_window_update_stream0_per_window: Some(0),
            ..Default::default()
        };
        let err = state
            .dispatch(&RequestType::UpdateHttpListener(patch).into())
            .unwrap_err();
        assert!(
            matches!(
                err,
                StateError::InvalidValue {
                    field: "h2_max_window_update_stream0_per_window",
                    ..
                }
            ),
            "expected InvalidValue, got: {err}"
        );
    }

    // ── X-Real-IP knobs (sozu#1688) ─────────────────────────────────────────────

    /// A hot patch of `elide_x_real_ip` / `send_x_real_ip` on an HTTP listener
    /// is recorded in the main state, which `listener list` and `SaveState`
    /// read.
    #[test]
    fn update_http_listener_x_real_ip_patch_applied() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpListener(make_http_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpListenerConfig {
            address: addr,
            elide_x_real_ip: Some(true),
            send_x_real_ip: Some(true),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpListener(patch).into())
            .expect("HTTP update must succeed");

        let listener = state.http_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.elide_x_real_ip, Some(true));
        assert_eq!(listener.send_x_real_ip, Some(true));
        // untouched
        assert_eq!(listener.front_timeout, 60);
    }

    /// A hot patch of `elide_client_forwarding_headers` on an HTTP or HTTPS
    /// listener is recorded in the main state, which `listener list` and
    /// `SaveState` read, and a later patch that does not name it leaves it
    /// set. A listener added without the key keeps it absent, so its saved
    /// state is unchanged.
    ///
    /// TO SEE THIS RED: drop either `patch.elide_client_forwarding_headers`
    /// arm from `ConfigState::update_http_listener` or
    /// `ConfigState::update_https_listener`.
    #[test]
    fn update_listener_elide_client_forwarding_headers_patch_applied_and_preserved() {
        let http = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let https = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpListener(make_http_listener(http)).into())
            .unwrap();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(https)).into())
            .unwrap();
        assert_eq!(
            state.http_listeners[&http.into()].elide_client_forwarding_headers,
            None
        );
        assert_eq!(
            state.https_listeners[&https.into()].elide_client_forwarding_headers,
            None
        );

        state
            .dispatch(
                &RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                    address: http,
                    elide_client_forwarding_headers: Some(true),
                    ..Default::default()
                })
                .into(),
            )
            .expect("HTTP update must succeed");
        state
            .dispatch(
                &RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                    address: https,
                    elide_client_forwarding_headers: Some(true),
                    ..Default::default()
                })
                .into(),
            )
            .expect("HTTPS update must succeed");
        assert_eq!(
            state.http_listeners[&http.into()].elide_client_forwarding_headers,
            Some(true)
        );
        assert_eq!(
            state.https_listeners[&https.into()].elide_client_forwarding_headers,
            Some(true)
        );

        // A patch that does not name the key leaves it alone.
        state
            .dispatch(
                &RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                    address: http,
                    send_x_real_ip: Some(true),
                    ..Default::default()
                })
                .into(),
            )
            .expect("HTTP update must succeed");
        assert_eq!(
            state.http_listeners[&http.into()].elide_client_forwarding_headers,
            Some(true)
        );

        state
            .dispatch(
                &RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                    address: https,
                    elide_client_forwarding_headers: Some(false),
                    ..Default::default()
                })
                .into(),
            )
            .expect("HTTPS update must succeed");
        assert_eq!(
            state.https_listeners[&https.into()].elide_client_forwarding_headers,
            Some(false)
        );
    }

    /// A hot patch of `h2c_prior_knowledge` on an HTTP listener is recorded in
    /// the main state, and a patch that does not name it preserves it
    /// (sozu-proxy/sozu#1911).
    #[test]
    fn update_http_listener_h2c_prior_knowledge_patch_applied_and_preserved() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpListener(make_http_listener(addr)).into())
            .unwrap();
        assert_eq!(
            state
                .http_listeners
                .get(&ListenerKey::from(addr))
                .unwrap()
                .h2c_prior_knowledge,
            None
        );

        let patch = UpdateHttpListenerConfig {
            address: addr,
            h2c_prior_knowledge: Some(true),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpListener(patch).into())
            .expect("HTTP update must succeed");
        let listener = state.http_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.h2c_prior_knowledge, Some(true));
        // untouched
        assert_eq!(listener.front_timeout, 60);

        let patch = UpdateHttpListenerConfig {
            address: addr,
            send_x_real_ip: Some(true),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpListener(patch).into())
            .expect("HTTP update must succeed");
        let listener = state.http_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(
            listener.h2c_prior_knowledge,
            Some(true),
            "a patch that does not name h2c_prior_knowledge must preserve it"
        );
    }

    /// An absent X-Real-IP field preserves the recorded value, and patching one
    /// knob never writes the other.
    #[test]
    fn update_http_listener_x_real_ip_absent_preserves_existing() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let mut state = ConfigState::new();
        let listener = HttpListenerConfig {
            elide_x_real_ip: Some(true),
            send_x_real_ip: Some(false),
            ..make_http_listener(addr)
        };
        state
            .dispatch(&RequestType::AddHttpListener(listener).into())
            .unwrap();

        let patch = UpdateHttpListenerConfig {
            address: addr,
            send_x_real_ip: Some(true),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpListener(patch).into())
            .expect("HTTP update must succeed");

        let listener = state.http_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.elide_x_real_ip, Some(true));
        assert_eq!(listener.send_x_real_ip, Some(true));
    }

    /// A hot patch of the X-Real-IP knobs on an HTTPS listener is recorded in
    /// the main state.
    #[test]
    fn update_https_listener_x_real_ip_patch_applied() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(addr)).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            elide_x_real_ip: Some(true),
            send_x_real_ip: Some(true),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .expect("HTTPS update must succeed");

        let listener = state.https_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.elide_x_real_ip, Some(true));
        assert_eq!(listener.send_x_real_ip, Some(true));
        // untouched
        assert_eq!(listener.front_timeout, 60);
    }

    /// An absent X-Real-IP field preserves the recorded HTTPS value, and
    /// patching one knob never writes the other.
    #[test]
    fn update_https_listener_x_real_ip_absent_preserves_existing() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        let listener = HttpsListenerConfig {
            elide_x_real_ip: Some(false),
            send_x_real_ip: Some(true),
            ..make_https_listener(addr)
        };
        state
            .dispatch(&RequestType::AddHttpsListener(listener).into())
            .unwrap();

        let patch = UpdateHttpsListenerConfig {
            address: addr,
            elide_x_real_ip: Some(true),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateHttpsListener(patch).into())
            .expect("HTTPS update must succeed");

        let listener = state.https_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.elide_x_real_ip, Some(true));
        assert_eq!(listener.send_x_real_ip, Some(true));
    }

    /// The hot X-Real-IP values survive `generate_requests`, the replay a new
    /// worker receives on upgrade or restart: replaying it must not revert them.
    #[test]
    fn update_listener_x_real_ip_survives_generate_requests_replay() {
        let http_addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let https_addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpListener(make_http_listener(http_addr)).into())
            .unwrap();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(https_addr)).into())
            .unwrap();
        state
            .dispatch(
                &RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                    address: http_addr,
                    elide_x_real_ip: Some(true),
                    send_x_real_ip: Some(true),
                    ..Default::default()
                })
                .into(),
            )
            .unwrap();
        state
            .dispatch(
                &RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                    address: https_addr,
                    elide_x_real_ip: Some(true),
                    send_x_real_ip: Some(true),
                    ..Default::default()
                })
                .into(),
            )
            .unwrap();

        let mut replayed = ConfigState::new();
        for request in state.generate_requests() {
            replayed
                .dispatch(&request)
                .expect("could not replay generated request");
        }

        let http = replayed
            .http_listeners
            .get(&ListenerKey::from(http_addr))
            .expect("replayed HTTP listener");
        assert_eq!(http.elide_x_real_ip, Some(true));
        assert_eq!(http.send_x_real_ip, Some(true));
        let https = replayed
            .https_listeners
            .get(&ListenerKey::from(https_addr))
            .expect("replayed HTTPS listener");
        assert_eq!(https.elide_x_real_ip, Some(true));
        assert_eq!(https.send_x_real_ip, Some(true));
    }

    /// sozu-proxy/sozu#1982: a `drain_timeout_seconds` patch is recorded on
    /// TCP, HTTP and HTTPS listeners, an absent field keeps the current value,
    /// and the patched values survive `generate_requests`, the replay a new
    /// worker receives on upgrade or restart, and the JSON of a saved state.
    #[test]
    fn update_listener_drain_timeout_is_recorded_and_survives_replay() {
        let tcp_addr = SocketAddress::new_v4(0, 0, 0, 0, 9000);
        let http_addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let https_addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddTcpListener(make_tcp_listener(tcp_addr)).into())
            .unwrap();
        state
            .dispatch(&RequestType::AddHttpListener(make_http_listener(http_addr)).into())
            .unwrap();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(https_addr)).into())
            .unwrap();
        assert_eq!(
            state.tcp_listeners[&ListenerKey::from(tcp_addr)].drain_timeout_seconds,
            None,
            "a listener added without the key has no drain"
        );

        for request in [
            RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
                address: tcp_addr,
                drain_timeout_seconds: Some(300),
                ..Default::default()
            }),
            RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                address: http_addr,
                drain_timeout_seconds: Some(30),
                ..Default::default()
            }),
            RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                address: https_addr,
                drain_timeout_seconds: Some(0),
                ..Default::default()
            }),
            // An absent field preserves the value just patched in.
            RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
                address: tcp_addr,
                front_timeout: Some(5),
                ..Default::default()
            }),
        ] {
            state
                .dispatch(&request.into())
                .expect("a drain_timeout_seconds patch is accepted");
        }

        let check = |state: &ConfigState, origin: &str| {
            assert_eq!(
                state.tcp_listeners[&ListenerKey::from(tcp_addr)].drain_timeout_seconds,
                Some(300),
                "{origin}: TCP"
            );
            assert_eq!(
                state.http_listeners[&ListenerKey::from(http_addr)].drain_timeout_seconds,
                Some(30),
                "{origin}: HTTP"
            );
            assert_eq!(
                state.https_listeners[&ListenerKey::from(https_addr)].drain_timeout_seconds,
                Some(0),
                "{origin}: HTTPS"
            );
        };
        check(&state, "patched state");

        let mut replayed = ConfigState::new();
        for request in state.generate_requests() {
            replayed
                .dispatch(&request)
                .expect("could not replay generated request");
        }
        check(&replayed, "replayed state");

        let json = serde_json::to_string(&state.generate_requests()).expect("serializes");
        let saved: Vec<Request> = serde_json::from_str(&json).expect("deserializes");
        let mut loaded = ConfigState::new();
        for request in saved {
            loaded
                .dispatch(&request)
                .expect("could not load a saved request");
        }
        check(&loaded, "loaded state");
    }

    /// The three listeners of the `proxy_protocol_trusted_sources` tests, each
    /// with `expect_proxy` set, and their addresses (TCP, HTTP, HTTPS).
    fn state_with_expect_proxy_listeners() -> (ConfigState, [SocketAddress; 3]) {
        let tcp_addr = SocketAddress::new_v4(0, 0, 0, 0, 9000);
        let http_addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let https_addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        for request in [
            RequestType::AddTcpListener(TcpListenerConfig {
                expect_proxy: true,
                ..make_tcp_listener(tcp_addr)
            }),
            RequestType::AddHttpListener(HttpListenerConfig {
                expect_proxy: true,
                ..make_http_listener(http_addr)
            }),
            RequestType::AddHttpsListener(HttpsListenerConfig {
                expect_proxy: true,
                ..make_https_listener(https_addr)
            }),
        ] {
            state
                .dispatch(&request.into())
                .expect("an expect_proxy listener is accepted");
        }
        (state, [tcp_addr, http_addr, https_addr])
    }

    /// A patch of `proxy_protocol_trusted_sources` on each of the three
    /// listener kinds, carrying `sources`.
    fn trusted_sources_patches(
        [tcp_addr, http_addr, https_addr]: [SocketAddress; 3],
        sources: &[&str],
    ) -> [RequestType; 3] {
        let sources = || {
            Some(ProxyProtocolTrustedSources {
                sources: sources.iter().map(|&source| source.to_owned()).collect(),
            })
        };
        [
            RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
                address: tcp_addr,
                proxy_protocol_trusted_sources: sources(),
                ..Default::default()
            }),
            RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                address: http_addr,
                proxy_protocol_trusted_sources: sources(),
                ..Default::default()
            }),
            RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                address: https_addr,
                proxy_protocol_trusted_sources: sources(),
                ..Default::default()
            }),
        ]
    }

    /// The `proxy_protocol_trusted_sources` the state holds for the three
    /// listeners (TCP, HTTP, HTTPS).
    fn trusted_sources_of(
        state: &ConfigState,
        [tcp_addr, http_addr, https_addr]: [SocketAddress; 3],
    ) -> [Vec<String>; 3] {
        [
            state.tcp_listeners[&ListenerKey::from(tcp_addr)]
                .proxy_protocol_trusted_sources
                .to_owned(),
            state.http_listeners[&ListenerKey::from(http_addr)]
                .proxy_protocol_trusted_sources
                .to_owned(),
            state.https_listeners[&ListenerKey::from(https_addr)]
                .proxy_protocol_trusted_sources
                .to_owned(),
        ]
    }

    /// A `proxy_protocol_trusted_sources` patch is recorded on TCP, HTTP and
    /// HTTPS listeners, a patch without the field keeps the list, an empty
    /// list clears it, and the list survives `generate_requests` (the replay
    /// a new worker receives on upgrade or restart) and the JSON of a saved
    /// state. A worker restarted without it would accept a PROXY protocol
    /// header from any peer again.
    ///
    /// TO SEE THIS RED: drop the `proxy_protocol_trusted_sources` write of
    /// `ConfigState::update_tcp_listener`. The patched TCP listener then
    /// holds an empty list.
    #[test]
    fn update_listener_trusted_sources_are_recorded_and_survive_replay() {
        let (mut state, addresses) = state_with_expect_proxy_listeners();
        let [tcp_addr, _, _] = addresses;
        assert_eq!(
            trusted_sources_of(&state, addresses),
            [const { Vec::<String>::new() }; 3],
            "a listener added without the key trusts any peer"
        );

        for request in trusted_sources_patches(addresses, &["192.0.2.7", "10.0.0.0/8"]) {
            state
                .dispatch(&request.into())
                .expect("a proxy_protocol_trusted_sources patch is accepted");
        }
        // A patch without the field preserves the list just patched in.
        state
            .dispatch(
                &RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
                    address: tcp_addr,
                    front_timeout: Some(5),
                    ..Default::default()
                })
                .into(),
            )
            .expect("a patch of another field is accepted");

        let listed = ["192.0.2.7".to_owned(), "10.0.0.0/8".to_owned()].to_vec();
        let check = |state: &ConfigState, origin: &str| {
            assert_eq!(
                trusted_sources_of(state, addresses),
                [listed.to_owned(), listed.to_owned(), listed.to_owned()],
                "{origin}"
            );
        };
        check(&state, "patched state");

        let mut replayed = ConfigState::new();
        for request in state.generate_requests() {
            replayed
                .dispatch(&request)
                .expect("could not replay generated request");
        }
        check(&replayed, "replayed state");

        let json = serde_json::to_string(&state.generate_requests()).expect("serializes");
        let saved: Vec<Request> = serde_json::from_str(&json).expect("deserializes");
        let mut loaded = ConfigState::new();
        for request in saved {
            loaded
                .dispatch(&request)
                .expect("could not load a saved request");
        }
        check(&loaded, "loaded state");

        // An empty list is a value, not an absent field: it clears the key.
        for request in trusted_sources_patches(addresses, &[]) {
            state
                .dispatch(&request.into())
                .expect("an empty proxy_protocol_trusted_sources patch is accepted");
        }
        assert_eq!(
            trusted_sources_of(&state, addresses),
            [const { Vec::<String>::new() }; 3],
            "an empty list in a patch lets any peer send the header again"
        );
    }

    /// The main process refuses the list every worker would refuse, when a
    /// listener is added and when it is patched, and a refused request leaves
    /// the state as it was. Recorded, such a list would be replayed to every
    /// new worker, which would refuse the listener.
    ///
    /// TO SEE THIS RED: make `validate_proxy_protocol_trusted_sources` skip
    /// `TrustedSources::parse`. The listener is then stored with
    /// `10.1.2.3/8`.
    #[test]
    fn a_trusted_sources_list_that_does_not_parse_is_refused() {
        let is_refused = |result: Result<(), StateError>, case: &str| {
            assert!(
                matches!(
                    result,
                    Err(StateError::InvalidValue {
                        field: "proxy_protocol_trusted_sources",
                        ..
                    })
                ),
                "{case}: {result:?}"
            );
        };
        let too_many: Vec<String> = (0..=crate::trusted_sources::MAX_TRUSTED_SOURCES)
            .map(|n| format!("10.{}.{}.0/24", n / 256, n % 256))
            .collect();

        // Added.
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 9100);
        for (sources, case) in [
            (vec!["10.1.2.3/8".to_owned()], "host bits set"),
            (
                vec!["192.0.2.7".to_owned(), "proxy.example".to_owned()],
                "a name",
            ),
            (too_many.to_owned(), "too many entries"),
        ] {
            let mut state = ConfigState::new();
            is_refused(
                state.dispatch(
                    &RequestType::AddTcpListener(TcpListenerConfig {
                        expect_proxy: true,
                        proxy_protocol_trusted_sources: sources.to_owned(),
                        ..make_tcp_listener(addr)
                    })
                    .into(),
                ),
                &format!("added TCP listener, {case}"),
            );
            is_refused(
                state.dispatch(
                    &RequestType::AddHttpListener(HttpListenerConfig {
                        expect_proxy: true,
                        proxy_protocol_trusted_sources: sources.to_owned(),
                        ..make_http_listener(addr)
                    })
                    .into(),
                ),
                &format!("added HTTP listener, {case}"),
            );
            is_refused(
                state.dispatch(
                    &RequestType::AddHttpsListener(HttpsListenerConfig {
                        expect_proxy: true,
                        proxy_protocol_trusted_sources: sources,
                        ..make_https_listener(addr)
                    })
                    .into(),
                ),
                &format!("added HTTPS listener, {case}"),
            );
            assert!(
                state.tcp_listeners.is_empty()
                    && state.http_listeners.is_empty()
                    && state.https_listeners.is_empty(),
                "{case}: a refused listener must not be stored"
            );
        }

        // Patched.
        let (mut state, addresses) = state_with_expect_proxy_listeners();
        for request in trusted_sources_patches(addresses, &["192.0.2.7"]) {
            state.dispatch(&request.into()).expect("a valid list");
        }
        let before = trusted_sources_of(&state, addresses);
        for request in trusted_sources_patches(addresses, &["192.0.2.7", "10.1.2.3/8"]) {
            is_refused(state.dispatch(&request.into()), "patched listener");
        }
        assert_eq!(
            trusted_sources_of(&state, addresses),
            before,
            "a refused patch must leave the list as it was"
        );
    }

    /// A list that names a source exists only on a listener with
    /// `expect_proxy`: the state refuses to add one without it, to patch one
    /// in without it, and to turn `expect_proxy` off under it. A worker
    /// enforces a non-empty list on every accepted connection whatever
    /// `expect_proxy` says, so a list left behind would silently turn the
    /// listener into a source filter. Both fields in one patch are judged
    /// together, as the listener would hold them.
    ///
    /// TO SEE THIS RED: drop the `!parsed.is_empty() && !expect_proxy` check
    /// of `validate_proxy_protocol_trusted_sources`. Every refusal below is
    /// then accepted.
    #[test]
    fn a_trusted_sources_list_requires_expect_proxy_on_the_listener() {
        let is_refused = |result: Result<(), StateError>, case: &str| {
            assert!(
                matches!(
                    result,
                    Err(StateError::InvalidValue {
                        field: "proxy_protocol_trusted_sources",
                        ..
                    })
                ),
                "{case}: {result:?}"
            );
        };
        let listed = || vec!["192.0.2.7".to_owned()];
        let wrapped = || Some(ProxyProtocolTrustedSources { sources: listed() });
        let cleared = || Some(ProxyProtocolTrustedSources { sources: vec![] });

        // Added without expect_proxy.
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 9100);
        let mut state = ConfigState::new();
        is_refused(
            state.dispatch(
                &RequestType::AddTcpListener(TcpListenerConfig {
                    proxy_protocol_trusted_sources: listed(),
                    ..make_tcp_listener(addr)
                })
                .into(),
            ),
            "added TCP listener",
        );
        is_refused(
            state.dispatch(
                &RequestType::AddHttpListener(HttpListenerConfig {
                    proxy_protocol_trusted_sources: listed(),
                    ..make_http_listener(addr)
                })
                .into(),
            ),
            "added HTTP listener",
        );
        is_refused(
            state.dispatch(
                &RequestType::AddHttpsListener(HttpsListenerConfig {
                    proxy_protocol_trusted_sources: listed(),
                    ..make_https_listener(addr)
                })
                .into(),
            ),
            "added HTTPS listener",
        );

        // Patched in on a listener without expect_proxy: refused alone,
        // accepted with expect_proxy in the same patch.
        let tcp_addr = SocketAddress::new_v4(0, 0, 0, 0, 9000);
        let http_addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let https_addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let addresses = [tcp_addr, http_addr, https_addr];
        for request in [
            RequestType::AddTcpListener(make_tcp_listener(tcp_addr)),
            RequestType::AddHttpListener(make_http_listener(http_addr)),
            RequestType::AddHttpsListener(make_https_listener(https_addr)),
        ] {
            state.dispatch(&request.into()).expect("a plain listener");
        }
        for request in trusted_sources_patches(addresses, &["192.0.2.7"]) {
            is_refused(
                state.dispatch(&request.into()),
                "list patched in without expect_proxy",
            );
        }
        assert_eq!(
            trusted_sources_of(&state, addresses),
            [const { Vec::<String>::new() }; 3],
            "a refused patch must not record its list"
        );
        let both = |expect_proxy: bool, sources: Option<ProxyProtocolTrustedSources>| {
            [
                RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
                    address: tcp_addr,
                    expect_proxy: Some(expect_proxy),
                    proxy_protocol_trusted_sources: sources.to_owned(),
                    ..Default::default()
                }),
                RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                    address: http_addr,
                    expect_proxy: Some(expect_proxy),
                    proxy_protocol_trusted_sources: sources.to_owned(),
                    ..Default::default()
                }),
                RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                    address: https_addr,
                    expect_proxy: Some(expect_proxy),
                    proxy_protocol_trusted_sources: sources,
                    ..Default::default()
                }),
            ]
        };
        for request in both(true, wrapped()) {
            state
                .dispatch(&request.into())
                .expect("expect_proxy and the list in one patch are accepted");
        }
        assert_eq!(
            trusted_sources_of(&state, addresses),
            [listed(), listed(), listed()]
        );

        // expect_proxy turned off under the list: refused alone, and the
        // listener keeps both; accepted with an empty list in the same patch.
        for request in both(false, None) {
            is_refused(
                state.dispatch(&request.into()),
                "expect_proxy turned off under a list",
            );
        }
        assert!(
            state.tcp_listeners[&ListenerKey::from(tcp_addr)].expect_proxy
                && state.http_listeners[&ListenerKey::from(http_addr)].expect_proxy
                && state.https_listeners[&ListenerKey::from(https_addr)].expect_proxy,
            "a refused patch must leave expect_proxy as it was"
        );
        assert_eq!(
            trusted_sources_of(&state, addresses),
            [listed(), listed(), listed()]
        );
        for request in both(false, cleared()) {
            state
                .dispatch(&request.into())
                .expect("expect_proxy off with the list cleared is accepted");
        }
        assert!(
            !state.tcp_listeners[&ListenerKey::from(tcp_addr)].expect_proxy
                && !state.http_listeners[&ListenerKey::from(http_addr)].expect_proxy
                && !state.https_listeners[&ListenerKey::from(https_addr)].expect_proxy
        );
        assert_eq!(
            trusted_sources_of(&state, addresses),
            [const { Vec::<String>::new() }; 3]
        );
    }

    // ── update_tcp_listener ────────────────────────────────────────────────────

    /// Happy path for TCP listener patch.
    #[test]
    fn update_tcp_listener_happy_path() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 9000);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddTcpListener(make_tcp_listener(addr)).into())
            .unwrap();

        let patch = UpdateTcpListenerConfig {
            address: addr,
            front_timeout: Some(5),
            ..Default::default()
        };
        state
            .dispatch(&RequestType::UpdateTcpListener(patch).into())
            .expect("TCP update must succeed");

        let listener = state.tcp_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.front_timeout, 5);
        assert_eq!(listener.back_timeout, 30); // untouched
    }

    /// TCP listener: NotFound when address is unknown.
    #[test]
    fn update_tcp_listener_not_found() {
        let mut state = ConfigState::new();
        let patch = UpdateTcpListenerConfig {
            address: SocketAddress::new_v4(9, 9, 9, 9, 9999),
            front_timeout: Some(5),
            ..Default::default()
        };
        let err = state
            .dispatch(&RequestType::UpdateTcpListener(patch).into())
            .unwrap_err();
        assert!(
            matches!(
                err,
                StateError::NotFound {
                    kind: ObjectKind::TcpListener,
                    ..
                }
            ),
            "expected NotFound, got: {err}"
        );
    }

    // ── rejected listener patches are all-or-nothing (sozu#1703) ───────────────

    /// The state a rejected request must leave intact: everything but
    /// `request_counts`, which `ConfigState::dispatch` bumps before it runs
    /// the verb, accepted or not.
    fn without_request_counts(state: &ConfigState) -> ConfigState {
        ConfigState {
            request_counts: BTreeMap::new(),
            ..state.clone()
        }
    }

    /// A rejected `UpdateHttpListener` leaves the main state exactly as it was.
    /// Each patch carries fields that validate and are applied early, then one
    /// invalid field: the old code wrote the early fields, validated the late
    /// one, and returned the error with the early writes kept, so
    /// `listener list`, `SaveState` and upgrade replay showed a patch that was
    /// refused.
    ///
    /// To SEE THIS RED: in `ConfigState::update_http_listener`, move the
    /// `validate_sozu_id_header` / `validate_forwarded_headers` calls back
    /// into the field writes they guard.
    #[test]
    fn update_http_listener_rejected_patch_leaves_the_state_unchanged() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpListener(make_http_listener(addr)).into())
            .unwrap();

        let valid_prefix = UpdateHttpListenerConfig {
            address: addr,
            front_timeout: Some(99),
            sticky_name: Some("PATCHED".to_owned()),
            elide_x_real_ip: Some(true),
            http_answers: Some(CustomHttpAnswers {
                answer_404: Some("HTTP/1.1 404 Not Found\r\n\r\n".to_owned()),
                ..Default::default()
            }),
            h2_max_rst_stream_per_window: Some(7),
            ..Default::default()
        };
        let rejected = [
            (
                "sozu_id_header",
                UpdateHttpListenerConfig {
                    sozu_id_header: Some("bad header".to_owned()),
                    ..valid_prefix.clone()
                },
            ),
            (
                "forwarded_headers",
                UpdateHttpListenerConfig {
                    forwarded_headers: Some(i32::MAX),
                    ..valid_prefix.clone()
                },
            ),
        ];
        for (field, patch) in rejected {
            let before = without_request_counts(&state);
            let err = state
                .dispatch(&RequestType::UpdateHttpListener(patch).into())
                .unwrap_err();
            assert!(
                matches!(err, StateError::InvalidValue { field: f, .. } if f == field),
                "expected InvalidValue on {field}, got: {err}"
            );
            assert!(
                without_request_counts(&state) == before,
                "a patch rejected on {field} must leave the main state unchanged"
            );
        }

        // The same prefix alone is accepted: the rejections above come from
        // the invalid field, not from the prefix.
        state
            .dispatch(&RequestType::UpdateHttpListener(valid_prefix).into())
            .expect("the valid prefix alone must apply");
        let listener = state.http_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.front_timeout, 99);
        assert_eq!(listener.sticky_name, "PATCHED");
    }

    /// The HTTPS counterpart, with the two HTTPS-only late failures: an unknown
    /// ALPN value (validated mid-way through the old write sequence) and an
    /// `hsts` block without `enabled`, which every worker refuses
    /// (`ListenerError::HstsEnabledRequired`) but the main state used to
    /// accept, so the main process and its workers disagreed on the verdict.
    ///
    /// To SEE THIS RED: in `ConfigState::update_https_listener`, move the
    /// field validators back into the field writes they guard, or drop the
    /// `hsts` check.
    #[test]
    fn update_https_listener_rejected_patch_leaves_the_state_unchanged() {
        use crate::proto::command::AlpnProtocols;

        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpsListener(make_https_listener(addr)).into())
            .unwrap();

        let valid_prefix = UpdateHttpsListenerConfig {
            address: addr,
            front_timeout: Some(99),
            sticky_name: Some("PATCHED".to_owned()),
            send_x_real_ip: Some(true),
            http_answers: Some(CustomHttpAnswers {
                answer_404: Some("HTTP/1.1 404 Not Found\r\n\r\n".to_owned()),
                ..Default::default()
            }),
            strict_sni_binding: Some(false),
            h2_max_rst_stream_per_window: Some(7),
            ..Default::default()
        };
        let rejected = [
            (
                "alpn_protocols",
                UpdateHttpsListenerConfig {
                    alpn_protocols: Some(AlpnProtocols {
                        values: vec!["h3".to_owned()],
                    }),
                    ..valid_prefix.clone()
                },
            ),
            (
                "sozu_id_header",
                UpdateHttpsListenerConfig {
                    sozu_id_header: Some(String::new()),
                    ..valid_prefix.clone()
                },
            ),
            (
                "forwarded_headers",
                UpdateHttpsListenerConfig {
                    forwarded_headers: Some(-1),
                    ..valid_prefix.clone()
                },
            ),
            (
                "hsts",
                UpdateHttpsListenerConfig {
                    hsts: Some(HstsConfig {
                        enabled: None,
                        max_age: Some(60),
                        ..Default::default()
                    }),
                    ..valid_prefix.clone()
                },
            ),
        ];
        for (field, patch) in rejected {
            let before = without_request_counts(&state);
            let err = state
                .dispatch(&RequestType::UpdateHttpsListener(patch).into())
                .unwrap_err();
            assert!(
                matches!(err, StateError::InvalidValue { field: f, .. } if f == field),
                "expected InvalidValue on {field}, got: {err}"
            );
            assert!(
                without_request_counts(&state) == before,
                "a patch rejected on {field} must leave the main state unchanged"
            );
        }

        state
            .dispatch(&RequestType::UpdateHttpsListener(valid_prefix).into())
            .expect("the valid prefix alone must apply");
        let listener = state.https_listeners.get(&ListenerKey::from(addr)).unwrap();
        assert_eq!(listener.front_timeout, 99);
        assert_eq!(listener.strict_sni_binding, Some(false));
    }

    /// `update_tcp_listener` validates nothing past the listener lookup, so a
    /// TCP patch can only be refused before its first write. This pins that:
    /// a refused TCP patch leaves the main state unchanged.
    #[test]
    fn update_tcp_listener_rejected_patch_leaves_the_state_unchanged() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 9000);
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddTcpListener(make_tcp_listener(addr)).into())
            .unwrap();

        let before = without_request_counts(&state);
        let err = state
            .dispatch(
                &RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
                    address: SocketAddress::new_v4(0, 0, 0, 0, 9001),
                    front_timeout: Some(5),
                    ..Default::default()
                })
                .into(),
            )
            .unwrap_err();
        assert!(matches!(err, StateError::NotFound { .. }), "got: {err}");
        assert!(
            without_request_counts(&state) == before,
            "a refused TCP patch must change nothing"
        );
    }

    /// `ConfigState::dispatch` MUST treat `SetMetricDetail` as a
    /// runtime-only verb (no persisted state mutation). A future
    /// refactor that drops the variant from the no-op match arm and
    /// falls through to the catch-all would silently re-break the
    /// SetMetricDetail dispatch path with `UndispatchableRequest`.
    #[test]
    fn dispatch_passes_through_set_metric_detail() {
        use crate::proto::command::{MetricDetail, SetMetricDetail};
        let mut state = ConfigState::new();
        let req: Request = RequestType::SetMetricDetail(SetMetricDetail {
            client_id: "test:1".to_owned(),
            detail: Some(MetricDetail::DetailBackend as i32),
            ttl_seconds: Some(60),
            clear: Some(false),
            reason: Some("regression-guard".to_owned()),
            peer_pid: None,
            peer_session_ulid: None,
        })
        .into();
        state
            .dispatch(&req)
            .expect("SetMetricDetail must traverse dispatch without UndispatchableRequest");
    }

    /// `remove_udp_frontend` removes ONLY the frontend the caller named: its
    /// key mirrors `add_udp_frontend`'s, exactly as the TCP pair does.
    ///
    /// [`ConfigState::add_udp_frontend`] stores a full
    /// `UdpFrontend { cluster_id, address, tags }` and admits one frontend per
    /// address across every cluster, so the entries a bucket holds sit at
    /// DIFFERENT addresses — this test asserts that premise first so it cannot
    /// rot. [`ConfigState::remove_udp_frontend`] retains on that same
    /// (cluster, address, tags) identity — the bucket already scopes
    /// `cluster_id` — so a removal drops exactly one entry and leaves every
    /// other frontend in the bucket alone. This is the mirror
    /// `remove_tcp_frontend` has always had for its own (address, sni, alpn)
    /// key, and it is what makes `RemoveUdpFrontend` a true inverse of
    /// `AddUdpFrontend` for `compute_rollback` (`crates/bin/src/command/rollback.rs`,
    /// pinned by `a_udp_frontend_add_inverts_to_its_exact_removal` in
    /// `crates/bin/src/command/requests.rs`).
    ///
    /// The tags are part of the key in BOTH directions, so a remove carrying
    /// no tags does not clear a tagged frontend — the observable semantics
    /// this test also pins. `sozu frontend udp remove --tags` carries them,
    /// mirroring `--sni` / `--alpn` on the TCP remove.
    ///
    /// To SEE THIS RED, one mutation per half:
    ///
    /// - The SIBLING half: widen `matches_removal` in
    ///   [`ConfigState::remove_udp_frontend`] to the whole bucket,
    ///   `|_front: &UdpFrontend| true`. In a build with `debug_assertions` the
    ///   production guard fires first — `remove_udp_frontend drops exactly one
    ///   entry, left: 0, right: 1` — which is the TCP-twin assertion doing its
    ///   job. Strip that `debug_assert_eq!` and its companion too and the
    ///   failure lands on the `surviving == ["team-b"]` assertion instead.
    /// - The TAGLESS half, which the mutation above never reaches: restore the
    ///   pre-fix address-only retain by reducing `matches_removal` to
    ///   `|front: &UdpFrontend| front.address == remove_address`. The tagged
    ///   removal still drops exactly one entry, so the sibling half and both
    ///   production assertions pass; the ONLY failure is the
    ///   `expect_err("a tagless remove must not match a tagged UDP frontend")`
    ///   below. That half is what existing operator scripts hit, so it is
    ///   pinned on its own rather than shadowed by the sibling assertion.
    #[test]
    fn remove_udp_frontend_drops_exactly_the_frontend_its_tags_name() {
        let team_a_address = SocketAddress::new_v4(127, 0, 0, 1, 9100);
        let team_b_address = SocketAddress::new_v4(127, 0, 0, 1, 9101);
        let front = |owner: &str, address| RequestUdpFrontend {
            cluster_id: "udp_cluster".to_string(),
            address,
            tags: BTreeMap::from([("owner".to_string(), owner.to_string())]),
        };
        let mut state = ConfigState::new();

        // The premise: one cluster, two addresses — one frontend per address
        // is what `add_udp_frontend` admits and what the worker's
        // one-cluster-per-listener datapath can represent.
        for (owner, address) in [("team-a", team_a_address), ("team-b", team_b_address)] {
            state
                .dispatch(&RequestType::AddUdpFrontend(front(owner, address)).into())
                .expect("one UDP frontend per address must be admitted");
        }
        assert_eq!(
            state.udp_fronts.get("udp_cluster").map(Vec::len),
            Some(2usize),
            "both tagged UDP frontends must be in the state before the removal"
        );

        state
            .dispatch(&RequestType::RemoveUdpFrontend(front("team-a", team_a_address)).into())
            .expect("removing one of the two must succeed");

        let surviving: Vec<&str> = state
            .udp_fronts
            .get("udp_cluster")
            .map(|fronts| {
                fronts
                    .iter()
                    .filter_map(|f| f.tags.get("owner").map(String::as_str))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            surviving,
            vec!["team-b"],
            "removing one UDP frontend must not evict the rest of its cluster's bucket"
        );

        // The other half of the narrowed key: tags belong to the removal
        // identity in BOTH directions, so a remove carrying none matches
        // nothing at that address instead of clearing the frontend on it.
        let tagless = RequestUdpFrontend {
            cluster_id: "udp_cluster".to_string(),
            address: team_b_address,
            tags: BTreeMap::new(),
        };
        let err = state
            .dispatch(&RequestType::RemoveUdpFrontend(tagless).into())
            .expect_err("a tagless remove must not match a tagged UDP frontend");
        assert!(
            matches!(err, StateError::NoChange),
            "expected NoChange, got: {err}"
        );
        assert_eq!(
            state.udp_fronts.get("udp_cluster").map(Vec::len),
            Some(1usize),
            "the tagless remove must leave the surviving tagged frontend in place"
        );
    }

    fn udp_front(cluster_id: &str, address: SocketAddress, owner: &str) -> RequestUdpFrontend {
        RequestUdpFrontend {
            cluster_id: cluster_id.to_string(),
            address,
            tags: BTreeMap::from([("owner".to_string(), owner.to_string())]),
        }
    }

    /// A UDP listener address is the ENTIRE routing key — no SNI, no `Host`
    /// header, no path — so [`ConfigState::add_udp_frontend`] admits at most
    /// one frontend per address, across every cluster.
    ///
    /// Both shapes refused here were admitted before and neither could be
    /// represented by the worker: `UdpProxy::add_udp_front` (`crates/proto/src/udp.rs`)
    /// overwrites `listener.cluster_id` and the listener's tags, and
    /// `cluster_for_listener: HashMap<Token, ClusterId>` maps one listener
    /// token to exactly one cluster. The second of a same-address pair simply
    /// replaced the first on the datapath.
    ///
    /// - The SAME-CLUSTER half: two frontends at one (cluster, address)
    ///   differing only in their access-log tags. The old dedup compared the
    ///   FULL `UdpFrontend { cluster_id, address, tags }`, so a different tag
    ///   set walked straight past it.
    /// - The CROSS-CLUSTER half: a second cluster claiming the address. The
    ///   old scan never left `front.cluster_id`'s own bucket, so this met no
    ///   check whatsoever.
    ///
    /// To SEE THESE RED (regression proof): restore the pre-fix body of
    /// [`ConfigState::add_udp_frontend`] — open the bucket first with
    /// `let udp_frontends = self.udp_fronts.entry(front.cluster_id.clone()).or_default();`
    /// and replace the listener-wide `find` and both its `Err` returns with
    /// the bucket-local
    /// `if udp_frontends.contains(&udp_frontend) { return Err(StateError::Exists { .. }); }`.
    /// Both `expect_err`s below then fail with
    /// `a second UDP frontend on a taken address must be refused: ()`.
    /// The DIFFERENT-address add and the add → remove → add sequence stay
    /// green under that mutation — they are here to pin that the check refuses
    /// only a genuine collision and leaks no state once the address is freed.
    #[test]
    fn add_udp_frontend_refuses_a_second_frontend_on_a_taken_address() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 5353);
        let other_address = SocketAddress::new_v4(127, 0, 0, 1, 5354);
        let mut state = ConfigState::new();

        state
            .dispatch(&RequestType::AddUdpFrontend(udp_front("dns", address, "team-a")).into())
            .expect("the first claim on an address must be admitted");

        // SAME cluster, same address, different tags.
        state
            .dispatch(&RequestType::AddUdpFrontend(udp_front("dns", address, "team-b")).into())
            .expect_err("a second UDP frontend on a taken address must be refused");

        // DIFFERENT cluster, same address — the case with no check at all
        // before: it landed in another bucket.
        state
            .dispatch(&RequestType::AddUdpFrontend(udp_front("syslog", address, "team-c")).into())
            .expect_err("a second UDP frontend on a taken address must be refused");

        assert_eq!(
            state.count_udp_frontends_raw(),
            1,
            "a refused claim must leave the state holding only the admitted frontend"
        );
        assert!(
            state.udp_fronts.get("syslog").is_none_or(Vec::is_empty),
            "a refused cross-cluster claim must not leave an opened bucket behind"
        );

        // A different address is a different listener: still admitted.
        state
            .dispatch(
                &RequestType::AddUdpFrontend(udp_front("syslog", other_address, "team-c")).into(),
            )
            .expect("a UDP frontend on a free address must still be admitted");

        // add -> remove -> add on the same address: the check must read live
        // state, never a residue of the frontend that has been removed.
        state
            .dispatch(&RequestType::RemoveUdpFrontend(udp_front("dns", address, "team-a")).into())
            .expect("removing the frontend holding the address must succeed");
        state
            .dispatch(&RequestType::AddUdpFrontend(udp_front("syslog", address, "team-c")).into())
            .expect("a freed address must be claimable again, by any cluster");

        assert_eq!(
            state.count_udp_frontends_raw(),
            2,
            "the freed address must now be held by exactly one frontend, beside the other address"
        );
    }

    /// The refusal names the frontend already holding the address, so an
    /// operator can remove it without dumping the whole state.
    ///
    /// `doc/observability.md`'s sensitive-value logging boundary lists cluster
    /// identifiers and access-log tags as protected material in error text, so
    /// the identifiers travel in the variant's typed fields — lossless for a
    /// caller that matches it — while `Display`/`Debug` render the address and
    /// bounded metadata only. That is the same split `StateError::Exists` and
    /// `StateError::InvalidTcpFrontend` already make.
    ///
    /// To SEE THIS RED: make the cross-cluster arm of
    /// [`ConfigState::add_udp_frontend`] answer the generic
    /// `StateError::Exists { kind: ObjectKind::UdpFrontend, id: format!("{udp_frontend:?}") }`
    /// instead of `StateError::UdpFrontendAddressTaken`. The `match` below
    /// fails with `expected UdpFrontendAddressTaken, got StateError(...)`, and
    /// with it the operator's only pointer to the current owner.
    #[test]
    fn a_refused_udp_frontend_names_the_cluster_already_holding_the_address() {
        const OWNER_SECRET: &str = "UDP_ADDRESS_OWNER_SECRET_SENTINEL";

        let address = SocketAddress::new_v4(127, 0, 0, 1, 5353);
        let owner_cluster = format!("{OWNER_SECRET}-dns");
        let owner_tag = format!("{OWNER_SECRET}-team-a");
        let mut state = ConfigState::new();

        state
            .dispatch(
                &RequestType::AddUdpFrontend(udp_front(&owner_cluster, address, &owner_tag)).into(),
            )
            .expect("the first claim on an address must be admitted");

        let error = state
            .dispatch(&RequestType::AddUdpFrontend(udp_front("syslog", address, "team-c")).into())
            .expect_err("a second UDP frontend on a taken address must be refused");

        match &error {
            StateError::UdpFrontendAddressTaken {
                address: refused_address,
                cluster_id,
                current_cluster_id,
                current_tags,
            } => {
                assert_eq!(
                    *refused_address,
                    SocketAddr::from(address),
                    "the refusal must name the contested address"
                );
                assert_eq!(
                    &**cluster_id, "syslog",
                    "the refusal must name the claimant"
                );
                assert_eq!(
                    **current_cluster_id, *owner_cluster,
                    "the refusal must name the cluster already holding the address"
                );
                assert_eq!(
                    current_tags.get("owner"),
                    Some(&owner_tag),
                    "the refusal must carry the current owner's access-log tags"
                );
            }
            other => panic!("expected UdpFrontendAddressTaken, got {other:?}"),
        }

        // The logging projection stays inside the sensitive-value boundary:
        // the address is lossless, the identifiers are metadata only.
        for (label, output) in [
            ("Display", error.to_string()),
            ("Debug", format!("{error:?}")),
        ] {
            assert!(
                output.contains("127.0.0.1:5353"),
                "StateError {label} must name the contested address: {output}"
            );
            assert!(
                !output.contains(OWNER_SECRET),
                "StateError {label} leaked a protected identifier: {output}"
            );
            assert!(
                output.contains(&format!("current_cluster_id_bytes={}", owner_cluster.len())),
                "StateError {label} omitted the bounded owner metadata: {output}"
            );
            assert!(
                output.contains("current_tag_count=1"),
                "StateError {label} omitted the bounded owner tag count: {output}"
            );
        }
    }

    /// A configuration holding one UDP frontend per address is what the new
    /// admission rule accepts, and `SaveState` -> `LoadState` must carry it
    /// through byte-for-byte: every entry the file holds is dispatched again
    /// without a single refusal.
    ///
    /// This drives the real file format — `write_requests_to_file`'s
    /// `\n\0`-separated JSON `WorkerRequest` records, read back through
    /// `parse_several_requests`, the exact pair
    /// `crates/bin/src/command/requests.rs::{save_state, load_state}` uses — rather
    /// than an in-memory `generate_requests` replay.
    ///
    /// To SEE THIS RED: key the listener-wide scan in
    /// [`ConfigState::add_udp_frontend`] on the PORT alone,
    /// `existing.address.port() == address.port()`, the plausible over-broad
    /// reading of "one frontend per listener". The two frontends below share
    /// port 5353 on different IPs, so the over-broad check refuses the second
    /// while the state is being built and the test fails on
    /// `one UDP frontend per address must be admitted: StateError(UDP frontend
    /// address 127.0.0.2:5353 is already claimed by another frontend:
    /// cluster_id_bytes=6 current_cluster_id_bytes=3 current_tag_count=1)` --
    /// before it ever reaches the replay assertion, which is the point: an
    /// address-keyed check must let two listeners share a port.
    #[test]
    fn a_saved_state_holding_one_udp_frontend_per_address_replays_unchanged() {
        use std::io::Read;

        use crate::parser::parse_several_requests;

        let first = SocketAddress::new_v4(127, 0, 0, 1, 5353);
        let second = SocketAddress::new_v4(127, 0, 0, 2, 5353);

        let mut state = ConfigState::new();
        for (cluster_id, address) in [("dns", first), ("syslog", second)] {
            state
                .dispatch(&RequestType::AddUdpListener(make_udp_listener(address, true)).into())
                .expect("could not add udp listener");
            state
                .dispatch(
                    &RequestType::ActivateListener(ActivateListener {
                        interface: None,
                        address,
                        proxy: ListenerType::Udp.into(),
                        from_scm: false,
                    })
                    .into(),
                )
                .expect("could not activate udp listener");
            state
                .dispatch(
                    &RequestType::AddUdpFrontend(udp_front(cluster_id, address, "team-a")).into(),
                )
                .expect("one UDP frontend per address must be admitted");
        }

        let directory = tempfile::tempdir().expect("a temporary directory for the state file");
        let path = directory.path().join("udpaddr-roundtrip.state");
        let mut file = File::create(&path).expect("the state file must be creatable");
        let written = state
            .write_requests_to_file(&mut file)
            .expect("SaveState must serialise the state");
        drop(file);

        let mut saved = Vec::new();
        File::open(&path)
            .expect("the state file must be readable")
            .read_to_end(&mut saved)
            .expect("the state file must be readable");

        let (remainder, requests) =
            parse_several_requests::<WorkerRequest>(&saved).expect("the state file must parse");
        assert!(
            remainder.is_empty(),
            "load_state would report leftover bytes: {} unparsed",
            remainder.len()
        );
        assert_eq!(
            requests.len(),
            written,
            "every record write_requests_to_file emitted must parse back"
        );

        let mut replayed = ConfigState::new();
        for request in &requests {
            replayed
                .dispatch(&request.content)
                .expect("every saved UDP entry must replay into a fresh state");
        }

        let logical = |s: &ConfigState| {
            let mut c = s.clone();
            c.request_counts.clear();
            c
        };
        assert_eq!(
            logical(&state),
            logical(&replayed),
            "a SaveState -> LoadState round trip must reconstruct the UDP configuration"
        );
    }

    // ── listener identity: (address, interface) ─────────────────────────────

    fn with_interface<T>(mut listener: T, set: impl FnOnce(&mut T)) -> T {
        set(&mut listener);
        listener
    }

    /// Two listeners on the same address bound to different interfaces are two
    /// distinct listeners: both are recorded, keyed `address%interface`, next
    /// to the one on the same address with no interface, for every protocol.
    #[test]
    fn listeners_on_one_address_with_different_interfaces_coexist() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8443);
        let mut state = ConfigState::new();
        for interface in [None, Some("lo"), Some("wg0")] {
            let iface = interface.map(str::to_owned);
            state
                .dispatch(
                    &RequestType::AddHttpListener(with_interface(make_http_listener(addr), |l| {
                        l.interface = iface.clone()
                    }))
                    .into(),
                )
                .expect("an HTTP listener on another interface must not collide");
            state
                .dispatch(
                    &RequestType::AddHttpsListener(with_interface(
                        make_https_listener(addr),
                        |l| l.interface = iface.clone(),
                    ))
                    .into(),
                )
                .expect("an HTTPS listener on another interface must not collide");
            state
                .dispatch(
                    &RequestType::AddTcpListener(with_interface(make_tcp_listener(addr), |l| {
                        l.interface = iface.clone()
                    }))
                    .into(),
                )
                .expect("a TCP listener on another interface must not collide");
            state
                .dispatch(
                    &RequestType::AddUdpListener(with_interface(
                        make_udp_listener(addr, false),
                        |l| l.interface = iface.clone(),
                    ))
                    .into(),
                )
                .expect("a UDP listener on another interface must not collide");
        }

        let expected = vec![
            "0.0.0.0:8443".to_owned(),
            "0.0.0.0:8443%lo".to_owned(),
            "0.0.0.0:8443%wg0".to_owned(),
        ];
        let list = state.list_listeners();
        assert_eq!(
            list.http_listeners.keys().cloned().collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            list.https_listeners.keys().cloned().collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            list.tcp_listeners.keys().cloned().collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            list.udp_listeners.keys().cloned().collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            list.http_listeners["0.0.0.0:8443%wg0"].interface.as_deref(),
            Some("wg0")
        );

        // The same (address, interface) twice is still a duplicate.
        assert!(
            state
                .dispatch(
                    &RequestType::AddHttpListener(with_interface(make_http_listener(addr), |l| {
                        l.interface = Some("lo".to_owned())
                    }))
                    .into(),
                )
                .is_err(),
            "the same (address, interface) must still be refused as a duplicate"
        );

        // Activate, deactivate and remove target exactly one listener.
        state
            .dispatch(
                &RequestType::ActivateListener(ActivateListener {
                    address: addr,
                    proxy: ListenerType::Http.into(),
                    from_scm: false,
                    interface: Some("wg0".to_owned()),
                })
                .into(),
            )
            .expect("activating the wg0 listener");
        let list = state.list_listeners();
        assert!(list.http_listeners["0.0.0.0:8443%wg0"].active);
        assert!(!list.http_listeners["0.0.0.0:8443%lo"].active);
        assert!(!list.http_listeners["0.0.0.0:8443"].active);

        state
            .dispatch(
                &RequestType::RemoveListener(RemoveListener {
                    address: addr,
                    proxy: ListenerType::Tcp.into(),
                    interface: Some("lo".to_owned()),
                })
                .into(),
            )
            .expect("removing the lo TCP listener");
        let list = state.list_listeners();
        assert_eq!(
            list.tcp_listeners.keys().cloned().collect::<Vec<_>>(),
            vec!["0.0.0.0:8443".to_owned(), "0.0.0.0:8443%wg0".to_owned()]
        );

        // Removing an interface that was never added is an error, and does not
        // fall back to the listener without an interface.
        assert!(
            state
                .dispatch(
                    &RequestType::RemoveListener(RemoveListener {
                        address: addr,
                        proxy: ListenerType::Tcp.into(),
                        interface: Some("eth9".to_owned()),
                    })
                    .into(),
                )
                .is_err()
        );

        // A SaveState -> LoadState round trip rebuilds every listener with its
        // interface, and the diff between the two states is empty.
        let mut replayed = ConfigState::new();
        for request in state.generate_requests() {
            replayed
                .dispatch(&request)
                .expect("replaying generated requests");
        }
        assert_eq!(replayed.list_listeners(), state.list_listeners());
        assert!(state.diff(&replayed).is_empty());
    }

    /// The diff between two states tells listeners apart by interface: moving a
    /// listener from one interface to another removes one and adds the other,
    /// and the remove request names the interface it removes.
    #[test]
    fn listener_diff_distinguishes_interfaces() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let mut before = ConfigState::new();
        before
            .dispatch(
                &RequestType::AddHttpListener(with_interface(make_http_listener(addr), |l| {
                    l.interface = Some("eth0".to_owned())
                }))
                .into(),
            )
            .unwrap();
        let mut after = ConfigState::new();
        after
            .dispatch(
                &RequestType::AddHttpListener(with_interface(make_http_listener(addr), |l| {
                    l.interface = Some("wg0".to_owned())
                }))
                .into(),
            )
            .unwrap();

        let diff = before.diff(&after);
        let mut removed = Vec::new();
        let mut added = Vec::new();
        for request in &diff {
            match &request.request_type {
                Some(RequestType::RemoveListener(remove)) => removed.push(remove.interface.clone()),
                Some(RequestType::AddHttpListener(add)) => added.push(add.interface.clone()),
                _ => {}
            }
        }
        assert_eq!(removed, vec![Some("eth0".to_owned())]);
        assert_eq!(added, vec![Some("wg0".to_owned())]);
    }

    /// The reload path: adding a listener on an interface next to one that
    /// already routes frontends yields only that listener's add and
    /// activation. The frontends are not sent again — they already sit on the
    /// address — so the worker must give the new listener its sibling's routes
    /// (`HttpProxy::add_listener`, `crates/proto/src/http.rs`).
    #[test]
    fn reload_adding_an_interface_listener_sends_only_that_listener() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let front = RequestHttpFrontend {
            cluster_id: Some("cluster_1".to_owned()),
            hostname: "example.com".to_owned(),
            path: PathRule::prefix("/".to_owned()),
            address: addr,
            ..Default::default()
        };
        let mut before = ConfigState::new();
        for request in [
            RequestType::AddHttpListener(make_http_listener(addr)),
            RequestType::AddHttpFrontend(front),
        ] {
            before.dispatch(&request.into()).unwrap();
        }
        let mut after = before.clone();
        after
            .dispatch(
                &RequestType::AddHttpListener(with_interface(make_http_listener(addr), |l| {
                    l.interface = Some("wg0".to_owned())
                }))
                .into(),
            )
            .unwrap();

        let diff = before.diff(&after);
        assert_eq!(diff.len(), 1, "{diff:?}");
        assert!(matches!(
            &diff[0].request_type,
            Some(RequestType::AddHttpListener(listener))
                if listener.interface.as_deref() == Some("wg0")
        ));
    }

    /// An update patch names its listener by address only (the interface is
    /// not patchable). With two listeners on that address it cannot tell them
    /// apart, so it is refused rather than applied to an arbitrary one.
    #[test]
    fn update_listener_is_refused_when_the_address_is_ambiguous() {
        let addr = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let mut state = ConfigState::new();
        state
            .dispatch(
                &RequestType::AddHttpListener(with_interface(make_http_listener(addr), |l| {
                    l.interface = Some("wg0".to_owned())
                }))
                .into(),
            )
            .unwrap();

        // One listener on the address: the patch applies to it, interface or not.
        state
            .dispatch(
                &RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                    address: addr,
                    front_timeout: Some(15),
                    ..Default::default()
                })
                .into(),
            )
            .expect("an unambiguous patch applies to the interface-bound listener");
        assert_eq!(
            state.list_listeners().http_listeners["0.0.0.0:8080%wg0"].front_timeout,
            15
        );

        state
            .dispatch(&RequestType::AddHttpListener(make_http_listener(addr)).into())
            .unwrap();
        let before = state.list_listeners();
        let error = state
            .dispatch(
                &RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                    address: addr,
                    front_timeout: Some(20),
                    ..Default::default()
                })
                .into(),
            )
            .expect_err("a patch matching two listeners must be refused");
        assert!(
            matches!(error, StateError::AmbiguousListenerAddress { count: 2, .. }),
            "{error}"
        );
        assert_eq!(
            before,
            state.list_listeners(),
            "a refused patch must leave the listeners untouched"
        );
    }

    /// sozu-proxy/sozu#1253: header predicates are part of a frontend's
    /// state key. A canary that differs from its base only by a predicate
    /// is stored beside it, a respelling of the same conjunction (other
    /// order, other name case) is the same key, removing the canary leaves
    /// the base, and a frontend without predicates keeps its historical key.
    #[test]
    fn header_predicates_are_part_of_the_frontend_state_key() {
        use crate::proto::command::{HeaderMatchKind, HeaderPredicate};

        let predicate = |name: &str, kind: HeaderMatchKind, value: Option<&str>| HeaderPredicate {
            name: name.to_owned(),
            kind: kind as i32,
            value: value.map(str::to_owned),
        };
        let base = RequestHttpFrontend {
            cluster_id: Some("stable".to_owned()),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
            hostname: "api.example.com".to_owned(),
            path: PathRule::prefix("/".to_owned()),
            ..Default::default()
        };
        let canary = RequestHttpFrontend {
            cluster_id: Some("canary".to_owned()),
            header_predicates: vec![
                predicate("X-Canary", HeaderMatchKind::Exact, Some("always")),
                predicate("X-Beta", HeaderMatchKind::Present, None),
            ],
            ..base.clone()
        };
        let canary_respelled = RequestHttpFrontend {
            header_predicates: vec![
                predicate("x-beta", HeaderMatchKind::Present, None),
                predicate("x-canary", HeaderMatchKind::Exact, Some("always")),
            ],
            ..canary.clone()
        };

        assert_eq!(
            base.to_string(),
            "127.0.0.1:8080;api.example.com;P/",
            "a frontend without predicates keeps its historical key"
        );
        assert_eq!(canary.to_string(), canary_respelled.to_string());

        // The worker deduplicates repeated predicates, so a repeated
        // predicate (even under another name case) shares the single key.
        let single = RequestHttpFrontend {
            header_predicates: vec![predicate("X-Beta", HeaderMatchKind::Present, None)],
            ..base.clone()
        };
        let repeated = RequestHttpFrontend {
            header_predicates: vec![
                predicate("X-Beta", HeaderMatchKind::Present, None),
                predicate("x-beta", HeaderMatchKind::Present, None),
            ],
            ..base.clone()
        };
        assert_eq!(single.to_string(), repeated.to_string());

        let mut state = ConfigState::default();
        state.add_http_frontend(&base).expect("base");
        state
            .add_http_frontend(&canary)
            .expect("a canary must coexist with its base");
        assert!(matches!(
            state.add_http_frontend(&canary_respelled),
            Err(StateError::Exists { .. })
        ));
        assert_eq!(state.http_fronts.len(), 2);

        // A replay of the saved orders rebuilds the same state, predicates
        // included.
        let mut replayed = ConfigState::default();
        for request in state.generate_requests() {
            replayed.dispatch(&request).expect("replay must succeed");
        }
        assert_eq!(replayed.http_fronts, state.http_fronts);

        // The replay (and any worker bound to it) sees the predicated
        // frontend on its dedicated verb only, so an older worker refuses it
        // instead of dropping the guard; the base keeps the historical one.
        let replay_types: Vec<_> = state
            .generate_requests()
            .into_iter()
            .filter_map(|request| request.request_type)
            .collect();
        assert!(replay_types.contains(&RequestType::AddHttpFrontend(base.clone())));
        assert!(
            replay_types.contains(&RequestType::AddHttpFrontendWithHeaderPredicates(
                canary.clone()
            ))
        );
        assert!(!replay_types.contains(&RequestType::AddHttpFrontend(canary.clone())));

        // Rolling back a predicated addition removes that route only, on the
        // matching verb, in either spelling of the add.
        for add in [
            RequestType::AddHttpFrontend(canary.clone()),
            RequestType::AddHttpFrontendWithHeaderPredicates(canary.clone()),
        ] {
            assert_eq!(
                rollback_request(&add).and_then(|request| request.request_type),
                Some(RequestType::RemoveHttpFrontendWithHeaderPredicates(
                    canary.clone()
                ))
            );
        }
        assert_eq!(
            rollback_request(&RequestType::AddHttpFrontend(base.clone()))
                .and_then(|request| request.request_type),
            Some(RequestType::RemoveHttpFrontend(base.clone()))
        );

        state
            .remove_http_frontend(&canary_respelled)
            .expect("a respelled removal must find the canary");
        assert_eq!(
            state
                .http_fronts
                .values()
                .map(|front| front.cluster_id.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("stable")],
            "removing the canary must leave its base"
        );
    }

    /// A `redirect = answer` frontend (sozu-proxy/sozu#1962) is refused
    /// before any change when its policy and status disagree, travels on its
    /// own verb through a replay and a save/load, survives the upgrade
    /// serialization, and a change of status alone is a diff that converges.
    #[test]
    fn an_answer_frontend_is_validated_replayed_and_diffed_by_its_status() {
        let answer = |status: u32| RequestHttpFrontend {
            cluster_id: Some("route".to_owned()),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
            hostname: "api.example.com".to_owned(),
            path: PathRule::prefix("/broken".to_owned()),
            redirect: Some(RedirectPolicy::Answer as i32),
            answer_status: Some(status),
            ..Default::default()
        };

        let mut state = ConfigState::default();
        state
            .dispatch(&RequestType::AddHttpFrontend(answer(500)).into())
            .expect("an answer frontend must be stored, whichever verb carried it");

        let before = state.http_fronts.clone();
        for (label, bad) in [
            (
                "policy without status",
                RequestHttpFrontend {
                    path: PathRule::prefix("/a".to_owned()),
                    answer_status: None,
                    ..answer(500)
                },
            ),
            (
                "unsupported status",
                RequestHttpFrontend {
                    path: PathRule::prefix("/b".to_owned()),
                    ..answer(502)
                },
            ),
            (
                "status without policy",
                RequestHttpFrontend {
                    path: PathRule::prefix("/c".to_owned()),
                    redirect: None,
                    ..answer(500)
                },
            ),
        ] {
            assert!(
                matches!(
                    state.dispatch(&RequestType::add_http_frontend(bad).into()),
                    Err(StateError::InvalidValue {
                        field: "answer_status",
                        ..
                    })
                ),
                "{label} must be refused"
            );
            assert_eq!(
                state.http_fronts, before,
                "{label}: a refusal must not mutate"
            );
        }

        // Replay, through the JSON a saved state holds: the frontend comes
        // back on its own verb, status included.
        let saved = state.generate_requests();
        assert!(
            saved.iter().any(|request| request.request_type
                == Some(RequestType::AddHttpFrontendWithAnswer(answer(500)))),
            "the replay must carry the answer frontend on its own verb"
        );
        let mut loaded = ConfigState::default();
        for request in &saved {
            let json = serde_json::to_string(request).expect("a request serializes");
            let request: Request = serde_json::from_str(&json).expect("a request deserializes");
            loaded.dispatch(&request).expect("the replay must succeed");
        }
        assert_eq!(loaded.http_fronts, state.http_fronts);

        // The upgrade payload keeps the status.
        let upgraded: ConfigState =
            serde_json::from_value(serde_json::to_value(&state).expect("the state serializes"))
                .expect("the state deserializes");
        assert_eq!(upgraded.http_fronts, state.http_fronts);

        // A change of status alone is a diff: the old route goes, the new one
        // comes on the answer verb, and applying it converges.
        let mut target = ConfigState::default();
        target
            .dispatch(&RequestType::add_http_frontend(answer(503)).into())
            .expect("the target answer frontend must be stored");
        let diff: Vec<_> = state
            .diff(&target)
            .into_iter()
            .filter_map(|request| request.request_type)
            .collect();
        assert_eq!(
            diff,
            vec![
                RequestType::RemoveHttpFrontend(answer(500)),
                RequestType::AddHttpFrontendWithAnswer(answer(503)),
            ]
        );
        for request in diff {
            state
                .dispatch(&request.into())
                .expect("the diff must apply");
        }
        assert_eq!(state.http_fronts, target.http_fronts);
    }

    /// `front` with `priority`, on the verb that calls for.
    fn add_with_priority(
        https: bool,
        front: &RequestHttpFrontend,
        priority: Option<i32>,
    ) -> RequestType {
        let front = RequestHttpFrontend {
            priority,
            ..front.to_owned()
        };
        if https {
            RequestType::add_https_frontend(front)
        } else {
            RequestType::add_http_frontend(front)
        }
    }

    /// The priorities of the frontends of `state`, on either protocol, by
    /// route key.
    fn stored_priorities(state: &ConfigState) -> Vec<(String, Option<i32>)> {
        state
            .http_fronts
            .iter()
            .chain(&state.https_fronts)
            .map(|(key, front)| (key.to_owned(), front.priority))
            .collect()
    }

    /// The route key holds no priority: a frontend that differs from a stored
    /// one by its priority alone is refused as a duplicate, and a removal finds
    /// the stored one whatever priority it names (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: append the priority to the route key in the `Display` of
    /// `RequestHttpFrontend` (`crates/command/src/request.rs`). Or take one of
    /// the two priority verbs out of its arm of `ConfigState::dispatch`.
    #[test]
    fn a_priority_is_not_part_of_the_route_key() {
        for https in [false, true] {
            let front = regex_test_front(https, "a.test", PathRule::prefix("/admin"));
            for (first, second) in [
                (None, Some(10)),
                (Some(10), None),
                (Some(10), Some(10)),
                (Some(10), Some(-5)),
            ] {
                let mut state = state_with_cluster();
                dispatch_ok(&mut state, add_with_priority(https, &front, first));
                let before = stored_priorities(&state);
                assert_eq!(before, [(front.to_string(), first)]);

                assert!(
                    matches!(
                        state.dispatch(&add_with_priority(https, &front, second).into()),
                        Err(StateError::Exists { .. })
                    ),
                    "{second:?} after {first:?} names the same route"
                );
                assert_eq!(
                    stored_priorities(&state),
                    before,
                    "a refused add changes nothing"
                );

                let other = RequestHttpFrontend {
                    priority: second,
                    ..front.to_owned()
                };
                dispatch_ok(&mut state, remove_front(https, &other));
                assert_eq!(stored_priorities(&state), []);
            }
        }
    }

    /// A priority is part of a saved state, of what a worker starts from and of
    /// what `sozu upgrade` hands over, on the verb that an older worker cannot
    /// decode (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: in `RequestHttpFrontend::from`
    /// (`crates/command/src/response.rs`), give `priority: None`. Or put
    /// `#[serde(skip)]` on `HttpFrontend::priority`.
    #[test]
    fn a_priority_survives_the_replay_and_the_saved_state() {
        for https in [false, true] {
            let admin = regex_test_front(https, "a.test", PathRule::prefix("/admin"));
            let any = regex_test_front(https, "a.test", PathRule::regex("/.*"));
            let last = regex_test_front(https, "a.test", PathRule::prefix("/"));
            let adds = [(&admin, Some(10)), (&any, None), (&last, Some(-5))]
                .map(|(front, priority)| add_with_priority(https, front, priority));
            let mut state = state_with_cluster();
            for add in &adds {
                dispatch_ok(&mut state, add.to_owned());
            }

            let is_frontend = |request: &RequestType| {
                matches!(
                    request,
                    RequestType::AddHttpFrontend(_)
                        | RequestType::AddHttpsFrontend(_)
                        | RequestType::AddHttpFrontendWithPriority(_)
                        | RequestType::AddHttpsFrontendWithPriority(_)
                )
            };
            let started_from: Vec<RequestType> = state
                .produce_initial_state()
                .requests
                .into_iter()
                .filter_map(|request| request.content.request_type)
                .filter(is_frontend)
                .collect();
            assert_eq!(started_from, adds, "each on its verb, as they arrived");

            let mut loaded = ConfigState::new();
            for request in state.generate_requests() {
                let json = serde_json::to_string(&request).expect("serialize the request");
                let request: Request =
                    serde_json::from_str(&json).expect("deserialize the request");
                loaded.dispatch(&request).expect("the state takes it");
            }
            assert_eq!(configuration(&loaded), configuration(&state));

            let json = serde_json::to_string(&state).expect("serialize the state");
            let handed_over: ConfigState =
                serde_json::from_str(&json).expect("deserialize the state");
            assert_eq!(handed_over, state);
            assert_eq!(stored_priorities(&handed_over), stored_priorities(&state));
        }
    }

    /// A frontend without a priority is serialized as it was before the field
    /// existed, and a state written then reads as one without a priority
    /// (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: delete the `skip_serializing_if` of
    /// `HttpFrontend::priority` (`crates/command/src/response.rs`).
    #[test]
    fn a_frontend_without_a_priority_is_serialized_as_before() {
        let front = regex_test_front(false, "a.test", PathRule::prefix("/"));
        for (given, written) in [(None, None), (Some(0), None), (Some(-5), Some(-5))] {
            let stored = RequestHttpFrontend {
                priority: given,
                ..front.to_owned()
            }
            .to_frontend()
            .expect("the frontend converts");
            let json = serde_json::to_value(&stored).expect("serialize the frontend");
            assert_eq!(
                json.get("priority").and_then(serde_json::Value::as_i64),
                written.map(i64::from),
                "{given:?}"
            );
            assert_eq!(json.get("priority").is_some(), written.is_some());
            let read: HttpFrontend =
                serde_json::from_value(json).expect("deserialize the frontend");
            assert_eq!(read, stored);
        }
    }

    /// Two states that differ by one priority have different hashes and a
    /// difference that converges: the frontend is removed, then added with its
    /// new priority. An explicit 0 is no difference (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: in `RequestHttpFrontend::to_frontend`
    /// (`crates/command/src/request.rs`), store `None`, or `self.priority` as it
    /// is.
    #[test]
    fn a_change_of_priority_alone_is_a_difference_that_converges() {
        for https in [false, true] {
            let front = regex_test_front(https, "a.test", PathRule::prefix("/admin"));
            let with = |priority: Option<i32>| {
                let mut state = state_with_cluster();
                dispatch_ok(&mut state, add_with_priority(https, &front, priority));
                state
            };
            for (from, to) in [(None, Some(10)), (Some(10), None), (Some(10), Some(-5))] {
                let mut state = with(from);
                let target = with(to);
                assert_ne!(state.hash_state(), target.hash_state(), "{from:?} {to:?}");

                let diff: Vec<RequestType> = state
                    .diff(&target)
                    .into_iter()
                    .filter_map(|request| request.request_type)
                    .collect();
                let stored = RequestHttpFrontend {
                    priority: from,
                    ..front.to_owned()
                };
                assert_eq!(
                    diff,
                    [
                        remove_front(https, &stored),
                        add_with_priority(https, &front, to)
                    ]
                );
                for request in diff {
                    dispatch_ok(&mut state, request);
                }
                assert_eq!(state.http_fronts, target.http_fronts);
                assert_eq!(state.https_fronts, target.https_fronts);
                assert_eq!(state.hash_state(), target.hash_state());
            }

            assert_eq!(with(None).diff(&with(Some(0))), []);
            assert_eq!(with(None).hash_state(), with(Some(0)).hash_state());
        }
    }

    /// An addition with a priority is undone by the removal of its route, on the
    /// verb every worker reads, and both name one object, so that the reverts of
    /// the orders on that route are stacked (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: take one of the two priority verbs out of its arm of
    /// [`rollback_request`] or of [`rollback_key`].
    #[test]
    fn the_inverse_of_an_add_with_a_priority_removes_its_route() {
        for https in [false, true] {
            let front = regex_test_front(https, "a.test", PathRule::prefix("/admin"));
            let add = add_with_priority(https, &front, Some(10));
            let mut state = state_with_cluster();
            let inverse = rollback_request(&add).expect("an add has an inverse");
            assert_eq!(state.rollback_for(&add), Some(inverse.to_owned()));
            assert_eq!(
                inverse.request_type,
                Some(remove_front(
                    https,
                    &RequestHttpFrontend {
                        priority: Some(10),
                        ..front.to_owned()
                    }
                ))
            );
            let key = rollback_key(&inverse);
            assert!(key.is_some(), "an inverse names an object");
            assert_eq!(rollback_key(&add.to_owned().into()), key);
            assert_eq!(
                rollback_key(&add_with_priority(https, &front, None).into()),
                key,
                "one route, with a priority or without"
            );

            let before = configuration(&state);
            dispatch_ok(&mut state, add);
            state.dispatch(&inverse).expect("the inverse applies");
            assert_eq!(state.http_fronts, before.http_fronts);
            assert_eq!(state.https_fronts, before.https_fronts);
        }
    }

    /// The removal of a frontend names its route, not its priority. Taken back,
    /// the frontend has its priority again, and its place among those that share
    /// it, ahead of the ones added since (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: take one of the two priority verbs out of its arm of
    /// [`ConfigState::undo`]. The debug assertion on the place panics, and the
    /// frontend is last without it. Or give `priority: None` in
    /// `RequestHttpFrontend::from` (`crates/command/src/response.rs`).
    #[test]
    fn a_removal_taken_back_gives_the_priority_and_the_place_again() {
        for https in [false, true] {
            for position in [RulePosition::Pre, RulePosition::Tree, RulePosition::Post] {
                let [admin, any, since] = ["/admin", "/any", "/since"].map(|path| {
                    let front = regex_test_front(https, "a.test", PathRule::prefix(path));
                    RequestHttpFrontend {
                        position: position.into(),
                        ..front
                    }
                });
                let mut state = state_with_cluster();
                for front in [&admin, &any] {
                    dispatch_ok(&mut state, add_with_priority(https, front, Some(10)));
                }
                let removal = remove_front(https, &admin);
                let undo = state.undo_for(&removal).expect("a removal has an inverse");
                assert_eq!(
                    undo.request.request_type,
                    Some(add_with_priority(https, &admin, Some(10)))
                );
                dispatch_ok(&mut state, removal);
                dispatch_ok(&mut state, add_with_priority(https, &since, Some(10)));
                state
                    .undo(&handed_over(&undo))
                    .expect("the frontend comes back");

                let rule = |front: &HttpFrontend| (front.path.value.to_owned(), front.priority);
                let replayed: Vec<_> = if https {
                    state.https_fronts_in_replay_order(None).map(rule).collect()
                } else {
                    state.http_fronts_in_replay_order(None).map(rule).collect()
                };
                assert_eq!(
                    replayed,
                    ["/admin", "/any", "/since"].map(|path| (path.to_owned(), Some(10))),
                    "{position:?} rules, HTTPS: {https}"
                );
            }
        }
    }

    /// The replacement of the frontend under the route key of `front`, among the HTTPS
    /// ones when `https`, `current` being the cluster that the order names.
    fn replace_front(
        https: bool,
        front: &RequestHttpFrontend,
        current: Option<&str>,
    ) -> RequestType {
        let replace = ReplaceHttpFrontend {
            frontend: front.to_owned(),
            current_cluster_id: current.map(str::to_owned),
        };
        if https {
            RequestType::ReplaceHttpsFrontend(replace)
        } else {
            RequestType::ReplaceHttpFrontend(replace)
        }
    }

    /// `front` with another cluster, `None` for a frontend that has none.
    fn on_cluster(front: &RequestHttpFrontend, cluster_id: Option<&str>) -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: cluster_id.map(str::to_owned),
            ..front.to_owned()
        }
    }

    /// The frontends of one protocol in `state`, by route key.
    fn stored_fronts(state: &ConfigState, https: bool) -> &BTreeMap<String, HttpFrontend> {
        if https {
            &state.https_fronts
        } else {
            &state.http_fronts
        }
    }

    /// The arrival number of `front`.
    fn arrival(state: &ConfigState, https: bool, front: &RequestHttpFrontend) -> Option<u64> {
        let order = if https {
            &state.https_fronts_order
        } else {
            &state.http_fronts_order
        };
        order.get(&front.to_string()).copied()
    }

    /// The paths of the frontends of one protocol, in replay order.
    fn replayed_paths(state: &ConfigState, https: bool) -> Vec<&str> {
        let path = |front| -> &str {
            let front: &HttpFrontend = front;
            &front.path.value
        };
        if https {
            state.https_fronts_in_replay_order(None).map(path).collect()
        } else {
            state.http_fronts_in_replay_order(None).map(path).collect()
        }
    }

    /// The numbers and the counts of the regex segments of `state`.
    type Segments = (
        [BTreeMap<String, u64>; 2],
        [Option<HashMap<String, usize>>; 2],
    );
    fn segments_of(state: &ConfigState) -> Segments {
        (
            [
                state.http_regex_segments_order.to_owned(),
                state.https_regex_segments_order.to_owned(),
            ],
            [
                state.http_regex_segment_rules.to_owned(),
                state.https_regex_segment_rules.to_owned(),
            ],
        )
    }

    /// Give `order` to `state`, which refuses it and keeps everything as it was, the
    /// numbers that `==` leaves out included.
    fn refused_unchanged(state: &mut ConfigState, order: RequestType) -> StateError {
        let before = state.to_owned();
        let error = state
            .dispatch(&order.into())
            .expect_err("the state refuses the order");
        assert_eq!(configuration(state), configuration(&before));
        assert_eq!(numbering(state), numbering(&before));
        assert_eq!(segments_of(state), segments_of(&before));
        error
    }

    /// `state`, holding `cluster_1` and `cluster_2`.
    fn state_with_two_clusters() -> ConfigState {
        let mut state = state_with_cluster();
        dispatch_ok(
            &mut state,
            RequestType::AddCluster(Cluster {
                cluster_id: String::from("cluster_2"),
                ..Default::default()
            }),
        );
        state
    }

    /// A replacement changes a frontend that exists: another hostname, another path or
    /// another predicate names another frontend, and so does the other protocol. The new
    /// content is taken whole, so that a field left out returns to its default
    /// (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `ConfigState::replace_frontend_in`, call
    /// `Self::add_frontend_to` when no frontend is stored.
    #[test]
    fn a_replacement_takes_the_content_of_a_frontend_that_exists_whole() {
        for https in [false, true] {
            let front = regex_test_front(https, "a.test", PathRule::prefix("/admin"));
            let protected = RequestHttpFrontend {
                required_auth: Some(true),
                rewrite_path: Some("/".to_owned()),
                ..front.to_owned()
            };
            let mut state = state_with_cluster();
            dispatch_ok(&mut state, add_front(https, &protected));
            for absent in [
                regex_test_front(https, "A.test", PathRule::prefix("/admin")),
                regex_test_front(https, "a.test", PathRule::prefix("/")),
                RequestHttpFrontend {
                    header_predicates: vec![HeaderPredicate {
                        name: "x-canary".to_owned(),
                        kind: HeaderMatchKind::Present as i32,
                        value: None,
                    }],
                    ..front.to_owned()
                },
            ] {
                let error =
                    refused_unchanged(&mut state, replace_front(https, &absent, Some("cluster_1")));
                assert!(matches!(error, StateError::NotFound { .. }), "{error}");
                assert!(
                    state
                        .undo_for(&replace_front(https, &absent, None))
                        .is_none()
                );
            }
            let error = refused_unchanged(&mut state, replace_front(!https, &front, None));
            assert!(matches!(error, StateError::NotFound { .. }), "{error}");

            let tagged = RequestHttpFrontend {
                tags: BTreeMap::from([("owner".to_owned(), "a".to_owned())]),
                ..front.to_owned()
            };
            dispatch_ok(&mut state, replace_front(https, &tagged, None));
            let stored: Vec<_> = stored_fronts(&state, https).values().cloned().collect();
            assert_eq!(stored, [tagged.to_frontend().expect("it converts")]);
        }
    }

    /// A frontend that the state would not add does not replace another one.
    ///
    /// To SEE THIS RED: in `ConfigState::replace_frontend_in`, drop the call to
    /// `validate_answer_policy`.
    #[test]
    fn a_replacement_that_an_add_would_refuse_changes_nothing() {
        for https in [false, true] {
            let front = regex_test_front(https, "/a+/.a.test", PathRule::prefix("/"));
            let mut state = state_with_cluster();
            dispatch_ok(&mut state, add_front(https, &front));
            // An accepted replacement would give a new arrival number.
            let front = RequestHttpFrontend {
                priority: Some(1),
                ..front
            };
            let answerless = RequestHttpFrontend {
                redirect: Some(RedirectPolicy::Answer as i32),
                ..front.to_owned()
            };
            let error = refused_unchanged(&mut state, replace_front(https, &answerless, None));
            assert!(
                matches!(
                    error,
                    StateError::InvalidValue {
                        field: "answer_status",
                        ..
                    }
                ),
                "{error}"
            );
            let nowhere = RequestHttpFrontend {
                position: 99,
                ..front
            };
            let error = refused_unchanged(&mut state, replace_front(https, &nowhere, None));
            assert!(
                matches!(error, StateError::FrontendConversion { .. }),
                "{error}"
            );
        }
    }

    /// The route key names no cluster, so a replacement reaches the frontend of another
    /// cluster only if the order names that cluster. An absent cluster and an empty one
    /// are the same. The same order given again succeeds (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `replaceable`, drop the filter: a late order takes the route
    /// of another cluster. Or drop the comparison with the cluster of the new frontend:
    /// the second time, the order is refused.
    #[test]
    fn a_replacement_moves_a_route_only_from_the_cluster_that_it_names() {
        for https in [false, true] {
            let front = regex_test_front(https, "a.test", PathRule::prefix("/"));
            for (held, new, name_of_held) in [
                (Some("cluster_1"), Some("cluster_2"), "cluster_1"),
                (Some("cluster_1"), None, "cluster_1"),
                (None, Some("cluster_2"), ""),
            ] {
                let context = format!("{held:?} to {new:?}, HTTPS: {https}");
                let mut state = state_with_two_clusters();
                dispatch_ok(&mut state, add_front(https, &on_cluster(&front, held)));
                let new = on_cluster(&front, new);
                for current in [None, Some("cluster_3"), Some("cluster_2")] {
                    let error = refused_unchanged(&mut state, replace_front(https, &new, current));
                    assert!(
                        matches!(error, StateError::NotFound { .. }),
                        "{context}: {error}"
                    );
                }
                for _ in 0..2 {
                    dispatch_ok(&mut state, replace_front(https, &new, Some(name_of_held)));
                    let stored: Vec<_> = stored_fronts(&state, https)
                        .values()
                        .map(|front| front.cluster_id.as_deref())
                        .collect();
                    assert_eq!(stored, [new.cluster_id.as_deref()], "{context}");
                }
            }
        }
    }

    /// A replacement on another position is refused with a text that says which one the
    /// frontend holds: `TREE`, the default, would take a `PRE` rule off what it protects
    /// (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `ConfigState::replace_frontend_in`, drop the call to
    /// `validate_replaced_position`. Or exchange two texts there.
    #[test]
    fn a_replacement_on_another_position_is_refused_and_names_the_held_one() {
        let positions = [
            (RulePosition::Pre, "PRE"),
            (RulePosition::Tree, "TREE"),
            (RulePosition::Post, "POST"),
        ];
        for https in [false, true] {
            for (held, name) in positions {
                let front = |position: RulePosition| RequestHttpFrontend {
                    position: position.into(),
                    ..regex_test_front(https, "a.test", PathRule::prefix("/"))
                };
                let mut state = state_with_cluster();
                dispatch_ok(&mut state, add_front(https, &front(held)));
                for (named, _) in positions {
                    let order = replace_front(https, &front(named), None);
                    if named == held {
                        dispatch_ok(&mut state, order);
                        continue;
                    }
                    let error = refused_unchanged(&mut state, order).to_string();
                    assert!(
                        error.contains(&format!("is at position {name}:")),
                        "{held:?}, not {named:?}: {error}"
                    );
                }
            }
        }
    }

    /// A replaced frontend keeps its arrival number with its priority, an explicit 0
    /// being the absent one, and goes last with another priority: that is where a worker
    /// puts the rule. A frontend that an older release left without a number keeps none
    /// (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `ConfigState::replace_frontend_in`, always call
    /// `record_front_order`, or never. Or compare the priorities without
    /// `unwrap_or_default`, on the frontend of the order rather than on the stored one.
    #[test]
    fn a_replacement_gives_a_new_place_only_with_a_new_priority() {
        for https in [false, true] {
            for position in [RulePosition::Pre, RulePosition::Tree, RulePosition::Post] {
                for (from, to, moves) in [
                    (None, None, false),
                    (None, Some(0), false),
                    (Some(0), None, false),
                    (Some(5), Some(5), false),
                    (None, Some(5), true),
                    (Some(5), None, true),
                    (Some(5), Some(0), true),
                    (Some(5), Some(-5), true),
                ] {
                    let front = |path: &str, priority: Option<i32>| RequestHttpFrontend {
                        position: position.into(),
                        priority,
                        ..regex_test_front(https, "a.test", PathRule::prefix(path))
                    };
                    let mut state = state_with_cluster();
                    for add in [front("/a", from), front("/b", None), front("/c", None)] {
                        dispatch_ok(
                            &mut state,
                            RequestType::into_canonical(add_front(https, &add)),
                        );
                    }
                    let mut legacy = state.to_owned();
                    legacy.http_fronts_order.clear();
                    legacy.https_fronts_order.clear();

                    let new = RequestHttpFrontend {
                        required_auth: Some(true),
                        ..front("/a", to)
                    };
                    for state in [&mut state, &mut legacy] {
                        let context = format!("{position:?}, {from:?} to {to:?}, HTTPS: {https}");
                        let (held, next) = (arrival(state, https, &new), state.next_front_order);
                        dispatch_ok(state, replace_front(https, &new, None));
                        let (number, counter, order) = if moves {
                            (Some(next), next + 1, ["/b", "/c", "/a"])
                        } else {
                            (held, next, ["/a", "/b", "/c"])
                        };
                        assert_eq!(arrival(state, https, &new), number, "{context}");
                        assert_eq!(state.next_front_order, counter, "{context}");
                        assert_eq!(replayed_paths(state, https), order, "{context}");
                    }
                }
            }
        }
    }

    /// The trie keeps its regex segments when a rule is replaced, the only one of a
    /// hostname included: their numbers and their counts do not move, so that the
    /// hostname stays ahead of the one that overlaps it (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `ConfigState::replace_frontend_in`, remove the frontend and
    /// add it.
    #[test]
    fn a_replacement_leaves_the_regex_segments_where_they_are() {
        for https in [false, true] {
            let protected =
                regex_test_front(https, PROTECTED_REGEX_HOSTNAME, PathRule::prefix("/admin"));
            let open = regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::regex("/.*"));
            let gone = regex_test_front(https, OPEN_REGEX_HOSTNAME, PathRule::prefix("/gone"));
            let mut state = state_with_two_clusters();
            for front in [&protected, &open, &gone] {
                dispatch_ok(&mut state, add_front(https, front));
            }
            // The first removal builds the counts.
            dispatch_ok(&mut state, remove_front(https, &gone));
            let segments = segments_of(&state);
            assert!(segments.1[usize::from(https)].is_some(), "precondition");
            for priority in [None, Some(7)] {
                let new = RequestHttpFrontend {
                    priority,
                    ..on_cluster(&protected, Some("cluster_2"))
                };
                dispatch_ok(&mut state, replace_front(https, &new, Some("cluster_1")));
                assert_eq!(segments_of(&state), segments, "{priority:?}");
                assert_eq!(replayed_paths(&state, https), ["/admin", "/.*"]);
            }
        }
    }

    /// A state that an older release wrote numbers no regex segment, and the undo of a
    /// replacement holds the numbers that they get. The cluster of the new frontend goes
    /// while the order is in flight, and a rule without a regex label is added: taken
    /// back, the replaced frontend is where it was, behind the hostname that overlaps
    /// it (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `ConfigState::replace_frontend_in`, drop the call to
    /// `number_inherited_segments`. The new priority, or the rule added since, takes the
    /// number that the undo holds for a segment.
    #[test]
    fn a_replacement_in_an_inherited_state_is_taken_back_to_its_place() {
        for https in [false, true] {
            for priority in [None, Some(7)] {
                // In key order, the frontend replaced is between the two others.
                let [before, front, after] = ["/a+/.a.test", "/b+/.a.test", "/c+/.a.test"]
                    .map(|hostname| regex_test_front(https, hostname, PathRule::prefix("/")));
                let plain = regex_test_front(https, "www.test", PathRule::prefix("/"));
                let mut state = state_with_two_clusters();
                for add in [&before, &front, &after] {
                    dispatch_ok(&mut state, add_front(https, add));
                }
                let mut state = without_segment_numbers(&state);
                assert_eq!(segments_of(&state), Segments::default(), "precondition");
                let mut expected = state.to_owned();

                let new = RequestHttpFrontend {
                    priority,
                    ..on_cluster(&front, Some("cluster_2"))
                };
                let order = replace_front(https, &new, Some("cluster_1"));
                let undo = state
                    .undo_for(&order)
                    .expect("a replacement has an inverse");
                dispatch_ok(&mut state, order);
                let numbered = segments_of(&state).0[usize::from(https)].to_owned();
                let place = undo.place.as_ref().expect("a frontend has a place");
                assert_eq!(place.segments.len(), 1);
                for (segment, number) in &place.segments {
                    assert_eq!(numbered.get(segment), Some(number), "{priority:?}");
                }

                dispatch_ok(&mut state, add_front(https, &plain));
                dispatch_ok(
                    &mut state,
                    RequestType::RemoveCluster("cluster_2".to_owned()),
                );
                state.undo(&handed_over(&undo)).expect("it is taken back");

                dispatch_ok(&mut expected, add_front(https, &plain));
                dispatch_ok(
                    &mut expected,
                    RequestType::RemoveCluster("cluster_2".to_owned()),
                );
                assert_eq!(configuration(&state), configuration(&expected));
                assert_eq!(
                    segments_of(&state).0[usize::from(https)],
                    numbered,
                    "{priority:?}, HTTPS: {https}"
                );
            }
        }
    }

    /// A replacement taken back gives the frontend and its place again, ahead of the
    /// rules added since, whether it moved the route, changed the priority, or both. A
    /// frontend that an older release left without a number has none again. The inverse
    /// names the same object as the order (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `ConfigState::undo_for`, take one of the two verbs out of its
    /// arm: the frontend comes back last. Or in `ConfigState::rollback_for`, leave out an
    /// absent cluster of the new frontend: the undo is refused. Or take one of the two
    /// verbs out of `rollback_key`.
    #[test]
    fn a_replacement_taken_back_gives_the_frontend_and_its_place_again() {
        for https in [false, true] {
            for position in [RulePosition::Pre, RulePosition::Tree, RulePosition::Post] {
                for (cluster_id, priority, numbered) in [
                    (Some("cluster_1"), None, true),
                    (Some("cluster_1"), Some(5), true),
                    (Some("cluster_1"), Some(5), false),
                    (Some("cluster_2"), Some(5), true),
                    (Some("cluster_2"), None, true),
                    (None, Some(-5), true),
                ] {
                    let front = |path: &str| RequestHttpFrontend {
                        position: position.into(),
                        required_auth: Some(true),
                        ..regex_test_front(https, "/a+/.a.test", PathRule::prefix(path))
                    };
                    let mut state = state_with_two_clusters();
                    for path in ["/a", "/b"] {
                        dispatch_ok(&mut state, add_front(https, &front(path)));
                    }
                    if !numbered {
                        state.http_fronts_order.clear();
                        state.https_fronts_order.clear();
                    }
                    let mut expected = state.to_owned();
                    let new = RequestHttpFrontend {
                        required_auth: None,
                        priority,
                        ..on_cluster(&front("/a"), cluster_id)
                    };
                    let order = replace_front(https, &new, Some("cluster_1"));
                    assert_eq!(rollback_request(&order), None, "it needs the state");
                    let undo = state
                        .undo_for(&order)
                        .expect("a replacement has an inverse");
                    let key = rollback_key(&undo.request);
                    assert!(key.is_some(), "an inverse names an object");
                    assert_eq!(rollback_key(&order.to_owned().into()), key);
                    assert_eq!(rollback_key(&add_front(https, &new).into()), key);

                    dispatch_ok(&mut state, order);
                    for state in [&mut state, &mut expected] {
                        dispatch_ok(state, add_front(https, &front("/since")));
                    }
                    let applied = state.undo(&handed_over(&undo)).expect("it is taken back");
                    assert_eq!(applied, Some(undo.request), "the inverse did it");
                    assert_eq!(configuration(&state), configuration(&expected));
                    assert_eq!(
                        arrival(&state, https, &new),
                        arrival(&expected, https, &new)
                    );
                    assert_eq!(replayed_paths(&state, https), ["/a", "/b", "/since"]);
                }
            }
        }
    }

    /// The cluster that the route moved to goes, with the frontend, while the
    /// replacement is in flight. The workers that never took it still hold the replaced
    /// frontend: the undo adds that one back at its place, and says so to whoever holds
    /// nothing (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `ConfigState::undo`, dispatch the inverse whatever the state
    /// holds: `NotFound`. Or return the inverse rather than the add.
    #[test]
    fn a_replacement_whose_new_cluster_went_is_taken_back_by_an_add() {
        for https in [false, true] {
            // The verb of the add is the one that the replaced frontend calls for.
            for priority in [None, Some(5)] {
                let front = |path: &str| RequestHttpFrontend {
                    priority,
                    ..regex_test_front(https, "/a+/.a.test", PathRule::prefix(path))
                };
                let mut state = state_with_two_clusters();
                for path in ["/a", "/b"] {
                    dispatch_ok(&mut state, add_with_priority(https, &front(path), priority));
                }
                let new = RequestHttpFrontend {
                    priority: Some(9),
                    ..on_cluster(&front("/a"), Some("cluster_2"))
                };
                let order = replace_front(https, &new, Some("cluster_1"));
                let mut undo = state
                    .undo_for(&order)
                    .expect("a replacement has an inverse");
                let (order_before, segments) = (arrival(&state, https, &new), segments_of(&state));
                dispatch_ok(&mut state, order);
                dispatch_ok(
                    &mut state,
                    RequestType::RemoveCluster("cluster_2".to_owned()),
                );
                assert_eq!(replayed_paths(&state, https), ["/b"], "it went");
                let kept = undo.to_owned();
                undo.drop_replaced_frontend_of("cluster_2");
                assert_eq!(undo, kept, "the replaced frontend is of another cluster");

                assert_eq!(
                    state.undo(&undo).expect("it is taken back"),
                    Some(add_with_priority(https, &front("/a"), priority).into())
                );
                assert_eq!(arrival(&state, https, &new), order_before);
                assert_eq!(segments_of(&state).0, segments.0);
                assert_eq!(replayed_paths(&state, https), ["/a", "/b"]);
                let stored = &stored_fronts(&state, https)[&new.to_string()];
                assert_eq!(*stored, front("/a").to_frontend().expect("it converts"));
            }
        }
    }

    /// A frontend goes with its cluster, and the cluster comes back without it, alone or
    /// with another frontend. Nothing is left to undo of its addition.
    ///
    /// To SEE THIS RED: in `ConfigState::undo`, return the error unless
    /// `removed_with_its_cluster` accepts it: the cluster is there. Or leave `NoChange` out,
    /// the answer for a TCP or UDP frontend when the cluster has another one.
    #[test]
    fn an_addition_has_nothing_left_to_undo_once_its_cluster_is_back() {
        let http = |https: bool, hostname: &str| {
            let front = regex_test_front(https, hostname, PathRule::prefix("/"));
            add_front(https, &front)
        };
        let tcp = |port: u16| {
            RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: "cluster_1".to_owned(),
                address: SocketAddress::new_v4(0, 0, 0, 0, port),
                ..Default::default()
            })
        };
        let udp = |port: u16| {
            RequestType::AddUdpFrontend(RequestUdpFrontend {
                cluster_id: "cluster_1".to_owned(),
                address: SocketAddress::new_v4(0, 0, 0, 0, port),
                ..Default::default()
            })
        };
        for [added, other] in [
            [http(false, "a.test"), http(false, "b.test")],
            [http(true, "a.test"), http(true, "b.test")],
            [tcp(5432), tcp(5433)],
            [udp(5353), udp(5354)],
        ] {
            for has_other in [false, true] {
                let mut state = state_with_cluster();
                let cluster = state.clusters["cluster_1"].to_owned();
                let undo = state.undo_for(&added).expect("an addition has an inverse");
                for order in [
                    added.to_owned(),
                    RequestType::RemoveCluster("cluster_1".to_owned()),
                    RequestType::AddCluster(cluster),
                ] {
                    dispatch_ok(&mut state, order);
                }
                if has_other {
                    dispatch_ok(&mut state, other.to_owned());
                }
                let before = state.to_owned();
                assert_eq!(state.undo(&undo).expect("nothing is wrong"), None);
                assert_eq!(configuration(&state), configuration(&before));
            }
        }
    }

    /// The cluster that the route moved to goes, and another one takes the route before
    /// the replacement is taken back: that frontend stays, whatever the undo became
    /// (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `replaceable`, drop the filter: the undo takes the route from
    /// the third cluster.
    #[test]
    fn a_replacement_taken_back_leaves_the_route_that_another_cluster_took() {
        for https in [false, true] {
            for old_goes in [false, true] {
                let front = regex_test_front(https, "a.test", PathRule::prefix("/"));
                let mut state = state_with_two_clusters();
                dispatch_ok(&mut state, add_front(https, &front));
                let new = on_cluster(&front, Some("cluster_2"));
                let order = replace_front(https, &new, Some("cluster_1"));
                let mut undo = state
                    .undo_for(&order)
                    .expect("a replacement has an inverse");
                dispatch_ok(&mut state, order);
                dispatch_ok(
                    &mut state,
                    RequestType::RemoveCluster("cluster_2".to_owned()),
                );
                if old_goes {
                    dispatch_ok(
                        &mut state,
                        RequestType::RemoveCluster("cluster_1".to_owned()),
                    );
                    undo.drop_replaced_frontend_of("cluster_1");
                }
                let third = on_cluster(&front, Some("cluster_3"));
                dispatch_ok(&mut state, add_front(https, &third));

                let before = state.to_owned();
                let undone = state.undo(&undo);
                if old_goes {
                    assert_eq!(undone.expect("nothing is left to undo"), None);
                } else {
                    let error = undone.expect_err("the replaced frontend has no route");
                    assert!(matches!(error, StateError::NotFound { .. }), "{error}");
                }
                assert_eq!(configuration(&state), configuration(&before));
                assert_eq!(numbering(&state), numbering(&before));
            }
        }
    }

    /// The cluster that the route left goes while the replacement is in flight: the
    /// workers dropped the replaced frontend, so the undo removes the new one, whatever
    /// its cluster. If the cluster of the new one goes too, nothing is left: the undo
    /// succeeds, and gives nothing to do to anyone else (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `Undo::drop_replaced_frontend_of`, return at once: the
    /// replaced frontend comes back. Or in `ConfigState::undo`, return the error of the
    /// dispatch.
    #[test]
    fn a_replacement_whose_old_cluster_went_is_taken_back_by_a_removal() {
        for https in [false, true] {
            let front = regex_test_front(https, "a.test", PathRule::prefix("/"));
            let other = regex_test_front(https, "b.test", PathRule::prefix("/other"));
            for (cluster_id, both_go) in [
                (Some("cluster_2"), false),
                (Some("cluster_2"), true),
                (None, false),
                // The route did not move: it went with the only cluster.
                (Some("cluster_1"), false),
            ] {
                let context = format!("{cluster_id:?}, both go: {both_go}, HTTPS: {https}");
                let mut state = state_with_two_clusters();
                dispatch_ok(&mut state, add_front(https, &front));
                dispatch_ok(&mut state, add_front(https, &on_cluster(&other, None)));
                let new = on_cluster(&front, cluster_id);
                let order = replace_front(https, &new, Some("cluster_1"));
                let mut undo = state
                    .undo_for(&order)
                    .expect("a replacement has an inverse");
                dispatch_ok(&mut state, order);

                dispatch_ok(
                    &mut state,
                    RequestType::RemoveCluster("cluster_1".to_owned()),
                );
                undo.drop_replaced_frontend_of("cluster_1");
                let removal = Request::from(remove_front(https, &new));
                assert_eq!(undo, Undo::from(removal.to_owned()), "{context}");
                if both_go {
                    dispatch_ok(
                        &mut state,
                        RequestType::RemoveCluster("cluster_2".to_owned()),
                    );
                }

                let went = both_go || cluster_id == Some("cluster_1");
                assert_eq!(
                    state.undo(&undo).expect("nothing is wrong"),
                    (!went).then_some(removal),
                    "{context}"
                );
                assert_eq!(replayed_paths(&state, https), ["/other"], "{context}");
            }
        }
    }

    /// A raw order can name the absent cluster `""`. The frontend that it leaves is still
    /// the one that a removal without a cluster names, be it the undo of the replacement
    /// after the old cluster went, or the order of a client; and a removal that names
    /// `""` takes a frontend without a cluster (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: compare the clusters with `==` in
    /// `ConfigState::remove_frontend_from`: `NotFound`. Or in the arms of the removals in
    /// `ConfigState::rollback_for`, or in `ConfigState::align_frontend_removal`.
    #[test]
    fn a_frontend_with_an_empty_cluster_is_one_without_a_cluster() {
        for https in [false, true] {
            let front = RequestHttpFrontend {
                position: RulePosition::Pre.into(),
                ..regex_test_front(https, "a.test", PathRule::prefix("/"))
            };
            let mut state = state_with_two_clusters();
            dispatch_ok(&mut state, add_front(https, &front));
            let order = replace_front(https, &on_cluster(&front, Some("")), Some("cluster_1"));
            let mut undo = state
                .undo_for(&order)
                .expect("a replacement has an inverse");
            dispatch_ok(&mut state, order);
            dispatch_ok(
                &mut state,
                RequestType::RemoveCluster("cluster_1".to_owned()),
            );
            undo.drop_replaced_frontend_of("cluster_1");
            assert!(state.undo(&undo).expect("it is taken back").is_some());
            assert!(stored_fronts(&state, https).is_empty());

            for (stored, named) in [(None, Some("")), (Some(""), None)] {
                let context = format!("{stored:?}, then {named:?}, HTTPS: {https}");
                let stored = on_cluster(&front, stored);
                dispatch_ok(&mut state, add_front(https, &stored));
                let mut removal = remove_front(
                    https,
                    &RequestHttpFrontend {
                        position: RulePosition::Tree.into(),
                        ..on_cluster(&front, named)
                    },
                );
                state.align_frontend_removal(&mut removal);
                let on_its_position = remove_front(https, &on_cluster(&front, named));
                assert_eq!(removal, on_its_position, "{context}");
                assert_eq!(
                    state.rollback_for(&removal),
                    Some(add_front(https, &stored).into()),
                    "{context}"
                );
                dispatch_ok(&mut state, removal);
                assert!(stored_fronts(&state, https).is_empty(), "{context}");
            }
        }
    }

    /// An undo other than the one of a replacement does not change with a cluster.
    ///
    /// To SEE THIS RED: in `Undo::drop_replaced_frontend_of`, drop the comparison of the
    /// clusters, for the replacement; the others cannot take that path.
    #[test]
    fn a_removed_cluster_leaves_the_undo_of_other_orders_alone() {
        let front = regex_test_front(false, "a.test", PathRule::prefix("/"));
        let mut state = state_with_cluster();
        let add = add_front(false, &front);
        let of_the_add = state.undo_for(&add).expect("an add has an inverse");
        dispatch_ok(&mut state, add);
        let of_the_removal = state
            .undo_for(&remove_front(false, &front))
            .expect("a removal has an inverse");
        let of_a_replacement = state
            .undo_for(&replace_front(false, &front, None))
            .expect("a replacement has an inverse");
        for (undo, cluster_id) in [
            (of_the_add, "cluster_1"),
            (of_the_removal, "cluster_1"),
            (of_a_replacement, "cluster_2"),
        ] {
            let mut changed = undo.to_owned();
            changed.drop_replaced_frontend_of(cluster_id);
            assert_eq!(changed, undo);
        }
    }

    /// A state keeps what a replacement left, and not the order: a saved state and a
    /// worker started later hold adds only, which every release that knows the fields
    /// reads, and they replay the same state (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: in `ConfigState::generate_requests`, emit the replacement verb
    /// for a frontend.
    #[test]
    fn a_state_with_a_replaced_frontend_is_saved_as_adds() {
        for https in [false, true] {
            let front = |path: &str, priority: Option<i32>| {
                add_with_priority(
                    https,
                    &regex_test_front(https, "a.test", PathRule::prefix(path)),
                    priority,
                )
            };
            let mut state = state_with_cluster();
            for path in ["/a", "/b"] {
                dispatch_ok(&mut state, front(path, None));
            }
            let new = RequestHttpFrontend {
                priority: Some(5),
                ..regex_test_front(https, "a.test", PathRule::prefix("/a"))
            };
            dispatch_ok(&mut state, replace_front(https, &new, None));

            let saved = state.generate_requests();
            let orders: Vec<_> = saved
                .iter()
                .filter_map(|request| request.request_type.to_owned())
                .filter(|order| !matches!(order, RequestType::AddCluster(_)))
                .collect();
            assert_eq!(orders, [front("/b", None), front("/a", Some(5))]);

            let mut loaded = ConfigState::new();
            for request in &saved {
                loaded.dispatch(request).expect("the state takes it");
            }
            assert_eq!(configuration(&loaded), configuration(&state));
            assert_eq!(loaded.hash_state(), state.hash_state());
        }
    }

    /// The main process hands the undo of an order in flight over to the next one, place
    /// included. A main process that does not know the verb of the inverse fails to read
    /// it, and the one that upgrades goes on: it must not read an undo that does nothing
    /// (sozu-proxy/sozu#2181).
    ///
    /// To SEE THIS RED: put `#[serde(default, skip_deserializing)]` on the `request` of
    /// `Undo`.
    #[test]
    fn the_undo_of_a_replacement_is_handed_over_or_refused() {
        for (https, verb) in [
            (false, "REPLACE_HTTP_FRONTEND"),
            (true, "REPLACE_HTTPS_FRONTEND"),
        ] {
            let front = regex_test_front(https, "/a+/.a.test", PathRule::prefix("/"));
            let mut state = state_with_cluster();
            dispatch_ok(&mut state, add_front(https, &front));
            let undo = state
                .undo_for(&replace_front(https, &front, None))
                .expect("a replacement has an inverse");
            assert!(undo.place.is_some(), "a frontend has a place");
            assert_eq!(handed_over(&undo), undo);

            let json = serde_json::to_string(&undo).expect("serialize the undo");
            let unknown = json.replace(verb, "A_VERB_OF_A_LATER_RELEASE");
            assert_ne!(json, unknown, "the snapshot names the verb: {json}");
            let error = serde_json::from_str::<Undo>(&unknown).expect_err("an unknown verb");
            assert!(error.to_string().contains("unknown variant"), "{error}");
        }
    }

    /// `SEE_OTHER` and `TEMPORARY_REDIRECT` frontends (sozu-proxy/sozu#2010)
    /// come back from a saved state on their own verb, and their order is
    /// undone by the ordinary removal.
    #[test]
    fn see_other_and_temporary_redirect_frontends_are_replayed_and_undone() {
        for policy in [RedirectPolicy::SeeOther, RedirectPolicy::TemporaryRedirect] {
            let front = RequestHttpFrontend {
                cluster_id: Some("route".to_owned()),
                address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
                hostname: "moved.example.com".to_owned(),
                path: PathRule::prefix("/".to_owned()),
                redirect: Some(policy as i32),
                ..Default::default()
            };
            let mut state = ConfigState::default();
            for order in [
                RequestType::add_http_frontend(front.clone()),
                RequestType::add_https_frontend(front.clone()),
            ] {
                state
                    .dispatch(&order.into())
                    .expect("the redirect frontend must be stored");
            }

            let saved = state.generate_requests();
            for verb in [
                RequestType::AddHttpFrontendWithExtendedRedirect(front.clone()),
                RequestType::AddHttpsFrontendWithExtendedRedirect(front.clone()),
            ] {
                assert!(
                    saved
                        .iter()
                        .any(|request| request.request_type.as_ref() == Some(&verb)),
                    "{policy:?}: the replay must carry {verb:?}"
                );
            }
            let mut loaded = ConfigState::default();
            for request in &saved {
                let json = serde_json::to_string(request).expect("a request serializes");
                let request: Request = serde_json::from_str(&json).expect("a request deserializes");
                loaded.dispatch(&request).expect("the replay must succeed");
            }
            assert_eq!(loaded.http_fronts, state.http_fronts);
            assert_eq!(loaded.https_fronts, state.https_fronts);

            for (order, removal) in [
                (
                    RequestType::add_http_frontend(front.clone()),
                    RequestType::RemoveHttpFrontend(front.clone()),
                ),
                (
                    RequestType::add_https_frontend(front.clone()),
                    RequestType::RemoveHttpsFrontend(front.clone()),
                ),
            ] {
                let inverse = rollback_request(&order).expect("an addition has an inverse");
                assert_eq!(inverse, Request::from(removal));
                let order = Request::from(order);
                assert_eq!(rollback_key(&order), rollback_key(&inverse));
                loaded.dispatch(&inverse).expect("the inverse must apply");
            }
            assert!(loaded.http_fronts.is_empty() && loaded.https_fronts.is_empty());
        }
    }

    /// An order and the inverse that undoes it name one object, however the
    /// two spell it, so the main process can stack the reverts of orders on
    /// that object and run them newest first (`crates/bin/src/command/rollback.rs`).
    /// Orders on two objects the state tells apart never share a key, or one
    /// would hold the other's revert back for nothing.
    ///
    /// TO SEE THIS RED: stop lowercasing the SNI, or stop sorting the ALPN, in
    /// `rollback_key`: the respelled TCP removal stops sharing its add's key.
    #[test]
    fn rollback_keys_name_the_object_an_order_and_its_inverse_share() {
        let key = |request_type: RequestType| rollback_key(&request_type.into());
        let http = |hostname: &str| RequestHttpFrontend {
            cluster_id: Some("cluster_1".to_owned()),
            hostname: hostname.to_owned(),
            path: PathRule::prefix("/".to_owned()),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
            ..Default::default()
        };
        let tcp = |sni: Option<&str>, alpn: &[&str], cluster: &str| RequestTcpFrontend {
            cluster_id: cluster.to_owned(),
            address: SocketAddress::new_v4(0, 0, 0, 0, 9000),
            sni: sni.map(str::to_owned),
            alpn: alpn.iter().map(|protocol| (*protocol).to_owned()).collect(),
            ..Default::default()
        };

        // An HTTP frontend: the add, its removal, and the removal with
        // predicates are one route; another hostname is another.
        let add = rollback_request(&RequestType::AddHttpFrontend(http("a.example.com")))
            .expect("an add has an inverse");
        assert_eq!(
            rollback_key(&add),
            key(RequestType::add_http_frontend(http("a.example.com"))),
            "the removal and the add name one route"
        );
        assert_ne!(
            rollback_key(&add),
            key(RequestType::add_http_frontend(http("b.example.com")))
        );
        assert_ne!(
            key(RequestType::add_http_frontend(http("a.example.com"))),
            key(RequestType::add_https_frontend(http("a.example.com"))),
            "the HTTP and the HTTPS route of one hostname are two objects"
        );

        // A TCP frontend is its canonical (address, sni, alpn), whichever
        // cluster holds it and however the request spells it.
        assert_eq!(
            key(RequestType::AddTcpFrontend(tcp(
                Some("Example.COM"),
                &["h2", "http/1.1"],
                "cluster_1"
            ))),
            key(RequestType::RemoveTcpFrontend(tcp(
                Some("example.com"),
                &["http/1.1", "h2", "h2"],
                "cluster_2"
            )))
        );
        assert_ne!(
            key(RequestType::AddTcpFrontend(tcp(
                Some("a.example.com"),
                &[],
                "c"
            ))),
            key(RequestType::AddTcpFrontend(tcp(
                Some("b.example.com"),
                &[],
                "c"
            )))
        );
        assert_ne!(
            key(RequestType::AddTcpFrontend(tcp(None, &[], "c"))),
            key(RequestType::AddTcpFrontend(tcp(
                Some("a.example.com"),
                &[],
                "c"
            )))
        );

        // A UDP listener address is the whole routing key.
        let udp = |cluster: &str, port: u16| RequestUdpFrontend {
            cluster_id: cluster.to_owned(),
            address: SocketAddress::new_v4(0, 0, 0, 0, port),
            ..Default::default()
        };
        assert_eq!(
            key(RequestType::AddUdpFrontend(udp("cluster_1", 5000))),
            key(RequestType::RemoveUdpFrontend(udp("cluster_2", 5000)))
        );
        assert_ne!(
            key(RequestType::AddUdpFrontend(udp("cluster_1", 5000))),
            key(RequestType::AddUdpFrontend(udp("cluster_1", 5001)))
        );

        // A listener and its activation flag are one object, per type and
        // interface.
        let address = SocketAddress::new_v4(0, 0, 0, 0, 8080);
        let removal = |proxy: ListenerType, interface: Option<&str>| {
            key(RequestType::RemoveListener(RemoveListener {
                address,
                proxy: proxy.into(),
                interface: interface.map(str::to_owned),
            }))
        };
        assert_eq!(
            removal(ListenerType::Http, None),
            key(RequestType::DeactivateListener(DeactivateListener {
                address,
                proxy: ListenerType::Http.into(),
                to_scm: false,
                interface: None,
            }))
        );
        assert_ne!(
            removal(ListenerType::Http, None),
            removal(ListenerType::Https, None)
        );
        assert_ne!(
            removal(ListenerType::Http, None),
            removal(ListenerType::Http, Some("wg0"))
        );

        // The inverse a removal captures from the state is keyed like the
        // removal itself.
        let mut state: ConfigState = Default::default();
        state
            .dispatch(&RequestType::AddHttpFrontend(http("a.example.com")).into())
            .expect("the frontend is added");
        let removal = RequestType::RemoveHttpFrontend(http("a.example.com"));
        let inverse = state
            .rollback_for(&removal)
            .expect("a stored frontend has an inverse");
        assert_eq!(rollback_key(&inverse), key(removal));

        // Anything else is not an inverse the main process stacks.
        assert_eq!(key(RequestType::Logging("info".to_owned())), None);
        assert_eq!(rollback_key(&Request::default()), None);
    }

    /// Every order that changes a listener names it as the inverse of its add does,
    /// so that the undo of the add waits for them. A patch gives an address without
    /// the interface: the state knows which listener it is.
    ///
    /// TO SEE THIS RED: delete one arm of [`ConfigState::changed_listener`], or
    /// build the key of a patch from its address alone.
    #[test]
    fn the_orders_on_a_listener_name_it_as_the_undo_of_its_add_does() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let interface = Some("wg0".to_owned());
        let https_patch = || UpdateHttpsListenerConfig {
            address,
            ..Default::default()
        };
        let listeners = [
            (
                ListenerType::Http,
                RequestType::AddHttpListener(HttpListenerConfig {
                    address,
                    interface: interface.to_owned(),
                    ..Default::default()
                }),
                vec![RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                    address,
                    ..Default::default()
                })],
            ),
            (
                ListenerType::Https,
                RequestType::AddHttpsListener(HttpsListenerConfig {
                    address,
                    interface: interface.to_owned(),
                    ..Default::default()
                }),
                vec![
                    RequestType::UpdateHttpsListener(https_patch()),
                    RequestType::UpdateHttpsListenerWithClientAuth(https_patch()),
                ],
            ),
            (
                ListenerType::Tcp,
                RequestType::AddTcpListener(TcpListenerConfig {
                    address,
                    interface: interface.to_owned(),
                    ..Default::default()
                }),
                vec![RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
                    address,
                    ..Default::default()
                })],
            ),
            (
                ListenerType::Udp,
                RequestType::AddUdpListener(UdpListenerConfig {
                    address,
                    interface: interface.to_owned(),
                    ..Default::default()
                }),
                vec![RequestType::UpdateUdpListener(UpdateUdpListenerConfig {
                    address,
                    ..Default::default()
                })],
            ),
        ];

        let mut state = ConfigState::default();
        let mut undone = HashSet::new();
        for (proxy, add, patches) in listeners {
            let proxy = proxy.into();
            state.dispatch(&add.to_owned().into()).expect("a listener");
            let undo = rollback_request(&add).and_then(|inverse| rollback_key(&inverse));
            assert!(undo.is_some(), "{add:?}");

            let mut orders = patches;
            orders.push(RequestType::ActivateListener(ActivateListener {
                address,
                proxy,
                from_scm: false,
                interface: interface.to_owned(),
            }));
            orders.push(RequestType::DeactivateListener(DeactivateListener {
                address,
                proxy,
                to_scm: false,
                interface: interface.to_owned(),
            }));
            orders.push(RequestType::RemoveListener(RemoveListener {
                address,
                proxy,
                interface: interface.to_owned(),
            }));
            for order in orders {
                assert_eq!(state.changed_listener(&order), undo, "{order:?}");
            }
            assert_eq!(state.changed_listener(&add), None, "an add has an inverse");
            undone.insert(undo);
        }
        assert_eq!(undone.len(), 4, "one listener per type");
        let other = RequestType::RemoveCluster("cluster_1".to_owned());
        assert_eq!(state.changed_listener(&other), None);
    }

    /// A frontend removal takes the position of the frontend the state holds
    /// under its route key, whatever position it was sent with: the key holds
    /// none, and a worker removes the rule by it. `sozu frontend http|https
    /// remove` always sends `TREE`, the proto default, so a `PRE` or `POST`
    /// frontend left the state and kept serving on every worker.
    ///
    /// TO SEE THIS RED: drop the `position` assignment in
    /// `ConfigState::align_frontend_removal`: every removal keeps the position
    /// it was sent with.
    #[test]
    fn a_frontend_removal_takes_the_position_of_the_stored_frontend() {
        use crate::proto::command::{HeaderMatchKind, HeaderPredicate};

        let frontend =
            |hostname: &str, position: RulePosition, cluster: &str| RequestHttpFrontend {
                cluster_id: Some(cluster.to_owned()),
                address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                hostname: hostname.to_owned(),
                path: PathRule::prefix("/".to_owned()),
                position: position.into(),
                ..Default::default()
            };
        let canary = |hostname: &str, position: RulePosition| RequestHttpFrontend {
            header_predicates: vec![HeaderPredicate {
                name: "X-Canary".to_owned(),
                kind: HeaderMatchKind::Present.into(),
                value: None,
            }],
            ..frontend(hostname, position, "cluster_1")
        };
        let position_of = |request: &RequestType| match request {
            RequestType::RemoveHttpFrontend(front)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(front)
            | RequestType::RemoveHttpsFrontend(front)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(front) => front.position,
            other => panic!("not a frontend removal: {other:?}"),
        };

        let stored = [
            ("pre.example", RulePosition::Pre),
            ("post.example", RulePosition::Post),
            ("tree.example", RulePosition::Tree),
        ];
        let mut state = ConfigState::default();
        for (hostname, position) in stored {
            for add in [
                RequestType::add_http_frontend(frontend(hostname, position, "cluster_1")),
                RequestType::add_https_frontend(frontend(hostname, position, "cluster_1")),
                RequestType::add_http_frontend(canary(hostname, position)),
                RequestType::add_https_frontend(canary(hostname, position)),
            ] {
                state.dispatch(&add.into()).expect("the frontend is added");
            }
        }
        let stored_before = (state.http_fronts.to_owned(), state.https_fronts.to_owned());

        for (hostname, position) in stored {
            for sent in [RulePosition::Tree, RulePosition::Pre, RulePosition::Post] {
                for mut removal in [
                    RequestType::remove_http_frontend(frontend(hostname, sent, "cluster_1")),
                    RequestType::remove_https_frontend(frontend(hostname, sent, "cluster_1")),
                    RequestType::remove_http_frontend(canary(hostname, sent)),
                    RequestType::remove_https_frontend(canary(hostname, sent)),
                ] {
                    let key = rollback_key(&removal.to_owned().into());
                    state.align_frontend_removal(&mut removal);
                    assert_eq!(
                        position_of(&removal),
                        i32::from(position),
                        "a removal of the {position:?} frontend of {hostname} sent as {sent:?} \
                         must reach the workers as {position:?}: {removal:?}"
                    );
                    assert_eq!(
                        rollback_key(&removal.to_owned().into()),
                        key,
                        "aligning the position must not change the frontend the removal names"
                    );
                }
            }
        }

        // Not this state's frontend: another cluster's under the same key, a
        // key the state does not hold, and any other request keep what they
        // were sent with.
        for (sent, mut request) in [
            (
                Some(RulePosition::Tree),
                RequestType::remove_http_frontend(frontend(
                    "pre.example",
                    RulePosition::Tree,
                    "cluster_2",
                )),
            ),
            (
                Some(RulePosition::Post),
                RequestType::remove_https_frontend(frontend(
                    "absent.example",
                    RulePosition::Post,
                    "cluster_1",
                )),
            ),
            (None, RequestType::Logging("info".to_owned())),
        ] {
            let before = request.to_owned();
            state.align_frontend_removal(&mut request);
            assert_eq!(request, before, "{sent:?}: nothing to align with");
            if let Some(sent) = sent {
                assert_eq!(position_of(&request), i32::from(sent));
            }
        }

        // Reading the state never changes it.
        assert_eq!(
            (state.http_fronts.to_owned(), state.https_fronts.to_owned()),
            stored_before
        );
        assert_eq!(state.http_fronts.len(), 6);
        assert_eq!(state.https_fronts.len(), 6);
    }

    /// `CloseSessions` acts on live sessions only: the state accepts it,
    /// stores nothing, and neither `generate_requests` (what `save_state`
    /// writes and `load_state` / an upgrade replay) nor the cluster hashes
    /// change.
    #[test]
    fn close_sessions_is_never_saved_nor_replayed() {
        let mut state: ConfigState = Default::default();
        state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("cluster_1"),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        state
            .dispatch(
                &RequestType::AddBackend(AddBackend {
                    cluster_id: String::from("cluster_1"),
                    backend_id: String::from("cluster_1-0"),
                    address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not execute request");
        let requests_before = state.generate_requests();
        let hashes_before = state.hash_state();

        state
            .dispatch(
                &RequestType::CloseSessions(CloseSessions {
                    cluster_id: String::from("cluster_1"),
                    backend_id: Some(String::from("cluster_1-0")),
                    address: Some(SocketAddress::new_v4(127, 0, 0, 1, 1026)),
                })
                .into(),
            )
            .expect("CloseSessions must be accepted by the state");

        let requests_after = state.generate_requests();
        assert_eq!(requests_after, requests_before);
        assert!(
            !requests_after
                .iter()
                .any(|request| matches!(request.request_type, Some(RequestType::CloseSessions(_))))
        );
        assert_eq!(state.hash_state(), hashes_before);
    }

    /// The request census counts dispatches: one `AddCluster` is one entry of
    /// 1, and three `AddCluster` dispatches are 3. `increment_request_count`
    /// seeds a new entry with 1 and then adds 1 on top, so the first dispatch
    /// of a verb is recorded as 2 and n dispatches as n + 1, which is what
    /// `CountRequests` reports to the operator.
    #[test]
    fn request_census_counts_each_dispatch_exactly_once() {
        let mut state = ConfigState::default();
        assert!(
            state.get_request_counts().map.is_empty(),
            "a fresh state has dispatched nothing"
        );

        let add_cluster = |id: &str| -> Request {
            RequestType::AddCluster(Cluster {
                cluster_id: id.to_owned(),
                ..Default::default()
            })
            .into()
        };

        state
            .dispatch(&add_cluster("census_a"))
            .expect("AddCluster must be accepted");
        assert_eq!(
            state.get_request_counts().map.get("AddCluster").copied(),
            Some(1),
            "one AddCluster dispatch must be counted once"
        );

        state
            .dispatch(&add_cluster("census_b"))
            .expect("AddCluster must be accepted");
        state
            .dispatch(&add_cluster("census_c"))
            .expect("AddCluster must be accepted");
        assert_eq!(
            state.get_request_counts().map.get("AddCluster").copied(),
            Some(3),
            "three AddCluster dispatches must be counted three times"
        );
    }

    /// sozu-proxy/sozu#1984: a cluster's `max_connections_per_backend` and a
    /// backend's `max_connections` survive everything that carries the state
    /// to another process: the saved-state JSON file, its replay through
    /// `generate_requests`, the protobuf `InitialState` a new worker receives,
    /// and a diff, which notices a change of either.
    #[test]
    fn connection_caps_survive_save_load_replay_and_diff() {
        use std::io::Read;

        use crate::parser::parse_several_requests;

        let cluster = |max_connections_per_backend: Option<u32>| -> Request {
            RequestType::AddCluster(Cluster {
                cluster_id: "capped".to_owned(),
                max_connections_per_backend,
                ..Default::default()
            })
            .into()
        };
        let backend = |index: u16, max_connections: Option<u32>| -> Request {
            RequestType::AddBackend(AddBackend {
                cluster_id: "capped".to_owned(),
                backend_id: format!("capped-{index}"),
                address: SocketAddress::new_v4(10, 0, 0, 1, 8000 + index),
                load_balancing_parameters: Some(LoadBalancingParams::default()),
                sticky_id: None,
                backup: None,
                unix_path: None,
                max_connections,
            })
            .into()
        };
        let build = |cluster_cap: Option<u32>, caps: [Option<u32>; 3]| {
            let mut state = ConfigState::new();
            state.dispatch(&cluster(cluster_cap)).expect("cluster");
            for (index, cap) in caps.into_iter().enumerate() {
                state
                    .dispatch(&backend(index as u16, cap))
                    .expect("backend");
            }
            state
        };
        let caps_of = |state: &ConfigState| {
            let cluster_cap = state.clusters["capped"].max_connections_per_backend;
            let mut backends: Vec<(String, Option<u32>)> = state.backends["capped"]
                .iter()
                .map(|backend| (backend.backend_id.to_owned(), backend.max_connections))
                .collect();
            backends.sort();
            (cluster_cap, backends)
        };

        let state = build(Some(8), [None, Some(0), Some(3)]);
        let expected = (
            Some(8),
            vec![
                ("capped-0".to_owned(), None),
                ("capped-1".to_owned(), Some(0)),
                ("capped-2".to_owned(), Some(3)),
            ],
        );
        assert_eq!(caps_of(&state), expected);

        // The saved-state file, as `save_state` / `load_state` use it.
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("maxconn.state");
        let mut file = File::create(&path).expect("the state file");
        state.write_requests_to_file(&mut file).expect("save");
        drop(file);
        let mut saved = Vec::new();
        File::open(&path)
            .and_then(|mut file| file.read_to_end(&mut saved))
            .expect("read back");
        let (remainder, requests) =
            parse_several_requests::<WorkerRequest>(&saved).expect("the file parses");
        assert!(remainder.is_empty());
        let mut loaded = ConfigState::new();
        for request in &requests {
            loaded.dispatch(&request.content).expect("replay");
        }
        assert_eq!(
            caps_of(&loaded),
            expected,
            "the saved state keeps both caps"
        );
        assert!(loaded.diff(&state).is_empty(), "nothing changed on the way");

        // The protobuf initial state a new worker is started from.
        let decoded =
            InitialState::decode(state.produce_initial_state().encode_to_vec().as_slice())
                .expect("the initial state decodes");
        let mut replayed = ConfigState::new();
        for request in &decoded.requests {
            replayed.dispatch(&request.content).expect("replay");
        }
        assert_eq!(caps_of(&replayed), expected, "a new worker gets both caps");

        // A diff carries a change of either cap.
        let cluster_changed = build(None, [None, Some(0), Some(3)]);
        let orders = state.diff(&cluster_changed);
        assert!(
            orders.iter().any(|order| matches!(
                &order.request_type,
                Some(RequestType::AddCluster(cluster))
                    if cluster.max_connections_per_backend.is_none()
            )),
            "a cleared cluster default is re-sent: {orders:?}"
        );
        let backend_changed = build(Some(8), [Some(5), Some(0), Some(3)]);
        let orders = state.diff(&backend_changed);
        assert!(
            orders.iter().any(|order| matches!(
                &order.request_type,
                Some(RequestType::AddBackend(backend))
                    if backend.backend_id == "capped-0" && backend.max_connections == Some(5)
            )),
            "a new backend cap is re-sent: {orders:?}"
        );
        let mut applied = state.clone();
        for order in &orders {
            applied.dispatch(order).expect("the diff applies");
        }
        assert_eq!(caps_of(&applied), caps_of(&backend_changed));
    }
}
