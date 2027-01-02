use std::{
    error,
    fmt::{self, Display},
    fs::File,
    io::{BufReader, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    str::FromStr,
};

use prost::{DecodeError, Message};
use rusty_ulid::Ulid;

use crate::{
    proto::{
        command::{
            AddBackend, ClientAuthMode, ClientAuthPolicy, Cluster, HeaderPredicate,
            HttpsListenerConfig, InitialState, IpAddress, LoadBalancingAlgorithms, LoadMetric,
            PathRuleKind, RedirectPolicy, ReplaceHttpFrontend, Request, RequestHttpFrontend,
            RulePosition, SocketAddress, Uint128, UpdateHttpsListenerConfig, WorkerRequest,
            ip_address, request::RequestType,
        },
        display::format_request_type,
    },
    response::HttpFrontend,
    state::ClusterId,
};

#[derive(thiserror::Error, Debug)]
pub enum RequestError {
    #[error("invalid value {value} for field '{name}'")]
    InvalidValue { name: String, value: i32 },
    #[error("Could not read requests from file: {0}")]
    ReadFile(std::io::Error),
    #[error("Could not decode requests: {0}")]
    Decode(DecodeError),
}

impl Request {
    /// determine to which of the four proxies (HTTP, HTTPS, TCP, UDP) a request is destined
    pub fn get_destinations(&self) -> ProxyDestinations {
        let mut proxy_destination = ProxyDestinations {
            to_http_proxy: false,
            to_https_proxy: false,
            to_tcp_proxy: false,
            to_udp_proxy: false,
        };
        let request_type = match &self.request_type {
            Some(t) => t,
            None => return proxy_destination,
        };

        match request_type {
            RequestType::AddHttpFrontend(_)
            | RequestType::AddHttpFrontendWithSilentClose(_)
            | RequestType::AddHttpFrontendWithAnswer(_)
            | RequestType::AddHttpFrontendWithPriority(_)
            | RequestType::AddHttpFrontendWithExtendedRedirect(_)
            | RequestType::AddHttpFrontendWithWeightedClusters(_)
            | RequestType::ReplaceHttpFrontend(_)
            | RequestType::ReplaceHttpFrontendWithWeightedClusters(_)
            | RequestType::RemoveHttpFrontend(_)
            | RequestType::AddHttpFrontendWithHeaderPredicates(_)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(_) => {
                proxy_destination.to_http_proxy = true
            }

            RequestType::AddHttpsFrontend(_)
            | RequestType::AddHttpsFrontendWithSilentClose(_)
            | RequestType::AddHttpsFrontendWithAnswer(_)
            | RequestType::AddHttpsFrontendWithPriority(_)
            | RequestType::AddHttpsFrontendWithExtendedRedirect(_)
            | RequestType::AddHttpsFrontendWithWeightedClusters(_)
            | RequestType::ReplaceHttpsFrontend(_)
            | RequestType::ReplaceHttpsFrontendWithWeightedClusters(_)
            | RequestType::RemoveHttpsFrontend(_)
            | RequestType::AddHttpsFrontendWithHeaderPredicates(_)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(_)
            | RequestType::AddCertificate(_)
            | RequestType::QueryCertificatesFromWorkers(_)
            | RequestType::ReplaceCertificate(_)
            | RequestType::RemoveCertificate(_) => proxy_destination.to_https_proxy = true,

            RequestType::AddTcpFrontend(_) | RequestType::RemoveTcpFrontend(_) => {
                proxy_destination.to_tcp_proxy = true
            }

            RequestType::AddUdpFrontend(_) | RequestType::RemoveUdpFrontend(_) => {
                proxy_destination.to_udp_proxy = true
            }

            RequestType::AddCluster(_)
            | RequestType::AddClusterWithRequestLatency(_)
            | RequestType::AddBackend(_)
            | RequestType::AddUnixBackend(_)
            | RequestType::RemoveCluster(_)
            | RequestType::RemoveBackend(_)
            | RequestType::SetHealthCheck(_)
            | RequestType::SetProtectedHealthCheck(_)
            | RequestType::RemoveHealthCheck(_)
            | RequestType::SoftStop(_)
            | RequestType::HardStop(_)
            | RequestType::Status(_) => {
                proxy_destination.to_http_proxy = true;
                proxy_destination.to_https_proxy = true;
                proxy_destination.to_tcp_proxy = true;
                proxy_destination.to_udp_proxy = true;
            }

            // handled at worker level prior to this call
            RequestType::ConfigureMetrics(_)
            | RequestType::SetMetricDetail(_)
            | RequestType::QueryMetrics(_)
            | RequestType::Logging(_)
            | RequestType::QueryClustersHashes(_)
            | RequestType::QueryClusterById(_)
            | RequestType::QueryClustersByDomain(_)
            | RequestType::SetMaxConnectionsPerIp(_)
            | RequestType::QueryMaxConnectionsPerIp(_)
            | RequestType::SetMaxConnectionsPerSubnet(_)
            | RequestType::QueryMaxConnectionsPerSubnet(_)
            | RequestType::SetMaxConnectionAttempts(_)
            | RequestType::CloseSessions(_)
            // handled by the worker's protected health check protocol before
            // this call, which only a proxy-bound order reaches
            | RequestType::QueryProtectedHealthCheckSupport(_)
            | RequestType::ProtectedHealthCheckOrder(_) => {}

            // the Add***Listener / Update***Listener and other Listener orders will be
            // handled separately by the notify_proxys function, so we don't give them
            // destinations here
            RequestType::AddHttpsListener(_)
            | RequestType::AddHttpsListenerWithClientAuth(_)
            | RequestType::AddHttpListener(_)
            | RequestType::AddTcpListener(_)
            | RequestType::AddUdpListener(_)
            | RequestType::UpdateHttpListener(_)
            | RequestType::UpdateHttpsListener(_)
            | RequestType::UpdateHttpsListenerWithClientAuth(_)
            | RequestType::UpdateTcpListener(_)
            | RequestType::UpdateUdpListener(_)
            | RequestType::RemoveListener(_)
            | RequestType::ActivateListener(_)
            | RequestType::DeactivateListener(_)
            | RequestType::ReturnListenSockets(_)
            | RequestType::ListenerHandoff(_) => {}

            // These won't ever reach a worker anyway
            RequestType::SaveState(_)
            | RequestType::CountRequests(_)
            | RequestType::QueryCertificatesFromTheState(_)
            | RequestType::QueryHealthChecks(_)
            | RequestType::LoadState(_)
            | RequestType::ListWorkers(_)
            | RequestType::ListFrontends(_)
            | RequestType::ListListeners(_)
            | RequestType::LaunchWorker(_)
            | RequestType::UpgradeMain(_)
            | RequestType::UpgradeWorker(_)
            | RequestType::SubscribeEvents(_)
            | RequestType::ReloadConfiguration(_) => {}
        }

        // POST: HTTP-frontend orders route to the HTTP proxy ONLY, HTTPS /
        // certificate orders to the HTTPS proxy ONLY, and TCP-frontend orders
        // to the TCP proxy ONLY — a frontend order must never fan out across
        // protocol planes (that would double-apply the order). Cluster-wide
        // and broadcast orders (AddCluster, SoftStop, …) legitimately target
        // all three, so we only assert the single-plane exclusivity here.
        debug_assert!(
            !(proxy_destination.to_http_proxy
                && proxy_destination.to_https_proxy
                && proxy_destination.to_tcp_proxy)
                || matches!(
                    self.request_type,
                    Some(
                        RequestType::AddCluster(_)
                            | RequestType::AddClusterWithRequestLatency(_)
                            | RequestType::AddBackend(_)
                            | RequestType::AddUnixBackend(_)
                            | RequestType::RemoveCluster(_)
                            | RequestType::RemoveBackend(_)
                            | RequestType::SetHealthCheck(_)
                            | RequestType::SetProtectedHealthCheck(_)
                            | RequestType::RemoveHealthCheck(_)
                            | RequestType::SoftStop(_)
                            | RequestType::HardStop(_)
                            | RequestType::Status(_)
                    )
                ),
            "only cluster-wide / broadcast orders may target all three proxy planes"
        );
        // POST: a None request_type carries no destination at all.
        debug_assert!(
            self.request_type.is_some()
                || (!proxy_destination.to_http_proxy
                    && !proxy_destination.to_https_proxy
                    && !proxy_destination.to_tcp_proxy),
            "a request without a request_type must have no proxy destination"
        );
        proxy_destination
    }

    /// True if the request is a SoftStop or a HardStop
    pub fn is_a_stop(&self) -> bool {
        matches!(
            self.request_type,
            Some(RequestType::SoftStop(_)) | Some(RequestType::HardStop(_))
        )
    }

    pub fn short_name(&self) -> &str {
        match &self.request_type {
            Some(request_type) => format_request_type(request_type),
            None => "Unallowed",
        }
    }
}

impl WorkerRequest {
    pub fn new(id: String, content: Request) -> Self {
        Self { id, content }
    }
}

impl HttpsListenerConfig {
    /// True when the listener asks for a client certificate.
    ///
    /// Any value other than `CLIENT_AUTH_NONE` counts, including one this
    /// build does not know: it must travel on the verb a pre-mTLS peer
    /// cannot decode, and the worker then rejects it when it builds the
    /// listener.
    pub fn requests_client_auth(&self) -> bool {
        self.client_auth
            .is_some_and(|mode| mode != ClientAuthMode::ClientAuthNone as i32)
    }

    /// The listener's client authentication policy, as a patch would carry it.
    pub fn client_auth_policy(&self) -> ClientAuthPolicy {
        ClientAuthPolicy {
            client_auth: self.client_auth,
            client_ca_certificates: self.client_ca_certificates.clone(),
            client_ca_crls: self.client_ca_crls.clone(),
        }
    }

    /// Replace the client authentication policy with `policy`, all three
    /// fields at once: a CA or CRL the policy leaves out is dropped. The main
    /// process and the workers both apply a patch through this, so their
    /// copies of the listener cannot diverge.
    pub fn apply_client_auth_policy(&mut self, policy: &ClientAuthPolicy) {
        self.client_auth = policy.client_auth;
        self.client_ca_certificates = policy.client_ca_certificates.clone();
        self.client_ca_crls = policy.client_ca_crls.clone();
    }
}

/// Whether the redirect policy of this frontend is one of the two that came
/// after `ANSWER`, `SEE_OTHER` and `TEMPORARY_REDIRECT`
/// (sozu-proxy/sozu#2010). `FOUND` and `PERMANENT_REDIRECT` are not: they keep
/// the verbs they have always travelled on.
fn needs_the_extended_redirect_verb(front: &RequestHttpFrontend) -> bool {
    front.redirect == Some(RedirectPolicy::SeeOther as i32)
        || front.redirect == Some(RedirectPolicy::TemporaryRedirect as i32)
}

impl RequestType {
    /// True for an order on running workers, or a question to them, that
    /// leaves the configuration as it was: a stop, the return of the listen
    /// sockets, the closing of sessions, the log level, the metrics
    /// collection, the process-wide connection limits, and every query.
    ///
    /// `ConfigState::dispatch` (`crates/command/src/state.rs`) accepts such a request
    /// and records nothing of it but one more request received, so that the
    /// main process fans it out to the workers like any order it was sent.
    /// Nothing of it is saved, and it has no place in what is replayed: a
    /// state file describes what to serve, and the main process refuses these
    /// requests in one (`validate_request`, `crates/bin/src/command/requests.rs`).
    /// Before it did, a `HARD_STOP` record in a state file stopped every
    /// worker of the instance that loaded it.
    ///
    /// The match names every request and has no wildcard: a new one does not
    /// compile until it is filed here, as a runtime order or not.
    pub fn is_runtime_only(&self) -> bool {
        match self {
            // Orders on running workers, and questions the workers answer.
            RequestType::Logging(_)
            | RequestType::CountRequests(_)
            | RequestType::Status(_)
            | RequestType::SoftStop(_)
            | RequestType::HardStop(_)
            | RequestType::ReturnListenSockets(_)
            | RequestType::CloseSessions(_)
            | RequestType::ConfigureMetrics(_)
            | RequestType::SetMetricDetail(_)
            | RequestType::SetMaxConnectionsPerIp(_)
            | RequestType::SetMaxConnectionsPerSubnet(_)
            | RequestType::SetMaxConnectionAttempts(_)
            | RequestType::QueryMaxConnectionsPerIp(_)
            | RequestType::QueryMaxConnectionsPerSubnet(_)
            | RequestType::QueryCertificatesFromWorkers(_)
            | RequestType::QueryClusterById(_)
            | RequestType::QueryClustersByDomain(_)
            | RequestType::QueryClustersHashes(_)
            | RequestType::QueryMetrics(_) => true,

            // Configuration, which `ConfigState::dispatch` records.
            RequestType::AddCluster(_)
            | RequestType::AddClusterWithRequestLatency(_)
            | RequestType::RemoveCluster(_)
            | RequestType::AddHttpListener(_)
            | RequestType::AddHttpsListener(_)
            | RequestType::AddHttpsListenerWithClientAuth(_)
            | RequestType::AddTcpListener(_)
            | RequestType::AddUdpListener(_)
            | RequestType::UpdateHttpListener(_)
            | RequestType::UpdateHttpsListener(_)
            | RequestType::UpdateHttpsListenerWithClientAuth(_)
            | RequestType::UpdateTcpListener(_)
            | RequestType::UpdateUdpListener(_)
            | RequestType::RemoveListener(_)
            | RequestType::ActivateListener(_)
            | RequestType::DeactivateListener(_)
            | RequestType::AddHttpFrontend(_)
            | RequestType::AddHttpFrontendWithSilentClose(_)
            | RequestType::AddHttpFrontendWithAnswer(_)
            | RequestType::AddHttpFrontendWithPriority(_)
            | RequestType::AddHttpFrontendWithExtendedRedirect(_)
            | RequestType::AddHttpFrontendWithHeaderPredicates(_)
            | RequestType::AddHttpFrontendWithWeightedClusters(_)
            | RequestType::ReplaceHttpFrontend(_)
            | RequestType::ReplaceHttpFrontendWithWeightedClusters(_)
            | RequestType::RemoveHttpFrontend(_)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(_)
            | RequestType::AddHttpsFrontend(_)
            | RequestType::AddHttpsFrontendWithSilentClose(_)
            | RequestType::AddHttpsFrontendWithAnswer(_)
            | RequestType::AddHttpsFrontendWithPriority(_)
            | RequestType::AddHttpsFrontendWithExtendedRedirect(_)
            | RequestType::AddHttpsFrontendWithHeaderPredicates(_)
            | RequestType::AddHttpsFrontendWithWeightedClusters(_)
            | RequestType::ReplaceHttpsFrontend(_)
            | RequestType::ReplaceHttpsFrontendWithWeightedClusters(_)
            | RequestType::RemoveHttpsFrontend(_)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(_)
            | RequestType::AddTcpFrontend(_)
            | RequestType::RemoveTcpFrontend(_)
            | RequestType::AddUdpFrontend(_)
            | RequestType::RemoveUdpFrontend(_)
            | RequestType::AddCertificate(_)
            | RequestType::ReplaceCertificate(_)
            | RequestType::RemoveCertificate(_)
            | RequestType::AddBackend(_)
            | RequestType::AddUnixBackend(_)
            | RequestType::RemoveBackend(_)
            | RequestType::SetHealthCheck(_)
            | RequestType::SetProtectedHealthCheck(_)
            | RequestType::RemoveHealthCheck(_) => false,

            // Served by the main process, or part of a protocol between it
            // and a worker: `ConfigState::dispatch` refuses them.
            RequestType::SaveState(_)
            | RequestType::LoadState(_)
            | RequestType::ListWorkers(_)
            | RequestType::ListFrontends(_)
            | RequestType::ListListeners(_)
            | RequestType::LaunchWorker(_)
            | RequestType::UpgradeMain(_)
            | RequestType::UpgradeWorker(_)
            | RequestType::SubscribeEvents(_)
            | RequestType::ReloadConfiguration(_)
            | RequestType::QueryCertificatesFromTheState(_)
            | RequestType::QueryHealthChecks(_)
            | RequestType::QueryProtectedHealthCheckSupport(_)
            | RequestType::ProtectedHealthCheckOrder(_)
            | RequestType::ListenerHandoff(_) => false,
        }
    }

    /// The request that adds this HTTPS listener, on the verb its client
    /// authentication policy calls for.
    ///
    /// A listener that asks for a client certificate goes out as
    /// `AddHttpsListenerWithClientAuth`, which a worker or main process that
    /// predates mutual TLS cannot decode, so it fails the request instead of
    /// building the listener without client authentication. Any other
    /// listener keeps `AddHttpsListener`, which every version understands.
    pub fn add_https_listener(listener: HttpsListenerConfig) -> Self {
        if listener.requests_client_auth() {
            RequestType::AddHttpsListenerWithClientAuth(listener)
        } else {
            RequestType::AddHttpsListener(listener)
        }
    }

    /// The request that applies this HTTPS listener patch: a patch that
    /// replaces the client authentication policy goes out as
    /// `UpdateHttpsListenerWithClientAuth`, which a worker that predates the
    /// policy field cannot decode, so it fails the patch instead of keeping
    /// the CA and CRLs it had. Any other patch keeps `UpdateHttpsListener`.
    pub fn update_https_listener(patch: UpdateHttpsListenerConfig) -> Self {
        if patch.client_auth_policy.is_some() {
            RequestType::UpdateHttpsListenerWithClientAuth(patch)
        } else {
            RequestType::UpdateHttpsListener(patch)
        }
    }

    /// The request that adds this backend, on the verb its endpoint calls for.
    ///
    /// A backend with a `unix_path` goes out as `AddUnixBackend`, which a
    /// worker or main process that predates UNIX backends cannot decode: it
    /// sees no known request, so it never registers the backend under its
    /// identity `address` nor dials that over TCP, and it sends no response.
    /// Any other backend keeps `AddBackend`, which every version understands.
    pub fn add_backend(backend: AddBackend) -> Self {
        if backend.unix_path.is_some() {
            RequestType::AddUnixBackend(backend)
        } else {
            RequestType::AddBackend(backend)
        }
    }

    /// The request that adds this cluster, or replaces it, on the verb that its load metric
    /// calls for.
    ///
    /// One that reads `REQUEST_LATENCY` goes out as `AddClusterWithRequestLatency`, which a
    /// worker or main process that predates the value cannot decode: it keeps the cluster it
    /// had and sends no response, rather than compare connections without a word
    /// (sozu-proxy/sozu#676). Any other cluster keeps `AddCluster`, which every version
    /// understands.
    pub fn add_cluster(cluster: Cluster) -> Self {
        if cluster.load_metric == Some(LoadMetric::RequestLatency as i32) {
            RequestType::AddClusterWithRequestLatency(cluster)
        } else {
            RequestType::AddCluster(cluster)
        }
    }

    /// The same request, with a cluster or backend addition, an HTTPS listener
    /// addition or patch, or an HTTP(S) frontend addition, replacement or removal
    /// moved to the verb [`RequestType::add_cluster`], [`RequestType::add_backend`],
    /// [`RequestType::add_https_listener`],
    /// [`RequestType::update_https_listener`],
    /// [`RequestType::add_http_frontend`],
    /// [`RequestType::replace_http_frontend`],
    /// [`RequestType::remove_http_frontend`],
    /// [`RequestType::add_https_frontend`],
    /// [`RequestType::replace_https_frontend`] or
    /// [`RequestType::remove_https_frontend`] picks for it. Every other
    /// request is returned unchanged.
    ///
    /// The main process applies this to every request it fans out to the
    /// workers, so a client that sends client authentication or a `unix_path`
    /// on a historical verb cannot get it silently dropped by a worker that
    /// predates it.
    pub fn into_canonical(self) -> Self {
        match self {
            RequestType::AddCluster(cluster)
            | RequestType::AddClusterWithRequestLatency(cluster) => {
                RequestType::add_cluster(cluster)
            }
            RequestType::AddBackend(backend) | RequestType::AddUnixBackend(backend) => {
                RequestType::add_backend(backend)
            }
            RequestType::AddHttpsListener(listener)
            | RequestType::AddHttpsListenerWithClientAuth(listener) => {
                RequestType::add_https_listener(listener)
            }
            RequestType::UpdateHttpsListener(patch)
            | RequestType::UpdateHttpsListenerWithClientAuth(patch) => {
                RequestType::update_https_listener(patch)
            }
            RequestType::AddHttpFrontend(front)
            | RequestType::AddHttpFrontendWithSilentClose(front)
            | RequestType::AddHttpFrontendWithAnswer(front)
            | RequestType::AddHttpFrontendWithPriority(front)
            | RequestType::AddHttpFrontendWithExtendedRedirect(front)
            | RequestType::AddHttpFrontendWithWeightedClusters(front)
            | RequestType::AddHttpFrontendWithHeaderPredicates(front) => {
                RequestType::add_http_frontend(front)
            }
            RequestType::ReplaceHttpFrontend(replace)
            | RequestType::ReplaceHttpFrontendWithWeightedClusters(replace) => {
                RequestType::replace_http_frontend(replace)
            }
            RequestType::RemoveHttpFrontend(front)
            | RequestType::RemoveHttpFrontendWithHeaderPredicates(front) => {
                RequestType::remove_http_frontend(front)
            }
            RequestType::AddHttpsFrontend(front)
            | RequestType::AddHttpsFrontendWithSilentClose(front)
            | RequestType::AddHttpsFrontendWithAnswer(front)
            | RequestType::AddHttpsFrontendWithPriority(front)
            | RequestType::AddHttpsFrontendWithExtendedRedirect(front)
            | RequestType::AddHttpsFrontendWithWeightedClusters(front)
            | RequestType::AddHttpsFrontendWithHeaderPredicates(front) => {
                RequestType::add_https_frontend(front)
            }
            RequestType::ReplaceHttpsFrontend(replace)
            | RequestType::ReplaceHttpsFrontendWithWeightedClusters(replace) => {
                RequestType::replace_https_frontend(replace)
            }
            RequestType::RemoveHttpsFrontend(front)
            | RequestType::RemoveHttpsFrontendWithHeaderPredicates(front) => {
                RequestType::remove_https_frontend(front)
            }
            other => other,
        }
    }

    /// The request that adds this HTTP frontend, on the verb it calls for.
    ///
    /// A frontend that shares its requests between several clusters goes out as
    /// `AddHttpFrontendWithWeightedClusters`, whatever else it carries: a worker
    /// that predates `weighted_clusters` skips the field on every other verb and
    /// installs a frontend without a cluster, which answers 401 to all its
    /// requests. It cannot decode this verb, so it fails the request instead,
    /// and a worker that decodes it knows every other field
    /// (sozu-proxy/sozu#2009).
    ///
    /// Otherwise a frontend whose policy is `SEE_OTHER` or `TEMPORARY_REDIRECT` goes out
    /// as `AddHttpFrontendWithExtendedRedirect`, whatever else it carries: a
    /// worker that predates these policies would accept it on any verb it
    /// knows, the priority one included, and resolve the unknown policy to
    /// `FORWARD`. It cannot decode this verb, so it fails the request instead.
    /// A worker that decodes it knows priorities too (sozu-proxy/sozu#2010).
    ///
    /// Otherwise a frontend with a priority other than 0 goes out as
    /// `AddHttpFrontendWithPriority`, whatever else it carries: a worker that
    /// predates the field skips it on every other verb and ranks the route as
    /// if it had none, so an open rule can answer for the protected one it
    /// overlaps. It cannot decode this verb, so it fails the request instead
    /// (sozu-proxy/sozu#1963).
    ///
    /// Otherwise a frontend whose redirect policy is `ANSWER` goes out as
    /// `AddHttpFrontendWithAnswer`, with or without header predicates: a
    /// worker that predates the policy cannot decode it, so it fails the
    /// request instead of resolving the unknown policy to `FORWARD`, and a
    /// worker that knows header predicates but not `ANSWER` would accept the
    /// header-predicate verb and forward (sozu-proxy/sozu#1962). Otherwise a
    /// frontend with header predicates goes out as
    /// `AddHttpFrontendWithHeaderPredicates`, which a worker that predates
    /// header routing cannot decode, so it fails the request instead of
    /// installing the frontend without its guard. Otherwise a frontend whose
    /// redirect policy is `SILENT_CLOSE` goes out as
    /// `AddHttpFrontendWithSilentClose`, which a worker that predates the
    /// policy cannot decode, so it fails the request instead of resolving the
    /// unknown policy to `FORWARD` and forwarding the traffic. Any other
    /// frontend keeps `AddHttpFrontend`, which every version understands.
    pub fn add_http_frontend(front: RequestHttpFrontend) -> Self {
        if !front.weighted_clusters.is_empty() {
            RequestType::AddHttpFrontendWithWeightedClusters(front)
        } else if needs_the_extended_redirect_verb(&front) {
            RequestType::AddHttpFrontendWithExtendedRedirect(front)
        } else if front.has_priority() {
            RequestType::AddHttpFrontendWithPriority(front)
        } else if front.redirect == Some(RedirectPolicy::Answer as i32) {
            RequestType::AddHttpFrontendWithAnswer(front)
        } else if !front.header_predicates.is_empty() {
            RequestType::AddHttpFrontendWithHeaderPredicates(front)
        } else if front.redirect == Some(RedirectPolicy::SilentClose as i32) {
            RequestType::AddHttpFrontendWithSilentClose(front)
        } else {
            RequestType::AddHttpFrontend(front)
        }
    }

    /// As [`RequestType::add_http_frontend`], for the removal. An old worker
    /// would otherwise remove the unpredicated sibling sharing the key.
    pub fn remove_http_frontend(front: RequestHttpFrontend) -> Self {
        if front.header_predicates.is_empty() {
            RequestType::RemoveHttpFrontend(front)
        } else {
            RequestType::RemoveHttpFrontendWithHeaderPredicates(front)
        }
    }

    /// As [`RequestType::add_http_frontend`], for an HTTPS frontend.
    pub fn add_https_frontend(front: RequestHttpFrontend) -> Self {
        if !front.weighted_clusters.is_empty() {
            RequestType::AddHttpsFrontendWithWeightedClusters(front)
        } else if needs_the_extended_redirect_verb(&front) {
            RequestType::AddHttpsFrontendWithExtendedRedirect(front)
        } else if front.has_priority() {
            RequestType::AddHttpsFrontendWithPriority(front)
        } else if front.redirect == Some(RedirectPolicy::Answer as i32) {
            RequestType::AddHttpsFrontendWithAnswer(front)
        } else if !front.header_predicates.is_empty() {
            RequestType::AddHttpsFrontendWithHeaderPredicates(front)
        } else if front.redirect == Some(RedirectPolicy::SilentClose as i32) {
            RequestType::AddHttpsFrontendWithSilentClose(front)
        } else {
            RequestType::AddHttpsFrontend(front)
        }
    }

    /// As [`RequestType::remove_http_frontend`], for an HTTPS frontend.
    pub fn remove_https_frontend(front: RequestHttpFrontend) -> Self {
        if front.header_predicates.is_empty() {
            RequestType::RemoveHttpsFrontend(front)
        } else {
            RequestType::RemoveHttpsFrontendWithHeaderPredicates(front)
        }
    }

    /// The request that puts this HTTP frontend in place of the one it names.
    ///
    /// A frontend that shares its requests between several clusters goes out as
    /// `ReplaceHttpFrontendWithWeightedClusters`: a worker that decodes
    /// `ReplaceHttpFrontend` may predate `weighted_clusters`, and would put a
    /// frontend that answers 401 in place of one that serves
    /// (sozu-proxy/sozu#2009). Any other frontend keeps `ReplaceHttpFrontend`.
    pub fn replace_http_frontend(replace: ReplaceHttpFrontend) -> Self {
        if replace.frontend.weighted_clusters.is_empty() {
            RequestType::ReplaceHttpFrontend(replace)
        } else {
            RequestType::ReplaceHttpFrontendWithWeightedClusters(replace)
        }
    }

    /// As [`RequestType::replace_http_frontend`], for an HTTPS frontend.
    pub fn replace_https_frontend(replace: ReplaceHttpFrontend) -> Self {
        if replace.frontend.weighted_clusters.is_empty() {
            RequestType::ReplaceHttpsFrontend(replace)
        } else {
            RequestType::ReplaceHttpsFrontendWithWeightedClusters(replace)
        }
    }
}

impl Request {
    /// [`RequestType::into_canonical`] applied to the request type.
    pub fn into_canonical(self) -> Self {
        Request {
            request_type: self.request_type.map(RequestType::into_canonical),
        }
    }
}

impl fmt::Display for WorkerRequest {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}-{:?}", self.id, self.content)
    }
}

pub fn read_initial_state_from_file(file: &mut File) -> Result<InitialState, RequestError> {
    let mut buf_reader = BufReader::new(file);
    read_initial_state(&mut buf_reader)
}

pub fn read_initial_state<R: Read>(reader: &mut R) -> Result<InitialState, RequestError> {
    let mut buffer = Vec::new();
    reader
        .read_to_end(&mut buffer)
        .map_err(RequestError::ReadFile)?;

    InitialState::decode(&buffer[..]).map_err(RequestError::Decode)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProxyDestinations {
    pub to_http_proxy: bool,
    pub to_https_proxy: bool,
    pub to_tcp_proxy: bool,
    pub to_udp_proxy: bool,
}

impl RequestHttpFrontend {
    /// Whether this frontend asks for a priority other than the default, 0.
    /// An explicit 0 ranks like an absent priority, so it keeps the verb and
    /// the state every version understands (sozu-proxy/sozu#1963).
    fn has_priority(&self) -> bool {
        self.priority.unwrap_or_default() != 0
    }

    /// convert a requested frontend to a usable one by parsing its address
    pub fn to_frontend(self) -> Result<HttpFrontend, RequestError> {
        let requested_hostname = self.hostname.clone();
        let requested_cluster_id = self.cluster_id.clone();
        // An explicit 0 is stored as absent: the two spellings are one
        // frontend, equal in a diff and in the hash of the state.
        let priority = self.priority.filter(|priority| *priority != 0);
        let frontend = HttpFrontend {
            address: self.address.into(),
            cluster_id: self.cluster_id.map(ClusterId::from),
            hostname: self.hostname,
            path: self.path,
            method: self.method,
            position: RulePosition::try_from(self.position).map_err(|_| {
                RequestError::InvalidValue {
                    name: "position".to_string(),
                    value: self.position,
                }
            })?,
            tags: Some(self.tags),
            redirect: self.redirect,
            redirect_scheme: self.redirect_scheme,
            redirect_template: self.redirect_template,
            rewrite_host: self.rewrite_host,
            rewrite_path: self.rewrite_path,
            rewrite_port: self.rewrite_port,
            required_auth: self.required_auth,
            headers: self.headers,
            hsts: self.hsts,
            header_predicates: self.header_predicates,
            answer_status: self.answer_status,
            priority,
            weighted_clusters: self.weighted_clusters,
        };

        // POST: routing identity (hostname + cluster_id) is carried through
        // unchanged — only the address is reparsed and the position is mapped
        // through the proto enum. A frontend whose hostname or cluster shifted
        // here would route traffic to the wrong place.
        debug_assert_eq!(
            frontend.hostname, requested_hostname,
            "hostname must survive the frontend conversion"
        );
        debug_assert_eq!(
            frontend.cluster_id.as_deref(),
            requested_cluster_id.as_deref(),
            "cluster_id must survive the frontend conversion"
        );
        debug_assert_ne!(
            frontend.priority,
            Some(0),
            "a stored frontend spells the default priority one way"
        );
        Ok(frontend)
    }
}

/// `predicates` as the route key spells them: names in lower case, sorted,
/// without a duplicate.
pub(crate) fn normalized_predicates(
    predicates: &[HeaderPredicate],
) -> Vec<(String, i32, Option<&str>)> {
    let mut normalized: Vec<_> = predicates
        .iter()
        .map(|predicate| {
            (
                predicate.name.to_ascii_lowercase(),
                predicate.kind,
                predicate.value.as_deref(),
            )
        })
        .collect();
    normalized.sort();
    normalized.dedup();
    normalized
}

impl Display for RequestHttpFrontend {
    /// Used to create a unique summary of the frontend, used as a key in maps
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match &PathRuleKind::try_from(self.path.kind) {
            Ok(PathRuleKind::Prefix) => {
                format!("{};{};P{}", self.address, self.hostname, self.path.value)
            }
            Ok(PathRuleKind::Regex) => {
                format!("{};{};R{}", self.address, self.hostname, self.path.value)
            }
            Ok(PathRuleKind::Equals) => {
                format!("{};{};={}", self.address, self.hostname, self.path.value)
            }
            // Its own key letter: a `REGEX` and a `REGEX_PATH` frontend with
            // the same pattern route differently and must not collide in
            // `ConfigState` (sozu-proxy/sozu#1909).
            Ok(PathRuleKind::RegexPath) => {
                format!("{};{};Q{}", self.address, self.hostname, self.path.value)
            }
            // Its own key letter too: an `EQUALS` and an `EQUALS_PATH`
            // frontend on one value answer a request with a query string
            // differently, so both may be declared side by side.
            Ok(PathRuleKind::EqualsPath) => {
                format!("{};{};E{}", self.address, self.hostname, self.path.value)
            }
            Err(e) => format!("Wrong variant of PathRuleKind: {e}"),
        };

        match &self.method {
            Some(method) => write!(f, "{s};{method}")?,
            None => write!(f, "{s}")?,
        }

        // Header predicates are part of the frontend's identity
        // (sozu-proxy/sozu#1253): a canary frontend that differs from its
        // base only by a predicate must not collide with it in
        // `ConfigState`. Nothing is appended without predicates, so every
        // pre-existing key is unchanged. Names compare case-insensitively
        // and the list is a conjunction, so the key lowercases names and
        // sorts and deduplicates entries, as the router does: two spellings of one rule share one key. Values
        // are `Debug`-quoted so a `"` or `;` inside one cannot forge a
        // boundary.
        if !self.header_predicates.is_empty() {
            for (name, kind, value) in normalized_predicates(&self.header_predicates) {
                write!(f, ";H{kind}:{name:?}")?;
                if let Some(value) = value {
                    write!(f, "={value:?}")?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct ParseErrorLoadBalancing;

impl fmt::Display for ParseErrorLoadBalancing {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Cannot find the load balancing policy asked")
    }
}

impl error::Error for ParseErrorLoadBalancing {
    fn description(&self) -> &str {
        "Cannot find the load balancing policy asked"
    }

    fn cause(&self) -> Option<&dyn error::Error> {
        None
    }
}

impl FromStr for LoadBalancingAlgorithms {
    type Err = ParseErrorLoadBalancing;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "round_robin" => Ok(LoadBalancingAlgorithms::RoundRobin),
            "random" => Ok(LoadBalancingAlgorithms::Random),
            "power_of_two" => Ok(LoadBalancingAlgorithms::PowerOfTwo),
            "least_loaded" => Ok(LoadBalancingAlgorithms::LeastLoaded),
            "hrw" => Ok(LoadBalancingAlgorithms::Hrw),
            "maglev" => Ok(LoadBalancingAlgorithms::Maglev),
            _ => Err(ParseErrorLoadBalancing {}),
        }
    }
}

impl SocketAddress {
    pub fn new_v4(a: u8, b: u8, c: u8, d: u8, port: u16) -> Self {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(a, b, c, d)), port).into()
    }
}

impl From<SocketAddr> for SocketAddress {
    fn from(socket_addr: SocketAddr) -> SocketAddress {
        let ip_inner = match socket_addr {
            SocketAddr::V4(ip_v4_addr) => ip_address::Inner::V4(u32::from(*ip_v4_addr.ip())),
            SocketAddr::V6(ip_v6_addr) => {
                ip_address::Inner::V6(Uint128::from(u128::from(*ip_v6_addr.ip())))
            }
        };

        let encoded = SocketAddress {
            port: socket_addr.port() as u32,
            ip: IpAddress {
                inner: Some(ip_inner),
            },
        };

        // POST: the port widens losslessly (u16 → u32) and the proto address
        // family matches the source family — a V4 SocketAddr must never encode
        // as a V6 inner and vice versa, or the reverse `From` would synthesize
        // the wrong address.
        debug_assert_eq!(
            encoded.port,
            socket_addr.port() as u32,
            "port must round-trip losslessly into the proto"
        );
        debug_assert_eq!(
            matches!(encoded.ip.inner, Some(ip_address::Inner::V4(_))),
            socket_addr.is_ipv4(),
            "proto IP family must match the source SocketAddr family"
        );
        encoded
    }
}

impl From<SocketAddress> for SocketAddr {
    fn from(socket_address: SocketAddress) -> Self {
        // PRE: a wire-sourced proto port may exceed u16::MAX (16-bit on the
        // wire is carried as a 32-bit field). This is peer/config input, so we
        // narrow rather than panic; the debug_assert only guards our *own*
        // encoders, which never emit an out-of-range port.
        debug_assert!(
            socket_address.port <= u16::MAX as u32,
            "self-encoded proto port must fit in a u16"
        );
        let had_inner = socket_address.ip.inner.is_some();
        let port = socket_address.port as u16;

        let ip = match socket_address.ip.inner {
            Some(inner) => match inner {
                ip_address::Inner::V4(v4_value) => IpAddr::V4(Ipv4Addr::from(v4_value)),
                ip_address::Inner::V6(v6_value) => IpAddr::V6(Ipv6Addr::from(u128::from(v6_value))),
            },
            None => IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), // should never happen
        };

        let decoded = SocketAddr::new(ip, port);
        // POST: a self-encoded proto address always carries an inner IP, so the
        // unspecified-V4 fallback is only ever reached on malformed peer input.
        debug_assert!(
            had_inner || decoded.ip() == IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            "missing inner IP must decode to the unspecified-V4 sentinel"
        );
        decoded
    }
}

impl From<Uint128> for u128 {
    fn from(value: Uint128) -> Self {
        let combined = value.low as u128 | ((value.high as u128) << 64);
        // POST: the two 64-bit halves occupy disjoint bit ranges, so the low
        // half is recoverable as the bottom 64 bits and the high half as the
        // top 64 bits — the pack is bijective.
        debug_assert_eq!(
            combined as u64, value.low,
            "low half must be the bottom 64 bits"
        );
        debug_assert_eq!(
            (combined >> 64) as u64,
            value.high,
            "high half must be the top 64 bits"
        );
        combined
    }
}

impl From<u128> for Uint128 {
    fn from(value: u128) -> Self {
        let low = value as u64;
        let high = (value >> 64) as u64;
        let packed = Uint128 { low, high };
        // POST: splitting then recombining reproduces the original u128 — the
        // split-into-halves and join-from-halves operations are mutual
        // inverses (no bit is lost or duplicated).
        debug_assert_eq!(
            u128::from(Uint128 {
                low: packed.low,
                high: packed.high
            }),
            value,
            "u128 → Uint128 → u128 must round-trip"
        );
        packed
    }
}

impl From<i128> for Uint128 {
    fn from(value: i128) -> Self {
        Uint128::from(value as u128)
    }
}

impl From<Ulid> for Uint128 {
    fn from(value: Ulid) -> Self {
        let (low, high) = value.into();
        let packed = Uint128 { low, high };
        // POST: the (low, high) tuple is carried verbatim into the proto, so
        // re-reading it reconstructs the same Ulid — the encoding loses no bits.
        debug_assert_eq!(
            Ulid::from((packed.low, packed.high)),
            value,
            "Ulid → Uint128 must preserve all 128 bits"
        );
        packed
    }
}

impl From<Uint128> for Ulid {
    fn from(value: Uint128) -> Self {
        let Uint128 { low, high } = value;
        let ulid = Ulid::from((low, high));
        // POST: the decode is the exact inverse of the encode above — the same
        // halves go back out, so Uint128 → Ulid → Uint128 round-trips.
        debug_assert_eq!(
            Uint128::from(ulid),
            value,
            "Uint128 → Ulid must preserve all 128 bits"
        );
        ulid
    }
}

#[cfg(test)]
mod tests {
    use prost::Message;

    use super::*;
    use crate::proto::command::{HeaderMatchKind, HeaderPredicate, PathRule, ReplaceHttpFrontend};

    fn https_listener(client_auth: Option<i32>) -> HttpsListenerConfig {
        HttpsListenerConfig {
            address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
            client_auth,
            client_ca_certificates: vec!["CLIENT CA PEM".to_owned()],
            ..Default::default()
        }
    }

    const NONE: i32 = ClientAuthMode::ClientAuthNone as i32;
    const OPTIONAL: i32 = ClientAuthMode::ClientAuthOptional as i32;
    const REQUIRED: i32 = ClientAuthMode::ClientAuthRequired as i32;

    #[test]
    fn add_https_listener_picks_the_verb_from_the_client_auth_mode() {
        for client_auth in [None, Some(NONE)] {
            assert!(
                matches!(
                    RequestType::add_https_listener(https_listener(client_auth)),
                    RequestType::AddHttpsListener(_)
                ),
                "a listener without client auth ({client_auth:?}) keeps the verb every worker decodes"
            );
        }
        // 999 names no mode: it must not travel on the verb an old worker
        // would decode and silently strip, the worker rejects it at build.
        for client_auth in [Some(OPTIONAL), Some(REQUIRED), Some(999)] {
            assert!(
                matches!(
                    RequestType::add_https_listener(https_listener(client_auth)),
                    RequestType::AddHttpsListenerWithClientAuth(_)
                ),
                "a listener asking for a client certificate ({client_auth:?}) needs the mTLS verb"
            );
        }
    }

    /// A worker that predates `RedirectPolicy::SilentClose` resolves the
    /// unknown enum value to `Forward` and would forward the traffic, so a
    /// silent-close frontend must leave on a verb such a worker cannot decode.
    #[test]
    fn silent_close_frontends_travel_on_their_own_verb() {
        let front = |redirect: Option<RedirectPolicy>| RequestHttpFrontend {
            hostname: "example.com".to_owned(),
            redirect: redirect.map(|policy| policy as i32),
            ..Default::default()
        };
        let silent = front(Some(RedirectPolicy::SilentClose));
        assert_eq!(
            RequestType::AddHttpFrontend(silent.clone()).into_canonical(),
            RequestType::AddHttpFrontendWithSilentClose(silent.clone()),
            "silent close sent on the historical verb must be moved to its own verb"
        );
        assert_eq!(
            RequestType::AddHttpsFrontend(silent.clone()).into_canonical(),
            RequestType::AddHttpsFrontendWithSilentClose(silent.clone()),
        );
        for policy in [
            None,
            Some(RedirectPolicy::Forward),
            Some(RedirectPolicy::Unauthorized),
        ] {
            let plain = front(policy);
            assert_eq!(
                RequestType::AddHttpFrontendWithSilentClose(plain.clone()).into_canonical(),
                RequestType::AddHttpFrontend(plain.clone()),
                "a frontend that is not silent close keeps the verb every worker decodes"
            );
            assert_eq!(
                RequestType::AddHttpsFrontendWithSilentClose(plain.clone()).into_canonical(),
                RequestType::AddHttpsFrontend(plain),
            );
        }
    }

    /// The silent-close verbs sit on tags 70 and 71. Tags 66-69 belong to
    /// the header-predicate verbs and 72 to `AddUnixBackend`, and a
    /// worker that predates these tags sees an unknown `oneof` member, so the
    /// request carries no route there instead of a forwarding one.
    #[test]
    fn silent_close_verbs_use_their_allocated_wire_tags() {
        // A 2.3.1 worker drops the silent-close verbs as unknown members and
        // keeps decoding the historical verbs of a non-silent frontend.
        let silent = RequestHttpFrontend {
            hostname: "example.com".to_owned(),
            redirect: Some(RedirectPolicy::SilentClose as i32),
            ..Default::default()
        };
        assert_eq!(
            decode_on_a_legacy_worker(RequestType::add_http_frontend(silent.clone())),
            None
        );
        assert_eq!(
            decode_on_a_legacy_worker(RequestType::add_https_frontend(silent.clone())),
            None
        );
        let plain = RequestHttpFrontend {
            redirect: Some(RedirectPolicy::Forward as i32),
            ..silent
        };
        assert_eq!(
            decode_on_a_legacy_worker(RequestType::add_http_frontend(plain.clone())),
            Some(LegacyRequestType::AddHttpFrontend(plain.clone()))
        );
        assert_eq!(
            decode_on_a_legacy_worker(RequestType::add_https_frontend(plain.clone())),
            Some(LegacyRequestType::AddHttpsFrontend(plain))
        );

        let front = RequestHttpFrontend {
            hostname: "example.com".to_owned(),
            redirect: Some(RedirectPolicy::SilentClose as i32),
            ..Default::default()
        };
        let encode = |request_type| {
            Request {
                request_type: Some(request_type),
            }
            .encode_to_vec()
        };
        // key = (tag << 3) | length-delimited(2), as a varint
        assert_eq!(
            &encode(RequestType::AddHttpFrontendWithSilentClose(front.clone()))[..2],
            &[0xB2, 0x04],
            "tag 70"
        );
        assert_eq!(
            &encode(RequestType::AddHttpsFrontendWithSilentClose(front.clone()))[..2],
            &[0xBA, 0x04],
            "tag 71"
        );
        // the legacy verbs keep their historical tags
        let legacy = encode(RequestType::AddHttpFrontend(front));
        assert_ne!(&legacy[..2], &[0xB2, 0x04]);
    }

    /// A worker that predates `RedirectPolicy::Answer` resolves the unknown
    /// enum value to `Forward` and would forward the traffic, so an answer
    /// frontend leaves on a verb such a worker cannot decode, header
    /// predicates or not (sozu-proxy/sozu#1962).
    #[test]
    fn answer_frontends_travel_on_their_own_verb() {
        let front = |redirect: Option<RedirectPolicy>, predicates: bool| RequestHttpFrontend {
            hostname: "example.com".to_owned(),
            redirect: redirect.map(|policy| policy as i32),
            answer_status: (redirect == Some(RedirectPolicy::Answer)).then_some(500),
            header_predicates: if predicates {
                vec![HeaderPredicate {
                    name: "x-canary".to_owned(),
                    kind: HeaderMatchKind::Present as i32,
                    value: None,
                }]
            } else {
                Vec::new()
            },
            ..Default::default()
        };
        for predicates in [false, true] {
            let answer = front(Some(RedirectPolicy::Answer), predicates);
            for historical in [
                RequestType::AddHttpFrontend(answer.clone()),
                RequestType::AddHttpFrontendWithSilentClose(answer.clone()),
                RequestType::AddHttpFrontendWithHeaderPredicates(answer.clone()),
                RequestType::AddHttpFrontendWithAnswer(answer.clone()),
            ] {
                assert_eq!(
                    historical.into_canonical(),
                    RequestType::AddHttpFrontendWithAnswer(answer.clone()),
                    "an answer frontend (predicates: {predicates}) must move to its own verb"
                );
            }
            for historical in [
                RequestType::AddHttpsFrontend(answer.clone()),
                RequestType::AddHttpsFrontendWithSilentClose(answer.clone()),
                RequestType::AddHttpsFrontendWithHeaderPredicates(answer.clone()),
                RequestType::AddHttpsFrontendWithAnswer(answer.clone()),
            ] {
                assert_eq!(
                    historical.into_canonical(),
                    RequestType::AddHttpsFrontendWithAnswer(answer.clone()),
                    "an HTTPS answer frontend (predicates: {predicates}) must move to its own verb"
                );
            }
        }
        // Negative space: a frontend that is not an answer leaves the answer
        // verb for the one its other fields call for.
        let plain = front(Some(RedirectPolicy::Forward), false);
        assert_eq!(
            RequestType::AddHttpFrontendWithAnswer(plain.clone()).into_canonical(),
            RequestType::AddHttpFrontend(plain.clone()),
        );
        assert_eq!(
            RequestType::AddHttpsFrontendWithAnswer(plain.clone()).into_canonical(),
            RequestType::AddHttpsFrontend(plain),
        );
        let silent = front(Some(RedirectPolicy::SilentClose), false);
        assert_eq!(
            RequestType::AddHttpFrontendWithAnswer(silent.clone()).into_canonical(),
            RequestType::AddHttpFrontendWithSilentClose(silent),
        );
        let guarded = front(None, true);
        assert_eq!(
            RequestType::AddHttpsFrontendWithAnswer(guarded.clone()).into_canonical(),
            RequestType::AddHttpsFrontendWithHeaderPredicates(guarded),
        );
    }

    /// The answer verbs sit on tags 77 and 78, after every verb a released
    /// worker knows.
    #[test]
    fn answer_verbs_use_their_allocated_wire_tags() {
        let front = RequestHttpFrontend {
            hostname: "example.com".to_owned(),
            redirect: Some(RedirectPolicy::Answer as i32),
            answer_status: Some(500),
            ..Default::default()
        };
        let encode = |request_type| {
            Request {
                request_type: Some(request_type),
            }
            .encode_to_vec()
        };
        // key = (tag << 3) | length-delimited(2), as a varint
        assert_eq!(
            &encode(RequestType::AddHttpFrontendWithAnswer(front.clone()))[..2],
            &[0xEA, 0x04],
            "tag 77"
        );
        assert_eq!(
            &encode(RequestType::AddHttpsFrontendWithAnswer(front))[..2],
            &[0xF2, 0x04],
            "tag 78"
        );
    }

    /// The `Request` schema of a worker that knows header predicates and
    /// silent close but predates `RedirectPolicy::Answer`: every frontend
    /// verb up to tag 71, none of 77 and 78.
    #[derive(Clone, PartialEq, Message)]
    struct PredicateAwareWorkerRequest {
        #[prost(string, tag = "1")]
        id: String,
        #[prost(message, optional, tag = "2")]
        content: Option<PredicateAwareRequest>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct PredicateAwareRequest {
        #[prost(oneof = "PredicateAwareRequestType", tags = "15, 17, 66, 68, 70, 71")]
        request_type: Option<PredicateAwareRequestType>,
    }

    // The variants mirror the names of the real verbs they decode.
    #[allow(clippy::enum_variant_names)]
    #[derive(Clone, PartialEq, prost::Oneof)]
    enum PredicateAwareRequestType {
        #[prost(message, tag = "15")]
        AddHttpFrontend(RequestHttpFrontend),
        #[prost(message, tag = "17")]
        AddHttpsFrontend(RequestHttpFrontend),
        #[prost(message, tag = "66")]
        AddHttpFrontendWithHeaderPredicates(RequestHttpFrontend),
        #[prost(message, tag = "68")]
        AddHttpsFrontendWithHeaderPredicates(RequestHttpFrontend),
        #[prost(message, tag = "70")]
        AddHttpFrontendWithSilentClose(RequestHttpFrontend),
        #[prost(message, tag = "71")]
        AddHttpsFrontendWithSilentClose(RequestHttpFrontend),
    }

    fn decode_on_a_predicate_aware_worker(
        request: RequestType,
    ) -> Option<PredicateAwareRequestType> {
        let bytes = WorkerRequest::new("ID-2".to_owned(), request.into()).encode_to_vec();
        PredicateAwareWorkerRequest::decode(bytes.as_slice())
            .expect("the worker decodes the envelope of every request")
            .content
            .expect("the envelope always carries a request")
            .request_type
    }

    /// A worker that knows header predicates but not `ANSWER` must not be
    /// able to install an answer frontend at all: on the header-predicate
    /// verb it would read the unknown policy as `FORWARD`. Holds with and
    /// without predicates, for HTTP and HTTPS (sozu-proxy/sozu#1962).
    #[test]
    fn a_worker_that_predates_answer_cannot_decode_an_answer_frontend() {
        for predicates in [
            Vec::new(),
            vec![HeaderPredicate {
                name: "x-canary".to_owned(),
                kind: HeaderMatchKind::Present as i32,
                value: None,
            }],
        ] {
            let answer = RequestHttpFrontend {
                hostname: "example.com".to_owned(),
                redirect: Some(RedirectPolicy::Answer as i32),
                answer_status: Some(500),
                header_predicates: predicates.clone(),
                ..Default::default()
            };
            // The failure mode the verbs exist for: on the header-predicate
            // verb, the worker sees a predicated frontend it would install.
            if !predicates.is_empty() {
                assert!(
                    matches!(
                        decode_on_a_predicate_aware_worker(
                            RequestType::AddHttpFrontendWithHeaderPredicates(answer.clone())
                        ),
                        Some(PredicateAwareRequestType::AddHttpFrontendWithHeaderPredicates(_))
                    ),
                    "precondition: the header-predicate verb decodes on that worker"
                );
            }
            assert_eq!(
                decode_on_a_predicate_aware_worker(RequestType::add_http_frontend(answer.clone())),
                None,
                "an HTTP answer frontend must be undecodable by a worker that predates it"
            );
            assert_eq!(
                decode_on_a_predicate_aware_worker(RequestType::add_https_frontend(answer.clone())),
                None,
                "an HTTPS answer frontend must be undecodable by a worker that predates it"
            );
            assert_eq!(
                decode_on_a_legacy_worker(RequestType::add_http_frontend(answer)),
                None,
                "nor by a worker that predates header predicates"
            );
        }
        // Positive space: a forwarding predicated frontend stays readable.
        let guarded = RequestHttpFrontend {
            hostname: "example.com".to_owned(),
            header_predicates: vec![HeaderPredicate {
                name: "x-canary".to_owned(),
                kind: HeaderMatchKind::Present as i32,
                value: None,
            }],
            ..Default::default()
        };
        assert!(matches!(
            decode_on_a_predicate_aware_worker(RequestType::add_http_frontend(guarded)),
            Some(PredicateAwareRequestType::AddHttpFrontendWithHeaderPredicates(_))
        ));
    }

    /// A frontend with `priority`, and with the predicates, the redirect
    /// policy and the answer status that call for the other add verbs.
    fn prioritised(
        priority: Option<i32>,
        predicates: bool,
        redirect: Option<RedirectPolicy>,
    ) -> RequestHttpFrontend {
        RequestHttpFrontend {
            address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
            hostname: "example.com".to_owned(),
            redirect: redirect.map(|policy| policy as i32),
            answer_status: (redirect == Some(RedirectPolicy::Answer)).then_some(500),
            header_predicates: if predicates {
                vec![HeaderPredicate {
                    name: "x-canary".to_owned(),
                    kind: HeaderMatchKind::Present as i32,
                    value: None,
                }]
            } else {
                Vec::new()
            },
            priority,
            ..Default::default()
        }
    }

    /// Every combination of predicates and redirect policy that chooses an add
    /// verb: predicates or none, then no policy, silent close or answer.
    const OTHER_VERB_CHOICES: [(bool, Option<RedirectPolicy>); 6] = [
        (false, None),
        (false, Some(RedirectPolicy::SilentClose)),
        (false, Some(RedirectPolicy::Answer)),
        (true, None),
        (true, Some(RedirectPolicy::SilentClose)),
        (true, Some(RedirectPolicy::Answer)),
    ];

    /// `front` on each verb that adds an HTTP frontend.
    fn http_adds(front: &RequestHttpFrontend) -> [RequestType; 6] {
        [
            RequestType::AddHttpFrontend(front.clone()),
            RequestType::AddHttpFrontendWithSilentClose(front.clone()),
            RequestType::AddHttpFrontendWithHeaderPredicates(front.clone()),
            RequestType::AddHttpFrontendWithAnswer(front.clone()),
            RequestType::AddHttpFrontendWithPriority(front.clone()),
            RequestType::AddHttpFrontendWithExtendedRedirect(front.clone()),
        ]
    }

    /// `front` on each verb that adds an HTTPS frontend.
    fn https_adds(front: &RequestHttpFrontend) -> [RequestType; 6] {
        [
            RequestType::AddHttpsFrontend(front.clone()),
            RequestType::AddHttpsFrontendWithSilentClose(front.clone()),
            RequestType::AddHttpsFrontendWithHeaderPredicates(front.clone()),
            RequestType::AddHttpsFrontendWithAnswer(front.clone()),
            RequestType::AddHttpsFrontendWithPriority(front.clone()),
            RequestType::AddHttpsFrontendWithExtendedRedirect(front.clone()),
        ]
    }

    /// A worker that predates `priority` skips the field and ranks the route as
    /// if it had none, so a frontend with a priority leaves on a verb such a
    /// worker cannot decode, whatever else it carries and whichever verb the
    /// client chose (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: in `RequestType::add_http_frontend` or
    /// `RequestType::add_https_frontend`, test the priority after the answer
    /// policy or after the header predicates. Or take a historical verb out of
    /// its arm of `RequestType::into_canonical`.
    #[test]
    fn a_frontend_with_a_priority_travels_on_its_own_verb_whatever_else_it_carries() {
        for priority in [10, 1, -5, i32::MIN, i32::MAX] {
            for (predicates, redirect) in OTHER_VERB_CHOICES {
                let front = prioritised(Some(priority), predicates, redirect);
                for sent in http_adds(&front) {
                    assert_eq!(
                        sent.into_canonical(),
                        RequestType::AddHttpFrontendWithPriority(front.clone()),
                        "priority {priority}, predicates {predicates}, {redirect:?}"
                    );
                }
                for sent in https_adds(&front) {
                    assert_eq!(
                        sent.into_canonical(),
                        RequestType::AddHttpsFrontendWithPriority(front.clone()),
                        "HTTPS, priority {priority}, predicates {predicates}, {redirect:?}"
                    );
                }
            }
        }
    }

    /// Without a priority, or with an explicit 0, a frontend keeps the verb its
    /// other fields call for, which older workers understand, and it leaves the
    /// priority verb if a client chose it (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: in `RequestHttpFrontend::has_priority`, answer
    /// `self.priority.is_some()`. Or take the priority verb out of its arm of
    /// `RequestType::into_canonical`.
    #[test]
    fn a_frontend_without_a_priority_keeps_the_verb_its_other_fields_call_for() {
        for priority in [None, Some(0)] {
            for (predicates, redirect) in OTHER_VERB_CHOICES {
                let front = prioritised(priority, predicates, redirect);
                let (http, https) = match (predicates, redirect) {
                    (_, Some(RedirectPolicy::Answer)) => (
                        RequestType::AddHttpFrontendWithAnswer(front.clone()),
                        RequestType::AddHttpsFrontendWithAnswer(front.clone()),
                    ),
                    (true, _) => (
                        RequestType::AddHttpFrontendWithHeaderPredicates(front.clone()),
                        RequestType::AddHttpsFrontendWithHeaderPredicates(front.clone()),
                    ),
                    (false, Some(RedirectPolicy::SilentClose)) => (
                        RequestType::AddHttpFrontendWithSilentClose(front.clone()),
                        RequestType::AddHttpsFrontendWithSilentClose(front.clone()),
                    ),
                    (false, _) => (
                        RequestType::AddHttpFrontend(front.clone()),
                        RequestType::AddHttpsFrontend(front.clone()),
                    ),
                };
                for sent in http_adds(&front) {
                    assert_eq!(
                        sent.into_canonical(),
                        http,
                        "{priority:?}, predicates {predicates}, {redirect:?}"
                    );
                }
                for sent in https_adds(&front) {
                    assert_eq!(
                        sent.into_canonical(),
                        https,
                        "HTTPS, {priority:?}, predicates {predicates}, {redirect:?}"
                    );
                }
            }
        }
    }

    /// A removal names a frontend by its route key, which holds no priority: it
    /// stays on the verbs an older worker reads (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: in `RequestType::remove_http_frontend` or
    /// `RequestType::remove_https_frontend`, send a frontend with a priority on
    /// the header-predicate verb.
    #[test]
    fn the_removal_of_a_frontend_with_a_priority_keeps_its_verb() {
        let front = prioritised(Some(10), false, None);
        assert_eq!(
            RequestType::RemoveHttpFrontend(front.clone()).into_canonical(),
            RequestType::RemoveHttpFrontend(front.clone()),
        );
        assert_eq!(
            RequestType::RemoveHttpsFrontend(front.clone()).into_canonical(),
            RequestType::RemoveHttpsFrontend(front),
        );
    }

    /// The priority verbs sit on tags 81 and 82, and `priority` on tag 19, as a
    /// `sint32` that keeps a negative value (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: exchange 81 and 82 in
    /// `crates/command/src/command.proto`, or declare `priority` an `int32`.
    #[test]
    fn priority_verbs_and_field_use_their_allocated_wire_tags() {
        let front = prioritised(Some(-5), false, None);
        let encode = |request_type| {
            Request {
                request_type: Some(request_type),
            }
            .encode_to_vec()
        };
        // key = (tag << 3) | length-delimited(2), as a varint
        for (request_type, key, tag) in [
            (
                RequestType::AddHttpFrontendWithPriority(front.clone()),
                [0x8A, 0x05],
                81,
            ),
            (
                RequestType::AddHttpsFrontendWithPriority(front.clone()),
                [0x92, 0x05],
                82,
            ),
        ] {
            let bytes = encode(request_type.clone());
            assert_eq!(&bytes[..2], &key, "tag {tag}");
            assert_eq!(
                Request::decode(bytes.as_slice()).expect("the request decodes"),
                Request::from(request_type),
                "tag {tag} keeps the frontend, its priority included"
            );
        }

        // The last field of the message: key = (19 << 3) | varint(0), then -5
        // in zigzag.
        let bytes = front.encode_to_vec();
        assert_eq!(&bytes[bytes.len() - 3..], &[0x98, 0x01, 0x09], "tag 19");
    }

    /// The `Request` schema of a worker that also knows `RedirectPolicy::Answer`
    /// but predates `priority`: the verbs of [`PredicateAwareRequestType`], and
    /// 77 and 78.
    #[derive(Clone, PartialEq, Message)]
    struct AnswerAwareWorkerRequest {
        #[prost(string, tag = "1")]
        id: String,
        #[prost(message, optional, tag = "2")]
        content: Option<AnswerAwareRequest>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct AnswerAwareRequest {
        #[prost(
            oneof = "AnswerAwareRequestType",
            tags = "15, 17, 66, 68, 70, 71, 77, 78"
        )]
        request_type: Option<AnswerAwareRequestType>,
    }

    // The variants mirror the names of the real verbs they decode.
    #[allow(clippy::enum_variant_names)]
    #[derive(Clone, PartialEq, prost::Oneof)]
    enum AnswerAwareRequestType {
        #[prost(message, tag = "15")]
        AddHttpFrontend(RequestHttpFrontend),
        #[prost(message, tag = "17")]
        AddHttpsFrontend(RequestHttpFrontend),
        #[prost(message, tag = "66")]
        AddHttpFrontendWithHeaderPredicates(RequestHttpFrontend),
        #[prost(message, tag = "68")]
        AddHttpsFrontendWithHeaderPredicates(RequestHttpFrontend),
        #[prost(message, tag = "70")]
        AddHttpFrontendWithSilentClose(RequestHttpFrontend),
        #[prost(message, tag = "71")]
        AddHttpsFrontendWithSilentClose(RequestHttpFrontend),
        #[prost(message, tag = "77")]
        AddHttpFrontendWithAnswer(RequestHttpFrontend),
        #[prost(message, tag = "78")]
        AddHttpsFrontendWithAnswer(RequestHttpFrontend),
    }

    fn decode_on_an_answer_aware_worker(request: RequestType) -> Option<AnswerAwareRequestType> {
        let bytes = WorkerRequest::new("ID-3".to_owned(), request.into()).encode_to_vec();
        AnswerAwareWorkerRequest::decode(bytes.as_slice())
            .expect("the worker decodes the envelope of every request")
            .content
            .expect("the envelope always carries a request")
            .request_type
    }

    /// The two add verbs that a worker which also knows `priority`, but neither
    /// `SEE_OTHER` nor `TEMPORARY_REDIRECT`, has besides those of
    /// [`AnswerAwareRequestType`].
    #[derive(Clone, PartialEq, Message)]
    struct PriorityVerbs {
        #[prost(message, optional, tag = "81")]
        add_http_frontend_with_priority: Option<RequestHttpFrontend>,
        #[prost(message, optional, tag = "82")]
        add_https_frontend_with_priority: Option<RequestHttpFrontend>,
    }

    fn is_read_by_a_priority_aware_worker(request: RequestType) -> bool {
        let bytes = Request::from(request.clone()).encode_to_vec();
        let verbs = PriorityVerbs::decode(bytes.as_slice()).expect("the request decodes");
        verbs != PriorityVerbs::default() || decode_on_an_answer_aware_worker(request).is_some()
    }

    /// Neither a 2.3.8 worker, whose add verbs are those of
    /// [`PredicateAwareRequestType`], nor one that also knows the answer verbs
    /// can install a frontend with a priority: on any verb it decodes, it would
    /// rank the route without it. A frontend without a priority stays readable
    /// (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: in `RequestType::add_http_frontend` or
    /// `RequestType::add_https_frontend`, test the priority after the answer
    /// policy.
    #[test]
    fn a_worker_that_predates_priority_cannot_decode_a_frontend_that_has_one() {
        for (predicates, redirect) in OTHER_VERB_CHOICES {
            let front = prioritised(Some(10), predicates, redirect);
            for request in [
                RequestType::add_http_frontend(front.clone()),
                RequestType::add_https_frontend(front.clone()),
            ] {
                assert_eq!(
                    decode_on_a_predicate_aware_worker(request.clone()),
                    None,
                    "a 2.3.8 worker, predicates {predicates}, {redirect:?}"
                );
                assert_eq!(
                    decode_on_an_answer_aware_worker(request),
                    None,
                    "a worker that knows the answer verbs, predicates {predicates}, {redirect:?}"
                );
            }

            // What the verbs exist for: the same frontend decodes on the verb
            // that its other fields call for.
            let plain = prioritised(None, predicates, redirect);
            for request in [
                RequestType::add_http_frontend(plain.clone()),
                RequestType::add_https_frontend(plain.clone()),
            ] {
                assert!(
                    decode_on_an_answer_aware_worker(request.clone()).is_some(),
                    "the worker reads a frontend without a priority: {request:?}"
                );
                assert_eq!(
                    decode_on_a_predicate_aware_worker(request).is_some(),
                    redirect != Some(RedirectPolicy::Answer),
                    "a 2.3.8 worker reads all of them but the answer ones"
                );
            }
        }
    }

    /// The priority crosses the conversions between the wire and the state both
    /// ways, and an explicit 0 is stored as absent, so that two spellings of
    /// one frontend are equal (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: in `RequestHttpFrontend::to_frontend`, store
    /// `self.priority` as it is, or `None`. Or give `priority: None` in
    /// `RequestHttpFrontend::from` (`crates/command/src/response.rs`).
    #[test]
    fn the_priority_survives_the_conversions_and_zero_is_the_absent_one() {
        for (given, stored) in [
            (None, None),
            (Some(0), None),
            (Some(10), Some(10)),
            (Some(-5), Some(-5)),
            (Some(i32::MIN), Some(i32::MIN)),
        ] {
            let front = prioritised(given, true, None)
                .to_frontend()
                .expect("the frontend converts");
            assert_eq!(front.priority, stored, "{given:?}");
            assert_eq!(
                RequestHttpFrontend::from(front),
                prioritised(stored, true, None),
                "{given:?}"
            );
        }
    }

    /// A frontend with a priority goes to the proxy of its protocol and to no
    /// other: a request that reaches none is acknowledged by nobody
    /// (sozu-proxy/sozu#1963).
    ///
    /// To SEE THIS RED: in `Request::get_destinations`, move one of the two
    /// verbs to the arm of the other protocol, or to one that sets no
    /// destination.
    #[test]
    fn a_frontend_with_a_priority_reaches_the_proxy_of_its_protocol() {
        let front = prioritised(Some(10), false, None);
        for (prioritised, historical) in [
            (
                RequestType::AddHttpFrontendWithPriority(front.clone()),
                RequestType::AddHttpFrontend(front.clone()),
            ),
            (
                RequestType::AddHttpsFrontendWithPriority(front.clone()),
                RequestType::AddHttpsFrontend(front),
            ),
        ] {
            let destinations = Request::from(prioritised).get_destinations();
            assert_eq!(
                destinations,
                Request::from(historical).get_destinations(),
                "the verb changes nothing to who gets the request"
            );
            assert_ne!(destinations.to_http_proxy, destinations.to_https_proxy);
        }
    }

    /// The replacement verbs sit on tags 83 and 84, and each reaches the proxy of
    /// its protocol and no other. A worker that predates them reads no order at
    /// all, whatever the frontend holds: it answers nothing, rather than take part
    /// of the order (sozu-proxy/sozu#2181). `SEE_OTHER` and `TEMPORARY_REDIRECT`,
    /// with a priority or without, need no other verb: a worker that reads these
    /// ones knows the two policies (sozu-proxy/sozu#2010).
    ///
    /// To SEE THIS RED: exchange 83 and 84 in
    /// `crates/command/src/command.proto`. Or move one of the two verbs to the arm
    /// of the other protocol in `Request::get_destinations`. Or in
    /// `RequestType::into_canonical`, turn the replacement by a `SEE_OTHER`
    /// frontend into its add.
    #[test]
    fn a_replacement_has_verbs_that_older_workers_cannot_decode() {
        let see_other = Some(RedirectPolicy::SeeOther);
        let temporary_redirect = Some(RedirectPolicy::TemporaryRedirect);
        let choices = OTHER_VERB_CHOICES.into_iter().chain([
            (false, see_other),
            (false, temporary_redirect),
            (true, see_other),
            (true, temporary_redirect),
        ]);
        for (priority, (predicates, redirect)) in [None, Some(10)]
            .into_iter()
            .flat_map(|priority| choices.clone().map(move |choice| (priority, choice)))
        {
            let replace = ReplaceHttpFrontend {
                frontend: prioritised(priority, predicates, redirect),
                current_cluster_id: Some("cluster_1".to_owned()),
            };
            // key = (tag << 3) | length-delimited(2), as a varint
            for (request_type, key, add) in [
                (
                    RequestType::ReplaceHttpFrontend(replace.clone()),
                    [0x9A, 0x05],
                    RequestType::AddHttpFrontend(replace.frontend.clone()),
                ),
                (
                    RequestType::ReplaceHttpsFrontend(replace.clone()),
                    [0xA2, 0x05],
                    RequestType::AddHttpsFrontend(replace.frontend.clone()),
                ),
            ] {
                let request = Request::from(request_type.clone());
                let bytes = request.encode_to_vec();
                assert_eq!(bytes[..2], key, "{request_type:?}");
                assert_eq!(
                    Request::decode(bytes.as_slice()).expect("the request decodes"),
                    request
                );
                assert_eq!(
                    request.clone().into_canonical(),
                    request,
                    "a replacement has one verb, whatever the frontend holds"
                );
                assert_eq!(
                    request.get_destinations(),
                    Request::from(add).get_destinations(),
                    "it goes where the add of the frontend goes"
                );
                assert!(!request_type.is_runtime_only(), "the state records it");
                assert!(!is_read_by_a_priority_aware_worker(request_type.clone()));
                assert_eq!(decode_on_a_legacy_worker(request_type.clone()), None);
                assert_eq!(
                    decode_on_a_predicate_aware_worker(request_type.clone()),
                    None
                );
                assert_eq!(decode_on_an_answer_aware_worker(request_type), None);
            }
        }
    }

    /// A frontend of `policy`, with one header predicate or none.
    fn redirect_frontend(policy: RedirectPolicy, predicates: bool) -> RequestHttpFrontend {
        RequestHttpFrontend {
            hostname: "example.com".to_owned(),
            redirect: Some(policy as i32),
            header_predicates: if predicates {
                vec![HeaderPredicate {
                    name: "x-canary".to_owned(),
                    kind: HeaderMatchKind::Present as i32,
                    value: None,
                }]
            } else {
                Vec::new()
            },
            ..Default::default()
        }
    }

    /// `SEE_OTHER` and `TEMPORARY_REDIRECT` frontends leave on their own verb
    /// from whichever verb they came on, header predicates or not, and any
    /// other policy leaves that verb for its own (sozu-proxy/sozu#2010).
    #[test]
    fn see_other_and_temporary_redirect_travel_on_their_own_verb() {
        for policy in [RedirectPolicy::SeeOther, RedirectPolicy::TemporaryRedirect] {
            for predicates in [false, true] {
                let front = redirect_frontend(policy, predicates);
                for sent in [
                    RequestType::AddHttpFrontend(front.clone()),
                    RequestType::AddHttpFrontendWithSilentClose(front.clone()),
                    RequestType::AddHttpFrontendWithAnswer(front.clone()),
                    RequestType::AddHttpFrontendWithHeaderPredicates(front.clone()),
                    RequestType::AddHttpFrontendWithExtendedRedirect(front.clone()),
                ] {
                    assert_eq!(
                        sent.into_canonical(),
                        RequestType::AddHttpFrontendWithExtendedRedirect(front.clone()),
                        "{policy:?} (predicates: {predicates}) must move to its own verb"
                    );
                }
                for sent in [
                    RequestType::AddHttpsFrontend(front.clone()),
                    RequestType::AddHttpsFrontendWithSilentClose(front.clone()),
                    RequestType::AddHttpsFrontendWithAnswer(front.clone()),
                    RequestType::AddHttpsFrontendWithHeaderPredicates(front.clone()),
                    RequestType::AddHttpsFrontendWithExtendedRedirect(front.clone()),
                ] {
                    assert_eq!(
                        sent.into_canonical(),
                        RequestType::AddHttpsFrontendWithExtendedRedirect(front.clone()),
                        "HTTPS {policy:?} (predicates: {predicates}) must move to its own verb"
                    );
                }
            }
        }
        // Negative space: the redirects every worker knows keep the verbs
        // every worker decodes.
        for policy in [
            RedirectPolicy::Forward,
            RedirectPolicy::Permanent,
            RedirectPolicy::Found,
            RedirectPolicy::PermanentRedirect,
        ] {
            let front = redirect_frontend(policy, false);
            assert_eq!(
                RequestType::AddHttpFrontendWithExtendedRedirect(front.clone()).into_canonical(),
                RequestType::AddHttpFrontend(front.clone()),
                "{policy:?} keeps the historical verb"
            );
            assert_eq!(
                RequestType::AddHttpsFrontendWithExtendedRedirect(front.clone()).into_canonical(),
                RequestType::AddHttpsFrontend(front),
                "HTTPS {policy:?} keeps the historical verb"
            );
        }
    }

    /// A worker can know `priority` and predate these two policies: on the
    /// priority verb it would read the policy as `FORWARD`. So a frontend that
    /// has both leaves on the extended-redirect verb, from whichever verb it
    /// came on, and keeps its priority (sozu-proxy/sozu#2010).
    ///
    /// To SEE THIS RED: in `RequestType::add_http_frontend` or
    /// `RequestType::add_https_frontend`, test the priority first.
    #[test]
    fn see_other_and_temporary_redirect_keep_their_verb_with_a_priority() {
        for policy in [RedirectPolicy::SeeOther, RedirectPolicy::TemporaryRedirect] {
            for predicates in [false, true] {
                let front = prioritised(Some(10), predicates, Some(policy));
                for sent in http_adds(&front) {
                    assert_eq!(
                        sent.into_canonical(),
                        RequestType::AddHttpFrontendWithExtendedRedirect(front.clone()),
                        "{policy:?}, predicates {predicates}"
                    );
                }
                for sent in https_adds(&front) {
                    assert_eq!(
                        sent.into_canonical(),
                        RequestType::AddHttpsFrontendWithExtendedRedirect(front.clone()),
                        "HTTPS, {policy:?}, predicates {predicates}"
                    );
                }
            }
        }
    }

    /// The verbs of `SEE_OTHER` and `TEMPORARY_REDIRECT` sit on tags 79 and
    /// 80, after every verb a released worker knows.
    #[test]
    fn extended_redirect_verbs_use_their_allocated_wire_tags() {
        let front = redirect_frontend(RedirectPolicy::SeeOther, false);
        let encode = |request_type| {
            Request {
                request_type: Some(request_type),
            }
            .encode_to_vec()
        };
        // key = (tag << 3) | length-delimited(2), as a varint
        assert_eq!(
            &encode(RequestType::AddHttpFrontendWithExtendedRedirect(
                front.clone()
            ))[..2],
            &[0xFA, 0x04],
            "tag 79"
        );
        assert_eq!(
            &encode(RequestType::AddHttpsFrontendWithExtendedRedirect(front))[..2],
            &[0x82, 0x05],
            "tag 80"
        );
    }

    /// A worker that predates the two policies would read them as `FORWARD`
    /// and send the traffic to the backend, so it must not be able to decode
    /// the frontend at all, header predicates or not (sozu-proxy/sozu#2010). That
    /// holds for a worker that knows `ANSWER`, and for one that knows `priority`
    /// too, which reads a frontend that has one on the priority verbs.
    ///
    /// To SEE THIS RED: in `RequestType::add_http_frontend` or
    /// `RequestType::add_https_frontend`, send these policies on the answer verb,
    /// or test the priority first.
    #[test]
    fn a_worker_that_predates_see_other_cannot_decode_its_frontend() {
        for policy in [RedirectPolicy::SeeOther, RedirectPolicy::TemporaryRedirect] {
            for predicates in [false, true] {
                let front = redirect_frontend(policy, predicates);
                // The failure mode the verbs exist for.
                assert!(
                    decode_on_a_predicate_aware_worker(RequestType::AddHttpFrontend(front.clone()))
                        .is_some(),
                    "precondition: the historical verb decodes on that worker"
                );
                for request in [
                    RequestType::add_http_frontend(front.clone()),
                    RequestType::add_https_frontend(front.clone()),
                ] {
                    assert_eq!(
                        decode_on_a_predicate_aware_worker(request.clone()),
                        None,
                        "{policy:?} (predicates: {predicates}) must be undecodable"
                    );
                    assert_eq!(decode_on_an_answer_aware_worker(request.clone()), None);
                    assert_eq!(decode_on_a_legacy_worker(request), None);
                }

                let front = prioritised(Some(10), predicates, Some(policy));
                for request in [
                    RequestType::AddHttpFrontendWithPriority(front.clone()),
                    RequestType::AddHttpsFrontendWithPriority(front.clone()),
                ] {
                    assert!(
                        is_read_by_a_priority_aware_worker(request),
                        "precondition: the priority verbs decode on that worker"
                    );
                }
                for request in [
                    RequestType::add_http_frontend(front.clone()),
                    RequestType::add_https_frontend(front),
                ] {
                    assert!(
                        !is_read_by_a_priority_aware_worker(request),
                        "{policy:?} with a priority (predicates: {predicates}) must be undecodable"
                    );
                }
            }
        }
    }

    #[test]
    fn into_canonical_moves_https_listeners_to_their_verb_both_ways() {
        let required = https_listener(Some(REQUIRED));
        assert_eq!(
            RequestType::AddHttpsListener(required.clone()).into_canonical(),
            RequestType::AddHttpsListenerWithClientAuth(required.clone()),
            "client auth sent on the historical verb must be moved to the mTLS verb"
        );
        assert_eq!(
            RequestType::AddHttpsListenerWithClientAuth(required.clone()).into_canonical(),
            RequestType::AddHttpsListenerWithClientAuth(required),
        );

        let none = https_listener(None);
        assert_eq!(
            RequestType::AddHttpsListenerWithClientAuth(none.clone()).into_canonical(),
            RequestType::AddHttpsListener(none.clone()),
            "a listener without client auth goes back to the verb every worker decodes"
        );
        assert_eq!(
            Request::from(RequestType::AddHttpsListener(none.clone())).into_canonical(),
            Request::from(RequestType::AddHttpsListener(none)),
        );

        let other = RequestType::SoftStop(Default::default());
        assert_eq!(other.clone().into_canonical(), other);
        assert_eq!(
            Request { request_type: None }.into_canonical(),
            Request { request_type: None }
        );
    }

    /// The `WorkerRequest` schema of a worker that predates mutual TLS, cut
    /// down to what matters here: the envelope, and the one verb such a
    /// worker had for adding an HTTPS listener. prost skips every tag a
    /// schema does not declare, exactly as it does for the verbs elided here.
    #[derive(Clone, PartialEq, Message)]
    struct LegacyWorkerRequest {
        #[prost(string, tag = "1")]
        id: String,
        #[prost(message, optional, tag = "2")]
        content: Option<LegacyRequest>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct LegacyRequest {
        #[prost(oneof = "LegacyRequestType", tags = "15, 17, 27, 48")]
        request_type: Option<LegacyRequestType>,
    }

    #[derive(Clone, PartialEq, prost::Oneof)]
    enum LegacyRequestType {
        /// `add_http_frontend`, understood by every worker.
        #[prost(message, tag = "15")]
        AddHttpFrontend(RequestHttpFrontend),
        /// `add_https_frontend`, understood by every worker.
        #[prost(message, tag = "17")]
        AddHttpsFrontend(RequestHttpFrontend),
        /// `add_https_listener`, holding an `HttpsListenerConfig` that has no
        /// client authentication field.
        #[prost(message, tag = "27")]
        AddHttpsListener(LegacyHttpsListenerConfig),
        /// `update_https_listener`, holding an `UpdateHttpsListenerConfig`
        /// that has no client authentication policy field.
        #[prost(message, tag = "48")]
        UpdateHttpsListener(LegacyHttpsListenerConfig),
    }

    #[derive(Clone, PartialEq, Message)]
    struct LegacyHttpsListenerConfig {
        #[prost(message, optional, tag = "1")]
        address: Option<SocketAddress>,
    }

    fn decode_on_a_legacy_worker(request: RequestType) -> Option<LegacyRequestType> {
        let bytes = WorkerRequest::new("ID-1".to_owned(), request.into()).encode_to_vec();
        let legacy = LegacyWorkerRequest::decode(bytes.as_slice())
            .expect("a legacy worker decodes the envelope of every request");
        assert_eq!(legacy.id, "ID-1");
        legacy
            .content
            .expect("the envelope always carries a request")
            .request_type
    }

    /// A main process that knows mutual TLS talking to a worker that does
    /// not, the state between `UpgradeMain` and the replacement of the last
    /// old worker.
    #[test]
    fn a_worker_that_predates_mtls_cannot_decode_a_listener_that_requires_it() {
        let required = https_listener(Some(REQUIRED));

        // The failure mode the dedicated verb exists for: on the historical
        // verb, the old worker sees a plain HTTPS listener, client auth gone.
        assert!(
            matches!(
                decode_on_a_legacy_worker(RequestType::AddHttpsListener(required.clone())),
                Some(LegacyRequestType::AddHttpsListener(_))
            ),
            "precondition: the historical verb decodes on an old worker without its client auth"
        );

        // What the main process actually sends: nothing the old worker can
        // build a listener from, so it fails the request instead.
        assert_eq!(
            decode_on_a_legacy_worker(
                RequestType::AddHttpsListener(required.clone()).into_canonical()
            ),
            None,
            "a listener that requires a client certificate must be undecodable by an old worker"
        );
        assert_eq!(
            decode_on_a_legacy_worker(RequestType::add_https_listener(required)),
            None
        );

        // Positive space: a listener without client auth stays readable, so
        // a mixed fleet keeps serving every listener it can serve safely.
        assert_eq!(
            decode_on_a_legacy_worker(RequestType::add_https_listener(https_listener(None))),
            Some(LegacyRequestType::AddHttpsListener(
                LegacyHttpsListenerConfig {
                    address: Some(SocketAddress::new_v4(127, 0, 0, 1, 8443)),
                }
            ))
        );
    }

    fn policy_patch(policy: Option<ClientAuthPolicy>) -> UpdateHttpsListenerConfig {
        UpdateHttpsListenerConfig {
            address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
            client_auth_policy: policy,
            ..Default::default()
        }
    }

    #[test]
    fn update_https_listener_picks_the_verb_from_the_policy_field() {
        assert!(matches!(
            RequestType::update_https_listener(policy_patch(None)),
            RequestType::UpdateHttpsListener(_)
        ));
        // Any policy, even one turning client auth off: a worker that ignored
        // it would keep enforcing, or keep trusting, what the patch replaces.
        for client_auth in [None, Some(NONE), Some(REQUIRED)] {
            let policy = ClientAuthPolicy {
                client_auth,
                ..Default::default()
            };
            assert!(
                matches!(
                    RequestType::update_https_listener(policy_patch(Some(policy))),
                    RequestType::UpdateHttpsListenerWithClientAuth(_)
                ),
                "a patch carrying a policy ({client_auth:?}) needs the mTLS verb"
            );
        }
        let with_policy = policy_patch(Some(ClientAuthPolicy::default()));
        assert_eq!(
            RequestType::UpdateHttpsListener(with_policy.clone()).into_canonical(),
            RequestType::UpdateHttpsListenerWithClientAuth(with_policy)
        );
        assert_eq!(
            RequestType::UpdateHttpsListenerWithClientAuth(policy_patch(None)).into_canonical(),
            RequestType::UpdateHttpsListener(policy_patch(None))
        );
    }

    #[test]
    fn a_worker_that_predates_mtls_cannot_decode_a_client_auth_policy_patch() {
        let refresh = policy_patch(Some(https_listener(Some(REQUIRED)).client_auth_policy()));
        assert!(
            matches!(
                decode_on_a_legacy_worker(RequestType::UpdateHttpsListener(refresh.clone())),
                Some(LegacyRequestType::UpdateHttpsListener(_))
            ),
            "precondition: the historical verb decodes on an old worker without its policy"
        );
        assert_eq!(
            decode_on_a_legacy_worker(RequestType::update_https_listener(refresh)),
            None,
            "a patch replacing the client auth policy must be undecodable by an old worker"
        );
        assert!(matches!(
            decode_on_a_legacy_worker(RequestType::update_https_listener(policy_patch(None))),
            Some(LegacyRequestType::UpdateHttpsListener(_))
        ));
    }

    #[test]
    fn applying_a_client_auth_policy_replaces_all_of_it() {
        let mut listener = https_listener(Some(REQUIRED));
        listener.client_ca_crls = vec!["OLD CRL".to_owned()];
        let policy = ClientAuthPolicy {
            client_auth: Some(OPTIONAL),
            client_ca_certificates: vec!["NEW CA".to_owned()],
            client_ca_crls: vec![],
        };
        listener.apply_client_auth_policy(&policy);
        assert_eq!(listener.client_auth_policy(), policy);
        assert!(
            listener.client_ca_crls.is_empty(),
            "a CRL the policy leaves out is dropped, not kept"
        );
    }

    /// `WorkerRequest` of a worker that predates header routing: the four
    /// historical frontend verbs, holding a `RequestHttpFrontend` that has no
    /// `header_predicates` field.
    #[derive(Clone, PartialEq, Message)]
    struct LegacyFrontendWorkerRequest {
        #[prost(string, tag = "1")]
        id: String,
        #[prost(message, optional, tag = "2")]
        content: Option<LegacyFrontendRequest>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct LegacyFrontendRequest {
        #[prost(oneof = "LegacyFrontendRequestType", tags = "15, 16, 17, 18")]
        request_type: Option<LegacyFrontendRequestType>,
    }

    #[derive(Clone, PartialEq, prost::Oneof)]
    enum LegacyFrontendRequestType {
        #[prost(message, tag = "15")]
        AddHttp(LegacyHttpFrontend),
        #[prost(message, tag = "16")]
        RemoveHttp(LegacyHttpFrontend),
        #[prost(message, tag = "17")]
        AddHttps(LegacyHttpFrontend),
        #[prost(message, tag = "18")]
        RemoveHttps(LegacyHttpFrontend),
    }

    #[derive(Clone, PartialEq, Message)]
    struct LegacyHttpFrontend {
        #[prost(string, tag = "3")]
        hostname: String,
    }

    fn decode_frontend_on_a_legacy_worker(
        request: RequestType,
    ) -> Option<LegacyFrontendRequestType> {
        let bytes = WorkerRequest::new("ID-1".to_owned(), request.into()).encode_to_vec();
        LegacyFrontendWorkerRequest::decode(bytes.as_slice())
            .expect("a legacy worker decodes the envelope of every request")
            .content
            .expect("the envelope always carries a request")
            .request_type
    }

    /// A `REGEX` and a `REGEX_PATH` frontend on one pattern route differently,
    /// so their `ConfigState` keys must differ (sozu-proxy/sozu#1909).
    #[test]
    fn a_path_only_regex_frontend_keys_apart_from_the_same_regex() {
        let with_path = |path: PathRule| RequestHttpFrontend {
            path,
            ..frontend(false)
        };
        let regex = with_path(PathRule::regex("/a.*")).to_string();
        let regex_path = with_path(PathRule::regex_path("/a.*")).to_string();
        assert_ne!(regex, regex_path);
        assert_eq!(regex_path, "127.0.0.1:8080;example.com;Q/a.*");
    }

    /// An `EQUALS` and an `EQUALS_PATH` frontend on one value answer a
    /// request with a query string differently, so their `ConfigState` keys
    /// must differ: both can be declared, and removing one leaves the other.
    ///
    /// To SEE THIS RED: give `PathRuleKind::EqualsPath` the `=` key letter of
    /// `EQUALS` in `RequestHttpFrontend`'s `Display`.
    #[test]
    fn a_path_only_equals_frontend_keys_apart_from_the_same_equals() {
        let with_path = |path: PathRule| RequestHttpFrontend {
            path,
            ..frontend(false)
        };
        let equals = with_path(PathRule::equals("/admin")).to_string();
        let equals_path = with_path(PathRule::equals_path("/admin")).to_string();
        assert_ne!(equals, equals_path);
        assert_eq!(equals, "127.0.0.1:8080;example.com;=/admin");
        assert_eq!(equals_path, "127.0.0.1:8080;example.com;E/admin");
    }

    fn frontend(with_predicate: bool) -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: Some("canary".to_owned()),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
            hostname: "example.com".to_owned(),
            header_predicates: if with_predicate {
                vec![HeaderPredicate {
                    name: "X-Canary".to_owned(),
                    kind: HeaderMatchKind::Present as i32,
                    value: None,
                }]
            } else {
                Vec::new()
            },
            ..Default::default()
        }
    }

    #[test]
    fn frontend_verbs_follow_the_header_predicates() {
        let guarded = frontend(true);
        let plain = frontend(false);
        assert!(matches!(
            RequestType::add_http_frontend(guarded.clone()),
            RequestType::AddHttpFrontendWithHeaderPredicates(_)
        ));
        assert!(matches!(
            RequestType::remove_http_frontend(guarded.clone()),
            RequestType::RemoveHttpFrontendWithHeaderPredicates(_)
        ));
        assert!(matches!(
            RequestType::add_https_frontend(guarded.clone()),
            RequestType::AddHttpsFrontendWithHeaderPredicates(_)
        ));
        assert!(matches!(
            RequestType::remove_https_frontend(guarded.clone()),
            RequestType::RemoveHttpsFrontendWithHeaderPredicates(_)
        ));
        // routes without predicates keep the historical verbs
        assert_eq!(
            RequestType::add_http_frontend(plain.clone()),
            RequestType::AddHttpFrontend(plain.clone())
        );
        assert_eq!(
            RequestType::remove_https_frontend(plain.clone()),
            RequestType::RemoveHttpsFrontend(plain.clone())
        );
        // whatever verb the client used, the fan-out sends the canonical one
        assert_eq!(
            RequestType::AddHttpFrontend(guarded.clone()).into_canonical(),
            RequestType::AddHttpFrontendWithHeaderPredicates(guarded.clone())
        );
        assert_eq!(
            RequestType::RemoveHttpsFrontendWithHeaderPredicates(plain.clone()).into_canonical(),
            RequestType::RemoveHttpsFrontend(plain)
        );
    }

    #[test]
    fn a_worker_that_predates_header_routing_cannot_decode_a_guarded_frontend() {
        let guarded = frontend(true);
        // The failure mode the dedicated verbs exist for: on a historical
        // verb the old worker installs the route and drops its guard.
        assert!(
            matches!(
                decode_frontend_on_a_legacy_worker(RequestType::AddHttpFrontend(guarded.clone())),
                Some(LegacyFrontendRequestType::AddHttp(_))
            ),
            "precondition: the historical verb decodes on an old worker without its guard"
        );
        for request in [
            RequestType::add_http_frontend(guarded.clone()),
            RequestType::remove_http_frontend(guarded.clone()),
            RequestType::add_https_frontend(guarded.clone()),
            RequestType::remove_https_frontend(guarded.clone()),
            RequestType::AddHttpsFrontend(guarded.clone()).into_canonical(),
            RequestType::RemoveHttpFrontend(guarded.clone()).into_canonical(),
        ] {
            assert_eq!(
                decode_frontend_on_a_legacy_worker(request),
                None,
                "a guarded frontend must be undecodable by an old worker"
            );
        }
        // Positive space: unguarded frontends stay readable in a mixed fleet.
        assert_eq!(
            decode_frontend_on_a_legacy_worker(RequestType::add_http_frontend(frontend(false))),
            Some(LegacyFrontendRequestType::AddHttp(LegacyHttpFrontend {
                hostname: "example.com".to_owned()
            }))
        );
    }

    /// The tags are wire contract: 65 belongs to `close_sessions`, 70-72 to
    /// other pending verbs, so a drift here collides with them.
    #[test]
    fn header_predicate_verbs_use_the_allocated_wire_tags() {
        let guarded = frontend(true);
        for (request, tag) in [
            (RequestType::add_http_frontend(guarded.clone()), 66u32),
            (RequestType::remove_http_frontend(guarded.clone()), 67),
            (RequestType::add_https_frontend(guarded.clone()), 68),
            (RequestType::remove_https_frontend(guarded.clone()), 69),
        ] {
            let bytes = Request::from(request).encode_to_vec();
            // first byte is the key of the oneof field: (tag << 3) | length-delimited
            let (key, _) = prost::encoding::decode_varint(&mut bytes.as_slice())
                .map(|k| (k, ()))
                .expect("a request starts with a field key");
            assert_eq!(key >> 3, u64::from(tag));
            assert_eq!(key & 7, 2);
        }
    }
}
